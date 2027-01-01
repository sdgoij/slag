//! ECMAScript function objects (spec ch. 15): the 10.2.1 slots live in the
//! agent's `ecma_functions` table (keyed by function identity), and this
//! module implements `Call`/`Construct` for ordinary functions — parameter
//! binding, FunctionDeclarationInstantiation, `this`/`new.target` handling,
//! and the `arguments` object.

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{
    ArrowBody, BindingElement, BindingPattern, Block, Expr, ExprKind, Literal, Stmt, StmtKind,
};

use crate::agent::Agent;
use crate::context::{ArgumentsState, ExecutionContext, PrivateEnvironment};
use crate::env::{EnvRef, new_declarative_environment, new_function_environment};
use crate::eval::eval_statement_list;
use crate::expr::eval_expr;
use crate::flow::Completion;
use crate::ir::VmOutcome;
use crate::realm::Realm;
use crate::script::{
    bound_names, is_constant_declaration, top_level_lexically_declared_names,
    top_level_lexically_scoped_declarations, top_level_var_scoped_declarations,
};

/// The crux-side hook that runs ECMAScript function bodies: re-enter the
/// agent's call/construct path with the recorded current agent.
fn crux_ecma_executor(
    agent: *mut (),
    callee: &Value,
    this: Value,
    args: &[Value],
    new_target: Option<&Value>,
) -> Result<Value, JsError> {
    // SAFETY: crux invokes this only while `crux::function::with_agent` has
    // recorded a live `&mut Agent` (see `call`/`construct` above).
    let agent = unsafe { &mut *(agent as *mut Agent) };
    match new_target {
        Some(new_target) => construct(agent, callee, args, new_target),
        None => call(agent, callee, this, args),
    }
}

static INSTALL_ECMA_HOOK: std::sync::Once = std::sync::Once::new();

/// Install the crux ECMAScript executor once per process; `Agent::new` calls
/// this so proxy traps and object coercion can run user-function bodies.
pub fn ensure_ecma_hook() {
    INSTALL_ECMA_HOOK.call_once(|| {
        crux::function::install_ecma_hook(crux_ecma_executor);
        // GC multi-agent: every agent that enters a `with_agent` window is a
        // precise GC root while it lives (the heap is thread-local and
        // shared, so a sibling agent's boxes would be swept otherwise).
        crux::function::install_agent_enter_hook(crate::agent::live_agent_entered);
        // Proxy trap `argumentsList` arrays carry the current realm's
        // `%Array.prototype%` (CreateArrayFromList, spec 7.3.15).
        crux::proxy::install_array_from_list_hook(|agent, list| {
            // SAFETY: the hook only runs inside a `with_agent` window, where
            // the pointer is a live `&mut Agent`.
            let agent = unsafe { &mut *(agent as *mut crate::agent::Agent) };
            crate::builtins::array::array_from_values(agent, list)
        });
        // A trap-less proxy forwards by re-entering the internal method from
        // Rust, so it never passes a JS activation's stack guard, and the
        // parser's recursive descent does not either; the probe is what turns
        // nesting too deep for this thread's stack into a catchable error
        // instead of an overflow.
        crate::stack::install_probe();
        crux::property::install_object_proto_hook(|agent| {
            // SAFETY: the hook only runs inside a `with_agent` window, where
            // the pointer is a live `&mut Agent`.
            let agent = unsafe { &mut *(agent as *mut crate::agent::Agent) };
            agent.current_realm().ok().and_then(|realm| {
                realm
                    .intrinsics
                    .get("%Object.prototype%")
                    .and_then(|value| crate::context::as_object(&value))
            })
        });
        crux::object::install_mapped_argument_hooks(mapped_binding_get, mapped_binding_set);
    });
}

/// Read a mapped arguments index's parameter binding from the parameter
/// environment record.
fn mapped_binding_get(env: crux::heap::GcAny, name: &JsString) -> Result<Value, JsError> {
    let env = mapped_environment_record(env)?;
    env.get_binding_value(name, false)
}

/// Write a mapped arguments index's parameter binding.
fn mapped_binding_set(
    env: crux::heap::GcAny,
    name: &JsString,
    value: Value,
) -> Result<(), JsError> {
    let env = mapped_environment_record(env)?;
    env.set_mutable_binding(name, value, false)
}

fn mapped_environment_record(env: crux::heap::GcAny) -> Result<EnvRef, JsError> {
    // SAFETY: a mapped arguments object stores the `EnvRecord` handle of its
    // own call (see `create_mapped_arguments_object`) and traces it for the
    // object's lifetime, so the box is live while a binding is accessed.
    unsafe { env.cast::<crate::env::EnvRecord>() }.ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "mapped arguments environment is not an environment record".into(),
        )
    })
}

/// [[ThisMode]] (spec 10.2.1): how the function binds `this`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThisMode {
    /// Arrow functions: no `this` binding of their own.
    Lexical,
    Strict,
    Sloppy,
}

/// [[ConstructorKind]] (spec 10.2.1): whether a constructor must call
/// `super()` to create its `this`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstructorKind {
    Base,
    Derived,
}

/// A ClassFieldDefinition Record (spec 15.7.14): a field's property key plus
/// the initializer expression, evaluated per instance in the class scope.
#[derive(Debug, Clone)]
pub struct ClassField {
    pub name: crux::property::PropertyKey,
    /// Set for private fields: the Private Name's id instead of `name`.
    pub private_name: Option<u64>,
    /// The private identifier's interned atom (the name text without the
    /// leading `#`), for NamedEvaluation of a private field's initializer.
    pub private_atom: Option<crux::string::AtomId>,
    pub init: Option<syntax::ast::Expr>,
    pub environment: EnvRef,
    /// Field-decorator value initializers `(value) => value`, applied to the
    /// field's value in reverse order (proposal: field decorators).
    pub decorator_inits: Vec<Value>,
    /// Field-decorator `addInitializer` callbacks, run after the field is set.
    pub extra_inits: Vec<Value>,
}

impl Trace for ClassField {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let crux::property::PropertyKey::Symbol(symbol) = &self.name {
            symbol.trace(visit);
        }
        self.environment.trace(visit);
        self.decorator_inits.trace(visit);
        self.extra_inits.trace(visit);
    }
}

/// Cut 43: one declaration site's shared compiled body plus its collected
/// `this.*` property-write pattern (`compile_body`'s second return), which is
/// re-applied to each fresh constructor record from the site (see
/// `Agent::compiled_bodies`).
#[derive(Clone)]
pub struct CompiledBodyCacheEntry {
    pub compiled: std::rc::Rc<crate::ir::CompiledBody>,
    pub this_writes: (usize, [crux::AtomId; 4]),
    /// The creation site's id (see `Function::body_site`). Monotonic, never
    /// reused, unlike the `Rc`'s address.
    pub site_id: u64,
    /// The shared body this entry was compiled from.
    ///
    /// The cache is keyed by that body's `Rc` **address**, which is only an
    /// identity while the body is alive: a reaped closure gives the address
    /// back to the allocator, so a later body can be allocated there and a
    /// lookup would serve it this entry's IR. The weak reference is what lets
    /// the lookup refuse that — and what makes a dead entry reclaimable at all
    /// (see `shared_compiled_body`).
    pub body: std::rc::Weak<Block>,
}

/// The next compiled-body site id; 0 is the "no site" sentinel.
static NEXT_BODY_SITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_body_site() -> u64 {
    let site = NEXT_BODY_SITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if site == 0 { next_body_site() } else { site }
}

thread_local! {
    /// `site_id` -> display label, recorded at registration (once per site)
    /// for the JIT's compile/defer logs. Diagnostics only: the map is filled
    /// while `SLAG_JIT_STATS` is set and read back by the `jit` log lines.
    static BODY_SITE_LABELS: std::cell::RefCell<std::collections::HashMap<u64, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Whether `SLAG_JIT_STATS` is armed (the label registry's only reason
    /// to exist), resolved once per thread.
    static LABELS_WANTED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn labels_wanted() -> bool {
    LABELS_WANTED.with(|cell| {
        cell.get().unwrap_or_else(|| {
            let wanted = std::env::var("SLAG_JIT_STATS").is_ok();
            cell.set(Some(wanted));
            wanted
        })
    })
}

/// Record a body site's label at registration: the function's display name,
/// or (anonymous) the head of its definition text. The `jit` module reads it
/// back by [`CompiledBody::body_site`](crate::ir::CompiledBody::body_site)
/// for its compile/defer logs.
pub(crate) fn note_body_site_label(site: u64, name: Option<&JsString>, source: Option<&JsString>) {
    if site == 0 || !labels_wanted() {
        return;
    }
    let label = match name {
        Some(name) => name.to_string_lossy(),
        None => match source {
            Some(slice) => {
                let text = slice.to_string_lossy();
                let head: String = text.chars().take(48).collect();
                format!("\"{}\"", head.replace(['\n', '\r', '\t'], " "))
            }
            None => String::new(),
        },
    };
    BODY_SITE_LABELS.with(|labels| {
        labels.borrow_mut().insert(site, label);
    });
}

/// A body site's label for the JIT logs (empty when unrecorded).
pub(crate) fn body_site_label(site: u64) -> String {
    BODY_SITE_LABELS.with(|labels| labels.borrow().get(&site).cloned().unwrap_or_default())
}

/// The site-static facts of a closure creation site: the shared body, params and
/// source texts, the body-directive strictness and the compiled body. Every
/// closure from one site resolves the same values, so the site's first creation
/// fills this and the rest read it — replacing three thread-local cache probes,
/// the directive-prologue scan and the per-agent `compiled_bodies` probe per
/// closure.
#[derive(Clone)]
pub struct SiteTemplate {
    pub body: std::rc::Rc<Block>,
    pub params: std::rc::Rc<[BindingElement]>,
    pub source_info: Option<std::rc::Rc<SourceInfo>>,
    /// Whether the body's own directive prologue says `"use strict"` (the
    /// caller still folds in an enclosing function's strictness).
    pub body_strict: bool,
    pub compiled: CompiledBodyCacheEntry,
}

/// A creation site's lazily filled [`SiteTemplate`], carried by the step that
/// creates the closure. Per-agent: the step lives in the agent's compiled body,
/// so the template's `Rc`s belong to the same agent as the closures that read
/// it.
#[derive(Default, Clone)]
pub struct SiteCell(std::cell::OnceCell<std::rc::Rc<SiteTemplate>>);

impl SiteCell {
    /// The site's template, once a closure has been created from it.
    pub fn get(&self) -> Option<&std::rc::Rc<SiteTemplate>> {
        self.0.get()
    }

    /// Fill the site from its first creation. A later fill is ignored: the
    /// first writer wins, and every closure of the site resolves the same
    /// facts.
    pub fn fill(&self, template: SiteTemplate) {
        let _ = self.0.set(std::rc::Rc::new(template));
    }
}

impl std::fmt::Debug for SiteCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "SiteCell(filled)"
        } else {
            "SiteCell(empty)"
        })
    }
}

/// The source texts a function record carries, shared by every closure from the
/// same declaration site. `slice` is the function's own definition text
/// (Function.prototype.toString); `full` is the text its body's spans index
/// into. Both are immutable, so sharing them is sound.
#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub slice: Option<JsString>,
    /// The text the body's spans index into, shared: an `ExecutionContext`
    /// carries this on every call, and a `JsString` is 48 bytes inline (a
    /// small-string buffer), so holding it by value made the 208-byte context
    /// copy four more words per call and per resume.
    pub full: Option<std::rc::Rc<JsString>>,
    /// The offset of `slice` within `full`, for a host that reports the
    /// function's original line and column: a snapshot restore pads its
    /// carried source so the frame positions match the module it came from.
    pub start: u32,
    /// The `full` text's site identity (`source_site_identity`), shared so the
    /// body cache does not resolve its own text per closure
    /// (`shared_function_body_at`).
    pub(crate) key: usize,
}

impl SourceInfo {
    /// The site this info was resolved for: its key, and the text that key is
    /// taken from. The body caches store the text, which is what keeps a `Flat`
    /// source's address unique for as long as an entry keys on it.
    fn site(&self) -> Option<SiteSource> {
        self.full.as_ref().map(|text| SiteSource {
            text: JsString::clone(text),
            key: self.key,
        })
    }
}

impl Trace for SourceInfo {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.slice.trace(visit);
        self.full.trace(visit);
    }
}

/// The slots only class-related functions carry: instance fields, private
/// methods, decorator initializers, the heritage constructor, and the class's
/// computed element keys. Boxed on `EcmaFunction` so an ordinary closure does
/// not pay 112 bytes for state it never uses. [[PrivateEnvironment]] stays
/// inline: every closure created inside a class body inherits one, so boxing
/// it would allocate a `ClassParts` for those.
#[derive(Debug, Clone, Default)]
pub struct ClassParts {
    /// [[Fields]]: instance fields initialized when the constructor runs.
    pub fields: Vec<ClassField>,
    /// [[PrivateMethods]]: instance private methods/accessors added to each
    /// instance by InitializeInstanceElements.
    pub private_methods: Vec<crux::object::PrivateElement>,
    /// Decorator `addInitializer` callbacks registered by non-static
    /// method/get/set element decorators (proposal: initializers). Run on each
    /// instance before the fields, in registration order.
    pub decorator_initializers: Vec<Value>,
    /// The heritage constructor of a derived class (GetSuperConstructor).
    pub super_constructor: Option<Value>,
    /// The computed public element keys `build_class` resolved, in source order
    /// — one per computed public element, which is the order the class
    /// evaluation indexes its `precomputed_keys` by.
    ///
    /// Kept because they cannot be recovered: a computed key's *expression* may
    /// read a name that exists only in the module which defined the class, so a
    /// snapshot has to carry the key rather than re-evaluate it. Empty for every
    /// function that is not a class constructor, and for a class whose elements
    /// are all static names.
    pub computed_keys: Vec<crux::property::PropertyKey>,
}

impl Trace for ClassParts {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.fields.trace(visit);
        self.private_methods.trace(visit);
        self.decorator_initializers.trace(visit);
        self.super_constructor.trace(visit);
        self.computed_keys.trace(visit);
    }
}

/// A capture-context chain, shared per declaration site: instantiating a
/// closure from the site (and cloning a record on the slow call path) must not
/// deep-copy it. The empty chain is the common case — an ordinary function
/// created outside a capturing body — so it is represented as `None` and costs
/// no allocation and no refcount traffic per closure.
#[derive(Debug, Clone, Default)]
pub struct CaptureChain<T>(Option<std::rc::Rc<[T]>>);

impl<T> CaptureChain<T> {
    pub fn as_slice(&self) -> &[T] {
        self.0.as_deref().unwrap_or(&[])
    }
}

impl<T> std::ops::Deref for CaptureChain<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> From<Vec<T>> for CaptureChain<T> {
    fn from(entries: Vec<T>) -> Self {
        if entries.is_empty() {
            Self(None)
        } else {
            Self(Some(entries.into()))
        }
    }
}

/// The capture-context layout of each enclosing certified body, innermost
/// first. See [`CaptureChain`].
pub type OuterChain = CaptureChain<Vec<crux::AtomId>>;

/// The per-iteration head layouts of the certified loops open at a creation
/// site. See [`CaptureChain`].
pub type PerIterationChain = CaptureChain<(Vec<crux::AtomId>, usize)>;

/// The spec 10.2.1 internal slots of an ordinary ECMAScript function,
/// registered per function object.
#[derive(Debug, Clone)]
pub struct EcmaFunction {
    /// The creation site's display name. The own `name` property materializes
    /// from the closure box (`Function::name`), which SetFunctionName updates
    /// while the boilerplate properties are deferred; this copy is for
    /// diagnostics and a creation-site identity, not the property value.
    pub name: Option<JsString>,
    /// Cut 64: the site's params, shared across every closure from the same
    /// declaration site (`shared_params`, keyed by the shared body `Rc`)
    /// — instantiating a closure in a loop no longer deep-clones the param
    /// list (params are immutable; readers take `&[BindingElement]` via
    /// deref coercion).
    pub params: std::rc::Rc<[BindingElement]>,
    /// Shared so clones of the record (ordinary_call reads a copy) keep the
    /// same body AST nodes — the template-object cache keys sites by node
    /// identity within a parse.
    pub body: std::rc::Rc<Block>,
    /// [[Environment]]: the lexical environment at instantiation.
    pub environment: EnvRef,
    pub this_mode: ThisMode,
    /// [[Strict]]: the body's strictness (distinct from [[ThisMode]] for
    /// arrows, which are always ~lexical~).
    pub strict: bool,
    /// [[HomeObject]]: set for methods (super property access). The typed value
    /// is read from the record, but the GC edge lives on the closure box
    /// (`Function::home_object`), NOT traced here — a traced record edge pinned
    /// the home object (which owns the closure) for the record's whole
    /// lifetime, leaking every method's object literal.
    pub home_object: Option<Value>,
    /// [[ConstructorKind]]: ~derived~ for classes with a heritage.
    pub constructor_kind: ConstructorKind,
    /// [[IsClassConstructor]]: class constructors reject bare calls.
    pub is_class_constructor: bool,
    /// A method or accessor definition (no [[Construct]], no `prototype` own
    /// property); class constructors set this too but are constructible.
    pub is_method: bool,
    /// The class-only slots (see `ClassParts`); `None` for every function the
    /// class machinery never touched. Keeping them behind one optional box
    /// cuts the record by 112 bytes, which every closure-create pays.
    pub class_parts: Option<Box<ClassParts>>,
    /// [[PrivateEnvironment]]: the class's private names, captured so method
    /// bodies and field initializers can resolve `#name`. Inline (not in
    /// `ClassParts`) because every closure created inside a class body
    /// inherits it, and boxing it would allocate for those.
    pub private_environment: Option<Handle<PrivateEnvironment>>,
    /// The synthesized `constructor(...args) { super(...args); }` — its
    /// [[Construct]] passes the arguments without the iterator protocol
    /// (spec 15.7.14 step 23 note).
    pub default_derived: bool,
    pub realm: Handle<Realm>,
    pub is_async: bool,
    pub is_generator: bool,
    /// [[ClassFieldInitializerName]] (spec 15.7.10 step 8): non-empty for
    /// functions created inside a class field initializer, so a direct eval
    /// in their bodies (or in arrows they create) applies the "Eval Inside
    /// Initializer" early errors (spec 19.2.1.1).
    pub class_field_initializer: bool,
    /// The exact source text of the definition (Function.prototype.toString,
    /// spec 20.2.3.5) and the text this body's AST spans are offsets into —
    /// the script, module, `Function`-built source or eval it was parsed from.
    /// The two differ: `slice` is this function's own slice of `full`, and a
    /// call frame runs the whole thing, so a closure created inside the body
    /// resolves its span against the text the span belongs to
    /// (`enclosing_source`), and `site_source` keys the body cache from it.
    /// Shared per declaration site (`shared_source_info`): 96 bytes of text
    /// become one `Rc`. `None` when no text covered the creation site.
    pub source_info: Option<std::rc::Rc<SourceInfo>>,
    /// The script or module this function's source text appears in: the
    /// spec's `F.[[ScriptOrModule]]`, read one level early, because a context
    /// the engine synthesizes rather than inherits has no caller to take it
    /// from. `import.meta` resolves lexically to the module half (spec
    /// 13.3.7.1) and a dynamic import's referrer is the script half; `None` for
    /// builtin code.
    pub declaring_script_or_module: Option<crate::context::ScriptOrModule>,
    /// The compiled body (PLAN §4.5): every function body compiles to the
    /// step IR, and ordinary calls/constructs run it on the VM. Shared so
    /// the per-call record read does not copy the steps.
    pub ir: Option<std::rc::Rc<crate::ir::CompiledBody>>,

    /// Cut 33: the cached leaf-inline verdict for `do_call_fast` — the
    /// record-derived eligibility (certified leaf body, ordinary callable)
    /// is immutable once the ir compiles, so the per-call check reads one
    /// bool instead of re-walking the ir/flag chain.
    pub leaf_inline: bool,
    /// Cut 33: the cached construct-inline verdict for `Step::Construct`
    /// (certified leaf + base constructor + no fields/private methods).
    pub construct_inline: bool,
    /// The enclosing certified bodies' capture-context layouts (Cut 3
    /// continuation, nested context chains), innermost first: the body's
    /// references to those captured names compile to static context-chain
    /// reads instead of env walks. Empty when the enclosing chain is
    /// uncertified.
    pub outer_chain: OuterChain,
    /// Cut 28: the per-iteration loop-head layouts of the certified loops
    /// open at this function's creation site — `(head names, env hop
    /// offset)`, innermost first, where the offset is the number of
    /// environment hops from the closure's [[Environment]] to that loop's
    /// per-iteration env. A closure created inside a certified `for (let
    /// i...)` loop captures the per-iteration env; its references to those
    /// heads compile to static `LoadPerIteration` reads (resolved against
    /// the closure's own `lexical_env` at run time) instead of env walks.
    pub per_iteration_chain: PerIterationChain,
    /// Cut 46: the function is a NAMED function expression (its own name is
    /// bound by the immutable self-binding scope wrapping the body) rather
    /// than a function declaration or anonymous expression. The compiler
    /// uses this to recognize a tail call to the function's own name as a
    /// self-tail-call — statically the running body itself — which compiles
    /// to an in-place frame rebind + jump instead of a runtime round-trip.
    pub named_expression: bool,
    /// The source text this function was declared in, as the engine's identity
    /// for it (see [`source_identity`]), so a compiled body can carry it and a
    /// breakpoint can name one script. `None` under a text the host never
    /// identified.
    pub script: Option<u64>,
    /// Lazy `prototype` (MakeConstructor deferral): set on plain ordinary
    /// functions at register — the own `prototype` property and its
    /// prototype object are NOT created eagerly; the first observation of
    /// the property (a read, `new`, `instanceof`, own-key enumeration,
    /// descriptor access, delete, or redefine) materializes them through
    /// `ensure_function_prototype`. Arrows, methods, async functions, and
    /// generators never set it (they keep the eager path).
    pub prototype_pending: bool,
}

impl EcmaFunction {
    /// Trace this record's fields, delegating its compiled-body edge to
    /// `trace_body` so a root walk can deduplicate shared bodies.
    pub(crate) fn trace_fields(
        &self,
        visit: &mut dyn FnMut(GcAny),
        mut trace_body: impl FnMut(&std::rc::Rc<crate::ir::CompiledBody>, &mut dyn FnMut(GcAny)),
    ) {
        self.name.trace(visit);
        // The realm box needs no edge here: `Agent::realms` holds every realm
        // the agent ever created and is never popped, so the realm is always a
        // root, and `Realm::trace` walks its `global_env`. A record whose
        // [[Environment]] IS that global environment therefore adds no edge
        // either. Both were emitted per record, and on the bootstrap realm
        // every record shares the same two boxes: ~3100 duplicated roots for
        // two addresses, which was ~99% of the agent's root list and the
        // largest single cost in a minor's seed loop.
        //
        // `environment` is deliberately NOT traced: the closure box carries
        // that edge (see `Function`'s `environment` field), which ties the
        // environment's lifetime to the closure's. Tracing it here kept every
        // dead closure's environment alive until the *next* collection - the
        // record outlives its box by one sweep - which promoted those
        // environments (and source strings) to the old generation, where only
        // a major could reclaim them.
        //
        // `home_object` is likewise NOT traced: the closure box carries its
        // edge (see `Function`'s `home_object` field). A traced record edge was
        // worse than a one-collection lifetime: the home object owns the
        // closure, so the record's permanent root formed an uncollectable
        // cycle for every method.
        // `private_environment` is inline, not in `class_parts`, so it needs
        // its own edge: a method's `#name` resolution dereferences it when the
        // body runs.
        self.private_environment.trace(visit);
        if let Some(parts) = &self.class_parts {
            parts.trace(visit);
        }
        // The `Rc` is Rust-owned, but its texts may be ropes: walk them so a
        // non-leaf source's arena handles stay traced exactly as the inline
        // `Option<JsString>` fields were.
        if let Some(info) = &self.source_info {
            info.trace(visit);
        }
        self.declaring_script_or_module.trace(visit);
        // The compiled body embeds literal `Value`s (strings, bigints) in
        // its steps; they are heap edges.
        if let Some(ir) = self.ir.as_ref() {
            trace_body(ir, visit);
        }
    }
}

impl Trace for EcmaFunction {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.trace_fields(visit, |ir, visit| ir.trace(visit));
    }
}

/// The per-agent table of function records, indexed by function id.
///
/// Function ids are sequential ([`NEXT_FUNCTION_ID`]) but never reused, so a
/// flat `Vec` indexed by id would grow with every closure the program ever
/// created (~77 MB at 300k ids, measured). The table is instead a two-level
/// slab: a directory of fixed-size chunks, each a slot array plus a live
/// bitmap. An empty chunk is released, so the live footprint tracks the live
/// records, while a lookup stays two index operations — no hash, no rehash,
/// and no growth step (the hash map's rehash accounted for a measured ~20% of
/// `register`).
///
/// Slots are `MaybeUninit`: a fresh chunk writes only its bitmap, so a
/// create pays one record write and nothing per empty slot (an
/// `Option<EcmaFunction>` array would write a whole zeroed record per slot).
#[derive(Default)]
pub(crate) struct FunctionTable {
    chunks: Vec<Option<Box<FunctionChunk>>>,
    /// Emptied chunk buffers, reused by the next insert that needs one. Ids
    /// are never reused, so a new id never lands in an emptied chunk's range,
    /// and returning the buffer to the allocator would cost ~256 creations a
    /// fresh ~53 KB allocation (measurable in `register`, which is why the
    /// table is a slab and not a `Vec` of boxed chunks either). The `Box` is
    /// the same allocation the directory holds, so it is moved, never copied.
    #[allow(clippy::vec_box)]
    spare: Vec<Box<FunctionChunk>>,
}

/// Records per chunk. A chunk is ~53 KB (256 records of ~208 bytes), so a
/// burst between two collections (the allocation budget is 1024) keeps only a
/// handful of chunks live.
const FUNCTION_CHUNK_BITS: usize = 8;
const FUNCTION_CHUNK_LEN: usize = 1 << FUNCTION_CHUNK_BITS;
const FUNCTION_CHUNK_MASK: u64 = (FUNCTION_CHUNK_LEN - 1) as u64;

struct FunctionChunk {
    /// Initialized exactly where `live` has the bit set.
    slots: Box<[std::mem::MaybeUninit<EcmaFunction>]>,
    live: [u64; FUNCTION_CHUNK_LEN / 64],
    count: u32,
}

impl FunctionChunk {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(FUNCTION_CHUNK_LEN);
        slots.resize_with(FUNCTION_CHUNK_LEN, std::mem::MaybeUninit::uninit);
        Self {
            slots: slots.into_boxed_slice(),
            live: [0; FUNCTION_CHUNK_LEN / 64],
            count: 0,
        }
    }

    #[inline]
    fn is_live(&self, slot: usize) -> bool {
        self.live[slot / 64] & (1 << (slot % 64)) != 0
    }

    #[inline]
    fn get(&self, slot: usize) -> Option<&EcmaFunction> {
        // SAFETY: the live bit is set exactly for slots `insert` wrote and
        // `remove` has not read back.
        self.is_live(slot)
            .then(|| unsafe { self.slots[slot].assume_init_ref() })
    }

    #[inline]
    fn get_mut(&mut self, slot: usize) -> Option<&mut EcmaFunction> {
        // SAFETY: as `get`.
        self.is_live(slot)
            .then(|| unsafe { self.slots[slot].assume_init_mut() })
    }

    fn insert(&mut self, slot: usize, data: EcmaFunction) -> Option<EcmaFunction> {
        if self.is_live(slot) {
            // SAFETY: a live slot holds an initialized record.
            let old = unsafe { self.slots[slot].assume_init_mut() };
            return Some(std::mem::replace(old, data));
        }
        self.slots[slot].write(data);
        self.live[slot / 64] |= 1 << (slot % 64);
        self.count += 1;
        None
    }

    fn remove(&mut self, slot: usize) -> Option<EcmaFunction> {
        if !self.is_live(slot) {
            return None;
        }
        self.live[slot / 64] &= !(1 << (slot % 64));
        self.count -= 1;
        // SAFETY: the bit said initialized; clearing it hands ownership out
        // and leaves the slot unread until the next `insert` writes it.
        Some(unsafe { self.slots[slot].assume_init_read() })
    }

    /// Yield the chunk's live records in slot order by walking the live
    /// bitmap. The linear form checked all 256 slots, and the table is sparse in
    /// practice: a burst of closures spreads its cohort over ~100 chunks a few
    /// dozen records deep, so the collector paid ~256 slot checks per chunk to
    /// visit ~50 records — once per collection, on the row that creates closures
    /// fastest. Measured on a 300k-iteration closure loop, the linear form cost
    /// 62 us per trace on a 1284-entry directory and 120 us on a 7684-entry one;
    /// this walk is 62 us on an 8204-entry one — half, and flat in the directory
    /// size instead of growing with it.
    fn iter(&self) -> impl Iterator<Item = (usize, &EcmaFunction)> + '_ {
        self.live.iter().enumerate().flat_map(move |(word, bits)| {
            let mut bits = *bits;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let slot = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                // SAFETY: a set live bit is written exactly by `insert` and
                // cleared by `remove`, which reads the record out — so a set bit
                // names an initialized slot.
                Some((slot, unsafe { self.slots[slot].assume_init_ref() }))
            })
        })
    }
}

impl Drop for FunctionChunk {
    fn drop(&mut self) {
        // `MaybeUninit` slots are not dropped for us, and the table's own drop
        // (an agent teardown) may still hold live records. A chunk released by
        // `remove` is empty, so this loop usually finds nothing.
        for slot in 0..FUNCTION_CHUNK_LEN {
            if self.is_live(slot) {
                // SAFETY: the bit said initialized and this chunk is going away.
                unsafe { self.slots[slot].assume_init_drop() };
            }
        }
    }
}

impl FunctionTable {
    #[inline]
    fn split(id: u64) -> (usize, usize) {
        (
            (id >> FUNCTION_CHUNK_BITS) as usize,
            (id & FUNCTION_CHUNK_MASK) as usize,
        )
    }

    pub(crate) fn get(&self, id: &u64) -> Option<&EcmaFunction> {
        let (index, slot) = Self::split(*id);
        self.chunks.get(index)?.as_deref()?.get(slot)
    }

    pub(crate) fn get_mut(&mut self, id: &u64) -> Option<&mut EcmaFunction> {
        let (index, slot) = Self::split(*id);
        self.chunks.get_mut(index)?.as_mut()?.get_mut(slot)
    }

    pub(crate) fn insert(&mut self, id: u64, data: EcmaFunction) -> Option<EcmaFunction> {
        let (index, slot) = Self::split(id);
        if index >= self.chunks.len() {
            self.chunks.resize_with(index + 1, || None);
        }
        if self.chunks[index].is_none() {
            let chunk = self
                .spare
                .pop()
                .unwrap_or_else(|| Box::new(FunctionChunk::new()));
            self.chunks[index] = Some(chunk);
        }
        self.chunks[index]
            .as_mut()
            .expect("the chunk was just filled")
            .insert(slot, data)
    }

    pub(crate) fn remove(&mut self, id: &u64) -> Option<EcmaFunction> {
        let (index, slot) = Self::split(*id);
        let chunk = self.chunks.get_mut(index)?.as_mut()?;
        let removed = chunk.remove(slot);
        if removed.is_some()
            && chunk.count == 0
            && let Some(chunk) = self.chunks[index].take()
        {
            // Bounded: a burst of ids that all die between collections must
            // not pin an unbounded set of 53 KB buffers.
            if self.spare.len() < 8 {
                self.spare.push(chunk);
            }
        }
        removed
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, &EcmaFunction)> + '_ {
        self.chunks.iter().enumerate().flat_map(|(index, chunk)| {
            let base = (index as u64) << FUNCTION_CHUNK_BITS;
            chunk.iter().flat_map(move |chunk| {
                chunk
                    .iter()
                    .map(move |(slot, data)| (base + slot as u64, data))
            })
        })
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.iter().map(|(id, _)| id)
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &EcmaFunction> + '_ {
        self.iter().map(|(_, data)| data)
    }

    /// `FunctionTable::trace`, but each distinct shared `CompiledBody` is
    /// traced once per root walk (via `seen`).
    pub(crate) fn trace_with_body_dedup(
        &self,
        visit: &mut dyn FnMut(GcAny),
        seen: &mut crate::ir::TracedBodies,
    ) {
        for (_, data) in self.iter() {
            data.trace_fields(visit, |ir, visit| {
                crate::ir::trace_body_once(ir, seen, visit);
            });
        }
    }
}

impl Trace for FunctionTable {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for (_, data) in self.iter() {
            data.trace(visit);
        }
    }
}

#[cfg(test)]
mod function_table_tests {
    use super::*;

    /// The default-constructor body must be a pinned `Rc`: `compiled_bodies`
    /// and `PARAMS_CACHE` key on its address, and a transient body would leave
    /// an entry a later real body allocated at the reused address could serve
    /// (that collision made a real constructor run the empty compiled body and
    /// skip its `super()`, leaving `this` uninitialized).
    #[test]
    fn default_constructor_body_is_pinned_and_distinct() {
        let b1 = default_constructor_body(false);
        let b2 = default_constructor_body(false);
        assert!(std::rc::Rc::ptr_eq(&b1, &b2), "base body must be pinned");
        let d1 = default_constructor_body(true);
        let d2 = default_constructor_body(true);
        assert!(std::rc::Rc::ptr_eq(&d1, &d2), "derived body must be pinned");
        assert!(
            !std::rc::Rc::ptr_eq(&b1, &d1),
            "base and derived default bodies must not share an address"
        );
    }

    /// A registered record to move between tables (the table owns records, so
    /// every check below inserts and removes real ones).
    fn record(agent: &mut crate::Agent) -> EcmaFunction {
        agent
            .run_script("(function named() { return 1; })();")
            .expect("a closure still runs");
        let id = agent
            .roots
            .ecma_functions
            .borrow()
            .keys()
            .next()
            .expect("the script registers a function");
        agent
            .ecma_function(&id)
            .expect("the record is registered")
            .clone()
    }

    #[test]
    fn an_id_indexes_its_slot_and_a_second_insert_returns_the_old_record() {
        let mut agent = crate::Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let first = record(&mut agent);
        let mut table = FunctionTable::default();

        assert!(table.get(&7).is_none(), "an untouched id is absent");
        assert!(table.insert(7, first).is_none());
        assert!(table.get(&7).is_some());
        assert!(table.get(&8).is_none(), "a neighbour is not served");

        let second = record(&mut agent);
        assert!(
            table.insert(7, second).is_some(),
            "a live id returns its old record"
        );
        assert!(table.get(&7).is_some());

        assert!(table.remove(&7).is_some(), "a live id removes");
        assert!(table.get(&7).is_none());
        assert!(table.remove(&7).is_none(), "a second remove is a no-op");
    }

    #[test]
    fn a_chunk_is_released_when_its_last_record_goes() {
        let mut agent = crate::Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let data = record(&mut agent);
        let mut table = FunctionTable::default();
        // Two ids in the same chunk, far from the first chunk the realm used.
        let base = 1u64 << 24;
        let other = base + 3;
        let chunk = (base >> FUNCTION_CHUNK_BITS) as usize;

        table.insert(base, data.clone());
        table.insert(other, data);
        assert_eq!(table.chunks.len(), chunk + 1);
        assert!(table.chunks[chunk].is_some());

        assert!(table.remove(&base).is_some());
        assert!(
            table.chunks[chunk].is_some(),
            "a chunk with a live record stays"
        );
        assert!(table.remove(&other).is_some());
        assert!(
            table.chunks[chunk].is_none(),
            "an empty chunk releases its storage"
        );

        // The directory entry is reusable by a later id in the same range.
        table.insert(other, record(&mut agent));
        assert!(table.get(&other).is_some());
    }

    #[test]
    fn iteration_visits_live_ids_in_chunk_order() {
        let mut agent = crate::Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let data = record(&mut agent);
        let mut table = FunctionTable::default();
        for id in [5u64, 300, 7000] {
            table.insert(id, data.clone());
        }
        let ids: Vec<u64> = table.keys().collect();
        assert_eq!(ids, vec![5, 300, 7000]);

        table.remove(&300);
        let ids: Vec<u64> = table.keys().collect();
        assert_eq!(ids, vec![5, 7000], "a removed id is not yielded");
        assert_eq!(table.values().count(), 2);
    }
}

/// Record the compiled step IR and the immutable leaf/construct inline
/// verdicts derived from it (Cut 33): `do_call_fast` and `Step::Construct`
/// read the cached bools instead of re-walking the ir/flag checks on every
/// call.
impl EcmaFunction {
    /// The function's own definition text (`Function.prototype.toString`,
    /// spec 20.2.3.5); `None` for synthesized/native callables.
    pub fn source(&self) -> Option<&JsString> {
        self.source_info
            .as_ref()
            .and_then(|info| info.slice.as_ref())
    }

    /// The text this body's AST spans are offsets into.
    pub fn parse_text(&self) -> Option<&std::rc::Rc<JsString>> {
        self.source_info
            .as_ref()
            .and_then(|info| info.full.as_ref())
    }

    /// [[Fields]]; empty for a function with no class state.
    pub fn fields(&self) -> &[ClassField] {
        self.class_parts
            .as_deref()
            .map_or(&[], |parts| parts.fields.as_slice())
    }

    /// [[PrivateMethods]]; empty for a function with no class state.
    pub fn private_methods(&self) -> &[crux::object::PrivateElement] {
        self.class_parts
            .as_deref()
            .map_or(&[], |parts| parts.private_methods.as_slice())
    }

    /// Decorator `addInitializer` callbacks; empty for a function with no
    /// class state.
    pub fn decorator_initializers(&self) -> &[Value] {
        self.class_parts
            .as_deref()
            .map_or(&[], |parts| parts.decorator_initializers.as_slice())
    }

    /// The class's computed element keys; empty for a function with no class
    /// state.
    pub fn computed_keys(&self) -> &[crux::property::PropertyKey] {
        self.class_parts
            .as_deref()
            .map_or(&[], |parts| parts.computed_keys.as_slice())
    }

    /// The heritage constructor of a derived class.
    pub fn super_constructor(&self) -> Option<Value> {
        self.class_parts
            .as_deref()
            .and_then(|parts| parts.super_constructor)
    }

    /// The class-only slots for writing, allocated on the first write.
    pub fn class_parts_mut(&mut self) -> &mut ClassParts {
        self.class_parts.get_or_insert_with(Default::default)
    }

    /// Point the record at the module text its body's spans index into. The
    /// module declaration pass registers under a frame with no text of its own
    /// (and a function's own slice is too short for a nested closure's span).
    pub(crate) fn set_parse_text(&mut self, text: JsString) {
        let text = std::rc::Rc::new(text);
        match &mut self.source_info {
            Some(info) => std::rc::Rc::make_mut(info).full = Some(text),
            None => {
                self.source_info = Some(std::rc::Rc::new(SourceInfo {
                    slice: None,
                    full: Some(text),
                    start: 0,
                    key: 0,
                }))
            }
        }
    }

    /// The construct-inline verdict from the CURRENT record state — read
    /// again after `build_class` populates `fields`/`private_methods`
    /// (which arrive after registration, so `set_compiled` cannot see
    /// them).
    pub(crate) fn compute_construct_inline(&self) -> bool {
        self.ir.as_ref().is_some_and(|ir| {
            ir.leaf
                && self.this_mode != ThisMode::Lexical
                && (!self.is_method || self.is_class_constructor)
                && self.constructor_kind == ConstructorKind::Base
                && self.fields().is_empty()
                && self.private_methods().is_empty()
                && self.decorator_initializers().is_empty()
                && !self.class_field_initializer
        })
    }

    fn set_compiled(&mut self, ir: std::rc::Rc<crate::ir::CompiledBody>) {
        self.leaf_inline = ir.leaf && !self.is_class_constructor && !self.class_field_initializer;
        ir.script.set(self.script);
        self.ir = Some(ir);
        self.construct_inline = self.compute_construct_inline();
    }

    /// C2: the construct-lane verdict — a certified base constructor whose body
    /// runs as a nested frame on the caller's `Vm` (the construct mirror of
    /// `CompiledBody::certified_callee_eligible`). It is the `ordinary_construct`
    /// certified gate (base kind, no instance fields/private methods, a
    /// constructible definition with a non-lexical `this`) plus the shared-lane
    /// eligibility; unlike `construct_inline` it admits a NON-leaf body (a
    /// constructor that calls functions runs through the lane too).
    pub(crate) fn certified_construct_eligible(&self) -> bool {
        self.constructor_kind == ConstructorKind::Base
            && self.fields().is_empty()
            && self.private_methods().is_empty()
            && self.decorator_initializers().is_empty()
            && self.this_mode != ThisMode::Lexical
            && (!self.is_method || self.is_class_constructor)
            && !self.class_field_initializer
            && self
                .ir
                .as_ref()
                .is_some_and(|ir| ir.certified_callee_eligible())
    }
}

/// FunctionBodyContainsUseStrict (spec 15.2.1): a `"use strict"` directive in
/// the function body's directive prologue.
pub fn function_is_strict(agent: &Agent, f: &syntax::ast::Function) -> bool {
    body_is_strict(agent, &f.body, None)
}

/// IsSimpleParameterList (spec 15.1.1): every parameter is a bare binding
/// identifier with no initializer and no rest.
pub fn is_simple_parameter_list(params: &[BindingElement]) -> bool {
    params
        .iter()
        .all(|p| !p.rest && p.init.is_none() && matches!(p.pattern, BindingPattern::Ident(_)))
}

/// SetFunctionLength (spec 10.2.6): the number of parameters before the
/// first default or rest parameter.
pub fn function_length(params: &[BindingElement]) -> u64 {
    let mut count = 0u64;
    for param in params {
        if param.rest || param.init.is_some() {
            break;
        }
        count += 1;
    }
    count
}

/// SetFunctionName (spec 10.2.7) plus the `length` property; `prototype` is
/// added separately by `make_constructor` for non-arrow functions.
fn set_function_properties(
    function: &Handle<Function>,
    params: &[BindingElement],
    name: Option<&JsString>,
) -> Result<(), JsError> {
    // Cut 66: a fresh function object is ordinary, extensible, and has no
    // own properties — the boilerplate appends skip the descriptor + validate
    // machinery (`fresh_data_define_attrs` mirrors `validate_and_apply`'s
    // fresh-insert result exactly: w/e/c data properties with the same
    // map transition). The append cannot fail on the fresh object, so the
    // `false` return (only for a non-ordinary/non-extensible receiver) is
    // unreachable; the `Result` shape is kept for the error path symmetry.
    function.object.fresh_data_define_attrs(
        &PropertyKey::from_utf8("length"),
        Value::Number(function_length(params) as f64),
        false,
        false,
        true,
    );
    let name = name.cloned().unwrap_or_else(|| JsString::from_utf8(""));
    function.object.fresh_data_define_attrs(
        &PropertyKey::from_utf8("name"),
        Value::String(Handle::new(name)),
        false,
        false,
        true,
    );
    Ok(())
}

/// The pre-interned (key, attrs) boilerplate prefix shared by every ordinary
/// function shape (Cut 67): SetFunctionLength's `length` and SetFunctionName's
/// `name`, both (writable, enumerable, configurable) = (f, f, t). The
/// attributes are constant per key, so every function kind's shape is ONE
/// shared map: only the field VALUES (the length count, the name text) vary
/// per function. Atom ids are process-global u32s, so the once-initialized
/// keys are safe to reuse across threads and creates.
fn function_boilerplate_entries() -> &'static [(crux::AtomId, crux::MapAttrs)] {
    use std::sync::OnceLock;
    static ENTRIES: OnceLock<Vec<(crux::AtomId, crux::MapAttrs)>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        vec![
            (
                crux::intern_utf8("length"),
                crux::MapAttrs::new(false, false, true),
            ),
            (
                crux::intern_utf8("name"),
                crux::MapAttrs::new(false, false, true),
            ),
        ]
    })
}

/// Fork the pre-forked boilerplate shape for a function kind: the
/// `length`/`name` map. Forked from the prototype-less canonical empty map —
/// the map a fresh `Function::new` object starts on, so the shape chain the
/// sequential defines would walk is reused. Pure: the caller caches the
/// result per agent (Cut 73) so the per-create resolution is a cached-handle
/// read after the first creation, not a child-chain walk.
fn fork_function_boilerplate_map() -> Option<Handle<crux::Map>> {
    let entries = function_boilerplate_entries();
    let mut map = crux::canonical_empty_map(None);
    for (atom, attrs) in entries {
        map = map.get_or_create_child(PropertyKey::String(*atom), *attrs)?;
    }
    Some(map)
}

/// The per-agent cached ordinary-function boilerplate shape (Cut 73): fork
/// once and keep the handle in the roots (traced), so every later
/// `register_function` skips the child-chain walk.
fn function_boilerplate_map(agent: &mut Agent) -> Option<Handle<crux::Map>> {
    if let Some(map) = agent.roots.function_boilerplate_map.get() {
        return Some(map);
    }
    // The fork allocates, so it runs with no guard on the table.
    let map = fork_function_boilerplate_map();
    agent.roots.function_boilerplate_map.set(map);
    map
}

/// SetFunctionLength + SetFunctionName as ONE shape adoption: pre-fork the
/// constant (key, attrs) shape and write the field values in place, instead
/// of 2 sequential `fresh_data_define_attrs` calls each paying the
/// transition/interning/RefCell machinery on the fresh object (~100-140ns per
/// key, measured 2026-09-08). Returns false when the shape cannot be forked
/// or adopted; the caller then runs the sequential defines (identical result).
fn set_function_properties_batched(
    agent: &mut Agent,
    function: &Handle<Function>,
    params: &[BindingElement],
    name: Option<&JsString>,
) -> bool {
    let Some(map) = function_boilerplate_map(agent) else {
        return false;
    };
    // An anonymous function's `name` is `""`, which is the same string for
    // every closure in the program: one boxed value serves them all.
    let name_value = match name {
        Some(name) => Value::String(Handle::new(name.clone())),
        None => agent.empty_string_value(),
    };
    let values = [Value::Number(function_length(params) as f64), name_value];
    function.object.adopt_vector_free_fields(map, &values)
}

/// IsAnonymousFunctionDefinition (spec 14.1.9): a FunctionExpression without
/// a name, an ArrowFunction, or a ClassExpression without a name. Such
/// definitions receive their name from the surrounding binding or property
/// via SetFunctionName.
pub fn is_anonymous_function_definition(expr: &syntax::ast::Expr) -> bool {
    match &expr.kind {
        ExprKind::Function(f) => f.name.is_none(),
        ExprKind::Arrow { .. } => true,
        ExprKind::Class(c) => c.name.is_none(),
        // spec 13.2.1: a parenthesized expression defers to its inner
        // expression, so `(function () {})` is an anonymous function
        // definition (but `(0, function () {})` is not).
        ExprKind::Paren(inner) => is_anonymous_function_definition(inner),
        _ => false,
    }
}

/// The name property of a `export default function/class`: the synthesized
/// `*default*` binding name is renamed to "default" (spec 15.2.3.11
/// InitializeBoundName renames via SetFunctionName). Other names pass
/// through unchanged.
pub(crate) fn default_binding_display_name(name: Option<JsString>) -> Option<JsString> {
    // `*default*` in UTF-16. Comparing the slice rather than building the
    // literal keeps this allocation- and encode-free: it runs once per named
    // function creation, where the previous `JsString::from_utf8("*default*")`
    // encoded nine units before it could reject the common case.
    const DEFAULT_EXPORT: [u16; 9] = [42, 100, 101, 102, 97, 117, 108, 116, 42];
    name.map(|text| {
        if text.as_slice() == DEFAULT_EXPORT {
            JsString::from_utf8("default")
        } else {
            text
        }
    })
}

/// SetFunctionName (spec 10.2.11): redefine the `name` own data property of
/// a function value. Fresh ECMAScript functions carry a `""` placeholder
/// name; a non-empty own `name` (a static `name` element on a class
/// constructor, which wins over the surrounding binding per
/// ClassDefinitionEvaluation) must not be overwritten. The own descriptor is
/// inspected rather than the value so a static accessor named `name` is never
/// executed. `prefix` ("get"/"set") is joined with a space per spec step 3.
pub fn set_function_name(
    function: &Value,
    name: &JsString,
    prefix: Option<&str>,
) -> Result<(), JsError> {
    // The name box below is an allocation; `function` is a borrowed Rust
    // local that must survive it.
    let mut roots = crux::heap::RootScope::new();
    roots.root(function);
    if !function_name_is_placeholder(function)? {
        return Ok(());
    }
    let name = match prefix {
        Some(prefix) => JsString::from_utf8(&format!("{prefix} {}", name.to_string_lossy())),
        None => name.clone(),
    };
    define_function_name(function, Value::String(Handle::new(name)))
}

/// [`set_function_name`] with the name's boxed value in hand. The hot naming
/// sites (an assignment's and an object-literal key's NamedEvaluation) spell a
/// compile-time atom, whose box the agent caches — boxing it once per closure
/// was an allocation on the closure-creation path.
pub fn set_function_name_value(function: &Value, name_value: Value) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root(function);
    roots.root_value(name_value);
    if !function_name_is_placeholder(function)? {
        return Ok(());
    }
    define_function_name(function, name_value)
}

/// Whether SetFunctionName may rename `function` (spec 15.2.3.10 step 1: only a
/// function whose own `name` is still the `""` placeholder, or which has none at
/// all). The own descriptor is inspected rather than the value so a static
/// accessor named `name` is never executed, and a non-empty own `name` (a static
/// `name` element on a class constructor, which wins over the surrounding
/// binding per ClassDefinitionEvaluation) is left alone.
fn function_name_is_placeholder(function: &Value) -> Result<bool, JsError> {
    let ValueKind::Function(function) = function.kind() else {
        return Ok(false);
    };
    // A deferred function has no own `name` yet; the pending name is the box's
    // (`define_function_name` updates it in place), and `""`/absent is the
    // placeholder.
    if function.props_pending() {
        return Ok(function.name.as_ref().is_none_or(|name| name.is_empty()));
    }
    let own = function
        .object
        .get_own_property_key(&crux::property::PropertyKey::from_utf8("name"))?;
    Ok(match own {
        None => true,
        Some(crux::object::Property {
            kind: crux::object::PropertyKind::Data { value, .. },
            ..
        }) => value.as_string().is_some_and(|s| s.is_empty()),
        _ => false,
    })
}

fn define_function_name(function: &Value, name_value: Value) -> Result<(), JsError> {
    let ValueKind::Function(mut function) = function.kind() else {
        return Ok(());
    };
    if function.props_pending() {
        // The own `name` is deferred: record the name on the box and let the
        // materialization write it as the property. The box's `name` is a
        // traced edge that may hold a rope pointing at young boxes, so an old
        // box needs the whole-payload barrier.
        if let Some(text) = name_value.as_string() {
            crux::heap::write_barrier_box(&*function);
            function.name = Some(text.as_ref().clone());
            // The record's copy is what a snapshot re-parses, and it is the
            // display name a stack trace would name.
        }
        return Ok(());
    }
    function.define_property(
        &JsString::from_utf8("name"),
        &PropertyDescriptor {
            value: Some(name_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// MakeConstructor (spec 10.2.5): the `prototype` property with a
/// `constructor` back-reference on the supplied prototype object. Arrows and
/// methods skip this; async functions never have a `prototype`.
fn make_constructor(
    function: &Handle<Function>,
    prototype: Handle<JsObject>,
    writable: bool,
    add_constructor_property: bool,
) -> Result<(), JsError> {
    // MakeConstructor (spec 10.2.5) only adds the `constructor` property when
    // it creates the prototype itself; a provided prototype (the generator
    // function's %Generator.prototype%-based object) has no own properties.
    // Cut 66: both appends land on fresh ordinary objects (the prototype was
    // just created; the function has only the length/name boilerplate), so
    // the fast append applies (see `set_function_properties`).
    if add_constructor_property {
        prototype.fresh_data_define_attrs(
            &PropertyKey::from_utf8("constructor"),
            function.self_value(),
            true,
            false,
            true,
        );
    }
    function.object.fresh_data_define_attrs(
        &PropertyKey::from_utf8("prototype"),
        Value::Object(prototype),
        writable,
        false,
        false,
    );
    Ok(())
}

/// Materialize a plain ordinary function's lazy `prototype` (the
/// MakeConstructor deferral in `register_function`): create the prototype
/// object (an ordinary object inheriting %Object.prototype%) and define the
/// function's own `prototype` property (writable, non-enumerable,
/// non-configurable) plus the prototype's `constructor` back-reference —
/// exactly what the eager `make_constructor` path produced at register. A
/// no-op when the function has no pending prototype (already materialized,
/// a builtin, an arrow/method/async/generator — which never defer). Callers
/// observe the own `prototype` property (a read, a write that would define
/// it, `new`, `instanceof`, own-key enumeration, a descriptor access, a
/// delete, or a redefine) and run this first so the observation sees the
/// real spec descriptor instead of an absent property.
pub(crate) fn ensure_function_prototype(
    agent: &mut Agent,
    function: &Handle<Function>,
) -> Result<(), JsError> {
    // `prototype` must inherit the intrinsic of the function's OWN realm,
    // not the calling realm (a cross-realm construct reads
    // `new_target.prototype` through the constructor's realm —
    // proto-from-ctor-realm-prototype.js). The realm is copied out in the
    // same borrow that tests the flag, so the record is free while the
    // materialize allocates.
    let Some(realm) = agent
        .ecma_function(&function.id())
        .and_then(|data| data.prototype_pending.then_some(data.realm))
    else {
        return Ok(());
    };
    let proto = realm
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let prototype = crux::object::JsObject::ordinary_object_create(proto);
    // `make_constructor` defines `function.prototype` and
    // `prototype.constructor`, both of which can allocate while `prototype` is
    // only a Rust local. Under precise roots a `--gc-stress` collection in that
    // window sweeps it, and the function (and the canonical map keyed by it)
    // then point at a recycled slot — the `Function -> JsObject` and
    // `Map -> JsObject` audit misses.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(prototype);
    make_constructor(function, prototype, true, true)?;
    let Some(mut data) = agent.ecma_function_mut(&function.id()) else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Function body is not registered".into(),
        ));
    };
    data.prototype_pending = false;
    Ok(())
}

/// Materialize a plain ordinary function's or arrow's deferred boilerplate own
/// properties: SetFunctionLength + SetFunctionName plus (for a sloppy ordinary
/// function) AddRestrictedFunctionProperties — the trio `register_function`
/// used to run for every closure. The values derive from the record (`params`,
/// strictness and kind flags) and the box (`name`, which SetFunctionName
/// updates while the properties are still pending), so creation only stores
/// them. A no-op when nothing is pending.
pub(crate) fn ensure_function_properties(
    agent: &mut Agent,
    function: &Handle<Function>,
) -> Result<(), JsError> {
    if !function.props_pending() {
        return Ok(());
    }
    // Copied out in one borrow: the adoption below allocates (the name box,
    // the empty string's box) and must not run with the record table borrowed.
    //
    // `legacy` is the old AddRestrictedFunctionProperties predicate: a SLOPPY
    // ordinary function gets the own `caller`/`arguments` pair. Those are
    // accessors now (`define_legacy_accessors`), so `f.arguments` serves the
    // web-legacy value instead of a fixed undefined.
    let Some((legacy, params)) = agent.ecma_function(&function.id()).map(|data| {
        (
            data.this_mode == ThisMode::Sloppy
                && !data.is_method
                && !data.is_async
                && !data.is_generator,
            data.params.clone(),
        )
    }) else {
        // A function box with no record is a builtin. A promise resolving
        // function deferred its boilerplate (see `create_resolving_functions`):
        // CreateResolvingFunctions fixes its `length` (1) and `name` (""). Any
        // other host-made box has nothing to materialize from, so the flag is
        // left alone rather than guessed at.
        if function.resolver().is_some() {
            define_builtin_boilerplate(function, 1, function.name.clone())?;
            function.object.bump_generation();
            function.set_props_pending(false);
        }
        return Ok(());
    };
    let name = function.name.clone();
    if !set_function_properties_batched(agent, function, &params, name.as_ref()) {
        define_function_boilerplate(function, &params, name.as_ref())?;
    }
    if legacy {
        define_legacy_accessors(agent, function)?;
    }
    // The object may have been read before this (the compiled chain probe
    // re-validates against the receiver's generation), and own properties just
    // appeared, so the mutation bump is the invalidation those cells need.
    function.object.bump_generation();
    function.set_props_pending(false);
    Ok(())
}

/// The own `caller`/`arguments` pair of a sloppy ordinary function (the
/// legacy restricted properties). They are accessors, not V8's data
/// properties: the getters serve the web-legacy values from the running
/// activation (`arguments` is the live arguments object, `caller` the calling
/// function or null), and the setter ignores a sloppy write, which is what a
/// non-writable data property does there. `%Function.prototype%` keeps the
/// `%ThrowTypeError%` pair for every other receiver.
fn define_legacy_accessors(agent: &mut Agent, function: &Handle<Function>) -> Result<(), JsError> {
    use crate::builtins::function::{
        LEGACY_ARGUMENTS, LEGACY_ARGUMENTS_SET, LEGACY_CALLER, LEGACY_CALLER_SET,
    };
    let realm = agent.current_realm()?;
    for (name, get_key, set_key) in [
        ("caller", LEGACY_CALLER, LEGACY_CALLER_SET),
        ("arguments", LEGACY_ARGUMENTS, LEGACY_ARGUMENTS_SET),
    ] {
        // A realm built before the Function intrinsics exist (a host's minimal
        // bootstrap, a snapshot restore) leaves the prototype's
        // %ThrowTypeError% pair in charge rather than failing the create.
        let (Some(getter), Some(setter)) =
            (realm.intrinsics.get(get_key), realm.intrinsics.get(set_key))
        else {
            return Ok(());
        };
        function.object.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(getter),
                set: Some(setter),
                enumerable: Some(false),
                configurable: Some(false),
            },
        )?;
    }
    Ok(())
}

/// Define a deferred builtin's boilerplate own properties, in creation order
/// (`length`, then `name`): the same descriptors `create_builtin` writes, for a
/// box that carried the values until its first own-property observation.
fn define_builtin_boilerplate(
    function: &Handle<Function>,
    length: u64,
    name: Option<JsString>,
) -> Result<(), JsError> {
    function.define_property(
        &JsString::from_utf8("length"),
        &PropertyDescriptor {
            value: Some(Value::Number(length as f64)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    if let Some(name) = name {
        function.define_property(
            &JsString::from_utf8("name"),
            &PropertyDescriptor {
                value: Some(Value::String(Handle::new(name))),
                writable: Some(false),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    Ok(())
}

/// Define the boilerplate own properties structurally: the fallback when the
/// pre-forked shape cannot be adopted (the object is no longer the fresh empty
/// shape, e.g. a host defined something on it). Same descriptors the batch
/// writes: `length`/`name` writable:false enumerable:false configurable:true.
fn define_function_boilerplate(
    function: &Handle<Function>,
    params: &[BindingElement],
    name: Option<&JsString>,
) -> Result<(), JsError> {
    let length = PropertyDescriptor {
        value: Some(Value::Number(function_length(params) as f64)),
        writable: Some(false),
        get: None,
        set: None,
        enumerable: Some(false),
        configurable: Some(true),
    };
    let name = PropertyDescriptor {
        value: Some(Value::String(Handle::new(match name {
            Some(text) => text.clone(),
            None => JsString::from_utf8(""),
        }))),
        writable: Some(false),
        get: None,
        set: None,
        enumerable: Some(false),
        configurable: Some(true),
    };
    let properties = vec![("length", length), ("name", name)];
    for (key, descriptor) in properties {
        let key = PropertyKey::from_utf8(key);
        if !function.object.define_property_key(&key, &descriptor)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot define a function's own properties".into(),
            ));
        }
    }
    Ok(())
}

/// Materialize the deferred boilerplate own properties of a function's object
/// part before an operation that ADDS an own property to it. The boilerplate
/// must keep its creation-order position ahead of the new key (own-key order is
/// observable), and a write of one of those names must not create a fresh
/// property in place of the pending one. A no-op for anything that is not a
/// function's object part, and for a function whose properties are defined.
pub(crate) fn ensure_deferred_before_structural(
    agent: &mut Agent,
    obj: &crux::object::JsObject,
) -> Result<(), JsError> {
    if let Some(function) = obj.function_self.get() {
        ensure_function_properties(agent, &function)?;
    }
    Ok(())
}

/// The lazy-own-property barrier for an own-property observation of `key` on
/// `obj` (the object part of a language value): when the key names a property
/// the engine keeps deferred — `prototype`, or the boilerplate
/// `length`/`name`/`caller`/`arguments` — materialize it first. A cheap miss:
/// the key compare (String keys only) against five interned atoms, then one
/// `function_self` read. Returns whether anything was materialized.
pub(crate) fn maybe_materialize_deferred_own(
    agent: &mut Agent,
    obj: &crux::object::JsObject,
    key: &crux::property::PropertyKey,
) -> Result<bool, JsError> {
    let crux::property::PropertyKey::String(id) = key else {
        return Ok(false);
    };
    let is_prototype = *id == prototype_atom();
    if !is_prototype && !function_prop_atoms().contains(id) {
        return Ok(false);
    }
    let Some(function) = obj.function_self.get() else {
        return Ok(false);
    };
    if is_prototype {
        ensure_function_prototype(agent, &function)?;
    } else {
        ensure_function_properties(agent, &function)?;
    }
    Ok(true)
}

/// The keyed barrier over a language value: like
/// [`maybe_materialize_deferred_own`], resolving the function from a `Value` (a
/// `ValueKind::Function`, or an Object that is a function's object part).
pub(crate) fn maybe_materialize_deferred_value(
    agent: &mut Agent,
    value: &Value,
    key: &crux::property::PropertyKey,
) -> Result<bool, JsError> {
    match value.kind() {
        ValueKind::Function(function) => {
            maybe_materialize_deferred_own(agent, &function.object, key)
        }
        ValueKind::Object(obj) => maybe_materialize_deferred_own(agent, &obj, key),
        _ => Ok(false),
    }
}

/// The keyless form of the barrier: materialize every deferred own property of
/// a function value — the all-own-key enumeration and integrity-level ops
/// (ownKeys, getOwnPropertyNames, freeze/seal/isFrozen) observe the whole own
/// key set, so they need it regardless of which key is addressed.
///
/// Host-facing: a host enumerating own keys has to cross the same barrier, and
/// this is the only way across.
pub fn materialize_deferred_own_value(agent: &mut Agent, value: &Value) -> Result<bool, JsError> {
    match value.kind() {
        ValueKind::Function(function) => {
            // The boilerplate comes first: creation order is `length`, `name`,
            // [`caller`, `arguments`], `prototype`.
            ensure_function_properties(agent, &function)?;
            ensure_function_prototype(agent, &function)?;
            Ok(true)
        }
        ValueKind::Object(obj) => {
            let Some(function) = obj.function_self.get() else {
                return Ok(false);
            };
            ensure_function_properties(agent, &function)?;
            ensure_function_prototype(agent, &function)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// InstantiateOrdinaryFunctionObject (spec 15.2.4): register a function
/// declaration or expression. `strict` is the enclosing code's strictness,
/// inherited when the body has no directive of its own.
/// The definition kind for OrdinaryFunctionCreate (spec 10.2.1.3): whether
/// the function is a method or accessor (no `prototype` own property), the
/// async/generator flags, and whether it is a class constructor.
#[derive(Debug, Clone, Copy)]
pub struct DefinitionKind {
    pub is_method: bool,
    pub is_async: bool,
    pub is_generator: bool,
    pub is_class_constructor: bool,
}

impl DefinitionKind {
    fn function(is_async: bool, is_generator: bool) -> Self {
        Self {
            is_method: false,
            is_async,
            is_generator,
            is_class_constructor: false,
        }
    }

    fn method(is_async: bool, is_generator: bool) -> Self {
        Self {
            is_method: true,
            is_async,
            is_generator,
            is_class_constructor: false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn instantiate_function(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    enclosing_strict: bool,
    outer_chain: OuterChain,
    per_iteration_chain: PerIterationChain,
    named_expression: bool,
    named: Option<JsString>,
    site: Option<&SiteCell>,
) -> Result<Value, JsError> {
    instantiate_function_with_source(
        agent,
        f,
        environment,
        enclosing_strict,
        None,
        outer_chain,
        per_iteration_chain,
        named_expression,
        named,
        site,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn instantiate_function_with_source(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    enclosing_strict: bool,
    source: Option<JsString>,
    outer_chain: OuterChain,
    per_iteration_chain: PerIterationChain,
    named_expression: bool,
    named: Option<JsString>,
    site: Option<&SiteCell>,
) -> Result<Value, JsError> {
    let _total = phases::enter(phases::TOTAL);
    phases::count_call();
    {
        let _phase = phases::enter(phases::OVERHEAD);
    }
    let template = site.and_then(|cell| cell.get().cloned());
    let (source_info, body, params, body_strict) = match template.as_deref() {
        Some(template) => (
            template.source_info.clone(),
            template.body.clone(),
            template.params.clone(),
            Some(template.body_strict),
        ),
        None => {
            let source_info = {
                let _phase = phases::enter(phases::SOURCE_INFO);
                match source {
                    Some(slice) => {
                        // A caller-supplied slice (a module declaration's own text, a
                        // snapshot restore): its body spans run past the slice when it has
                        // nested closures, so the enclosing text is still the full one
                        // when a frame carries it.
                        Some(source_info_with_slice(agent, f.span, slice))
                    }
                    None => shared_source_info(
                        agent,
                        f as *const syntax::ast::Function as usize,
                        f.span,
                    ),
                }
            };
            let site_source = source_info
                .as_ref()
                .and_then(|info| info.site())
                .or_else(|| site_source(agent, f.span));
            let body = {
                let _phase = phases::enter(phases::BODY);
                shared_function_body_at(agent, f, site_source)
            };
            let params = {
                let _phase = phases::enter(phases::PARAMS);
                shared_params(&body, &f.params)
            };
            (source_info, body, params, None)
        }
    };
    let value = {
        let _phase = phases::enter(phases::CALL_REGISTER);
        register_function(
            agent,
            default_binding_display_name(named.or_else(|| f.name.map(crux::lookup))),
            params,
            body,
            environment,
            enclosing_strict,
            DefinitionKind::function(f.is_async, f.is_generator),
            source_info,
            None,
            body_strict,
            outer_chain,
            per_iteration_chain,
            named_expression,
            site,
            template,
        )?
    };
    // The chain rides on the record now, so what is left of the caller's tail
    // is the return itself; the phase stays so the instrument's shape and the
    // per-phase table keep meaning.
    let _tail = phases::enter(phases::TAIL);
    Ok(value)
}

/// Instantiate a function declaration or expression whose body AST is shared
/// across instantiations of the same parse node: two closures from the same
/// factory share the site nodes, so the template-object cache keys by node
/// identity hold (cache-different-functions-same-site.js). The shared body is
/// immutable, so reentrancy is safe. The key carries the node's span and the
/// identity of the text the span is written in (`site_source`): raw node
/// addresses are reused after a parse is dropped, and distinct parses of
/// same-length sources (e.g. two modules whose functions sit at identical
/// offsets) can otherwise collide on (address, realm, span) alone.
pub fn shared_function_body(
    agent: &Agent,
    f: &syntax::ast::Function,
    source: Option<&JsString>,
) -> std::rc::Rc<Block> {
    let site = source
        .map(|source| SiteSource {
            key: source_site_identity(source),
            text: source.clone(),
        })
        .or_else(|| site_source(agent, f.span));
    shared_function_body_at(agent, f, site)
}

/// `shared_function_body` with the site already resolved (`SourceInfo` carries
/// it), so a cached site does not resolve its own text on every closure. The
/// stored entry keeps the text it keyed on, which is the other half of what
/// makes a `Flat` source's address a sound key: the entry pins the `Arc`.
fn shared_function_body_at(
    agent: &Agent,
    f: &syntax::ast::Function,
    site: Option<SiteSource>,
) -> std::rc::Rc<Block> {
    let realm = agent
        .current_realm()
        .map(|realm| crux::handle::Handle::as_ptr(realm) as usize)
        .unwrap_or(0);
    let key = (
        f as *const syntax::ast::Function as usize,
        realm,
        f.span.start as usize,
        f.span.end as usize,
        site.as_ref().map(|site| site.key).unwrap_or(0),
    );
    FUNCTION_BODY_CACHE.with(|cache| {
        if let Some((body, _)) = cache.borrow().get(&key) {
            return body.clone();
        }
        let body = std::rc::Rc::new(f.body.clone());
        let pin = site.map(|site| site.text);
        cache.borrow_mut().insert(key, (body.clone(), pin));
        body
    })
}

/// The site's shared source texts (Stage B): the own slice
/// (`Function.prototype.toString`) and the enclosing text the body's spans
/// index into. Caching them per site turns the per-closure `span_slice`
/// allocation into one allocation for the site's first closure. The key
/// mirrors `shared_function_body`'s: raw node addresses are reused after a
/// parse is dropped, so the span and the text's identity disambiguate them
/// (`source_site_identity`).
fn shared_source_info(
    agent: &Agent,
    node: usize,
    span: crux::Span,
) -> Option<std::rc::Rc<SourceInfo>> {
    let (start, end) = (span.start, span.end);
    // Fast path: a closure created in a loop resolves the same site on every
    // iteration, and the work below (walk the context stack, clone the text,
    // build the key, probe `SOURCE_INFO_CACHE`) is what the closure path spends
    // in its `source_info` phase. The memo is keyed by the running context's
    // text address and the span, which is the same identity `SOURCE_INFO_CACHE`
    // uses, and every entry pins the text it names, so a recycled address cannot
    // serve the wrong slice.
    let running = running_source_identity(agent);
    if let Some(text_id) = running
        && let Some(info) = memo_get(text_id, start, end)
    {
        return Some(info);
    }
    let text = enclosing_source(agent, span)?;
    let realm = agent
        .current_realm()
        .map(|realm| crux::handle::Handle::as_ptr(realm) as usize)
        .unwrap_or(0);
    let source_key = source_site_identity(&text);
    let key = (node, realm, start as usize, end as usize, source_key);
    let resolved = SOURCE_INFO_CACHE.with(|cache| {
        if let Some(info) = cache.borrow().get(&key) {
            return info.clone();
        }
        let slice = JsString::from_utf16(&text.as_slice()[start as usize..end as usize]);
        // The cache outlives every record and is not traced, so a non-leaf text
        // (`ConsString`/`Rope`/`Sliced`) would leave arena handles dangling in
        // it. Materialise a leaf once; script and module texts are already
        // leaves.
        let full = if matches!(&*text, JsString::Flat(_) | JsString::Small { .. }) {
            text.clone()
        } else {
            std::rc::Rc::new(JsString::from_utf16(text.as_slice()))
        };
        let info = std::rc::Rc::new(SourceInfo {
            slice: Some(slice),
            full: Some(full),
            start,
            key: source_key,
        });
        cache.borrow_mut().insert(key, info.clone());
        info
    });
    if let Some(text_id) = running {
        memo_put(text_id, start, end, &resolved);
    }
    Some(resolved)
}

/// The address of the running context's own source, when it is a leaf that can be
/// named by one. `None` for a frame with no text (the realm bootstrap, a
/// synthesized body) and for the forms that have no stable base, which take the
/// full resolution.
fn running_source_identity(agent: &Agent) -> Option<usize> {
    agent.roots.execution_context_stack.with(|stack| {
        let source = stack.last()?.source.as_deref()?;
        match source {
            JsString::Flat(units) if !units.is_empty() => Some(units.as_ptr() as usize),
            _ => None,
        }
    })
}

type SiteMemoEntry = (usize, u32, u32, std::rc::Rc<SourceInfo>);

thread_local! {
    /// The last few site resolutions, direct-mapped. Small on purpose: a loop's
    /// closures come from a handful of sites, and a miss only costs the
    /// resolution it was going to do anyway.
    static SITE_MEMO: std::cell::RefCell<[Option<SiteMemoEntry>; 8]> =
        std::cell::RefCell::new(std::array::from_fn(|_| None));
}

fn memo_slot(text: usize, start: u32, end: u32) -> usize {
    let mixed = text.rotate_left(17) ^ ((u64::from(start) << 32) | u64::from(end)) as usize;
    mixed & 7
}

fn memo_get(text: usize, start: u32, end: u32) -> Option<std::rc::Rc<SourceInfo>> {
    SITE_MEMO.with(|memo| {
        let slot = memo_slot(text, start, end);
        let entry = memo.borrow()[slot].clone()?;
        (entry.0 == text && entry.1 == start && entry.2 == end).then_some(entry.3)
    })
}

fn memo_put(text: usize, start: u32, end: u32, info: &std::rc::Rc<SourceInfo>) {
    SITE_MEMO.with(|memo| {
        let slot = memo_slot(text, start, end);
        memo.borrow_mut()[slot] = Some((text, start, end, info.clone()));
    });
}

type SourceInfoKey = (usize, usize, usize, usize, usize);

/// A cheap combining hasher for the function-site caches. Their keys are
/// tuples of node pointers, spans and a source hash — all already well mixed
/// — and the default SipHash costs more than the lookup itself on the
/// per-closure path. Unlike an identity hasher every word is folded in: the
/// node/span/realm fields are what keep a reused address from colliding.
#[derive(Default)]
pub(crate) struct SiteHasher(u64);

impl std::hash::Hasher for SiteHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.mix(u64::from(byte));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.mix(u64::from(n));
    }
    fn write_u16(&mut self, n: u16) {
        self.mix(u64::from(n));
    }
    fn write_u32(&mut self, n: u32) {
        self.mix(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        self.mix(n);
    }
    fn write_usize(&mut self, n: usize) {
        self.mix(n as u64);
    }
}

impl SiteHasher {
    #[inline]
    fn mix(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

type SiteHashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<SiteHasher>>;

thread_local! {
    static SOURCE_INFO_CACHE: std::cell::RefCell<SiteHashMap<SourceInfoKey, std::rc::Rc<SourceInfo>>> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// `SourceInfo` for a caller-provided slice (a module declaration, a snapshot
/// restore, an accessor): the enclosing text the body's spans index into when
/// a frame carries it, else the slice itself (a body parsed from its own
/// text). Not cached — these callers do not instantiate in loops.
fn source_info_with_slice(
    agent: &Agent,
    span: crux::Span,
    slice: JsString,
) -> std::rc::Rc<SourceInfo> {
    let full = enclosing_source(agent, span).or_else(|| Some(std::rc::Rc::new(slice.clone())));
    let key = source_site_identity(full.as_deref().unwrap_or(&slice));
    std::rc::Rc::new(SourceInfo {
        slice: Some(slice),
        full,
        start: span.start,
        key,
    })
}

/// The engine's identity for a piece of source text: the hash a breakpoint
/// names so it cannot fire in another script (`.notes/chromium-facade.md`
/// section 14.4). Derived from the text, so the same text is the same identity
/// however many times it is handed over, which is also why a host does not have
/// to keep a registry of them.
pub(crate) fn source_identity(source: &JsString) -> u64 {
    fnv1a_units(source.as_slice()) as u64
}

/// The source text a span refers to: the innermost enclosing execution context
/// that carries a source covering the span.
///
/// The running context's own source is the common case — every frame a call
/// pushes now carries the text its own code was parsed from — and the search
/// widens outward for the contexts that have none: the realm's bootstrap
/// context, a synthesized body, and a frame whose code the engine never held
/// text for. The source is not cosmetic: it decides
/// FunctionBodyContainsUseStrict's raw-text check (a cooked-but-not-raw
/// `'use strict'` is not a directive), `Function.prototype.toString` for every
/// closure the body creates, and the body-cache key `source_hash_at` derives.
/// The script a node belongs to is the innermost frame whose source covers the
/// span.
fn enclosing_source(agent: &Agent, span: crux::Span) -> Option<std::rc::Rc<JsString>> {
    let (start, end) = (span.start as usize, span.end as usize);
    if start >= end {
        return None;
    }
    agent.roots.execution_context_stack.with(|stack| {
        stack
            .iter()
            .rev()
            .filter_map(|context| context.source.as_ref())
            .find(|source| end <= source.len())
            .cloned()
    })
}

/// The text a site's spans are offsets into, with the identity its caches key
/// it by. Every cache entry taken from a `SiteSource` stores `text`, so a
/// `Flat` source's address cannot be recycled while an entry keys on it.
struct SiteSource {
    text: JsString,
    key: usize,
}

/// The identity of a piece of source text, used as the fifth field of every
/// site-cache key.
///
/// For a `Flat` source it is the allocation base of the `Arc` buffer — shared by
/// every clone, so the same text always yields the same address and a different
/// parse always yields a different one. That is the property the content hash
/// was standing in for: raw node addresses are reused after a parse is dropped,
/// so a key of (node, realm, span) alone can serve one parse's body to another.
/// An address is only sound because the entry holding a key also holds the text
/// (`SiteSource::text`), pinning the `Arc`; without that pin the buffer would be
/// freed with the parse and the next parse's text could land on the same
/// address. The forms with no stable base keep the hash: `Small` is inline in
/// its box, and a rope's buffer is materialized only on a miss.
fn source_site_identity(text: &JsString) -> usize {
    match text {
        JsString::Flat(units) if !units.is_empty() => units.as_ptr() as usize,
        _ => fnv1a_units(text.as_slice()),
    }
}

/// The `SiteSource` a span is written in. The identity is what removes the
/// per-closure `source_info` phase (230 of ~840 cycles per closure,
/// `.notes/register-tier-plan.md` §4 A0a): the old key hashed the whole source
/// slice on every instantiation. A `None` would leave the key with only raw
/// addresses (the AST node and the realm box), which recur across parses in one
/// process: two same-span sites would then share one body and run the wrong
/// code.
fn site_source(agent: &Agent, span: crux::Span) -> Option<SiteSource> {
    let text = enclosing_source(agent, span)?;
    let key = source_site_identity(&text);
    Some(SiteSource {
        text: JsString::clone(&text),
        key,
    })
}

/// FNV-1a over UTF-16 code units, narrowed to `usize`. The 64-bit basis and
/// prime would overflow a 32-bit `usize` (wasm32), so the hash is computed
/// at `u64` width first; the low bits stay well mixed on 32-bit targets.
fn fnv1a_units(units: &[u16]) -> usize {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &unit in units {
        hash ^= unit as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as usize
}

type FunctionBodyKey = (usize, usize, usize, usize, usize);

type FunctionBodyCache = SiteHashMap<FunctionBodyKey, (std::rc::Rc<Block>, Option<JsString>)>;

thread_local! {
    static FUNCTION_BODY_CACHE: std::cell::RefCell<FunctionBodyCache> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// The site's shared params slice (Cut 64): every closure from the same
/// declaration site shares one `Rc<[BindingElement]>` instead of cloning the
/// param list per instantiation. The shared body `Rc<Block>` (from
/// `shared_function_body`/`shared_arrow_body`/`shared_accessor_body`) is the
/// canonical site identity, and the body caches are unbounded — the block
/// is never dropped, so its pointer is never reused — making the pointer a
/// sound key. The one non-cached block, the default constructor's synthetic
/// empty one, always carries empty params, so a reused address (a dropped
/// default-ctor block) would serve the same empty params.
pub(crate) fn shared_params(
    body: &std::rc::Rc<Block>,
    params: &[BindingElement],
) -> std::rc::Rc<[BindingElement]> {
    let key = std::rc::Rc::as_ptr(body) as usize;
    PARAMS_CACHE.with(|cache| {
        if let Some(shared) = cache.borrow().get(&key) {
            return shared.clone();
        }
        let shared: std::rc::Rc<[BindingElement]> = std::rc::Rc::from(params.to_vec());
        cache.borrow_mut().insert(key, shared.clone());
        shared
    })
}

type ParamsCache = std::collections::HashMap<
    usize,
    std::rc::Rc<[BindingElement]>,
    std::hash::BuildHasherDefault<crate::agent::MixHasher>,
>;

thread_local! {
    static PARAMS_CACHE: std::cell::RefCell<ParamsCache> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// The shared body `Rc<Block>` for an arrow site (Cut 43): the ArrowBody
/// node identity is stable — the compiled `Step::CreateArrow` or the walked
/// AST holds it — so every closure from the site shares one Block, mirroring
/// `shared_function_body`. The expression form is wrapped in a synthetic
/// `return` block once; the key carries the node's span and source hash so
/// raw node addresses reused after a parse is dropped cannot collide.
pub fn shared_arrow_body(agent: &Agent, body: &syntax::ast::ArrowBody) -> std::rc::Rc<Block> {
    let realm = agent
        .current_realm()
        .map(|realm| crux::handle::Handle::as_ptr(realm) as usize)
        .unwrap_or(0);
    let (node, span) = match body {
        ArrowBody::Expr(expr) => (expr.as_ref() as *const Expr as usize, expr.span),
        ArrowBody::Block(block) => (block as *const Block as usize, block.span),
    };
    let site = site_source(agent, span);
    let key = (
        node,
        realm,
        span.start as usize,
        span.end as usize,
        site.as_ref().map(|site| site.key).unwrap_or(0),
    );
    ARROW_BODY_CACHE.with(|cache| {
        if let Some((block, _)) = cache.borrow().get(&key) {
            return block.clone();
        }
        let block: std::rc::Rc<Block> = match body {
            ArrowBody::Expr(expr) => {
                let span = expr.span;
                std::rc::Rc::new(Block {
                    stmts: vec![Stmt {
                        span,
                        kind: StmtKind::Return(Some((**expr).clone())),
                    }],
                    span,
                })
            }
            ArrowBody::Block(block) => std::rc::Rc::new(block.clone()),
        };
        let pin = site.map(|site| site.text);
        cache.borrow_mut().insert(key, (block.clone(), pin));
        block
    })
}

type ArrowBodyKey = (usize, usize, usize, usize, usize);

type ArrowBodyCache = SiteHashMap<ArrowBodyKey, (std::rc::Rc<Block>, Option<JsString>)>;

thread_local! {
    static ARROW_BODY_CACHE: std::cell::RefCell<ArrowBodyCache> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// The shared body `Rc<Block>` for an accessor site (a getter/setter — the
/// `Block` the parse tree owns, so its node identity is stable across
/// instantiations), mirroring `shared_function_body`: every accessor from
/// the site shares one Block, so the compiled IR + JIT code compile once
/// per site instead of per instantiation (an accessor created inside a loop
/// would otherwise recompile per iteration, exactly like the Cut 43
/// function/arrow trap). The key carries the node's span and source hash so
/// raw node addresses reused after a parse is dropped cannot collide.
pub fn shared_accessor_body(agent: &Agent, body: &Block) -> std::rc::Rc<Block> {
    let realm = agent
        .current_realm()
        .map(|realm| crux::handle::Handle::as_ptr(realm) as usize)
        .unwrap_or(0);
    let site = site_source(agent, body.span);
    let key = (
        body as *const Block as usize,
        realm,
        body.span.start as usize,
        body.span.end as usize,
        site.as_ref().map(|site| site.key).unwrap_or(0),
    );
    ACCESSOR_BODY_CACHE.with(|cache| {
        if let Some((block, _)) = cache.borrow().get(&key) {
            return block.clone();
        }
        let block = std::rc::Rc::new(body.clone());
        let pin = site.map(|site| site.text);
        cache.borrow_mut().insert(key, (block.clone(), pin));
        block
    })
}

type AccessorBodyKey = (usize, usize, usize, usize, usize);

type AccessorBodyCache = SiteHashMap<AccessorBodyKey, (std::rc::Rc<Block>, Option<JsString>)>;

thread_local! {
    static ACCESSOR_BODY_CACHE: std::cell::RefCell<AccessorBodyCache> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// Instantiate a method definition (object literal `m() {}` and class
/// methods): an ordinary function with no `prototype` own property and no
/// name until SetFunctionName; [[HomeObject]] is attached by `make_method`.
pub fn instantiate_method(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    enclosing_strict: bool,
) -> Result<Value, JsError> {
    let source_info = shared_source_info(agent, f as *const syntax::ast::Function as usize, f.span);
    let site = source_info
        .as_ref()
        .and_then(|info| info.site())
        .or_else(|| site_source(agent, f.span));
    let body = shared_function_body_at(agent, f, site);
    let params = shared_params(&body, &f.params);
    register_function(
        agent,
        None,
        params,
        body,
        environment,
        enclosing_strict,
        DefinitionKind::method(f.is_async, f.is_generator),
        source_info,
        None,
        None,
        Vec::new().into(),
        PerIterationChain::default(),
        false,
        None,
        None,
    )
}

/// The accessor form of OrdinaryFunctionCreate (spec 15.4.3 getters and
/// setters): an ordinary function with no `prototype` and no name until
/// SetFunctionName.
///
/// `source` is the accessor definition's own text (`get key() { … }`), which the
/// spec gives it as `[[SourceText]]` — so a getter's
/// `Function.prototype.toString` answers its source, and the snapshot format can
/// carry it by the same record a method uses. It is a parameter rather than a
/// `capture_source` here because the callers differ in where they get it: the AST
/// sites pass `capture_source(agent, span)` with the span the parser records, and
/// the snapshot's rebuild passes the text its record already carries (the class
/// constructor's shape, for the same reason).
pub fn instantiate_accessor(
    agent: &mut Agent,
    params: Vec<BindingElement>,
    body: &Block,
    environment: EnvRef,
    enclosing_strict: bool,
    source: Option<JsString>,
) -> Result<Value, JsError> {
    // Cut 48: the body `Rc` is shared per site (see `shared_accessor_body`),
    // so the compiled IR + JIT code compile once per getter/setter site
    // instead of per instantiation.
    let body = shared_accessor_body(agent, body);
    let params = shared_params(&body, &params);
    let source_info = source.map(|slice| source_info_with_slice(agent, body.span, slice));
    register_function(
        agent,
        None,
        params,
        body,
        environment,
        enclosing_strict,
        DefinitionKind::method(false, false),
        source_info,
        None,
        None,
        Vec::new().into(),
        PerIterationChain::default(),
        false,
        None,
        None,
    )
}

/// The class constructor (ClassDefinitionEvaluation steps 8-9): an ordinary
/// function with no `prototype` until MakeConstructor, [[IsClassConstructor]]
/// true (bare calls throw), and the class name as its eventual name.
pub fn instantiate_class_constructor(
    agent: &mut Agent,
    params: std::rc::Rc<[BindingElement]>,
    body: std::rc::Rc<Block>,
    environment: EnvRef,
    enclosing_strict: bool,
    source: Option<JsString>,
) -> Result<Value, JsError> {
    instantiate_class_constructor_with(
        agent,
        params,
        body,
        environment,
        enclosing_strict,
        false,
        source,
    )
}

thread_local! {
    static DEFAULT_CTOR_BODY_BASE: std::rc::Rc<Block> = std::rc::Rc::new(Block {
        stmts: Vec::new(),
        span: crux::Span::new(0, 0),
    });
    static DEFAULT_CTOR_BODY_DERIVED: std::rc::Rc<Block> = std::rc::Rc::new(Block {
        stmts: Vec::new(),
        span: crux::Span::new(0, 0),
    });
}

/// The canonical empty body for a default class constructor. It is pinned in a
/// thread-local so its `Rc` address is stable and never reused: both
/// `compiled_bodies` and `PARAMS_CACHE` key on that address, and a transient
/// (freshly `Rc::new`'d) body there left an entry behind when it was dropped,
/// so a later real body allocated at the reused address served the stale empty
/// compiled body — a default-or-explicit constructor would then skip its
/// `super()`, leaving `this` uninitialized at completion. A base and a derived
/// default constructor get separate pinned bodies so a future change that makes
/// the compiled body depend on the derived flag cannot cross-serve them.
pub(crate) fn default_constructor_body(derived: bool) -> std::rc::Rc<Block> {
    if derived {
        DEFAULT_CTOR_BODY_DERIVED.with(|body| body.clone())
    } else {
        DEFAULT_CTOR_BODY_BASE.with(|body| body.clone())
    }
}

/// Like `instantiate_class_constructor`, marking the synthesized default
/// derived constructor whose [[Construct]] bypasses the iterator protocol.
pub fn instantiate_default_derived_constructor(
    agent: &mut Agent,
    environment: EnvRef,
    enclosing_strict: bool,
    source: Option<JsString>,
) -> Result<Value, JsError> {
    instantiate_class_constructor_with(
        agent,
        std::rc::Rc::from(Vec::<BindingElement>::new()),
        default_constructor_body(true),
        environment,
        enclosing_strict,
        true,
        source,
    )
}

fn instantiate_class_constructor_with(
    agent: &mut Agent,
    params: std::rc::Rc<[BindingElement]>,
    body: std::rc::Rc<Block>,
    environment: EnvRef,
    enclosing_strict: bool,
    default_derived: bool,
    source: Option<JsString>,
) -> Result<Value, JsError> {
    let source_info = source.map(|slice| source_info_with_slice(agent, body.span, slice));
    let function = register_function(
        agent,
        None,
        params,
        body,
        environment,
        enclosing_strict,
        DefinitionKind {
            is_method: true,
            is_async: false,
            is_generator: false,
            is_class_constructor: true,
        },
        source_info,
        None,
        None,
        Vec::new().into(),
        PerIterationChain::default(),
        false,
        None,
        None,
    )?;
    if default_derived
        && let Some(function) = function.as_function()
        && let Some(mut data) = agent.ecma_function_mut(&function.id())
    {
        data.default_derived = true;
    }
    Ok(function)
}

/// MakeMethod (spec 10.2.12): attach the [[HomeObject]] slot that `super`
/// property access resolves through.
pub fn make_method(agent: &mut Agent, function: &Value, home_object: Value) -> Result<(), JsError> {
    let ValueKind::Function(function) = function.kind() else {
        return Ok(());
    };
    let Some(mut data) = agent.ecma_function_mut(&function.id()) else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot set a HomeObject on a non-ECMAScript function".into(),
        ));
    };
    // A static method's and a static block's home object is the class
    // constructor, i.e. a function value, so the edge must cover both kinds:
    // an object-only edge would leave that constructor untraced while the
    // method holds the only reference to it.
    let home_edge = match home_object.kind() {
        ValueKind::Object(object) => Some(object.as_any()),
        ValueKind::Function(function) => Some(function.as_any()),
        _ => None,
    };
    data.home_object = Some(home_object);
    // The GC edge lives on the closure box (see `Function`'s `home_object`
    // field): the record is an Agent root and a traced record edge would pin
    // the home object — and, through its property value, the closure itself —
    // forever.
    function.set_home_object_edge(home_edge);
    Ok(())
}

/// Cut 43: the shared compiled body for a declaration site (`body_key` is
/// the shared body `Rc<Block>` pointer), compiling on first use. The
/// compiled body is a pure function of the site — the record's
/// params/body/strict/outer_chain/per-iteration chain are compile-time
/// constants — so every closure from the site shares one `Rc<CompiledBody>`:
/// the per-body JIT fast pointer stays warm instead of recompiling the IR
/// and machine code per closure.
fn shared_compiled_body(
    agent: &Agent,
    data: &EcmaFunction,
    body_key: usize,
) -> Result<CompiledBodyCacheEntry, JsError> {
    debug_assert_eq!(
        std::rc::Rc::as_ptr(&data.body) as usize,
        body_key,
        "the compile cache is keyed by the record's own body"
    );
    // A hit needs the body the key names to still be alive: the address is an
    // identity only while something holds the `Rc`, and a recycled one would
    // serve a different body this IR (see `CompiledBodyCacheEntry::body`).
    if let Some(entry) = agent.roots.compiled_bodies.borrow().get(&body_key)
        && entry.body.strong_count() > 0
    {
        return Ok(entry.clone());
    }
    let site_id = next_body_site();
    let (compiled, this_writes) = crate::ir::compile_body(data, agent.debug_points(), site_id)?;
    let entry = CompiledBodyCacheEntry {
        compiled: std::rc::Rc::new(compiled),
        this_writes,
        site_id,
        body: std::rc::Rc::downgrade(&data.body),
    };
    agent
        .roots
        .compiled_bodies
        .borrow_mut()
        .insert(body_key, entry.clone());
    Ok(entry)
}

/// The size at which `compiled_bodies` starts reclaiming entries whose shared
/// body is gone. Below it a sweep is not worth the pass; above it the table
/// only grows by genuinely live bodies.
pub(crate) const COMPILED_BODIES_PURGE_AT: usize = 1024;

/// Recompile one registered function's body under the agent's current debug
/// setting and install it on the record (`Agent::set_debug_attached`).
///
/// The compile is a pure function of the record, so the new body differs from
/// the old one only in the debug points. That is why the record's derived
/// verdicts are recomputed by `set_compiled` and the constructor's
/// `this_writes` pattern is NOT re-stored: the pattern is a function of the
/// same source and cannot change.
pub(crate) fn recompile_record(agent: &Agent, id: u64) -> Result<(), JsError> {
    let body_key = {
        let data = agent.ecma_function(&id).ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
        if data.ir.is_none() {
            // Never compiled: nothing to translate, and the next call compiles
            // under the current setting (the site cache was cleared).
            return Ok(());
        }
        std::rc::Rc::as_ptr(&data.body) as usize
    };
    let entry = {
        let data = agent.ecma_function(&id).ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
        shared_compiled_body(agent, &data, body_key)?
    };
    if let Some(mut data) = agent.ecma_function_mut(&id) {
        data.set_compiled(entry.compiled);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn register_function(
    agent: &mut Agent,
    name: Option<JsString>,
    params: std::rc::Rc<[BindingElement]>,
    body: std::rc::Rc<Block>,
    environment: EnvRef,
    enclosing_strict: bool,
    kind: DefinitionKind,
    // The source texts this record carries: the function's own slice and the
    // text its body's spans index into. Resolved by the creation site (see
    // `shared_source_info` / `source_info_with_slice`).
    source_info: Option<std::rc::Rc<SourceInfo>>,
    strict: Option<bool>,
    // The body's own directive-prologue strictness, when the caller already
    // resolved it (the site's first creation) — saves the scan per closure.
    body_strict: Option<bool>,
    outer_chain: OuterChain,
    // The per-iteration head layouts at the creation site. Carried by the
    // record itself: installing it after the insert meant a second
    // `ecma_functions` probe (a random access into a table with one entry per
    // live function) on every closure creation.
    per_iteration_chain: PerIterationChain,
    named_expression: bool,
    // The site's template cache (filled here on the first creation) and the
    // template this call already read, if any.
    site: Option<&SiteCell>,
    template: Option<std::rc::Rc<SiteTemplate>>,
) -> Result<Value, JsError> {
    // `strict` overrides the body-directive check (CreateDynamicFunction
    // computes it against its assembled source, which the running context
    // cannot provide); `enclosing_strict` still forces strictness.
    let tracer = phases::Tracer::begin();
    let _self = tracer.enter(phases::SELF);
    // The caller often passes a freshly created environment (a named function
    // expression's self-binding scope, a per-iteration head) held only by this
    // Rust argument. `Function::new` fires a `--gc-stress` collection before
    // the function's environment edge is stored, and the scope is unreachable
    // then — it would be swept and the edge would dangle (`Function ->
    // EnvRecord` on `app/frame_render`). Root it for the whole registration.
    let mut environment_roots = crux::heap::RootScope::new();
    environment_roots.root_box(environment);
    let (strict, this_mode, body_strict) = {
        let _phase = tracer.enter(phases::STRICT);
        let body_strict = body_strict.unwrap_or_else(|| body_is_strict(agent, &body, None));
        let strict = strict.unwrap_or(body_strict) || enclosing_strict;
        let this_mode = if strict {
            ThisMode::Strict
        } else {
            ThisMode::Sloppy
        };
        (strict, this_mode, body_strict)
    };
    let realm = {
        let _phase = tracer.enter(phases::REALM);
        agent.current_realm()?
    };
    let (private_environment, declaring_script_or_module) = {
        let _phase = tracer.enter(phases::CONTEXT);
        let private_environment = agent.running_context()?.private_environment;
        let declaring_script_or_module = agent
            .running_context()
            .ok()
            .and_then(|context| context.script_or_module.clone());
        (private_environment, declaring_script_or_module)
    };
    // Cut 43: closures from the same declaration site share one compiled
    // body (the `body` Rc is the canonical site identity — see
    // `shared_function_body`), so the IR compile — and the per-body JIT
    // fast pointer it feeds — runs once per site instead of once per
    // closure. The pointer is captured before `body` moves into the record.
    let body_key = std::rc::Rc::as_ptr(&body) as usize;
    // The site-static `Rc`s for the template fill below, taken before they move
    // into the record (three atomic-free bumps, and only on a site's first
    // creation).
    let template_facts = (site.is_some() && template.is_none()).then(|| {
        (
            std::rc::Rc::clone(&body),
            std::rc::Rc::clone(&params),
            source_info.clone(),
        )
    });
    let _record_phase = tracer.enter(phases::RECORD);
    let mut data = EcmaFunction {
        name: name.clone(),
        params: params.clone(),
        body,
        environment,
        this_mode,
        strict,
        home_object: None,
        constructor_kind: ConstructorKind::Base,
        is_class_constructor: kind.is_class_constructor,
        is_method: kind.is_method,
        class_parts: None,
        private_environment,
        default_derived: false,
        realm,
        is_async: kind.is_async,
        is_generator: kind.is_generator,
        class_field_initializer: false,
        script: agent.script_for_new_record(),
        source_info,
        declaring_script_or_module,
        ir: None,

        leaf_inline: false,
        construct_inline: false,
        outer_chain,
        // The per-iteration head layouts at the creation site. Installed
        // BEFORE the shared compile below: the chain is a compile-time
        // constant per body site and `compile_body` resolves captured
        // per-iteration heads (`CapturedIteration`) through it. Installing it
        // afterwards compiled the site's body with an empty chain, so a
        // closure created inside `for (let i ...)` resolved `i` dynamically
        // (`Step::LoadIdent`, an env walk per read) instead of
        // `LoadPerIteration` — which also disqualified the body from ever
        // being a leaf, since `LoadIdent` is not a leaf step.
        per_iteration_chain,
        named_expression,
        // Plain ordinary functions defer MakeConstructor: the own
        // `prototype` property + prototype object are materialized lazily on
        // first observation (see `ensure_function_prototype`).
        prototype_pending: !kind.is_generator && !kind.is_method && !kind.is_async,
    };
    drop(_record_phase);
    // Every body compiles to the step IR; the VM executes ordinary bodies
    // the same way it runs the resumable kinds. The Function is created
    // before the compile: `Function::new` fires a `--gc-stress` collection,
    // and the compiled body's literal `Value`s are only rooted once the
    // record lands in `ecma_functions` — a collection in that window would
    // sweep them (GC-2).
    // Cut 74: the function is born with its kind's [[Prototype]] intrinsic
    // (resolved from the realm cache), so the trailing `set_prototype_of` —
    // a generic cycle scan + generation bump on an object nothing can have
    // observed yet — disappears.
    let function = {
        let _phase = tracer.enter(phases::FUNCTION_NEW);
        let function = Function::new_with_prototype(
            name.clone(),
            function_kind_prototype(&realm, kind.is_generator, kind.is_async),
        );
        // The closure's [[Environment]] rides on the box as a GC edge (the record
        // below keeps the typed handle for the call machinery). It is set before
        // the compile, so a collection in that window - `Function::new` fires one
        // under `--gc-stress` - already sees the environment through the box. A
        // record whose [[Environment]] IS the realm's global environment needs no
        // edge: `Agent::realms` roots the realm and `Realm::trace` walks its
        // `global_env`, and the closure would otherwise re-emit one duplicate root
        // per closure for that one shared box.
        if !environment.ptr_eq(realm.global_env) {
            function.set_environment_edge(Some(environment.as_any()));
        }
        function
    };
    // The function is a Rust local from here until the caller stores the
    // returned value, and every step below allocates (the shared-body
    // compile, the property defines, the generator prototype). Under precise
    // roots a `--gc-stress` major in that window sweeps the box, and the
    // later property writes then land on a recycled slot — observed as a
    // `Function -> JsObject` (and derived `Map -> JsObject`) audit miss on
    // the generator loop. Disengaged in production, so free there.
    let mut function_roots = crux::heap::RootScope::new();
    function_roots.root_box(function);
    // The paired `this_writes` pattern is re-applied to each fresh
    // constructor record below (Cut 43: the compiled body is shared per
    // site, so the pattern is computed once and copied).
    let entry = match template.as_deref() {
        Some(template) => template.compiled.clone(),
        None => {
            let _phase = tracer.enter(phases::COMPILE);
            shared_compiled_body(agent, &data, body_key)?
        }
    };
    let this_writes = entry.this_writes;
    function.set_body_site(entry.site_id);
    note_body_site_label(entry.site_id, name.as_ref(), data.source());
    data.set_compiled(std::rc::Rc::clone(&entry.compiled));
    // The site's first creation resolves and stores the per-site facts; every
    // later closure from the same site reads them instead of re-probing the
    // three thread-local caches, rescanning the directive prologue and
    // re-probing `compiled_bodies`.
    if let (None, Some(cell), Some((body, params, source_info))) =
        (template.as_deref(), site, template_facts)
    {
        cell.fill(SiteTemplate {
            body,
            params,
            source_info,
            body_strict,
            compiled: entry.clone(),
        });
    }
    {
        let _phase = tracer.enter(phases::REGISTER);
        agent.register_ecma_function(function.id(), data);
    }
    // Cut 35 slice 30: store collected `this.*` property writes for
    // constructor store-cache pre-warming in `construct_this_object`.
    {
        let _phase = tracer.enter(phases::PATTERNS);
        crate::ir::store_construct_patterns(agent, function.id(), this_writes);
    }
    // Cut 67: SetFunctionLength + SetFunctionName as ONE pre-forked-shape
    // adoption instead of two sequential boilerplate defines (the shape's
    // (key, attrs) are constant — see `set_function_properties_batched`).
    // Falls back to the sequential defines when the shape cannot be forked.
    // No own `caller`/`arguments`: the %Function.prototype% legacy accessors
    // own the web-legacy behavior for every function kind (see
    // `ensure_function_properties`).
    // Plain ordinary functions and arrows DEFER the boilerplate own
    // properties: the same set whose MakeConstructor is deferred below, whose
    // values all derive from the record. The first own-property observation
    // materializes them (`ensure_function_properties`), so a closure that is
    // only created, stored and called never pays for them.
    let deferred = !kind.is_generator && !kind.is_method && !kind.is_async;
    {
        let _phase = tracer.enter(phases::PROPS);
        if deferred {
            function.set_props_pending(true);
        } else if !set_function_properties_batched(agent, &function, &params, name.as_ref()) {
            set_function_properties(&function, &params, name.as_ref())?;
        }
    }
    // Plain async functions are never constructors and have no `prototype`;
    // generator and async-generator functions *and methods* get a `prototype`
    // that inherits %Generator.prototype% / %AsyncGenerator.prototype%,
    // writable per MakeConstructor's default (spec 15.4.5 GeneratorMethod).
    // Generator functions keep the EAGER path (their prototype feeds the
    // resume machinery and generator creation); a plain ordinary function's
    // MakeConstructor is DEFERRED — the `prototype_pending` flag set in the
    // record above — and materialized on first observation of the own
    // `prototype` property (a read, `new`, `instanceof`, own-key
    // enumeration, descriptor access, delete, or redefine).
    {
        let _phase = tracer.enter(phases::CALLEE_TAIL);
        if kind.is_generator {
            let intrinsic = if kind.is_async {
                "%AsyncGenerator.prototype%"
            } else {
                "%Generator.prototype%"
            };
            let proto = agent
                .current_realm()?
                .intrinsics
                .function_prototype(intrinsic)
                .and_then(|value| crate::context::as_object(&value));
            let prototype = JsObject::ordinary_object_create(proto);
            // Held across `make_constructor`, which defines
            // `function.prototype` and `prototype.constructor` (both can
            // allocate). Without the root the generator's prototype is swept
            // and every map keyed by it dangles — the `Map -> JsObject` audit
            // miss on the generator loop.
            let mut roots = crux::heap::RootScope::new();
            roots.root_box(prototype);
            make_constructor(&function, prototype, true, !kind.is_generator)?;
        }
    }
    // Cut 74: no trailing set_function_prototype — the object was born with
    // its [[Prototype]] (see above).
    drop(_self);
    Ok(Value::Function(function))
}

/// The exact source slice of a definition (Function.prototype.toString),
/// cut from the source text the definition's span refers to (see
/// [`enclosing_source`]). Returns `None` when no enclosing context carries a
/// source covering the span (synthesized/native callables).
pub(crate) fn capture_source(agent: &Agent, span: crux::Span) -> Option<JsString> {
    let source = enclosing_source(agent, span)?;
    Some(span_slice(&source, span))
}

/// The span's own text out of the text it was parsed from. Callers reach this
/// through [`enclosing_source`], whose fit check is what makes the range
/// sound.
fn span_slice(source: &JsString, span: crux::Span) -> JsString {
    JsString::from_utf16(&source.as_slice()[span.start as usize..span.end as usize])
}

/// OrdinaryFunctionCreate step: the [[Prototype]] intrinsic of a function's
/// kind — %Function.prototype% for ordinary functions,
/// %GeneratorFunction.prototype% / %AsyncFunction.prototype% /
/// %AsyncGeneratorFunction.prototype% for the resumable kinds. Cut 74: the
/// creation sites resolve this BEFORE `Function::new_with_prototype`, so the
/// fresh (unobservable) object is born with its prototype and the post-hoc
/// `set_prototype_of` — its generic cycle scan and generation bump — never
/// runs.
fn function_kind_prototype_intrinsic(is_generator: bool, is_async: bool) -> &'static str {
    match (is_generator, is_async) {
        (true, true) => "%AsyncGeneratorFunction.prototype%",
        (true, false) => "%GeneratorFunction.prototype%",
        (false, true) => "%AsyncFunction.prototype%",
        (false, false) => "%Function.prototype%",
    }
}

/// The resolved [[Prototype]] object for a function kind, from the realm's
/// cached intrinsic.
fn function_kind_prototype(
    realm: &crate::realm::Realm,
    is_generator: bool,
    is_async: bool,
) -> Option<Handle<crux::JsObject>> {
    realm
        .intrinsics
        .function_prototype(function_kind_prototype_intrinsic(is_generator, is_async))
        .and_then(|value| crate::context::as_object(&value))
}

/// FunctionBodyContainsUseStrict for a body block (spec 15.2.1).
/// `span_source` is the source text the body's spans refer to, for bodies
/// parsed against their own text (CreateDynamicFunction); scripts use the
/// running context's source via capture_source.
fn body_is_strict(agent: &Agent, body: &Block, span_source: Option<&JsString>) -> bool {
    for stmt in &body.stmts {
        let StmtKind::Expr(expr) = &stmt.kind else {
            return false;
        };
        let ExprKind::Literal(Literal::Str(units)) = &expr.kind else {
            return false;
        };
        if directive_is_use_strict(agent, expr, units, span_source) {
            return true;
        }
    }
    false
}

/// Whether a directive-prologue literal's cooked text is exactly `use strict`.
pub(crate) fn is_use_strict(units: &[u16]) -> bool {
    const USE_STRICT: [u16; 10] = [
        b'u' as u16,
        b's' as u16,
        b'e' as u16,
        b' ' as u16,
        b's' as u16,
        b't' as u16,
        b'r' as u16,
        b'i' as u16,
        b'c' as u16,
        b't' as u16,
    ];
    units == &USE_STRICT[..]
}

/// Whether a directive-prologue literal is a genuine `"use strict"`
/// directive (spec 14.1.1): its raw source text between the quotes must be
/// exactly `use strict`. The cooked value alone cannot distinguish
/// `'use str\ict'` (line continuation) or `'use\u0020strict'` (escape), which
/// cook to the same value but are not directives. Synthesized bodies without
/// source text fall back to the cooked value.
fn directive_is_use_strict(
    agent: &Agent,
    expr: &Expr,
    cooked: &[u16],
    span_source: Option<&JsString>,
) -> bool {
    if !is_use_strict(cooked) {
        return false;
    }
    let Some(source) = span_source
        .cloned()
        .or_else(|| capture_source(agent, expr.span))
    else {
        return true;
    };
    let units = source.as_slice();
    let (start, end) = (expr.span.start as usize, expr.span.end as usize);
    // capture_source already returns the span slice; an explicit source is
    // the whole text the span refers to, so slice it down first.
    let span_units = if span_source.is_some() {
        if start >= end || end > units.len() {
            return true;
        }
        &units[start..end]
    } else {
        units
    };
    if span_units.len() < 2 {
        return true;
    }
    is_use_strict(&span_units[1..span_units.len() - 1])
}

/// InstantiateOrdinaryFunctionExpression (spec 15.2.5): a named function
/// expression additionally binds its name immutably in a fresh scope.
#[allow(clippy::too_many_arguments)]
pub fn instantiate_function_expression(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    enclosing_strict: bool,
    outer_chain: OuterChain,
    per_iteration_chain: PerIterationChain,
    named: Option<JsString>,
    site: Option<&SiteCell>,
) -> Result<Value, JsError> {
    let Some(name) = f.name else {
        return instantiate_function(
            agent,
            f,
            environment,
            enclosing_strict,
            outer_chain,
            per_iteration_chain,
            false,
            named,
            site,
        );
    };
    let name = crux::lookup(name);
    let scope = new_declarative_environment(Some(environment));
    // The self-binding scope is transparent to the static context-chain
    // walk: it holds only the function's own name, so a reference to an
    // enclosing body's captured binding must reach past it.
    if let crate::env::EnvRecord::Declarative(declarative) = &*scope {
        declarative.mark_context_transparent();
    }
    let value = instantiate_function(
        agent,
        f,
        scope,
        enclosing_strict,
        outer_chain,
        per_iteration_chain,
        true,
        named,
        site,
    )?;
    // `value` (and the self-binding scope only it reaches) is a Rust local
    // across both allocating calls below; an untraced local here was swept
    // and the function then wrote through a dead environment.
    let mut value_roots = crux::heap::RootScope::new();
    value_roots.root_value(value);
    value_roots.root_box(scope);
    // spec 15.2.5 step 6: the self-binding is a non-strict immutable binding,
    // so a sloppy-mode assignment to the function's own name is ignored.
    scope.create_immutable_binding(&name, false)?;
    scope.initialize_binding(&name, value)?;
    Ok(value)
}

/// CreateDynamicFunction's OrdinaryFunctionCreate (spec 20.2.1.1 step 41): an
/// ordinary sloppy function whose [[Prototype]] comes from
/// GetPrototypeFromConstructor and whose environment is the global one.
/// `parser::parse_function` already named it `anonymous` and checked the
/// early errors. The async/generator flags come from the parsed form, so the
/// GeneratorFunction/AsyncFunction/AsyncGeneratorFunction constructors reuse
/// this path. `source` is the assembled `function anonymous(...) {...}` text
/// the body's spans refer to: it drives the "use strict" directive check
/// (the running context's source is the caller's script, not the body) and
/// Function.prototype.toString.
pub fn instantiate_dynamic_function(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    proto: Handle<JsObject>,
    source: Option<JsString>,
) -> Result<Value, JsError> {
    let strict = source
        .as_ref()
        .map(|source| body_is_strict(agent, &f.body, Some(source)))
        .unwrap_or(false);
    instantiate_function_from_source(agent, f, environment, proto, source, strict)
}

/// CreateDynamicFunction's OrdinaryFunctionCreate (spec 20.2.1.1 step 41)
/// with [[Strict]] supplied rather than derived: an ordinary function whose
/// [[Prototype]] is `proto`, whose body is compiled from the parsed form, and
/// whose `source` is the text its spans refer to.
///
/// The two callers differ exactly in where strictness comes from.
/// CreateDynamicFunction derives it from the assembled source's own directive;
/// a snapshot restore passes the [[Strict]] its record carries, because a
/// function that is strict by virtue of its *enclosing* context — a module, or
/// strict code — has no directive of its own, and re-deriving it from the
/// source alone would silently make the restored function sloppy.
pub fn instantiate_function_from_source(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    proto: Handle<JsObject>,
    source: Option<JsString>,
    strict: bool,
) -> Result<Value, JsError> {
    // The body was parsed from this very text — `parse_function` here, the
    // `Function` constructor's assembled string for the sibling path — so its
    // spans index into it, not into whatever the running frame has.
    let source_info = source.map(|full| {
        let key = source_site_identity(&full);
        let full = std::rc::Rc::new(full);
        std::rc::Rc::new(SourceInfo {
            slice: Some(JsString::clone(&full)),
            full: Some(full),
            start: f.span.start,
            key,
        })
    });
    instantiate_parsed_function(agent, f, environment, proto, source_info, strict)
}

/// A function restored from a snapshot: parsed from `full` (the carried slice
/// padded so its spans report the original module's line and column), with
/// `slice` as its `Function.prototype.toString` text.
pub(crate) fn instantiate_restored_function(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    proto: Handle<JsObject>,
    slice: JsString,
    full: JsString,
    strict: bool,
) -> Result<Value, JsError> {
    let key = source_site_identity(&full);
    let full = std::rc::Rc::new(full);
    let source_info = Some(std::rc::Rc::new(SourceInfo {
        slice: Some(slice),
        full: Some(full),
        start: f.span.start,
        key,
    }));
    instantiate_parsed_function(agent, f, environment, proto, source_info, strict)
}

fn instantiate_parsed_function(
    agent: &mut Agent,
    f: &syntax::ast::Function,
    environment: EnvRef,
    proto: Handle<JsObject>,
    source_info: Option<std::rc::Rc<SourceInfo>>,
    strict: bool,
) -> Result<Value, JsError> {
    // A dynamic function's AST is built for this one instantiation and dropped
    // when the call returns, so the site caches can never answer for it: the
    // body cache is keyed by the node's address (and the params cache by the
    // body's), both of which this parse hands back to the allocator. Going
    // through them only pinned one body, one param slice and one assembled
    // source per call for the life of the process — the caches assume a body is
    // never dropped, and this is the one path where it is. The values are made
    // here instead, so they die with the record.
    let body = std::rc::Rc::new(f.body.clone());
    let params: std::rc::Rc<[BindingElement]> = std::rc::Rc::from(f.params.clone());
    let value = register_function(
        agent,
        f.name.map(crux::lookup),
        params,
        body,
        environment,
        false,
        DefinitionKind::function(f.is_async, f.is_generator),
        source_info,
        Some(strict),
        None,
        Vec::new().into(),
        PerIterationChain::default(),
        false,
        None,
        None,
    )?;
    // GetPrototypeFromConstructor wins over the default %Function.prototype%.
    let ValueKind::Function(function) = value.kind() else {
        unreachable!("register_function returns a function");
    };
    function.object.set_prototype_of(Some(proto))?;
    Ok(value)
}

/// Instantiate an arrow function: `[[ThisMode]]` is ~lexical~ and there is
/// no `prototype` (spec 15.3.2).
#[allow(clippy::too_many_arguments)]
pub fn instantiate_arrow(
    agent: &mut Agent,
    is_async: bool,
    params: &[BindingElement],
    body: &syntax::ast::ArrowBody,
    environment: EnvRef,
    enclosing_strict: bool,
    outer_chain: OuterChain,
    per_iteration_chain: PerIterationChain,
    span: crux::Span,
    named: Option<JsString>,
    site: Option<&SiteCell>,
) -> Result<Value, JsError> {
    // Cut 43: the site's shared Block — every closure from the same arrow
    // node shares it (and, via `shared_compiled_body` below, one compiled
    // body), so a loop-created arrow does not recompile per iteration. The
    // pointer is captured before the Rc moves into the record.
    //
    // The site's static facts (the shared block, params and source, the body's
    // directive strictness and the compiled body) are resolved by the site's
    // FIRST creation and cached (see `SiteTemplate`); every later arrow from
    // the same site reads them.
    let template = site.and_then(|cell| cell.get().cloned());
    let (block, params, source_info, body_strict) = match template.as_deref() {
        Some(template) => (
            std::rc::Rc::clone(&template.body),
            std::rc::Rc::clone(&template.params),
            template.source_info.clone(),
            template.body_strict,
        ),
        None => {
            let block = shared_arrow_body(agent, body);
            let params = shared_params(&block, params);
            // `[[SourceText]]` is the text matched by the ArrowFunction
            // production, which is a complete expression — so it is what
            // `Function.prototype.toString` answers (the same slot a function or
            // class carries) and what lets a snapshot rebuild this closure from
            // its own text rather than its compiled body. Captured at creation,
            // like a function expression's: `None` when the creation site has no
            // source text, which keeps the native form. The enclosing text
            // itself is the record's `parse_text` — the same walk, and the one a
            // closure created inside this arrow resolves its span against.
            let site_node = match body {
                ArrowBody::Expr(expr) => expr.as_ref() as *const Expr as usize,
                ArrowBody::Block(block) => block as *const Block as usize,
            };
            let source_info = shared_source_info(agent, site_node, span);
            let body_strict = body_is_strict(agent, &block, None);
            (block, params, source_info, body_strict)
        }
    };
    let template_facts = (site.is_some() && template.is_none()).then(|| {
        (
            std::rc::Rc::clone(&block),
            std::rc::Rc::clone(&params),
            source_info.clone(),
        )
    });
    let body_key = std::rc::Rc::as_ptr(&block) as usize;
    let realm = agent.current_realm()?;
    let private_environment = agent.running_context()?.private_environment;
    let strict = body_strict || enclosing_strict;
    let class_field_initializer = agent.field_initializer_depth > 0;
    // The arrow's `[[ScriptOrModule]]`, read at creation like every other
    // closure's: an async body's start and a promise reaction's callback run in
    // contexts the engine synthesizes, so the record is where the script or
    // module they were written in can still be found.
    let declaring_script_or_module = agent
        .running_context()
        .ok()
        .and_then(|context| context.script_or_module.clone());
    let display = named;
    let mut data = EcmaFunction {
        name: display.clone(),
        params,
        body: block,
        environment,
        this_mode: ThisMode::Lexical,
        strict,
        home_object: None,
        constructor_kind: ConstructorKind::Base,
        is_class_constructor: false,
        is_method: false,
        class_parts: None,
        private_environment,
        default_derived: false,
        realm,
        is_async,
        is_generator: false,
        class_field_initializer,
        script: agent.script_for_new_record(),
        source_info,
        declaring_script_or_module,
        ir: None,

        leaf_inline: false,
        construct_inline: false,
        outer_chain,
        per_iteration_chain,
        named_expression: false,
        // Arrows have no `prototype` (spec 15.3.2) — never pending.
        prototype_pending: false,
    };
    // The Function is created before the compile so a `--gc-stress`
    // collection at `Function::new` cannot sweep the compiled body's literal
    // `Value`s while they are unrooted (GC-2, see `register_function`).
    // Cut 74: arrows are born with their [[Prototype]] intrinsic (%AsyncFunction
    // for async arrows), skipping the trailing set_prototype_of.
    let function = Function::new_with_prototype(
        display.clone(),
        function_kind_prototype(&realm, false, is_async),
    );
    // The closure's [[Environment]] rides on the box as its GC edge, exactly as
    // in `register_function` (and with the same global-environment elision).
    if !environment.ptr_eq(realm.global_env) {
        function.set_environment_edge(Some(environment.as_any()));
    }
    let entry = match template.as_deref() {
        Some(template) => template.compiled.clone(),
        None => shared_compiled_body(agent, &data, body_key)?,
    };
    let this_writes = entry.this_writes;
    function.set_body_site(entry.site_id);
    note_body_site_label(entry.site_id, display.as_ref(), data.source());
    data.set_compiled(std::rc::Rc::clone(&entry.compiled));
    if let (None, Some(cell), Some((body, params, source_info))) =
        (template.as_deref(), site, template_facts)
    {
        cell.fill(SiteTemplate {
            body,
            params,
            source_info,
            body_strict,
            compiled: entry.clone(),
        });
    }
    agent.register_ecma_function(function.id(), data);
    crate::ir::store_construct_patterns(agent, function.id(), this_writes);
    // An arrow's boilerplate own properties (`length`, `name`) are DEFERRED like
    // a plain function's: `ensure_function_properties` materializes them from
    // the record on the first own-property observation, deriving `restricted`
    // from `[[ThisMode]]` (a lexical-this arrow never gets the sloppy
    // `caller`/`arguments`). An arrow has no `prototype` to install
    // (`prototype_pending` is false), so the deferred set is only those two.
    function.set_props_pending(true);
    Ok(Value::Function(function))
}

/// Call `callee` with `this` and `args` on a built-in's behalf: a certified
/// leaf runs through the leaf machinery on a pooled Vm (no execution-context
/// push, no `ordinary_call`) and everything else through [`call`]. A built-in
/// that invokes a JS callback once per element — every array iteration method
/// — pays this entry per element, so it is the cheap lane for that shape.
pub(crate) fn call_callback(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    match crate::builtins::function::try_fast_call(agent, callee, this, args) {
        Some(result) => result,
        None => {
            crate::call_census::mark_call_origin(crate::call_census::ORIGIN_CALLBACK);
            call(agent, callee, this, args)
        }
    }
}

/// Call (spec 10.2.1): dispatch an ECMAScript function through its body, and
/// everything else through `crux::function::call`. Bound chains are unwrapped
/// here so they can reach user-function targets. The agent is recorded for
/// the duration so crux-side ECMAScript calls (proxy traps) can reach us.
pub fn call(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    crux::function::with_agent(agent as *mut Agent as *mut (), || {
        call_inner(agent, callee, this, args)
    })
}

/// The realm whose intrinsic table holds `function`, memoized per function
/// id. Realm builtins identify themselves by intrinsic identity (the
/// `%eval%` dispatch pattern), so a builtin of one realm called from
/// another must run with its own realm current.
pub fn owning_realm(agent: &mut Agent, function: &Handle<Function>) -> Option<Handle<Realm>> {
    if let Some(cached) = agent
        .roots
        .function_realms
        .borrow()
        .get(&function.id())
        .cloned()
    {
        return cached;
    }
    let found = agent
        .roots
        .realms
        .borrow()
        .iter()
        .find(|realm| realm.intrinsics.contains(&Value::Function(*function)))
        .cloned();
    agent
        .roots
        .function_realms
        .borrow_mut()
        .insert(function.id(), found);
    found
}

/// Attach a realm-specific throwable value to a kind-only engine error: the
/// error object is created from `realm`'s intrinsics while it is current
/// (the cross-realm fixtures assert the realm of e.g. a class-constructor
/// TypeError).
pub(crate) fn realm_throwable(
    agent: &mut Agent,
    error: JsError,
    realm: Handle<Realm>,
) -> Result<JsError, JsError> {
    if realm.global_object.id() == agent.current_realm()?.global_object.id() {
        return Ok(error);
    }
    agent.push_bootstrap_context(realm);
    let converted = crate::builtins::error::to_throwable(agent, &error);
    agent.roots.execution_context_stack.pop();
    match converted {
        Ok(value) => Ok(error.with_value(value)),
        Err(conversion) => Err(conversion),
    }
}

/// Call `callee` with `this` and `args`, without the [`call`] with_agent
/// window: the VM dispatch loop already recorded the agent for the duration
/// of `run_inner`, so the two TLS swaps per call are redundant there.
pub(crate) fn call_inner(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let call_origin = crate::call_census::take_call_origin();
    // A termination request is observed at a call as well as at a loop's back
    // edge: a body with no loop of its own — a module whose whole text is one
    // statement — has this as its only check point.
    if agent.is_terminating() {
        return Err(crate::agent::termination_error());
    }
    // The callee, receiver, and arguments are the call's roots for as long as
    // the body runs: a builtin or an ordinary body may allocate before it has
    // stored any of them, and a precise-root collection would otherwise sweep
    // them out of this Rust frame.
    let mut call_roots = crux::heap::RootScope::new();
    call_roots.root(callee);
    call_roots.root_value(this);
    for arg in args {
        call_roots.root(arg);
    }
    // A realm's builtin called while another realm is current (the
    // `$262.createRealm` fixtures) must dispatch with its own realm current:
    // push it, re-enter, and restore. With a single realm the current realm
    // is always the owning one, so the (cached) owning-realm lookup is
    // skipped on every call.
    if agent.realm_count.get() > 1
        && let ValueKind::Function(function) = callee.kind()
        && let Some(owning) = owning_realm(agent, &function)
        && owning.global_object.id() != agent.current_realm()?.global_object.id()
    {
        agent.push_bootstrap_context(owning);
        let result = call_inner(agent, callee, this, args);
        let result = match result {
            // A kind-only engine error from the other realm's builtin must
            // surface as that realm's error object (`assert.throws` checks
            // `thrown.constructor`); build it while the realm is current.
            Err(e) if e.value.is_none() => match crate::builtins::error::to_throwable(agent, &e) {
                Ok(value) => Err(e.with_value(value)),
                Err(conversion) => Err(conversion),
            },
            other => other,
        };
        agent.roots.execution_context_stack.pop();
        return result;
    }
    if call_origin != crate::call_census::ORIGIN_VM_FALLBACK
        && call_origin != crate::call_census::ORIGIN_BOUND_FORWARD
        && let Some(vm) = crate::ir::current_active_vm()
        && let Some(result) = crate::ir::Vm::try_host_nested_call(vm, agent, callee, this, args)
    {
        return result;
    }
    match callee.kind() {
        ValueKind::Function(function) => match &function.kind {
            crux::function::FunctionKind::EcmaScript => {
                // Fetch the record once (the fast path in `ordinary_call`
                // would otherwise re-fetch it — a HashMap hit per call);
                // the fields the fast path reads are cloned out here.
                let (
                    realm,
                    is_class_constructor,
                    marked,
                    is_async_gen,
                    is_async,
                    is_generator,
                    fast,
                ) = {
                    let data = agent.ecma_function(&function.id());
                    (
                        data.as_ref().map(|data| data.realm),
                        data.as_ref().is_some_and(|data| data.is_class_constructor),
                        // A function created inside a class field initializer
                        // runs its body with the "Eval Inside Initializer"
                        // context (spec 19.2.1.1:
                        // `func.[[ClassFieldInitializerName]]`). Only arrows
                        // carry the marker, so the body of a plain function
                        // resets the context (its `arguments` is its own).
                        data.as_ref()
                            .is_some_and(|data| data.class_field_initializer),
                        data.as_ref()
                            .is_some_and(|data| data.is_async && data.is_generator),
                        data.as_ref().is_some_and(|data| data.is_async),
                        data.as_ref().is_some_and(|data| data.is_generator),
                        // The fast path reads the record's
                        // `ir`/`environment`/`realm`/`strict`/`parse_text`;
                        // clone them while the borrow is live so
                        // `ordinary_call` skips its own lookup for certified
                        // bodies.
                        data.as_ref().map(|data| FastCall {
                            ir: data.ir.clone(),
                            environment: data.environment,
                            realm: data.realm,
                            strict: data.strict,
                            parse_text: data.parse_text().cloned(),
                        }),
                    )
                };
                if is_class_constructor && let Some(realm) = realm {
                    // spec 10.2.1: [[IsClassConstructor]] is true, so the
                    // function must be called with `new` (step 5). The error
                    // is the class's realm TypeError (the cross-realm
                    // fixtures assert `realm.global.TypeError`).
                    let error = JsError::new(
                        ErrorKind::TypeError,
                        "Class constructor cannot be invoked without 'new'".into(),
                    );
                    return Err(realm_throwable(agent, error, realm)?);
                }
                let saved_depth = agent.field_initializer_depth;
                agent.field_initializer_depth = if marked { saved_depth + 1 } else { 0 };
                let result = if is_async_gen {
                    crate::async_generator::call_async_generator(agent, &function, this, args)
                } else if is_async {
                    crate::async_await::call_async_function(agent, &function, this, args)
                } else if is_generator {
                    crate::generator::call_generator(agent, &function, this, args)
                } else {
                    crate::call_census::count(match call_origin {
                        crate::call_census::ORIGIN_VM_FALLBACK => {
                            crate::call_census::POOL_CALL_VM_FALLBACK
                        }
                        crate::call_census::ORIGIN_BOUND_FORWARD => {
                            crate::call_census::POOL_CALL_BOUND_FORWARD
                        }
                        crate::call_census::ORIGIN_CALLBACK => {
                            crate::call_census::POOL_CALL_CALLBACK
                        }
                        crate::call_census::ORIGIN_APPLY => crate::call_census::POOL_CALL_APPLY,
                        _ => crate::call_census::POOL_CALL_HOST,
                    });
                    ordinary_call(agent, &function, this, args, fast)
                };
                agent.field_initializer_depth = saved_depth;
                result
            }
            crux::function::FunctionKind::Bound {
                target,
                bound_this,
                bound_args,
            } => {
                let mut all = bound_args.clone();
                all.extend_from_slice(args);
                crate::call_census::mark_call_origin(crate::call_census::ORIGIN_BOUND_FORWARD);
                call(agent, target, *bound_this, &all)
            }
            _ => {
                // Agent-dependent built-ins (the Function constructor and the
                // %Function.prototype% methods) cannot run inside the crux
                // closures; dispatch them here by intrinsic identity (the
                // %eval% pattern). Which dispatch (if any) applies is stable
                // per function object, so the linear chain is memoized in
                // `agent.builtin_dispatch_cache` — plain closure builtins
                // (index 0) skip the chain entirely on warm calls. The
                // installed builtins additionally register their native
                // handler at `Intrinsics::define` time, so a warm call
                // dispatches in O(1) without scanning the chain at all.
                let id = function.id();
                if let Some(handler) = builtin_handler(id) {
                    return handler(agent, &this, args);
                }
                let cached = agent.builtin_dispatch_cache.get(&id).copied();
                let dispatched = match cached {
                    Some(0) => None,
                    Some(index) => builtin_dispatch_at(agent, index, callee, &this, args),
                    None => {
                        // First call: %eval% and %evalScript% are host
                        // operations outside the module dispatch chain, then
                        // the chain itself is resolved and memoized.
                        //
                        // A promise resolving function is a fresh builtin
                        // closure per promise (`create_resolving_functions`),
                        // so its id never recurs either: the 42-arm identity
                        // scan and the memo insert below would both run on
                        // every settle, and the insert would grow the memo
                        // once per promise ever created. One field check
                        // routes it.
                        if let Some((flag, data, is_reject)) = function.resolver() {
                            return crate::builtins::promise::dispatch_resolver(
                                agent, flag, data, is_reject, args,
                            );
                        }
                        //
                        // An async/resume handler is a fresh builtin closure
                        // minted per async call (`make_resume_handler`), so its
                        // id never recurs and the cache below can never warm:
                        // the 42-arm identity scan would run on every await
                        // resume. Its entry lives in `async_resume`, so route it
                        // in one O(1) lookup first.
                        if let Some(result) =
                            crate::async_await::dispatch_resume(agent, callee, args)
                        {
                            return result;
                        }
                        // The same fresh-closure-per-step pattern holds for async
                        // iteration: an `AsyncFromSyncIterator` closure per loop,
                        // a value-unwrap continuation per element, and an async
                        // generator's await handler per await. Each id is fresh,
                        // so route them O(1) here too, before the identity scan.
                        if let Some(result) =
                            crate::async_await::dispatch_async_from_sync(agent, callee, args)
                        {
                            return result;
                        }
                        if let Some(result) =
                            crate::async_generator::dispatch_await(agent, callee, args)
                        {
                            return result;
                        }
                        if let Some(result) =
                            crate::async_await::dispatch_async_from_sync_continuation(
                                agent, callee, args,
                            )
                        {
                            return result;
                        }
                        if agent.current_realm()?.intrinsics.get("%eval%").as_ref() == Some(callee)
                        {
                            let source = args.first().cloned().unwrap_or(Value::Undefined);
                            let text = crate::context::to_string(agent, &source)?;
                            return crate::script::perform_eval(agent, &text, false, false);
                        }
                        // `%evalScript%` (test262's `$262.evalScript` host
                        // operation): evaluate as a Script — global
                        // declaration instantiation rather than eval semantics.
                        if agent
                            .current_realm()?
                            .intrinsics
                            .get("%evalScript%")
                            .as_ref()
                            == Some(callee)
                        {
                            let source = args.first().cloned().unwrap_or(Value::Undefined);
                            let text = crate::context::to_string(agent, &source)?;
                            return agent.run_script(&text.to_string_lossy());
                        }
                        let (index, result) = resolve_builtin_dispatch(agent, callee, &this, args);
                        agent.builtin_dispatch_cache.insert(id, index);
                        result
                    }
                };
                match dispatched {
                    Some(result) => result,
                    // The native closure runs directly here: re-entering
                    // `crux::function::call` would route back through the
                    // agent hook and loop.
                    None => match &function.kind {
                        crux::function::FunctionKind::Builtin {
                            call: Some(native), ..
                        } => {
                            // The pointer is this frame's own `&mut Agent`
                            // reborrow, not the `with_agent` TLS slot: a body
                            // that recovers `&mut Agent` from it is retagging
                            // from a tag that is still valid.
                            native(agent as *mut Agent as *mut (), &this, args)
                        }
                        _ => crux::function::call(callee, this, args),
                    },
                }
            }
        },
        _ => crux::function::call(callee, this, args),
    }
}

/// Run the dispatch at `index` (the memoized per-function slot). Each arm
/// mirrors one entry of the original `call_inner` chain; a stale entry
/// (the dispatch no longer applies) returns `None`.
/// An installed agent-dependent builtin's native handler: every dispatch
/// chain arm has this shape (some handlers ignore `this` or `callee` — the
/// adapter closures in the per-chain `handler_for` tables reconcile that).
pub(crate) type BuiltinHandler = fn(&mut Agent, &Value, &[Value]) -> Result<Value, JsError>;

/// The verdict of the per-function-id builtin-call probe: which direct
/// dispatch (if any) a builtin call takes. A `Copy` value, so the agent's
/// direct-mapped cell can hand it back without touching either backing map.
#[derive(Clone, Copy)]
pub(crate) enum BuiltinCall {
    /// Run this registered agent-dependent handler (Cut 79/81).
    Handler {
        handler: BuiltinHandler,
        /// See [`host_reentrant`]: the function is a host callback that may
        /// re-enter the engine, so the interpreter withdraws its frame first.
        reentrant: bool,
    },
    /// A crux-native builtin whose own closure runs directly (Cut 80): the
    /// `builtin_dispatch_cache` verdict is 0 and the function carries a
    /// `FunctionKind::Builtin { call: Some(..) }`.
    Native {
        /// See [`host_reentrant`].
        reentrant: bool,
    },
    /// A promise resolving function (spec 27.2.1.3.1): a fresh builtin closure
    /// per promise, so its id never recurs and the dispatch memo can never
    /// warm. Its record on the box names the promise it settles, so the call
    /// runs in place here instead of withdrawing to the general path (which
    /// used to pay a `PendingCall` round trip and a full `call_inner` per
    /// settle).
    Resolver,
    /// Neither: fall through to the general call path.
    Other,
}

thread_local! {
    /// Agent-dependent builtins by function id, registered by
    /// `Intrinsics::define` at install time (each realm creates its own
    /// builtin objects with unique ids, and the handlers are
    /// realm-independent — they take the agent). A warm call dispatches
    /// through this map in O(1) instead of scanning the linear
    /// intrinsic-identity chains (`array::dispatch_call` runs ~50
    /// `intrinsics.get` lookups per call for the Array members).
    static BUILTIN_HANDLERS: std::cell::RefCell<crate::agent::IdMap<BuiltinHandler>> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

thread_local! {
    /// Built-ins the host boundary created and marked re-entrant
    /// ([`mark_host_reentrant`]): a `v8::Function` or an op, whose native body
    /// may run JavaScript that nests before it returns. Keyed by the
    /// process-unique function id like [`BUILTIN_HANDLERS`], so it is filled
    /// once per host function and read only when a call's verdict is first
    /// computed (the agent's direct-mapped cell caches the answer).
    static HOST_REENTRANT: std::cell::RefCell<crate::agent::IdMap<()>> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// Mark the built-in `id` as a host callback that may re-enter the engine
/// before it returns. The embedding boundary calls this for every function it
/// creates (`FunctionTemplate::get_function`), which is what keeps deno's ops
/// off the native-stack ladder: a caller that would keep its dispatch frame
/// live across the call withdraws it first (`.notes/embedding.md` §9). An
/// engine-defined built-in is never marked and runs in place.
pub(crate) fn mark_host_reentrant(id: u64) {
    HOST_REENTRANT.with(|set| set.borrow_mut().insert(id, ()));
}

/// Whether [`mark_host_reentrant`] marked `id`; false for every engine-defined
/// built-in.
pub(crate) fn host_reentrant(id: u64) -> bool {
    HOST_REENTRANT.with(|set| set.borrow().contains_key(&id))
}

/// Whether a promise resolving function is dispatched in place
/// (`BuiltinCall::Resolver`). Read once per process; `SLAG_RESOLVER_INPLACE=0`
/// routes resolvers back through the general call path, which is the
/// same-binary control for the change's measurement.
pub(crate) fn resolver_inplace() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_RESOLVER_INPLACE").map_or(true, |value| value != "0"))
}

/// An installed builtin constructor's native construct handler (the
/// construct-side mirror of [`BuiltinHandler`]): every `dispatch_construct`
/// chain arm has this shape — `(agent, callee, args, new_target)`. A warm
/// `new` dispatches through the registry in O(1) instead of scanning the
/// `dispatch_construct` chains in `construct_inner`.
pub(crate) type BuiltinCtor = fn(&mut Agent, &Value, &[Value], &Value) -> Result<Value, JsError>;

thread_local! {
    /// Agent-dependent builtin constructors by function id, registered by
    /// `Intrinsics::define` at install time (the construct-side mirror of
    /// [`BUILTIN_HANDLERS`]). A warm construct dispatches in O(1).
    static CONSTRUCT_HANDLERS:
        std::cell::RefCell<crate::agent::IdMap<BuiltinCtor>> =
        std::cell::RefCell::new(std::collections::HashMap::default());
}

/// Register a builtin function's native handler (called from
/// `Intrinsics::define`).
pub(crate) fn register_builtin_handler(id: u64, handler: BuiltinHandler) {
    BUILTIN_HANDLERS.with(|registry| {
        registry.borrow_mut().insert(id, handler);
    });
}

/// The registered native handler for a builtin function id, if any.
pub(crate) fn builtin_handler(id: u64) -> Option<BuiltinHandler> {
    BUILTIN_HANDLERS.with(|registry| registry.borrow().get(&id).copied())
}

/// Register a builtin constructor's construct handler (called from
/// `Intrinsics::define`).
pub(crate) fn register_builtin_ctor(id: u64, ctor: BuiltinCtor) {
    CONSTRUCT_HANDLERS.with(|registry| {
        registry.borrow_mut().insert(id, ctor);
    });
}

/// The registered construct handler for a builtin function id, if any.
pub(crate) fn builtin_ctor(id: u64) -> Option<BuiltinCtor> {
    CONSTRUCT_HANDLERS.with(|registry| registry.borrow().get(&id).copied())
}

fn builtin_dispatch_at(
    agent: &mut Agent,
    index: u8,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    match index {
        1 => crate::builtins::promise::dispatch_call(agent, callee, this, args),
        2 => crate::builtins::object::dispatch_call(agent, callee, this, args),
        3 => crate::builtins::array::dispatch_call(agent, callee, this, args),
        4 => crate::builtins::typed_array::dispatch_call(agent, callee, this, args),
        5 => crate::builtins::keyed::dispatch_call(agent, callee, this, args),
        6 => crate::builtins::array_buffer::dispatch_call(agent, callee, this, args),
        7 => crate::builtins::dataview::dispatch_call(agent, callee, this, args),
        8 => crate::builtins::atomics::dispatch_call(agent, callee, this, args),
        9 => crate::builtins::json::dispatch_call(agent, callee, this, args),
        10 => crate::builtins::boolean::dispatch_call(agent, callee, this, args),
        11 => crate::builtins::bigint::dispatch_call(agent, callee, this, args),
        12 => crate::builtins::date::dispatch_call(agent, callee, this, args),
        13 => crate::builtins::symbol::dispatch_call(agent, callee, this, args),
        14 => crate::builtins::error::dispatch_call(agent, callee, this, args),
        15 => crate::builtins::math::dispatch_call(agent, callee, this, args),
        16 => crate::builtins::number::dispatch_call(agent, callee, this, args),
        17 => crate::builtins::string::dispatch_call(agent, callee, this, args),
        18 => crate::builtins::regexp::dispatch_call(agent, callee, this, args),
        19 => crate::builtins::weakref::dispatch_call(agent, callee, this, args),
        20 => crate::builtins::function::dispatch_call(agent, callee, this, args),
        21 => crate::async_await::dispatch_resume(agent, callee, args),
        22 => crate::async_await::dispatch_async_from_sync(agent, callee, args),
        23 => crate::generator::dispatch_call(agent, callee, this, args),
        24 => crate::async_generator::dispatch_call(agent, callee, this, args),
        25 => crate::async_generator::dispatch_await(agent, callee, args),
        26 => crate::builtins::async_function::dispatch_call(agent, callee, this, args),
        27 => crate::builtins::iterator::dispatch_call(agent, callee, this, args),
        28 => crate::builtins::async_iterator::dispatch_call(agent, callee, this, args),
        29 => crate::builtins::disposable::dispatch_call(agent, callee, this, args),
        30 => crate::builtins::disposable::dispatch_continuation(agent, callee, args),
        31 => crate::builtins::proxy::dispatch_call(agent, callee, this, args),
        32 => crate::builtins::reflect::dispatch_call(agent, callee, this, args),
        33 => crate::module::dispatch_import_resolver(agent, callee, args),
        34 => crate::async_await::dispatch_async_from_sync_continuation(agent, callee, args),
        35 => crate::builtins::disposable::dispatch_async_body_disposal(agent, callee, args),
        36 => crate::builtins::module_source::dispatch_call(agent, callee, this, args),
        37 => crate::module::dispatch_deferred_module_then(agent, callee, this, args),
        38 => crate::module::dispatch_deferred_module_wait(agent, callee, args),
        39 => crate::builtins::temporal::dispatch_call(agent, callee, this, args),
        40 => crate::builtins::intl::dispatch_call(agent, callee, this, args),
        #[cfg(feature = "wasm")]
        41 => crate::builtins::wasm::dispatch_call(agent, callee, this, args),
        42 => crate::builtins::shadow_realm::dispatch_call(agent, callee, this, args),
        _ => None,
    }
}

/// Run the whole dispatch chain once, returning the first matching dispatch
/// index (0 when none applies) with its result.
fn resolve_builtin_dispatch(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> (u8, Option<Result<Value, JsError>>) {
    for index in 1..=42 {
        let result = builtin_dispatch_at(agent, index, callee, this, args);
        if result.is_some() {
            return (index, result);
        }
    }
    (0, None)
}

/// Construct (spec 10.2.1): like `call` for the `new` operator, with
/// newTarget propagation through bound functions. The agent is recorded for
/// the duration so crux-side ECMAScript constructs (proxy traps) reach us.
pub fn construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    crux::function::with_agent(agent as *mut Agent as *mut (), || {
        construct_inner(agent, callee, args, new_target)
    })
}

fn construct_inner(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    // The constructor, its `new.target`, and the argument list are the
    // construct's roots for as long as the body runs: instantiation and the
    // body itself allocate before any of them is stored.
    let mut construct_roots = crux::heap::RootScope::new();
    construct_roots.root(callee);
    construct_roots.root(new_target);
    for arg in args {
        construct_roots.root(arg);
    }
    // Cross-realm builtin constructors (`new $262.createRealm().global.Array`)
    // dispatch with their own realm current, like `call_inner`.
    //
    // Only a callee that will actually run is re-realmed this way. EvaluateNew's
    // "not a constructor" TypeError (spec 13.3.5.1.1 step 7) is thrown by the
    // *caller* — the callee never enters a context of its own — so it belongs to
    // the current realm, and converting it here would hand the test realm's
    // `assert.throws` another realm's TypeError object
    // (`expressions/new/non-ctor-err-realm.js`).
    if let ValueKind::Function(function) = callee.kind()
        && function.is_constructor()
        && let Some(owning) = owning_realm(agent, &function)
        && owning.global_object.id() != agent.current_realm()?.global_object.id()
    {
        agent.push_bootstrap_context(owning);
        let result = construct_inner(agent, callee, args, new_target);
        let result = match result {
            // Surface a kind-only engine error as the callee realm's error
            // object before the realm context pops (like `call_inner`).
            Err(e) if e.value.is_none() => match crate::builtins::error::to_throwable(agent, &e) {
                Ok(value) => Err(e.with_value(value)),
                Err(conversion) => Err(conversion),
            },
            other => other,
        };
        agent.roots.execution_context_stack.pop();
        return result;
    }
    match callee.kind() {
        ValueKind::Function(function) => match &function.kind {
            crux::function::FunctionKind::EcmaScript => {
                // Generator, async, and async-generator functions have no
                // [[Construct]] (spec 27.4.2/27.5.2/27.6.2 FunctionAllocate);
                // neither do arrows (lexical this) or methods/accessors.
                if agent
                    .ecma_function(&function.id())
                    .is_some_and(|data| is_constructible_data(&data))
                {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "not a constructor".into(),
                    ));
                }
                let marked = agent
                    .ecma_function(&function.id())
                    .is_some_and(|data| data.class_field_initializer);
                let saved_depth = agent.field_initializer_depth;
                agent.field_initializer_depth = if marked { saved_depth + 1 } else { 0 };
                let result = ordinary_construct(agent, &function, args, new_target);
                agent.field_initializer_depth = saved_depth;
                result
            }
            crux::function::FunctionKind::Bound {
                target, bound_args, ..
            } => {
                let mut all = bound_args.clone();
                all.extend_from_slice(args);
                let target_value = *target;
                let new_target = if crux::ops::same_value(&Value::Function(function), new_target) {
                    &target_value
                } else {
                    new_target
                };
                construct(agent, target, &all, new_target)
            }
            _ => {
                // A registered builtin constructor dispatches through the O(1)
                // registry (the construct-side mirror of `call_inner`'s
                // `builtin_handler`); only an unregistered one walks the
                // identity chain below.
                if let Some(ctor) = agent.builtin_ctor_lookup(function.id()) {
                    return ctor(agent, callee, args, new_target);
                }
                if let Some(result) =
                    crate::builtins::function::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::object::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::array::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) = crate::builtins::typed_array::dispatch_construct(
                    agent, callee, args, new_target,
                ) {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::keyed::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) = crate::builtins::array_buffer::dispatch_construct(
                    agent, callee, args, new_target,
                ) {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::dataview::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::boolean::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::bigint::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::date::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::symbol::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::error::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::weakref::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::number::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::string::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::regexp::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::promise::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) = crate::builtins::async_function::dispatch_construct(
                    agent, callee, args, new_target,
                ) {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::iterator::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::disposable::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::proxy::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::temporal::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) =
                    crate::builtins::intl::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                if let Some(result) = crate::builtins::shadow_realm::dispatch_construct(
                    agent, callee, args, new_target,
                ) {
                    return result;
                }
                #[cfg(feature = "wasm")]
                if let Some(result) =
                    crate::builtins::wasm::dispatch_construct(agent, callee, args, new_target)
                {
                    return result;
                }
                // The native constructor closure runs directly here: re-entering
                // `crux::function::construct` would route back through the
                // agent hook and loop.
                match &function.kind {
                    crux::function::FunctionKind::Builtin {
                        construct: Some(ctor),
                        ..
                    } => ctor(agent as *mut Agent as *mut (), new_target, args),
                    _ => crux::function::construct(callee, args, new_target),
                }
            }
        },
        _ => crux::function::construct(callee, args, new_target),
    }
}

/// Whether the function's slots deny [[Construct]] (spec 7.2.4): arrows
/// (lexical this), methods/accessors, and async/generator functions.
fn is_constructible_data(data: &EcmaFunction) -> bool {
    data.is_async
        || data.is_generator
        || data.this_mode == ThisMode::Lexical
        || (data.is_method && !data.is_class_constructor)
}

/// IsConstructor (spec 7.2.4) at the runtime level. Crux's Function-level
/// check reports every ECMAScript function as constructible; the slots above
/// narrow it (a class extends an arrow, or `new` on a method, must throw).
pub fn is_constructor(agent: &Agent, value: &Value) -> bool {
    let ValueKind::Function(function) = value.kind() else {
        return crux::value::is_constructor(value);
    };
    match &function.kind {
        crux::function::FunctionKind::EcmaScript => agent
            .ecma_function(&function.id())
            .is_some_and(|data| !is_constructible_data(&data)),
        // A bound function is constructible iff its target is (spec 10.4.1.2).
        crux::function::FunctionKind::Bound { target, .. } => is_constructor(agent, target),
        _ => crux::value::is_constructor(value),
    }
}

/// The record fields the certified fast path reads, pre-fetched by
/// `call_inner` so `ordinary_call` skips a second `ecma_functions` lookup.
/// `None` only when the record is missing, which errors in `ordinary_call`.
struct FastCall {
    ir: Option<std::rc::Rc<crate::ir::CompiledBody>>,
    environment: EnvRef,
    realm: Handle<Realm>,
    strict: bool,
    /// The body's own text, which the frame this call pushes runs
    /// ([`EcmaFunction::parse_text`]).
    parse_text: Option<std::rc::Rc<JsString>>,
}

type FastCallData = Option<FastCall>;

/// PrepareForOrdinaryCall (spec 10.2.1.2) + OrdinaryCallBindThis (10.2.1.1)
/// + OrdinaryCallEvaluateBody: the full `[[Call]]` of an ordinary function.
fn ordinary_call(
    agent: &mut Agent,
    function: &Handle<Function>,
    this: Value,
    args: &[Value],
    fast: FastCallData,
) -> Result<Value, JsError> {
    // Cut 3 fast path: the body's bindings are frame slots, so no function
    // environment, `this` binding, or declaration instantiation are needed —
    // the scope analysis certified the body references none of them. The
    // context's lexical environment is the closure's captured environment;
    // outer/global reads resolve through it. The record is fetched with a
    // scoped borrow (a `.cloned()` would deep-copy the whole record — source
    // text, params, body AST, compiled IR — on every call); only the slots
    // each branch reads are cloned, and the slow path's `params`/`body` AST
    // clones are skipped entirely for a fast call.
    let _call_total = phases::call_enter(phases::CALL_TOTAL);
    phases::count_call_path();
    let (ir, old_env, realm, strict, parse_text) = {
        let _p = phases::call_enter(phases::CALL_FETCH);
        match fast {
            Some(fast) => (
                fast.ir,
                fast.environment,
                fast.realm,
                fast.strict,
                fast.parse_text,
            ),
            None => {
                let record = agent.ecma_function(&function.id()).ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "Function body is not registered".into(),
                    )
                })?;
                (
                    record.ir.clone(),
                    record.environment,
                    record.realm,
                    record.strict,
                    record.parse_text().cloned(),
                )
            }
        }
    };
    if let Some(ir) = &ir
        && let Some(scope) = &ir.scope
    {
        // The certified body observes only the closure environment (the
        // body env), the realm (global access), and the frame for error
        // stacks — its certification excludes `this`/`arguments`/
        // `new.target`/eval/import/private names/Annex B, so the pushed
        // context's `script_or_module`/`private_environment` (both cloned on
        // the slow path) are never consulted here. Its `source` is: it is the
        // text this body's spans are offsets into, so every closure the body
        // creates resolves its own span against it (`enclosing_source`), and
        // a host that captures a stack sees this call as the activation it is.
        //
        // Cut 3 continuation: a body whose closures capture bindings runs
        // with a capture context — a declarative environment holding the
        // captured bindings (captured params initialized with the call
        // arguments) — so the closures can reach them after the call
        // returns. Bodies without capture keep the plain closure env.
        let body_env = {
            let _p = phases::call_enter(phases::CALL_ENV);
            match scope.new_body_context(&old_env, args)? {
                Some(context) => context,
                None => old_env,
            }
        };
        // The context's `function` is what a frame reports, and a host's error
        // stack is the reader that wants it for every call (`at boom:1:26`),
        // not only for a sloppy body's mapped `arguments`. Filling it is one
        // `Value` store per certified call.
        let context_function = Some(Value::Function(*function));
        {
            let _p = phases::call_enter(phases::CALL_CONTEXT);
            agent.roots.execution_context_stack.push_in_place(|slot| {
                slot.write(ExecutionContext {
                    function: context_function,
                    realm,
                    script_or_module: None,
                    // A certified body reads only the lexical environment (its
                    // certification rejects the `variable_environment` readers —
                    // Annex B function hoisting and direct eval), so both slots can
                    // share one clone.
                    lexical_environment: body_env,
                    variable_environment: body_env,
                    private_environment: None,
                    source: parse_text,
                    annex_b_hoistable: Default::default(),
                    arguments_state: Default::default(),
                    position: None,
                });
            });
        }
        // Cut 3 continuation (this slots): a non-arrow certified body gets
        // the OrdinaryCallBindThis result — strict keeps the call's `this`
        // as-is; sloppy coerces undefined/null to the global object and
        // boxes primitives.
        let this_value = if scope.this_slot.is_some() {
            if strict {
                this
            } else {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => {
                        let global = agent.running_context()?.realm.global_object;
                        Value::Object(global)
                    }
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => crate::context::to_object(agent, &this)?,
                }
            }
        } else {
            Value::Undefined
        };
        let result = {
            let _p = phases::call_enter(phases::CALL_RUN);
            run_compiled_body(
                agent,
                strict,
                ir,
                args,
                Some(this_value),
                Value::Function(*function),
            )
        };
        // A kind-only engine error escapes the body with the function's realm
        // context still current; surface it as that realm's error object now,
        // so a caller from another realm sees the right constructor (mirrors
        // the slow path below).
        let result = {
            let _p = phases::call_enter(phases::CALL_EXIT);
            match result {
                Err(e) if e.value.is_none() && !agent.pause_in_flight() => {
                    match crate::builtins::error::to_throwable(agent, &e) {
                        Ok(value) => Err(e.with_value(value)),
                        Err(conversion) => Err(conversion),
                    }
                }
                other => other,
            }
        };
        agent.roots.execution_context_stack.pop();
        return result;
    }
    let function_value = function.self_value();
    // Copy only the slots a call reads; the record also holds per-function
    // data (source text, compiled IR, class fields) whose clones would
    // re-allocate on every call.
    let (
        old_env,
        this_mode,
        realm,
        private_environment,
        strict,
        params,
        body,
        declaring_script_or_module,
        ir,
        parse_text,
    ) = {
        let record = agent.ecma_function(&function.id()).ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
        (
            record.environment,
            record.this_mode,
            record.realm,
            record.private_environment,
            record.strict,
            record.params.clone(),
            record.body.clone(),
            record.declaring_script_or_module.clone(),
            record.ir.clone(),
            record.parse_text().cloned(),
        )
    };
    let function_env = new_function_environment(
        Some(old_env),
        function_value,
        Value::Undefined,
        this_mode == ThisMode::Lexical,
    );
    // PrepareForOrdinaryCall (spec 10.2.1 step 3): the callee context's
    // [[ScriptOrModule]] is the caller's — but `import.meta` resolves
    // lexically to the module a function is declared in (spec 13.3.7.1), so
    // a function's declaring module wins over the caller's.
    let caller_script_or_module = agent
        .running_context()
        .ok()
        .and_then(|context| context.script_or_module.clone());
    let script_or_module = declaring_script_or_module.or(caller_script_or_module);
    // The callee's own text, not the caller's: this body's spans are offsets
    // into the text it was parsed from, so a closure it creates must resolve
    // against that text and not against whatever text the caller happens to be
    // running. The caller's is the fallback for a body the engine kept no text
    // for — what this slot carried for every call before it carried the
    // callee's.
    let source = parse_text.or_else(|| {
        agent
            .running_context()
            .ok()
            .and_then(|context| context.source.clone())
    });
    agent.roots.execution_context_stack.push_in_place(|slot| {
        slot.write(ExecutionContext {
            function: Some(function_value),
            realm,
            script_or_module,
            lexical_environment: function_env,
            variable_environment: function_env,
            private_environment,
            source,
            annex_b_hoistable: Default::default(),
            arguments_state: Default::default(),
            position: None,
        });
    });
    let result = (|| -> Result<Value, JsError> {
        // OrdinaryCallBindThis: strict keeps `this` as-is; sloppy coerces
        // undefined/null to the global object and boxes primitives; lexical
        // binds nothing.
        if this_mode != ThisMode::Lexical {
            let this = if this_mode == ThisMode::Sloppy {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => {
                        let global = agent.running_context()?.realm.global_object;
                        Value::Object(global)
                    }
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => crate::context::to_object(agent, &this)?,
                }
            } else {
                this
            };
            function_env.bind_this_value(this)?;
        }
        function_declaration_instantiation(
            agent,
            &function_value,
            &params,
            &body,
            this_mode,
            strict,
            args,
            &function_env,
        )?;
        match ir {
            Some(ir) => {
                run_compiled_body(agent, strict, &ir, args, None, Value::Function(*function))
            }
            None => evaluate_body(agent, &body, strict),
        }
    })();
    // A kind-only engine error escapes the body with the function's realm
    // context still current; surface it as that realm's error object now, so
    // a caller from another realm sees the right constructor (mirrors the
    // certified branch above). A stop's marker is not an engine error.
    let result = match result {
        Err(e) if e.value.is_none() && !agent.pause_in_flight() => {
            match crate::builtins::error::to_throwable(agent, &e) {
                Ok(value) => Err(e.with_value(value)),
                Err(conversion) => Err(conversion),
            }
        }
        other => other,
    };
    agent.roots.execution_context_stack.pop();
    result
}

/// OrdinaryCallEvaluateBody: evaluate the body; a `return` completion is the
/// result, any other normal completion yields *undefined* (spec 15.2.2).
pub(crate) fn evaluate_body(
    agent: &mut Agent,
    body: &Block,
    strict: bool,
) -> Result<Value, JsError> {
    let completion = eval_statement_list(agent, &body.stmts, strict)?;
    body_completion_to_value(completion)
}

/// Map a function body's completion to its call result (spec 15.2.2): a
/// `return` completion is the value, any other normal completion is
/// *undefined*; an uncaught throw and stray control transfers are errors.
fn body_completion_to_value(completion: Completion) -> Result<Value, JsError> {
    match completion {
        Completion::Return(value) => Ok(value),
        Completion::Normal(_) | Completion::Empty => Ok(Value::Undefined),
        Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
        Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
            ErrorKind::SyntaxError,
            "Illegal break/continue statement".into(),
        )),
    }
}

/// Run an ordinary function body on the step VM. The body runs in the
/// environment `function_declaration_instantiation` installed on the running
/// context; on completion the body env's `using` resources are disposed —
/// top-level `using` binds into the body env, which has no scope-exit step to
/// dispose it (spec 14.2.3 step 6). Ordinary bodies never suspend.
fn run_compiled_body(
    agent: &mut Agent,
    strict: bool,
    ir: &std::rc::Rc<crate::ir::CompiledBody>,
    args: &[Value],
    this_value: Option<Value>,
    function_value: Value,
) -> Result<Value, JsError> {
    // The context is read now, not at entry: a stop below this activation is
    // parked by this call, and by then the call site has been written into this
    // activation's context (`Vm::set_site`), which is what makes the caller's
    // frame report the call the stop interrupted.
    let body_env = agent.running_context()?.lexical_environment;
    let mut vm = {
        let _p = phases::call_enter(phases::CALL_VM);
        agent.take_vm(body_env, strict)
    };
    // The declaring call step said this activation can be parked and resumed
    // (see `Agent::pause_resumable_call`); nothing else can be.
    vm.pause_ok = agent.take_pause_ticket().unwrap_or(false);
    let result = {
        let _p = phases::call_enter(phases::CALL_BODY);
        run_compiled_body_on(
            agent,
            &mut vm,
            ir,
            args,
            this_value,
            function_value,
            body_env,
            false,
        )
    };
    // `ordinary_call` pushed this activation's context before the run and pops
    // it after, so it is still current here; the guard only keeps a defensive
    // path from building a level with no context.
    if agent.pause_in_flight()
        && let Ok(context) = agent.running_context()
    {
        let site = vm.take_pause_site();
        let context = context.clone();
        agent.park_paused_level(crate::agent::PausedLevel {
            vm,
            body: ir.clone(),
            context,
            site,
            kind: crate::agent::LevelKind::Call,
        });
        return result;
    }
    {
        let _p = phases::call_enter(phases::CALL_POOL);
        agent.return_vm(vm);
    }
    result
}

/// The body of [`run_compiled_body`] on a caller-provided `Vm` (C3's nested
/// interpreter activation): `agent` already has the callee's execution context
/// pushed, and the caller has rebound `vm`'s env/strictness and parked whatever
/// else the nested run must not observe. Used by the pooled path above and by
/// `Vm::run_certified_call_nested`.
///
/// `frame_prepared` is `true` when the caller has already carved the callee's
/// frame (C3.2: a flat `vm.stack` segment addressed by `leaf_frame_base`), so
/// the certified frame setup is skipped; the pooled path and the C3a park path
/// pass `false` and let `setup_certified_frame` fill `vm.frame`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_compiled_body_on(
    agent: &mut Agent,
    vm: &mut crate::ir::Vm,
    ir: &std::rc::Rc<crate::ir::CompiledBody>,
    args: &[Value],
    this_value: Option<Value>,
    function_value: Value,
    body_env: crate::env::EnvRef,
    frame_prepared: bool,
) -> Result<Value, JsError> {
    // Cut 47: the closure whose body is running — the JIT's
    // `TailCallSelfCheck` compares the resolved callee against it to
    // recognize a global-name self-tail-call. Updated by
    // `tail_prepare_ordinary` when a tail call replaces the frame.
    vm.current_function = Some(function_value);
    // Cut 45: the running body — reassigned when a compiled body's tail call
    // replaces the frame (the loop below re-enters with the new body).
    let mut ir = ir.clone();
    // Cut 3 continuation (per-iteration loop heads): the certified body's
    // capture context is fixed for the run — the per-iteration loop
    // machinery copies fresh head bindings from it.
    if ir.scope.is_some() {
        vm.body_context = Some(body_env);
    }
    // A certified body with no bindings (frame_size 0) never reads the
    // frame — `Vm::new` already left the inline buffer in place — so the
    // slot-by-slot setup is skipped entirely. A caller that already carved the
    // frame (C3.2) skips the whole setup too.
    if !frame_prepared && let Some(scope) = &ir.scope {
        let _p = phases::call_enter(phases::CALL_SETUP);
        vm.setup_certified_frame(scope, args, this_value);
    }
    // The JIT path (when installed): the general path runs certified bodies
    // that may contain calls (leaf bodies never do — `steps_are_leaf`
    // excludes every call step). A body with compiled machine code runs it
    // here instead of `vm.start`'s interpreter dispatch; a body without
    // compiled code (or no hook) falls through. A JIT-compilable body has
    // no `using` resources (those steps bail), so the disposal tail below
    // is a no-op for it. A compiled body whose machine code performed a
    // tail-call frame replacement loops on the next body with the SAME Vm
    // (its frame is already set up), so a deep TCO chain never grows the
    // native stack.
    if ir.scope.is_some() {
        loop {
            match crate::jit::run_jit_body(agent, vm, &ir, ir.self_call_eligible())? {
                crate::jit::JitRunOutcome::Value(value) => {
                    let result = crate::eval::dispose_env_resources(
                        agent,
                        &body_env,
                        Ok(Completion::Return(value)),
                    );
                    let completion = result?;
                    return body_completion_to_value(completion);
                }
                crate::jit::JitRunOutcome::TailReplaced => {
                    // `tail_prepare_ordinary` swapped the execution context
                    // and reset/bound the Vm for the next body.
                    ir = vm
                        .tail_replaced
                        .take()
                        .expect("a tail replacement carries the next body");
                }
                crate::jit::JitRunOutcome::Suspended(_) => {
                    // A suspension only happens in a generator/async body,
                    // which runs through its own driver — never here.
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "ordinary function suspended unexpectedly".into(),
                    ));
                }
                crate::jit::JitRunOutcome::Interp => break,
            }
        }
    }
    let completion = match vm.start(agent, &ir) {
        Ok(VmOutcome::Completed(completion)) => completion,
        Ok(VmOutcome::Suspended(_)) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "ordinary function suspended unexpectedly".into(),
            ));
        }
        // `run_inner`'s driver consumes tail calls internally; an escaped one
        // is an internal invariant violation.
        Ok(VmOutcome::TailCall(_)) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "tail call escaped the driver".into(),
            ));
        }
        // `run_inner`'s driver performs a withdrawn call before the body can
        // complete; an escaped one is an internal invariant violation.
        Ok(VmOutcome::Call) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "withdrawn call escaped the driver".into(),
            ));
        }
        Ok(VmOutcome::Paused(info)) => {
            // The stop is this activation's own: record it and let the marker
            // unwind. The owner of this `Vm` parks the activation; nothing here
            // may dispose the body env, because the run is not finished.
            agent.set_pause_info(info);
            agent.set_pause_in_flight();
            return Err(crate::ir::pause_unwinds());
        }
        // The body env's `using` resources dispose on an abrupt error too
        // (spec 14.2.3 step 6, mirroring the walker's eval_statement_list);
        // a throwing disposal folds into the error as a SuppressedError. A
        // stop's marker is not a throw: the run is parked, not over.
        Err(error) => {
            if agent.pause_in_flight() {
                return Err(error);
            }
            return Err(body_error_after_disposal(agent, &body_env, error));
        }
    };
    finish_call_level(agent, &body_env, completion)
}

/// Finish an ordinary body that ran to completion: dispose the body env's
/// `using` resources (spec 14.2.3 step 6) and map the completion to the call
/// result. Shared with a resumed activation, which reaches the same point with
/// the completion its parked run produced (`eval::resume_paused`).
pub(crate) fn finish_call_level(
    agent: &mut Agent,
    body_env: &crate::env::EnvRef,
    completion: Completion,
) -> Result<Value, JsError> {
    let result = crate::eval::dispose_env_resources(agent, body_env, Ok(completion));
    let completion = result?;
    body_completion_to_value(completion)
}

/// Finish a parked activation: a call maps its completion to the call's result,
/// a `new` maps it to the constructed object (`.notes/chromium-facade.md`
/// section 14.4).
pub(crate) fn finish_level(
    agent: &mut Agent,
    kind: crate::agent::LevelKind,
    body_env: &crate::env::EnvRef,
    completion: Completion,
) -> Result<Value, JsError> {
    match kind {
        crate::agent::LevelKind::Construct { this, this_env } => {
            finish_construct_level(agent, body_env, completion, this, this_env)
        }
        crate::agent::LevelKind::Script | crate::agent::LevelKind::Call => {
            finish_call_level(agent, body_env, completion)
        }
    }
}

/// Finish a constructor body that ran to completion: dispose the body env's
/// `using` resources, then apply spec 10.2.1 [[Construct]] steps 15-21 — an
/// object return wins, a base constructor falls back to the `this` the engine
/// bound, and a derived one to the `this` its `super()` bound.
pub(crate) fn finish_construct_level(
    agent: &mut Agent,
    body_env: &crate::env::EnvRef,
    completion: Completion,
    this: Value,
    this_env: Option<crate::env::EnvRef>,
) -> Result<Value, JsError> {
    let result = crate::eval::dispose_env_resources(agent, body_env, Ok(completion));
    let completion = result?;
    let derived = this_env.is_some();
    match completion {
        Completion::Return(value) => match value.kind() {
            ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
            _ if derived => {
                if matches!(value.kind(), ValueKind::Undefined) {
                    this_env
                        .as_ref()
                        .expect("a derived constructor carries its FunctionEnv")
                        .get_this_binding()
                } else {
                    Err(JsError::new(
                        ErrorKind::TypeError,
                        "Derived constructors may only return object or undefined".into(),
                    ))
                }
            }
            _ => Ok(this),
        },
        Completion::Normal(_) | Completion::Empty => match &this_env {
            Some(env) => env.get_this_binding(),
            None => Ok(this),
        },
        Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
        Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
            ErrorKind::SyntaxError,
            "Illegal break/continue statement".into(),
        )),
    }
}

/// CreateUnmappedArgumentsObject (spec 10.4.4.9): the strict-mode arguments
/// object — indexed properties + `length`, with a throwing `callee`
/// accessor. The certified body's `Step::CreateArguments` uses it (Cut 3
/// continuation, unmapped slice).
pub(crate) fn create_unmapped_arguments_object(
    agent: &mut Agent,
    args: &[Value],
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    create_unmapped_arguments_object_in_realm(realm, args)
}

/// [`create_unmapped_arguments_object`] against an explicit realm — the
/// deferred-materialization path uses the activation's own realm from its
/// execution context rather than the ambient one.
pub(crate) fn create_unmapped_arguments_object_in_realm(
    realm: Handle<Realm>,
    args: &[Value],
) -> Result<Value, JsError> {
    let arguments_prototype = realm
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let thrower = realm.intrinsics.throw_type_error().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "%ThrowTypeError% intrinsic missing".into(),
        )
    })?;
    let iterator = arguments_iterator_value(&realm);
    let (object, adopted) =
        JsObject::unmapped_arguments_object_create(arguments_prototype, args, thrower, iterator)?;
    finish_arguments_object(object, adopted, iterator)
}

/// CreateMappedArgumentsObject (spec 10.4.4.2): the sloppy-mode arguments
/// object aliasing the formal parameters. The live index -> parameter bindings
/// live on the object's `ArgumentsSlots`, and the runtime's binding hooks
/// (`mapped_binding_get`/`mapped_binding_set`) read and write the parameter
/// environment `env`. Joins @@iterator to %Array.prototype.values% (a Phase 8
/// join the crux creation site cannot make), mirroring the unmapped path.
pub(crate) fn create_mapped_arguments_object(
    agent: &mut Agent,
    func: Value,
    args: &[Value],
    formals: &[JsString],
    env: EnvRef,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    create_mapped_arguments_object_in_realm(realm, func, args, formals, env)
}

/// [`create_mapped_arguments_object`] against an explicit realm — the
/// deferred-materialization path uses the activation's own realm from its
/// execution context rather than the ambient one.
pub(crate) fn create_mapped_arguments_object_in_realm(
    realm: Handle<Realm>,
    func: Value,
    args: &[Value],
    formals: &[JsString],
    env: EnvRef,
) -> Result<Value, JsError> {
    let arguments_prototype = realm
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let iterator = arguments_iterator_value(&realm);
    let (object, adopted) = JsObject::mapped_arguments_object_create(
        arguments_prototype,
        func,
        formals,
        args,
        Some(env.as_any()),
        iterator,
    )?;
    finish_arguments_object(object, adopted, iterator)
}

/// CreateMappedArgumentsObject from the interned formal-parameter names the
/// compiled `CreateArguments` step carries.
pub(crate) fn create_mapped_arguments_object_atoms(
    agent: &mut Agent,
    func: Value,
    args: &[Value],
    formals: &[crux::AtomId],
    env: EnvRef,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let arguments_prototype = realm
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let iterator = arguments_iterator_value(&realm);
    let (object, adopted) = JsObject::mapped_arguments_object_create_atoms(
        arguments_prototype,
        func,
        formals,
        args,
        Some(env.as_any()),
        iterator,
    )?;
    finish_arguments_object(object, adopted, iterator)
}

/// Rebuild a mapped arguments object whose live bindings a snapshot recorded.
pub(crate) fn restore_mapped_arguments_object(
    agent: &mut Agent,
    func: Value,
    bindings: &[crux::object::ArgumentBinding],
    args: &[Value],
    env: EnvRef,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let arguments_prototype = realm
        .intrinsics
        .object_prototype()
        .and_then(|value| crate::context::as_object(&value));
    let iterator = arguments_iterator_value(&realm);
    let (object, adopted) = JsObject::mapped_arguments_object_restore(
        arguments_prototype,
        func,
        bindings,
        args,
        Some(env.as_any()),
        iterator,
    )?;
    finish_arguments_object(object, adopted, iterator)
}

fn arguments_iterator_value(realm: &crate::realm::Realm) -> Value {
    realm
        .intrinsics
        .array_prototype_values()
        .unwrap_or(Value::Undefined)
}

/// Return the fresh arguments object, joining `@@iterator` only when the shared
/// shape could not carry it (it can fork a map, a GC allocation, so root the
/// object across the fallback define).
fn finish_arguments_object(
    object: Handle<JsObject>,
    adopted: bool,
    iterator: Value,
) -> Result<Value, JsError> {
    let value = Value::Object(object);
    if adopted {
        return Ok(value);
    }
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    attach_arguments_iterator(&value, iterator)?;
    Ok(value)
}

/// Record the activation's materialized `arguments` object on its execution
/// context (for the legacy `Function.prototype.arguments` accessor). `current`
/// is the Vm's running function; a leaf run pushes no context of its own, so
/// skip the record when the running context still names a caller.
pub(crate) fn record_live_arguments(
    agent: &mut Agent,
    current: Option<Value>,
    value: Value,
) -> Result<(), JsError> {
    record_arguments_state(agent, current, ArgumentsState::Live(value))
}

/// Record that this activation's arguments object was elided at entry: the
/// legacy accessor materializes the exact object on demand from `args`.
pub(crate) fn record_deferred_arguments(
    agent: &mut Agent,
    current: Option<Value>,
    args: crate::context::CallArgs,
) -> Result<(), JsError> {
    record_arguments_state(agent, current, ArgumentsState::Deferred(args))
}

fn record_arguments_state(
    agent: &mut Agent,
    current: Option<Value>,
    state: ArgumentsState,
) -> Result<(), JsError> {
    let owns_context = current.is_some_and(|current| {
        agent
            .running_context()
            .ok()
            .and_then(|context| context.function)
            .is_some_and(|function| crux::ops::same_value(&function, &current))
    });
    if owns_context {
        let context = agent.running_context_mut()?;
        *context.arguments_state.borrow_mut() = state;
    }
    Ok(())
}

/// Materialize the exact arguments object a deferred activation would have
/// built at entry, using the activation's own function, realm, environment,
/// and argument values (spec 10.4.4.2 / 10.4.4.9).
pub(crate) fn materialize_deferred_arguments(
    agent: &mut Agent,
    realm: Handle<Realm>,
    function: Value,
    args: &[Value],
    env: EnvRef,
) -> Result<Value, JsError> {
    let record = match function.kind() {
        ValueKind::Function(func) => agent
            .ecma_function(&func.id())
            .map(|data| (data.params.clone(), data.strict)),
        _ => None,
    };
    let Some((params, strict)) = record else {
        return create_unmapped_arguments_object_in_realm(realm, args);
    };
    if strict || !is_simple_parameter_list(&params) {
        return create_unmapped_arguments_object_in_realm(realm, args);
    }
    let mut formals = Vec::with_capacity(params.len());
    for param in params.iter() {
        let BindingPattern::Ident(name) = &param.pattern else {
            return create_unmapped_arguments_object_in_realm(realm, args);
        };
        formals.push(crux::lookup(*name));
    }
    create_mapped_arguments_object_in_realm(realm, function, args, &formals, env)
}

/// The running activation's already-materialized arguments object, if the
/// legacy accessor or an earlier shadowed apply built one. A `Deferred` or
/// `Unset` activation has none yet.
pub(crate) fn live_activation_arguments(agent: &Agent) -> Option<Value> {
    let context = agent.running_context().ok()?;
    match &*context.arguments_state.borrow() {
        ArgumentsState::Live(value) => Some(*value),
        _ => None,
    }
}

/// The running activation's arguments object, materializing it from the
/// activation's call args when its context only carries a deferred marker
/// (the shadowed-`apply` fallback of a qualified wrapper). A `Live` object is
/// returned unchanged so the legacy `Function.prototype.arguments` accessor
/// and the forwarding site observe one stable object.
pub(crate) fn ensure_activation_arguments(
    agent: &mut Agent,
    args: &[Value],
) -> Result<Value, JsError> {
    let (state, realm, env, function) = {
        let context = agent.running_context()?;
        (
            context.arguments_state.borrow().clone(),
            context.realm,
            context.lexical_environment,
            context.function,
        )
    };
    match state {
        ArgumentsState::Live(value) => Ok(value),
        ArgumentsState::Unset | ArgumentsState::Deferred(_) => {
            let function = function.ok_or_else(|| {
                JsError::new(
                    ErrorKind::ReferenceError,
                    "the running activation has no function".into(),
                )
            })?;
            let value = materialize_deferred_arguments(agent, realm, function, args, env)?;
            let context = agent.running_context_mut()?;
            *context.arguments_state.borrow_mut() = ArgumentsState::Live(value);
            Ok(value)
        }
    }
}

/// spec 10.4.4.2 step 25 / 10.4.4.9 step 6: join @@iterator to the realm's
/// %Array.prototype.values% when the shared arguments shape did not fit the
/// inline field area. The runtime supplies the intrinsic because crux cannot
/// name a realm value; the fast define keeps the fresh arguments object's
/// deferred property storage without the full define path.
fn attach_arguments_iterator(value: &Value, values: Value) -> Result<(), JsError> {
    let Some(obj) = crate::context::as_object(value) else {
        return Ok(());
    };
    let key = crux::property::PropertyKey::Symbol(crux::symbol::iterator());
    if !obj.fresh_arguments_data_define(&key, values, true, false, true) {
        obj.define_property_key(
            &key,
            &crux::property::PropertyDescriptor {
                value: Some(values),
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

/// Dispose a body environment after an abrupt engine error, folding disposal
/// errors into the error (spec 9.4.3) and returning the resulting error.
pub(crate) fn body_error_after_disposal(
    agent: &mut Agent,
    env: &EnvRef,
    error: JsError,
) -> JsError {
    match crate::eval::dispose_env_resources(agent, env, Err(error)) {
        Ok(Completion::Throw(value)) => crate::flow::uncaught_error(value),
        Ok(_) => JsError::new(ErrorKind::TypeError, "Uncaught disposal error".into()),
        Err(error) => error,
    }
}

/// The `[[Construct]]` of an ordinary function (spec 10.2.1): create `this`
/// from the constructor's prototype, bind it, and run the body. Base class
/// constructors initialize instance fields before the body; derived
/// constructors leave `this` uninitialized until `super()` binds it.
/// Whether `value` is a Proxy whose [[ProxyHandler]] slot has been cleared
/// (spec 10.5.13): its internal methods all throw a TypeError.
fn is_revoked_proxy(value: &Value) -> bool {
    matches!(
        value.kind(),
        ValueKind::Object(obj)
            if matches!(&obj.kind, crux::object::ObjectKind::Proxy(slots) if slots.target.borrow().is_none())
    )
}

/// The interned "prototype" atom, resolved once: the member-value-cell
/// oracle a constructor's `prototype` read is keyed on.
fn prototype_atom() -> crux::AtomId {
    use std::sync::OnceLock;
    static ATOM: OnceLock<crux::AtomId> = OnceLock::new();
    *ATOM.get_or_init(|| crux::string::intern_utf8("prototype"))
}

/// The four atoms of the deferred boilerplate own properties, interned once:
/// the keyed observation barrier compares against them on the function-receiver
/// property paths.
fn function_prop_atoms() -> &'static [crux::AtomId; 4] {
    use std::sync::OnceLock;
    static ATOMS: OnceLock<[crux::AtomId; 4]> = OnceLock::new();
    ATOMS.get_or_init(|| {
        [
            crux::string::intern_utf8("length"),
            crux::string::intern_utf8("name"),
            crux::string::intern_utf8("caller"),
            crux::string::intern_utf8("arguments"),
        ]
    })
}

/// OrdinaryCreateFromConstructor (spec 10.2.4): the `this` object of a base
/// constructor call — newTarget's `prototype` (an object — including a
/// function value), falling back to %Object.prototype% when it isn't an
/// object (S13.2.2_A3_T1).
pub(crate) fn construct_this_object(
    agent: &mut Agent,
    new_target: &Value,
) -> Result<Value, JsError> {
    // The constructor's `prototype` (spec 10.1.1.2 step 1): the common
    // shape is an own data property, served exactly by the shared (function
    // id, "prototype") member value cell when warm — the value oracle the
    // L1c record-discipline work keeps exact (every warm L1a store fronts
    // it; every structural change bumps past it), so a VALUE write to
    // `prototype` can never leave a stale cached prototype behind. The Cut
    // 26 generation-keyed construct cache is gone: a generation stamp
    // cannot distinguish a value write to `prototype` from an unrelated
    // write, so a warm store that stopped bumping would serve a stale
    // value. A cold/evicted cell — or a non-own/exotic `prototype` (a bound
    // function; a proxy newTarget stays on the uncached path) — resolves
    // through the full Get and warms the cell only when the resolve landed
    // on an own data property (the member value cells never hold accessor
    // or inherited values).
    let prototype = if let ValueKind::Function(function) = new_target.kind() {
        // The member value cells are keyed on the JsObject id (the writes
        // and reads the cell mirrors use `object.id()`), NOT the Function
        // record id — keying on the wrong id would orphan the construct's
        // oracle read from every warm-store front.
        let object = function.object_handle();
        let id = object.id();
        let name = prototype_atom();
        let index = crate::ir::Vm::member_value_cell_index(id, name);
        let cell = agent.roots.member_value_cells[index].get();
        if cell.id == id && cell.name == name && cell.generation == object.generation() {
            cell.value
        } else {
            let value = crate::context::get_property(
                agent,
                new_target,
                &JsString::from_utf8("prototype"),
                *new_target,
            )?;
            let key = crux::PropertyKey::String(name);
            let own_data = match object.property_slot(&key) {
                Some(slot) => {
                    let props = object.properties.borrow();
                    match props.get(slot) {
                        Some((stored, property)) => {
                            *stored == key
                                && matches!(property.kind, crux::object::PropertyKind::Data { .. })
                        }
                        None => false,
                    }
                }
                None => false,
            };
            if own_data {
                agent.roots.member_value_cells[index].set(crate::ir::MemberValueCell {
                    id,
                    name,
                    generation: object.generation(),
                    value,
                });
            }
            value
        }
    } else {
        crate::context::get_property(
            agent,
            new_target,
            &JsString::from_utf8("prototype"),
            *new_target,
        )?
    };
    let proto = match crate::context::as_object(&prototype) {
        Some(obj) => Some(obj),
        None => {
            // GetFunctionRealm (spec 10.2.5): a revoked Proxy throws.
            if is_revoked_proxy(new_target) {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Cannot perform operation on a revoked Proxy".into(),
                ));
            }
            crate::context::get_function_realm(agent, new_target)?
                .intrinsics
                .object_prototype()
                .and_then(|value| crate::context::as_object(&value))
        }
    };
    // Cut 35 slice 30: for hot constructors, pre-warm the member store cache
    // so the first `this.x =` hit the cache on construct instead of walking
    // the prototype chain. The resolve (a chain walk) runs only when the
    // direct-mapped cache entry is missing or stale — a hit by (proto,
    // atom) skips it, so the hot loop pays one cache-compare per property
    // instead of a chain walk per construct.
    if let Some(proto_obj) = proto
        && let ValueKind::Function(func) = new_target.kind()
        && let Some((count, arr)) =
            agent.construct_property_patterns[crate::ir::construct_pattern_index(func.id())]
        && count > 0
    {
        for &name in &arr[..count as usize] {
            let index = crate::ir::Vm::member_store_cell_index(proto_obj.id(), name);
            let stale = agent.member_store_cells[index]
                .is_none_or(|(pid, pname, _, _)| pid != proto_obj.id() || pname != name);
            if stale
                && let Some((proto_id, proto_atom, len, gens)) =
                    crate::ir::Vm::member_store_cell_resolve_raw(agent, proto_obj, name)
            {
                agent.member_store_cells[index] = Some((proto_id, proto_atom, len, gens));
            }
        }
        // Part B, B5.4: constructor boilerplate — pre-build the final map
        // from the recorded `this.*` pattern and start every construct on it,
        // so the body's stores are in-place field writes (no per-store map
        // transition, stable (map_id, name) cache keys). The cache is
        // re-validated against the function object's generation (a
        // `prototype` redefine/delete bumps it) and the prototype's
        // identity; a miss rebuilds from the shared empty map. A field the
        // body never writes stays unset, which the map read path treats as
        // absent (it falls through to the property vector / prototype
        // chain), so a conditional store cannot mask an inherited property.
        let index = crate::ir::construct_pattern_index(func.id());
        let generation = func.object.generation();
        let cached = agent.roots.construct_maps[index].get();
        let map = match cached {
            Some(cell)
                if cell.id == func.id()
                    && cell.proto_id == proto_obj.id()
                    && cell.generation == generation =>
            {
                cell.map
            }
            _ => {
                let mut map = crux::canonical_empty_map(Some(proto_obj));
                let mut complete = true;
                for &name in &arr[..count as usize] {
                    // Presize only pre-describes keys below INLINE_FIELDS: a
                    // pre-described key's storage is its in-object hole, the
                    // only kind a body may leave unset (an unset field reads
                    // as absent). A descriptor at/above INLINE_FIELDS is
                    // vector-addressed at the ordinal, so the map must never
                    // describe such a key before the body has appended it.
                    // A longer pattern leaves the object on the partial
                    // shape; its later fields transition on store (aligned
                    // appends fork shared child maps).
                    if map.descriptor_count() >= crux::object::INLINE_FIELDS {
                        complete = false;
                        break;
                    }
                    if let Some(child) = map.get_or_create_child(
                        crux::PropertyKey::String(name),
                        crux::MapAttrs::new(true, true, true),
                    ) {
                        map = child;
                    } else {
                        complete = false;
                        break;
                    }
                }
                if complete {
                    agent.roots.construct_maps[index].set(Some(crate::ir::ConstructMapCell {
                        id: func.id(),
                        proto_id: proto_obj.id(),
                        generation,
                        map,
                    }));
                }
                map
            }
        };
        let receiver =
            crux::object::JsObject::ordinary_object_create_with_map(Some(proto_obj), map);
        // The presize map pre-describes the pattern keys as unwritten holes,
        // so the receiver can be born vector-free (the state a first define
        // would enter anyway): the compiled constructor store then serves
        // even the FIRST body-store fill inline (its machine fill gate
        // requires the deferred state).
        receiver.enter_vector_free();
        return Ok(Value::Object(receiver));
    }
    Ok(Value::Object(JsObject::ordinary_object_create(proto)))
}

/// Run a certified body's compiled machine code when it has some, falling
/// back to the interpreter (`vm.start`). Returns the completion for a compiled
/// run, or `None` when the body runs interpreted. A tail-call frame
/// replacement loops on the next body, like the ordinary call path, so the
/// value that body completes with is this activation's.
///
/// Both certified construct paths called `vm.start` directly, so a class
/// constructor was never JIT-compiled however hot it got: the minified
/// `vscode-oniguruma` UTF-8 encoder constructor ran interpreted while its
/// static helper, on the ordinary call path, was compiled (~5x the
/// per-iteration cost of the compiled loop).
fn run_compiled_construct(
    agent: &mut Agent,
    vm: &mut crate::ir::Vm,
    ir: &std::rc::Rc<crate::ir::CompiledBody>,
) -> Result<Option<Completion>, JsError> {
    let mut body = ir.clone();
    loop {
        let outcome = crate::jit::run_jit_body(agent, vm, &body, body.self_call_eligible())?;
        match outcome {
            crate::jit::JitRunOutcome::Value(value) => return Ok(Some(Completion::Return(value))),
            crate::jit::JitRunOutcome::TailReplaced => {
                body = vm
                    .tail_replaced
                    .take()
                    .expect("a tail replacement carries the next body");
            }
            crate::jit::JitRunOutcome::Suspended(_) => {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "constructor body suspended unexpectedly".into(),
                ));
            }
            crate::jit::JitRunOutcome::Interp => return Ok(None),
        }
    }
}

fn ordinary_construct(
    agent: &mut Agent,
    function: &Handle<Function>,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    // Certified base-constructor fast path (the construct mirror of the
    // certified call): a capture-free certified body needs no FunctionEnv,
    // no declaration instantiation, and no instance-field machinery — its
    // bindings are frame slots and `this` lands in the slot. The record is
    // borrowed, not deep-cloned, so the params/body AST clones the slow
    // path pays per construct disappear. Class constructors with instance
    // fields/private methods keep the slow path (initialize_instance_elements).
    let certified = {
        let data = agent.ecma_function(&function.id()).ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
        if data.this_mode != ThisMode::Lexical
            && data.constructor_kind == ConstructorKind::Base
            && data.fields().is_empty()
            && data.private_methods().is_empty()
        {
            data.ir.clone().and_then(|ir| {
                if ir.scope.is_some() {
                    Some((
                        ir,
                        data.environment,
                        data.realm,
                        data.strict,
                        data.parse_text().cloned(),
                    ))
                } else {
                    None
                }
            })
        } else {
            None
        }
    };
    if let Some((ir, environment, realm, strict, parse_text)) = certified {
        let this = construct_this_object(agent, new_target)?;
        // `this` is a Rust local until it lands in the body's slot (or is
        // returned), across the context/frame setup and the body's allocations.
        // Without this root a body that creates an `arguments` object first
        // lets the collector recycle `this` into it.
        let mut this_roots = crux::heap::RootScope::new();
        this_roots.root_value(this);
        let function_value = function.self_value();
        // Cut 3 continuation: a body whose closures capture bindings needs a
        // per-call capture context (the call path's `new_body_context`), not
        // the bare closure environment. Running it on the closure env instead
        // would make every closure the constructor creates read its free
        // variables through the dynamic env walk — the shape that put
        // closure-heavy constructors (Octane's FluidField, Richards) 100x
        // behind an interpreter. Bodies without capture keep the plain env.
        let body_env = match ir.scope.as_ref() {
            Some(scope) => scope
                .new_body_context(&environment, args)?
                .unwrap_or(environment),
            None => environment,
        };
        // The body observes only the closure environment, the realm, and
        // the frame — mirror the certified call's context
        // (script_or_module and private_environment are never consulted; the
        // source is, for the closures the body creates and for a host's view
        // of the call).
        // The context's `function` is read by a sloppy body's mapped
        // `arguments` creation (Step::CreateArguments, for `callee`), by a
        // stack trace, by a debug session's frame list, and by the legacy
        // `Function.prototype.caller`/`arguments` accessors — which must find
        // this activation to report (or censor) its caller.
        let context_function = Some(function_value);
        agent.roots.execution_context_stack.push_in_place(|slot| {
            slot.write(ExecutionContext {
                function: context_function,
                realm,
                script_or_module: None,
                lexical_environment: body_env,
                variable_environment: body_env,
                private_environment: None,
                source: parse_text,
                annex_b_hoistable: Default::default(),
                arguments_state: Default::default(),
                position: None,
            });
        });
        let result = (|| -> Result<Value, JsError> {
            crate::call_census::count(crate::call_census::POOL_CTOR_CERT);
            let mut vm = agent.take_vm(body_env, strict);
            // Only a `new` the declaring step could resume declares the body
            // parkable (`Agent::pause_resumable_callee`); nothing else can be.
            vm.pause_ok = agent.take_pause_ticket().unwrap_or(false);
            // Closures created inside the body record the running context's
            // lexical env (the capture context pushed above), so a depth-0
            // static context-chain read lands on the right context.
            vm.body_context = Some(body_env);
            vm.lexical_env = body_env;
            // Cut 62: the certified construct's `new.target` — the body's
            // `Step::NewTarget` reads this field (the frame-slot model has
            // no FunctionEnv to carry it).
            vm.current_new_target = Some(*new_target);
            if let Some(scope) = &ir.scope {
                vm.setup_frame(scope, args);
                // Cut 3 continuation (unmapped arguments slice): the body's
                // `Step::CreateArguments` needs the call's full argument list.
                if scope.arguments_slot.is_some() {
                    vm.call_args = crate::context::CallArgs::from_slice(args);
                }
                // Cut 3 continuation (this slots): the constructed `this`
                // lands in the body's `this` slot.
                if let Some(slot) = scope.this_slot {
                    *vm.frame.get_mut(slot) = this;
                }
            }
            let compiled = run_compiled_construct(agent, &mut vm, &ir)?;
            let completion = match compiled {
                Some(completion) => completion,
                None => match vm.start(agent, &ir) {
                    Ok(VmOutcome::Completed(completion)) => completion,
                    Ok(VmOutcome::Suspended(_)) => {
                        agent.return_vm(vm);
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "constructor body suspended unexpectedly".into(),
                        ));
                    }
                    // `run_inner`'s driver consumes tail calls internally; an
                    // escaped one is an internal invariant violation.
                    Ok(VmOutcome::TailCall(_)) => {
                        agent.return_vm(vm);
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "tail call escaped the driver".into(),
                        ));
                    }
                    // `run_inner`'s driver performs a withdrawn call before the
                    // body can complete; an escaped one is an internal invariant
                    // violation.
                    Ok(VmOutcome::Call) => {
                        agent.return_vm(vm);
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "withdrawn call escaped the driver".into(),
                        ));
                    }
                    Ok(VmOutcome::Paused(info)) => {
                        // The stop is this activation's own: park it, and let the
                        // marker unwind into the step that built the `new`.
                        agent.set_pause_info(info);
                        agent.set_pause_in_flight();
                        if let Ok(context) = agent.running_context() {
                            let site = vm.take_pause_site();
                            let context = context.clone();
                            agent.park_paused_level(crate::agent::PausedLevel {
                                vm,
                                body: ir.clone(),
                                context,
                                site,
                                kind: crate::agent::LevelKind::Construct {
                                    this,
                                    this_env: None,
                                },
                            });
                            return Err(crate::ir::pause_unwinds());
                        }
                        agent.return_vm(vm);
                        return Err(crate::ir::pause_without_run());
                    }
                    Err(error) => {
                        if agent.pause_in_flight() {
                            agent.return_vm(vm);
                            return Err(error);
                        }
                        agent.return_vm(vm);
                        return Err(body_error_after_disposal(agent, &body_env, error));
                    }
                },
            };
            let result = crate::eval::dispose_env_resources(agent, &body_env, Ok(completion));
            agent.return_vm(vm);
            let completion = result?;
            // spec 10.2.1 [[Construct]] steps 15-21 (base): an object
            // return wins; anything else falls back to `this`.
            match completion {
                Completion::Return(value) => match value.kind() {
                    ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                    _ => Ok(this),
                },
                Completion::Normal(_) | Completion::Empty => Ok(this),
                Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
                Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                    ErrorKind::SyntaxError,
                    "Illegal break/continue statement".into(),
                )),
            }
        })();
        agent.roots.execution_context_stack.pop();
        return result;
    }
    let data = agent
        .ecma_function(&function.id())
        .as_deref()
        .cloned()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
    if data.this_mode == ThisMode::Lexical {
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!("{} is not a constructor", type_of(&function.self_value())),
        ));
    }
    let derived = data.constructor_kind == ConstructorKind::Derived;
    // Base constructors create `this` up front (spec 10.2.1 steps 2-4);
    // derived constructors receive it from `super()`.
    let this = if derived {
        Value::Undefined
    } else {
        construct_this_object(agent, new_target)?
    };
    // `this` is a Rust local until it is bound into the function env (base
    // constructors) or returned, across the env/context setup below.
    let mut this_roots = crux::heap::RootScope::new();
    this_roots.root_value(this);
    let function_value = function.self_value();
    let old_env = data.environment;
    let function_env = new_function_environment(Some(old_env), function_value, *new_target, false);
    let caller_script_or_module = agent
        .running_context()
        .ok()
        .and_then(|context| context.script_or_module.clone());
    let script_or_module = data
        .declaring_script_or_module
        .clone()
        .or(caller_script_or_module);
    // The callee's own text; the caller's stands in only when the body has
    // none (see `ordinary_call`'s slow path).
    let source = data.parse_text().cloned().or_else(|| {
        agent
            .running_context()
            .ok()
            .and_then(|context| context.source.clone())
    });
    agent.roots.execution_context_stack.push_in_place(|slot| {
        slot.write(ExecutionContext {
            function: Some(function_value),
            realm: data.realm,
            script_or_module,
            lexical_environment: function_env,
            variable_environment: function_env,
            private_environment: data.private_environment,
            source,
            annex_b_hoistable: Default::default(),
            arguments_state: Default::default(),
            position: None,
        });
    });
    let result = (|| -> Result<Value, JsError> {
        if data.default_derived {
            // spec 15.7.14 step 23 (derived branch): Construct the superclass
            // with the original arguments and the current newTarget — the
            // arguments are passed directly, without the iterator protocol.
            // The default constructor's body is `super(...args)`, so the
            // superclass is GetSuperConstructor — the running constructor's
            // live [[Prototype]] (Object.setPrototypeOf can replace the
            // class-time heritage) — not the captured `super_constructor`.
            let super_ctor = crate::context::get_super_constructor(agent)?;
            let this = crate::function::construct(agent, &super_ctor, args, new_target)?;
            function_env.bind_this_value(this)?;
            initialize_instance_elements(agent, &this, &function_value)?;
            return Ok(this);
        }
        if derived {
            // `this` stays uninitialized: accessing it before `super()` is a
            // ReferenceError (the FunctionEnv's uninitialized status).
        } else {
            function_env.bind_this_value(this)?;
            // spec 10.2.1 steps 8-9: instance fields initialize before the
            // constructor body runs.
            initialize_instance_elements(agent, &this, &function_value)?;
        }
        function_declaration_instantiation(
            agent,
            &function_value,
            &data.params,
            &data.body,
            data.this_mode,
            data.strict,
            args,
            &function_env,
        )?;
        let completed = match &data.ir {
            // A captured binding needs the capture context the construct
            // path does not build (its function env holds `this`); such a
            // body stays on the walked env path.
            Some(ir)
                if ir
                    .scope
                    .as_ref()
                    .is_none_or(|scope| scope.context_names.is_empty()) =>
            {
                let body_env = agent.running_context()?.lexical_environment;
                crate::call_census::count(crate::call_census::POOL_CTOR_SLOW);
                let mut vm = agent.take_vm(body_env, data.strict);
                // Only a `new` the declaring step could resume declares the body
                // parkable (`Agent::pause_resumable_callee`).
                vm.pause_ok = agent.take_pause_ticket().unwrap_or(false);
                // Cut 3 continuation (nested context chains): a certified
                // body's static context-chain reads resolve against its
                // captured environment (its own capture context when it has
                // one, the enclosing body's context otherwise) — the running
                // env at construct can be an unrelated caller.
                if ir.scope.is_some() {
                    vm.body_context = Some(data.environment);
                    // Cut 62: the certified construct's `new.target` (the
                    // frame-slot model has no FunctionEnv to carry it).
                    vm.current_new_target = Some(*new_target);
                    // Closures created inside the certified body record the
                    // running context's lexical environment; the empty
                    // lexical env `function_declaration_instantiation`
                    // installed would misplace their static context-chain
                    // base (a depth-0 read hits the empty env's slot 0 — the
                    // TDZ marker). A certified body never observes the
                    // FunctionEnv's `this`/`arguments` through the env
                    // (closures reading them bail the scan), so the
                    // function's captured environment is the right base for
                    // both the VM walk and the execution context.
                    vm.lexical_env = data.environment;
                    agent.running_context_mut()?.lexical_environment = data.environment;
                }
                if let Some(scope) = &ir.scope {
                    vm.setup_frame(scope, args);
                    // Cut 3 continuation (unmapped arguments slice): the
                    // body's `Step::CreateArguments` needs the call's full
                    // argument list.
                    if scope.arguments_slot.is_some() {
                        vm.call_args = crate::context::CallArgs::from_slice(args);
                    }
                    // Cut 3 continuation (this slots): the constructed
                    // `this` lands in the body's `this` slot. A derived
                    // constructor's `this` is uninitialized until `super()`
                    // (spec 10.2.1.1 [[ThisBindingStatus]]), so the slot
                    // carries the TDZ marker until `Step::SuperCall` binds
                    // it — a read before that throws instead of seeing
                    // `undefined`.
                    if let Some(slot) = scope.this_slot {
                        *vm.frame.get_mut(slot) = if derived {
                            Value::uninitialized()
                        } else {
                            this
                        };
                    }
                }
                let compiled = run_compiled_construct(agent, &mut vm, ir)?;
                let completion = match compiled {
                    Some(completion) => completion,
                    None => match vm.start(agent, ir) {
                        Ok(VmOutcome::Completed(completion)) => completion,
                        Ok(VmOutcome::Suspended(_)) => {
                            agent.return_vm(vm);
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "constructor body suspended unexpectedly".into(),
                            ));
                        }
                        // `run_inner`'s driver consumes tail calls internally; an
                        // escaped one is an internal invariant violation.
                        Ok(VmOutcome::TailCall(_)) => {
                            agent.return_vm(vm);
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "tail call escaped the driver".into(),
                            ));
                        }
                        // `run_inner`'s driver performs a withdrawn call before
                        // the body can complete; an escaped one is an internal
                        // invariant violation.
                        Ok(VmOutcome::Call) => {
                            agent.return_vm(vm);
                            return Err(JsError::new(
                                ErrorKind::TypeError,
                                "withdrawn call escaped the driver".into(),
                            ));
                        }
                        Ok(VmOutcome::Paused(info)) => {
                            // The stop is this activation's own: park it with the
                            // `this` binding the resume has to fall back to (a
                            // derived constructor's comes from `super()`, so the
                            // FunctionEnv travels with the level), then let the
                            // marker unwind into the step that built the `new`.
                            agent.set_pause_info(info);
                            agent.set_pause_in_flight();
                            if let Ok(context) = agent.running_context() {
                                let site = vm.take_pause_site();
                                let context = context.clone();
                                let kind = if derived {
                                    crate::agent::LevelKind::Construct {
                                        this: Value::Undefined,
                                        this_env: Some(function_env),
                                    }
                                } else {
                                    crate::agent::LevelKind::Construct {
                                        this,
                                        this_env: None,
                                    }
                                };
                                agent.park_paused_level(crate::agent::PausedLevel {
                                    vm,
                                    body: ir.clone(),
                                    context,
                                    site,
                                    kind,
                                });
                                return Err(crate::ir::pause_unwinds());
                            }
                            agent.return_vm(vm);
                            return Err(crate::ir::pause_without_run());
                        }
                        Err(error) => {
                            if agent.pause_in_flight() {
                                agent.return_vm(vm);
                                return Err(error);
                            }
                            agent.return_vm(vm);
                            return Err(body_error_after_disposal(agent, &body_env, error));
                        }
                    },
                };
                let result = crate::eval::dispose_env_resources(agent, &body_env, Ok(completion));
                agent.return_vm(vm);
                result?
            }
            _ => eval_statement_list(agent, &data.body.stmts, data.strict)?,
        };
        // spec 10.2.1 [[Construct]] steps 15-21: an object return wins; a base
        // constructor falls back to `this`; a derived constructor returns the
        // `super()`-bound `this` (or throws on any other value).
        match completed {
            Completion::Return(value) => match value.kind() {
                ValueKind::Object(_) | ValueKind::Function(_) => Ok(value),
                _ if derived => {
                    if matches!(value.kind(), ValueKind::Undefined) {
                        function_env.get_this_binding()
                    } else {
                        Err(JsError::new(
                            ErrorKind::TypeError,
                            "Derived constructors may only return object or undefined".into(),
                        ))
                    }
                }
                _ => Ok(this),
            },
            Completion::Normal(_) | Completion::Empty => {
                if derived {
                    function_env.get_this_binding()
                } else {
                    Ok(this)
                }
            }
            Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
            Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                ErrorKind::SyntaxError,
                "Illegal break/continue statement".into(),
            )),
        }
    })();
    agent.roots.execution_context_stack.pop();
    result
}

/// InitializeInstanceElements (spec 7.3.27): define `ctor`'s instance
/// private methods and fields on `obj` in order, evaluating each initializer
/// with `this` = obj.
pub fn initialize_instance_elements(
    agent: &mut Agent,
    obj: &Value,
    ctor: &Value,
) -> Result<(), JsError> {
    let ValueKind::Function(ctor) = ctor.kind() else {
        return Ok(());
    };
    let data = agent.ecma_function(&ctor.id()).as_deref().cloned();
    let Some(data) = data else {
        return Ok(());
    };
    let ValueKind::Object(obj) = obj.kind() else {
        return Ok(());
    };
    // Private methods/accessors first (spec 7.3.27 step 1); both private
    // methods and fields cannot be added to a non-extensible object (spec
    // 10.2.10 step 1 / 10.2.13).
    for method in data.private_methods() {
        if !obj.is_extensible()? {
            return Err(private_add_extensible_error());
        }
        crate::host::ensure_can_add_private_element(agent, Value::Object(obj))?;
        obj.private_element_add(method.clone())?;
    }
    // Decorator initializers registered by non-static method/get/set
    // decorators run before the fields (proposal: initializers), in
    // registration order, with the instance as `this`.
    for initializer in data.decorator_initializers() {
        call(agent, initializer, Value::Object(obj), &[])?;
    }
    // Fields (spec 7.3.27 step 2): private fields via PrivateFieldAdd.
    for field in data.fields() {
        // DefineField (spec 7.3.23): the initializer runs in the class scope
        // with the current `this` (the running context already chains to the
        // class environment through the constructor's [[Environment]]). A
        // direct eval inside an initializer applies the "Eval Inside
        // Initializer" early errors (spec 19.2.1.1).
        let mut value = match &field.init {
            Some(init) => {
                agent.field_initializer_depth += 1;
                // The initializer runs in a function context of its own
                // (spec 15.7.14 FieldDefinition): `new.target` is
                // *undefined* there, `this` is the instance, and `super`
                // resolves through the constructor's [[HomeObject]] (the
                // class prototype). A direct eval inside the initializer
                // inherits this context, so its `new.target` is also
                // *undefined*.
                let init_env = crate::env::new_function_environment(
                    Some(agent.running_context()?.lexical_environment),
                    Value::Function(ctor),
                    Value::Undefined,
                    false,
                );
                init_env.bind_this_value(Value::Object(obj))?;
                let saved_lexical = agent.running_context_mut()?.lexical_environment;
                agent.running_context_mut()?.lexical_environment = init_env;
                let result = eval_expr(agent, init, true);
                agent.running_context_mut()?.lexical_environment = saved_lexical;
                agent.field_initializer_depth -= 1;
                result?
            }
            None => Value::Undefined,
        };
        // Field-decorator value initializers compose in reverse (proposal).
        for initializer in field.decorator_inits.iter().rev() {
            value = call(agent, initializer, Value::Object(obj), &[value])?;
        }
        // spec 15.7.14 Initializer: an anonymous function definition takes
        // the field name ([[ClassFieldInitializerName]]), a private field's
        // including its `#`.
        if field
            .init
            .as_ref()
            .is_some_and(crate::function::is_anonymous_function_definition)
        {
            let name = match field.private_atom {
                Some(atom) => {
                    JsString::from_utf8(&format!("#{}", crux::lookup(atom).to_string_lossy()))
                }
                None => crate::expr::property_key_display(&field.name),
            };
            set_function_name(&value, &name, None)?;
        }
        if let Some(name_id) = field.private_name {
            // The initializer may have made `this` non-extensible; the add
            // still fails then (spec 10.2.10 step 1).
            if !obj.is_extensible()? {
                return Err(private_add_extensible_error());
            }
            crate::host::ensure_can_add_private_element(agent, Value::Object(obj))?;
            obj.private_element_add(crux::object::PrivateElement {
                name_id,
                kind: crux::object::PrivateElementKind::Field(value),
            })?;
        } else {
            // DefineField on a deferred namespace: the receiver descriptor
            // read triggers the module's evaluation (import-defer
            // [[DefineOwnProperty]] step 2 — the [[GetOwnProperty]] probe).
            crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, &field.name)?;
            obj.create_data_property_or_throw_key(&field.name, value)?;
        }
        // Field-decorator `addInitializer` callbacks run after the field is set.
        for initializer in &field.extra_inits {
            call(agent, initializer, Value::Object(obj), &[])?;
        }
    }
    Ok(())
}

fn private_add_extensible_error() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "Cannot add private field to a non-extensible object".into(),
    )
}

/// FunctionDeclarationInstantiation (spec 16.1.8): bind the parameters,
/// create the `arguments` object, hoist var bindings (initialized to
/// *undefined*) and top-level function declarations, and set up the lexical
/// environment for the body. Non-simple parameter lists (defaults, rest,
/// destructuring) bind in a separate parameter environment via
/// IteratorBindingInitialization.
/// FunctionDeclarationInstantiation (spec 16.1.8): bind formals, arguments,
/// vars, and functions into the function environment. Shared with the
/// async-function machinery.
///
/// Takes the call-relevant slots rather than the whole record: the record
/// also holds the function's source text and compiled IR, whose clones would
/// re-allocate on every call.
#[allow(clippy::too_many_arguments)]
pub(crate) fn function_declaration_instantiation(
    agent: &mut Agent,
    function_value: &Value,
    params: &[BindingElement],
    body: &Block,
    this_mode: ThisMode,
    strict: bool,
    args: &[Value],
    function_env: &EnvRef,
) -> Result<(), JsError> {
    let simple = is_simple_parameter_list(params);

    // BoundNames of the formal parameters.
    let mut param_names: Vec<JsString> = Vec::new();
    for param in params {
        bound_names(&param.pattern, &mut param_names);
    }

    // The arguments object (spec 16.1.8 steps 20-23).
    let lexical_names = top_level_lexically_declared_names(&body.stmts);
    let func_names: Vec<JsString> = body
        .stmts
        .iter()
        .filter_map(|s| match &s.kind {
            StmtKind::FunctionDecl(f) => f.name.map(crux::lookup),
            _ => None,
        })
        .collect();
    let arguments_obj_needed = !(this_mode == ThisMode::Lexical
        || param_names.contains(&JsString::from_utf8("arguments"))
        || (simple
            && (func_names.contains(&JsString::from_utf8("arguments"))
                || lexical_names.contains(&JsString::from_utf8("arguments")))));

    // The environment split (spec 16.1.8 steps 38-43): a non-simple
    // parameter list binds in its own environment, and the body's vars live
    // in a further environment so defaults cannot see them.
    let (param_env, variable_env) = if simple {
        (*function_env, *function_env)
    } else {
        let param_env = new_declarative_environment(Some(*function_env));
        let variable_env = new_declarative_environment(Some(param_env));
        (param_env, variable_env)
    };
    // For a non-simple list these two records are Rust locals until they are
    // installed on the running context below (line `lexical_environment =
    // param_env`), and neither is reachable from `function_env` (the edge runs
    // the other way). A `--gc-stress` major during the param-binding loop or
    // the arguments-object creation therefore swept them, and every later
    // binding read resolved through a dead environment (`rest-parameters-
    // produce-an-array` spins on `a.length`). `variable_env` traces its outer,
    // so rooting it keeps both.
    let mut env_roots = crux::heap::RootScope::new();
    env_roots.root_box(variable_env);
    env_roots.root_box(param_env);

    // Parameter bindings are created up front (uninitialized), so a default
    // initializer referencing an earlier parameter hits its TDZ correctly.
    for param in params {
        let mut names = Vec::new();
        bound_names(&param.pattern, &mut names);
        for name in names {
            if !param_env.has_binding(&name)? {
                param_env.create_mutable_binding(&name, false)?;
            }
            param_env.mark_parameter(&name);
        }
    }

    // The arguments object (spec 16.1.8 steps 58-70) is created before the
    // formals bind, so a default initializer can reference `arguments`.
    let mut param_bindings = param_names.clone();
    if arguments_obj_needed {
        // When the body cannot observe `arguments` (no identifier reference
        // and no direct eval that could introduce one), nothing can read the
        // object, so bind the name to undefined instead of building it. The
        // binding is still created: var/Annex-B instantiation keys off
        // `param_bindings`, and a sloppy `var arguments` must collide with it.
        let arguments_obj = if !simple || crate::script::body_observes_arguments(body) {
            if strict || !simple {
                create_unmapped_arguments_object(agent, args)?
            } else {
                create_mapped_arguments_object(
                    agent,
                    *function_value,
                    args,
                    &param_names,
                    *function_env,
                )?
            }
        } else {
            Value::Undefined
        };
        if strict {
            param_env.create_immutable_binding(&JsString::from_utf8("arguments"), false)?;
        } else {
            param_env.create_mutable_binding(&JsString::from_utf8("arguments"), false)?;
        }
        param_env.mark_parameter(&JsString::from_utf8("arguments"));
        param_env.initialize_binding(&JsString::from_utf8("arguments"), arguments_obj)?;
        // The legacy `Function.prototype.arguments` accessor serves this
        // activation's object from the execution context. `undefined` is the
        // "unobservable, not built" placeholder, so only a real object is
        // recorded.
        if crate::context::as_object(&arguments_obj).is_some() {
            let context = agent.running_context_mut()?;
            *context.arguments_state.borrow_mut() = ArgumentsState::Live(arguments_obj);
        }
        param_bindings.push(JsString::from_utf8("arguments"));
    }

    // IteratorBindingInitialization of the formals (spec 16.1.8 step 79):
    // positional for simple lists, full binding for non-simple ones.
    if simple {
        for (index, param) in params.iter().enumerate() {
            let BindingPattern::Ident(name) = &param.pattern else {
                unreachable!("simple parameter lists are identifiers")
            };
            let name = crux::lookup(*name);
            let value = args.get(index).cloned().unwrap_or(Value::Undefined);
            param_env.initialize_binding(&name, value)?;
        }
    } else {
        agent.running_context_mut()?.lexical_environment = param_env;
        crate::binding::iterator_binding_initialization(
            agent,
            params,
            args,
            Some(&param_env),
            strict,
        )?;
        // spec 16.1.8 step 44: the VariableEnvironment switches to the body's
        // record only after the formals bind, so a direct eval inside a
        // default sees the callee's environment (closures created there
        // resolve eval-introduced vars through it).
        agent.running_context_mut()?.variable_environment = variable_env;
    }

    // Var bindings: created and initialized to *undefined* during
    // instantiation (spec 16.1.8 steps 34-36 simple path). For non-simple
    // lists a var sharing a parameter name is a separate binding that starts
    // with the parameter's value (steps 44-51).
    let mut instantiated: Vec<JsString> = if simple {
        param_bindings.clone()
    } else {
        Vec::new()
    };
    for decl in top_level_var_scoped_declarations(&body.stmts) {
        match decl {
            crate::script::VarScopedDecl::Variable(names) => {
                for name in names {
                    if instantiated.contains(&name) {
                        continue;
                    }
                    instantiated.push(name.clone());
                    variable_env.create_mutable_binding(&name, false)?;
                    if !simple {
                        let initial =
                            if !param_bindings.contains(&name) || func_names.contains(&name) {
                                Value::Undefined
                            } else {
                                param_env.get_binding_value(&name, false)?
                            };
                        variable_env.initialize_binding(&name, initial)?;
                    } else {
                        variable_env.initialize_binding(&name, Value::Undefined)?;
                    }
                }
            }
            // Function declarations are var-scoped too (spec 10.2.11 step
            // 27): the binding must exist (non-deletable) before step 30
            // binds the function value, so `delete f` returns false
            // (S13_A12_T2).
            crate::script::VarScopedDecl::Function(f) => {
                let Some(name_atom) = f.name else {
                    continue;
                };
                let name = crux::lookup(name_atom);
                if instantiated.contains(&name) {
                    continue;
                }
                instantiated.push(name.clone());
                variable_env.create_mutable_binding(&name, false)?;
                variable_env.initialize_binding(&name, Value::Undefined)?;
            }
        }
    }

    // The body's lexical environment: strict functions share the variable
    // env; sloppy functions get a fresh declarative record so direct eval
    // cannot see the var bindings (spec 16.1.8 steps 37-42).
    let lexical_env = if strict {
        variable_env
    } else {
        new_declarative_environment(Some(variable_env))
    };
    agent.running_context_mut()?.lexical_environment = lexical_env;

    // Lexically declared names: instantiated but not initialized (spec
    // 16.1.8 steps 43-48).
    for decl in top_level_lexically_scoped_declarations(&body.stmts) {
        let constant = is_constant_declaration(decl);
        let mut names = Vec::new();
        bound_names_of_decl(decl, &mut names);
        for name in names {
            if constant {
                lexical_env.create_immutable_binding(&name, true)?;
            } else {
                lexical_env.create_mutable_binding(&name, false)?;
            }
        }
    }

    // Top-level function declarations: instantiated against the lexical env
    // and bound in the variable env; the last declaration of a name wins
    // (spec 16.1.8 steps 49-52).
    let mut funcs: Vec<&syntax::ast::Function> = Vec::new();
    for stmt in &body.stmts {
        if let StmtKind::FunctionDecl(f) = &stmt.kind
            && let Some(name) = f.name
        {
            if let Some(slot) = funcs.iter_mut().find(|g| g.name == Some(name)) {
                *slot = f;
            } else {
                funcs.push(f);
            }
        }
    }
    for f in funcs {
        let name = crux::lookup(f.name.unwrap());
        let func_obj = instantiate_function(
            agent,
            f,
            lexical_env,
            strict,
            Vec::new().into(),
            Vec::new().into(),
            false,
            None,
            None,
        )?;
        variable_env.set_mutable_binding(&name, func_obj, false)?;
    }

    // Annex B.3.3.1: sloppy block-level function declarations hoist a var
    // binding (initialized to *undefined*) unless the name is already
    // var-declared, a parameter/`arguments`, or the hoist would produce an
    // early error (a lexical conflict in an enclosing scope). The decision is
    // recorded so block instantiation (B.3.2.1) can repeat it.
    if !strict {
        for (name, span, hoistable) in crate::script::annex_b_function_hoists(&body.stmts) {
            // `parameterNames` includes the synthesized `arguments` binding
            // (FunctionDeclarationInstantiation step 22.f), so a block
            // function named `arguments` is not hoisted — the arguments
            // object keeps the var binding (test262
            // `annexB/.../block-decl-func-skip-arguments.js`).
            if param_bindings.contains(&name) || !hoistable {
                continue;
            }
            agent
                .running_context()?
                .note_annex_b_hoist((span.start, span.end));
            if instantiated.contains(&name) || func_names.contains(&name) {
                continue;
            }
            variable_env.create_mutable_binding(&name, false)?;
            variable_env.initialize_binding(&name, Value::Undefined)?;
            instantiated.push(name);
        }
    }
    Ok(())
}

/// The bound names of a lexical declaration (a let/const/class/using stmt).
fn bound_names_of_decl(stmt: &Stmt, out: &mut Vec<JsString>) {
    match &stmt.kind {
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => {
            for decl in decls {
                bound_names(&decl.pattern, out);
            }
        }
        StmtKind::ClassDecl(class) => {
            if let Some(name) = class.name {
                out.push(crux::lookup(name));
            }
        }
        _ => {}
    }
}

fn type_of(value: &Value) -> &'static str {
    crux::value::type_of(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, evaluate};

    fn run(source: &str) -> Result<Value, JsError> {
        evaluate(source)
    }

    /// A dynamic function's AST is built for one instantiation and dropped, so
    /// the two body caches cannot answer for it — and an entry would pin the
    /// body, the param slice and the assembled source for the life of the
    /// process. This is the one path whose body is *not* never-dropped, so it
    /// goes around both caches instead.
    #[test]
    fn dynamic_functions_do_not_pin_their_bodies() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("new Function('return 0')();").unwrap();
        let bodies = FUNCTION_BODY_CACHE.with(|cache| cache.borrow().len());
        let params = PARAMS_CACHE.with(|cache| cache.borrow().len());

        agent
            .run_script("for (var i = 0; i < 200; i++) new Function('return ' + i)();")
            .unwrap();

        assert_eq!(
            FUNCTION_BODY_CACHE.with(|cache| cache.borrow().len()),
            bodies,
            "a one-shot body is shared with nothing, so it is not cached"
        );
        assert_eq!(
            PARAMS_CACHE.with(|cache| cache.borrow().len()),
            params,
            "and neither is its param slice"
        );
    }

    /// The compiled-body table is keyed by the body's `Rc` address, so an entry
    /// whose body a sweep reclaimed is both dead weight and wrong: the address
    /// can be allocated again. The lookup refuses such an entry, and the table
    /// reclaims them once it is large enough for a pass to be worth it.
    #[test]
    fn the_compiled_body_table_reclaims_bodies_that_are_gone() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        // Each iteration creates and drops a function whose body is its own, so
        // one dead entry is left behind per iteration.
        agent
            .run_script("for (var i = 0; i < 3000; i++) new Function('return ' + i)();")
            .unwrap();
        // A collection queues the ids of the closures it swept; the next run
        // boundary reaps their records, which is what releases the bodies.
        agent.collect_garbage();
        agent.run_script("0").unwrap();
        let live = agent
            .roots
            .compiled_bodies
            .borrow()
            .values()
            .filter(|entry| entry.body.strong_count() > 0)
            .count();
        let total = agent.roots.compiled_bodies.borrow().len();
        assert!(
            total < 3000 / 2,
            "the table must not keep one entry per body ever compiled ({total})"
        );
        // What a purge leaves is exactly the entries the cache can still answer
        // for. The survivors are the bodies the fixed-size call caches still
        // hold (the leaf and same-stack tables, 256 slots each) — a bound, not a
        // leak.
        assert_eq!(live, total, "every kept entry has a live body");
    }

    /// `new` on a cross-realm non-constructor throws the **current** realm's
    /// TypeError. The callee never enters a context of its own, so
    /// EvaluateNew's step-7 throw (spec 13.3.5.1.1) is the caller's — the
    /// cross-realm construct path re-realms a callee that will actually run, and
    /// this pins that boundary (`expressions/new/non-ctor-err-realm.js`).
    #[test]
    fn new_on_a_cross_realm_non_constructor_throws_the_current_realms_error() {
        let mut agent = Agent::new();
        let caller = agent.initialize_host_defined_realm().unwrap();
        let other = crate::realm::initialize_host_defined_realm(&agent).unwrap();
        // The other realm's `parseInt`, a global function property rather than a
        // constructor, reached from the caller's global scope.
        let other_parse_int = other
            .intrinsics
            .get("%parseInt%")
            .expect("the other realm's parseInt");
        caller
            .global_object
            .create_data_property(&JsString::from_utf8("otherParseInt"), other_parse_int)
            .unwrap();

        // The script runs in the caller, so `TypeError` is the caller's and the
        // answer is whether the thrown one is the same realm's object.
        let caught = agent
            .run_script("try { new otherParseInt(0); false } catch (e) { e instanceof TypeError }")
            .unwrap();
        assert_eq!(caught, Value::Boolean(true));
    }

    fn number(value: f64) -> Value {
        Value::Number(value)
    }

    #[test]
    fn arguments_iterator_attach_keeps_the_fresh_object_rooted_under_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let mapped = agent.run_script(
            "function f(a) { var keep = []; for (var i = 0; i < 64; i++) keep.push({ i: i }); return arguments[0]; } f(1);",
        );
        let unmapped = agent.run_script(
            "function g(a) { 'use strict'; var keep = []; for (var i = 0; i < 64; i++) keep.push({ i: i }); return arguments[0]; } g(1);",
        );
        let length = agent.run_script(
            "function h(a) { var keep = []; for (var i = 0; i < 64; i++) keep.push({ i: i }); return arguments.length; } h(1);",
        );
        agent.set_gc_stress(false);
        assert_eq!(mapped.unwrap(), number(1.0));
        assert_eq!(unmapped.unwrap(), number(1.0));
        assert_eq!(length.unwrap(), number(1.0));
    }

    #[test]
    fn builtin_call_verdict_cell_memoizes_and_stays_correct() {
        // The direct-mapped cell memoizes a function id's builtin-call
        // verdict: a crux-native builtin (its own closure runs), a registered
        // agent-dependent handler, and a plain JS function. Call each kind
        // enough times to hit the cell, then check the results are unaffected
        // by the memo (a stale verdict would mis-dispatch).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "var s = 0;\n\
                 for (var i = 0; i < 200; i++) { s += Math.abs(i - 100); }\n\
                 function add1(x) { return x + 1; }\n\
                 for (var j = 0; j < 200; j++) { s += add1(j); }\n\
                 for (var k = 0; k < 200; k++) { s += 'abc'.charCodeAt(1); }\n\
                 s",
            )
            .unwrap();
        // sum |i-100| over 0..199 = 10000; sum 1..200 = 20100; 200 * 98 = 19600.
        assert_eq!(value, number(49700.0));
    }

    #[test]
    fn closures_from_the_same_site_share_params() {
        // Cut 64: two closures from the same declaration site share one
        // params slice — `shared_params` keys the `Rc<[BindingElement]>` by
        // the shared body `Rc<Block>`, so a closure-creation loop no longer
        // deep-clones the param list per instantiation.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "function make() { return function f(a, b) { return a + b; }; }\n\
                 var f1 = make(); var f2 = make();",
            )
            .unwrap();
        // The two closures from the `function f(a, b)` site share one body
        // Rc (and one compiled body); every other record (make) is its own
        // site. Find the sharing pair and assert the params Rc is shared
        // too.
        let pairs = agent.with_ecma_functions(|functions| {
            let records: Vec<&EcmaFunction> = functions.values().collect();
            let mut pairs = 0;
            for i in 0..records.len() {
                for j in (i + 1)..records.len() {
                    if std::rc::Rc::ptr_eq(&records[i].body, &records[j].body) {
                        pairs += 1;
                        assert!(std::rc::Rc::ptr_eq(&records[i].params, &records[j].params));
                        assert_eq!(records[i].params.len(), 2);
                    }
                }
            }
            pairs
        });
        assert_eq!(pairs, 1, "exactly the f1/f2 closures share a site");
    }

    fn object(props: &[(&str, f64)]) -> Value {
        let obj = crux::object::JsObject::ordinary_object_create(None);
        for (key, value) in props {
            obj.create_data_property(&JsString::from_utf8(key), Value::Number(*value))
                .unwrap();
        }
        Value::Object(obj)
    }

    /// A native stand-in for an array: an object whose `@@iterator` method
    /// yields the given values. The global `Array` builtin and its
    /// `@@iterator` arrive with the builtins phase, so array-destructuring
    /// tests iterate this until then.
    fn iterable(values: Vec<Value>) -> Value {
        // GC-5: the values live in a numeric-indexed holder object attached
        // to the iterator — the `next` closure's captures are opaque to the
        // GC trace, so a plain `Vec<Value>` there would be swept by a
        // mid-loop collection (the iterator is rooted by the for-of
        // machinery while the loop runs, and the holder is traced with it).
        let len = values.len();
        let holder = crux::object::JsObject::ordinary_object_create(None);
        for (i, value) in values.into_iter().enumerate() {
            holder
                .create_data_property(&JsString::from_utf8(&i.to_string()), value)
                .unwrap();
        }
        let index = std::cell::Cell::new(0usize);
        let holder_for_next = holder;
        let next = crux::Function::create_builtin(
            Some(JsString::from_utf8("next")),
            0,
            Box::new(move |_, _, _| {
                let i = index.get();
                let result = crux::object::JsObject::ordinary_object_create(None);
                if i < len {
                    index.set(i + 1);
                    let value = holder_for_next.get(&JsString::from_utf8(&i.to_string()))?;
                    result.create_data_property(&JsString::from_utf8("value"), value)?;
                    result.create_data_property(
                        &JsString::from_utf8("done"),
                        Value::Boolean(false),
                    )?;
                } else {
                    result.create_data_property(&JsString::from_utf8("value"), Value::Undefined)?;
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))?;
                }
                Ok(Value::Object(result))
            }),
            None,
            None,
        )
        .unwrap();
        let iterator = crux::object::JsObject::ordinary_object_create(None);
        iterator
            .create_data_property(&JsString::from_utf8("next"), Value::Function(next))
            .unwrap();
        iterator
            .create_data_property(
                &JsString::from_utf8("$values"),
                Value::Object(holder_for_next),
            )
            .unwrap();
        let iterable = crux::object::JsObject::ordinary_object_create(None);
        let iterator_for_method = iterator;
        iterable
            .define_property_key(
                &crux::property::PropertyKey::Symbol(crux::symbol::well_known("iterator")),
                &crux::property::PropertyDescriptor::data(Value::Function(
                    crux::Function::create_builtin(
                        Some(JsString::from_utf8("[Symbol.iterator]")),
                        0,
                        Box::new(move |_, _, _| Ok(Value::Object(iterator_for_method))),
                        None,
                        None,
                    )
                    .unwrap(),
                )),
            )
            .unwrap();
        Value::Object(iterable)
    }

    /// Run a script with a global `iter` holding a native iterable of the
    /// given values.
    fn run_with_iterable(source: &str, values: Vec<Value>) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(&JsString::from_utf8("iter"), iterable(values))
            .unwrap();
        agent.run_script(source)
    }

    /// A generator's own `prototype` property must root the prototype object:
    /// the shrink of `control/generator_loop.js` shows the prototype is swept
    /// during the first `c()` unless an unrelated reference holds it.
    #[test]
    fn a_generator_function_roots_its_lazy_prototype() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let function = agent
            .run_script("(function* c() { yield 1; })")
            .expect("the generator constructor");
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(function);
        let object = crate::context::as_object(&function).expect("a function's object part");
        let key = JsString::from_utf8("prototype");
        let before = object
            .get(&key)
            .expect("a property read")
            .as_object()
            .expect("the prototype is an object")
            .id();

        crux::heap::set_precise_roots(true);
        agent.collect_garbage();
        crux::heap::set_precise_roots(false);

        let after = object
            .get(&key)
            .expect("a second property read")
            .as_object()
            .expect("the prototype survived the collection")
            .id();
        assert_eq!(
            after, before,
            "the function's own `prototype` property must root the prototype object"
        );
    }

    #[test]
    fn basic_calls_bind_parameters_and_return() {
        assert_eq!(
            run("function f(a, b) { return a + b; } f(2, 3)").unwrap(),
            number(5.0)
        );
        // Missing arguments are *undefined*; extra arguments are ignored.
        assert_eq!(
            run("function g(a) { return a; } g()").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            run("function h(a) { return a; } h(1, 2, 3)").unwrap(),
            number(1.0)
        );
        // A bare `return` and a fall-through body both yield *undefined*.
        assert_eq!(
            run("function r() { return; } r()").unwrap(),
            Value::Undefined
        );
        assert_eq!(run("function n() { 42; } n()").unwrap(), Value::Undefined);
    }

    #[test]
    fn var_and_function_declarations_hoist() {
        // Var bindings initialize to *undefined* at instantiation.
        assert_eq!(
            run("function f() { return x; var x = 5; } f()").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            run("function f() { var x = 5; return x; } f()").unwrap(),
            number(5.0)
        );
        // Function declarations are instantiated before the body runs.
        assert_eq!(
            run("function f() { return g(); function g() { return 1; } } f()").unwrap(),
            number(1.0)
        );
        // A var with the same name as a parameter shares the parameter.
        assert_eq!(
            run("function f(a) { var a = 7; return a; } f(1)").unwrap(),
            number(7.0)
        );
    }

    #[test]
    fn recursion_and_closures() {
        assert_eq!(
            run("function fact(n) { return n <= 1 ? 1 : n * fact(n - 1); } fact(5)").unwrap(),
            number(120.0)
        );
        assert_eq!(
            run("function outer(x) { return function (y) { return x + y; }; } outer(2)(3)")
                .unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn for_heads_capture_per_iteration_bindings() {
        // Each iteration's closure sees its own `let` binding (spec
        // 14.7.4.3 CreatePerIterationEnvironment).
        assert_eq!(
            run("let fs = []; for (let i = 0; i < 3; i++) { fs[i] = function () { return i; }; } fs[0]() + fs[1]() * 10 + fs[2]() * 100")
                .unwrap(),
            number(210.0)
        );
        assert_eq!(
            run("let fs = []; for (let i = 0; i < 3; i++) { let f = function () { return i; }; fs[i] = f; } fs[1]()")
                .unwrap(),
            number(1.0)
        );
        // `var` heads share a single binding: all closures see the final value.
        assert_eq!(
            run("let fs = []; for (var i = 0; i < 3; i++) { fs[i] = function () { return i; }; } fs[0]() + fs[2]()")
                .unwrap(),
            number(6.0)
        );
        // `const` heads get fresh copies per iteration too.
        assert_eq!(
            run_with_iterable(
                "let fs = []; let k = 0; for (const v of iter) { fs[k] = () => v; k++; } fs[0]() + fs[1]()",
                vec![number(1.0), number(2.0)]
            )
            .unwrap(),
            number(3.0)
        );
    }

    #[test]
    fn loop_head_does_not_shadow_closure_binding_before_the_loop() {
        // A closure created before a same-named for-head binding in the
        // enclosing body resolves to the outer function's binding, not the
        // loop head (the flat body-binding set used to attribute the capture
        // to the loop head).
        assert_eq!(
            run("function factory(t) { function inner() { const get = () => t.x; for (const t in { a: 1 }) {} return get; } return inner(); } factory({ x: 42 })()")
                .unwrap(),
            number(42.0)
        );
        assert_eq!(
            run("function factory(t) { function inner() { const get = () => t.x; for (const t of [1]) {} return get; } return inner(); } factory({ x: 42 })()")
                .unwrap(),
            number(42.0)
        );
        assert_eq!(
            run("function factory(t) { const get = () => t; for (let t = 0; t < 1; t++) {} return get(); } factory(42)")
                .unwrap(),
            number(42.0)
        );
        // A closure inside the loop body still captures the per-iteration
        // head even when the outer function binds the same name.
        assert_eq!(
            run("function f(t) { const out = []; for (const t of [1, 2]) { out.push(() => t); } return out[0]() + out[1]() * 10; } f(99)")
                .unwrap(),
            number(21.0)
        );
    }

    #[test]
    fn this_binding_modes() {
        // Sloppy: a bare call coerces `this` to the global object.
        assert_eq!(
            run("function f() { return this === globalThis; } f()").unwrap(),
            Value::Boolean(true)
        );
        // Strict: `this` stays *undefined* for a bare call.
        assert_eq!(
            run("function f() { 'use strict'; return this; } f()").unwrap(),
            Value::Undefined
        );
        // Strictness is inherited from the enclosing code.
        assert_eq!(
            run("'use strict'; function f() { return this; } f()").unwrap(),
            Value::Undefined
        );
        // A method call binds `this` to the receiver.
        assert_eq!(
            run("let o = { x: 5, m: function () { return this.x; } }; o.m()").unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn arguments_object_is_mapped_in_sloppy_mode() {
        assert_eq!(
            run("function f(a, b) { return arguments.length + arguments[0] + arguments[1]; } f(1, 2)")
                .unwrap(),
            number(5.0)
        );
        // Sloppy simple parameters: the arguments object is mapped.
        assert_eq!(
            run("function f(a) { arguments[0] = 99; return a; } f(1)").unwrap(),
            number(99.0)
        );
        // Strict functions get an unmapped arguments object.
        assert_eq!(
            run("function f(a) { 'use strict'; arguments[0] = 99; return a; } f(1)").unwrap(),
            number(1.0)
        );
    }

    #[test]
    fn declaration_statements_have_empty_completions() {
        // Function/var declarations complete with an ~empty~ value that
        // inherits the preceding statement list's value (spec 14.2.2).
        assert_eq!(run("1; function f() {}").unwrap(), number(1.0));
        assert_eq!(run("1; var x = 5;").unwrap(), number(1.0));
        assert_eq!(run("function f() {}").unwrap(), Value::Undefined);
        assert_eq!(run("var x;").unwrap(), Value::Undefined);
    }

    #[test]
    fn constructors_initialize_this() {
        assert_eq!(
            run("function C(x) { this.x = x; } new C(5).x").unwrap(),
            number(5.0)
        );
        // A returned object wins; a returned primitive is ignored.
        assert_eq!(
            run("function C() { return { y: 7 }; } new C().y").unwrap(),
            number(7.0)
        );
        assert_eq!(
            run("function C() { this.z = 1; return 2; } new C().z").unwrap(),
            number(1.0)
        );
    }

    #[test]
    fn function_expressions_and_names() {
        // A named function expression binds its own name inside.
        assert_eq!(
            run("var g = function inner() { return typeof inner; }; g()").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
        // length/name/prototype properties (spec 10.2.5-10.2.7).
        assert_eq!(run("function f(a, b) {} f.length").unwrap(), number(2.0));
        assert_eq!(
            run("function f(a, b) {} f.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("f")))
        );
        assert_eq!(
            run("function f() {} f.prototype.constructor === f").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn arrow_functions_are_lexical() {
        assert_eq!(run("((a, b) => a + b)(2, 3)").unwrap(), number(5.0));
        assert_eq!(run("(() => 42)()").unwrap(), number(42.0));
        // Arrows capture `this` lexically from the enclosing function.
        assert_eq!(
            run("let o = { x: 5, m: function () { let inner = () => this; return inner() === this; } }; o.m()")
                .unwrap(),
            Value::Boolean(true)
        );
        // Arrows have no arguments object of their own.
        assert_eq!(
            run("(() => typeof arguments)()").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("undefined")))
        );
    }

    #[test]
    fn default_parameters_apply_when_undefined() {
        assert_eq!(
            run("function f(a = 10) { return a; } f()").unwrap(),
            number(10.0)
        );
        assert_eq!(
            run("function f(a = 10) { return a; } f(undefined)").unwrap(),
            number(10.0)
        );
        assert_eq!(
            run("function f(a = 10) { return a; } f(5)").unwrap(),
            number(5.0)
        );
        assert_eq!(
            run("function f(a = 10) { return a; } f(null)").unwrap(),
            Value::Null
        );
    }

    #[test]
    fn default_parameters_reference_earlier_parameters() {
        // A default can read earlier parameters and previous bindings.
        assert_eq!(
            run("function f(a, b = a * 2) { return b; } f(3)").unwrap(),
            number(6.0)
        );
        assert_eq!(
            run("function f(a, b = a, c = b) { return c; } f(4)").unwrap(),
            number(4.0)
        );
        // A default cannot see a later parameter (TDZ: uninitialized).
        assert!(run("function f(a = b, b) { return a; } f(undefined, 2)").is_err());
        // Defaults cannot see the body's var bindings.
        assert!(run("function f(a = x) { var x = 1; return a; } f()").is_err());
    }

    #[test]
    fn rest_parameters_collect_remaining_arguments() {
        assert_eq!(
            run("function f(a, ...rest) { return rest.length + ':' + rest[0] + rest[1]; } f(1, 2, 3)")
                .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("2:23")))
        );
        assert_eq!(
            run("function f(...r) { return r.length; } f()").unwrap(),
            number(0.0)
        );
        assert_eq!(
            run("function f(...r) { return r.length; } f(1, 2)").unwrap(),
            number(2.0)
        );
        // length counts only the leading simple parameters.
        assert_eq!(
            run("function f(a, b = 1, ...r) {} f.length").unwrap(),
            number(1.0)
        );
    }

    #[test]
    fn destructured_parameters_bind_from_objects_and_arrays() {
        assert_eq!(
            run("function f({ x, y }) { return x + y; } f({ x: 1, y: 2 })").unwrap(),
            number(3.0)
        );
        // Array patterns consume any iterable; `Array.prototype[@@iterator]`
        // joins the builtins phase, so a native iterable stands in.
        assert_eq!(
            run_with_iterable(
                "function f([a, b]) { return a - b; } f(iter)",
                vec![number(5.0), number(2.0)]
            )
            .unwrap(),
            number(3.0)
        );
        assert_eq!(
            run_with_iterable(
                "function f({ x = 10 }, [a = 1]) { return x + a; } f({}, iter)",
                vec![]
            )
            .unwrap(),
            number(11.0)
        );
        // A default can destructure and reference earlier parameters.
        assert_eq!(
            run("function f(n, { x = n } = {}) { return x; } f(7)").unwrap(),
            number(7.0)
        );
        // Destructuring null/undefined throws a TypeError.
        assert!(run("function f({ x }) { return x; } f(null)").is_err());
    }

    #[test]
    fn non_simple_parameter_lists_get_unmapped_arguments() {
        // With defaults/rest/destructuring the arguments object is unmapped.
        assert_eq!(
            run("function f(a, b = 2) { arguments[0] = 99; return a; } f(1)").unwrap(),
            number(1.0)
        );
        assert_eq!(
            run("function f(...r) { arguments[0] = 99; return arguments[0]; } f(1)").unwrap(),
            number(99.0)
        );
        assert_eq!(
            run("function f({ x }) { return arguments[0].x; } f({ x: 5 })").unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn arguments_name_conflict_edge_cases() {
        // A param named `arguments` suppresses the arguments object entirely.
        assert_eq!(
            run("function f(arguments) { return arguments; } f(5)").unwrap(),
            number(5.0)
        );
        // `var arguments` shares the simple-path arguments binding: the
        // initializer overwrites it (spec 16.1.8 steps 44-51).
        assert_eq!(
            run("function f() { var arguments = 3; return arguments; } f()").unwrap(),
            number(3.0)
        );
        // A top-level `function arguments` suppresses the object (simple path).
        assert_eq!(
            run("function f() { function arguments() { return 1; } return arguments(); } f()")
                .unwrap(),
            number(1.0)
        );
        // Non-simple lists always get the arguments object, even with a
        // function/var named `arguments` in the body.
        assert_eq!(
            run("function f(a = 1) { function arguments() {} return typeof arguments; } f()")
                .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
        // A default can reference `arguments` (created before formals bind,
        // spec 16.1.8 steps 58-79).
        assert_eq!(
            run("function f(x = arguments.length) { return x; } f()").unwrap(),
            number(0.0)
        );
    }

    #[test]
    fn object_literal_methods_and_accessors() {
        // Method shorthand binds `this` to the receiver (spec 15.4.3).
        assert_eq!(
            run("let o = { x: 5, m() { return this.x; } }; o.m()").unwrap(),
            number(5.0)
        );
        // Method names are inferred from the property key.
        assert_eq!(
            run("let o = { m() {} }; o.m.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("m")))
        );
        // Methods are not constructors: no own `prototype` property.
        assert_eq!(
            run("let o = { m() {} }; typeof o.m.prototype").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("undefined")))
        );
        // Getters and setters share one accessor property.
        assert_eq!(
            run("let o = { _v: 1, get v() { return this._v; }, set v(x) { this._v = x; } }; o.v")
                .unwrap(),
            number(1.0)
        );
        assert_eq!(
            run("let o = { _v: 1, get v() { return this._v; }, set v(x) { this._v = x; } }; o.v = 9; o.v")
                .unwrap(),
            number(9.0)
        );
        // Getter-only accessors read; sets silently fail in sloppy mode.
        assert_eq!(
            run("let o = { get x() { return 3; } }; o.x").unwrap(),
            number(3.0)
        );
        assert_eq!(
            run("let o = { get x() { return 3; } }; o.x = 9; o.x").unwrap(),
            number(3.0)
        );
    }

    #[test]
    fn super_property_access_uses_home_object() {
        // `super.x` reads through the method's [[HomeObject]] prototype
        // (spec 9.2.4.5 + 13.3.6.2).
        assert_eq!(
            run("let proto = { x: 42 }; let o = { __proto__: proto, m() { return super.x; } }; o.m()")
                .unwrap(),
            number(42.0)
        );
        // A method call through `super` keeps the current `this`.
        assert_eq!(
            run("let proto = { m() { return this.v; } }; let o = { __proto__: proto, v: 7, n() { return super.m(); } }; o.n()")
                .unwrap(),
            number(7.0)
        );
        // Computed super keys and nested super through the prototype chain.
        assert_eq!(
            run("let base = { a: 1 }; let mid = { __proto__: base, b: 2, m() { return super.a; } }; let o = { __proto__: mid, m() { return super.m(); } }; o.m()")
                .unwrap(),
            number(1.0)
        );
        // Arrows inside a method share the enclosing HomeObject.
        assert_eq!(
            run("let proto = { x: 11 }; let o = { __proto__: proto, m() { let f = () => super.x; return f(); } }; o.m()")
                .unwrap(),
            number(11.0)
        );
        // `super` outside a method is a syntax error.
        assert!(run("super.x").is_err());
        assert!(run("function f() { super.x; } f()").is_err());
    }

    #[test]
    fn class_declarations_and_constructors() {
        // A class constructor is invoked with `new` (spec 10.2.1).
        assert_eq!(
            run("class C { constructor(x) { this.x = x; } } new C(5).x").unwrap(),
            number(5.0)
        );
        // The default constructor creates an instance with the class
        // prototype; `constructor` points back at the class.
        assert_eq!(
            run("class C {} new C().constructor === C").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("class C {} typeof C.prototype.constructor").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
        // Class constructors cannot be called without `new`.
        assert!(run("class C {} C()").is_err());
        // The class name and method names are inferred.
        assert_eq!(
            run("class C {} C.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("C")))
        );
        assert_eq!(
            run("let D = class {}; D.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("D")))
        );
        assert_eq!(
            run("class C { m() {} } C.prototype.m.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("m")))
        );
        // `new.target` is the active constructor.
        assert_eq!(
            run("class C { constructor() { this.t = new.target; } } new C().t === C").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn class_methods_accessors_and_fields() {
        // Instance methods bind `this` to the receiver.
        assert_eq!(
            run("class C { constructor() { this.v = 3; } m() { return this.v; } } new C().m()")
                .unwrap(),
            number(3.0)
        );
        // Instance fields initialize before the constructor body (spec
        // 10.2.1 steps 8-9), in order.
        assert_eq!(
            run("class C { x = 5; y = this.x + 1; } new C().y").unwrap(),
            number(6.0)
        );
        // Static methods, fields, and blocks target the constructor.
        assert_eq!(
            run("class C { static s() { return 3; } } C.s()").unwrap(),
            number(3.0)
        );
        assert_eq!(run("class C { static s = 42; } C.s").unwrap(), number(42.0));
        assert_eq!(
            run("class C { static { this.v = 7; } } C.v").unwrap(),
            number(7.0)
        );
        // Getters/setters merge into one accessor on the prototype.
        assert_eq!(
            run("class A { get v() { return this._v; } set v(x) { this._v = x; } } let a = new A(); a.v = 9; a.v")
                .unwrap(),
            number(9.0)
        );
        // Class expressions, including named ones visible only inside.
        assert_eq!(
            run("let C = class { m() { return 5; } }; new C().m()").unwrap(),
            number(5.0)
        );
        assert_eq!(
            run("let C = class N { m() { return N; } }; new C().m() === C").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn class_inheritance_super() {
        // The default derived constructor forwards arguments to `super`.
        assert_eq!(
            run("class A { constructor(x) { this.x = x; } } class B extends A {} new B(7).x")
                .unwrap(),
            number(7.0)
        );
        // `super()` binds `this` and initializes the derived fields.
        assert_eq!(
            run("class A { constructor() { this.y = 1; } } class B extends A { constructor() { super(); this.z = 2; } } new B().y + new B().z")
                .unwrap(),
            number(3.0)
        );
        // `this` before `super()` is a TDZ ReferenceError.
        assert!(
            run("class A {} class B extends A { constructor() { this.bad = 1; } } new B()")
                .is_err()
        );
        // `super.m()` resolves through the prototype chain, keeping `this`.
        assert_eq!(
            run("class A { m() { return 1; } } class B extends A { m() { return super.m() + 1; } } new B().m()")
                .unwrap(),
            number(2.0)
        );
        assert_eq!(
            run("class A { n() { return 10; } } class B extends A { n() { return super.n() * 2; } } class C extends B {} new C().n()")
                .unwrap(),
            number(20.0)
        );
        // `super.constructor` is the heritage constructor.
        assert_eq!(
            run("class A {} class B extends A { m() { return super.constructor === A; } } new B().m()")
                .unwrap(),
            Value::Boolean(true)
        );
        // A derived constructor returning an object wins; other values throw.
        assert_eq!(
            run("class A {} class B extends A { constructor() { super(); return { z: 9 }; } } new B().z")
                .unwrap(),
            number(9.0)
        );
        assert!(
            run("class A {} class B extends A { constructor() { super(); return 1; } } new B()")
                .is_err()
        );
        // `extends` requires a constructor or null.
        assert!(run("class A extends 42 {}").is_err());
    }

    #[test]
    fn class_private_fields_and_methods() {
        // Private fields read/write through `this.#x` (PrivateGet/PrivateSet).
        assert_eq!(
            run("class C { #x = 1; get() { return this.#x; } } new C().get()").unwrap(),
            number(1.0)
        );
        assert_eq!(
            run("class C { #x = 1; set(v) { this.#x = v; } get() { return this.#x; } } let c = new C(); c.set(9); c.get()")
                .unwrap(),
            number(9.0)
        );
        // Fields initialize in order: `#x = this.y` before `y = 2` reads
        // undefined (spec 15.7.14 [[Fields]] order).
        assert_eq!(
            run("class C { #x = this.y; y = 2; get() { return this.#x; } } new C().get()").unwrap(),
            Value::Undefined
        );
        // Private fields and methods are per-instance and independent.
        assert!(run("class C { #x = 5; } let a = new C(); let b = new C(); a.#x").is_err());
        // `#x in obj` is the brand check (spec 13.11.1).
        assert_eq!(
            run("class C { #x = 1; m(o) { return #x in o; } } let c = new C(); c.m(c)").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("class C { #x = 1; m(o) { return #x in o; } } let c = new C(); c.m({})").unwrap(),
            Value::Boolean(false)
        );
        // Private methods with brand checks, and private accessors.
        assert_eq!(
            run("class C { #m() { return 42; } call() { return this.#m(); } } new C().call()")
                .unwrap(),
            number(42.0)
        );
        assert_eq!(
            run("class C { get #v() { return this._v; } set #v(x) { this._v = x; } run() { this.#v = 5; return this.#v; } } new C().run()")
                .unwrap(),
            number(5.0)
        );
        // Static private fields resolve through the constructor.
        assert_eq!(
            run("class C { static #s = 3; static get() { return C.#s; } } C.get()").unwrap(),
            number(3.0)
        );
        // Private fields survive inheritance: the derived constructor's
        // `super()` initializes the base class's fields.
        assert_eq!(
            run("class A { #v = 7; get() { return this.#v; } } class B extends A {} new B().get()")
                .unwrap(),
            number(7.0)
        );
        // Accessing a private member outside the class is an error.
        assert!(run("class C { #x = 1; } let c = new C(); c.#x").is_err());
    }

    #[test]
    fn anonymous_functions_infer_names() {
        // var/let/const declarations name an anonymous function (spec 14.3.2,
        // 14.2.2: SetFunctionName from the binding identifier).
        assert_eq!(
            run("var f = function () {}; f.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("f")))
        );
        assert_eq!(
            run("let g = () => 0; g.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("g")))
        );
        assert_eq!(
            run("const h = function () {}; h.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("h")))
        );
        // Object properties name the function (spec 15.4.2 step 5).
        assert_eq!(
            run("let o = { m: function () {} }; o.m.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("m")))
        );
        assert_eq!(
            run("let o = { m: () => 0 }; o.m.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("m")))
        );
        // Plain assignment to an identifier (spec 13.15.2 step 1.e).
        assert_eq!(
            run("let t; t = function () {}; t.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("t")))
        );
        // A named function expression keeps its own name.
        assert_eq!(
            run("var q = function inner() {}; q.name").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("inner")))
        );
    }

    #[test]
    fn destructuring_declarations() {
        assert_eq!(
            run("let { x, y } = { x: 1, y: 2 }; x + y").unwrap(),
            number(3.0)
        );
        assert_eq!(
            run_with_iterable("var [a, b] = iter; a - b", vec![number(1.0), number(2.0)]).unwrap(),
            number(-1.0)
        );
        assert_eq!(run("const { x = 10 } = {}; x").unwrap(), number(10.0));
        // Nested patterns, computed keys, and rest elements.
        assert_eq!(
            run("let { a: { b }, c } = { a: { b: 2 }, c: 3 }; b + c").unwrap(),
            number(5.0)
        );
        assert_eq!(
            run("let key = 'z'; let { [key]: v } = { z: 42 }; v").unwrap(),
            number(42.0)
        );
        assert_eq!(
            run_with_iterable(
                "let [head, ...tail] = iter; tail.length + head",
                vec![number(1.0), number(2.0), number(3.0)]
            )
            .unwrap(),
            number(3.0)
        );
        assert_eq!(
            run("let { a, ...rest } = { a: 1, b: 2, c: 3 }; rest.b + rest.c").unwrap(),
            number(5.0)
        );
        // Destructuring null/undefined throws.
        assert!(run("let { x } = null").is_err());
        assert!(run("var [x] = undefined").is_err());
    }

    #[test]
    fn destructuring_for_heads() {
        assert_eq!(
            run_with_iterable(
                "let r = ''; for (let [a, b] of iter) r += a + b; r",
                vec![
                    iterable(vec![number(1.0), number(2.0)]),
                    iterable(vec![number(3.0), number(4.0)]),
                ]
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("37")))
        );
        assert_eq!(
            run_with_iterable(
                "let r = ''; for (const { x } of iter) r += x; r",
                vec![object(&[("x", 1.0)]), object(&[("x", 2.0)])]
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("12")))
        );
        assert_eq!(
            run_with_iterable(
                "var r = 0; for (var [a] of iter) r += a; r",
                vec![iterable(vec![number(1.0)]), iterable(vec![number(2.0)])]
            )
            .unwrap(),
            number(3.0)
        );
        assert_eq!(
            run_with_iterable(
                "var a = 0; for (let [x] = iter; x < 3; x++) { a = x; } a",
                vec![number(2.0)]
            )
            .unwrap(),
            number(2.0)
        );
    }

    #[test]
    fn methods_and_arrows_are_not_constructors() {
        // spec 7.2.4: MethodDefinition and arrow closures have no [[Construct]]
        // (name-invoke-ctor.js, superclass-arrow-function.js).
        assert_eq!(
            run("var o = { m() {} }; var threw = false; try { new o.m(); } catch (e) { threw = e instanceof TypeError; } threw")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("var fn = () => {}; var threw = false; try { class C extends fn {} } catch (e) { threw = e instanceof TypeError; } threw")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn generator_methods_get_a_prototype_property() {
        // GeneratorMethod evaluation (spec 15.4.5): the method's `prototype`
        // inherits %Generator.prototype% and is writable/non-configurable
        // (generator-prototype-prop.js).
        assert_eq!(
            run("var m = { *method() {} }.method; \
                 Object.getPrototypeOf(m.prototype) === Object.getPrototypeOf(function* () {}).prototype && \
                 Object.getOwnPropertyDescriptor(m, 'prototype').writable === true && \
                 Object.getOwnPropertyDescriptor(m, 'prototype').configurable === false")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn new_evaluates_args_before_the_ctor_check() {
        // EvaluateNew (spec 13.3.5.1.1): the argument list runs before
        // IsConstructor (ctorExpr-isCtor-after-args-eval.js).
        assert_eq!(
            run("var x = {}; var threw = false; try { new x(x = Array); } catch (e) { threw = true; } threw && x === Array")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn same_key_attrs_isolated_between_literal_and_function_prototype() {
        // The map transition tree keys child maps by (key, attributes): a
        // `{ constructor: 1 }` literal (default attrs) and a function
        // prototype's non-enumerable `constructor` back-reference share the
        // canonical empty map but must fork DISTINCT shapes. A key-only
        // transition cache reused whichever defined first, so the other
        // object's descriptor reported the wrong attrs — a literal first
        // made the prototype's constructor enumerable (the S13.2_A4_T1/T2
        // and 13.2-17-1 language fixtures), a prototype first made the
        // literal's constructor non-enumerable (`Object.keys` dropped it).
        // Each `run` is a fresh realm, so the orders are independent.
        //
        // Literal first, then a sloppy function prototype.
        assert_eq!(
            run("var x = { constructor: 1 }; \
                 function f() {} \
                 var fd = Object.getOwnPropertyDescriptor(f.prototype, 'constructor'); \
                 var xd = Object.getOwnPropertyDescriptor(x, 'constructor'); \
                 var enumed = false; \
                 for (var k in f.prototype) { if (k === 'constructor') enumed = true; } \
                 fd.enumerable === false && fd.writable === true && fd.configurable === true \
                   && fd.value === f && enumed === false && xd.enumerable === true")
            .unwrap(),
            Value::Boolean(true)
        );
        // Function prototype first, then a `{ constructor: ... }` literal.
        assert_eq!(
            run("function f() {} \
                 var x = { constructor: 2 }; \
                 var fd = Object.getOwnPropertyDescriptor(f.prototype, 'constructor'); \
                 var xd = Object.getOwnPropertyDescriptor(x, 'constructor'); \
                 fd.enumerable === false && xd.enumerable === true && x.constructor === 2 \
                   && Object.keys(x).indexOf('constructor') >= 0")
            .unwrap(),
            Value::Boolean(true)
        );
        // 13.2-17-1: defining the prototype's own `constructor` must not
        // invoke an inherited constructor accessor (the fresh define is a
        // create, not a set), and the fixed descriptor stays own data.
        assert_eq!(
            run("var data = 'data'; \
                 Object.defineProperty(Object.prototype, 'constructor', { \
                   get: function () { return 100; }, \
                   set: function (v) { data = v; }, \
                   configurable: true \
                 }); \
                 var fun = function () {}; \
                 var d = Object.getOwnPropertyDescriptor(fun.prototype, 'constructor'); \
                 fun.prototype.constructor === fun && d.writable === true \
                   && d.enumerable === false && d.configurable === true && data === 'data'")
            .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn a_certified_bodys_closure_keeps_its_source() {
        // A closed-over body created by a certified body keeps its text. This
        // shape cannot tell *which* text answered — the callee and the script
        // that calls it are the same text here, so the frame's own text and the
        // widening search agree — and that is the point: it pins the answer for
        // the common case. A call from a *different* text is what distinguishes
        // them (`api::tests::a_called_body_runs_its_own_text_not_the_callers`).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "function make() { return function inner() { return 1; }; }\n\
                 var f = make();\n\
                 f() === 1 && f.toString() === 'function inner() { return 1; }';",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn a_certified_bodys_escaped_directive_is_not_strict() {
        // FunctionBodyContainsUseStrict needs the directive's raw source text: a
        // literal whose raw text is an escape that cooks to `use strict` is NOT
        // a Use Strict Directive (spec 14.1.1). `directive_is_use_strict` falls
        // back to the cooked value when the source is unavailable, so a
        // certified body used to see the escaped form as strict — the same
        // missing-source root cause as the `toString` case, but a semantic one:
        // strict flips `this`, `arguments` mapping and assignment errors.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "function makeRaw() { return (function () { 'use strict'; return this === undefined; })(); }\n\
                 function makeEscaped() { return (function () { 'use str\\u0069ct'; return this === undefined; })(); }\n\
                 var raw = makeRaw();\n\
                 var escaped = makeEscaped();\n\
                 raw === true && escaped === false;",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }
}

/// Temporary phase instrument for the closure-creation path
/// (`SLAG_CLOSURE_PHASES=1`, dumped by `runtime::jit::dump_closure_phases`).
///
/// `instantiate_function_with_source` is called once per closure and measured at
/// ~340 ns (`tools/corpus` ablation): two orders above a scalar-replaced object
/// literal. This splits that into the phases a cut could address, in TSC cycles
/// so the timer itself stays cheap. Instrument only — the guards are a cached
/// bool away from free when the variable is unset, and nothing here changes what
/// the path does.
pub(crate) mod phases {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub const TOTAL: usize = 0;
    pub const SOURCE_INFO: usize = 1;
    pub const BODY: usize = 2;
    pub const PARAMS: usize = 3;
    pub const FUNCTION_NEW: usize = 4;
    pub const COMPILE: usize = 5;
    pub const REGISTER: usize = 6;
    pub const PATTERNS: usize = 7;
    pub const PROPS: usize = 8;
    /// The pre-allocation block: strictness, realm/context lookups, and the
    /// `EcmaFunction` record build.
    pub const RECORD: usize = 9;
    /// An empty timed block in the same call as the others: its measurement
    /// IS the instrument's per-phase overhead (two TSC reads plus the atomic
    /// add), to be subtracted from every other phase.
    pub const OVERHEAD: usize = 10;
    /// The remaining setup, split out of the pre-allocation block: the body
    /// directive scan, the realm lookup, and the two context lookups.
    pub const STRICT: usize = 11;
    pub const REALM: usize = 12;
    pub const CONTEXT: usize = 13;
    /// The `register_function` call *including its callee* (whose own `total`
    /// is reported separately), so the caller's identity can be closed.
    pub const CALL_REGISTER: usize = 14;
    /// Everything after the call: the per-iteration-chain install and the
    /// return.
    pub const TAIL: usize = 15;
    /// `register_function`'s own total, so the caller's `call_register` can be
    /// split into named phases plus call/prologue overhead.
    pub const SELF: usize = 16;
    /// The callee's tail: the generator `prototype` block and the return.
    pub const CALLEE_TAIL: usize = 17;

    // The call-path phases (`SLAG_CALL_PHASES`): `ordinary_call`'s certified
    // branch, the road every interpreted call site takes into a compiled body.
    // Indices continue the closure set so one counter array serves both.
    pub const CALL_TOTAL: usize = 18;
    pub const CALL_FETCH: usize = 19;
    pub const CALL_ENV: usize = 20;
    pub const CALL_CONTEXT: usize = 21;
    pub const CALL_RUN: usize = 22;
    pub const CALL_EXIT: usize = 23;
    pub const CALL_VM: usize = 24;
    pub const CALL_BODY: usize = 25;
    pub const CALL_POOL: usize = 26;
    pub const CALL_SETUP: usize = 27;
    /// Inside `run_jit_body`: the working-region reserve, the frame/global
    /// resolution and the intrinsic snapshots.
    pub const BODY_PREP: usize = 28;
    /// The `JitCallContext` build.
    pub const BODY_CTX: usize = 29;
    /// The entry call itself (`with_jit_run` + the machine code).
    pub const BODY_ENTRY: usize = 30;
    const CALL_FIRST: usize = CALL_TOTAL;

    const NAMES: [&str; 31] = [
        "total",
        "source_info",
        "body",
        "params",
        "function_new",
        "compile",
        "register",
        "patterns",
        "props",
        "record",
        "overhead",
        "strict",
        "realm",
        "context",
        "call_register",
        "tail",
        "callee_total",
        "callee_tail",
        "call_total",
        "call_fetch",
        "call_env",
        "call_context",
        "call_run",
        "call_exit",
        "call_vm",
        "call_body",
        "call_pool",
        "call_setup",
        "body_prep",
        "body_ctx",
        "body_entry",
    ];

    static CYCLES: [AtomicU64; 31] = [const { AtomicU64::new(0) }; 31];
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static CALL_PATH_CALLS: AtomicU64 = AtomicU64::new(0);
    static SMALL_CALLS: AtomicU64 = AtomicU64::new(0);

    pub fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("SLAG_CLOSURE_PHASES").is_ok())
    }

    /// Whether the call-path instrument is on. Separate from [`enabled`] so the
    /// closure table's rows and ratios stay what they were.
    pub fn call_enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("SLAG_CALL_PHASES").is_ok())
    }

    /// `SLAG_CALL_PHASES_SMALL=<steps>`: the only bodies whose run is timed by
    /// the `body_*` phases. A process-wide average mixes a harness's tiny loop
    /// with the application's frame bodies, which is useless for both; a step
    /// cap isolates the small body.
    pub fn small_limit() -> Option<usize> {
        static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
        *LIMIT.get_or_init(|| {
            std::env::var("SLAG_CALL_PHASES_SMALL")
                .ok()
                .and_then(|value| value.parse().ok())
        })
    }

    pub fn count_small_call() {
        SMALL_CALLS.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn now() -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `_rdtsc` reads the time-stamp counter. It touches no
            // memory and needs no feature gate on the x86_64 targets this
            // engine builds for.
            unsafe { core::arch::x86_64::_rdtsc() }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    /// A phase timer: `enter` samples the counter, `drop` adds the delta.
    pub struct Phase(usize, u64);

    impl Drop for Phase {
        fn drop(&mut self) {
            CYCLES[self.0].fetch_add(now().wrapping_sub(self.1), Ordering::Relaxed);
        }
    }

    /// Start timing `phase`, or `None` (and no timer) when the instrument is off.
    pub fn enter(phase: usize) -> Option<Phase> {
        enabled().then(|| Phase(phase, now()))
    }

    /// A hoisted [`enabled`] probe. `register_function` opens eleven phases per
    /// closure, and each [`enter`] re-reads the `OnceLock`; one snapshot per
    /// creation removes ten of those loads. The ceiling is real: with every
    /// guard removed outright a 300k-iteration closure row is 4.9% faster.
    pub struct Tracer(bool);

    impl Tracer {
        #[inline]
        pub fn begin() -> Self {
            Self(enabled())
        }

        #[inline]
        pub fn enter(&self, phase: usize) -> Option<Phase> {
            self.0.then(|| Phase(phase, now()))
        }
    }

    pub fn count_call() {
        if enabled() {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Start timing a call-path phase, or `None` when that instrument is off.
    pub fn call_enter(phase: usize) -> Option<Phase> {
        call_enabled().then(|| Phase(phase, now()))
    }

    /// One `ordinary_call` entry. Prints the table every 20,000 calls, so a host
    /// needs no exit hook to read it (the game has no such hook) and the ratios
    /// are cumulative from process start.
    pub fn count_call_path() {
        if !call_enabled() {
            return;
        }
        let n = CALL_PATH_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(20_000) {
            let per = n as f64;
            println!("call-phase\tcalls\t{n}");
            for index in CALL_FIRST..BODY_PREP {
                let cycles = CYCLES[index].load(Ordering::Relaxed);
                println!(
                    "call-phase\t{}\t{cycles}\t{:.1}/call",
                    NAMES[index],
                    cycles as f64 / per
                );
            }
            let small = SMALL_CALLS.load(Ordering::Relaxed);
            if small > 0 {
                println!("call-phase\tsmall_bodies\t{small}");
                for index in BODY_PREP..NAMES.len() {
                    let cycles = CYCLES[index].load(Ordering::Relaxed);
                    println!(
                        "call-phase\t{}\t{cycles}\t{:.1}/small",
                        NAMES[index],
                        cycles as f64 / small as f64
                    );
                }
            }
            // The helper census, cumulatively, on the same cadence. Diffing two
            // runs of the same scene with the loop's `n` changed is what
            // attributes a per-iteration helper: everything the scene calls is
            // in both totals, and only the loop's own traffic differs.
            if std::env::var_os("JIT_HELPER_STATS").is_some() {
                for (index, count) in crate::jit::JIT_HELPER_COUNTS.snapshot().iter().enumerate() {
                    if *count > 0 {
                        println!("call-helpers\t{index}\t{count}");
                    }
                }
            }
        }
    }

    /// Print one line per phase: total cycles and cycles per closure. The
    /// call-path rows are printed by [`count_call_path`] as they accrue.
    pub fn dump() {
        if !enabled() {
            return;
        }
        let calls = CALLS.load(Ordering::Relaxed).max(1);
        println!("closure-phase\tcalls\t{calls}");
        for (index, name) in NAMES.iter().enumerate().take(CALL_FIRST) {
            let cycles = CYCLES[index].load(Ordering::Relaxed);
            println!(
                "closure-phase\t{name}\t{cycles}\t{:.1}/call",
                cycles as f64 / calls as f64
            );
        }
    }
}
