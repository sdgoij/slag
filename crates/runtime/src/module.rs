//! Modules (spec ch. 16): Source Text Module Records, declaration
//! instantiation (linking), evaluation with top-level await, dynamic import,
//! import.meta, and JSON modules.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::property::PropertyKey;
use crux::span::Span;
use crux::string::JsString;
use crux::value::{Value, ValueKind};

use syntax::ast::{
    Argument, ArrayElement, AttributeKey, BindingPattern, Class, ClassElement, ClassElementName,
    ExportDecl, ExportDefault, ExportName, ExportSpecifier, Expr, ExprKind, ForBinding, ForInit,
    ImportEntry, ImportPhase, MemberProperty, Module, ModuleItem, ObjectProperty, PropertyName,
    Stmt, StmtKind, VarDeclKind, VarDeclarator,
};

use crate::agent::Agent;
use crate::async_await::AsyncFunctionState;
use crate::context::{ExecutionContext, ScriptOrModule};
use crate::env::{EnvRecord, EnvRef, create_import_binding, new_module_environment};
use crate::flow::Completion;
use crate::ir::{Suspension, VmOutcome};
use crate::realm::Realm;

/// The wait state of an `import.defer(...).then(...)` promise: (remaining,
/// capability resolve, capability reject, module).
#[derive(Debug, Clone)]
pub struct DeferredWait(
    pub std::rc::Rc<std::cell::RefCell<u32>>,
    pub Value,
    pub Value,
    pub Handle<crate::module::SourceTextModule>,
    pub Value,
    pub Value,
);

impl Trace for DeferredWait {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `.0` is the remaining-dependency counter (a plain u32).
        self.1.trace(visit);
        self.2.trace(visit);
        self.3.trace(visit);
        self.4.trace(visit);
        self.5.trace(visit);
    }
}

/// The status of a Source Text Module Record (spec 16.2.1.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleStatus {
    Unlinked,
    Linking,
    Linked,
    Evaluating,
    EvaluatingAsync,
    Evaluated,
}

impl ModuleStatus {
    /// The byte this status is written under, for the one writer that carries a
    /// module's state across a snapshot. Every variant has one: a host may
    /// snapshot a graph mid-link or mid-evaluation, and the state it captured is
    /// the state a restore owes it.
    pub fn byte(self) -> u8 {
        match self {
            ModuleStatus::Unlinked => 0,
            ModuleStatus::Linking => 1,
            ModuleStatus::Linked => 2,
            ModuleStatus::Evaluating => 3,
            ModuleStatus::EvaluatingAsync => 4,
            ModuleStatus::Evaluated => 5,
        }
    }

    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(ModuleStatus::Unlinked),
            1 => Some(ModuleStatus::Linking),
            2 => Some(ModuleStatus::Linked),
            3 => Some(ModuleStatus::Evaluating),
            4 => Some(ModuleStatus::EvaluatingAsync),
            5 => Some(ModuleStatus::Evaluated),
            _ => None,
        }
    }
}

/// An export entry (spec 16.2.1.18).
#[derive(Debug, Clone)]
pub struct ExportEntry {
    pub export_name: Option<ExportName>,
    pub module_request: Option<JsString>,
    pub import_name: Option<ExportName>,
    pub local_name: Option<crux::AtomId>,
}

/// The replaceable definition of a source text module: its parsed AST, its
/// source text and its import/export records. Keeping the definition in one
/// cell lets a development hot replacement swap a module's code at commit while
/// the record itself (its handle, namespace object and `import.meta`) keeps its
/// identity.
#[derive(Debug)]
pub struct ModuleDefinition {
    pub code: Module,
    /// The exact source text, for `Function.prototype.toString`.
    pub source: JsString,
    pub requested_modules: Vec<ModuleRequest>,
    /// (module specifier, entry, phase) of each import.
    pub import_entries: Vec<ModuleImport>,
    pub local_export_entries: Vec<ExportEntry>,
    pub indirect_export_entries: Vec<ExportEntry>,
    pub star_export_entries: Vec<ExportEntry>,
}

impl Trace for ModuleDefinition {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // The module source and the module-record strings (specifiers, import
        // attributes, export names) are JsStrings: a rope's children are heap
        // edges. `code` is the parsed AST (plain data), and the attribute keys
        // and export names copied out of it are plain too — an owned
        // `Arc<[u16]>` carries no heap edge to trace.
        self.source.trace(visit);
        for request in &self.requested_modules {
            request.specifier.trace(visit);
            for (_, value) in &request.attributes {
                value.trace(visit);
            }
        }
        for (specifier, _, _) in &self.import_entries {
            specifier.trace(visit);
        }
        for entry in self
            .local_export_entries
            .iter()
            .chain(&self.indirect_export_entries)
            .chain(&self.star_export_entries)
        {
            if let Some(request) = &entry.module_request {
                request.trace(visit);
            }
        }
    }
}

/// A Source Text Module Record.
#[derive(Debug)]
pub struct SourceTextModule {
    pub realm: Handle<Realm>,
    pub(crate) definition: RefCell<ModuleDefinition>,
    /// The name the code was compiled under — the host's `ScriptOrigin`
    /// resource name, or the specifier a host-provided source was resolved
    /// under — recorded for the same reason V8's `Script` records one: a stack
    /// frame reports the name of the code it is running. `None` until a caller
    /// that knows one says so.
    pub name: Option<JsString>,
    /// The module kind (JavaScript/JSON/text/bytes) selected at resolution
    /// by the import attributes.
    pub(crate) kind: ModuleKind,
    /// The JSX configuration the source was parsed with, if any. A snapshot
    /// carries it so a restored JSX module recompiles with the same lowering.
    pub(crate) jsx: Option<parser::JsxConfig>,
    pub status: RefCell<ModuleStatus>,
    pub environment: RefCell<Option<EnvRef>>,
    pub namespace: RefCell<Option<Value>>,
    /// The cycle root of this module's strongly connected component (spec
    /// 16.2.2.5 [[CycleRoot]]): set when a dependency cycle is closed during
    /// evaluation; an errored cycle's members re-import through it.
    pub cycle_root: RefCell<Option<Handle<SourceTextModule>>>,
    /// The modules (outside this module's cycle) waiting on this module's
    /// evaluation — [[AsyncParentModules]]: errors and fulfillments
    /// propagate to them.
    pub async_parents: RefCell<Vec<Handle<SourceTextModule>>>,
    /// [[PendingAsyncDependencies]]: the async dependency modules still being
    /// evaluated before this module's body can run.
    pub pending_async: RefCell<u32>,
    /// Where the body came to rest, for a module that stopped at a top-level
    /// await: the `await` expression's own span, published as the site by the
    /// suspension step. It is what the message a host reports for a stalled
    /// module answers its position from
    /// (`v8::Module::GetStalledTopLevelAwaitMessage`), because the suspension is
    /// the only place the engine knows where the body is. `None` while the body
    /// is running or after it has settled.
    pub stalled_await: RefCell<Option<Span>>,
    pub top_level_capability: RefCell<Option<crate::promise::PromiseCapability>>,
    /// A synthetic module's evaluation promise — what its steps answered —
    /// kept so a second evaluation answers the same promise instead of running
    /// the steps again. V8 keeps it as the module's [[TopLevelCapability]];
    /// the field above holds a *source text* module's capability, whose
    /// resolver the asynchronous waves settle.
    pub synthetic_result: RefCell<Option<Value>>,
    /// This module's synthetic aspect, `None` for every source text module
    /// (v8::Module::IsSyntheticModule).
    pub synthetic: Option<SyntheticModule>,
    pub evaluation_error: RefCell<Option<Value>>,
    /// [[ImportMeta]] (spec 16.2.1.8): created on first access and cached.
    pub import_meta: RefCell<Option<Value>>,
    /// [[ModuleSource]] (source-phase-imports): the `%AbstractModuleSource%`
    /// object wrapping this module's source, created on first access.
    pub module_source: RefCell<Option<Value>>,
    /// [[DeferredNamespace]] (import-defer): the deferred module namespace
    /// object, created on first access.
    pub deferred_namespace: RefCell<Option<Value>>,
}

impl Trace for SourceTextModule {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.realm.trace(visit);
        // The cells below are RefCells: `RefCell<T>`'s trace skips a cell
        // that is mutably borrowed mid-collection (per-allocation
        // `--gc-stress`) and aborts the sweep instead of panicking.
        self.environment.trace(visit);
        self.namespace.trace(visit);
        self.cycle_root.trace(visit);
        self.async_parents.trace(visit);
        self.top_level_capability.trace(visit);
        self.synthetic_result.trace(visit);
        self.synthetic.trace(visit);
        self.evaluation_error.trace(visit);
        self.import_meta.trace(visit);
        self.module_source.trace(visit);
        self.deferred_namespace.trace(visit);
        self.definition.trace(visit);
        self.name.trace(visit);
    }
}

impl SourceTextModule {
    /// The module's current definition: its AST, source text and import/export
    /// records. A hot replacement replaces the whole cell at commit.
    pub fn definition(&self) -> std::cell::Ref<'_, ModuleDefinition> {
        self.definition.borrow()
    }
}

/// A host-provided module source (HostResolveImportedModule): the raw
/// bytes of the module file. The module kind (JavaScript, JSON, text, or
/// bytes) is derived from the requested import attributes at resolution,
/// falling back to the registered kind (test262's `<module source>` host
/// artifact is a text module) and then the `.json` extension.
#[derive(Debug, Clone)]
pub struct HostModuleSource {
    pub bytes: Vec<u8>,
    pub(crate) kind: ModuleKind,
    /// The JSX configuration this source is parsed with, if any. Stored per
    /// source so changing the agent's config later cannot reparse an already
    /// registered module under a different transform.
    pub(crate) jsx: Option<parser::JsxConfig>,
}

impl Trace for HostModuleSource {
    fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}
}

impl Agent {
    /// Test/CLI hook: register a module the host can resolve by specifier.
    pub fn add_module(&mut self, specifier: &str, source: &str) {
        self.add_module_with_jsx(specifier, source, None);
    }

    /// Like [`Agent::add_module`], registering the module with the JSX
    /// configuration its source is parsed under.
    pub fn add_module_with_jsx(
        &mut self,
        specifier: &str,
        source: &str,
        jsx: Option<&parser::JsxConfig>,
    ) {
        self.roots.host_modules.borrow_mut().insert(
            JsString::from_utf8(specifier),
            HostModuleSource {
                bytes: source.as_bytes().to_vec(),
                kind: ModuleKind::Js,
                jsx: jsx.cloned(),
            },
        );
    }

    /// Test/CLI hook: register a raw-bytes module (text/bytes modules).
    pub fn add_bytes_module(&mut self, specifier: &str, bytes: &[u8]) {
        self.roots.host_modules.borrow_mut().insert(
            JsString::from_utf8(specifier),
            HostModuleSource {
                bytes: bytes.to_vec(),
                kind: ModuleKind::Js,
                jsx: None,
            },
        );
    }

    /// Test/CLI hook: register a source-capable module (the test262
    /// `<module source>` host artifact): a text module whose source is
    /// available to the source phase.
    pub fn add_source_module(&mut self, specifier: &str, source: &str) {
        self.roots.host_modules.borrow_mut().insert(
            JsString::from_utf8(specifier),
            HostModuleSource {
                bytes: source.as_bytes().to_vec(),
                kind: ModuleKind::Text,
                jsx: None,
            },
        );
    }

    /// Test/CLI hook: register a JSON module (the `.json` extension selects
    /// the JSON kind at resolution; kept for callers that pass non-`.json`
    /// specifiers).
    pub fn add_json_module(&mut self, specifier: &str, json: &str) {
        self.add_bytes_module(specifier, json.as_bytes());
    }
}

/// The import/export records of a module, collected from its AST
/// (spec 16.2.1.7-16.2.1.10). Built before the module handle is shared so the
/// entries can be populated without interior mutability. Each request carries
/// its phase (the plain `import`, or the source/deferred phases of
/// `import source`/`import defer`).
/// A module request (spec 16.2.1.17): one specifier a module imports or
/// re-exports, with the attributes and phase that selected it, in source order.
///
/// `span` is the specifier's own — the string literal, not the declaration that
/// asked for it. That is where an offset reported for a request belongs: an error
/// about a specifier points at the specifier, which is what the crate we stand in
/// for reports through `ModuleRequest::GetSourceOffset`.
#[derive(Debug, Clone)]
pub struct ModuleRequest {
    pub specifier: JsString,
    pub attributes: Vec<(AttributeKey, JsString)>,
    pub phase: ImportPhase,
    pub span: crux::span::Span,
}
/// An import entry: (specifier, entry, import phase).
pub type ModuleImport = (JsString, ImportEntry, ImportPhase);
struct ModuleRecords {
    requested_modules: Vec<ModuleRequest>,
    import_entries: Vec<ModuleImport>,
    local_export_entries: Vec<ExportEntry>,
    indirect_export_entries: Vec<ExportEntry>,
    star_export_entries: Vec<ExportEntry>,
}

/// The staged module records of an in-progress hot replacement. While it is
/// installed, [`host_resolve_imported_module`] resolves a staged key to its
/// staged record, so linking and evaluating the staged graph never touches the
/// live graph's records.
#[derive(Debug, Default)]
pub(crate) struct ModuleStaging {
    pub(crate) modules: std::collections::HashMap<JsString, Handle<SourceTextModule>>,
}

impl Trace for ModuleStaging {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for (key, module) in &self.modules {
            key.trace(visit);
            module.trace(visit);
        }
    }
}

fn empty_module_records() -> ModuleRecords {
    ModuleRecords {
        requested_modules: Vec::new(),
        import_entries: Vec::new(),
        local_export_entries: Vec::new(),
        indirect_export_entries: Vec::new(),
        star_export_entries: Vec::new(),
    }
}

/// Parse a module source into a Source Text Module Record. The module kind
/// comes from the requested import attributes (`type: json|text|bytes|js`),
/// falling back to the `.json` extension for attribute-less imports.
///
/// `name` is what a stack frame reports for code in this module — the host's
/// name for it, which is not always the specifier it was resolved under.
pub fn parse_module(
    agent: &mut Agent,
    specifier: &JsString,
    name: Option<&JsString>,
    source: &JsString,
    attributes: &[(AttributeKey, JsString)],
) -> Result<Handle<SourceTextModule>, JsError> {
    let kind = module_kind(agent, specifier, attributes);
    let jsx = agent.jsx_config().cloned();
    parse_module_of_kind(agent, specifier, name, source, kind, jsx.as_ref())
}

/// Parse a module as `kind`, the form a snapshot restore needs: the kind a
/// record was written under is not recoverable from its specifier alone (a
/// text or bytes module has no extension convention).
///
/// # Errors
///
/// Returns the parser's or validator's error for a source `kind` requires to
/// be valid (a JSON module's JSON, a JavaScript module's syntax).
pub(crate) fn parse_module_of_kind(
    agent: &mut Agent,
    specifier: &JsString,
    name: Option<&JsString>,
    source: &JsString,
    kind: ModuleKind,
    jsx: Option<&parser::JsxConfig>,
) -> Result<Handle<SourceTextModule>, JsError> {
    let realm = agent.current_realm()?;
    crate::expr::bump_template_parse_generation();
    let code = {
        let text = || {
            agent
                .roots
                .host_modules
                .borrow()
                .get(specifier)
                .map(|entry| String::from_utf8_lossy(&entry.bytes).into_owned())
                .unwrap_or_else(|| source.to_string_lossy())
        };
        match kind {
            ModuleKind::Json => {
                // A JSON module is a module whose default export is the JSON
                // value: `export default <json>`. The source must be
                // well-formed JSON first (spec 16.2.1.7.1 ParseModule): an
                // invalid source is a SyntaxError at resolution, even though
                // the wrapped text would parse as JavaScript.
                let text = text();
                crate::builtins::json::validate_json(agent, &text)?;
                let wrapped = format!("export default {text}");
                parser::parse_module(&wrapped)?
            }
            ModuleKind::Text => {
                // A text module is a Synthetic Module whose default export
                // is the raw source text as a string (CreateTextModule /
                // CreateDefaultExportSyntheticModule); the source is not
                // parsed as JavaScript.
                let text = text();
                let wrapped = format!("export default {:?}", text);
                parser::parse_module(&wrapped)?
            }
            ModuleKind::Bytes => {
                // A bytes module is a Synthetic Module whose default export
                // is an immutable Uint8Array of the raw file bytes
                // (CreateBytesModule / the immutable-arraybuffer proposal):
                // `buffer.immutable` is true and resize/transfer throw. The
                // buffer is created immutable via transferToImmutable.
                let bytes = agent
                    .roots
                    .host_modules
                    .borrow()
                    .get(specifier)
                    .map(|entry| entry.bytes.clone())
                    .unwrap_or_default();
                let values = bytes
                    .iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let wrapped = format!(
                    "export default new Uint8Array(Uint8Array.from([{values}]).buffer.transferToImmutable())"
                );
                parser::parse_module(&wrapped)?
            }
            ModuleKind::Js => match jsx {
                Some(config) => parser::parse_module_with_jsx(&source.to_string_lossy(), config)?,
                None => parser::parse_module(&source.to_string_lossy())?,
            },
        }
    };
    let records = collect_module_records(&code);
    let recorded_jsx = match kind {
        ModuleKind::Js => jsx.cloned(),
        _ => None,
    };
    Ok(module_record(
        realm,
        code,
        records,
        source.clone(),
        name.cloned(),
        kind,
        recorded_jsx,
    ))
}

fn module_definition(code: Module, source: JsString, records: ModuleRecords) -> ModuleDefinition {
    ModuleDefinition {
        code,
        source,
        requested_modules: records.requested_modules,
        import_entries: records.import_entries,
        local_export_entries: records.local_export_entries,
        indirect_export_entries: records.indirect_export_entries,
        star_export_entries: records.star_export_entries,
    }
}

/// Install a JavaScript module the host already parsed, so a run costs no lexing
/// or parsing. The AST is plain data (its text is owned `Arc<[u16]>`), which is
/// what lets a compile pool parse on a worker and install here — the record, its
/// handle, and its strings belong to the realm, so this half stays on the thread
/// that owns the isolate.
///
/// A pre-parsed module is always a JavaScript module: the JSON, text, and bytes
/// kinds are *synthesized* by the engine from an attribute-selected source, so
/// there is no host-parsed AST for them.
pub fn module_from_ast(
    agent: &mut Agent,
    name: Option<&JsString>,
    source: &JsString,
    code: Module,
) -> Result<Handle<SourceTextModule>, JsError> {
    module_from_ast_with_jsx(agent, name, source, code, None)
}

/// Like [`module_from_ast`], recording the JSX configuration the host parsed
/// `code` under (so snapshots and later re-parses keep the same lowering).
pub fn module_from_ast_with_jsx(
    agent: &mut Agent,
    name: Option<&JsString>,
    source: &JsString,
    code: Module,
    jsx: Option<&parser::JsxConfig>,
) -> Result<Handle<SourceTextModule>, JsError> {
    let realm = agent.current_realm()?;
    crate::expr::bump_template_parse_generation();
    let records = collect_module_records(&code);
    Ok(module_record(
        realm,
        code,
        records,
        source.clone(),
        name.cloned(),
        ModuleKind::Js,
        jsx.cloned(),
    ))
}

fn module_record(
    realm: Handle<Realm>,
    code: Module,
    records: ModuleRecords,
    source: JsString,
    name: Option<JsString>,
    kind: ModuleKind,
    jsx: Option<parser::JsxConfig>,
) -> Handle<SourceTextModule> {
    Handle::new(SourceTextModule {
        realm,
        definition: RefCell::new(module_definition(code, source, records)),
        name,
        kind,
        jsx,
        status: RefCell::new(ModuleStatus::Unlinked),
        environment: RefCell::new(None),
        namespace: RefCell::new(None),
        top_level_capability: RefCell::new(None),
        synthetic_result: RefCell::new(None),
        synthetic: None,
        evaluation_error: RefCell::new(None),
        import_meta: RefCell::new(None),
        module_source: RefCell::new(None),
        deferred_namespace: RefCell::new(None),
        cycle_root: RefCell::new(None),
        async_parents: RefCell::new(Vec::new()),
        pending_async: RefCell::new(0),
        stalled_await: RefCell::new(None),
    })
}

/// A synthetic module's own aspect (spec 16.2.1.5.2 CreateSyntheticModule /
/// `v8::Module::CreateSyntheticModule`): the export names the host declared,
/// the values it has set, and the callback its evaluation runs.
///
/// V8 keeps this as a record *kind* beside the source text one
/// (`SyntheticModule`, `v8/src/objects/synthetic-module.tq`); the engine keeps
/// one record with an aspect that decides, because everything else a module
/// has — its realm, status, namespace, cycle root and evaluation error — is the
/// same for both.
pub struct SyntheticModule {
    /// The name the host gave. Nothing in the language reads it; V8 keeps it
    /// for tooling.
    pub name: JsString,
    /// The declared export names, in the order the host gave them.
    pub export_names: Vec<JsString>,
    /// What evaluation runs (v8::SyntheticModuleEvaluationSteps). `fn` rather
    /// than a closure because that is the shape V8 takes.
    pub evaluation_steps: crate::api::SyntheticModuleEvaluationSteps,
    /// The realm the module was made in, which is the context the callback is
    /// handed — `None` for a module the snapshot restored, whose host callback
    /// cannot travel: a restored module's exports are the bindings the blob
    /// carried, and it has no steps to run.
    pub context: Option<crate::api::Context>,
}

impl Trace for SyntheticModule {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.name.trace(visit);
        for name in &self.export_names {
            name.trace(visit);
        }
        if let Some(context) = &self.context {
            context.realm().trace(visit);
        }
    }
}

impl std::fmt::Debug for SyntheticModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The context is left out: it is a realm handle on its isolate, which
        // says nothing about this record that the module's own `realm` does not.
        f.debug_struct("SyntheticModule")
            .field("name", &self.name)
            .field("export_names", &self.export_names)
            .finish_non_exhaustive()
    }
}

/// Create a synthetic module (spec 16.2.1.5.2): a record with the export names
/// the host declared and no source. It has no imports, so its instantiation
/// does nothing but the status, and its evaluation is the host's callback.
pub fn synthetic_module_create(
    agent: &mut Agent,
    context: crate::api::Context,
    name: &JsString,
    export_names: Vec<JsString>,
    evaluation_steps: crate::api::SyntheticModuleEvaluationSteps,
) -> Result<Handle<SourceTextModule>, JsError> {
    let realm = agent.current_realm()?;
    let module = Handle::new(SourceTextModule {
        realm,
        // An empty program: a synthetic module has no statements, which is
        // what `module_has_tla` and the other AST readers see of it.
        definition: RefCell::new(module_definition(
            parser::parse_module("")?,
            JsString::from_utf8(""),
            empty_module_records(),
        )),
        name: Some(name.clone()),
        kind: ModuleKind::Js,
        jsx: None,
        status: RefCell::new(ModuleStatus::Unlinked),
        environment: RefCell::new(None),
        namespace: RefCell::new(None),
        top_level_capability: RefCell::new(None),
        synthetic_result: RefCell::new(None),
        synthetic: Some(SyntheticModule {
            name: name.clone(),
            export_names,
            evaluation_steps,
            context: Some(context),
        }),
        evaluation_error: RefCell::new(None),
        import_meta: RefCell::new(None),
        module_source: RefCell::new(None),
        deferred_namespace: RefCell::new(None),
        cycle_root: RefCell::new(None),
        async_parents: RefCell::new(Vec::new()),
        pending_async: RefCell::new(0),
        stalled_await: RefCell::new(None),
    });
    Ok(module)
}

/// The steps a synthetic module has **none** of, after a restore.
///
/// A synthetic module's steps are a host `fn` pointer, which a blob cannot name
/// and another binary cannot honour, so the record carries none and
/// `module_synthetic_evaluation` refuses an evaluation of a restored module
/// before this is reached. It exists because the record's shape needs a `fn`,
/// not because anything can run it.
pub fn restored_synthetic_steps(
    _context: crate::api::Context,
    _module: crate::api::Module,
) -> Result<crate::api::Local, JsError> {
    Err(JsError::new(
        ErrorKind::TypeError,
        "a restored synthetic module has no evaluation steps".into(),
    ))
}

/// Rebuild a synthetic module a snapshot carried: its name and its export names,
/// and **no context**, because its evaluation steps were a host callback.
///
/// The exports' *values* need no work here: a synthetic module's
/// `[[Environment]]` is one binding per export name, and the reader installs the
/// environment the blob carried, so what `ResolveExport` answers and what an
/// importer reads are the same record — which is what lets a restored
/// `ext:core/ops` be imported from again.
pub fn synthetic_module_restore(
    _agent: &mut Agent,
    realm: Handle<Realm>,
    name: &JsString,
    export_names: Vec<JsString>,
) -> Result<Handle<SourceTextModule>, JsError> {
    let module = Handle::new(SourceTextModule {
        realm,
        // An empty program, exactly as `synthetic_module_create` makes: a
        // synthetic module has no statements.
        definition: RefCell::new(module_definition(
            parser::parse_module("")?,
            JsString::from_utf8(""),
            empty_module_records(),
        )),
        name: Some(name.clone()),
        kind: ModuleKind::Js,
        jsx: None,
        status: RefCell::new(ModuleStatus::Unlinked),
        environment: RefCell::new(None),
        namespace: RefCell::new(None),
        top_level_capability: RefCell::new(None),
        synthetic_result: RefCell::new(None),
        synthetic: Some(SyntheticModule {
            name: name.clone(),
            export_names,
            evaluation_steps: restored_synthetic_steps,
            context: None,
        }),
        evaluation_error: RefCell::new(None),
        import_meta: RefCell::new(None),
        module_source: RefCell::new(None),
        deferred_namespace: RefCell::new(None),
        cycle_root: RefCell::new(None),
        async_parents: RefCell::new(Vec::new()),
        pending_async: RefCell::new(0),
        stalled_await: RefCell::new(None),
    });
    Ok(module)
}

/// Set one of a synthetic module's exports
/// (v8::Module::SetSyntheticModuleExport): a write to the module's own export
/// binding, which is what an importer of that name holds.
///
/// A name the host did not declare, or a module that is not yet instantiated —
/// so whose bindings do not exist — is a `ReferenceError`, V8's
/// `kModuleExportUndefined`, "Export '%' is not defined in module"
/// (`SyntheticModule::SetExport`, `v8/src/objects/synthetic-module.cc:22`).
pub fn set_synthetic_module_export(
    module: &Handle<SourceTextModule>,
    name: &JsString,
    value: Value,
) -> Result<bool, JsError> {
    let synthetic = module.synthetic.as_ref().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "SetSyntheticModuleExport on a source text module".into(),
        )
    })?;
    let declared = synthetic
        .export_names
        .iter()
        .any(|declared| declared == name);
    let environment = module.environment.borrow().as_ref().copied();
    let Some(environment) = environment.filter(|_| declared) else {
        return Err(JsError::new(
            ErrorKind::ReferenceError,
            format!(
                "Export '{}' is not defined in module",
                name.to_string_lossy()
            ),
        ));
    };
    environment.set_mutable_binding(name, value, true)?;
    Ok(true)
}

/// The module kind requested by import attributes, or the `.json` extension
/// fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModuleKind {
    Js,
    Json,
    Text,
    Bytes,
}

impl ModuleKind {
    /// The byte this kind is written under in a module snapshot record.
    pub(crate) fn byte(self) -> u8 {
        match self {
            ModuleKind::Js => 0,
            ModuleKind::Json => 1,
            ModuleKind::Text => 2,
            ModuleKind::Bytes => 3,
        }
    }

    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(ModuleKind::Js),
            1 => Some(ModuleKind::Json),
            2 => Some(ModuleKind::Text),
            3 => Some(ModuleKind::Bytes),
            _ => None,
        }
    }
}

fn module_kind(
    agent: &Agent,
    specifier: &JsString,
    attributes: &[(AttributeKey, JsString)],
) -> ModuleKind {
    if let Some((_, value)) = attributes.iter().find(|(key, _)| key_string(key) == "type") {
        return match value.to_string_lossy().as_str() {
            "json" => ModuleKind::Json,
            "text" => ModuleKind::Text,
            "bytes" => ModuleKind::Bytes,
            _ => ModuleKind::Js,
        };
    }
    if let Some(entry) = agent.roots.host_modules.borrow().get(specifier)
        && entry.kind != ModuleKind::Js
    {
        return entry.kind;
    }
    if specifier.to_string_lossy().ends_with(".json") {
        ModuleKind::Json
    } else {
        ModuleKind::Js
    }
}

/// The text of an import-attribute key, for the host-facing request view.
pub(crate) fn key_string(key: &AttributeKey) -> String {
    match key {
        AttributeKey::Ident(atom) => crux::lookup(*atom).to_string_lossy(),
        AttributeKey::Str(text) => String::from_utf16_lossy(text),
    }
}

/// A module-record string for text the AST owns. `JsString`'s `Flat` form is
/// that `Arc`, so this shares the buffer instead of copying it.
fn js_text(text: &Arc<[u16]>) -> JsString {
    JsString::from_arc(text.clone())
}

fn js_attributes(attributes: &[(AttributeKey, Arc<[u16]>)]) -> Vec<(AttributeKey, JsString)> {
    attributes
        .iter()
        .map(|(key, value)| (key.clone(), js_text(value)))
        .collect()
}

/// CreateModuleSourceObject (source-phase-imports): an `%AbstractModuleSource%`
/// instance wrapping the module. Cached on the module record; the source text
/// comes from the host module bytes at `toString` time.
pub(crate) fn module_source_object(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    // A host that supplies the ModuleSource itself (`v8::Module`'s
    // ResolveSourceCallback) decides what a source-phase import of this record
    // binds, including for a kind the engine cannot represent (a source text
    // module has an empty [[ModuleSource]]).
    if let Some(source) = agent
        .roots
        .host_module_sources
        .borrow()
        .get(&module.as_any().addr())
        .copied()
    {
        return Ok(source);
    }
    // GetModuleSource: a Module Record with no source representation (every
    // ECMA-262 Module Record, i.e. a Source Text Module) has an *empty*
    // [[ModuleSource]], so a source-phase import of it throws a SyntaxError
    // (proposal InitializeEnvironment and ContinueDynamicImport).
    if module.kind == ModuleKind::Js {
        return Err(JsError::new(
            ErrorKind::SyntaxError,
            "source phase import is not available for this module".into(),
        ));
    }
    if let Some(source) = *module.module_source.borrow() {
        return Ok(source);
    }
    let realm = agent.current_realm()?;
    // A Module Source Object's [[Prototype]] is an object whose own
    // [[Prototype]] is %AbstractModuleSource%.prototype (proposal "Module
    // Source Objects"); `%ModuleSource.prototype%` is this host's subclass.
    let prototype = realm
        .intrinsics
        .get("%ModuleSource.prototype%")
        .and_then(|value| value.as_object())
        .or_else(|| {
            realm
                .intrinsics
                .get("%AbstractModuleSource.prototype%")
                .and_then(|value| value.as_object())
        });
    let object = JsObject::ordinary_object_create(prototype);
    let value = Value::Object(object);
    agent
        .roots
        .module_sources
        .borrow_mut()
        .insert(object.id(), *module);
    crux::heap::write_barrier(&**module, value);
    module.module_source.replace(Some(value));
    Ok(value)
}

/// HostResolveImportedModule (spec 16.6.1.1.2): the agent's registered module
/// map, cached in the realm's [[LoadedModules]]. `attributes` are the import
/// attributes of the requesting import (they select the module kind).
///
/// `referrer` is the name of the module the import is written in, which a host
/// resolver ([`crate::host::HostHooks::resolve_imported_specifier`]) maps the
/// specifier against to get the key the registry and the cache use. A host that
/// installed no resolver — or answered `None` — keeps the specifier as the key.
pub fn host_resolve_imported_module(
    agent: &mut Agent,
    specifier: &JsString,
    referrer: Option<&JsString>,
    attributes: &[(AttributeKey, JsString)],
) -> Result<Handle<SourceTextModule>, JsError> {
    let realm = agent.current_realm()?;
    // Name resolution (HostResolveImportedModule step 1) happens before the
    // cache, the host loader, and the registry: every lookup below uses the key
    // the resolver answered. A module a host also registered under the raw
    // specifier is only reachable when the resolver declines.
    let resolved = crate::host::resolve_imported_specifier(agent, specifier, referrer);
    let key = resolved.as_ref().unwrap_or(specifier);
    // A development hot replacement overlays staged records on the live graph:
    // an updated (or newly discovered) module resolves to its staged record,
    // while every unchanged module falls through to `loaded_modules`.
    let staging = agent.roots.module_staging.borrow().is_some();
    if staging && let Some(module) = staged_module(agent, key) {
        return Ok(module);
    }
    if let Some(module) = realm.loaded_modules.borrow().get(key) {
        return Ok(*module);
    }
    // A host loader (HostResolveImportedModule) wins over the engine's own
    // source registry.
    let attributes_view: Vec<(JsString, JsString)> = attributes
        .iter()
        .map(|(key, value)| (JsString::from_utf8(&key_string(key)), value.clone()))
        .collect();
    if let Some(loaded) = crate::host::resolve_imported_module(agent, key, &attributes_view) {
        let module = loaded?;
        let handle = module.handle();
        if staging {
            stage_module(agent, key.clone(), handle);
        } else {
            crux::heap::write_barrier_handle(&*realm, handle);
            realm
                .loaded_modules
                .borrow_mut()
                .insert(key.clone(), handle);
        }
        return Ok(handle);
    }
    let source = agent
        .roots
        .host_modules
        .borrow()
        .get(key)
        .cloned()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                format!("Cannot find module {}", key.to_string_lossy()),
            )
        })?;
    let text = String::from_utf8_lossy(&source.bytes).into_owned();
    let source_text = JsString::from_utf8(&text);
    // A source registered with its own JSX configuration keeps that transform;
    // a source registered without one uses the agent's current configuration.
    let jsx = source.jsx.clone().or_else(|| agent.jsx_config().cloned());
    let kind = module_kind(agent, key, attributes);
    let module = parse_module_of_kind(agent, key, Some(key), &source_text, kind, jsx.as_ref())?;
    if staging {
        stage_module(agent, key.clone(), module);
    } else {
        crux::heap::write_barrier_handle(&*realm, module);
        realm
            .loaded_modules
            .borrow_mut()
            .insert(key.clone(), module);
    }
    Ok(module)
}

fn staged_module(agent: &Agent, key: &JsString) -> Option<Handle<SourceTextModule>> {
    agent
        .roots
        .module_staging
        .borrow()
        .as_ref()
        .and_then(|staging| staging.modules.get(key).copied())
}

fn stage_module(agent: &Agent, key: JsString, module: Handle<SourceTextModule>) {
    if let Some(staging) = agent.roots.module_staging.borrow_mut().as_mut() {
        staging.modules.insert(key, module);
    }
}

/// Collect the import and export entries of a module's AST.
fn collect_module_records(code: &Module) -> ModuleRecords {
    let mut requested_modules = Vec::new();
    let mut import_entries = Vec::new();
    let mut local_export_entries = Vec::new();
    let mut indirect_export_entries = Vec::new();
    let mut star_export_entries = Vec::new();
    for item in &code.body {
        match item {
            ModuleItem::Import(import) => {
                for entry in &import.entries {
                    import_entries.push((js_text(&import.specifier), entry.clone(), import.phase));
                }
                requested_modules.push(ModuleRequest {
                    specifier: js_text(&import.specifier),
                    attributes: js_attributes(&import.attributes),
                    phase: import.phase,
                    span: import.specifier_span,
                });
            }
            ModuleItem::Export(export) => match export {
                ExportDecl::Named { specifiers, .. } => {
                    for spec in specifiers {
                        let (local, exported) = match spec {
                            ExportSpecifier::Same(name) => (name.clone(), name.clone()),
                            ExportSpecifier::Alias { local, exported } => {
                                (local.clone(), exported.clone())
                            }
                        };
                        let ExportName::Ident(local_id) = local else {
                            continue;
                        };
                        // A re-export of an imported name resolves through the
                        // import (spec 16.2.1.7.1 step 10): a namespace import
                        // becomes an indirect namespace export (both star
                        // resolutions then agree on the namespace), and a
                        // named import an indirect single-name export.
                        if let Some((specifier, entry, phase)) = import_entries
                            .iter()
                            .find(|(_, entry, _)| matches!(entry, ImportEntry::Namespace { local, .. } | ImportEntry::Named { local, .. } | ImportEntry::Default { local, .. } if crux::lookup(*local) == crux::lookup(local_id)))
                        {
                            if *phase == ImportPhase::Source {
                                // A re-export of a source-phase import
                                // (`import source x from …; export { x }`) is
                                // reclassified to an indirect export whose
                                // [[ImportName]] is ~source~: ResolveExport
                                // resolves it to the target module's
                                // ModuleSource object.
                                indirect_export_entries.push(ExportEntry {
                                    export_name: Some(exported),
                                    module_request: Some(specifier.clone()),
                                    import_name: Some(ExportName::Str(source_marker())),
                                    local_name: None,
                                });
                                continue;
                            }
                            if *phase == ImportPhase::Defer
                                && matches!(entry, ImportEntry::Namespace { .. })
                            {
                                // A re-export of a deferred namespace import
                                // (`import defer * as ns from …;
                                // export { ns }`) is reclassified to an
                                // indirect export resolving to the module's
                                // deferred namespace object (import-defer).
                                indirect_export_entries.push(ExportEntry {
                                    export_name: Some(exported),
                                    module_request: Some(specifier.clone()),
                                    import_name: Some(ExportName::Str(defer_marker())),
                                    local_name: None,
                                });
                                continue;
                            }
                            match entry {
                                ImportEntry::Namespace { .. } => {
                                    indirect_export_entries.push(ExportEntry {
                                        export_name: Some(exported),
                                        module_request: Some(specifier.clone()),
                                        import_name: None,
                                        local_name: None,
                                    });
                                }
                                ImportEntry::Named { imported, .. } => {
                                    let import_name = match imported {
                                        ExportName::Ident(id) => ExportName::Ident(*id),
                                        ExportName::Str(text) => ExportName::Str(text.clone()),
                                    };
                                    indirect_export_entries.push(ExportEntry {
                                        export_name: Some(exported),
                                        module_request: Some(specifier.clone()),
                                        import_name: Some(import_name),
                                        local_name: None,
                                    });
                                }
                                ImportEntry::Default { .. } => {
                                    indirect_export_entries.push(ExportEntry {
                                        export_name: Some(exported),
                                        module_request: Some(specifier.clone()),
                                        import_name: Some(ExportName::Ident(crux::intern(
                                            "default".encode_utf16().collect::<Vec<u16>>().as_slice(),
                                        ))),
                                        local_name: None,
                                    });
                                }
                            }
                            continue;
                        }
                        local_export_entries.push(ExportEntry {
                            export_name: Some(exported),
                            module_request: None,
                            import_name: None,
                            local_name: Some(local_id),
                        });
                    }
                }
                ExportDecl::From {
                    specifiers,
                    namespace,
                    specifier,
                    specifier_span,
                    attributes,
                    ..
                } => {
                    if let Some(namespace) = namespace {
                        // `export * as ns from ...`: a local namespace binding
                        // whose value is the imported module's namespace. The
                        // export name may be a string (arbitrary module
                        // namespace names).
                        let local = match namespace {
                            ExportName::Ident(id) => ExportName::Ident(*id),
                            ExportName::Str(text) => ExportName::Str(text.clone()),
                        };
                        local_export_entries.push(ExportEntry {
                            export_name: Some(local),
                            module_request: Some(js_text(specifier)),
                            import_name: None,
                            local_name: None,
                        });
                    } else if specifiers.is_empty() {
                        // `export * from ...`
                        star_export_entries.push(ExportEntry {
                            export_name: None,
                            module_request: Some(js_text(specifier)),
                            import_name: None,
                            local_name: None,
                        });
                    } else {
                        for spec in specifiers {
                            let (local, exported) = match spec {
                                ExportSpecifier::Same(name) => (name.clone(), name.clone()),
                                ExportSpecifier::Alias { local, exported } => {
                                    (local.clone(), exported.clone())
                                }
                            };
                            indirect_export_entries.push(ExportEntry {
                                export_name: Some(exported),
                                module_request: Some(js_text(specifier)),
                                import_name: Some(local),
                                local_name: None,
                            });
                        }
                    }
                    requested_modules.push(ModuleRequest {
                        specifier: js_text(specifier),
                        attributes: js_attributes(attributes),
                        phase: ImportPhase::Import,
                        span: *specifier_span,
                    });
                }
                ExportDecl::Declaration(stmt) => {
                    for name in declared_names(&stmt.kind) {
                        local_export_entries.push(ExportEntry {
                            export_name: Some(ExportName::Ident(name)),
                            module_request: None,
                            import_name: None,
                            local_name: Some(name),
                        });
                    }
                }
                ExportDecl::Default(default) => match &**default {
                    ExportDefault::Function(f) => {
                        // `export default function [name]() {}`: the export
                        // name `default` resolves to the function's local
                        // name (or a synthesized one).
                        let local = f.name.unwrap_or_else(|| {
                            crux::intern(
                                "*default*".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            )
                        });
                        local_export_entries.push(ExportEntry {
                            export_name: Some(ExportName::Ident(crux::intern(
                                "default".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            ))),
                            module_request: None,
                            import_name: None,
                            local_name: Some(local),
                        });
                    }
                    ExportDefault::Class(c) => {
                        let local = c.name.unwrap_or_else(|| {
                            crux::intern(
                                "*default*".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            )
                        });
                        local_export_entries.push(ExportEntry {
                            export_name: Some(ExportName::Ident(crux::intern(
                                "default".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            ))),
                            module_request: None,
                            import_name: None,
                            local_name: Some(local),
                        });
                    }
                    ExportDefault::Expr(_) => {
                        local_export_entries.push(ExportEntry {
                            export_name: Some(ExportName::Ident(crux::intern(
                                "default".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            ))),
                            module_request: None,
                            import_name: None,
                            local_name: Some(crux::intern(
                                "*default*".encode_utf16().collect::<Vec<u16>>().as_slice(),
                            )),
                        });
                    }
                },
            },
            ModuleItem::Stmt(_) => {}
        }
    }
    ModuleRecords {
        requested_modules,
        import_entries,
        local_export_entries,
        indirect_export_entries,
        star_export_entries,
    }
}

/// The declared names of an `export` declaration statement.
fn declared_names(kind: &StmtKind) -> Vec<crux::AtomId> {
    let mut names = Vec::new();
    match kind {
        StmtKind::VarDecl { decls, .. } => {
            for decl in decls {
                let mut out = Vec::new();
                crate::script::bound_names(&decl.pattern, &mut out);
                names.extend(out.into_iter().map(|name| crux::intern(name.as_slice())));
            }
        }
        StmtKind::FunctionDecl(function) => {
            if let Some(name) = function.name {
                names.push(name);
            }
        }
        StmtKind::ClassDecl(class) => {
            if let Some(name) = class.name {
                names.push(name);
            }
        }
        _ => {}
    }
    names
}

/// ModuleDeclarationInstantiation (spec 16.2.2.4): link the module's imports
/// and exports against the module environment, recursively.
pub fn module_declaration_instantiation(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<(), JsError> {
    // CreateSyntheticModule (spec 16.2.1.5.2): a synthetic module's
    // [[Environment]] holds a mutable binding for each name its host declared,
    // initialized to *undefined* — the cell per name V8 makes at instantiation
    // (`SyntheticModule::PrepareInstantiate`,
    // `v8/src/objects/synthetic-module.cc:86`). It has no imports to resolve and
    // no outer environment: those bindings are the whole of what
    // `SetSyntheticModuleExport` writes and what an import of one of these names
    // reads, which is why the record is made here rather than a side table
    // beside it.
    if let Some(synthetic) = &module.synthetic {
        // Replacing a record that already exists would discard the values a
        // host has set, so the creation is behind the same status check the
        // early return always had.
        if *module.status.borrow() == ModuleStatus::Unlinked {
            let env = new_module_environment(None);
            crux::heap::write_barrier_handle(&**module, env);
            for name in &synthetic.export_names {
                env.create_mutable_binding(name, false)?;
                env.initialize_binding(name, Value::Undefined)?;
            }
            module.environment.replace(Some(env));
            module.status.replace(ModuleStatus::Linked);
        }
        return Ok(());
    }
    // The resolved-imports Vec is a local heap buffer, held across the
    // resolve/instantiate recursion that allocates.
    let mut roots = crux::heap::RootScope::new();
    match *module.status.borrow() {
        // A module already on the link stack (cycle) or past linking returns
        // immediately (spec 16.2.1.6.1.2.1 step 6).
        ModuleStatus::Unlinked => {}
        _ => return Ok(()),
    }
    module.status.replace(ModuleStatus::Linking);
    // NewModuleEnvironment(module.[[Realm]].[[GlobalEnv]]) (spec
    // 16.2.1.6.1.2.1 step 4): the module env chains to the global env so
    // module bodies resolve realm globals (URIError, assert, …).
    let env = new_module_environment(Some(module.realm.global_env));
    crux::heap::write_barrier_handle(&**module, env);
    module.environment.replace(Some(env));

    // spec 16.2.1.6.1.2.1 step 8: every requested module — including those
    // referenced only by `export *`/`export {} from` — must resolve before
    // this module's own bindings are created. Resolving an import can
    // land on a star-reached module, whose environment must exist already;
    // instantiation is idempotent through the status check. All requested
    // modules resolve first (in source order): a resolution failure is a
    // host error that aborts before any export resolution runs, so an
    // unresolvable specifier surfaces ahead of a transitive linking error
    // (`source-phase-import/import-source.js`).
    let requested = module.definition().requested_modules.clone();
    let mut resolved: Vec<Handle<SourceTextModule>> = Vec::with_capacity(requested.len());
    for request in &requested {
        let imported = host_resolve_imported_module(
            agent,
            &request.specifier,
            module.name.as_ref(),
            &request.attributes,
        )?;
        resolved.push(imported);
        roots.root_box(imported);
    }
    for imported in &resolved {
        module_declaration_instantiation(agent, imported)?;
    }

    // Import bindings (live, through the imported module's environment). A
    // source-phase import binds the imported module's ModuleSource object
    // (spec 16.2.2.4 step 28); a deferred import binds the deferred namespace
    // (lazily evaluated on access).
    let imports = module.definition().import_entries.clone();
    for (specifier, entry, phase) in imports {
        let imported = host_resolve_imported_module(agent, &specifier, module.name.as_ref(), &[])?;
        module_declaration_instantiation(agent, &imported)?;
        match phase {
            ImportPhase::Source => {
                let ImportEntry::Default { local, .. } = entry else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "source-phase import must have a single binding".into(),
                    ));
                };
                let source = module_source_object(agent, &imported)?;
                let name = crux::lookup(local);
                env.create_immutable_binding(&name, true)?;
                env.initialize_binding(&name, source)?;
                continue;
            }
            ImportPhase::Defer => {
                // The deferred form is a namespace import only; the binding is
                // the deferred namespace object (module namespace exotic
                // object with [[Deferred]] = true), evaluated lazily on
                // access.
                let ImportEntry::Namespace { local, .. } = entry else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "deferred import must be a namespace import".into(),
                    ));
                };
                let namespace = deferred_namespace(agent, &imported)?;
                let name = crux::lookup(local);
                env.create_immutable_binding(&name, true)?;
                env.initialize_binding(&name, namespace)?;
                continue;
            }
            ImportPhase::Import => {}
        }
        let (local, import_name) = match entry {
            ImportEntry::Namespace { local, .. } => {
                // A namespace import binds to the imported module's namespace.
                let namespace = module_namespace(agent, &imported)?;
                let name = crux::lookup(local);
                env.create_immutable_binding(&name, true)?;
                env.initialize_binding(&name, namespace)?;
                continue;
            }
            ImportEntry::Default { local, .. } => {
                (crux::lookup(local), JsString::from_utf8("default"))
            }
            ImportEntry::Named {
                imported, local, ..
            } => {
                let import_name = match imported {
                    ExportName::Ident(id) => crux::lookup(id),
                    ExportName::Str(text) => JsString::from_arc(text.clone()),
                };
                (crux::lookup(local), import_name)
            }
        };
        // Resolve the imported name through the target module's exports
        // (spec 16.2.1.7.3.1 step 5): the defining binding may live under a
        // different local name (e.g. `default` is bound as `*default*`) or
        // in a deeper module.
        let mut resolve_set = Vec::new();
        match resolve_export(agent, &imported, &import_name, &mut resolve_set)? {
            Some(ResolvedBinding::Local(target, binding)) => {
                let target_env =
                    target
                        .environment
                        .borrow()
                        .as_ref()
                        .copied()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::TypeError,
                                "imported module has no environment".into(),
                            )
                        })?;
                create_import_binding(&env, &local, target_env, &binding)?;
            }
            Some(ResolvedBinding::Namespace(target)) => {
                let namespace = module_namespace(agent, &target)?;
                env.create_immutable_binding(&local, true)?;
                env.initialize_binding(&local, namespace)?;
            }
            // A named import of a re-exported deferred-namespace binding binds
            // the underlying module's deferred namespace object.
            Some(ResolvedBinding::DeferredNamespace(target)) => {
                let namespace = deferred_namespace(agent, &target)?;
                env.create_immutable_binding(&local, true)?;
                env.initialize_binding(&local, namespace)?;
            }
            // A named import of a re-exported source-phase binding binds the
            // underlying module's ModuleSource object (spec
            // InitializeEnvironment step: resolution.[[BindingName]] is
            // ~source~).
            Some(ResolvedBinding::Source(target)) => {
                let source = module_source_object(agent, &target)?;
                env.create_immutable_binding(&local, true)?;
                env.initialize_binding(&local, source)?;
            }
            None => {
                return Err(JsError::new(
                    ErrorKind::SyntaxError,
                    format!(
                        "Module {} does not export {}",
                        specifier.to_string_lossy(),
                        import_name.to_string_lossy()
                    ),
                ));
            }
        }
    }

    // Local export bindings.
    // Instantiate the module's top-level declarations first: the export loop
    // below must not pre-create bindings for names the declarations bind
    // (spec 16.2.1.6.1.2.1 step 7 creates an export binding only when the
    // local name is not declared — `const x; export { x }` collides
    // otherwise).
    instantiate_module_declarations(agent, module, &env)?;

    // Local export bindings.
    let local_exports = module.definition().local_export_entries.clone();
    for export in &local_exports {
        if let Some(module_request) = &export.module_request {
            // `export * as ns from ...`: bind the imported module's namespace
            // (spec 16.2.2.4 step 28) at instantiation time.
            let imported =
                host_resolve_imported_module(agent, module_request, module.name.as_ref(), &[])?;
            module_declaration_instantiation(agent, &imported)?;
            let namespace = module_namespace(agent, &imported)?;
            let name = export_name_string(export.export_name.as_ref())?;
            if !env.has_binding(&name)? {
                env.create_mutable_binding(&name, false)?;
            }
            env.initialize_binding(&name, namespace)?;
            continue;
        }
        if let Some(local) = export.local_name {
            let name = crux::lookup(local);
            if !env.has_binding(&name)? {
                env.create_mutable_binding(&name, false)?;
            }
        }
    }

    // Indirect export bindings (re-exports). InitializeEnvironment only
    // validates that each re-export resolves; the binding itself is read
    // through ResolveExport at namespace access time (spec 16.2.1.7.3.1
    // step 1).
    let indirect_exports = module.definition().indirect_export_entries.clone();
    for export in &indirect_exports {
        let specifier = export.module_request.as_ref().ok_or_else(|| {
            JsError::new(ErrorKind::TypeError, "indirect export has no module".into())
        })?;
        let imported = host_resolve_imported_module(agent, specifier, module.name.as_ref(), &[])?;
        module_declaration_instantiation(agent, &imported)?;
        // A namespace re-export (`import * as ns; export { ns }`) has no
        // import name: the binding is the imported module's namespace.
        if export.import_name.is_none() {
            module_namespace(agent, &imported)?;
            continue;
        }
        let import_name = export_name_string(export.import_name.as_ref())?;
        // A reclassified source/deferred marker resolves to the imported
        // module itself (the ModuleSource / deferred namespace object), not
        // to an export name — no further validation is needed.
        if import_name.as_slice() == &source_marker()[..]
            || import_name.as_slice() == &defer_marker()[..]
        {
            continue;
        }
        let mut resolve_set = Vec::new();
        if resolve_export(agent, &imported, &import_name, &mut resolve_set)?.is_none() {
            return Err(JsError::new(
                ErrorKind::SyntaxError,
                format!(
                    "Module {} does not export {}",
                    specifier.to_string_lossy(),
                    import_name.to_string_lossy()
                ),
            ));
        }
    }

    module.status.replace(ModuleStatus::Linked);
    Ok(())
}

/// The var-declared names of a statement, descending into statement bodies
/// (VarDeclaredNames semantics, spec 16.2.1.7.1.5): a `var` in a for head, an
/// if branch, or a nested block hoists to the module. Function and class
/// bodies are separate units and contribute nothing.
fn collect_module_var_names(stmt: &Stmt, out: &mut Vec<JsString>) {
    match &stmt.kind {
        StmtKind::VarDecl {
            kind: VarDeclKind::Var,
            decls,
            ..
        } => {
            for decl in decls {
                crate::script::bound_names(&decl.pattern, out);
            }
        }
        StmtKind::Block(block) => {
            for inner in &block.stmts {
                collect_module_var_names(inner, out);
            }
        }
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            collect_module_var_names(consequent, out);
            if let Some(alternate) = alternate {
                collect_module_var_names(alternate, out);
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_module_var_names(body, out);
        }
        StmtKind::For { init, body, .. } => {
            if let Some(syntax::ForInit::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            }) = init
            {
                for decl in decls {
                    crate::script::bound_names(&decl.pattern, out);
                }
            }
            collect_module_var_names(body, out);
        }
        StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
            if let syntax::ForBinding::VarDecl {
                kind: VarDeclKind::Var,
                pattern,
                ..
            } = left
            {
                crate::script::bound_names(pattern, out);
            }
            collect_module_var_names(body, out);
        }
        StmtKind::Labeled { body, .. } => collect_module_var_names(body, out),
        StmtKind::With { body, .. } => collect_module_var_names(body, out),
        StmtKind::Switch { cases, .. } => {
            for case in cases {
                for inner in &case.consequent {
                    collect_module_var_names(inner, out);
                }
            }
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            for inner in &block.stmts {
                collect_module_var_names(inner, out);
            }
            if let Some(handler) = handler {
                for inner in &handler.body.stmts {
                    collect_module_var_names(inner, out);
                }
            }
            if let Some(finalizer) = finalizer {
                for inner in &finalizer.stmts {
                    collect_module_var_names(inner, out);
                }
            }
        }
        _ => {}
    }
}

/// The module's top-level var/function/lexical declarations bind into the
/// module environment (spec 16.2.2.4 steps 22-27).
fn instantiate_module_declarations(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    env: &EnvRef,
) -> Result<(), JsError> {
    let stmts = module_statements(module);
    // Var declarations first (hoisted), then functions, then lexical.
    // VarDeclaredNames descends into statement bodies (for heads, if
    // branches, blocks), so the hoisted bindings exist for every `var`
    // anywhere in the module body (spec 16.2.2.4 steps 22-27).
    let mut var_names: Vec<JsString> = Vec::new();
    for stmt in &stmts {
        collect_module_var_names(stmt, &mut var_names);
    }
    for name in var_names {
        if !env.has_binding(&name)? {
            env.create_mutable_binding(&name, false)?;
        }
        // spec 16.2.1.7.3.1 step 6: var bindings start initialized to
        // *undefined* (a pre-existing binding is a declaration the pre-pass
        // created, or a function/import name the parser forbids from
        // colliding with a var).
        env.initialize_binding(&name, Value::Undefined)?;
    }
    for stmt in &stmts {
        let StmtKind::FunctionDecl(function) = &stmt.kind else {
            continue;
        };
        if let Some(name) = function.name {
            let name = crux::lookup(name);
            if !env.has_binding(&name)? {
                env.create_mutable_binding(&name, false)?;
            }
            // The function's own source span, not the whole module text
            // (Function.prototype.toString, spec 20.2.3.5).
            let module_source = module.definition().source.clone();
            let module_text = module_source.as_slice();
            let (start, end) = (function.span.start as usize, function.span.end as usize);
            let source = (start < end && end <= module_text.len())
                .then(|| JsString::from_utf16(&module_text[start..end]));
            let func = crate::function::instantiate_function_with_source(
                agent,
                function,
                *env,
                true,
                source,
                Vec::new().into(),
                Vec::new().into(),
                false,
                None,
                None,
            )?;
            // The function's `import.meta` resolves lexically to this module
            // (spec 13.3.7.1); instantiation runs in the harness context, so
            // record the declaring module explicitly. The module text is also
            // the text this body's spans are offsets into — registration had
            // no frame carrying it, so the fallback above could only have named
            // the function's own slice, which a nested closure's span would run
            // past.
            if let ValueKind::Function(handle) = func.kind()
                && let Some(mut record) = agent.ecma_function_mut(&handle.id())
            {
                record.declaring_script_or_module =
                    Some(crate::context::ScriptOrModule::Module(*module));
                record.set_parse_text(module_source.clone());
            }
            env.initialize_binding(&name, func)?;
        }
    }
    for stmt in &stmts {
        match &stmt.kind {
            StmtKind::VarDecl { kind, decls, .. } if *kind != syntax::ast::VarDeclKind::Var => {
                for decl in decls {
                    let mut names = Vec::new();
                    crate::script::bound_names(&decl.pattern, &mut names);
                    for name in names {
                        if *kind == syntax::ast::VarDeclKind::Const {
                            env.create_immutable_binding(&name, true)?;
                        } else {
                            env.create_mutable_binding(&name, false)?;
                        }
                    }
                }
            }
            StmtKind::UsingDecl { decls, .. } => {
                for decl in decls {
                    let mut names = Vec::new();
                    crate::script::bound_names(&decl.pattern, &mut names);
                    for name in names {
                        env.create_mutable_binding(&name, false)?;
                    }
                }
            }
            StmtKind::ClassDecl(class) => {
                if let Some(name) = class.name {
                    let name = crux::lookup(name);
                    if !env.has_binding(&name)? {
                        env.create_mutable_binding(&name, false)?;
                    }
                }
            }
            _ => {}
        }
    }
    // The synthesized `*default*` binding for `export default expr` is
    // created uninitialized by the lexical-declaration loop above and
    // initialized by the body's `let *default* = <expr>` statement: it is in
    // the temporal dead zone until the module body evaluates it (spec
    // 15.2.3.11 InitializeBoundName). A default function/class declaration
    // was already instantiated and bound by the earlier loops.
    {
        let definition = module.definition();
        for export in &definition.local_export_entries {
            if let Some(local) = export.local_name
                && crux::lookup(local) == JsString::from_utf8("*default*")
            {
                let name = JsString::from_utf8("*default*");
                if !env.has_binding(&name)? {
                    env.create_mutable_binding(&name, false)?;
                }
            }
        }
    }
    Ok(())
}

/// The module's executable statements (declarations of `export ...` included).
fn module_statements(module: &Handle<SourceTextModule>) -> Vec<Stmt> {
    let mut stmts = Vec::new();
    let definition = module.definition();
    for item in &definition.code.body {
        match item {
            ModuleItem::Stmt(stmt) => stmts.push(stmt.clone()),
            ModuleItem::Export(ExportDecl::Declaration(stmt)) => stmts.push(stmt.clone()),
            ModuleItem::Export(ExportDecl::Default(default)) => match &**default {
                ExportDefault::Function(function) => {
                    let mut function = function.clone();
                    if function.name.is_none() {
                        function.name = Some(crux::intern(
                            "*default*".encode_utf16().collect::<Vec<u16>>().as_slice(),
                        ));
                    }
                    stmts.push(Stmt {
                        span: function.span,
                        kind: StmtKind::FunctionDecl(function),
                    });
                }
                ExportDefault::Class(class) => {
                    let mut class = class.clone();
                    if class.name.is_none() {
                        class.name = Some(crux::intern(
                            "*default*".encode_utf16().collect::<Vec<u16>>().as_slice(),
                        ));
                    }
                    stmts.push(Stmt {
                        span: class.span,
                        kind: StmtKind::ClassDecl(class),
                    });
                }
                ExportDefault::Expr(expr) => {
                    // `export default <expr>`: a lexical binding that the
                    // body's InitializeBoundName (spec 15.2.3.11 step 5)
                    // initializes at evaluation time — the binding is TDZ
                    // until then, like any other lexical declaration.
                    let atom =
                        crux::intern("*default*".encode_utf16().collect::<Vec<u16>>().as_slice());
                    stmts.push(Stmt {
                        span: expr.span,
                        kind: StmtKind::VarDecl {
                            kind: VarDeclKind::Let,
                            decls: vec![VarDeclarator {
                                pattern: BindingPattern::Ident(atom),
                                init: Some(expr.clone()),
                                span: expr.span,
                            }],
                        },
                    });
                }
            },
            _ => {}
        }
    }
    stmts
}

/// ModuleEvaluation (spec 16.2.2.5): create the namespace and execute the
/// module's body, deferring it until any async dependencies settle and
/// recording the cycle root when a dependency cycle is detected.
pub fn module_evaluation(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    if module.synthetic.is_some() {
        return synthetic_module_evaluation(agent, module);
    }
    // GC-2 note: the wave holds module handles and specifier JsStrings in
    // local heap buffers (the dependency clone, the gathered async-dependency
    // Vec) across recursion that allocates; module records stay reachable
    // through `loaded_modules`, and the current module joins
    // `module_eval_stack` below.
    let promise_ctor = || {
        module
            .realm
            .intrinsics
            .get("%Promise%")
            .unwrap_or(Value::Undefined)
    };
    let status = *module.status.borrow();
    match status {
        ModuleStatus::Evaluated => {
            // spec Evaluate steps 2-3: an errored module — or a fulfilled
            // member of an errored cycle, redirected through its cycle root —
            // rejects a fresh capability with the recorded error.
            let recorded = (*module.evaluation_error.borrow()).or_else(|| {
                module
                    .cycle_root
                    .borrow()
                    .as_ref()
                    .and_then(|root| *root.evaluation_error.borrow())
            });
            if let Some(error) = recorded {
                let capability = crate::promise::new_promise_capability(agent, &promise_ctor())?;
                // The promise is a Rust local while the reject builtin call (which
                // allocates its frame) runs; an unrooted promise is swept and the
                // rejection never settles.
                let mut roots = crux::heap::RootScope::new();
                roots.root(&capability);
                crate::function::call(agent, &capability.reject, Value::Undefined, &[error])?;
                return Ok(capability.promise);
            }
            return Ok(module
                .top_level_capability
                .borrow()
                .as_ref()
                .map(|c| c.promise)
                .unwrap_or(Value::Undefined));
        }
        ModuleStatus::Evaluating => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cyclic module evaluation".into(),
            ));
        }
        ModuleStatus::EvaluatingAsync => {
            return Ok(module
                .top_level_capability
                .borrow()
                .as_ref()
                .map(|c| c.promise)
                .unwrap_or(Value::Undefined));
        }
        _ => {}
    }
    // A module reached through a star export may never have been linked
    // (`export *` does not create an import entry); link it on demand.
    if *module.status.borrow() == ModuleStatus::Unlinked {
        module_declaration_instantiation(agent, module)?;
    }
    module.status.replace(ModuleStatus::Evaluating);
    module_namespace(agent, module)?;
    agent.roots.module_eval_stack.borrow_mut().push(*module);
    // Evaluate the module's dependencies depth-first (spec 16.2.1.6.1.3.1
    // steps 11-12). A dependency that is already evaluating is a cycle: its
    // body finishes on the current evaluation stack, so it is skipped here.
    let dependencies = module.definition().requested_modules.clone();
    let dependencies_result = (|| -> Result<(), JsError> {
        // A source- or deferred-phase request is not evaluated by the wave
        // (`import source`/`import defer` do not evaluate their target). A
        // deferred request still forces its asynchronous transitive
        // dependencies to evaluate, and this module waits on them
        // (InnerModuleEvaluation step 12 + GatherAsynchronousTransitiveDependencies):
        // `import defer` of a top-level-await module runs that module's
        // async evaluation.
        for request in dependencies {
            let specifier = request.specifier;
            let phase = request.phase;
            let imported =
                host_resolve_imported_module(agent, &specifier, module.name.as_ref(), &[])?;
            if phase == ImportPhase::Defer {
                let async_deps =
                    gather_async_transitive_dependencies(agent, &imported, &mut Vec::new())?;
                for dep in async_deps {
                    let dep_status = *dep.status.borrow();
                    match dep_status {
                        ModuleStatus::Evaluated => {
                            if let Some(error) = *dep.evaluation_error.borrow() {
                                return Err(JsError::new(
                                    ErrorKind::TypeError,
                                    "dependency module errored".into(),
                                )
                                .with_value(error));
                            }
                        }
                        ModuleStatus::EvaluatingAsync => {
                            register_async_parent(agent, module, &dep)?;
                        }
                        _ => {
                            module_evaluation(agent, &dep)?;
                            if *dep.status.borrow() == ModuleStatus::EvaluatingAsync {
                                register_async_parent(agent, module, &dep)?;
                            }
                        }
                    }
                }
                continue;
            }
            if phase != ImportPhase::Import {
                continue;
            }
            let status = *imported.status.borrow();
            match status {
                ModuleStatus::Evaluating => {
                    // A dependency cycle: the imported module is the first
                    // member of the cycle on the evaluation stack, hence the
                    // [[CycleRoot]]; record it on every member above it.
                    let stack = agent.roots.module_eval_stack.borrow();
                    if let Some(index) = stack.iter().position(|m| Handle::ptr_eq(*m, imported)) {
                        let root = imported;
                        for member in &stack[index..] {
                            if member.cycle_root.borrow().is_none() {
                                crux::heap::write_barrier_handle(&**member, root);
                                *member.cycle_root.borrow_mut() = Some(root);
                            }
                        }
                    }
                }
                ModuleStatus::Evaluated => {
                    // Already settled: an errored dependency aborts this
                    // module's evaluation with the recorded error (spec
                    // 16.2.2.5 InnerModuleEvaluation step 6 — the abrupt
                    // completion propagates).
                    if let Some(error) = *imported.evaluation_error.borrow() {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "dependency module errored".into(),
                        )
                        .with_value(error));
                    }
                }
                ModuleStatus::EvaluatingAsync => {
                    // An async dependency still being evaluated: wait on it
                    // (through its cycle root) before running this body.
                    register_async_parent(agent, module, &imported)?;
                }
                _ => {
                    module_evaluation(agent, &imported)?;
                    // A synchronously-errored dependency aborts this module's
                    // evaluation with the dependency's error (spec 16.2.2.5
                    // InnerModuleEvaluation step 6).
                    if let Some(error) = *imported.evaluation_error.borrow() {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "dependency module errored".into(),
                        )
                        .with_value(error));
                    }
                    if *imported.status.borrow() == ModuleStatus::EvaluatingAsync {
                        register_async_parent(agent, module, &imported)?;
                    }
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = dependencies_result {
        module.status.replace(ModuleStatus::Evaluated);
        agent.roots.module_eval_stack.borrow_mut().pop();
        return Err(error);
    }
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor())?;
    crux::heap::write_barrier(&**module, capability.promise);
    crux::heap::write_barrier(&**module, capability.resolve);
    crux::heap::write_barrier(&**module, capability.reject);
    module
        .top_level_capability
        .replace(Some(capability.clone()));
    // The body may suspend on top-level await, so it always runs in the
    // resumable driver; synchronous modules complete on the first pass.
    module.status.replace(ModuleStatus::EvaluatingAsync);
    if *module.pending_async.borrow() > 0 {
        // spec 16.2.2.5 steps 13-14: the body is deferred until the async
        // dependencies settle (AsyncModuleExecutionFulfilled/Rejected).
        agent.roots.module_eval_stack.borrow_mut().pop();
        return Ok(capability.promise);
    }
    let body_result = execute_module_body(agent, module);
    agent.roots.module_eval_stack.borrow_mut().pop();
    body_result?;
    Ok(capability.promise)
}

/// Record `module` as waiting on `dep`'s evaluation — spec 16.2.2.5
/// [[AsyncParentModules]]. A non-cycle importer of a cycle member waits on
/// the cycle's root, so its body runs only after the whole cycle finishes
/// (pending-async-dep-from-cycle). A cycle member waits on the dependency
/// itself: its body must not run until the async cycle-member dependency
/// settles.
fn register_async_parent(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    dep: &Handle<SourceTextModule>,
) -> Result<(), JsError> {
    let _ = agent;
    let target = if module.cycle_root.borrow().is_some() {
        *dep
    } else {
        (*dep.cycle_root.borrow()).unwrap_or(*dep)
    };
    target.async_parents.borrow_mut().push(*module);
    crux::heap::write_barrier_handle(&*target, *module);
    *module.pending_async.borrow_mut() += 1;
    Ok(())
}

/// Run a module's body in the resumable driver (spec 16.2.2.5 steps 12+):
/// the module must already be EVALUATING-ASYNC with a top-level capability
/// installed. Used for immediate execution and when a deferred module's
/// pending async dependencies settle.
fn execute_module_body(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<(), JsError> {
    // An errored cycle may already have settled this module (the rejection
    // propagates before its deferred body runs); the body is a no-op then.
    if module.evaluation_error.borrow().is_some() {
        return Ok(());
    }
    let env = (*module.environment.borrow())
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "module is not linked".into()))?;
    let stmts = module_statements(module);
    let context = ExecutionContext {
        function: None,
        realm: module.realm,
        script_or_module: Some(ScriptOrModule::Module(*module)),
        lexical_environment: env,
        variable_environment: env,
        private_environment: None,
        source: Some(std::rc::Rc::new(module.definition().source.clone())),
        annex_b_hoistable: Default::default(),
        arguments_state: Default::default(),
        position: None,
    };
    agent.roots.execution_context_stack.push(context.clone());
    let strict = true;
    let body = crate::ir::compile_statements(&stmts, strict, false, agent.debug_points())?;
    let (promise, resolve, reject) = {
        let capability = module
            .top_level_capability
            .borrow()
            .clone()
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    "module body executed without a capability".into(),
                )
            })?;
        (capability.promise, capability.resolve, capability.reject)
    };
    // The state's promise/resolve/reject/context/body are a local `Rc` until
    // the run finishes and `attach_await` registers the state; root it.
    let mut state_roots = crux::heap::RootScope::new();
    let state = Rc::new(RefCell::new(AsyncFunctionState {
        vm: Some({
            crate::call_census::count(crate::call_census::POOL_MODULE);
            agent.take_vm(env, strict)
        }),
        body: Rc::new(body),
        context,
        promise,
        resolve,
        reject,
        module: Some(*module),
        resume_ok: None,
        resume_err: None,
    }));
    state_roots.root(&state);
    let mut state_ref = state.borrow_mut();
    let body = state_ref.body.clone();
    let outcome = match state_ref.vm.as_mut() {
        Some(vm) => vm.start(agent, &body),
        None => Err(JsError::new(
            ErrorKind::TypeError,
            "module body has no VM".into(),
        )),
    };
    drop(state_ref);
    match outcome {
        Ok(VmOutcome::Completed(completion)) => {
            agent.roots.execution_context_stack.pop();
            // The module body's `using` resources are disposed at completion
            // in reverse registration order, like an async body (spec 9.4.3
            // + 16.2.2.5): drain and dispose before settling the capability.
            let resources = state
                .borrow()
                .vm
                .as_ref()
                .map_or_else(Vec::new, |vm| vm.lexical_env.drain_disposable_resources());
            if resources.is_empty() {
                finish_module_evaluation(agent, module, &state, completion)?;
            } else {
                crate::builtins::disposable::dispose_async_body_resources(
                    agent,
                    resources,
                    completion,
                    crate::builtins::disposable::AsyncBodySettlement::Module {
                        module: *module,
                        state: state.clone(),
                    },
                )?;
            }
        }
        // `run_inner`'s driver consumes tail calls internally (modules cannot
        // contain return statements); an escaped one is an internal invariant
        // violation.
        Ok(VmOutcome::TailCall(_)) => {
            agent.roots.execution_context_stack.pop();
            return Err(JsError::new(
                ErrorKind::TypeError,
                "tail call escaped the module driver".into(),
            ));
        }
        // `run_inner`'s driver performs a withdrawn call before the body can
        // complete; an escaped one is an internal invariant violation.
        Ok(VmOutcome::Call) => {
            agent.roots.execution_context_stack.pop();
            return Err(JsError::new(
                ErrorKind::TypeError,
                "withdrawn call escaped the module driver".into(),
            ));
        }
        Ok(VmOutcome::Suspended(Suspension::Await(value))) => {
            // The body has come to rest at a top-level await, and where it rests
            // is what the message a host reports for a stalled module answers
            // from: the suspension step published the await's own span as the
            // site, so the body context's position is it.
            let site = agent
                .roots
                .execution_context_stack
                .last()
                .and_then(|context| context.position);
            module.stalled_await.replace(site);
            crate::async_await::save_await_site(agent, &state);
            agent.roots.execution_context_stack.pop();
            crate::async_await::attach_await(agent, &state, value)?;
        }
        Ok(VmOutcome::Suspended(_)) => {
            agent.roots.execution_context_stack.pop();
            module.status.replace(ModuleStatus::Evaluated);
            return Err(JsError::new(
                ErrorKind::TypeError,
                "module body suspended on a non-await point".into(),
            ));
        }
        Ok(VmOutcome::Paused(_)) => {
            agent.roots.execution_context_stack.pop();
            return Err(crate::ir::pause_without_run());
        }
        Err(error) => {
            agent.roots.execution_context_stack.pop();
            // An abrupt completion that is not a statement-level `throw` — a
            // call that threw, a failed coercion — settles the module the same
            // way one that is: the value goes on the module's
            // `[[EvaluationError]]` and the capability rejects, so `Evaluate`
            // answers a rejected promise instead of failing synchronously. A
            // `throw` crossing a call boundary arrives here as
            // `flow::uncaught_error`, which already carries the value the body
            // threw, so the rejection reason keeps that identity.
            let completion = Completion::Throw(crate::promise::error_value(agent, &error));
            let resources = state
                .borrow()
                .vm
                .as_ref()
                .map_or_else(Vec::new, |vm| vm.lexical_env.drain_disposable_resources());
            if resources.is_empty() {
                finish_module_evaluation(agent, module, &state, completion)?;
            } else {
                crate::builtins::disposable::dispose_async_body_resources(
                    agent,
                    resources,
                    completion,
                    crate::builtins::disposable::AsyncBodySettlement::Module {
                        module: *module,
                        state: state.clone(),
                    },
                )?;
            }
        }
    }
    Ok(())
}

/// The tail of an async module evaluation: settle the top-level capability,
/// then propagate the completion to the async parents (spec 16.2.2.5
/// AsyncModuleExecutionFulfilled/Rejected).
pub(crate) fn finish_module_evaluation(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    state: &Rc<RefCell<AsyncFunctionState>>,
    completion: Completion,
) -> Result<(), JsError> {
    // The body is no longer suspended on anything, so it has no site to report.
    module.stalled_await.replace(None);
    let (resolve, reject) = {
        let state = state.borrow();
        (state.resolve, state.reject)
    };
    // An errored cycle's rejection may already have settled this module (a
    // deferred body is a no-op after the propagation); the later completion
    // must not re-settle it.
    if module.evaluation_error.borrow().is_some() {
        return Ok(());
    }
    module.status.replace(ModuleStatus::Evaluated);
    match completion {
        Completion::Return(_) | Completion::Normal(_) => {
            // AsyncModuleExecutionFulfilled (spec 16.2.2.5 step 2): the
            // capability resolves with *undefined* — never with the body's
            // completion value, which could be a pending promise (e.g. the
            // value of a trailing dynamic-import statement) and deadlock.
            crate::function::call(agent, &resolve, Value::Undefined, &[Value::Undefined])?;
            notify_async_parents_fulfilled(agent, module)?;
        }
        Completion::Empty => {
            crate::function::call(agent, &resolve, Value::Undefined, &[Value::Undefined])?;
            notify_async_parents_fulfilled(agent, module)?;
        }
        Completion::Throw(value) => {
            crux::heap::write_barrier(&**module, value);
            module.evaluation_error.replace(Some(value));
            crate::function::call(
                agent,
                &reject,
                Value::Undefined,
                std::slice::from_ref(&value),
            )?;
            propagate_module_error(agent, module, value)?;
        }
        Completion::Break { .. } | Completion::Continue { .. } => {
            let error = Value::String(Handle::new(JsString::from_utf8(
                "Illegal control flow in a module body",
            )));
            crux::heap::write_barrier(&**module, error);
            module.evaluation_error.replace(Some(error));
            crate::function::call(
                agent,
                &reject,
                Value::Undefined,
                std::slice::from_ref(&error),
            )?;
            propagate_module_error(agent, module, error)?;
        }
    }
    Ok(())
}

/// AsyncModuleExecutionRejected (spec 16.2.2.5): record the error on every
/// still-pending async parent and reject its capability with the same error,
/// chaining up the parent tree.
fn propagate_module_error(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    error: Value,
) -> Result<(), JsError> {
    let parents = std::mem::take(&mut *module.async_parents.borrow_mut());
    // The parents left the module's traced field; the reject calls below
    // allocate, so keep the taken list (and each parent's capability) alive.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&parents);
    for parent in parents {
        if *parent.status.borrow() != ModuleStatus::EvaluatingAsync {
            continue;
        }
        parent.status.replace(ModuleStatus::Evaluated);
        crux::heap::write_barrier(&*parent, error);
        parent.evaluation_error.replace(Some(error));
        let reject = parent
            .top_level_capability
            .borrow()
            .as_ref()
            .map(|c| c.reject);
        if let Some(reject) = reject {
            crate::function::call(
                agent,
                &reject,
                Value::Undefined,
                std::slice::from_ref(&error),
            )?;
        }
        propagate_module_error(agent, &parent, error)?;
    }
    Ok(())
}

/// AsyncModuleExecutionFulfilled (spec 16.2.2.5): notify the async parents;
/// a parent whose pending count reaches zero runs its deferred body.
fn notify_async_parents_fulfilled(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<(), JsError> {
    let parents = std::mem::take(&mut *module.async_parents.borrow_mut());
    let mut roots = crux::heap::RootScope::new();
    roots.root(&parents);
    for parent in parents {
        if *parent.status.borrow() != ModuleStatus::EvaluatingAsync {
            continue;
        }
        let pending = {
            let mut pending = parent.pending_async.borrow_mut();
            *pending = pending.saturating_sub(1);
            *pending
        };
        if pending == 0 {
            // Defer the parent's body through the job queue: the parents of
            // a fulfilled module run breadth-first, so a parent's own
            // fulfillment does not cascade into its parents' parents before
            // the remaining siblings execute (spec 16.2.2.5 — the DFS visit
            // order is preserved).
            let realm = agent.current_realm().ok();
            agent.enqueue_promise_job(realm, move |agent| {
                execute_module_body(agent, &parent)?;
                Ok(Value::Undefined)
            });
        }
    }
    Ok(())
}

/// GetModuleNamespace (spec 16.2.2.6): the module namespace exotic object.
pub fn module_namespace(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    if let Some(namespace) = *module.namespace.borrow() {
        return Ok(namespace);
    }
    let value = create_namespace(agent, module, false)?;
    crux::heap::write_barrier(&**module, value);
    module.namespace.replace(Some(value));
    Ok(value)
}

/// GetModuleNamespace(module, ~defer~) (import-defer): the deferred namespace
/// — the same exotic object with [[Deferred]] = true, evaluated lazily on
/// property access. Cached per module, distinct from the eager namespace.
pub fn deferred_namespace(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    if let Some(namespace) = *module.deferred_namespace.borrow() {
        return Ok(namespace);
    }
    let value = create_namespace(agent, module, true)?;
    crux::heap::write_barrier(&**module, value);
    module.deferred_namespace.replace(Some(value));
    Ok(value)
}

/// `import.defer(...)` (import-defer): the DeferredModule object returned by
/// the dynamic form — an ordinary object whose `.then` method resolves with
/// the module's deferred namespace after its asynchronous transitive
/// dependencies settle. The module itself is not evaluated.
pub(crate) fn deferred_module_object(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let prototype = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| value.as_object());
    let object = JsObject::ordinary_object_create(prototype);
    let then = Function::create_builtin(
        Some(JsString::from_utf8("then")),
        2,
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "DeferredModule.then must be called through the agent".into(),
            ))
        }),
        None,
        None,
    )?;
    agent
        .roots
        .deferred_module_thens
        .borrow_mut()
        .insert(then.id(), *module);
    object.create_data_property_or_throw(&JsString::from_utf8("then"), Value::Function(then))?;
    Ok(Value::Object(object))
}

/// Dispatch the DeferredModule `.then` method (import-defer): returns a
/// promise that settles with the module's deferred namespace once its
/// asynchronous transitive dependencies have evaluated (the module itself is
/// not evaluated). The user's onFulfilled/onRejected run per the thenable
/// protocol (a `then` getter on the namespace is never consulted).
pub fn dispatch_deferred_module_then(
    agent: &mut Agent,
    callee: &Value,
    _this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let module = agent.deferred_module_then(function.id())?;
    let on_fulfilled = args.first().cloned().unwrap_or(Value::Undefined);
    let on_rejected = args.get(1).cloned().unwrap_or(Value::Undefined);
    Some(deferred_module_then(
        agent,
        &module,
        on_fulfilled,
        on_rejected,
    ))
}

fn deferred_module_then(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    on_fulfilled: Value,
    on_rejected: Value,
) -> Result<Value, JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor)?;
    let resolve = capability.resolve;
    let reject = capability.reject;
    // The load completes asynchronously (the host's FinishLoadingImportedModule
    // with phase ~defer~): gather and evaluate the module's asynchronous
    // transitive dependencies, then settle with the deferred namespace — the
    // module itself is left unevaluated for lazy access.
    let realm = agent.current_realm()?;
    let module = *module;
    agent.enqueue_generic_job(Some(realm), move |agent| {
        let result = (|| -> Result<(), JsError> {
            let async_deps = gather_async_transitive_dependencies(agent, &module, &mut Vec::new())?;
            if async_deps.is_empty() {
                return settle_deferred_then(
                    agent,
                    &module,
                    &on_fulfilled,
                    &on_rejected,
                    &resolve,
                    &reject,
                );
            }
            await_async_dependencies(
                agent,
                &module,
                async_deps,
                on_fulfilled,
                on_rejected,
                resolve,
                reject,
            )
        })();
        if let Err(error) = result {
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
        }
        Ok(Value::Undefined)
    });
    Ok(capability.promise)
}

/// Wait for every async dependency's evaluation promise before settling
/// (spec FinishLoadingImportedModule step 4: Perform PromiseAll over the
/// evaluation promises), then settle the capability through
/// `on_fulfilled`/`on_rejected` with `module`'s deferred namespace.
fn await_async_dependencies(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    async_deps: Vec<Handle<SourceTextModule>>,
    on_fulfilled: Value,
    on_rejected: Value,
    resolve: Value,
    reject: Value,
) -> Result<(), JsError> {
    let remaining = Rc::new(RefCell::new(async_deps.len() as u32));
    let wait_id = NEXT_DEFERRED_WAIT.fetch_add(1, Ordering::Relaxed);
    agent.roots.deferred_module_waits.borrow_mut().insert(
        wait_id,
        DeferredWait(
            remaining.clone(),
            on_fulfilled,
            on_rejected,
            *module,
            resolve,
            reject,
        ),
    );
    let fulfill = make_deferred_waiter(agent, wait_id, false)?;
    let on_rejected_wait = make_deferred_waiter(agent, wait_id, true)?;
    for dep in async_deps {
        let evaluation = module_evaluation(agent, &dep)?;
        // SafePerformPromiseAll (spec 16.2.1.6.2.1): the evaluation promises
        // are aggregated with PerformPromiseThen, which attaches reactions
        // directly — a patched `Promise.prototype.then` is never consulted.
        crate::promise::perform_promise_then(
            agent,
            &evaluation,
            Some(fulfill),
            Some(on_rejected_wait),
            None,
        )?;
    }
    Ok(())
}

/// `Module::EvaluateForImportDefer` (`v8/src/api/api.cc:2473`): start
/// evaluating this module's asynchronous transitive dependencies and answer a
/// promise that settles once they have. The module itself is not evaluated —
/// its deferred namespace evaluates lazily, on first property access.
///
/// A module with no asynchronous dependency has nothing to wait for, and V8
/// answers an already-fulfilled promise carrying the deferred namespace: the
/// promise's state is how a host tells that case from the waiting one without
/// awaiting either.
pub fn evaluate_for_import_defer(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    // GC-2: the gathered dependency handles sit in a local Vec; the
    // capability and the namespace are also local across the calls below.
    let async_deps = gather_async_transitive_dependencies(agent, module, &mut Vec::new())?;
    let promise_ctor = module
        .realm
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    roots.root(&async_deps);
    if async_deps.is_empty() {
        let namespace = deferred_namespace(agent, module)?;
        roots.root_value(namespace);
        crate::function::call(
            agent,
            &capability.resolve,
            Value::Undefined,
            std::slice::from_ref(&namespace),
        )?;
        return Ok(capability.promise);
    }
    // A dependency that fails to evaluate at all (a cyclic record, an errored
    // one) propagates: V8 answers the empty handle with the exception pending,
    // rather than a promise that rejects.
    await_async_dependencies(
        agent,
        module,
        async_deps,
        Value::Undefined,
        Value::Undefined,
        capability.resolve,
        capability.reject,
    )?;
    Ok(capability.promise)
}

/// Settle the DeferredModule `.then` promise: create the deferred namespace,
/// run the user's onFulfilled (per the thenable protocol), and resolve the
/// returned promise with its result.
fn settle_deferred_then(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    on_fulfilled: &Value,
    on_rejected: &Value,
    resolve: &Value,
    reject: &Value,
) -> Result<(), JsError> {
    let namespace = deferred_namespace(agent, module)?;
    let result = if crux::value::is_callable(on_fulfilled) {
        crate::function::call(
            agent,
            on_fulfilled,
            Value::Undefined,
            std::slice::from_ref(&namespace),
        )
    } else {
        Ok(namespace)
    };
    match result {
        Ok(value) => crate::function::call(agent, resolve, Value::Undefined, &[value]).map(|_| ()),
        Err(error) => {
            if crux::value::is_callable(on_rejected) {
                let rejection = crate::promise::error_value(agent, &error);
                crate::function::call(agent, on_rejected, Value::Undefined, &[rejection])?;
            }
            crate::function::call(agent, reject, Value::Undefined, &[namespace]).map(|_| ())
        }
    }
}

static NEXT_DEFERRED_WAIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn make_deferred_waiter(
    agent: &mut Agent,
    wait_id: u64,
    is_reject: bool,
) -> Result<Value, JsError> {
    let closure = Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "deferred waiter must be called through the agent".into(),
            ))
        }),
        None,
        None,
    )?;
    agent
        .deferred_module_waiter_fns
        .insert(closure.id(), (wait_id, is_reject));
    Ok(Value::Function(closure))
}

/// Dispatch the DeferredModule wait continuations (import-defer): the
/// countdown closures attached to each async dependency's evaluation promise.
pub fn dispatch_deferred_module_wait(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let (wait_id, is_reject) = agent
        .deferred_module_waiter_fns
        .get(&function.id())
        .copied()?;
    Some((|| -> Result<Value, JsError> {
        let Some(DeferredWait(remaining, on_fulfilled, on_rejected, module, resolve, reject)) =
            agent.deferred_module_wait(wait_id)
        else {
            return Ok(Value::Undefined);
        };
        if is_reject {
            // The rejection reason is the awaited dependency's error.
            let reason = args.first().cloned().unwrap_or(Value::Undefined);
            if crux::value::is_callable(&on_rejected) {
                crate::function::call(
                    agent,
                    &on_rejected,
                    Value::Undefined,
                    std::slice::from_ref(&reason),
                )?;
            }
            crate::function::call(agent, &reject, Value::Undefined, &[reason])?;
            *remaining.borrow_mut() = 0;
            return Ok(Value::Undefined);
        }
        let mut remaining = remaining.borrow_mut();
        *remaining = remaining.saturating_sub(1);
        if *remaining == 0 {
            // All async dependencies settled; settle with the deferred
            // namespace (created lazily — the module itself is not evaluated
            // yet).
            settle_deferred_then(
                agent,
                &module,
                &on_fulfilled,
                &on_rejected,
                &resolve,
                &reject,
            )?;
        }
        Ok(Value::Undefined)
    })())
}

/// ModuleNamespaceCreate (spec 10.4.6.2): the shared namespace construction.
fn create_namespace(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    deferred: bool,
) -> Result<Value, JsError> {
    // GetExportedNames (spec 16.2.1.7.1.1): local + indirect names, then the
    // names of every star export, with a cycle guard so a self- or mutually
    // star-exporting module (`export * from` itself) terminates. The namespace
    // object is created only after the full list is known — the guard must
    // not rely on the cached namespace, which is set at the end.
    let mut names: Vec<JsString> = Vec::new();
    let mut stack: Vec<Handle<SourceTextModule>> = Vec::new();
    if let Some(synthetic) = &module.synthetic {
        // A synthetic module's exports are exactly the names its host declared:
        // there is nothing to resolve and no star to follow
        // (`Module::GetModuleNamespace`, `v8/src/objects/module.cc:380`).
        names.extend(synthetic.export_names.iter().cloned());
    } else {
        collect_exported_names(agent, module, &mut stack, &mut names)?;
        // GetModuleNamespace (spec 10.4.6.6 step 4): only names that resolve
        // unambiguously appear on the namespace. A name that does not resolve
        // (or resolves ambiguously through multiple star exports) is omitted.
        names.retain(|name| {
            let mut resolve_set = Vec::new();
            resolve_export(agent, module, name, &mut resolve_set).is_ok_and(|r| r.is_some())
        });
    }
    names.sort_by(|a, b| a.as_slice().cmp(b.as_slice()));
    let exports: Vec<PropertyKey> = names
        .into_iter()
        .map(|name| PropertyKey::from_js_string(&name))
        .collect();
    let namespace = JsObject::module_namespace_object_create(exports, deferred)?;
    let namespace_value = Value::Object(namespace);
    if deferred {
        agent
            .roots
            .deferred_namespaces
            .borrow_mut()
            .insert(namespace.id(), *module);
    } else {
        agent
            .roots
            .module_namespaces
            .borrow_mut()
            .insert(namespace.id(), *module);
    }
    Ok(namespace_value)
}

/// Whether the object is a deferred module namespace. The runtime dispatches
/// the import-defer evaluation trigger here; crux itself cannot reach the
/// agent.
pub fn deferred_namespace_module(
    agent: &Agent,
    obj: &JsObject,
) -> Option<Handle<SourceTextModule>> {
    if !matches!(
        obj.kind,
        crux::object::ObjectKind::ModuleNamespace(ref slots) if slots.deferred
    ) {
        return None;
    }
    agent.deferred_namespace(obj.id())
}

/// EnsureDeferredNamespaceEvaluation, keyed by the accessed property
/// (IsSymbolLikeNamespaceKey, import-defer): symbols and `then` bypass the
/// evaluation trigger; other keys force it.
pub fn ensure_deferred_namespace_evaluation_key(
    agent: &mut Agent,
    obj: &JsObject,
    key: &crux::property::PropertyKey,
) -> Result<(), JsError> {
    // Only a deferred namespace can trigger, and the key test below allocates
    // (a `JsString` to UTF-8 conversion), so it must not run on the ordinary
    // reads that reach this from every accessor scan (`find_ecma_accessor`)
    // and every `put_value`.
    if deferred_namespace_module(agent, obj).is_none() {
        return Ok(());
    }
    match key {
        crux::property::PropertyKey::Symbol(_) => return Ok(()),
        crux::property::PropertyKey::String(id) => {
            if crux::lookup(*id).to_string_lossy() == "then" {
                return Ok(());
            }
        }
    }
    ensure_deferred_namespace_evaluation(agent, obj)
}

/// [[HasProperty]] with the import-defer evaluation trigger (spec 10.4.6.4):
/// walks the prototype chain from `obj`, dispatching
/// EnsureDeferredNamespaceEvaluation when a deferred namespace is reached, so
/// `key in obj` triggers even when the namespace is only in the chain. A
/// proxy or typed-array base intercepts the walk before the chain is
/// consulted and delegates to the crux [[HasProperty]] (the `has` trap / the
/// integer-indexed interception).
pub fn has_property_with_deferred_trigger(
    agent: &mut Agent,
    object: &crux::object::JsObject,
    key: &crux::property::PropertyKey,
) -> Result<bool, JsError> {
    let mut prototype: Option<crux::handle::Handle<crux::object::JsObject>> = None;
    loop {
        let obj = match &prototype {
            None => object,
            Some(handle) => handle,
        };
        // A proxy's [[HasProperty]] runs its `has` trap (or forwards to the
        // target), the typed-array exotic intercepts canonical index keys, and a
        // host object asks its embedder first. Delegate all three to the crux
        // HasProperty, which handles them and continues through the chain.
        if matches!(
            obj.kind,
            crux::object::ObjectKind::Proxy(_)
                | crux::object::ObjectKind::IntegerIndexed(_)
                | crux::object::ObjectKind::Host(_)
        ) {
            return obj.has_property_key(key);
        }
        crate::module::ensure_deferred_namespace_evaluation_key(agent, obj, key)?;
        // A function's pending `prototype` is an own property (`'prototype'
        // in f` is true from the moment the function exists).
        crate::function::maybe_materialize_deferred_own(agent, obj, key)?;
        if obj.has_own_property_key(key)? {
            return Ok(true);
        }
        match obj.get_prototype_of()? {
            Some(proto) => prototype = Some(proto),
            None => return Ok(false),
        }
    }
}

/// EnsureDeferredNamespaceEvaluation / GetModuleExportsList (import-defer):
/// accessing a deferred namespace's exports evaluates the module
/// synchronously — unless it is already evaluated, or is not ready for
/// synchronous execution (mid-evaluation, top-level await, or an async
/// dependency), in which case a TypeError is thrown.
pub fn ensure_deferred_namespace_evaluation(
    agent: &mut Agent,
    obj: &JsObject,
) -> Result<(), JsError> {
    let Some(module) = deferred_namespace_module(agent, obj) else {
        return Ok(());
    };
    // EvaluateSync (import-defer): a module whose evaluation already rejected
    // throws the recorded error on every export access — an errored module is
    // evaluated for the purposes of this check.
    let recorded = (*module.evaluation_error.borrow()).or_else(|| {
        module
            .cycle_root
            .borrow()
            .as_ref()
            .and_then(|root| *root.evaluation_error.borrow())
    });
    if let Some(error) = recorded {
        return Err(
            JsError::new(ErrorKind::TypeError, "module evaluation failed".into()).with_value(error),
        );
    }
    let status = *module.status.borrow();
    match status {
        ModuleStatus::Evaluated => Ok(()),
        ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync => Err(JsError::new(
            ErrorKind::TypeError,
            "module is not ready for synchronous evaluation".into(),
        )),
        _ => {
            // ReadyForSyncExecution: a top-level-await module, or one with an
            // async transitive dependency, cannot be evaluated synchronously.
            if module_has_tla(agent, &module)?
                || !module_sync_ready(agent, &module, &mut Vec::new())?
            {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "module is not ready for synchronous evaluation".into(),
                ));
            }
            // EvaluateSync: the DFS evaluation completes synchronously for a
            // sync module; a rejecting evaluation throws its result.
            module_evaluation(agent, &module)?;
            let recorded = (*module.evaluation_error.borrow()).or_else(|| {
                module
                    .cycle_root
                    .borrow()
                    .as_ref()
                    .and_then(|root| *root.evaluation_error.borrow())
            });
            if let Some(error) = recorded {
                return Err(
                    JsError::new(ErrorKind::TypeError, "module evaluation failed".into())
                        .with_value(error),
                );
            }
            Ok(())
        }
    }
}

/// ReadyForSyncExecution (import-defer): the module and its (transitive)
/// dependencies are all either evaluated or synchronously evaluable.
fn module_sync_ready(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    seen: &mut Vec<Handle<SourceTextModule>>,
) -> Result<bool, JsError> {
    // GC-2 note: `seen` is a local heap buffer of module handles held across
    // the recursion that allocates; module records are reachable through
    // `loaded_modules`.
    if seen.iter().any(|m| Handle::ptr_eq(*m, *module)) {
        return Ok(true);
    }
    seen.push(*module);
    // ReadyForSyncExecution step 5: a fully-evaluated SCC is ready, even
    // when individual members' statuses are EVALUATED (spec
    // 16.2.1.5.2.1). A member of a cycle whose root is still evaluating is
    // not.
    if is_module_scc_evaluated(module) {
        return Ok(true);
    }
    let status = *module.status.borrow();
    match status {
        ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync => return Ok(false),
        _ => {}
    }
    if module_has_tla(agent, module)? {
        return Ok(false);
    }
    let requested = module.definition().requested_modules.clone();
    for request in &requested {
        let imported =
            host_resolve_imported_module(agent, &request.specifier, module.name.as_ref(), &[])?;
        if !module_sync_ready(agent, &imported, seen)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluate a synthetic module (v8::Module::Evaluate for a synthetic record):
/// run the host's steps, which set the exports, and answer the promise they
/// returned.
///
/// The steps run *synchronously* — V8 calls them from
/// `SyntheticModule::Evaluate` (`v8/src/objects/synthetic-module.cc:120`) and
/// stores what they answer as the module's [[TopLevelCapability]] — and the
/// graph never awaits that promise: a synthetic module has no [[HasTLA]], so it
/// is not an asynchronous dependency (GatherAsynchronousTransitiveDependencies)
/// and its exports are in place as soon as the steps return. A second
/// evaluation answers the same promise rather than running the steps again.
fn synthetic_module_evaluation(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
) -> Result<Value, JsError> {
    if let Some(answered) = *module.synthetic_result.borrow() {
        return Ok(answered);
    }
    if *module.status.borrow() == ModuleStatus::Unlinked {
        module_declaration_instantiation(agent, module)?;
    }
    let (evaluation_steps, context) = {
        let synthetic = module
            .synthetic
            .as_ref()
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not a synthetic module".into()))?;
        (synthetic.evaluation_steps, synthetic.context)
    };
    // A restored synthetic module has no steps to run: its context — and through
    // it the host callback the steps were — did not travel, so the bindings the
    // blob carried are the module's state and evaluating it again would be the
    // "looks working" this format refuses. The status is what the record says, so
    // only a module the writer captured *un*evaluated reaches here, and it is
    // refused rather than answered with bindings nothing will fill.
    let Some(context) = context else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "a restored synthetic module has no evaluation steps: it was captured in the state it is in".into(),
        ));
    };
    module.status.replace(ModuleStatus::Evaluating);
    let answered = match evaluation_steps(context, crate::api::Module::from_handle(*module)) {
        Ok(value) => value.into_value(),
        Err(error) => {
            // The steps failed: the module records the error and every later
            // evaluation answers the rejection, which is what V8 records
            // through `RecordError` and then answers an empty handle for.
            let value = crate::builtins::error::to_throwable(agent, &error)?;
            crux::heap::write_barrier(&**module, value);
            module.evaluation_error.replace(Some(value));
            module.status.replace(ModuleStatus::Evaluated);
            let rejection = rejected_promise(agent, module, value)?;
            *module.synthetic_result.borrow_mut() = Some(rejection);
            return Ok(rejection);
        }
    };
    module.status.replace(ModuleStatus::Evaluated);
    crux::heap::write_barrier(&**module, answered);
    *module.synthetic_result.borrow_mut() = Some(answered);
    Ok(answered)
}

/// A promise rejected with `value`, in the module's realm.
fn rejected_promise(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    value: Value,
) -> Result<Value, JsError> {
    let promise_ctor = module
        .realm
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor)?;
    // The promise is a Rust local while the reject call allocates its frame.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    crate::function::call(agent, &capability.reject, Value::Undefined, &[value])?;
    Ok(capability.promise)
}

/// [[HasTLA]] (spec 16.2.1.5.1): whether the module's top-level code contains
/// a top-level `await` (outside any function body).
pub(crate) fn module_has_tla(
    agent: &Agent,
    module: &Handle<SourceTextModule>,
) -> Result<bool, JsError> {
    let _ = agent;
    let stmts = module_statements(module);
    Ok(stmts.iter().any(stmt_has_top_level_await))
}

/// Whether any module the graph reaches from `root` awaits
/// (v8::Module::IsGraphAsync, `Module::IsGraphAsync` in
/// `v8/src/objects/module.cc:614`): `root` first, then every module its
/// requests reached once it was linked, until one has [[HasTLA]].
///
/// A request whose specifier nothing has registered is not walked: the link
/// table is what V8's walk over `requested_modules` reads too, and a module
/// that was never linked cannot be reached through it.
pub fn module_graph_has_tla(
    agent: &Agent,
    root: &Handle<SourceTextModule>,
) -> Result<bool, JsError> {
    let mut visited: Vec<Handle<SourceTextModule>> = vec![*root];
    let mut worklist: Vec<Handle<SourceTextModule>> = vec![*root];
    while let Some(module) = worklist.pop() {
        if module_has_tla(agent, &module)? {
            return Ok(true);
        }
        let mut reached = Vec::new();
        {
            let loaded = module.realm.loaded_modules.borrow();
            let definition = module.definition();
            for request in &definition.requested_modules {
                if let Some(reached_module) = loaded.get(&request.specifier) {
                    reached.push(*reached_module);
                }
            }
        }
        for reached in reached {
            if !visited
                .iter()
                .any(|visited| Handle::ptr_eq(*visited, reached))
            {
                visited.push(reached);
                worklist.push(reached);
            }
        }
    }
    Ok(false)
}

/// GetStalledTopLevelAwaitMessages (`SourceTextModule::
/// InnerGetStalledTopLevelAwaitModule`,
/// `v8/src/objects/source-text-module.cc:1630`): the modules in `root`'s graph
/// that are still being evaluated asynchronously with nothing left to wait
/// for — a top-level await that has not settled, and will not.
///
/// The walk follows `root` first, then the *evaluation*-phase requests that
/// were linked; V8 skips the others, because an `import source` or
/// `import defer` request is not evaluated by the graph it appears in. It
/// stops descending at a module it reports, and neither reports nor descends
/// into a synthetic module — a synthetic module's body is a host callback, so
/// it has no source graph.
///
/// `root` is marked visited here, where V8 leaves that to its caller, so a
/// cycle back into the root does not re-walk the graph.
pub fn stalled_top_level_await_modules(
    root: &Handle<SourceTextModule>,
) -> Vec<Handle<SourceTextModule>> {
    // V8 has the root's kind checked by an ApiCheck that aborts on a synthetic
    // module; a synthetic module has no graph to walk, so this answers nothing
    // instead of aborting.
    if root.synthetic.is_some() {
        return Vec::new();
    }
    let mut visited = vec![*root];
    let mut result = Vec::new();
    collect_stalled(&mut visited, &mut result, root);
    result
}

fn collect_stalled(
    visited: &mut Vec<Handle<SourceTextModule>>,
    result: &mut Vec<Handle<SourceTextModule>>,
    module: &Handle<SourceTextModule>,
) {
    // A module whose async evaluation has begun and which has no pending async
    // dependency left has run its body as far as it can: it is suspended on
    // its own top-level await. V8 asks the same question through its
    // async-evaluation ordinal, which is set while a module is async-evaluating
    // and cleared when it finishes.
    if *module.status.borrow() == ModuleStatus::EvaluatingAsync
        && *module.pending_async.borrow() == 0
    {
        result.push(*module);
        return;
    }
    let reached = {
        let loaded = module.realm.loaded_modules.borrow();
        let definition = module.definition();
        definition
            .requested_modules
            .iter()
            .filter(|request| request.phase == ImportPhase::Import)
            .filter_map(|request| loaded.get(&request.specifier).copied())
            .collect::<Vec<_>>()
    };
    for reached in reached {
        if reached.synthetic.is_some()
            || visited
                .iter()
                .any(|visited| Handle::ptr_eq(*visited, reached))
        {
            continue;
        }
        visited.push(reached);
        collect_stalled(visited, result, &reached);
    }
}

fn stmt_has_top_level_await(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => block.stmts.iter().any(stmt_has_top_level_await),
        StmtKind::Expr(expr) | StmtKind::Throw(expr) => expr_has_top_level_await(expr),
        StmtKind::Return(Some(expr)) => expr_has_top_level_await(expr),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_has_top_level_await(test)
                || stmt_has_top_level_await(consequent)
                || alternate.as_deref().is_some_and(stmt_has_top_level_await)
        }
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => decls
            .iter()
            .any(|decl| decl.init.as_ref().is_some_and(expr_has_top_level_await)),
        StmtKind::Labeled { body, .. } => stmt_has_top_level_await(body),
        StmtKind::While { test, body } => {
            expr_has_top_level_await(test) || stmt_has_top_level_await(body)
        }
        StmtKind::DoWhile { body, test } => {
            stmt_has_top_level_await(body) || expr_has_top_level_await(test)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            init.as_ref().is_some_and(for_init_has_top_level_await)
                || test.as_ref().is_some_and(expr_has_top_level_await)
                || update.as_ref().is_some_and(expr_has_top_level_await)
                || stmt_has_top_level_await(body)
        }
        StmtKind::ForIn {
            left, right, body, ..
        }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            for_binding_has_top_level_await(left)
                || expr_has_top_level_await(right)
                || stmt_has_top_level_await(body)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            block.stmts.iter().any(stmt_has_top_level_await)
                || handler
                    .as_ref()
                    .is_some_and(|h| h.body.stmts.iter().any(stmt_has_top_level_await))
                || finalizer
                    .as_ref()
                    .is_some_and(|f| f.stmts.iter().any(stmt_has_top_level_await))
        }
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            expr_has_top_level_await(discriminant)
                || cases.iter().any(|case| {
                    case.test.as_ref().is_some_and(expr_has_top_level_await)
                        || case.consequent.iter().any(stmt_has_top_level_await)
                })
        }
        StmtKind::With { object, body } => {
            expr_has_top_level_await(object) || stmt_has_top_level_await(body)
        }
        _ => false,
    }
}

fn for_init_has_top_level_await(init: &ForInit) -> bool {
    match init {
        ForInit::VarDecl { decls, .. } => decls
            .iter()
            .any(|decl| decl.init.as_ref().is_some_and(expr_has_top_level_await)),
        ForInit::Expr(expr) => expr_has_top_level_await(expr),
    }
}

fn for_binding_has_top_level_await(binding: &ForBinding) -> bool {
    match binding {
        ForBinding::Expr(expr) => expr_has_top_level_await(expr),
        ForBinding::VarDecl { init, pattern, .. } => {
            init.as_ref().is_some_and(expr_has_top_level_await)
                || pattern_element_has_await(pattern)
        }
    }
}

fn pattern_element_has_await(element: &BindingPattern) -> bool {
    match element {
        BindingPattern::Ident(_) => false,
        BindingPattern::Object(props) => props.iter().any(|prop| match prop {
            syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                matches!(key, PropertyName::Computed(e) if expr_has_top_level_await(e))
                    || element.init.as_ref().is_some_and(expr_has_top_level_await)
                    || pattern_element_has_await(&element.pattern)
            }
            syntax::ast::ObjectBindingProperty::Rest(element) => {
                element.init.as_ref().is_some_and(expr_has_top_level_await)
                    || pattern_element_has_await(&element.pattern)
            }
        }),
        BindingPattern::Array(elements) => elements.iter().any(|element| match element {
            syntax::ast::ArrayBindingElement::Element(element)
            | syntax::ast::ArrayBindingElement::Rest(element) => {
                element.init.as_ref().is_some_and(expr_has_top_level_await)
                    || pattern_element_has_await(&element.pattern)
            }
            syntax::ast::ArrayBindingElement::Hole => false,
        }),
    }
}

fn expr_has_top_level_await(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Await(_) => true,
        ExprKind::Function(_) | ExprKind::Arrow { .. } => false,
        ExprKind::Class(class) => class_has_top_level_await(class),
        ExprKind::Unary { operand, .. } => expr_has_top_level_await(operand),
        ExprKind::Update { target, .. } => expr_has_top_level_await(target),
        ExprKind::Binary { left, right, .. } => {
            expr_has_top_level_await(left) || expr_has_top_level_await(right)
        }
        ExprKind::Logical { left, right, .. } => {
            expr_has_top_level_await(left) || expr_has_top_level_await(right)
        }
        ExprKind::Assign { target, value, .. } => {
            expr_has_top_level_await(target) || expr_has_top_level_await(value)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_has_top_level_await(test)
                || expr_has_top_level_await(consequent)
                || expr_has_top_level_await(alternate)
        }
        ExprKind::PrivateIn { object, .. } => expr_has_top_level_await(object),
        ExprKind::Call(call) => {
            expr_has_top_level_await(&call.callee)
                || call.args.iter().any(|arg| match arg {
                    Argument::Expr(expr) => expr_has_top_level_await(expr),
                    Argument::Spread(expr) => expr_has_top_level_await(expr),
                })
        }
        ExprKind::New(new) => {
            expr_has_top_level_await(&new.callee)
                || new.args.iter().any(|arg| match arg {
                    Argument::Expr(expr) => expr_has_top_level_await(expr),
                    Argument::Spread(expr) => expr_has_top_level_await(expr),
                })
        }
        ExprKind::Member(member) => {
            expr_has_top_level_await(&member.object)
                || matches!(&member.property, MemberProperty::Computed(e) if expr_has_top_level_await(e))
        }
        ExprKind::TaggedTemplate { tag, quasi } => {
            expr_has_top_level_await(tag) || quasi.exprs.iter().any(expr_has_top_level_await)
        }
        ExprKind::Template(template) => template.exprs.iter().any(expr_has_top_level_await),
        ExprKind::Paren(inner) => expr_has_top_level_await(inner),
        ExprKind::Sequence(exprs) => exprs.iter().any(expr_has_top_level_await),
        ExprKind::Array(literal) => literal.elements.iter().any(|element| match element {
            ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => expr_has_top_level_await(expr),
            ArrayElement::Hole => false,
        }),
        ExprKind::Object(literal) => literal.props.iter().any(|prop| match prop {
            ObjectProperty::Init { key, value, .. } => {
                property_name_has_top_level_await(key) || expr_has_top_level_await(value)
            }
            ObjectProperty::Method { key, .. } => property_name_has_top_level_await(key),
            ObjectProperty::Get { key, body, .. } | ObjectProperty::Set { key, body, .. } => {
                property_name_has_top_level_await(key)
                    || body.stmts.iter().any(stmt_has_top_level_await)
            }
            ObjectProperty::Spread(expr) => expr_has_top_level_await(expr),
        }),
        ExprKind::ImportCall {
            specifier, options, ..
        } => {
            expr_has_top_level_await(specifier)
                || options.as_deref().is_some_and(expr_has_top_level_await)
        }
        ExprKind::MetaProperty { .. }
        | ExprKind::Ident(_)
        | ExprKind::This
        | ExprKind::Literal(_)
        | ExprKind::Yield { .. }
        | ExprKind::Super => false,
    }
}

fn property_name_has_top_level_await(key: &PropertyName) -> bool {
    match key {
        PropertyName::Computed(expr) => expr_has_top_level_await(expr),
        _ => false,
    }
}

fn class_has_top_level_await(class: &Class) -> bool {
    class
        .heritage
        .as_ref()
        .is_some_and(expr_has_top_level_await)
        || class.elements.iter().any(|element| {
            let name = match element {
                ClassElement::Method { name, .. }
                | ClassElement::Get { name, .. }
                | ClassElement::Set { name, .. }
                | ClassElement::Field { name, .. } => name,
                ClassElement::StaticBlock(_) => return false,
            };
            matches!(
                name,
                ClassElementName::Property(PropertyName::Computed(expr))
                    if expr_has_top_level_await(expr)
            )
        })
}

/// IsModuleSCCEvaluated (import-defer, spec 16.2.1.5.4.1): whether the
/// strongly connected component containing the module is fully evaluated — a
/// module whose cycle root is still evaluating is not, even when its own
/// status is EVALUATED.
fn is_module_scc_evaluated(module: &Handle<SourceTextModule>) -> bool {
    if let Some(root) = *module.cycle_root.borrow() {
        return *root.status.borrow() == ModuleStatus::Evaluated;
    }
    *module.status.borrow() == ModuleStatus::Evaluated
}

/// GatherAsynchronousTransitiveDependencies (import-defer): the modules a
/// deferred request still forces to evaluate — the transitive closure of its
/// top-level-await modules (spec 16.2.1.5.3.1 step 12).
fn gather_async_transitive_dependencies(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    seen: &mut Vec<Handle<SourceTextModule>>,
) -> Result<Vec<Handle<SourceTextModule>>, JsError> {
    // GC-2 note: `seen`/`result` are local heap buffers of module handles
    // held across the recursion that allocates; module records are reachable
    // through `loaded_modules`.
    let mut result = Vec::new();
    if seen.iter().any(|m| Handle::ptr_eq(*m, *module)) {
        return Ok(result);
    }
    seen.push(*module);
    // spec step 6: an evaluating module — or one whose SCC is already fully
    // evaluated — contributes nothing. A member of a cycle whose root is
    // still evaluating is NOT SCC-evaluated: the walk continues into it so
    // the root's top-level await is gathered.
    if *module.status.borrow() == ModuleStatus::Evaluating {
        return Ok(result);
    }
    if is_module_scc_evaluated(module) {
        return Ok(result);
    }
    if module_has_tla(agent, module)? {
        result.push(*module);
        return Ok(result);
    }
    let requested = module.definition().requested_modules.clone();
    for request in &requested {
        let imported =
            host_resolve_imported_module(agent, &request.specifier, module.name.as_ref(), &[])?;
        let additional = gather_async_transitive_dependencies(agent, &imported, seen)?;
        for m in additional {
            if !result.iter().any(|existing| Handle::ptr_eq(*existing, m)) {
                result.push(m);
            }
        }
    }
    Ok(result)
}

/// GetExportedNames (spec 16.2.1.7.1.1): the module's export names, including
/// those re-exported through `export *`. A module already on `stack` is a
/// star-export cycle; its own names were collected by the enclosing frame, so
/// it contributes nothing further.
fn collect_exported_names(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    stack: &mut Vec<Handle<SourceTextModule>>,
    out: &mut Vec<JsString>,
) -> Result<(), JsError> {
    // GC-2 note: `stack`/`out` are local heap buffers held across the
    // recursion; module records are reachable through `loaded_modules`.
    if stack.iter().any(|m| Handle::ptr_eq(*m, *module)) {
        return Ok(());
    }
    stack.push(*module);
    let definition = module.definition();
    for export in &definition.local_export_entries {
        if let Ok(name) = export_name_string(export.export_name.as_ref())
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    for export in &definition.indirect_export_entries {
        if let Ok(name) = export_name_string(export.export_name.as_ref())
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    for export in &definition.star_export_entries {
        let specifier = export.module_request.as_ref().ok_or_else(|| {
            JsError::new(ErrorKind::TypeError, "star export has no module".into())
        })?;
        let imported = host_resolve_imported_module(agent, specifier, module.name.as_ref(), &[])?;
        collect_exported_names(agent, &imported, stack, out)?;
    }
    drop(definition);
    stack.pop();
    Ok(())
}

/// A resolved export binding (spec 16.2.1.7.2.2 ResolveExport).
enum ResolvedBinding {
    /// The binding lives in `module`'s environment under `local_name`.
    Local(Handle<SourceTextModule>, JsString),
    /// The binding is the module namespace object of `module`.
    Namespace(Handle<SourceTextModule>),
    /// The binding is the deferred namespace object of `module` (a
    /// re-exported deferred namespace import, import-defer).
    DeferredNamespace(Handle<SourceTextModule>),
    /// The binding is the ModuleSource object of `module` (a re-exported
    /// source-phase import, spec ResolveExport step: [[BindingName]] is
    /// ~source~).
    Source(Handle<SourceTextModule>),
}

/// The sentinel import name of a reclassified source-phase re-export: an
/// atom that cannot collide with a real identifier (the spec's ~source~
/// marker).
fn source_marker() -> Arc<[u16]> {
    static MARKER: std::sync::OnceLock<Arc<[u16]>> = std::sync::OnceLock::new();
    MARKER
        .get_or_init(|| Arc::from("\u{1}source".encode_utf16().collect::<Vec<u16>>()))
        .clone()
}

/// The sentinel import name of a reclassified deferred-namespace re-export
/// (`import defer * as ns from …; export { ns }`): resolves to the module's
/// deferred namespace object (import-defer).
fn defer_marker() -> Arc<[u16]> {
    static MARKER: std::sync::OnceLock<Arc<[u16]>> = std::sync::OnceLock::new();
    MARKER
        .get_or_init(|| Arc::from("\u{1}defer".encode_utf16().collect::<Vec<u16>>()))
        .clone()
}

/// ResolveExport (spec 16.2.1.7.2.2): find the defining module and local
/// binding of an export name, following local, indirect, and star exports.
/// `None` means the name is not exported or is ambiguous (both read as
/// *undefined* through the namespace).
fn resolve_export(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    name: &JsString,
    resolve_set: &mut Vec<(Handle<SourceTextModule>, JsString)>,
) -> Result<Option<ResolvedBinding>, JsError> {
    // GC-2 note: `resolve_set` is a local heap buffer of module handles held
    // across the recursion; module records are reachable through
    // `loaded_modules`.
    if resolve_set
        .iter()
        .any(|(m, n)| Handle::ptr_eq(*m, *module) && n == name)
    {
        return Ok(None);
    }
    resolve_set.push((*module, name.clone()));
    // A synthetic module's exports are its host's declaration, and each is a
    // binding in the module's own environment — what it has no export entries
    // for, and all it has (spec 16.2.1.5.2 `ResolveExport`: the module itself,
    // bound to the name).
    if let Some(synthetic) = &module.synthetic {
        return Ok(synthetic
            .export_names
            .iter()
            .any(|declared| declared == name)
            .then(|| ResolvedBinding::Local(*module, name.clone())));
    }
    let definition = module.definition();
    for export in &definition.local_export_entries {
        if export_name_string(export.export_name.as_ref())
            .ok()
            .as_ref()
            == Some(name)
        {
            if let Some(local) = export.local_name {
                return Ok(Some(ResolvedBinding::Local(*module, crux::lookup(local))));
            }
            // `export * as ns from ...`: the binding is a namespace.
            let specifier = export.module_request.as_ref().ok_or_else(|| {
                JsError::new(ErrorKind::TypeError, "local export has no module".into())
            })?;
            let imported =
                host_resolve_imported_module(agent, specifier, module.name.as_ref(), &[])?;
            return Ok(Some(ResolvedBinding::Namespace(imported)));
        }
    }
    for export in &definition.indirect_export_entries {
        if export_name_string(export.export_name.as_ref())
            .ok()
            .as_ref()
            == Some(name)
        {
            let specifier = export.module_request.as_ref().ok_or_else(|| {
                JsError::new(ErrorKind::TypeError, "indirect export has no module".into())
            })?;
            let imported =
                host_resolve_imported_module(agent, specifier, module.name.as_ref(), &[])?;
            // An `import * as ns; export { ns }` re-export has no import name:
            // the binding is the imported module's namespace itself (spec
            // 16.2.1.7.1 step 10.1.ii.2.b).
            let Some(import_name) = export.import_name.as_ref() else {
                return Ok(Some(ResolvedBinding::Namespace(imported)));
            };
            let import_name = export_name_string(Some(import_name))?;
            // A reclassified source-phase re-export (`import source x from …;
            // export { x }`) resolves to the imported module's ModuleSource
            // object (spec ResolveExport step: [[ImportName]] is ~source~).
            if import_name.as_slice() == &source_marker()[..] {
                return Ok(Some(ResolvedBinding::Source(imported)));
            }
            // A reclassified deferred-namespace re-export resolves to the
            // module's deferred namespace object.
            if import_name.as_slice() == &defer_marker()[..] {
                return Ok(Some(ResolvedBinding::DeferredNamespace(imported)));
            }
            return resolve_export(agent, &imported, &import_name, resolve_set);
        }
    }
    // A `default` export cannot come from `export *`.
    if name == &JsString::from_utf8("default") {
        return Ok(None);
    }
    let mut star_resolution: Option<ResolvedBinding> = None;
    for export in &definition.star_export_entries {
        let specifier = export.module_request.as_ref().ok_or_else(|| {
            JsError::new(ErrorKind::TypeError, "star export has no module".into())
        })?;
        let imported = host_resolve_imported_module(agent, specifier, module.name.as_ref(), &[])?;
        let Some(resolution) = resolve_export(agent, &imported, name, resolve_set)? else {
            continue;
        };
        match &star_resolution {
            None => star_resolution = Some(resolution),
            Some(previous) => {
                // Ambiguous unless both resolve to the same binding.
                let same = match (previous, &resolution) {
                    (ResolvedBinding::Local(pm, pn), ResolvedBinding::Local(m, n)) => {
                        Handle::ptr_eq(*pm, *m) && pn == n
                    }
                    (ResolvedBinding::Namespace(pm), ResolvedBinding::Namespace(m)) => {
                        Handle::ptr_eq(*pm, *m)
                    }
                    (
                        ResolvedBinding::DeferredNamespace(pm),
                        ResolvedBinding::DeferredNamespace(m),
                    ) => Handle::ptr_eq(*pm, *m),
                    (ResolvedBinding::Source(pm), ResolvedBinding::Source(m)) => {
                        Handle::ptr_eq(*pm, *m)
                    }
                    _ => false,
                };
                if !same {
                    return Ok(None);
                }
            }
        }
    }
    Ok(star_resolution)
}

/// A resolved export binding in the terms an embedder's ResolveExport asks for.
/// `NotFound` covers a name that is not exported *or* is ambiguous — the engine
/// reads both as *undefined* through a namespace, so it does not tell them
/// apart. A deferred-namespace or source-phase re-export is reported as the
/// namespace of its module, which is the closest of the embedder's binding
/// kinds.
pub enum ResolvedExport {
    /// The binding lives in the module's environment under this local name.
    BindingName(Handle<SourceTextModule>, JsString),
    /// The binding is the module's namespace object.
    Namespace(Handle<SourceTextModule>),
    NotFound,
}

/// ResolveExport for an embedder: the defining module and local binding of an
/// export name, or that there is none. A host module loader uses this to answer
/// its own `resolve_export` hook.
pub fn resolve_export_for_host(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    name: &JsString,
) -> Result<ResolvedExport, JsError> {
    let mut resolve_set = Vec::new();
    Ok(
        match resolve_export(agent, module, name, &mut resolve_set)? {
            Some(ResolvedBinding::Local(target, local)) => {
                ResolvedExport::BindingName(target, local)
            }
            Some(ResolvedBinding::Namespace(target))
            | Some(ResolvedBinding::DeferredNamespace(target))
            | Some(ResolvedBinding::Source(target)) => ResolvedExport::Namespace(target),
            None => ResolvedExport::NotFound,
        },
    )
}

/// The normalized target of an export resolution, compared across a staged
/// update. Module identities are normalized to the handle that will remain
/// the module's identity after commit (an updated staged record maps to its
/// old handle; a brand-new staged record keeps its own).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExportTarget {
    Local(usize, JsString),
    Namespace(usize),
    DeferredNamespace(usize),
    Source(usize),
}

impl ExportTarget {
    fn from_binding(
        binding: Option<ResolvedBinding>,
        aliases: &HashMap<usize, Handle<SourceTextModule>>,
    ) -> Option<Self> {
        let identity = |module: Handle<SourceTextModule>| -> usize {
            let address = module.as_any().addr();
            aliases
                .get(&address)
                .map_or(address, |old| old.as_any().addr())
        };
        match binding {
            Some(ResolvedBinding::Local(module, name)) => Some(Self::Local(identity(module), name)),
            Some(ResolvedBinding::Namespace(module)) => Some(Self::Namespace(identity(module))),
            Some(ResolvedBinding::DeferredNamespace(module)) => {
                Some(Self::DeferredNamespace(identity(module)))
            }
            Some(ResolvedBinding::Source(module)) => Some(Self::Source(identity(module))),
            None => None,
        }
    }
}

type ExportInterface = BTreeMap<Vec<u16>, (JsString, Option<ExportTarget>)>;

fn module_export_interface(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    aliases: &HashMap<usize, Handle<SourceTextModule>>,
) -> Result<ExportInterface, JsError> {
    let mut names = Vec::new();
    let mut stack = Vec::new();
    collect_exported_names(agent, module, &mut stack, &mut names)?;
    names.sort_by(|left, right| left.as_slice().cmp(right.as_slice()));
    names.dedup();
    let mut interface = ExportInterface::new();
    for name in names {
        let mut resolve_set = Vec::new();
        let binding = resolve_export(agent, module, &name, &mut resolve_set)?;
        interface.insert(
            name.as_slice().to_vec(),
            (name, ExportTarget::from_binding(binding, aliases)),
        );
    }
    Ok(interface)
}

fn compare_export_interfaces(old: &ExportInterface, new: &ExportInterface) -> Result<(), String> {
    for (key, (_, new_target)) in new {
        let name = String::from_utf16_lossy(key);
        match old.get(key) {
            None => return Err(format!("export `{name}` was added")),
            Some((_, old_target)) if old_target != new_target => {
                return Err(format!("export `{name}` resolves to a different binding"));
            }
            Some(_) => {}
        }
    }
    for key in old.keys() {
        if !new.contains_key(key) {
            let name = String::from_utf16_lossy(key);
            return Err(format!("export `{name}` was removed"));
        }
    }
    Ok(())
}

struct ReplacePair {
    key: JsString,
    specifier: String,
    old: Handle<SourceTextModule>,
    staged: Handle<SourceTextModule>,
    old_interface: ExportInterface,
}

fn replace_js_error(specifier: &str, error: JsError) -> crate::embed::ModuleReplaceError {
    crate::embed::ModuleReplaceError::Js {
        specifier: specifier.to_owned(),
        error,
    }
}

fn is_staged(staging: &ModuleStaging, module: &Handle<SourceTextModule>) -> bool {
    staging
        .modules
        .values()
        .any(|staged| Handle::ptr_eq(*staged, *module))
}

fn commit_handle(
    module: Handle<SourceTextModule>,
    aliases: &HashMap<usize, Handle<SourceTextModule>>,
) -> Handle<SourceTextModule> {
    aliases
        .get(&module.as_any().addr())
        .copied()
        .unwrap_or(module)
}

fn value_object_id(value: Value) -> Option<u64> {
    value.as_object().map(|object| object.id())
}

/// Restore the value-object maps that staging temporarily pointed at a staged
/// record for an updated module, and adopt a staged namespace/import meta when
/// the old record had none (only on commit).
fn settle_updated_value_maps(agent: &Agent, pair: &ReplacePair, commit: bool) {
    let old = pair.old;
    let staged = pair.staged;
    let old_namespace = *old.namespace.borrow();
    if let Some(value) = old_namespace {
        if let Some(id) = value_object_id(value) {
            agent.roots.module_namespaces.borrow_mut().insert(id, old);
        }
    } else if commit {
        let staged_namespace = *staged.namespace.borrow();
        if let Some(value) = staged_namespace {
            crux::heap::write_barrier(&*old, value);
            old.namespace.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent.roots.module_namespaces.borrow_mut().insert(id, old);
            }
        }
    }
    let old_deferred = *old.deferred_namespace.borrow();
    if let Some(value) = old_deferred {
        if let Some(id) = value_object_id(value) {
            agent.roots.deferred_namespaces.borrow_mut().insert(id, old);
        }
    } else if commit {
        let staged_deferred = *staged.deferred_namespace.borrow();
        if let Some(value) = staged_deferred {
            crux::heap::write_barrier(&*old, value);
            old.deferred_namespace.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent.roots.deferred_namespaces.borrow_mut().insert(id, old);
            }
        }
    }
    let old_source = *old.module_source.borrow();
    if let Some(value) = old_source {
        if let Some(id) = value_object_id(value) {
            agent.roots.module_sources.borrow_mut().insert(id, old);
        }
    } else if commit {
        let staged_source = *staged.module_source.borrow();
        if let Some(value) = staged_source {
            crux::heap::write_barrier(&*old, value);
            old.module_source.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent.roots.module_sources.borrow_mut().insert(id, old);
            }
        }
    }
    if commit && old.import_meta.borrow().is_none() {
        let staged_meta = *staged.import_meta.borrow();
        if let Some(value) = staged_meta {
            crux::heap::write_barrier(&*old, value);
            old.import_meta.replace(Some(value));
        }
    }
}

fn remove_staged_value_map_entries(agent: &Agent, staged: &HashSet<usize>) {
    agent
        .roots
        .module_namespaces
        .borrow_mut()
        .retain(|_, module| !staged.contains(&module.as_any().addr()));
    agent
        .roots
        .deferred_namespaces
        .borrow_mut()
        .retain(|_, module| !staged.contains(&module.as_any().addr()));
    agent
        .roots
        .module_sources
        .borrow_mut()
        .retain(|_, module| !staged.contains(&module.as_any().addr()));
}

fn staged_entries(staging: &ModuleStaging) -> Vec<(JsString, Handle<SourceTextModule>)> {
    let mut entries: Vec<(JsString, Handle<SourceTextModule>)> = staging
        .modules
        .iter()
        .map(|(key, module)| (key.clone(), *module))
        .collect();
    entries.sort_by(|left, right| left.0.as_slice().cmp(right.0.as_slice()));
    entries
}

/// Replace a batch of loaded JavaScript modules in place for development hot
/// replacement. See [`Context::replace_modules`](crate::embed::Context::replace_modules)
/// for the host-facing contract.
#[allow(clippy::mutable_key_type)]
pub(crate) fn replace_modules(
    agent: &mut Agent,
    updates: &[crate::embed::ModuleUpdate],
) -> Result<(), crate::embed::ModuleReplaceError> {
    use crate::embed::ModuleReplaceError;
    if updates.is_empty() {
        return Ok(());
    }
    let realm = agent.current_realm().map_err(|error| {
        replace_js_error(
            updates
                .first()
                .map_or("", |update| update.specifier.as_str()),
            error,
        )
    })?;
    let mut seen_keys: Vec<JsString> = Vec::with_capacity(updates.len());
    let mut pairs: Vec<ReplacePair> = Vec::with_capacity(updates.len());
    for update in updates {
        let key = JsString::from_utf8(&update.specifier);
        if seen_keys.contains(&key) {
            return Err(replace_js_error(
                &update.specifier,
                JsError::new(
                    ErrorKind::TypeError,
                    format!("duplicate module update for `{}`", update.specifier),
                ),
            ));
        }
        seen_keys.push(key.clone());
        let old = {
            let loaded = realm.loaded_modules.borrow();
            loaded.get(&key).copied()
        };
        let Some(old) = old else {
            return Err(ModuleReplaceError::UnknownModule {
                specifier: update.specifier.clone(),
            });
        };
        if old.synthetic.is_some() || old.kind != ModuleKind::Js {
            return Err(ModuleReplaceError::UnsupportedModule {
                specifier: update.specifier.clone(),
                reason: "only evaluated JavaScript source text modules can be replaced".into(),
            });
        }
        let unsupported = |reason: &str| ModuleReplaceError::UnsupportedModule {
            specifier: update.specifier.clone(),
            reason: reason.into(),
        };
        if old.evaluation_error.borrow().is_some() {
            return Err(unsupported("module has an evaluation error"));
        }
        match *old.status.borrow() {
            ModuleStatus::Evaluated => {}
            ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync => {
                return Err(unsupported("module is currently evaluating"));
            }
            ModuleStatus::Unlinked | ModuleStatus::Linking | ModuleStatus::Linked => {
                return Err(unsupported("module is not evaluated"));
            }
        }
        if agent
            .roots
            .module_eval_stack
            .borrow()
            .iter()
            .any(|module| Handle::ptr_eq(*module, old))
        {
            return Err(unsupported("module is currently evaluating"));
        }
        if let Some(root) = *old.cycle_root.borrow()
            && (*root.status.borrow() != ModuleStatus::Evaluated
                || root.evaluation_error.borrow().is_some())
        {
            return Err(unsupported("module is part of an active cycle"));
        }
        if *old.pending_async.borrow() != 0 {
            return Err(unsupported("module has pending asynchronous dependencies"));
        }
        if module_has_tla(agent, &old)
            .map_err(|error| replace_js_error(&update.specifier, error))?
        {
            return Err(unsupported("module uses top-level await"));
        }
        let old_interface = module_export_interface(agent, &old, &HashMap::new())
            .map_err(|error| replace_js_error(&update.specifier, error))?;
        let name = old.name.clone();
        let jsx = old.jsx.clone();
        let source = JsString::from_utf8(&update.source);
        let staged = parse_module_of_kind(
            agent,
            &key,
            name.as_ref(),
            &source,
            ModuleKind::Js,
            jsx.as_ref(),
        )
        .map_err(|error| replace_js_error(&update.specifier, error))?;
        if module_has_tla(agent, &staged)
            .map_err(|error| replace_js_error(&update.specifier, error))?
        {
            return Err(unsupported("module uses top-level await"));
        }
        pairs.push(ReplacePair {
            key,
            specifier: update.specifier.clone(),
            old,
            staged,
            old_interface,
        });
    }

    let mut roots = crux::heap::RootScope::new();
    for pair in &pairs {
        roots.root_box(pair.old);
        roots.root_box(pair.staged);
    }
    {
        let mut staging = agent.roots.module_staging.borrow_mut();
        let modules = pairs
            .iter()
            .map(|pair| (pair.key.clone(), pair.staged))
            .collect();
        *staging = Some(ModuleStaging { modules });
    }

    // Point the cached namespace/deferred-namespace/source objects of updated
    // modules at their staged records while staging runs, so staged code that
    // reads through a namespace import sees staged values. The old values are
    // restored (or adopted by the old record) after the batch settles.
    for pair in &pairs {
        let old = pair.old;
        let staged = pair.staged;
        if let Some(value) = *old.namespace.borrow() {
            crux::heap::write_barrier(&*staged, value);
            staged.namespace.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent
                    .roots
                    .module_namespaces
                    .borrow_mut()
                    .insert(id, staged);
            }
        }
        if let Some(value) = *old.deferred_namespace.borrow() {
            crux::heap::write_barrier(&*staged, value);
            staged.deferred_namespace.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent
                    .roots
                    .deferred_namespaces
                    .borrow_mut()
                    .insert(id, staged);
            }
        }
        if let Some(value) = *old.module_source.borrow() {
            crux::heap::write_barrier(&*staged, value);
            staged.module_source.replace(Some(value));
            if let Some(id) = value_object_id(value) {
                agent.roots.module_sources.borrow_mut().insert(id, staged);
            }
        }
        if let Some(value) = *old.import_meta.borrow() {
            crux::heap::write_barrier(&*staged, value);
            staged.import_meta.replace(Some(value));
        }
    }

    let aliases: HashMap<usize, Handle<SourceTextModule>> = pairs
        .iter()
        .map(|pair| (pair.staged.as_any().addr(), pair.old))
        .collect();

    let run = (|| -> Result<(), ModuleReplaceError> {
        // Link every staged module (including modules the staged graph newly
        // imports and resolved from the registered source table while linking).
        let mut queue = staged_entries(agent.roots.module_staging.borrow().as_ref().ok_or_else(
            || replace_js_error("", JsError::new(ErrorKind::TypeError, "no staging".into())),
        )?);
        let mut cursor = 0;
        while cursor < queue.len() {
            let (key, module) = queue[cursor].clone();
            cursor += 1;
            module_declaration_instantiation(agent, &module)
                .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?;
            let snapshot = {
                let mut current = Vec::new();
                if let Some(staging) = agent.roots.module_staging.borrow().as_ref() {
                    current = staged_entries(staging);
                }
                current
            };
            for (key, staged) in snapshot {
                if !queue
                    .iter()
                    .any(|(_, queued)| Handle::ptr_eq(*queued, staged))
                {
                    queue.push((key, staged));
                }
            }
        }

        // The export interface of every updated module must be unchanged.
        for pair in &pairs {
            let new_interface = module_export_interface(agent, &pair.staged, &aliases)
                .map_err(|error| replace_js_error(&pair.specifier, error))?;
            if let Err(reason) = compare_export_interfaces(&pair.old_interface, &new_interface) {
                return Err(ModuleReplaceError::IncompatibleExports {
                    specifier: pair.specifier.clone(),
                    reason,
                });
            }
        }

        // Every staged module must be synchronously evaluable, and no unchanged
        // dependency may be mid-evaluation or awaiting a top-level await.
        for (key, module) in &queue {
            if module.synthetic.is_some() {
                return Err(ModuleReplaceError::UnsupportedModule {
                    specifier: key.to_string_lossy(),
                    reason: "synthetic modules cannot be replaced".into(),
                });
            }
            if module_has_tla(agent, module)
                .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?
            {
                return Err(ModuleReplaceError::UnsupportedModule {
                    specifier: key.to_string_lossy(),
                    reason: "module uses top-level await".into(),
                });
            }
            let requested = module.definition().requested_modules.clone();
            for request in &requested {
                let imported = host_resolve_imported_module(
                    agent,
                    &request.specifier,
                    module.name.as_ref(),
                    &request.attributes,
                )
                .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?;
                let staged = agent
                    .roots
                    .module_staging
                    .borrow()
                    .as_ref()
                    .is_some_and(|staging| is_staged(staging, &imported));
                if !staged {
                    let evaluating = matches!(
                        *imported.status.borrow(),
                        ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync
                    ) || agent
                        .roots
                        .module_eval_stack
                        .borrow()
                        .iter()
                        .any(|module| Handle::ptr_eq(*module, imported));
                    if evaluating {
                        return Err(ModuleReplaceError::UnsupportedModule {
                            specifier: key.to_string_lossy(),
                            reason: "an imported module is currently evaluating".into(),
                        });
                    }
                }
            }
        }

        // Evaluate the staged graph synchronously. `module_evaluation`
        // recursively evaluates staged dependencies first, so this follows the
        // staged dependency graph.
        for (key, module) in &queue {
            let status = *module.status.borrow();
            match status {
                ModuleStatus::Evaluated => {}
                ModuleStatus::Linked => {
                    module_evaluation(agent, module)
                        .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?;
                }
                ModuleStatus::Unlinked => {
                    module_declaration_instantiation(agent, module)
                        .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?;
                    module_evaluation(agent, module)
                        .map_err(|error| replace_js_error(&key.to_string_lossy(), error))?;
                }
                ModuleStatus::Linking
                | ModuleStatus::Evaluating
                | ModuleStatus::EvaluatingAsync => {
                    return Err(ModuleReplaceError::UnsupportedModule {
                        specifier: key.to_string_lossy(),
                        reason: "module did not evaluate synchronously".into(),
                    });
                }
            }
            if let Some(error) = *module.evaluation_error.borrow() {
                return Err(ModuleReplaceError::Js {
                    specifier: key.to_string_lossy(),
                    error: crate::flow::uncaught_error(error),
                });
            }
            if *module.status.borrow() != ModuleStatus::Evaluated {
                return Err(ModuleReplaceError::UnsupportedModule {
                    specifier: key.to_string_lossy(),
                    reason: "module did not evaluate synchronously".into(),
                });
            }
        }
        Ok(())
    })();

    let staging = agent
        .roots
        .module_staging
        .borrow_mut()
        .take()
        .unwrap_or_default();
    let all_staged = staged_entries(&staging);
    for (_, module) in &all_staged {
        roots.root_box(*module);
    }
    let staged_addresses: HashSet<usize> = all_staged
        .iter()
        .map(|(_, module)| module.as_any().addr())
        .collect();

    if let Err(error) = run {
        for pair in &pairs {
            settle_updated_value_maps(agent, pair, false);
        }
        remove_staged_value_map_entries(agent, &staged_addresses);
        return Err(error);
    }

    let mut env_replacements: HashMap<usize, EnvRef> = HashMap::new();
    let mut new_environments: Vec<EnvRef> = Vec::with_capacity(pairs.len());
    for pair in &pairs {
        let prepared = (|| {
            let old_env = (*pair.old.environment.borrow()).ok_or_else(|| {
                replace_js_error(
                    &pair.specifier,
                    JsError::new(ErrorKind::TypeError, "module is not linked".into()),
                )
            })?;
            let new_env = (*pair.staged.environment.borrow()).ok_or_else(|| {
                replace_js_error(
                    &pair.specifier,
                    JsError::new(ErrorKind::TypeError, "staged module is not linked".into()),
                )
            })?;
            Ok((old_env, new_env))
        })();
        let (old_env, new_env) = match prepared {
            Ok(environments) => environments,
            Err(error) => {
                for pair in &pairs {
                    settle_updated_value_maps(agent, pair, false);
                }
                remove_staged_value_map_entries(agent, &staged_addresses);
                return Err(error);
            }
        };
        env_replacements.insert(old_env.as_any().addr(), new_env);
        new_environments.push(new_env);
    }

    for pair in &pairs {
        settle_updated_value_maps(agent, pair, true);
    }

    let updated_keys: Vec<JsString> = pairs.iter().map(|pair| pair.key.clone()).collect();
    let mut new_entries: Vec<(JsString, Handle<SourceTextModule>)> = Vec::new();
    let mut new_handles: Vec<Handle<SourceTextModule>> = Vec::new();
    for (key, module) in &all_staged {
        if updated_keys.contains(key) {
            continue;
        }
        new_entries.push((key.clone(), *module));
        if !new_handles
            .iter()
            .any(|existing| Handle::ptr_eq(*existing, *module))
        {
            new_handles.push(*module);
        }
    }

    // Retarget existing importers' indirect bindings from each updated module's
    // old environment to its staged environment.
    let mut environments: Vec<EnvRef> = Vec::new();
    let mut seen_environments: Vec<usize> = Vec::new();
    {
        let loaded = realm.loaded_modules.borrow();
        for module in loaded.values() {
            if let Some(environment) = *module.environment.borrow() {
                let address = environment.as_any().addr();
                if !seen_environments.contains(&address) {
                    seen_environments.push(address);
                    environments.push(environment);
                }
            }
        }
    }
    for (_, module) in &all_staged {
        if let Some(environment) = *module.environment.borrow() {
            let address = environment.as_any().addr();
            if !seen_environments.contains(&address) {
                seen_environments.push(address);
                environments.push(environment);
            }
        }
    }
    let mut touched_environments: Vec<EnvRef> = Vec::new();
    for environment in &environments {
        if let EnvRecord::Module(module_env) = &**environment
            && module_env
                .declarative
                .retarget_import_bindings(&env_replacements)
                > 0
        {
            touched_environments.push(*environment);
        }
    }
    for environment in touched_environments {
        crux::heap::write_barrier_box(&*environment);
    }

    // Swap each updated module's definition, environment and evaluation state
    // onto its live record, preserving the cached namespace/import.meta and
    // module identity.
    for (pair, new_env) in pairs.iter().zip(new_environments) {
        pair.old.environment.replace(Some(new_env));
        std::mem::swap(
            &mut *pair.old.definition.borrow_mut(),
            &mut *pair.staged.definition.borrow_mut(),
        );
        let status = *pair.staged.status.borrow();
        pair.old.status.replace(status);
        let capability = pair.staged.top_level_capability.replace(None);
        pair.old.top_level_capability.replace(capability);
        let error = pair.staged.evaluation_error.replace(None);
        pair.old.evaluation_error.replace(error);
        let stalled = pair.staged.stalled_await.replace(None);
        pair.old.stalled_await.replace(stalled);
        let pending = *pair.staged.pending_async.borrow();
        *pair.old.pending_async.borrow_mut() = pending;
        pair.old.async_parents.borrow_mut().clear();
        let staged_root = *pair.staged.cycle_root.borrow();
        let translated_root = staged_root.map(|root| commit_handle(root, &aliases));
        pair.old.cycle_root.replace(translated_root);
        pair.old.synthetic_result.replace(None);
        crux::heap::write_barrier_box(&*pair.old);
    }
    for module in &new_handles {
        let staged_root = *module.cycle_root.borrow();
        if let Some(root) = staged_root {
            let translated_root = commit_handle(root, &aliases);
            module.cycle_root.replace(Some(translated_root));
            crux::heap::write_barrier_box(&**module);
        }
    }
    for (key, module) in &new_entries {
        crux::heap::write_barrier_handle(&*realm, *module);
        realm
            .loaded_modules
            .borrow_mut()
            .insert(key.clone(), *module);
    }
    Ok(())
}

fn resolved_request_keys(agent: &Agent, module: &Handle<SourceTextModule>) -> Vec<JsString> {
    let referrer = module.name.as_ref();
    let definition = module.definition();
    let mut keys = Vec::with_capacity(definition.requested_modules.len());
    for request in &definition.requested_modules {
        let resolved = crate::host::resolve_imported_specifier(agent, &request.specifier, referrer);
        let key = resolved.unwrap_or_else(|| request.specifier.clone());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// The canonical specifier keys `specifier` statically imports or re-exports.
pub(crate) fn module_dependencies(agent: &Agent, specifier: &str) -> Result<Vec<String>, JsError> {
    let realm = agent.current_realm()?;
    let key = JsString::from_utf8(specifier);
    let module = realm
        .loaded_modules
        .borrow()
        .get(&key)
        .copied()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                format!("module `{specifier}` is not loaded"),
            )
        })?;
    let mut keys: Vec<String> = resolved_request_keys(agent, &module)
        .into_iter()
        .map(|key| key.to_string_lossy())
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// The canonical keys of loaded modules that statically import or re-export
/// `specifier`.
pub(crate) fn module_importers(agent: &Agent, specifier: &str) -> Result<Vec<String>, JsError> {
    let realm = agent.current_realm()?;
    let target = JsString::from_utf8(specifier);
    let loaded: Vec<(JsString, Handle<SourceTextModule>)> = {
        let loaded = realm.loaded_modules.borrow();
        if !loaded.contains_key(&target) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("module `{specifier}` is not loaded"),
            ));
        }
        loaded
            .iter()
            .map(|(key, module)| (key.clone(), *module))
            .collect()
    };
    let mut importers = Vec::new();
    for (key, module) in loaded {
        let depends = resolved_request_keys(agent, &module).contains(&target);
        if depends {
            importers.push(key.to_string_lossy());
        }
    }
    importers.sort();
    importers.dedup();
    Ok(importers)
}

/// Read an exported binding through the module environment (the namespace's
/// [[Get]]). Names that are not exported, or whose export is ambiguous, read
/// as *undefined* (spec 10.4.6.8).
pub fn namespace_get(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    name: &JsString,
) -> Result<Value, JsError> {
    if let Some(synthetic) = &module.synthetic {
        // A synthetic module's namespace reads that module's own bindings. A
        // name it did not declare is not a property of the namespace, so a read
        // never arrives with one; an export the host has not set reads as
        // *undefined*, which is what the binding was initialized to.
        let declared = synthetic
            .export_names
            .iter()
            .any(|declared| declared == name);
        let environment = module.environment.borrow().as_ref().copied();
        return match environment.filter(|_| declared) {
            Some(environment) => environment.get_binding_value(name, true),
            None => Ok(Value::Undefined),
        };
    }
    let mut resolve_set = Vec::new();
    match resolve_export(agent, module, name, &mut resolve_set)? {
        Some(ResolvedBinding::Local(target, local)) => {
            let env = target
                .environment
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| JsError::new(ErrorKind::TypeError, "module is not linked".into()))?;
            env.get_binding_value(&local, true)
        }
        Some(ResolvedBinding::Namespace(target)) => module_namespace(agent, &target),
        Some(ResolvedBinding::DeferredNamespace(target)) => deferred_namespace(agent, &target),
        Some(ResolvedBinding::Source(target)) => module_source_object(agent, &target),
        None => Ok(Value::Undefined),
    }
}

/// `import()` (spec 16.6.1.4): load, link, evaluate, and resolve with the
/// module namespace. `phase` selects the `import.source(...)` (source phase)
/// and `import.defer(...)` (deferred phase) forms of the ImportCall.
pub fn dynamic_import(
    agent: &mut Agent,
    specifier: &Value,
    options: Option<&Value>,
    phase: ImportPhase,
) -> Result<Value, JsError> {
    // Every value the caller passes is a Rust local (the import step popped
    // them off the stack), and the capability creation below allocates.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*specifier);
    if let Some(options) = options {
        roots.root_value(*options);
    }
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor)?;
    roots.root(&capability);
    let resolve = capability.resolve;
    let reject = capability.reject;
    // ToString(specifier) abrupts reject the capability (spec 13.3.10.1
    // steps 6-7) — the import expression must not throw synchronously.
    let specifier_text = match crux::convert::to_string(specifier) {
        Ok(text) => text,
        Err(error) => {
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    };
    // Import attributes: `type: "json" | "text" | "bytes" | "js"` selects
    // the module kind; *undefined* options (including the evaluation of an
    // options expression that yields undefined) skip the attribute
    // validation entirely (spec 13.3.10.2 step 4: "If options is not
    // undefined").
    let mut parsed_attributes: Vec<(AttributeKey, JsString)> = Vec::new();
    // The same list in the shape a host's dynamic-import callback takes it: key
    // text and value, no source offset, because a dynamic import has no
    // declaration span to report.
    let mut attribute_pairs: Vec<(JsString, JsString)> = Vec::new();
    if let Some(options) = options
        && !matches!(options.kind(), ValueKind::Undefined)
    {
        let attributes = match import_attributes(agent, options) {
            Ok(attributes) => attributes,
            Err(error) => {
                let rejection = crate::promise::error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        for (key, value) in attributes {
            attribute_pairs.push((key.clone(), value.clone()));
            parsed_attributes.push((AttributeKey::Str(Arc::from(key.as_slice())), value));
        }
    }
    // The referrer is the code the `import()` is written in, read **here** rather
    // than inside the job below: the load is asynchronous and its job runs
    // without an execution context, and a host resolves a relative specifier
    // against this name.
    let referrer_name = match &agent.running_context()?.script_or_module {
        Some(crate::context::ScriptOrModule::Module(module)) => module.name.clone(),
        // A script offers the name its origin gave it, which is what V8 hands a
        // host here; a script compiled without one offers nothing, which the
        // host is told as an empty name.
        Some(crate::context::ScriptOrModule::Script(script)) => script.name.clone(),
        None => None,
    };
    // The hook takes the api-facing phase, which is the vocabulary a host's
    // callback is written in; the engine's own use below keeps the syntax one.
    let hook_phase = match phase {
        ImportPhase::Import => crate::api::ModuleImportPhase::kEvaluation,
        ImportPhase::Source => crate::api::ModuleImportPhase::kSource,
        ImportPhase::Defer => crate::api::ModuleImportPhase::kDefer,
    };
    if let Some(answer) = crate::host::import_module_dynamically(
        agent,
        &specifier_text,
        referrer_name.as_ref(),
        hook_phase,
        &attribute_pairs,
    ) {
        return match answer {
            crate::host::DynamicImportAnswer::Handled(result) => result,
            crate::host::DynamicImportAnswer::Pending(token) => {
                // The host will provide the module later. Keep the import's
                // capability and phase so `finish_dynamic_import` can run the
                // same link/evaluate/namespace the engine's own job would.
                let realm = agent.current_realm()?;
                agent.roots.pending_dynamic_imports.borrow_mut().insert(
                    token,
                    crate::agent::PendingDynamicImport {
                        capability: capability.clone(),
                        phase,
                        realm,
                    },
                );
                Ok(capability.promise)
            }
        };
    }
    // Which attributes a dynamic import *supports* is the host's to decide — V8
    // validates only the argument's shape and hands the pairs over — so the
    // engine's own rule below belongs on the engine's own resolution path alone,
    // where the hook has just answered `None`.
    for (key, value) in &attribute_pairs {
        let key_text = key.to_string_lossy();
        let value_text = value.to_string_lossy();
        if key_text != "type" || !matches!(value_text.as_str(), "json" | "text" | "bytes" | "js") {
            let rejection = crate::promise::error_value(
                agent,
                &JsError::new(ErrorKind::TypeError, "Unsupported import attribute".into()),
            );
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    }
    // The load is asynchronous: the host completes it in a job, so the
    // module's evaluation never runs concurrently with the evaluation already
    // in progress (sec-moduleevaluation Evaluate step 1 asserts exactly that;
    // `verify-dfs.js` checks that a dynamic import cannot preempt the DFS
    // evaluation order). By the time this job runs, the current synchronous
    // execution — the ongoing evaluation wave — has finished, and a target
    // that is also a static dependency of the wave is already evaluated.
    let realm = agent.current_realm()?;
    agent.enqueue_generic_job(Some(realm), move |agent| {
        let result = host_resolve_imported_module(
            agent,
            &specifier_text,
            referrer_name.as_ref(),
            &parsed_attributes,
        )
        .and_then(|module| complete_dynamic_import(agent, &module, phase, &resolve, &reject));
        if let Err(error) = result {
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
        }
        Ok(Value::Undefined)
    });
    Ok(capability.promise)
}

/// Link, evaluate and namespace a module a dynamic import resolved to, and settle
/// the import's capability with the namespace (or leave the error for the caller
/// to reject with). Shared by the engine's own dynamic-import job and by
/// [`crate::agent::Agent::finish_dynamic_import`], so a host that loads the
/// module asynchronously gets the same behaviour, including top-level `await`.
pub(crate) fn complete_dynamic_import(
    agent: &mut Agent,
    module: &Handle<SourceTextModule>,
    phase: ImportPhase,
    resolve: &Value,
    reject: &Value,
) -> Result<(), JsError> {
    match phase {
        ImportPhase::Source => {
            // GetModuleSource (proposal ContinueDynamicImport): a module with an
            // empty [[ModuleSource]] (a Source Text Module) rejects with a
            // SyntaxError; otherwise the promise resolves with the Module Source
            // Object.
            let source = module_source_object(agent, module)?;
            crate::function::call(agent, resolve, Value::Undefined, &[source])?;
            return Ok(());
        }
        ImportPhase::Defer => {
            // `import.defer(...)` returns a DeferredModule object (not a promise):
            // a thenable whose `.then` resolves with the module's deferred
            // namespace after its asynchronous transitive dependencies settle.
            module_declaration_instantiation(agent, module)?;
            let deferred_module = deferred_module_object(agent, module)?;
            crate::function::call(agent, resolve, Value::Undefined, &[deferred_module])?;
            return Ok(());
        }
        ImportPhase::Import => {}
    }
    module_declaration_instantiation(agent, module)?;
    let namespace = module_namespace(agent, module)?;
    let evaluation = module_evaluation(agent, module)?;
    // `module_evaluation` can answer a fresh capability's promise (the
    // already-errored branch) that no traced structure holds; the `then`
    // lookup and the resolver build below both allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(evaluation);
    if is_promise_value(agent, &evaluation) {
        // Top-level await: resolve when the module finishes.
        let method = crate::context::get_property(
            agent,
            &evaluation,
            &JsString::from_utf8("then"),
            evaluation,
        )?;
        roots.root_value(method);
        let then_resolve = make_namespace_resolver(agent, resolve, &namespace)?;
        crate::function::call(agent, &method, evaluation, &[then_resolve, *reject])?;
    } else {
        crate::function::call(agent, resolve, Value::Undefined, &[namespace])?;
    }
    Ok(())
}

fn is_promise_value(agent: &Agent, value: &Value) -> bool {
    let ValueKind::Object(obj) = value.kind() else {
        return false;
    };
    agent.is_promise_object(&obj)
}

/// A handler that resolves the import promise with the namespace.
fn make_namespace_resolver(
    agent: &mut Agent,
    resolve: &Value,
    namespace: &Value,
) -> Result<Value, JsError> {
    let closure = crux::function::Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "import resolver must be called through the agent".into(),
            ))
        }),
        None,
        None,
    )?;
    agent
        .roots
        .import_namespace_resolvers
        .borrow_mut()
        .insert(closure.id(), (*resolve, *namespace));
    Ok(Value::Function(closure))
}

/// Dispatch the dynamic-import namespace resolvers.
pub fn dispatch_import_resolver(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let (resolve, namespace) = agent.import_namespace_resolver(function.id())?;
    let _ = args;
    crate::function::call(agent, &resolve, Value::Undefined, &[namespace])
        .map(|_| Value::Undefined)
        .into()
}

/// `import.meta` (spec 16.6.2): a fresh host-defined metadata object.
pub fn import_meta(agent: &mut Agent) -> Result<Value, JsError> {
    // [[ImportMeta]] (spec 16.2.1.8): one ordinary object per module record,
    // created on first access and cached — `import.meta` is the same object
    // for every access within a module and distinct across modules.
    //
    // The module handle is taken *out* of the running context rather than
    // borrowed from it: the host hook below runs host code that re-enters the
    // engine, so nothing derived from that borrow may be live across it.
    let module = match &agent.running_context()?.script_or_module {
        Some(crate::context::ScriptOrModule::Module(module)) => Some(*module),
        _ => None,
    };
    let proto = agent
        .current_realm()?
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    let Some(module) = module else {
        return Ok(Value::Object(JsObject::ordinary_object_create(proto)));
    };
    if let Some(meta) = *module.import_meta.borrow() {
        return Ok(meta);
    }
    let object = JsObject::ordinary_object_create(proto);
    let meta = Value::Object(object);
    // The host fills the object before it is cached, once per module record
    // (spec 16.2.1.8's HostInitializeImportMetaObject, which V8 spells
    // `SetHostInitializeImportMetaObjectCallback`): `deno_core`'s callback is
    // what puts `url`, `main` and `resolve` on it, and a host that installed
    // none leaves what the engine made.
    crate::host::initialize_import_meta_object(
        agent,
        &crate::embed::JsModule::new(module),
        &crate::embed::JsObject::from(object),
    )?;
    crux::heap::write_barrier(&*module, meta);
    module.import_meta.replace(Some(meta));
    Ok(meta)
}

/// The `with { ... }` attributes of an import.
fn import_attributes(
    agent: &mut Agent,
    options: &Value,
) -> Result<Vec<(JsString, JsString)>, JsError> {
    // The attributes are the `with` property's own enumerable string keys
    // (spec 13.3.10.2 / import-attributes): the options object itself is the
    // envelope, not the attribute map.
    let ValueKind::Object(_) = options.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "import options must be an object".into(),
        ));
    };
    let with =
        crate::context::get_property(agent, options, &JsString::from_utf8("with"), *options)?;
    if matches!(with.kind(), ValueKind::Undefined) {
        return Ok(Vec::new());
    }
    let ValueKind::Object(with_obj) = with.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "import attributes must be an object".into(),
        ));
    };
    let mut out = Vec::new();
    for key in with_obj.own_property_keys()? {
        let PropertyKey::String(id) = key else {
            continue;
        };
        let Some(prop) = with_obj.get_own_property_key(&PropertyKey::String(id))? else {
            continue;
        };
        if !prop.enumerable {
            continue;
        }
        let name = crux::lookup(id);
        let value = with_obj.get(&name)?;
        // spec: attribute values must already be strings — no coercion.
        let ValueKind::String(text) = value.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "import attribute value must be a string".into(),
            ));
        };
        out.push((name, text.as_ref().clone()));
    }
    Ok(out)
}

fn export_name_string(name: Option<&ExportName>) -> Result<JsString, JsError> {
    match name {
        Some(ExportName::Ident(id)) => Ok(crux::lookup(*id)),
        Some(ExportName::Str(text)) => Ok(JsString::from_arc(text.clone())),
        None => Err(JsError::new(
            ErrorKind::TypeError,
            "export has no name".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promise::PromiseState;

    fn js_str(value: &str) -> Value {
        Value::String(Handle::new(JsString::from_utf8(value)))
    }

    struct Evaluated {
        agent: Agent,
        namespace: Value,
    }

    /// Register `modules`, link and evaluate `entry`, drain jobs, and return
    /// the agent plus the entry module's namespace.
    fn evaluate_modules(modules: &[(&str, &str)], entry: &str) -> Result<Evaluated, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        for (specifier, source) in modules {
            agent.add_module(specifier, source);
        }
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8(entry), None, &[])?;
        module_declaration_instantiation(&mut agent, &module)?;
        module_evaluation(&mut agent, &module)?;
        agent.run_jobs()?;
        let namespace = module_namespace(&mut agent, &module)?;
        Ok(Evaluated { agent, namespace })
    }

    fn namespace_read(evaluated: &mut Evaluated, name: &str) -> Result<Value, JsError> {
        crate::context::get_property(
            &mut evaluated.agent,
            &evaluated.namespace,
            &JsString::from_utf8(name),
            evaluated.namespace,
        )
    }

    /// The settled value of a promise (or the value itself if not a promise).
    fn settled(agent: &Agent, value: &Value) -> Result<Value, JsError> {
        let ValueKind::Object(obj) = value.kind() else {
            return Ok(*value);
        };
        let Some(data) = agent.promise_data(&obj) else {
            return Ok(*value);
        };
        match &data.borrow().state {
            PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => Ok(*v),
            PromiseState::Pending { .. } => Err(JsError::new(
                ErrorKind::TypeError,
                "promise still pending".into(),
            )),
        }
    }

    #[test]
    fn exports_are_readable_through_the_namespace() {
        let mut evaluated = evaluate_modules(
            &[(
                "m.js",
                "export var x = 42; export function f() { return 7; }",
            )],
            "m.js",
        )
        .unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "x").unwrap(),
            Value::Number(42.0)
        );
        assert!(crux::value::is_callable(
            &namespace_read(&mut evaluated, "f").unwrap()
        ));
    }

    #[test]
    fn default_export_expression_binds_the_value() {
        let mut evaluated = evaluate_modules(&[("m.js", "export default 42;")], "m.js").unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "default").unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn default_export_anonymous_function_is_exported() {
        let mut evaluated = evaluate_modules(
            &[("m.js", "export default function () { return 1; }")],
            "m.js",
        )
        .unwrap();
        assert!(crux::value::is_callable(
            &namespace_read(&mut evaluated, "default").unwrap()
        ));
    }

    #[test]
    fn imported_bindings_are_live() {
        // m1 exports a mutator; m2 imports the mutator and re-exports the
        // mutated variable. The import binding sees m1's updates.
        let mut evaluated = evaluate_modules(
            &[
                (
                    "m1.js",
                    "export var x = 1; export function bump() { x = 99; }",
                ),
                (
                    "m2.js",
                    "import { bump } from 'm1.js'; import { x } from 'm1.js'; export { x }; export function run() { bump(); return x; }",
                ),
            ],
            "m2.js",
        )
        .unwrap();
        let run = namespace_read(&mut evaluated, "run").unwrap();
        let value =
            crate::function::call(&mut evaluated.agent, &run, Value::Undefined, &[]).unwrap();
        assert_eq!(value, Value::Number(99.0));
    }

    #[test]
    fn namespace_import_is_an_object_with_exports() {
        let mut evaluated = evaluate_modules(
            &[
                ("m1.js", "export var a = 1;"),
                (
                    "m2.js",
                    "import * as ns from 'm1.js'; export var seen = ns.a;",
                ),
            ],
            "m2.js",
        )
        .unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "seen").unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn export_star_reexports_except_default() {
        let mut evaluated = evaluate_modules(
            &[
                (
                    "m1.js",
                    "export var a = 1; export var b = 2; export default 'd';",
                ),
                ("m2.js", "export * from 'm1.js'; export var c = 3;"),
            ],
            "m2.js",
        )
        .unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "a").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            namespace_read(&mut evaluated, "b").unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            namespace_read(&mut evaluated, "c").unwrap(),
            Value::Number(3.0)
        );
        // `export *` never re-exports `default`.
        assert_eq!(
            namespace_read(&mut evaluated, "default").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn export_star_as_namespace_binds_the_namespace() {
        let mut evaluated = evaluate_modules(
            &[
                ("m1.js", "export var a = 5;"),
                ("m2.js", "export * as m1 from 'm1.js';"),
            ],
            "m2.js",
        )
        .unwrap();
        let m1 = namespace_read(&mut evaluated, "m1").unwrap();
        assert_eq!(
            crate::context::get_property(&mut evaluated.agent, &m1, &JsString::from_utf8("a"), m1,)
                .unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn indirect_reexport_resolves_through_the_source_module() {
        let mut evaluated = evaluate_modules(
            &[
                ("m1.js", "export var x = 10;"),
                ("m2.js", "export { x as y } from 'm1.js';"),
            ],
            "m2.js",
        )
        .unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "y").unwrap(),
            Value::Number(10.0)
        );
        // The name is not exported under its local name.
        assert_eq!(
            namespace_read(&mut evaluated, "x").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn cyclic_imports_link_and_evaluate() {
        let mut evaluated = evaluate_modules(
            &[
                (
                    "a.js",
                    "import { b } from 'b.js'; export function a(n) { return n <= 0 ? 'done' : 'A' + b(n - 1); }",
                ),
                (
                    "b.js",
                    "import { a } from 'a.js'; export function b(n) { return n <= 0 ? 'done' : 'B' + a(n - 1); }",
                ),
            ],
            "a.js",
        )
        .unwrap();
        let a = namespace_read(&mut evaluated, "a").unwrap();
        let value = crate::function::call(
            &mut evaluated.agent,
            &a,
            Value::Undefined,
            &[Value::Number(3.0)],
        )
        .unwrap();
        assert_eq!(value, js_str("ABAdone"));
    }

    #[test]
    fn top_level_await_suspends_then_resumes() {
        let mut evaluated = evaluate_modules(
            &[("m.js", "export var x = await 10; export var y = x + 1;")],
            "m.js",
        )
        .unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "x").unwrap(),
            Value::Number(10.0)
        );
        assert_eq!(
            namespace_read(&mut evaluated, "y").unwrap(),
            Value::Number(11.0)
        );
    }

    #[test]
    fn json_module_exports_the_parsed_value() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.add_json_module("./data.json", "{\"a\": 1, \"b\": [2, 3]}");
        agent.add_module(
            "m.js",
            "import data from './data.json' with { type: 'json' }; export var a = data.a; export var len = data.b.length;",
        );
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("m.js"), None, &[])
                .unwrap();
        module_declaration_instantiation(&mut agent, &module).unwrap();
        module_evaluation(&mut agent, &module).unwrap();
        agent.run_jobs().unwrap();
        let namespace = module_namespace(&mut agent, &module).unwrap();
        assert_eq!(
            crate::context::get_property(
                &mut agent,
                &namespace,
                &JsString::from_utf8("a"),
                namespace,
            )
            .unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            crate::context::get_property(
                &mut agent,
                &namespace,
                &JsString::from_utf8("len"),
                namespace,
            )
            .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn dynamic_import_resolves_with_the_namespace() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.add_module("./m.js", "export var x = 42; export default 'd';");
        let promise = agent
            .run_script("import('./m.js').then(function (ns) { return ns.x + ':' + ns.default; })")
            .unwrap();
        agent.run_jobs().unwrap();
        assert_eq!(settled(&agent, &promise).unwrap(), js_str("42:d"));
    }

    #[derive(Debug)]
    struct DefersImport;

    impl crate::host::HostHooks for DefersImport {
        fn import_module_dynamically(
            &self,
            _specifier: &JsString,
            _referrer_name: Option<&JsString>,
            _phase: crate::api::ModuleImportPhase,
            _attributes: &[(JsString, JsString)],
        ) -> Option<crate::host::DynamicImportAnswer> {
            Some(crate::host::DynamicImportAnswer::Pending(7))
        }
    }

    #[test]
    fn a_pending_dynamic_import_finishes_with_the_namespace() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.add_module("./dep.js", "export var x = 42;");
        agent.host_hooks = Some(Box::new(DefersImport));
        let promise = agent
            .run_script("import('./dep.js').then(function (ns) { return ns.x; })")
            .unwrap();

        // The host answers Pending, so the import is still unsettled.
        agent.run_jobs().unwrap();
        assert!(
            settled(&agent, &promise).is_err(),
            "the import settled before the host finished it"
        );

        // Resolve the module and finish the import; it resolves with the
        // namespace and the `.then` runs.
        let realm = agent.first_realm().unwrap();
        agent.push_bootstrap_context(realm);
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("./dep.js"), None, &[])
                .unwrap();
        agent.pop_bootstrap_context();
        agent.finish_dynamic_import(7, module).unwrap();
        agent.run_jobs().unwrap();
        assert_eq!(settled(&agent, &promise).unwrap(), Value::Number(42.0));
    }

    #[test]
    fn a_pending_dynamic_import_rejects_when_the_host_fails() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.host_hooks = Some(Box::new(DefersImport));
        let promise = agent
            .run_script(
                "import('./missing.js').then(
                    function () { return 'loaded'; },
                    function () { return 'failed'; },
                )",
            )
            .unwrap();

        agent.run_jobs().unwrap();
        assert!(
            settled(&agent, &promise).is_err(),
            "the import settled before the host finished it"
        );

        agent
            .reject_dynamic_import(7, js_str("the host could not fetch it"))
            .unwrap();
        agent.run_jobs().unwrap();
        assert_eq!(settled(&agent, &promise).unwrap(), js_str("failed"));
    }

    #[test]
    fn import_meta_is_an_object() {
        let mut evaluated =
            evaluate_modules(&[("m.js", "export var t = typeof import.meta;")], "m.js").unwrap();
        assert_eq!(
            namespace_read(&mut evaluated, "t").unwrap(),
            js_str("object")
        );
    }

    static IMPORT_META_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static IMPORT_META_MODULE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// A host that fills a module's `import.meta` (spec 16.2.1.8's
    /// HostInitializeImportMetaObject), recording the module it was handed.
    #[derive(Debug)]
    struct FillsImportMeta;

    impl crate::host::HostHooks for FillsImportMeta {
        fn initialize_import_meta_object(
            &self,
            module: &crate::embed::JsModule,
            meta: &crate::embed::JsObject,
        ) -> Result<(), JsError> {
            IMPORT_META_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            IMPORT_META_MODULE.store(
                crux::handle::Handle::as_ptr(module.as_api_module().handle()) as u64,
                std::sync::atomic::Ordering::SeqCst,
            );
            // The embed type is settable directly: no unexported property setter
            // on a raw value is needed to fill `import.meta`.
            meta.set(
                "url",
                crate::embed::JsValue::string("file:///filled-by-the-host.js"),
            )?;
            Ok(())
        }
    }

    /// The engine makes a module's `import.meta` and asks the agent's hooks to
    /// fill it **before** it caches the object — once per module record, which is
    /// when V8 calls `SetHostInitializeImportMetaObjectCallback`. The module the
    /// hook is handed is the record the object belongs to, which is what a host
    /// needs to look its own metadata (deno's `url`) up by.
    #[test]
    fn a_host_fills_import_meta_once_per_module() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.host_hooks = Some(Box::new(FillsImportMeta));
        agent.add_module(
            "m.js",
            "export var url = import.meta.url; export var same = import.meta === import.meta;",
        );
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("m.js"), None, &[])
                .expect("the module");
        module_declaration_instantiation(&mut agent, &module).expect("instantiate");
        module_evaluation(&mut agent, &module).expect("evaluate");
        agent.run_jobs().expect("jobs");
        let namespace = module_namespace(&mut agent, &module).expect("namespace");
        let read = |agent: &mut Agent, name: &str| {
            crate::context::get_property(agent, &namespace, &JsString::from_utf8(name), namespace)
                .expect("a read")
        };

        assert_eq!(
            read(&mut agent, "url")
                .as_string()
                .map(|text| text.to_string_lossy())
                .as_deref(),
            Some("file:///filled-by-the-host.js"),
            "what the host wrote is what the module reads"
        );
        assert_eq!(
            read(&mut agent, "same"),
            Value::Boolean(true),
            "the filled object is the one the module keeps reading"
        );
        assert_eq!(
            IMPORT_META_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "once per module record, because the engine caches what it filled"
        );
        assert_eq!(
            IMPORT_META_MODULE.load(std::sync::atomic::Ordering::SeqCst),
            crux::handle::Handle::as_ptr(module) as u64,
            "and the hook is handed the module the object belongs to"
        );
    }

    /// A module body that fails through a *call* — the shape every bundled or
    /// transpiled module has — settles the module the way a statement-level
    /// `throw` does: the failure is recorded on the module and the evaluation
    /// promise rejects. Answers a rejected promise, never a synchronous
    /// failure, because that is what `Evaluate` promises a host.
    #[test]
    fn a_module_whose_body_throws_from_a_call_rejects_its_promise() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.add_module(
            "throws.js",
            "function boom() { throw new Error('boom'); }\nboom();",
        );
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("throws.js"), None, &[])
                .expect("the module");
        module_declaration_instantiation(&mut agent, &module).expect("instantiate");

        let evaluation =
            module_evaluation(&mut agent, &module).expect("evaluate answers a promise");
        let reason = settled(&agent, &evaluation).expect("the evaluation promise settles");
        let message = crate::context::get_property(
            &mut agent,
            &reason,
            &JsString::from_utf8("message"),
            reason,
        )
        .expect("the rejection reason carries its message");
        assert_eq!(message, js_str("boom"));
        assert_eq!(
            *module.evaluation_error.borrow(),
            Some(reason),
            "the module records the value the body threw"
        );
    }

    /// A host that formats an error's stack itself is handed the frames the
    /// trace was captured from, which is what deno's formatter reads: a module
    /// frame names the module, and the innermost frame is the call the error
    /// came out of (`Isolate::SetPrepareStackTraceCallback`).
    #[derive(Debug)]
    struct FormatsStacks {
        seen: std::rc::Rc<std::cell::RefCell<Vec<crate::api::StackFrame>>>,
    }

    impl crate::host::HostHooks for FormatsStacks {
        fn prepare_stack_trace(
            &self,
            _error: &Value,
            frames: &[crate::api::StackFrame],
        ) -> Result<Option<Value>, JsError> {
            *self.seen.borrow_mut() = frames.to_vec();
            Ok(Some(Value::String(Handle::new(JsString::from_utf8(
                "a host's stack",
            )))))
        }
    }

    #[test]
    fn a_host_formats_a_modules_stack_and_is_handed_its_frames() {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.host_hooks = Some(Box::new(FormatsStacks { seen: seen.clone() }));
        agent.add_module(
            "file:///m.js",
            "function boom() { throw new Error('boom'); }\nboom();",
        );
        let module = host_resolve_imported_module(
            &mut agent,
            &JsString::from_utf8("file:///m.js"),
            None,
            &[],
        )
        .expect("the module");
        module_declaration_instantiation(&mut agent, &module).expect("instantiate");
        let promise = module_evaluation(&mut agent, &module).expect("evaluate");
        let error = settled(&agent, &promise).expect("the module's promise settles");

        // Reading `.stack` is what runs the host's formatter.
        let stack =
            crate::context::get_property(&mut agent, &error, &JsString::from_utf8("stack"), error)
                .expect("the error's stack");
        assert_eq!(stack, js_str("a host's stack"));

        let seen = seen.borrow();
        assert_eq!(
            seen.iter()
                .map(|frame| frame.function_name.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["boom", ""],
            "innermost first, and the module's own top level has no function name"
        );
        assert!(
            seen.iter()
                .all(|frame| frame.script_name.as_deref() == Some("file:///m.js")),
            "every frame names the module: the module body from its own context, \
             and the certified call from the code its callee was created in \
             ({seen:?})"
        );
        assert_eq!(seen[0].line, 1, "the site the throw came from");
        assert_eq!(seen[1].line, 2, "and the module body's own site");
    }

    /// A host that resolves dynamic imports itself, checking the four things the
    /// engine hands it: the specifier as written, the **referrer of the
    /// `import()` site**, the phase, and the attributes as text pairs.
    #[derive(Debug)]
    struct ResolvesImports;

    impl crate::host::HostHooks for ResolvesImports {
        fn import_module_dynamically(
            &self,
            specifier: &JsString,
            referrer_name: Option<&JsString>,
            phase: crate::api::ModuleImportPhase,
            attributes: &[(JsString, JsString)],
        ) -> Option<crate::host::DynamicImportAnswer> {
            assert_eq!(specifier.to_string_lossy(), "./dep.js");
            assert_eq!(
                referrer_name.map(|name| name.to_string_lossy()).as_deref(),
                Some("m.js"),
                "the referrer is the module the import() is written in"
            );
            assert_eq!(phase, crate::api::ModuleImportPhase::kEvaluation);
            assert_eq!(
                attributes
                    .iter()
                    .map(|(key, value)| (key.to_string_lossy(), value.to_string_lossy()))
                    .collect::<Vec<_>>(),
                [("type".to_string(), "json".to_string())]
            );
            Some(crate::host::DynamicImportAnswer::Handled(Ok(
                Value::String(Handle::new(JsString::from_utf8("the host's answer"))),
            )))
        }
    }

    /// A module's `import(...)` goes through the host when one has a hook: what
    /// the hook answers is what the expression settles with, and the engine does
    /// not consult its own registry for it. (The host's own contract is to answer
    /// a promise; the engine hands it back as it is, which is what the crate we
    /// stand in for does with the promise its callback returns.)
    #[test]
    fn a_host_resolves_a_dynamic_import_itself() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.host_hooks = Some(Box::new(ResolvesImports));
        agent.add_module(
            "m.js",
            "export var seen = await import('./dep.js', { with: { type: 'json' } });",
        );
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("m.js"), None, &[])
                .expect("the module");
        module_declaration_instantiation(&mut agent, &module).expect("instantiate");
        module_evaluation(&mut agent, &module).expect("evaluate");
        agent.run_jobs().expect("jobs");
        let namespace = module_namespace(&mut agent, &module).expect("namespace");

        assert_eq!(
            crate::context::get_property(
                &mut agent,
                &namespace,
                &JsString::from_utf8("seen"),
                namespace
            )
            .expect("a read")
            .as_string()
            .map(|text| text.to_string_lossy())
            .as_deref(),
            Some("the host's answer")
        );
    }

    /// A **script**'s `import(...)` offers the host the script's own name as the
    /// referrer — the one its `ScriptOrigin` gave it — so a host can resolve a
    /// relative specifier against it. A script compiled without a name offers
    /// none, which is what a host reads as "no referrer".
    #[derive(Debug)]
    struct RecordsReferrer;

    /// A host that resolves dynamic imports itself is handed the attributes and
    /// decides which it supports: the engine's own `type`-only rule must not veto
    /// the import before the hook is asked (`.notes/embedding.md` §9, the
    /// dynamic-import-attributes bullet).
    #[test]
    fn a_dynamic_imports_attributes_reach_the_host_before_the_engines_rule() {
        thread_local! {
            static SEEN: std::cell::RefCell<Vec<(String, String)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }

        #[derive(Debug)]
        struct RecordsAttributes;

        impl crate::host::HostHooks for RecordsAttributes {
            fn import_module_dynamically(
                &self,
                _specifier: &JsString,
                _referrer_name: Option<&JsString>,
                _phase: crate::api::ModuleImportPhase,
                attributes: &[(JsString, JsString)],
            ) -> Option<crate::host::DynamicImportAnswer> {
                SEEN.with(|seen| {
                    *seen.borrow_mut() = attributes
                        .iter()
                        .map(|(key, value)| (key.to_string_lossy(), value.to_string_lossy()))
                        .collect();
                });
                Some(crate::host::DynamicImportAnswer::Handled(Ok(
                    Value::String(Handle::new(JsString::from_utf8("the host's answer"))),
                )))
            }
        }

        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.host_hooks = Some(Box::new(RecordsAttributes));
        agent
            .run_script(
                "globalThis.seen = 'unset';\
                 (async () => {\
                   globalThis.seen = await import('./x.js', { with: { unsupported: 'value' } });\
                 })();",
            )
            .expect("script");
        agent.run_jobs().expect("jobs");

        assert_eq!(
            SEEN.with(|seen| seen.borrow().clone()),
            [("unsupported".to_string(), "value".to_string())],
            "the hook is handed the attribute the engine's own rule refuses"
        );
        assert_eq!(
            agent
                .run_script("globalThis.seen")
                .expect("a read")
                .as_string()
                .map(|text| text.to_string_lossy())
                .as_deref(),
            Some("the host's answer"),
            "and what it answers is what the expression settles with"
        );
    }

    /// With no hook the engine resolves the import itself, so its own rule stands
    /// — and it rejects with an error object rather than a bare string, which is
    /// what a rejection is for.
    #[test]
    fn the_engines_own_rule_rejects_with_an_error_when_no_host_resolves_it() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent
            .run_script(
                "globalThis.e = 'unset';\
                 import('./x.js', { with: { unsupported: 'value' } })\
                   .catch((error) => { globalThis.e = error; });",
            )
            .expect("script");
        agent.run_jobs().expect("jobs");

        assert!(
            matches!(
                agent
                    .run_script("globalThis.e instanceof TypeError")
                    .expect("a read")
                    .kind(),
                ValueKind::Boolean(true)
            ),
            "the engine's own rejection is a TypeError"
        );
        assert_eq!(
            agent
                .run_script("globalThis.e.message")
                .expect("a read")
                .as_string()
                .map(|text| text.to_string_lossy())
                .as_deref(),
            Some("Unsupported import attribute")
        );
    }

    impl crate::host::HostHooks for RecordsReferrer {
        fn import_module_dynamically(
            &self,
            _specifier: &JsString,
            referrer_name: Option<&JsString>,
            _phase: crate::api::ModuleImportPhase,
            _attributes: &[(JsString, JsString)],
        ) -> Option<crate::host::DynamicImportAnswer> {
            SCRIPT_REFERRER.with(|seen| {
                *seen.borrow_mut() = referrer_name.map(|name| name.to_string_lossy());
            });
            Some(crate::host::DynamicImportAnswer::Handled(Ok(
                Value::String(Handle::new(JsString::from_utf8("the host's answer"))),
            )))
        }
    }

    thread_local! {
        static SCRIPT_REFERRER: std::cell::RefCell<Option<String>> =
            const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn a_scripts_dynamic_import_offers_the_scripts_name() {
        for (name, expected) in [
            (Some("file:///dyn_import.js"), Some("file:///dyn_import.js")),
            (None, None),
        ] {
            let mut agent = Agent::new();
            agent.initialize_host_defined_realm().expect("a realm");
            agent.host_hooks = Some(Box::new(RecordsReferrer));
            agent
                .run_script_named("import('./dep.js');", name.map(JsString::from_utf8))
                .expect("the script runs");
            agent.run_jobs().expect("jobs");
            SCRIPT_REFERRER.with(|seen| {
                assert_eq!(
                    seen.borrow().as_deref(),
                    expected,
                    "a script offers its own name as the referrer"
                );
            });
        }
    }

    /// Every shape the import can be written in reads the script's name, because
    /// the closure that carries it is the one the engine records at creation.
    /// The last two are the ones caller-inheritance cannot answer: an async
    /// body's start and a promise reaction's callback run in contexts the engine
    /// synthesizes, with no caller written in the script.
    #[test]
    fn an_import_reads_the_script_through_the_calls_that_hide_it() {
        for (shape, source) in [
            ("at the top level", "import('./dep.js');"),
            (
                "in a plain function",
                "function f() { return import('./dep.js'); } f();",
            ),
            (
                "in a called arrow",
                "const g = () => import('./dep.js'); g();",
            ),
            (
                "in an async arrow",
                "(async () => { await import('./dep.js'); })();",
            ),
            (
                "in a promise reaction",
                "Promise.resolve().then(() => import('./dep.js'));",
            ),
        ] {
            let mut agent = Agent::new();
            agent.initialize_host_defined_realm().expect("a realm");
            agent.host_hooks = Some(Box::new(RecordsReferrer));
            SCRIPT_REFERRER.with(|seen| *seen.borrow_mut() = None);
            agent
                .run_script_named(source, Some(JsString::from_utf8("file:///s.js")))
                .expect("the script runs");
            agent.run_jobs().expect("jobs");
            SCRIPT_REFERRER.with(|seen| {
                assert_eq!(
                    seen.borrow().as_deref(),
                    Some("file:///s.js"),
                    "an import {shape} reports the script it was written in"
                );
            });
        }
    }

    #[test]
    fn namespace_has_symbol_to_string_tag() {
        // spec 28.3.1: the namespace's @@toStringTag is "Module".
        let mut evaluated = evaluate_modules(&[("m.js", "export var x = 1;")], "m.js").unwrap();
        let tag = crate::context::get_property_key(
            &mut evaluated.agent,
            &evaluated.namespace,
            &crux::property::PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
            evaluated.namespace,
        )
        .unwrap();
        assert_eq!(tag, js_str("Module"));
    }

    #[test]
    fn module_functions_render_exact_source() {
        // Functions instantiated during module linking still capture their
        // source text from the module (Function.prototype.toString).
        let mut evaluated = evaluate_modules(
            &[(
                "m.js",
                "export function greet(name) { return 'hi ' + name; }",
            )],
            "m.js",
        )
        .unwrap();
        let greet = namespace_read(&mut evaluated, "greet").unwrap();
        let to_string = crate::context::get_property(
            &mut evaluated.agent,
            &greet,
            &JsString::from_utf8("toString"),
            greet,
        )
        .unwrap();
        let rendered = crate::function::call(&mut evaluated.agent, &to_string, greet, &[]).unwrap();
        assert_eq!(
            rendered,
            js_str("function greet(name) { return 'hi ' + name; }")
        );
    }

    #[test]
    fn errored_async_cycle_rejects_importers_and_members() {
        // A top-level-await cycle {a, b, c} where b throws after its await:
        // the importer (main) rejects with b's error, and re-importing a
        // fulfilled cycle member (c) rejects with the same recorded error
        // (spec 16.2.2.5 Evaluate steps 2-3 / AsyncModuleExecutionRejected).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.add_module("./main.js", "import './b.js'; import './x.js';");
        agent.add_module(
            "./b.js",
            "import './c.js'; await Promise.resolve(0); throw new Error('async error in B');",
        );
        agent.add_module("./c.js", "import './a.js'; await Promise.resolve(0);");
        agent.add_module("./a.js", "import './b.js'; await Promise.resolve(0);");
        agent.add_module("./x.js", "import './a.js'; await Promise.resolve(0);");
        let main =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("./main.js"), None, &[])
                .unwrap();
        module_declaration_instantiation(&mut agent, &main).unwrap();
        let main_promise = module_evaluation(&mut agent, &main).unwrap();
        agent.run_jobs().unwrap();
        let main_error = match settled(&agent, &main_promise) {
            Err(_) => panic!("main promise did not reject"),
            Ok(value) => value,
        };
        let message = crate::context::get_property(
            &mut agent,
            &main_error,
            &JsString::from_utf8("message"),
            main_error,
        )
        .unwrap();
        assert_eq!(message, js_str("async error in B"));
        let c = host_resolve_imported_module(&mut agent, &JsString::from_utf8("./c.js"), None, &[])
            .unwrap();
        let c_promise = module_evaluation(&mut agent, &c).unwrap();
        agent.run_jobs().unwrap();
        let c_error = match settled(&agent, &c_promise) {
            Err(_) => panic!("c promise did not reject"),
            Ok(value) => value,
        };
        assert_eq!(c_error, main_error);
    }

    #[test]
    fn async_dependency_defers_the_importing_body() {
        // A module with a top-level-await dependency does not run its own
        // body until the dependency settles (spec 16.2.2.5 steps 13-14).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.add_module("./m.js", "import './b.js'; export var done = 1;");
        agent.add_module("./b.js", "await Promise.resolve(0); export var x = 1;");
        let m = host_resolve_imported_module(&mut agent, &JsString::from_utf8("./m.js"), None, &[])
            .unwrap();
        module_declaration_instantiation(&mut agent, &m).unwrap();
        let m_promise = module_evaluation(&mut agent, &m).unwrap();
        agent.run_jobs().unwrap();
        let b = host_resolve_imported_module(&mut agent, &JsString::from_utf8("./b.js"), None, &[])
            .unwrap();
        assert_eq!(*b.status.borrow(), ModuleStatus::Evaluated);
        assert_eq!(*m.status.borrow(), ModuleStatus::Evaluated);
        let settled = settled(&agent, &m_promise);
        assert!(matches!(settled, Ok(v) if v.is_undefined()));
    }

    #[test]
    fn resolve_export_for_host_names_the_local_binding() {
        let mut evaluated =
            evaluate_modules(&[("entry", "export const x = 42;")], "entry").unwrap();
        let module = host_resolve_imported_module(
            &mut evaluated.agent,
            &JsString::from_utf8("entry"),
            None,
            &[],
        )
        .unwrap();

        match resolve_export_for_host(&mut evaluated.agent, &module, &JsString::from_utf8("x"))
            .unwrap()
        {
            ResolvedExport::BindingName(target, local) => {
                assert!(
                    Handle::ptr_eq(target, module),
                    "the binding is in the module"
                );
                assert_eq!(local, JsString::from_utf8("x"));
            }
            _ => panic!("x did not resolve to a binding name"),
        }

        assert!(matches!(
            resolve_export_for_host(
                &mut evaluated.agent,
                &module,
                &JsString::from_utf8("missing"),
            )
            .unwrap(),
            ResolvedExport::NotFound
        ));
    }

    /// A host resolver that reads a relative specifier against the referrer's
    /// directory — the rule every JavaScript environment applies to `./x` and
    /// `../x`. Modules stay registered under their resolved, root-relative
    /// keys, and the engine's registry serves them by that key.
    #[derive(Debug)]
    struct ResolvesRelative;

    fn resolve_relative(referrer: &str, specifier: &str) -> Option<String> {
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            return None;
        }
        let mut parts: Vec<&str> = referrer.split('/').collect();
        parts.pop();
        for segment in specifier.split('/') {
            match segment {
                "." | "" => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        Some(parts.join("/"))
    }

    impl crate::host::HostHooks for ResolvesRelative {
        fn resolve_imported_specifier(
            &self,
            specifier: &JsString,
            referrer: Option<&JsString>,
        ) -> Option<JsString> {
            let referrer = referrer?;
            resolve_relative(&referrer.to_string_lossy(), &specifier.to_string_lossy())
                .map(|key| JsString::from_utf8(&key))
        }
    }

    fn evaluate_modules_with_hooks(
        modules: &[(&str, &str)],
        entry: &str,
        hooks: Box<dyn crate::host::HostHooks>,
    ) -> Result<Evaluated, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        agent.host_hooks = Some(hooks);
        for (specifier, source) in modules {
            agent.add_module(specifier, source);
        }
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8(entry), None, &[])?;
        module_declaration_instantiation(&mut agent, &module)?;
        module_evaluation(&mut agent, &module)?;
        agent.run_jobs()?;
        let namespace = module_namespace(&mut agent, &module)?;
        Ok(Evaluated { agent, namespace })
    }

    /// A specifier is resolved against the importing module's own name: `./b.js`
    /// written in `lib/a.js` is `lib/b.js`, which is what gets read.
    #[test]
    fn a_resolver_resolves_relative_to_the_referrer() {
        let mut evaluated = evaluate_modules_with_hooks(
            &[
                (
                    "lib/a.js",
                    "import { value } from './b.js'; export const seen = value;",
                ),
                ("lib/b.js", "export const value = 7;"),
            ],
            "lib/a.js",
            Box::new(ResolvesRelative),
        )
        .expect("the graph evaluates");
        assert_eq!(
            namespace_read(&mut evaluated, "seen").expect("seen"),
            Value::Number(7.0),
            "the importer read the module its specifier resolved to"
        );
    }

    /// Two importers that resolve to the same key share one module record: the
    /// body runs once, and the realm's cache has one entry under the resolved
    /// key — never one under the raw `./b.js` spelling.
    #[test]
    fn two_importers_share_one_record() {
        let mut evaluated = evaluate_modules_with_hooks(
            &[
                (
                    "main.js",
                    "import { aValue, aCount } from './lib/a.js';\n\
                     import { cValue, cCount } from './lib/c.js';\n\
                     export { aValue, aCount, cValue, cCount };",
                ),
                (
                    "lib/a.js",
                    "import { value } from './b.js';\n\
                     export const aValue = value;\n\
                     export const aCount = globalThis.bCount;",
                ),
                (
                    "lib/c.js",
                    "import { value } from './b.js';\n\
                     export const cValue = value;\n\
                     export const cCount = globalThis.bCount;",
                ),
                (
                    "lib/b.js",
                    "globalThis.bCount = (globalThis.bCount || 0) + 1;\n\
                     export const value = 42;",
                ),
            ],
            "main.js",
            Box::new(ResolvesRelative),
        )
        .expect("the graph evaluates");

        {
            let realm = evaluated.agent.first_realm().expect("a realm");
            let loaded = realm.loaded_modules.borrow();
            assert!(
                loaded.contains_key(&JsString::from_utf8("lib/b.js")),
                "the shared module is cached under the resolved key"
            );
            assert!(
                !loaded.contains_key(&JsString::from_utf8("./b.js")),
                "nothing is cached under the raw spelling"
            );
        }
        assert_eq!(
            namespace_read(&mut evaluated, "aValue").expect("aValue"),
            Value::Number(42.0)
        );
        assert_eq!(
            namespace_read(&mut evaluated, "cValue").expect("cValue"),
            Value::Number(42.0)
        );
        assert_eq!(
            namespace_read(&mut evaluated, "aCount").expect("aCount"),
            Value::Number(1.0),
            "`lib/b.js` evaluated once"
        );
        assert_eq!(
            namespace_read(&mut evaluated, "cCount").expect("cCount"),
            Value::Number(1.0),
            "and the second importer saw the same single evaluation"
        );
    }

    /// A key the resolver answers but the host never registered is the engine's
    /// ordinary missing-module error, and it names the key the host should have
    /// provided.
    #[test]
    fn an_unresolved_key_is_a_missing_module() {
        let error = evaluate_modules_with_hooks(
            &[("lib/a.js", "import './missing.js';")],
            "lib/a.js",
            Box::new(ResolvesRelative),
        )
        .err()
        .expect("the import resolves to an unregistered key");
        assert!(
            error.message.contains("lib/missing.js"),
            "the error names the resolved key: {}",
            error.message
        );
    }

    /// With no resolver the specifier is the key, which is the behaviour every
    /// host that installs no hook keeps.
    #[test]
    fn without_a_hook_the_specifier_is_the_key() {
        let mut evaluated = evaluate_modules(
            &[
                (
                    "a.js",
                    "import { value } from './b.js'; export const seen = value;",
                ),
                ("./b.js", "export const value = 9;"),
            ],
            "a.js",
        )
        .expect("the graph evaluates");
        assert_eq!(
            namespace_read(&mut evaluated, "seen").expect("seen"),
            Value::Number(9.0),
            "the raw `./b.js` specifier is the registry key"
        );
    }

    /// A dynamic `import()` the host declines goes through the engine's own
    /// registry, which resolves it with the same resolver — the referrer of the
    /// `import()` site is threaded through the fallback too.
    #[test]
    fn a_dynamic_import_uses_the_same_resolver() {
        let mut evaluated = evaluate_modules_with_hooks(
            &[
                (
                    "lib/a.js",
                    "export const seen = (await import('./b.js')).default;",
                ),
                ("lib/b.js", "export default 5;"),
            ],
            "lib/a.js",
            Box::new(ResolvesRelative),
        )
        .expect("the graph evaluates");
        assert_eq!(
            namespace_read(&mut evaluated, "seen").expect("seen"),
            Value::Number(5.0),
            "the dynamic import resolved `./b.js` against `lib/a.js`"
        );
    }

    /// A module resolved to `lib/b.js` is compiled and named under that key, not
    /// the `./b.js` its importer wrote — the name a stack frame reports.
    #[test]
    fn the_name_is_the_resolved_key() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        agent.host_hooks = Some(Box::new(ResolvesRelative));
        agent.add_module("lib/a.js", "import './b.js';");
        agent.add_module("lib/b.js", "export const x = 1;");
        let module =
            host_resolve_imported_module(&mut agent, &JsString::from_utf8("lib/a.js"), None, &[])
                .expect("the entry");
        module_declaration_instantiation(&mut agent, &module).expect("instantiate");

        let realm = agent.first_realm().expect("a realm");
        let b = realm
            .loaded_modules
            .borrow()
            .get(&JsString::from_utf8("lib/b.js"))
            .copied()
            .expect("lib/b.js is the key");
        assert_eq!(
            b.name.as_ref().map(|name| name.to_string_lossy()),
            Some("lib/b.js".to_string()),
            "the module record's name is the resolved key"
        );
    }
}
