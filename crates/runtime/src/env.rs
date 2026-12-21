//! Environment records (spec 9.2) and every abstract method from the
//! ch. 9 tables: declarative, object, function, module, and global records.
//!
//! Records are shared (outer environments are referenced by many inner
//! ones), so `EnvRef` is an `Rc` and mutable state lives behind `RefCell`.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{FxHasher, GcAny, Trace};
use crux::object::JsObject;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;

/// A shared reference to an Environment Record.
pub type EnvRef = Handle<EnvRecord>;

/// A name-to-slot index for a binding table. Lazily built only once a table is
/// larger than [`NAME_INDEX_THRESHOLD`], so the small scopes that dominate
/// function calls never pay for a map allocation.
type NameIndex = HashMap<JsString, usize, BuildHasherDefault<FxHasher>>;

/// Binding tables below this width keep their linear scan: hashing and a map
/// allocation would cost more than a handful of comparison checks.
const NAME_INDEX_THRESHOLD: usize = 8;

/// Whether `name` is the ASCII identifier `expected`, without allocating a
/// comparison `JsString` on the env-lookup hot path.
fn name_is(name: &JsString, expected: &str) -> bool {
    let units = name.as_slice();
    units.len() == expected.len()
        && expected
            .bytes()
            .zip(units.iter())
            .all(|(byte, &unit)| unit == byte as u16)
}

/// The Environment Record type hierarchy (spec 9.2.1).
#[derive(Debug)]
#[repr(C, u8)]
pub enum EnvRecord {
    Declarative(DeclarativeEnv) = 0,
    Object(ObjectEnv) = 1,
    Function(FunctionEnv) = 2,
    Global(GlobalEnv) = 3,
    Module(ModuleEnv) = 4,
}

impl EnvRecord {
    /// The record's [[OuterEnv]], or `None` when null.
    pub fn outer(&self) -> Option<EnvRef> {
        match self {
            EnvRecord::Declarative(e) => e.outer,
            EnvRecord::Object(e) => e.outer,
            EnvRecord::Function(e) => e.declarative.outer,
            EnvRecord::Global(e) => e.declarative.outer,
            EnvRecord::Module(e) => e.declarative.outer,
        }
    }

    /// Annex B (B.3.2.1): record a block-level function hoisted from this
    /// block into the variable environment. No-op for non-declarative envs.
    pub fn add_annex_b_function(&self, name: JsString) {
        if let EnvRecord::Declarative(e) = self {
            e.add_annex_b_function(name);
        }
    }

    /// Mark this declarative environment as a catch parameter's scope.
    pub fn mark_catch_param_env(&self) {
        if let EnvRecord::Declarative(e) = self {
            e.is_catch_param.set(true);
        }
    }

    pub fn is_catch_param_env(&self) -> bool {
        matches!(self, EnvRecord::Declarative(e) if e.is_catch_param.get())
    }

    /// True when the binding is a formal parameter or `arguments` (the Annex
    /// B block-function hoist must not overwrite it).
    pub fn is_parameter_binding(&self, name: &JsString) -> bool {
        match self {
            EnvRecord::Declarative(e) => e.is_parameter(name),
            EnvRecord::Function(e) => e.declarative.is_parameter(name),
            _ => false,
        }
    }

    /// Mark a binding as a formal parameter or `arguments` (declarative and
    /// function records only).
    pub fn mark_parameter(&self, name: &JsString) {
        match self {
            EnvRecord::Declarative(e) => e.mark_parameter(name),
            EnvRecord::Function(e) => e.declarative.mark_parameter(name),
            _ => {}
        }
    }

    /// spec 9.2.1.4 HasBinding.
    pub fn has_binding(&self, name: &JsString) -> Result<bool, JsError> {
        match self {
            EnvRecord::Declarative(e) => Ok(e.has_binding(name)),
            EnvRecord::Object(e) => e.has_binding(name),
            EnvRecord::Function(e) => Ok(e.declarative.has_binding(name)),
            EnvRecord::Global(e) => e.has_binding(name),
            EnvRecord::Module(e) => Ok(e.declarative.has_binding(name)),
        }
    }

    /// spec 9.2.1.1 CreateMutableBinding.
    pub fn create_mutable_binding(&self, name: &JsString, deletable: bool) -> Result<(), JsError> {
        match self {
            EnvRecord::Declarative(e) => e.create_mutable_binding(name, deletable),
            EnvRecord::Object(e) => e.create_mutable_binding(name, deletable),
            EnvRecord::Function(e) => e.declarative.create_mutable_binding(name, deletable),
            EnvRecord::Global(e) => e.create_mutable_binding(name, deletable),
            EnvRecord::Module(e) => e.declarative.create_mutable_binding(name, deletable),
        }
    }

    /// spec 9.2.1.2 CreateImmutableBinding.
    pub fn create_immutable_binding(&self, name: &JsString, strict: bool) -> Result<(), JsError> {
        match self {
            EnvRecord::Declarative(e) => e.create_immutable_binding(name, strict),
            EnvRecord::Object(e) => e.create_immutable_binding(name, strict),
            EnvRecord::Function(e) => e.declarative.create_immutable_binding(name, strict),
            EnvRecord::Global(e) => e.create_immutable_binding(name, strict),
            EnvRecord::Module(e) => e.declarative.create_immutable_binding(name, strict),
        }
    }

    /// Push a fully-initialized mutable binding (a fresh per-iteration env's
    /// head copy): one step instead of create_mutable_binding +
    /// initialize_binding. The env is freshly created, so no duplicate or
    /// missing-binding error can arise; the Object form is unreachable from
    /// the per-iteration creators (they use `new_declarative_environment`)
    /// and falls back to the two-step form for totality.
    pub fn push_initialized_binding(&self, name: &JsString, value: Value) -> Result<(), JsError> {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Declarative(e) => {
                e.push_initialized_binding(name, value);
                Ok(())
            }
            EnvRecord::Function(e) => {
                e.declarative.push_initialized_binding(name, value);
                Ok(())
            }
            EnvRecord::Global(e) => {
                e.declarative.push_initialized_binding(name, value);
                Ok(())
            }
            EnvRecord::Module(e) => {
                e.declarative.push_initialized_binding(name, value);
                Ok(())
            }
            EnvRecord::Object(e) => {
                e.create_mutable_binding(name, false)?;
                e.initialize_binding(name, value)
            }
        }
    }

    /// spec 9.2.1.3 InitializeBinding.
    pub fn initialize_binding(&self, name: &JsString, value: Value) -> Result<(), JsError> {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Declarative(e) => e.initialize_binding(name, value),
            EnvRecord::Object(e) => e.initialize_binding(name, value),
            EnvRecord::Function(e) => e.declarative.initialize_binding(name, value),
            EnvRecord::Global(e) => e.initialize_binding(name, value),
            EnvRecord::Module(e) => e.declarative.initialize_binding(name, value),
        }
    }

    /// spec 9.2.1.5 SetMutableBinding.
    pub fn set_mutable_binding(
        &self,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<(), JsError> {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Declarative(e) => e.set_mutable_binding(name, value, strict),
            EnvRecord::Object(e) => e.set_mutable_binding(name, value, strict),
            EnvRecord::Function(e) => e.declarative.set_mutable_binding(name, value, strict),
            EnvRecord::Global(e) => e.set_mutable_binding(name, value, strict),
            EnvRecord::Module(e) => e.declarative.set_mutable_binding(name, value, strict),
        }
    }

    /// Write a certified body's context slot at `index` — the compile-time
    /// checks already enforce const and TDZ, so no validation here. The
    /// barrier runs at the record level: the slot buffer is one variant of
    /// this enum, so a target derived from the `DeclarativeEnv` payload would
    /// name an interior address, not the box header.
    pub fn set_slot(&self, index: usize, value: Value) {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Declarative(e) => e.set_slot(index, value),
            EnvRecord::Function(e) => e.declarative.set_slot(index, value),
            EnvRecord::Global(e) => e.declarative.set_slot(index, value),
            EnvRecord::Module(e) => e.declarative.set_slot(index, value),
            EnvRecord::Object(_) => {}
        }
    }

    /// Write the binding at a cached index — the global declarative cell's
    /// fast path (`StoreIdent`) — with the same record-level barrier
    /// [`set_slot`](Self::set_slot) uses, for the same reason: the binding
    /// vector is a variant of this enum, so a target derived from the
    /// `DeclarativeEnv` payload would name an interior address.
    ///
    /// The barrier runs even when the write is then refused (a stale index, a
    /// const): that is the imprecise-but-safe side, never a missing edge.
    pub fn set_value_at(
        &self,
        index: usize,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<Option<Value>, JsError> {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Declarative(e) => e.set_value_at(index, name, value, strict),
            EnvRecord::Function(e) => e.declarative.set_value_at(index, name, value, strict),
            EnvRecord::Global(e) => e.declarative.set_value_at(index, name, value, strict),
            EnvRecord::Module(e) => e.declarative.set_value_at(index, name, value, strict),
            EnvRecord::Object(_) => Ok(None),
        }
    }

    /// spec 9.2.1.6 GetBindingValue.
    pub fn get_binding_value(&self, name: &JsString, strict: bool) -> Result<Value, JsError> {
        match self {
            EnvRecord::Declarative(e) => e.get_binding_value(name, strict),
            EnvRecord::Object(e) => e.get_binding_value(name, strict),
            EnvRecord::Function(e) => e.declarative.get_binding_value(name, strict),
            EnvRecord::Global(e) => e.get_binding_value(name, strict),
            EnvRecord::Module(e) => e.declarative.get_binding_value(name, strict),
        }
    }

    /// AddDisposableResource (spec 9.3.1): push a `using` resource onto the
    /// environment's disposal stack.
    pub fn add_disposable_resource(&self, resource: DisposableResource) {
        crux::heap::write_barrier(self, resource.value);
        crux::heap::write_barrier(self, resource.method);
        match self {
            EnvRecord::Declarative(e) => e.add_disposable_resource(resource),
            EnvRecord::Function(e) => e.declarative.add_disposable_resource(resource),
            EnvRecord::Global(e) => e.declarative.add_disposable_resource(resource),
            EnvRecord::Module(e) => e.declarative.add_disposable_resource(resource),
            EnvRecord::Object(_) => {}
        }
    }

    /// Whether the env has a non-empty [[DisposableResourceStack]] — the
    /// cheap pre-check before [`Self::drain_disposable_resources`].
    pub fn has_disposable_resources(&self) -> bool {
        match self {
            EnvRecord::Declarative(e) => e.has_disposable_resources(),
            EnvRecord::Function(e) => e.declarative.has_disposable_resources(),
            EnvRecord::Global(e) => e.declarative.has_disposable_resources(),
            EnvRecord::Module(e) => e.declarative.has_disposable_resources(),
            EnvRecord::Object(_) => false,
        }
    }

    /// Take the [[DisposableResourceStack]] for DisposeResources.
    pub fn drain_disposable_resources(&self) -> Vec<DisposableResource> {
        match self {
            EnvRecord::Declarative(e) => e.drain_disposable_resources(),
            EnvRecord::Function(e) => e.declarative.drain_disposable_resources(),
            EnvRecord::Global(e) => e.declarative.drain_disposable_resources(),
            EnvRecord::Module(e) => e.declarative.drain_disposable_resources(),
            EnvRecord::Object(_) => Vec::new(),
        }
    }

    /// spec 9.2.1.7 DeleteBinding.
    pub fn delete_binding(&self, name: &JsString) -> Result<bool, JsError> {
        match self {
            EnvRecord::Declarative(e) => e.delete_binding(name),
            EnvRecord::Object(e) => e.delete_binding(name),
            EnvRecord::Function(e) => e.declarative.delete_binding(name),
            EnvRecord::Global(e) => e.delete_binding(name),
            EnvRecord::Module(e) => e.declarative.delete_binding(name),
        }
    }

    /// spec 9.2.1.8 HasThisBinding.
    pub fn has_this_binding(&self) -> bool {
        match self {
            EnvRecord::Function(e) => e.has_this_binding(),
            EnvRecord::Global(_) | EnvRecord::Module(_) => true,
            // Tasklist 2.3: a certified body that captures `this` for its
            // arrows stores the value in a capture-context binding under the
            // reserved name; an ENV-PATH arrow (one that failed
            // certification — a rest param, a non-certifiable body) created
            // inside it resolves its lexical `this` through that context.
            EnvRecord::Declarative(e) => e.has_captured_this(),
            EnvRecord::Object(_) => false,
        }
    }

    /// spec 9.2.1.9 GetThisBinding.
    pub fn get_this_binding(&self) -> Result<Value, JsError> {
        match self {
            EnvRecord::Function(e) => e.get_this_binding(),
            EnvRecord::Global(e) => Ok(Value::Object(e.global_this)),
            EnvRecord::Module(_) => Ok(Value::Undefined),
            // The certified body initialized the reserved binding with its
            // `this` value at entry, so it is always set here.
            EnvRecord::Declarative(e) => e.captured_this_value(),
            EnvRecord::Object(_) => Err(JsError::new(
                ErrorKind::ReferenceError,
                "No this binding in this environment".into(),
            )),
        }
    }

    /// spec 9.2.1.10 HasSuperBinding.
    pub fn has_super_binding(&self, agent: &Agent) -> bool {
        match self {
            EnvRecord::Function(e) => e.has_super_binding(agent),
            _ => false,
        }
    }

    /// spec 9.2.1.11 WithBaseObject.
    pub fn with_base_object(&self) -> Value {
        match self {
            EnvRecord::Object(e) => e.with_base_object(),
            _ => Value::Undefined,
        }
    }

    /// GetNewTarget (spec 9.4.3): the [[NewTarget]] of a Function Environment
    /// Record; an error elsewhere (only function bodies may use new.target).
    pub fn get_new_target(&self) -> Result<Value, JsError> {
        match self {
            EnvRecord::Function(e) => Ok(e.new_target.get()),
            // C6-3: an env-path arrow inside a certified body reads the
            // lexical `new.target` this capture context carries.
            EnvRecord::Declarative(e) if e.has_captured_new_target() => {
                e.captured_new_target_value()
            }
            _ => Err(JsError::new(
                ErrorKind::ReferenceError,
                "new.target is only valid inside functions".into(),
            )),
        }
    }

    /// Whether this environment supplies GetNewTarget: a non-arrow Function
    /// environment (its [[NewTarget]]), a capture context carrying a certified
    /// body's lexical `new.target` (C6-3), or the Global/Module environments
    /// that stop the walk and report the missing binding.
    pub fn has_new_target_binding(&self) -> bool {
        match self {
            EnvRecord::Function(e) => e.has_this_binding(),
            EnvRecord::Global(_) | EnvRecord::Module(_) => true,
            EnvRecord::Declarative(e) => e.has_captured_new_target(),
            EnvRecord::Object(_) => false,
        }
    }

    /// BindThisValue (spec 9.2.2.1) for Function Environment Records.
    pub fn bind_this_value(&self, value: Value) -> Result<(), JsError> {
        crux::heap::write_barrier(self, value);
        match self {
            EnvRecord::Function(e) => e.bind_this_value(value),
            _ => Err(JsError::new(
                ErrorKind::ReferenceError,
                "No this binding in this environment".into(),
            )),
        }
    }

    /// Global-environment operations (spec 9.2.6); only meaningful on a
    /// Global Environment Record.
    pub fn has_lexical_declaration(&self, name: &JsString) -> bool {
        match self {
            EnvRecord::Global(e) => e.declarative.has_binding(name),
            _ => false,
        }
    }

    pub fn has_restricted_global_property(&self, name: &JsString) -> Result<bool, JsError> {
        match self {
            EnvRecord::Global(e) => e.has_restricted_global_property(name),
            _ => Ok(false),
        }
    }

    pub fn can_declare_global_var(&self, name: &JsString) -> Result<bool, JsError> {
        match self {
            EnvRecord::Global(e) => e.can_declare_global_var(name),
            _ => Ok(true),
        }
    }

    pub fn can_declare_global_function(&self, name: &JsString) -> Result<bool, JsError> {
        match self {
            EnvRecord::Global(e) => e.can_declare_global_function(name),
            _ => Ok(true),
        }
    }

    pub fn create_global_var_binding(
        &self,
        name: &JsString,
        deletable: bool,
    ) -> Result<(), JsError> {
        match self {
            EnvRecord::Global(e) => e.create_global_var_binding(name, deletable),
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "Not a global environment record".into(),
            )),
        }
    }

    pub fn create_global_function_binding(
        &self,
        name: &JsString,
        value: Value,
        deletable: bool,
    ) -> Result<(), JsError> {
        match self {
            EnvRecord::Global(e) => e.create_global_function_binding(name, value, deletable),
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "Not a global environment record".into(),
            )),
        }
    }
}

/// One binding held by a declarative-style record.
#[derive(Debug, Clone)]
pub struct Binding {
    /// `None` while the binding is uninitialized (TDZ).
    pub value: Option<Value>,
    pub mutable: bool,
    /// A strict binding: writes always throw, whatever the caller's mode.
    pub strict: bool,
    pub deletable: bool,
    /// Module import indirection (spec 9.2.5 CreateImportBinding): reads
    /// resolve through to the target binding. Boxed because it is rare —
    /// inline, its `JsString` target name made every binding 80 bytes, and a
    /// per-iteration copy's binding vector is one entry per loop head.
    pub indirect: Option<Box<(EnvRef, JsString)>>,
    /// A formal parameter or `arguments` binding: the Annex B block-function
    /// hoist (B.3.2.1) must not overwrite it.
    pub parameter: bool,
}

/// One `using` declaration's resource (spec 9.3.1): the value and the
/// dispose method captured when the declaration was evaluated.
/// Whether a `using` resource's dispose method returns a promise that must
/// be awaited (spec 9.3.1: the `await using` hint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisposalHint {
    Sync,
    Async,
}

/// A `using` resource on an environment's disposal stack (spec 9.3.1).
#[derive(Debug, Clone)]
pub struct DisposableResource {
    pub value: Value,
    pub method: Value,
    pub hint: DisposalHint,
}

impl Trace for DisposableResource {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.value.trace(visit);
        self.method.trace(visit);
    }
}

impl Trace for Binding {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(value) = &self.value {
            value.trace(visit);
        }
        if let Some(indirect) = &self.indirect {
            indirect.0.trace(visit);
        }
    }
}

impl Trace for DeclarativeEnv {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(outer) = &self.outer {
            outer.trace(visit);
        }
        if let Some(shared) = self.shared.get() {
            shared.trace(visit);
            let slots = self.slots.get();
            debug_assert!(!slots.is_null(), "a shared-layout env has a slot run");
            for index in 0..shared.len() {
                // SAFETY: the trailing run holds `shared.len()` initialized
                // values in this env's own box.
                unsafe { (*slots.add(index)).trace(visit) }
            }
        }
        // The cells are RefCells: `RefCell<T>`'s trace skips a cell that is
        // mutably borrowed mid-collection (per-allocation `--gc-stress`) and
        // aborts the sweep instead of panicking. Tracing the whole `bindings`
        // cell also marks the binding-name keys (flat strings, no edges).
        self.bindings.trace(visit);
        // Mirrors `RefCell<T>`'s own trace: a cell borrowed mid-collection
        // (per-allocation `--gc-stress`) aborts the sweep instead of panicking.
        match self.extras.try_borrow() {
            Ok(extras) => {
                if let Some(extras) = &*extras {
                    extras.trace(visit);
                }
            }
            Err(_) => crux::heap::note_aborted_trace(),
        }
    }
}

impl Trace for ObjectEnv {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(outer) = &self.outer {
            outer.trace(visit);
        }
        self.binding_object.trace(visit);
    }
}

impl Trace for FunctionEnv {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.declarative.trace(visit);
        self.function_object.trace(visit);
        // `this_value` is a RefCell: `RefCell<T>`'s trace skips a cell that
        // is mutably borrowed mid-collection (per-allocation `--gc-stress`)
        // and aborts the sweep instead of panicking.
        self.this_value.trace(visit);
        self.new_target.trace(visit);
    }
}

impl Trace for GlobalEnv {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.object.trace(visit);
        self.global_this.trace(visit);
        self.declarative.trace(visit);
    }
}

impl Trace for ModuleEnv {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.declarative.trace(visit);
    }
}

impl Trace for EnvRecord {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            EnvRecord::Declarative(e) => e.trace(visit),
            EnvRecord::Object(e) => e.trace(visit),
            EnvRecord::Function(e) => e.trace(visit),
            EnvRecord::Global(e) => e.trace(visit),
            EnvRecord::Module(e) => e.trace(visit),
        }
    }
}

/// A Declarative Environment Record (spec 9.2.2), also the base of the
/// Function and Module records.
#[derive(Debug)]
pub struct DeclarativeEnv {
    pub outer: Option<EnvRef>,
    pub bindings: RefCell<Vec<(JsString, Binding)>>,
    /// The slot names of a per-iteration copy, shared with every other copy of
    /// the same loop head. When set, the values live in this box's trailing
    /// run (addressed by `slots`) and `bindings` stays empty until a
    /// structural mutation materializes it.
    shared: std::cell::Cell<Option<Handle<EnvNames>>>,
    /// The first value of the trailing run (`shared`'s slot count of them), or
    /// null when the values live in `bindings`.
    pub(crate) slots: std::cell::Cell<*mut Value>,
    /// The width of the trailing run (`shared`'s slot count), 0 when the
    /// values live in `bindings`. Mirrors `slots` so a compiled context read
    /// can bounds-check the run through one fixed-offset load instead of
    /// reaching the shared names table.
    pub(crate) run_len: std::cell::Cell<u32>,
    /// `using`, Annex B, and lazy name-index state, allocated on first use.
    /// Ordinary scopes — every block, every per-iteration copy, every function
    /// record — carry none of them, and the record's size is what every
    /// environment allocation pays for.
    extras: RefCell<Option<Box<EnvExtras>>>,
    /// The environment of a catch parameter: direct-eval vars may share the
    /// catch parameter's name (Annex B.3.5), so the eval var-vs-lexical walk
    /// skips it.
    pub is_catch_param: std::cell::Cell<bool>,
    /// Transparent to the static context-chain walk: the per-iteration
    /// environments (fresh copies holding only the loop-head names) and the
    /// named-function-expression self-binding scope (instantiation
    /// scaffolding holding only the function's own name). The walk skips
    /// these when resolving an enclosing body's capture context.
    pub context_transparent: std::cell::Cell<bool>,
}

/// The slot names of a per-iteration environment, shared by every copy of one
/// loop head: the copies differ only in their values, so the names (and their
/// mutability) are allocated once per loop and inherited from the previous
/// copy.
///
/// This is what makes a copy cheap: the constructor used to scan the source
/// environment by name and clone a 48-byte `JsString` per binding, and the
/// values then sat in an 80-byte `(JsString, Binding)` entry. With the names
/// out of the instance, a copy is a value run in the new box, and a slot read
/// is one indexed load.
#[derive(Debug)]
pub struct EnvNames {
    /// One entry per slot, in slot order.
    entries: Box<[SlotName]>,
    /// The table of a per-iteration copy (a loop head's fresh bindings), which
    /// is the only shape a later copy may inherit: a body's capture context is
    /// a fixed-shape record too, and its table holds different names.
    per_iteration: bool,
    /// Lazy, boxed name-to-slot index, shared by every per-iteration copy of
    /// this loop head. The entries are immutable for the table's lifetime, so
    /// one index serves every copy; boxing keeps the names table itself small.
    index: OnceCell<Box<NameIndex>>,
}

/// One slot's name and flags in a fixed-shape record.
#[derive(Debug)]
pub struct SlotName {
    pub name: JsString,
    /// An assignment writes the slot.
    pub mutable: bool,
    /// An assignment is a TypeError even from sloppy code (a `const`, which
    /// spec 16.1.8 creates strict unconditionally).
    pub strict: bool,
}

impl EnvNames {
    fn from_names(names: &[JsString]) -> Self {
        let entries: Vec<SlotName> = names
            .iter()
            .map(|name| SlotName {
                name: name.clone(),
                mutable: true,
                strict: false,
            })
            .collect();
        Self {
            entries: entries.into_boxed_slice(),
            per_iteration: true,
            index: OnceCell::new(),
        }
    }

    /// A table whose shape is fixed for the record's lifetime (a certified
    /// body's capture context). Never inherited by a per-iteration copy.
    pub fn fixed(entries: Vec<SlotName>) -> Self {
        Self {
            entries: entries.into_boxed_slice(),
            per_iteration: false,
            index: OnceCell::new(),
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline(always)]
    fn index_of(&self, name: &JsString) -> Option<usize> {
        if self.entries.len() < NAME_INDEX_THRESHOLD {
            return self.entries.iter().position(|entry| entry.name == *name);
        }
        self.index_of_indexed(name)
    }

    // `JsString`'s interior mutability is its flatten cache; its hash and
    // equality are over immutable content.
    #[allow(clippy::mutable_key_type)]
    #[inline(never)]
    fn index_of_indexed(&self, name: &JsString) -> Option<usize> {
        self.index
            .get_or_init(|| {
                let mut index = NameIndex::with_capacity_and_hasher(
                    self.entries.len(),
                    BuildHasherDefault::default(),
                );
                for (position, entry) in self.entries.iter().enumerate() {
                    index.entry(entry.name.clone()).or_insert(position);
                }
                Box::new(index)
            })
            .get(name)
            .copied()
    }
}

impl Trace for EnvNames {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for entry in self.entries.iter() {
            entry.name.trace(visit);
        }
    }
}

#[derive(Debug, Default)]
struct EnvExtras {
    /// [[DisposableResourceStack]] (spec 9.2.2): populated by `using`
    /// evaluation and drained by DisposeResources at scope exit.
    disposable_resources: Vec<DisposableResource>,
    /// Annex B (B.3.2.1): the block-level FunctionDeclarations this block
    /// hoisted into the variable environment. FunctionDeclaration evaluation
    /// copies the block binding into the var binding for these names.
    annex_b_functions: Vec<JsString>,
    /// Lazy name-to-slot index for the dynamic `bindings` vector. Cleared on
    /// every structural mutation (create, push, delete); value writes leave
    /// the shape untouched. A shared-layout record keeps its index on the
    /// shared `EnvNames` table instead.
    name_index: Option<Box<NameIndex>>,
}

impl Trace for EnvExtras {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.disposable_resources.trace(visit);
        // `annex_b_functions` holds names only — no edges.
    }
}

impl DeclarativeEnv {
    pub fn new(outer: Option<EnvRef>) -> Self {
        Self {
            outer,
            bindings: RefCell::new(Vec::new()),
            shared: std::cell::Cell::new(None),
            slots: std::cell::Cell::new(std::ptr::null_mut()),
            run_len: std::cell::Cell::new(0),
            extras: RefCell::new(None),
            is_catch_param: std::cell::Cell::new(false),
            context_transparent: std::cell::Cell::new(false),
        }
    }

    /// The slot names of a per-iteration copy, when this is one.
    fn shared_names(&self) -> Option<Handle<EnvNames>> {
        self.shared.get()
    }

    /// The record's value run and its width, when the record has a fixed shape
    /// — what a compiled context-slot read addresses directly (see
    /// `Vm::cache_context_run`). The run is returned as the address of the
    /// record's `slots` cursor, not the pointer itself: the compiled read
    /// re-loads the cursor, so a record that materialized back into `bindings`
    /// (which nulls it) can never be served a stale run.
    pub(crate) fn shared_run(&self) -> Option<(*const std::cell::Cell<*mut Value>, usize)> {
        self.shared
            .get()
            .map(|shared| (std::ptr::from_ref(&self.slots), shared.len()))
    }

    /// The record's bindings in the dynamic representation, materializing a
    /// per-iteration copy first: the walkers that read names and flags (a
    /// snapshot, a diagnostic) must see the same entries however the record
    /// stores them.
    pub(crate) fn binding_entries(&self) -> std::cell::Ref<'_, Vec<(JsString, Binding)>> {
        self.materialize_shared();
        self.bindings.borrow()
    }

    /// Turn a shared-layout copy back into the dynamic record: the names and
    /// flags move into `bindings` and the trailing run is abandoned. Only the
    /// structural paths call this — a per-iteration copy is created complete
    /// and its slot shape never changes.
    fn materialize_shared(&self) {
        let Some(shared) = self.shared.get() else {
            return;
        };
        let slots = self.slots.get();
        let mut bindings = Vec::with_capacity(shared.len());
        for (index, entry) in shared.entries.iter().enumerate() {
            // SAFETY: `slots` is this box's trailing run of `entries.len()`
            // values, initialized by the constructor (to the TDZ sentinel when
            // the copy was aborted).
            let value = unsafe { *slots.add(index) };
            bindings.push((
                entry.name.clone(),
                Binding {
                    value: (!value.is_uninitialized()).then_some(value),
                    mutable: entry.mutable,
                    strict: entry.strict,
                    deletable: false,
                    indirect: None,
                    parameter: false,
                },
            ));
        }
        *self.bindings.borrow_mut() = bindings;
        self.invalidate_name_index();
        self.shared.set(None);
        self.slots.set(std::ptr::null_mut());
        self.run_len.set(0);
    }

    #[inline(always)]
    fn index_position(&self, bindings: &[(JsString, Binding)], name: &JsString) -> Option<usize> {
        if bindings.len() < NAME_INDEX_THRESHOLD {
            return bindings.iter().position(|(n, _)| n == name);
        }
        self.index_position_indexed(bindings, name)
    }

    // See `EnvNames::index_of` for the `mutable_key_type` rationale.
    #[allow(clippy::mutable_key_type)]
    #[inline(never)]
    fn index_position_indexed(
        &self,
        bindings: &[(JsString, Binding)],
        name: &JsString,
    ) -> Option<usize> {
        self.with_extras(|extras| {
            let map = extras.name_index.get_or_insert_with(|| {
                let mut map = NameIndex::with_capacity_and_hasher(
                    bindings.len(),
                    BuildHasherDefault::default(),
                );
                for (position, (binding_name, _)) in bindings.iter().enumerate() {
                    map.entry(binding_name.clone()).or_insert(position);
                }
                Box::new(map)
            });
            map.get(name).copied()
        })
    }

    #[inline(always)]
    fn dynamic_index_of(&self, name: &JsString) -> Option<usize> {
        let bindings = self.bindings.borrow();
        self.index_position(&bindings, name)
    }

    /// Keep a live index in step with an appended binding (the index already
    /// saw this table's earlier entries; a fresh table has none to update).
    /// A table below the threshold cannot have an index, so this skips the
    /// extras borrow entirely on the small-scope path; it never allocates.
    #[inline]
    fn note_binding_pushed(&self, name: &JsString, position: usize) {
        if position < NAME_INDEX_THRESHOLD {
            return;
        }
        let mut extras = self.extras.borrow_mut();
        if let Some(extras) = extras.as_mut()
            && let Some(map) = extras.name_index.as_mut()
        {
            map.entry(name.clone()).or_insert(position);
        }
    }

    /// Drop a cached index after a direct structural mutation (the snapshot
    /// rebuilder appends bindings without going through the create methods).
    /// Only clears an already-present field: never allocates the extras box.
    #[inline]
    pub(crate) fn invalidate_name_index(&self) {
        if let Some(extras) = self.extras.borrow_mut().as_mut() {
            extras.name_index = None;
        }
    }

    #[inline]
    fn with_extras<R>(&self, f: impl FnOnce(&mut EnvExtras) -> R) -> R {
        let mut extras = self.extras.borrow_mut();
        f(extras.get_or_insert_with(Default::default))
    }

    /// Record an Annex B (B.3.2.1) var hoist performed from this block.
    pub fn add_annex_b_function(&self, name: JsString) {
        self.with_extras(|extras| extras.annex_b_functions.push(name));
    }

    pub fn annex_b_hoists(&self, name: &JsString) -> bool {
        self.extras
            .borrow()
            .as_ref()
            .is_some_and(|extras| extras.annex_b_functions.contains(name))
    }

    /// AddDisposableResource (spec 9.3.1): push a `using` resource onto this
    /// environment's disposable-resource stack, drained by DisposeResources
    /// when the scope exits.
    pub fn add_disposable_resource(&self, resource: DisposableResource) {
        self.with_extras(|extras| extras.disposable_resources.push(resource));
    }

    /// Whether the disposable-resource stack is non-empty — the cheap
    /// pre-check before [`Self::drain_disposable_resources`].
    pub fn has_disposable_resources(&self) -> bool {
        self.extras
            .borrow()
            .as_ref()
            .is_some_and(|extras| !extras.disposable_resources.is_empty())
    }

    /// Take the stack for disposal, leaving the environment with none.
    pub fn drain_disposable_resources(&self) -> Vec<DisposableResource> {
        self.extras
            .borrow_mut()
            .as_mut()
            .map(|extras| std::mem::take(&mut extras.disposable_resources))
            .unwrap_or_default()
    }

    /// Mark a binding as a formal parameter or `arguments` (the Annex B
    /// block-function hoist must not overwrite it).
    pub fn mark_parameter(&self, name: &JsString) {
        self.materialize_shared();
        let mut bindings = self.bindings.borrow_mut();
        if let Some(index) = self.index_position(&bindings, name) {
            bindings[index].1.parameter = true;
        }
    }

    fn is_parameter(&self, name: &JsString) -> bool {
        if self.shared_names().is_some() {
            return false;
        }
        let bindings = self.bindings.borrow();
        self.index_position(&bindings, name)
            .is_some_and(|index| bindings[index].1.parameter)
    }

    /// The value of the binding at `index` (the certified body's capture
    /// context): `None` is the TDZ marker (a `let`/`const` binding that has
    /// not been initialized).
    pub fn slot_value(&self, index: usize) -> Option<Value> {
        if let Some(shared) = self.shared.get() {
            if index >= shared.len() {
                return None;
            }
            // SAFETY: a shared-layout env's `slots` is the trailing run of its
            // own box, `shared.len()` values wide, initialized by the
            // constructor.
            let value = unsafe { *self.slots.get().add(index) };
            return (!value.is_uninitialized()).then_some(value);
        }
        self.bindings.borrow().get(index).and_then(|(_, b)| b.value)
    }

    /// Whether the binding at `index` is mutable: the static context-chain
    /// store/update steps check this for an *outer* binding (the certified
    /// body's own const writes are compile-rejected, but a nested closure's
    /// write to an enclosing const must still throw).
    pub fn slot_mutable(&self, index: usize) -> bool {
        if let Some(shared) = self.shared.get() {
            return shared.entries.get(index).is_some_and(|entry| entry.mutable);
        }
        self.bindings
            .borrow()
            .get(index)
            .is_some_and(|(_, b)| b.mutable)
    }

    /// Mark this environment as transparent to the static context-chain
    /// walk (a loop's per-iteration copy or a named function expression's
    /// self-binding scope — see [`DeclarativeEnv::context_transparent`]).
    pub fn mark_context_transparent(&self) {
        self.context_transparent.set(true);
    }

    /// Write the binding at `index` — the certified body's compile-time
    /// checks already enforce const and TDZ, so no validation here.
    pub fn set_slot(&self, index: usize, value: Value) {
        if let Some(shared) = self.shared.get() {
            if index < shared.len() {
                // SAFETY: as `slot_value`.
                unsafe { *self.slots.get().add(index) = value };
            }
            return;
        }
        if let Some((_, b)) = self.bindings.borrow_mut().get_mut(index) {
            b.value = Some(value);
        }
    }

    #[inline]
    fn has_own_binding(&self, name: &JsString) -> bool {
        if let Some(shared) = self.shared.get() {
            return shared.index_of(name).is_some();
        }
        self.dynamic_index_of(name).is_some()
    }

    /// The certified capture-context binding that stands in for a lexical
    /// source name (`arguments`) when this environment is a capture context
    /// (C6-3). An env-path arrow created inside a certified body resolves the
    /// source name through the reserved capture binding.
    fn capture_binding_alias(&self, name: &JsString) -> Option<JsString> {
        if name_is(name, "arguments") {
            let reserved = crate::ir::captured_arguments_name();
            if self.has_own_binding(&reserved) {
                return Some(reserved);
            }
        }
        None
    }

    #[inline]
    fn has_binding(&self, name: &JsString) -> bool {
        self.has_own_binding(name) || self.capture_binding_alias(name).is_some()
    }

    /// Tasklist 2.3: whether this capture context carries a certified body's
    /// captured `this` (the reserved binding). An env-path arrow's lexical
    /// `this` resolves through it.
    fn has_captured_this(&self) -> bool {
        self.has_own_binding(&crate::ir::captured_this_name())
    }

    /// C6-3: whether this capture context carries a certified body's lexical
    /// `new.target` for its env-path arrows.
    fn has_captured_new_target(&self) -> bool {
        self.has_own_binding(&crate::ir::captured_new_target_name())
    }

    fn captured_new_target_value(&self) -> Result<Value, JsError> {
        self.get_binding_value(&crate::ir::captured_new_target_name(), true)
    }

    /// The captured-`this` value of a capture context (see
    /// [`DeclarativeEnv::has_captured_this`]); the certified body initialized
    /// the binding at entry, so a missing/undefined state is an internal
    /// error.
    fn captured_this_value(&self) -> Result<Value, JsError> {
        self.get_binding_value(&crate::ir::captured_this_name(), true)
    }

    fn create_mutable_binding(&self, name: &JsString, deletable: bool) -> Result<(), JsError> {
        self.materialize_shared();
        if self.has_own_binding(name) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("Binding {:?} already exists", name.to_string_lossy()),
            ));
        }
        let position = {
            let mut bindings = self.bindings.borrow_mut();
            let position = bindings.len();
            bindings.push((
                name.clone(),
                Binding {
                    value: None,
                    mutable: true,
                    strict: false,
                    deletable,
                    indirect: None,
                    parameter: false,
                },
            ));
            position
        };
        self.note_binding_pushed(name, position);
        Ok(())
    }

    fn create_immutable_binding(&self, name: &JsString, strict: bool) -> Result<(), JsError> {
        self.materialize_shared();
        if self.has_own_binding(name) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("Binding {:?} already exists", name.to_string_lossy()),
            ));
        }
        let position = {
            let mut bindings = self.bindings.borrow_mut();
            let position = bindings.len();
            bindings.push((
                name.clone(),
                Binding {
                    value: None,
                    mutable: false,
                    strict,
                    deletable: false,
                    indirect: None,
                    parameter: false,
                },
            ));
            position
        };
        self.note_binding_pushed(name, position);
        Ok(())
    }

    /// Push a fully-initialized mutable binding in ONE step (the per-iteration
    /// env copy). The environment was JUST created empty, so the duplicate
    /// scan (`create_mutable_binding`) and the re-find (`initialize_binding`)
    /// are both redundant — one borrow + push leaves exactly the Binding the
    /// two-step form would. `deletable`/`strict`/`parameter` mirror the
    /// per-iteration creator's arguments.
    pub fn push_initialized_binding(&self, name: &JsString, value: Value) {
        self.materialize_shared();
        let position = {
            let mut bindings = self.bindings.borrow_mut();
            let position = bindings.len();
            bindings.push((
                name.clone(),
                Binding {
                    value: Some(value),
                    mutable: true,
                    strict: false,
                    deletable: false,
                    indirect: None,
                    parameter: false,
                },
            ));
            position
        };
        self.note_binding_pushed(name, position);
    }

    fn initialize_binding(&self, name: &JsString, value: Value) -> Result<(), JsError> {
        if !self.has_own_binding(name)
            && let Some(reserved) = self.capture_binding_alias(name)
        {
            return self.initialize_binding(&reserved, value);
        }
        if let Some(shared) = self.shared.get() {
            let Some(index) = shared.index_of(name) else {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!("Binding {:?} does not exist", name.to_string_lossy()),
                ));
            };
            // SAFETY: as `slot_value`.
            unsafe { *self.slots.get().add(index) = value };
            return Ok(());
        }
        let mut bindings = self.bindings.borrow_mut();
        let Some(index) = self.index_position(&bindings, name) else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!("Binding {:?} does not exist", name.to_string_lossy()),
            ));
        };
        bindings[index].1.value = Some(value);
        Ok(())
    }

    fn set_mutable_binding(
        &self,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<(), JsError> {
        if !self.has_own_binding(name)
            && let Some(reserved) = self.capture_binding_alias(name)
        {
            return self.set_mutable_binding(&reserved, value, strict);
        }
        if let Some(shared) = self.shared.get() {
            let Some(index) = shared.index_of(name) else {
                // spec step 1: sloppy code creates the missing binding.
                if strict {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        format!("{:?} is not defined", name.to_string_lossy()),
                    ));
                }
                self.create_mutable_binding(name, true)?;
                return self.initialize_binding(name, value);
            };
            let entry = &shared.entries[index];
            // SAFETY: as `slot_value`.
            let current = unsafe { *self.slots.get().add(index) };
            if current.is_uninitialized() {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!(
                        "Cannot access {:?} before initialization",
                        name.to_string_lossy()
                    ),
                ));
            }
            return if entry.mutable {
                // SAFETY: as `slot_value`.
                unsafe { *self.slots.get().add(index) = value };
                Ok(())
            } else if strict || entry.strict {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    format!(
                        "Assignment to constant variable {:?}",
                        name.to_string_lossy()
                    ),
                ))
            } else {
                Ok(())
            };
        }
        let mut bindings = self.bindings.borrow_mut();
        let Some(index) = self.index_position(&bindings, name) else {
            drop(bindings);
            // spec step 1: sloppy code creates the missing binding.
            if strict {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!("{:?} is not defined", name.to_string_lossy()),
                ));
            }
            self.create_mutable_binding(name, true)?;
            return self.initialize_binding(name, value);
        };
        let binding = &mut bindings[index].1;
        // spec step 2: a strict binding forces strict semantics.
        let strict = strict || binding.strict;
        if binding.value.is_none() {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!(
                    "Cannot access {:?} before initialization",
                    name.to_string_lossy()
                ),
            ));
        }
        if binding.mutable {
            binding.value = Some(value);
        } else if strict {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!(
                    "Assignment to constant variable {:?}",
                    name.to_string_lossy()
                ),
            ));
        }
        Ok(())
    }

    /// The index of `name` in the binding vector, for the global-value cell's
    /// declarative fast path. The global env bumps its generation on every
    /// binding mutation (create/init/set/delete), so a cached index is only
    /// used while its cell's generation is current; a delete shifts the
    /// vector and therefore invalidates the cell.
    #[inline]
    pub fn index_of(&self, name: &JsString) -> Option<usize> {
        if let Some(shared) = self.shared.get() {
            return shared.index_of(name);
        }
        self.dynamic_index_of(name)
    }

    /// Write the binding at a cached index. `None` means the shape moved (the
    /// index now holds another name, or the binding became indirect) and the
    /// caller must resolve; a TDZ or strict-const write returns the same error
    /// the name-keyed path would. `Some(value)` is the binding's value after
    /// the call — the old value when an immutable binding silently ignores a
    /// sloppy write — so the caller mirrors its cell with what is actually
    /// stored.
    pub fn set_value_at(
        &self,
        index: usize,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<Option<Value>, JsError> {
        if let Some(shared) = self.shared.get() {
            let Some(entry) = shared.entries.get(index) else {
                return Ok(None);
            };
            if entry.name != *name {
                return Ok(None);
            }
            // SAFETY: as `slot_value`.
            let current = unsafe { *self.slots.get().add(index) };
            if current.is_uninitialized() {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!(
                        "Cannot access {:?} before initialization",
                        name.to_string_lossy()
                    ),
                ));
            }
            return if entry.mutable {
                // SAFETY: as `slot_value`.
                unsafe { *self.slots.get().add(index) = value };
                Ok(Some(value))
            } else if strict || entry.strict {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    format!(
                        "Assignment to constant variable {:?}",
                        name.to_string_lossy()
                    ),
                ))
            } else {
                Ok(Some(current))
            };
        }
        let mut bindings = self.bindings.borrow_mut();
        let Some((stored_name, binding)) = bindings.get_mut(index) else {
            return Ok(None);
        };
        if stored_name != name || binding.indirect.is_some() {
            return Ok(None);
        }
        let strict = strict || binding.strict;
        let Some(current) = binding.value else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!(
                    "Cannot access {:?} before initialization",
                    name.to_string_lossy()
                ),
            ));
        };
        if binding.mutable {
            binding.value = Some(value);
            Ok(Some(value))
        } else {
            if strict {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    format!(
                        "Assignment to constant variable {:?}",
                        name.to_string_lossy()
                    ),
                ));
            }
            Ok(Some(current))
        }
    }

    fn get_binding_value(&self, name: &JsString, _strict: bool) -> Result<Value, JsError> {
        if !self.has_own_binding(name)
            && let Some(reserved) = self.capture_binding_alias(name)
        {
            return self.get_binding_value(&reserved, _strict);
        }
        if let Some(shared) = self.shared.get() {
            let Some(index) = shared.index_of(name) else {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!("{:?} is not defined", name.to_string_lossy()),
                ));
            };
            // SAFETY: as `slot_value`.
            let value = unsafe { *self.slots.get().add(index) };
            if value.is_uninitialized() {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!(
                        "Cannot access {:?} before initialization",
                        name.to_string_lossy()
                    ),
                ));
            }
            return Ok(value);
        }
        let bindings = self.bindings.borrow();
        let Some(position) = self.index_position(&bindings, name) else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!("{:?} is not defined", name.to_string_lossy()),
            ));
        };
        let binding = &bindings[position];
        if let Some(indirect) = &binding.1.indirect {
            return indirect.0.get_binding_value(&indirect.1, true);
        }
        match &binding.1.value {
            Some(v) => Ok(*v),
            None => Err(JsError::new(
                ErrorKind::ReferenceError,
                format!(
                    "Cannot access {:?} before initialization",
                    name.to_string_lossy()
                ),
            )),
        }
    }

    fn delete_binding(&self, name: &JsString) -> Result<bool, JsError> {
        let resolved = if self.has_own_binding(name) {
            None
        } else {
            self.capture_binding_alias(name)
        };
        let name = resolved.as_ref().unwrap_or(name);
        self.materialize_shared();
        let mut bindings = self.bindings.borrow_mut();
        let Some(index) = self.index_position(&bindings, name) else {
            return Ok(true);
        };
        if !bindings[index].1.deletable {
            return Ok(false);
        }
        bindings.remove(index);
        self.invalidate_name_index();
        Ok(true)
    }

    /// CreateImportBinding (spec 9.2.5.2): an initialized immutable indirect
    /// binding that reads through to `target_name` in `target`. The value slot
    /// is marked initialized so writes report the immutable TypeError rather
    /// than a TDZ ReferenceError; reads always go through `indirect`.
    fn create_import_binding(
        &self,
        name: &JsString,
        target: EnvRef,
        target_name: &JsString,
    ) -> Result<(), JsError> {
        self.materialize_shared();
        if self.has_own_binding(name) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("Binding {:?} already exists", name.to_string_lossy()),
            ));
        }
        let position = {
            let mut bindings = self.bindings.borrow_mut();
            let position = bindings.len();
            bindings.push((
                name.clone(),
                Binding {
                    value: Some(Value::Undefined),
                    mutable: false,
                    strict: true,
                    deletable: false,
                    indirect: Some(Box::new((target, target_name.clone()))),
                    parameter: false,
                },
            ));
            position
        };
        self.note_binding_pushed(name, position);
        Ok(())
    }
}

/// An Object Environment Record (spec 9.2.3).
#[derive(Debug)]
pub struct ObjectEnv {
    pub outer: Option<EnvRef>,
    pub binding_object: Handle<JsObject>,
    pub is_with: bool,
}

impl ObjectEnv {
    pub fn new(binding_object: Handle<JsObject>, is_with: bool, outer: Option<EnvRef>) -> Self {
        Self {
            outer,
            binding_object,
            is_with,
        }
    }

    fn has_binding(&self, name: &JsString) -> Result<bool, JsError> {
        if !self.binding_object.has_property(name)? {
            return Ok(false);
        }
        if !self.is_with {
            return Ok(true);
        }
        // spec 9.2.3.1 steps 4-9: `with` bindings are blocked when the
        // binding object's %Symbol.unscopables% property maps the name to a
        // truthy value.
        let unscopables_key = PropertyKey::Symbol(crux::symbol::unscopables());
        let unscopables = self.binding_object.get_key(&unscopables_key)?;
        if let ValueKind::Object(unscopables_obj) = unscopables.kind()
            && crux::convert::to_boolean(&unscopables_obj.get(name)?)
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn create_mutable_binding(&self, name: &JsString, deletable: bool) -> Result<(), JsError> {
        let desc = PropertyDescriptor {
            value: Some(Value::Undefined),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(true),
            configurable: Some(deletable),
        };
        self.binding_object.define_property_or_throw(name, &desc)
    }

    fn create_immutable_binding(&self, _name: &JsString, _strict: bool) -> Result<(), JsError> {
        // spec: never used within this specification.
        Err(JsError::new(
            ErrorKind::TypeError,
            "Object environment records cannot create immutable bindings".into(),
        ))
    }

    fn initialize_binding(&self, name: &JsString, value: Value) -> Result<(), JsError> {
        self.set_mutable_binding(name, value, false)
    }

    fn set_mutable_binding(
        &self,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<(), JsError> {
        if !self.binding_object.has_property(name)? && strict {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!("{:?} is not defined", name.to_string_lossy()),
            ));
        }
        self.binding_object.set(name, value, strict)?;
        Ok(())
    }

    fn get_binding_value(&self, name: &JsString, strict: bool) -> Result<Value, JsError> {
        if !self.binding_object.has_property(name)? {
            if strict {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    format!("{:?} is not defined", name.to_string_lossy()),
                ));
            }
            return Ok(Value::Undefined);
        }
        self.binding_object.get(name)
    }

    fn delete_binding(&self, name: &JsString) -> Result<bool, JsError> {
        self.binding_object.delete(name)
    }

    fn with_base_object(&self) -> Value {
        if self.is_with {
            Value::Object(self.binding_object)
        } else {
            Value::Undefined
        }
    }
}

/// The `this` binding state of a Function Environment Record (spec 9.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThisBindingStatus {
    Lexical,
    Uninitialized,
    Initialized,
}

/// A Function Environment Record (spec 9.2.4): a Declarative record plus the
/// `this`/`super`/`new.target` state of one invocation.
#[derive(Debug)]
pub struct FunctionEnv {
    pub declarative: DeclarativeEnv,
    /// `[[FunctionObject]]`: the function this invocation is running, which is
    /// what `super` resolves the home object through. A cell because a snapshot
    /// reader fills it once the function that owns the record exists.
    pub function_object: Cell<Value>,
    pub this_value: RefCell<Value>,
    pub this_binding_status: Cell<ThisBindingStatus>,
    /// `[[NewTarget]]`: what `new.target` answers. Also filled by a reader.
    pub new_target: Cell<Value>,
}

impl FunctionEnv {
    pub fn new(
        outer: Option<EnvRef>,
        function_object: Value,
        new_target: Value,
        lexical_this: bool,
    ) -> Self {
        let status = if lexical_this {
            ThisBindingStatus::Lexical
        } else {
            ThisBindingStatus::Uninitialized
        };
        Self {
            declarative: DeclarativeEnv::new(outer),
            function_object: Cell::new(function_object),
            this_value: RefCell::new(Value::Undefined),
            this_binding_status: Cell::new(status),
            new_target: Cell::new(new_target),
        }
    }

    fn has_this_binding(&self) -> bool {
        self.this_binding_status.get() != ThisBindingStatus::Lexical
    }

    fn get_this_binding(&self) -> Result<Value, JsError> {
        if self.this_binding_status.get() == ThisBindingStatus::Uninitialized {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access 'this' before initialization".into(),
            ));
        }
        Ok(*self.this_value.borrow())
    }

    fn has_super_binding(&self, agent: &Agent) -> bool {
        self.this_binding_status.get() != ThisBindingStatus::Lexical
            && self.function_object_has_home_object(agent)
    }

    fn function_object_has_home_object(&self, agent: &Agent) -> bool {
        // spec 9.2.1.10: `[[FunctionObject]].[[HomeObject]]` is not
        // *undefined* — the function was defined as a method.
        let ValueKind::Function(function) = self.function_object.get().kind() else {
            return false;
        };
        agent
            .ecma_function(&function.id())
            .is_some_and(|data| data.home_object.is_some())
    }

    fn bind_this_value(&self, value: Value) -> Result<(), JsError> {
        debug_assert!(self.this_binding_status.get() != ThisBindingStatus::Lexical);
        if self.this_binding_status.get() == ThisBindingStatus::Initialized {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "this binding is already initialized".into(),
            ));
        }
        *self.this_value.borrow_mut() = value;
        self.this_binding_status.set(ThisBindingStatus::Initialized);
        Ok(())
    }
}

/// A Global Environment Record (spec 9.2.6): an object record over the
/// global object plus a declarative record for lexical bindings.
#[derive(Debug)]
pub struct GlobalEnv {
    pub object: Handle<JsObject>,
    pub global_this: Handle<JsObject>,
    pub declarative: DeclarativeEnv,
}

impl GlobalEnv {
    pub fn new(object: Handle<JsObject>, global_this: Handle<JsObject>) -> Self {
        Self {
            object,
            global_this,
            declarative: DeclarativeEnv::new(None),
        }
    }

    /// A declarative binding change alters what a name resolves to without
    /// touching the global object, and the JIT's global-value cell validates a
    /// cached read against the object's generation alone — so every mutation of
    /// the declarative record bumps it.
    fn bump_declarative_generation(&self) {
        self.object.bump_generation();
    }

    fn has_binding(&self, name: &JsString) -> Result<bool, JsError> {
        Ok(self.declarative.has_binding(name) || self.object.has_property(name)?)
    }

    fn create_mutable_binding(&self, name: &JsString, deletable: bool) -> Result<(), JsError> {
        if self.declarative.has_binding(name) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("Binding {:?} already exists", name.to_string_lossy()),
            ));
        }
        self.declarative.create_mutable_binding(name, deletable)?;
        self.bump_declarative_generation();
        Ok(())
    }

    fn create_immutable_binding(&self, name: &JsString, strict: bool) -> Result<(), JsError> {
        if self.declarative.has_binding(name) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!("Binding {:?} already exists", name.to_string_lossy()),
            ));
        }
        self.declarative.create_immutable_binding(name, strict)?;
        self.bump_declarative_generation();
        Ok(())
    }

    fn initialize_binding(&self, name: &JsString, value: Value) -> Result<(), JsError> {
        if self.declarative.has_binding(name) {
            self.declarative.initialize_binding(name, value)?;
            self.bump_declarative_generation();
            return Ok(());
        }
        self.object.set(name, value, false)?;
        Ok(())
    }

    fn set_mutable_binding(
        &self,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<(), JsError> {
        if self.declarative.has_binding(name) {
            self.declarative.set_mutable_binding(name, value, strict)?;
            self.bump_declarative_generation();
            return Ok(());
        }
        // spec 9.2.6.5 steps 2.b-c: a write to a global property that no
        // longer exists (e.g. a getter deleted it) throws a ReferenceError
        // in strict mode instead of recreating the property.
        if !self.object.has_property(name)? && strict {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!("{:?} is not defined", name.to_string_lossy()),
            ));
        }
        self.object.set(name, value, strict)?;
        Ok(())
    }

    fn get_binding_value(&self, name: &JsString, strict: bool) -> Result<Value, JsError> {
        if self.declarative.has_binding(name) {
            return self.declarative.get_binding_value(name, strict);
        }
        // Sloppy mode reads an absent global as *undefined*; strict mode
        // needs to distinguish an actual `undefined` property from a missing
        // binding. [[Get]] includes the prototype chain, so one lookup serves
        // the found case (spec 9.2.6.4).
        let value = self.object.get(name)?;
        if strict && value.is_undefined() && !self.object.has_property(name)? {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                format!("{:?} is not defined", name.to_string_lossy()),
            ));
        }
        Ok(value)
    }

    fn delete_binding(&self, name: &JsString) -> Result<bool, JsError> {
        if self.declarative.has_binding(name) {
            let deleted = self.declarative.delete_binding(name)?;
            self.bump_declarative_generation();
            return Ok(deleted);
        }
        if self.object.has_own_property(name)? {
            return self.object.delete(name);
        }
        Ok(true)
    }

    /// spec 9.2.6.7 HasRestrictedGlobalProperty.
    fn has_restricted_global_property(&self, name: &JsString) -> Result<bool, JsError> {
        match self.object.get_own_property(name)? {
            Some(prop) => Ok(!prop.configurable),
            None => Ok(false),
        }
    }

    /// spec 9.2.6.8 CanDeclareGlobalVar.
    fn can_declare_global_var(&self, name: &JsString) -> Result<bool, JsError> {
        Ok(self.object.has_own_property(name)? || self.object.is_extensible()?)
    }

    /// spec 9.2.6.9 CanDeclareGlobalFunction.
    fn can_declare_global_function(&self, name: &JsString) -> Result<bool, JsError> {
        match self.object.get_own_property(name)? {
            None => Ok(self.object.is_extensible()?),
            // spec 9.2.6.9: a configurable property (data OR accessor) is
            // always redeclarable; otherwise only a writable+enumerable data
            // property is. The accessor case must not short-circuit to false —
            // `function acc1(){}` over a configurable global accessor must
            // replace it with a data property.
            Some(prop) => {
                Ok(prop.configurable || (prop.writable() == Some(true) && prop.enumerable))
            }
        }
    }

    /// spec 9.2.6.10 CreateGlobalVarBinding.
    fn create_global_var_binding(&self, name: &JsString, deletable: bool) -> Result<(), JsError> {
        if !self.object.has_own_property(name)? && self.object.is_extensible()? {
            let desc = PropertyDescriptor {
                value: Some(Value::Undefined),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(true),
                configurable: Some(deletable),
            };
            self.object.define_property_or_throw(name, &desc)?;
        }
        Ok(())
    }

    /// spec 9.2.6.11 CreateGlobalFunctionBinding.
    fn create_global_function_binding(
        &self,
        name: &JsString,
        value: Value,
        deletable: bool,
    ) -> Result<(), JsError> {
        let existing = self.object.get_own_property(name)?;
        let desc = match existing {
            None => PropertyDescriptor {
                value: Some(value),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(true),
                configurable: Some(deletable),
            },
            Some(prop) if prop.configurable => PropertyDescriptor {
                value: Some(value),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(true),
                configurable: Some(deletable),
            },
            Some(_) => PropertyDescriptor {
                value: Some(value),
                writable: None,
                get: None,
                set: None,
                enumerable: None,
                configurable: None,
            },
        };
        self.object.define_property_or_throw(name, &desc)?;
        self.object.set(name, value, false)?;
        Ok(())
    }
}

/// A Module Environment Record (spec 9.2.5): a Declarative record with
/// immutable indirect import bindings. Modules themselves are Phase 7.
#[derive(Debug)]
pub struct ModuleEnv {
    pub declarative: DeclarativeEnv,
}

impl ModuleEnv {
    pub fn new(outer: Option<EnvRef>) -> Self {
        Self {
            declarative: DeclarativeEnv::new(outer),
        }
    }
}

/// A fixed-shape declarative environment initialized from explicit values.
/// Used for a fresh per-evaluation catch binding, whose value comes from the
/// thrown value rather than from an existing environment copy.
pub fn new_initialized_environment(
    outer: Option<EnvRef>,
    names: &[JsString],
    values: &[Value],
) -> EnvRef {
    let shared = Handle::new(EnvNames::from_names(names));
    new_fixed_environment(outer, shared, |index| {
        values.get(index).copied().unwrap_or(Value::Undefined)
    })
}

/// NewDeclarativeEnvironment (spec 9.2.2.1).
pub fn new_declarative_environment(outer: Option<EnvRef>) -> EnvRef {
    Handle::new(EnvRecord::Declarative(DeclarativeEnv::new(outer)))
}

/// A per-iteration environment (spec 14.7.4.3): a fresh record whose slots
/// hold `names` copied from `source`, sharing the names table with every other
/// copy of the same loop head.
///
/// One arena slot holds the record and its values, and every copy after the
/// first only carries a handle to the names — no `Vec`, no per-binding name
/// clone, and no linear name scan per binding. The values are read through the
/// record's `slots` cursor, so a certified body's static context-chain read is
/// one indexed load.
pub fn new_per_iteration_environment(
    outer: Option<EnvRef>,
    source: &EnvRef,
    names: &[JsString],
) -> Result<EnvRef, JsError> {
    let shared = match &**source {
        EnvRecord::Declarative(declarative) => declarative.shared_names(),
        _ => None,
    }
    .filter(|shared| shared.per_iteration && shared.len() == names.len())
    .unwrap_or_else(|| Handle::new(EnvNames::from_names(names)));

    let bytes = names.len().saturating_mul(std::mem::size_of::<Value>());
    let mut failure = None;
    // SAFETY: the initializer writes every field of the record and fills every
    // slot before the handle can escape. The run starts at the TDZ sentinel
    // (which traces as nothing), so a copy aborted by a lookup error still
    // leaves a well-formed box for the collection the allocation itself runs.
    let env: EnvRef = unsafe {
        Handle::with_tail(
            bytes,
            std::mem::align_of::<Value>(),
            |payload: *mut EnvRecord, tail| {
                let run = tail as *mut Value;
                for index in 0..names.len() {
                    run.add(index).write(Value::uninitialized());
                }
                let declarative = DeclarativeEnv::new(outer);
                declarative.shared.set(Some(shared));
                declarative.slots.set(run);
                declarative.run_len.set(names.len() as u32);
                payload.write(EnvRecord::Declarative(declarative));
                for (index, name) in names.iter().enumerate() {
                    // A source binding still in the TDZ copies as TDZ: a
                    // for-of/in head's first per-iteration env is created
                    // before its destructuring bind initializes the names, so
                    // a default referring to a not-yet-bound name must throw
                    // instead of seeing undefined. An initialized binding
                    // copies its value.
                    let copied = match &**source {
                        EnvRecord::Declarative(declarative) => {
                            if let Some(shared) = declarative.shared.get() {
                                shared.index_of(name).map(|position| {
                                    // SAFETY: as `slot_value`; the source
                                    // record's run is live for its lifetime.
                                    let value = *declarative.slots.get().add(position);
                                    (!value.is_uninitialized()).then_some(value)
                                })
                            } else {
                                let bindings = declarative.bindings.borrow();
                                declarative
                                    .index_position(&bindings, name)
                                    .map(|position| bindings[position].1.value)
                            }
                        }
                        _ => None,
                    };
                    match copied {
                        Some(Some(value)) => run.add(index).write(value),
                        Some(None) => {}
                        None => match source.get_binding_value(name, false) {
                            Ok(value) => run.add(index).write(value),
                            Err(error) => {
                                failure = Some(error);
                                break;
                            }
                        },
                    }
                }
            },
        )
    };
    match failure {
        Some(error) => Err(error),
        None => Ok(env),
    }
}

/// A declarative environment whose shape is fixed when it is built: one arena
/// slot holds the record and its values, and the names/flags live in a table
/// shared with every record of the same shape. The certified path's capture
/// context is built this way, so a slot read is one indexed load instead of a
/// `Vec` deref into an 80-byte `(name, Binding)` entry.
///
/// `value_at` runs inside the allocation and must not allocate: the heap is
/// already borrowed (a `Handle::new` there re-enters the heap and panics).
pub fn new_fixed_environment(
    outer: Option<EnvRef>,
    shared: Handle<EnvNames>,
    value_at: impl Fn(usize) -> Value,
) -> EnvRef {
    let bytes = shared.len().saturating_mul(std::mem::size_of::<Value>());
    // SAFETY: the initializer writes every field of the record and fills every
    // slot (starting at the TDZ sentinel, which traces as nothing) before the
    // handle can escape, so the collection the allocation itself may run sees a
    // well-formed box. `shared.len()` is the record's slot count for life.
    unsafe {
        Handle::with_tail(
            bytes,
            std::mem::align_of::<Value>(),
            |payload: *mut EnvRecord, tail| {
                let run = tail as *mut Value;
                for index in 0..shared.len() {
                    run.add(index).write(Value::uninitialized());
                }
                let declarative = DeclarativeEnv::new(outer);
                declarative.shared.set(Some(shared));
                declarative.slots.set(run);
                declarative.run_len.set(shared.len() as u32);
                payload.write(EnvRecord::Declarative(declarative));
                for index in 0..shared.len() {
                    run.add(index).write(value_at(index));
                }
            },
        )
    }
}

/// NewObjectEnvironment (spec 9.2.3.1).
pub fn new_object_environment(
    object: Handle<JsObject>,
    is_with: bool,
    outer: Option<EnvRef>,
) -> EnvRef {
    Handle::new(EnvRecord::Object(ObjectEnv::new(object, is_with, outer)))
}

/// NewFunctionEnvironment (spec 9.2.4.1). `lexical_this` marks arrow
/// functions: their environment records have no `this` binding.
pub fn new_function_environment(
    outer: Option<EnvRef>,
    function_object: Value,
    new_target: Value,
    lexical_this: bool,
) -> EnvRef {
    Handle::new(EnvRecord::Function(FunctionEnv::new(
        outer,
        function_object,
        new_target,
        lexical_this,
    )))
}

/// NewGlobalEnvironment (spec 9.2.6.1).
pub fn new_global_environment(object: Handle<JsObject>, this_value: Handle<JsObject>) -> EnvRef {
    Handle::new(EnvRecord::Global(GlobalEnv::new(object, this_value)))
}

/// NewModuleEnvironment (spec 9.2.5.1).
pub fn new_module_environment(outer: Option<EnvRef>) -> EnvRef {
    Handle::new(EnvRecord::Module(ModuleEnv::new(outer)))
}

/// CreateImportBinding on a Module Environment Record (spec 9.2.5.2).
pub fn create_import_binding(
    env: &EnvRef,
    name: &JsString,
    target: EnvRef,
    target_name: &JsString,
) -> Result<(), JsError> {
    match &**env {
        EnvRecord::Module(m) => m
            .declarative
            .create_import_binding(name, target, target_name),
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "Not a module environment record".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> JsString {
        JsString::from_utf8(text)
    }

    #[test]
    fn global_declarative_changes_bump_the_global_object_generation() {
        // The JIT's global-value cell validates a cached read against the global
        // object's generation alone, and a declarative binding changes what a
        // name resolves to without touching the object — so every declarative
        // mutation has to move the generation, or a warmed cell would keep
        // serving the pre-change value.
        let object = JsObject::ordinary_object_create(None);
        let global = GlobalEnv::new(object, object);
        let mut generation = object.generation();
        global.create_mutable_binding(&name("px"), true).unwrap();
        assert_ne!(object.generation(), generation, "creating bumps it");
        generation = object.generation();
        global
            .initialize_binding(&name("px"), Value::Number(1.0))
            .unwrap();
        assert_ne!(object.generation(), generation, "initializing bumps it");
        generation = object.generation();
        global
            .set_mutable_binding(&name("px"), Value::Number(2.0), false)
            .unwrap();
        assert_ne!(object.generation(), generation, "a write bumps it");
        generation = object.generation();
        assert!(global.delete_binding(&name("px")).unwrap());
        assert_ne!(object.generation(), generation, "deleting bumps it");
        // An OBJECT-record binding still bumps through its own property write.
        generation = object.generation();
        global
            .initialize_binding(&name("py"), Value::Number(3.0))
            .unwrap();
        assert_ne!(
            object.generation(),
            generation,
            "an object binding bumps it"
        );
    }

    fn declarative() -> EnvRef {
        new_declarative_environment(None)
    }

    #[test]
    fn declarative_binding_lifecycle() {
        let env = declarative();
        assert!(!env.has_binding(&name("x")).unwrap());
        env.create_mutable_binding(&name("x"), false).unwrap();
        assert!(env.has_binding(&name("x")).unwrap());
        // Uninitialized: TDZ on read.
        assert!(env.get_binding_value(&name("x"), true).is_err());
        env.initialize_binding(&name("x"), Value::Number(1.0))
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("x"), true).unwrap(),
            Value::Number(1.0)
        );
        env.set_mutable_binding(&name("x"), Value::Number(2.0), true)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("x"), true).unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn immutable_binding_rejects_writes_in_strict() {
        let env = declarative();
        // A strict immutable binding (like `const`) throws in any mode.
        env.create_immutable_binding(&name("c"), true).unwrap();
        env.initialize_binding(&name("c"), Value::Number(1.0))
            .unwrap();
        assert!(
            env.set_mutable_binding(&name("c"), Value::Number(2.0), true)
                .is_err()
        );
        assert!(
            env.set_mutable_binding(&name("c"), Value::Number(2.0), false)
                .is_err()
        );
        assert_eq!(
            env.get_binding_value(&name("c"), true).unwrap(),
            Value::Number(1.0)
        );

        // A non-strict immutable binding is silently ignored in sloppy mode.
        let env = declarative();
        env.create_immutable_binding(&name("d"), false).unwrap();
        env.initialize_binding(&name("d"), Value::Number(1.0))
            .unwrap();
        env.set_mutable_binding(&name("d"), Value::Number(2.0), false)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("d"), true).unwrap(),
            Value::Number(1.0)
        );
        assert!(
            env.set_mutable_binding(&name("d"), Value::Number(2.0), true)
                .is_err()
        );
    }

    #[test]
    fn sloppy_set_creates_missing_binding() {
        let env = declarative();
        env.set_mutable_binding(&name("x"), Value::Number(3.0), false)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("x"), false).unwrap(),
            Value::Number(3.0)
        );
        // ...but strict mode reports it as undefined.
        let strict_env = declarative();
        assert!(
            strict_env
                .set_mutable_binding(&name("x"), Value::Number(3.0), true)
                .is_err()
        );
    }

    #[test]
    fn deletable_bindings_are_removable() {
        let env = declarative();
        env.create_mutable_binding(&name("a"), true).unwrap();
        env.create_mutable_binding(&name("b"), false).unwrap();
        assert!(env.delete_binding(&name("a")).unwrap());
        assert!(!env.has_binding(&name("a")).unwrap());
        assert!(!env.delete_binding(&name("b")).unwrap());
        assert!(env.has_binding(&name("b")).unwrap());
    }

    #[test]
    fn nested_environments_keep_their_own_bindings() {
        let outer = declarative();
        outer
            .create_mutable_binding(&name("outer_x"), false)
            .unwrap();
        outer
            .initialize_binding(&name("outer_x"), Value::Null)
            .unwrap();
        let inner = new_declarative_environment(Some(outer));
        inner
            .create_mutable_binding(&name("inner_x"), false)
            .unwrap();
        assert!(inner.has_binding(&name("inner_x")).unwrap());
        assert!(!inner.has_binding(&name("outer_x")).unwrap());
        assert!(
            inner
                .outer()
                .unwrap()
                .has_binding(&name("outer_x"))
                .unwrap()
        );
    }

    #[test]
    fn object_environment_binds_object_properties() {
        let obj = JsObject::ordinary_object_create(None);
        obj.create_data_property(&name("p"), Value::Number(5.0))
            .unwrap();
        let env = new_object_environment(obj, false, None);
        assert!(env.has_binding(&name("p")).unwrap());
        assert_eq!(
            env.get_binding_value(&name("p"), true).unwrap(),
            Value::Number(5.0)
        );
        env.set_mutable_binding(&name("p"), Value::Number(6.0), true)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("p"), true).unwrap(),
            Value::Number(6.0)
        );
        env.create_mutable_binding(&name("q"), true).unwrap();
        env.initialize_binding(&name("q"), Value::Number(7.0))
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("q"), true).unwrap(),
            Value::Number(7.0)
        );
    }

    #[test]
    fn with_environment_reports_binding_object() {
        let obj = JsObject::ordinary_object_create(None);
        let env = new_object_environment(obj, true, None);
        assert_eq!(env.with_base_object(), Value::Object(obj));
        let plain = new_object_environment(JsObject::ordinary_object_create(None), false, None);
        assert_eq!(plain.with_base_object(), Value::Undefined);
    }

    #[test]
    fn with_environment_respects_unscopables() {
        let obj = JsObject::ordinary_object_create(None);
        obj.create_data_property(&name("blocked"), Value::Number(1.0))
            .unwrap();
        obj.create_data_property(&name("visible"), Value::Number(2.0))
            .unwrap();
        // obj[Symbol.unscopables] = { blocked: true }.
        let unscopables = JsObject::ordinary_object_create(None);
        unscopables
            .create_data_property(&name("blocked"), Value::Boolean(true))
            .unwrap();
        let key = PropertyKey::Symbol(crux::symbol::unscopables());
        obj.create_data_property_key(&key, Value::Object(unscopables))
            .unwrap();

        let env = new_object_environment(obj, true, None);
        assert!(!env.has_binding(&name("blocked")).unwrap());
        assert!(env.has_binding(&name("visible")).unwrap());
        // A non-`with` environment ignores unscopables entirely.
        let plain_obj = JsObject::ordinary_object_create(None);
        plain_obj
            .create_data_property(&name("blocked"), Value::Number(3.0))
            .unwrap();
        plain_obj
            .create_data_property_key(&key, Value::Boolean(true))
            .unwrap();
        let plain = new_object_environment(plain_obj, false, None);
        assert!(plain.has_binding(&name("blocked")).unwrap());
    }

    #[test]
    fn global_environment_splits_lexical_and_object_bindings() {
        let global = JsObject::ordinary_object_create(None);
        let env = new_global_environment(global, global);
        assert!(env.has_this_binding());
        assert!(matches!(
            env.get_this_binding().unwrap().kind(),
            ValueKind::Object(_)
        ));
        // Lexical bindings go to the declarative record...
        env.create_mutable_binding(&name("let_x"), false).unwrap();
        env.initialize_binding(&name("let_x"), Value::Number(1.0))
            .unwrap();
        assert!(env.has_lexical_declaration(&name("let_x")));
        // ...and var bindings land on the global object.
        env.create_global_var_binding(&name("var_y"), false)
            .unwrap();
        assert!(!env.has_lexical_declaration(&name("var_y")));
        assert!(global.has_own_property(&name("var_y")).unwrap());
        assert_eq!(
            env.get_binding_value(&name("var_y"), true).unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn global_function_binding_defines_a_property() {
        let global = JsObject::ordinary_object_create(None);
        let env = new_global_environment(global, global);
        let fun = Value::Function(crux::Function::new(None));
        env.create_global_function_binding(&name("f"), fun, false)
            .unwrap();
        assert!(global.has_own_property(&name("f")).unwrap());
        assert_eq!(env.get_binding_value(&name("f"), true).unwrap(), fun);
    }

    #[test]
    fn restricted_global_property_blocks_lexical_shadowing() {
        let global = JsObject::ordinary_object_create(None);
        // Infinity-like: non-configurable own property.
        global
            .define_property(
                &name("Infinity"),
                &crux::PropertyDescriptor::none(Value::Number(f64::INFINITY)),
            )
            .unwrap();
        let env = new_global_environment(global, global);
        assert!(
            env.has_restricted_global_property(&name("Infinity"))
                .unwrap()
        );
        assert!(!env.has_restricted_global_property(&name("other")).unwrap());
    }

    #[test]
    fn module_environment_reads_through_indirect_bindings() {
        let target = declarative();
        target.create_mutable_binding(&name("real"), false).unwrap();
        target
            .initialize_binding(&name("real"), Value::Number(9.0))
            .unwrap();
        let module = new_module_environment(None);
        create_import_binding(&module, &name("alias"), target, &name("real")).unwrap();
        assert_eq!(
            module.get_binding_value(&name("alias"), true).unwrap(),
            Value::Number(9.0)
        );
        assert!(module.has_this_binding());
        assert_eq!(module.get_this_binding().unwrap(), Value::Undefined);
    }

    // ---- Phase 4 binding semantics: TDZ and global interactions ----

    #[test]
    fn tdz_read_errors_in_sloppy_mode_too() {
        // An uninitialized binding is a TDZ ReferenceError regardless of the
        // strict flag on GetBindingValue/SetMutableBinding (spec 9.2.1.5/6).
        let env = declarative();
        env.create_mutable_binding(&name("x"), false).unwrap();
        let err = env.get_binding_value(&name("x"), false).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ReferenceError);
        let err = env
            .set_mutable_binding(&name("x"), Value::Number(1.0), false)
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::ReferenceError);
        // ...and a sloppy write does not initialize the binding.
        assert!(env.get_binding_value(&name("x"), false).is_err());
    }

    #[test]
    fn global_lexical_binding_stays_off_the_object() {
        let global = JsObject::ordinary_object_create(None);
        let env = new_global_environment(global, global);
        env.create_mutable_binding(&name("let_y"), false).unwrap();
        env.initialize_binding(&name("let_y"), Value::Number(3.0))
            .unwrap();
        assert!(env.has_lexical_declaration(&name("let_y")));
        assert!(!global.has_own_property(&name("let_y")).unwrap());
        assert_eq!(
            env.get_binding_value(&name("let_y"), true).unwrap(),
            Value::Number(3.0)
        );
    }

    #[test]
    fn declared_binding_value_at_a_cached_index() {
        // The `StoreIdent` declarative fast path: the index is stable while
        // the generation is, a moved index falls back, and const semantics
        // match the name-keyed path.
        let global = JsObject::ordinary_object_create(None);
        let env = new_global_environment(global, global);
        env.create_mutable_binding(&name("m"), false).unwrap();
        env.initialize_binding(&name("m"), Value::Number(1.0))
            .unwrap();
        let EnvRecord::Global(global_env) = &*env else {
            panic!("a global environment")
        };
        let index = global_env
            .declarative
            .index_of(&name("m"))
            .expect("a binding index");
        assert_eq!(
            global_env
                .declarative
                .set_value_at(index, &name("m"), Value::Number(2.0), false)
                .unwrap(),
            Some(Value::Number(2.0))
        );
        assert_eq!(
            env.get_binding_value(&name("m"), true).unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            global_env
                .declarative
                .set_value_at(index + 1, &name("m"), Value::Number(3.0), false)
                .unwrap(),
            None,
            "a moved index falls back"
        );

        env.create_immutable_binding(&name("c"), false).unwrap();
        env.initialize_binding(&name("c"), Value::Number(4.0))
            .unwrap();
        let c_index = global_env
            .declarative
            .index_of(&name("c"))
            .expect("a binding index");
        assert_eq!(
            global_env
                .declarative
                .set_value_at(c_index, &name("c"), Value::Number(5.0), false)
                .unwrap(),
            Some(Value::Number(4.0)),
            "a sloppy const write is ignored and reports the stored value"
        );
        assert!(
            global_env
                .declarative
                .set_value_at(c_index, &name("c"), Value::Number(5.0), true)
                .is_err(),
            "a strict const write throws"
        );
    }

    #[test]
    fn redeclared_global_var_binding_is_a_noop() {
        // `var a; var a;` — the second declaration reuses the existing
        // object property instead of failing (spec 9.2.6.10).
        let global = JsObject::ordinary_object_create(None);
        let env = new_global_environment(global, global);
        env.create_global_var_binding(&name("a"), false).unwrap();
        assert!(global.has_own_property(&name("a")).unwrap());
        env.create_global_var_binding(&name("a"), false).unwrap();
        assert!(global.has_own_property(&name("a")).unwrap());
        assert_eq!(global.own_property_keys().unwrap().len(), 1);
    }

    fn fixed(entries: Vec<(&str, bool, bool)>, value_at: impl Fn(usize) -> Value) -> EnvRef {
        let entries: Vec<SlotName> = entries
            .into_iter()
            .map(|(text, mutable, strict)| SlotName {
                name: name(text),
                mutable,
                strict,
            })
            .collect();
        new_fixed_environment(None, Handle::new(EnvNames::fixed(entries)), value_at)
    }

    fn declarative_of(env: &EnvRef) -> &DeclarativeEnv {
        match &**env {
            EnvRecord::Declarative(declarative) => declarative,
            _ => unreachable!("a fixed-shape record is declarative"),
        }
    }

    #[test]
    fn a_fixed_shape_record_answers_slots_and_names_like_a_dynamic_one() {
        let env = fixed(
            vec![("a", true, false), ("b", false, true), ("c", true, false)],
            |index| match index {
                0 => Value::Number(1.0),
                1 => Value::Number(2.0),
                _ => Value::uninitialized(),
            },
        );
        // The slot run, including the TDZ sentinel and the out-of-bounds case.
        let d = declarative_of(&env);
        assert_eq!(d.slot_value(0), Some(Value::Number(1.0)));
        assert_eq!(d.slot_value(2), None);
        assert_eq!(d.slot_value(3), None);
        // The name-keyed API still answers (a nested env-path closure reads
        // through it).
        assert_eq!(
            env.get_binding_value(&name("a"), true).unwrap(),
            Value::Number(1.0)
        );
        assert!(env.get_binding_value(&name("c"), true).is_err());
        env.set_mutable_binding(&name("a"), Value::Number(5.0), true)
            .unwrap();
        assert_eq!(d.slot_value(0), Some(Value::Number(5.0)));
        // A `const` is created strict unconditionally, so a SLOPPY write still
        // throws and leaves the slot alone.
        assert!(
            env.set_mutable_binding(&name("b"), Value::Number(9.0), false)
                .is_err()
        );
        assert_eq!(d.slot_value(1), Some(Value::Number(2.0)));
        assert!(d.slot_mutable(0));
        assert!(!d.slot_mutable(1));
        assert_eq!(d.index_of(&name("c")), Some(2));
        assert_eq!(d.index_of(&name("z")), None);
        assert_eq!(d.binding_entries().len(), 3);
    }

    #[test]
    fn a_materialized_fixed_shape_record_abandons_its_run() {
        // The compiled context read re-loads the record's `slots` cursor on
        // every hit, so a structural change (which materializes the values back
        // into `bindings` and nulls the cursor) must miss.
        let env = fixed(vec![("a", true, false)], |_| Value::Number(1.0));
        let (cursor, len) = declarative_of(&env)
            .shared_run()
            .expect("a fixed shape has a run");
        assert_eq!(len, 1);
        assert!(!unsafe { (*cursor).get() }.is_null());
        env.create_mutable_binding(&name("b"), true).unwrap();
        let d = declarative_of(&env);
        assert_eq!(d.slot_value(0), Some(Value::Number(1.0)));
        assert_eq!(d.slot_value(1), None);
        assert!(unsafe { (*cursor).get() }.is_null());
        assert!(d.shared_run().is_none());
    }

    #[test]
    fn indexed_declarative_lookups_survive_structural_mutations() {
        let env = declarative();
        let names: Vec<JsString> = (0..12).map(|i| name(&format!("x{i}"))).collect();
        for n in &names {
            env.create_mutable_binding(n, false).unwrap();
        }
        for (i, n) in names.iter().enumerate() {
            env.initialize_binding(n, Value::Number(i as f64)).unwrap();
        }
        let d = declarative_of(&env);
        // Above the index threshold, every lookup goes through the index.
        for (i, n) in names.iter().enumerate() {
            assert!(env.has_binding(n).unwrap());
            assert_eq!(d.index_of(n), Some(i));
            assert_eq!(
                env.get_binding_value(n, true).unwrap(),
                Value::Number(i as f64)
            );
        }
        // Duplicate creates keep the original error kind and message.
        let err = env.create_mutable_binding(&name("x5"), true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::TypeError);
        assert_eq!(err.message, "Binding \"x5\" already exists");
        let err = env.create_immutable_binding(&name("x5"), true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::TypeError);
        assert_eq!(err.message, "Binding \"x5\" already exists");

        // Value writes and parameter flags do not change the shape.
        env.set_mutable_binding(&name("x7"), Value::Number(77.0), true)
            .unwrap();
        assert_eq!(d.index_of(&name("x7")), Some(7));
        assert_eq!(
            env.get_binding_value(&name("x7"), true).unwrap(),
            Value::Number(77.0)
        );
        env.mark_parameter(&name("x3"));
        assert!(env.is_parameter_binding(&name("x3")));
        assert_eq!(d.index_of(&name("x3")), Some(3));

        // Appending a binding keeps a live index in step.
        env.create_mutable_binding(&name("tail"), true).unwrap();
        env.initialize_binding(&name("tail"), Value::Number(100.0))
            .unwrap();
        assert_eq!(d.index_of(&name("tail")), Some(12));
        assert_eq!(
            env.get_binding_value(&name("tail"), true).unwrap(),
            Value::Number(100.0)
        );
        assert!(env.delete_binding(&name("tail")).unwrap());
        assert!(!env.has_binding(&name("tail")).unwrap());
        assert_eq!(d.index_of(&name("tail")), None);

        // Deleting from the middle shifts later slots; the index must rebuild
        // against the moved positions.
        let env2 = declarative();
        for n in &names {
            env2.create_mutable_binding(n, true).unwrap();
        }
        for (i, n) in names.iter().enumerate() {
            env2.initialize_binding(n, Value::Number(i as f64)).unwrap();
        }
        let d2 = declarative_of(&env2);
        assert_eq!(d2.index_of(&name("x5")), Some(5));
        assert!(env2.delete_binding(&name("x5")).unwrap());
        for (i, n) in names.iter().enumerate() {
            if i == 5 {
                assert!(!env2.has_binding(n).unwrap());
                assert_eq!(d2.index_of(n), None);
                continue;
            }
            let expected = if i < 5 { i } else { i - 1 };
            assert_eq!(d2.index_of(n), Some(expected));
            assert_eq!(
                env2.get_binding_value(n, true).unwrap(),
                Value::Number(i as f64)
            );
        }
    }

    #[test]
    fn indexed_errors_and_tdz_match_linear_semantics() {
        let env = declarative();
        for i in 0..9 {
            let n = name(&format!("x{i}"));
            env.create_mutable_binding(&n, false).unwrap();
            env.initialize_binding(&n, Value::Number(i as f64)).unwrap();
        }
        env.create_mutable_binding(&name("tdz"), true).unwrap();
        let err = env.get_binding_value(&name("tdz"), true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ReferenceError);
        assert_eq!(err.message, "Cannot access \"tdz\" before initialization");
        let err = env
            .set_mutable_binding(&name("tdz"), Value::Number(1.0), false)
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::ReferenceError);

        env.create_immutable_binding(&name("c"), false).unwrap();
        env.initialize_binding(&name("c"), Value::Number(1.0))
            .unwrap();
        env.set_mutable_binding(&name("c"), Value::Number(2.0), false)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("c"), true).unwrap(),
            Value::Number(1.0)
        );
        let err = env
            .set_mutable_binding(&name("c"), Value::Number(2.0), true)
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::TypeError);
        assert_eq!(err.message, "Assignment to constant variable \"c\"");
    }

    #[test]
    fn indexed_function_and_module_records_delegate_to_declarative() {
        let env = new_function_environment(None, Value::Undefined, Value::Undefined, false);
        for i in 0..10 {
            let n = name(&format!("p{i}"));
            env.create_mutable_binding(&n, i == 0).unwrap();
            env.initialize_binding(&n, Value::Number(i as f64)).unwrap();
        }
        let EnvRecord::Function(function) = &*env else {
            panic!("a function environment")
        };
        for i in 0..10 {
            let n = name(&format!("p{i}"));
            assert_eq!(function.declarative.index_of(&n), Some(i));
            assert_eq!(
                env.get_binding_value(&n, true).unwrap(),
                Value::Number(i as f64)
            );
        }
        env.set_mutable_binding(&name("p4"), Value::Number(40.0), true)
            .unwrap();
        assert_eq!(
            env.get_binding_value(&name("p4"), true).unwrap(),
            Value::Number(40.0)
        );
        assert!(env.delete_binding(&name("p0")).unwrap());
        assert_eq!(function.declarative.index_of(&name("p1")), Some(0));
        assert_eq!(
            env.get_binding_value(&name("p9"), true).unwrap(),
            Value::Number(9.0)
        );

        let module = new_module_environment(None);
        for i in 0..10 {
            let n = name(&format!("m{i}"));
            module.create_mutable_binding(&n, false).unwrap();
            module
                .initialize_binding(&n, Value::Number(i as f64))
                .unwrap();
        }
        let EnvRecord::Module(module_env) = &*module else {
            panic!("a module environment")
        };
        assert_eq!(module_env.declarative.index_of(&name("m7")), Some(7));
        assert_eq!(
            module.get_binding_value(&name("m7"), true).unwrap(),
            Value::Number(7.0)
        );
    }

    #[test]
    fn indexed_shared_env_names_serve_copies_and_materialize_cleanly() {
        let source = declarative();
        let names: Vec<JsString> = (0..10).map(|i| name(&format!("a{i}"))).collect();
        for (i, n) in names.iter().enumerate() {
            source.create_mutable_binding(n, false).unwrap();
            source
                .initialize_binding(n, Value::Number(i as f64))
                .unwrap();
        }
        let fixed_env = fixed_env_from_names(&names, |index| Value::Number(index as f64));
        for (i, n) in names.iter().enumerate() {
            assert!(fixed_env.has_binding(n).unwrap());
            assert_eq!(
                fixed_env.get_binding_value(n, true).unwrap(),
                Value::Number(i as f64)
            );
        }
        let fixed_decl = declarative_of(&fixed_env);
        assert_eq!(fixed_decl.index_of(&name("a5")), Some(5));
        // A structural mutation materializes the shared run into bindings.
        fixed_env
            .create_mutable_binding(&name("extra"), true)
            .unwrap();
        fixed_env
            .initialize_binding(&name("extra"), Value::Number(99.0))
            .unwrap();
        assert!(fixed_decl.shared_names().is_none());
        assert_eq!(
            fixed_env.get_binding_value(&name("a9"), true).unwrap(),
            Value::Number(9.0)
        );
        assert_eq!(fixed_decl.index_of(&name("extra")), Some(10));
        assert!(fixed_env.delete_binding(&name("extra")).unwrap());
        assert_eq!(fixed_decl.index_of(&name("extra")), None);
        assert_eq!(fixed_decl.index_of(&name("a0")), Some(0));

        // Per-iteration copies share the names table (and its lazy index).
        let iter_env = new_per_iteration_environment(None, &source, &names).unwrap();
        for (i, n) in names.iter().enumerate() {
            assert!(iter_env.has_binding(n).unwrap());
            assert_eq!(
                iter_env.get_binding_value(n, true).unwrap(),
                Value::Number(i as f64)
            );
        }
        let iter_decl = declarative_of(&iter_env);
        assert_eq!(iter_decl.index_of(&name("a7")), Some(7));
        let iter_env2 = new_per_iteration_environment(None, &iter_env, &names).unwrap();
        let iter_decl2 = declarative_of(&iter_env2);
        assert!(iter_decl.shared_names().is_some());
        assert!(iter_decl2.shared_names().is_some());
        iter_env
            .set_mutable_binding(&name("a2"), Value::Number(22.0), true)
            .unwrap();
        assert_eq!(
            iter_env.get_binding_value(&name("a2"), true).unwrap(),
            Value::Number(22.0)
        );
        assert_eq!(
            iter_env2.get_binding_value(&name("a2"), true).unwrap(),
            Value::Number(2.0)
        );
        iter_env
            .create_mutable_binding(&name("extra"), true)
            .unwrap();
        iter_env
            .initialize_binding(&name("extra"), Value::Number(99.0))
            .unwrap();
        assert!(iter_decl.shared_names().is_none());
        assert_eq!(
            iter_env.get_binding_value(&name("a9"), true).unwrap(),
            Value::Number(9.0)
        );
        assert_eq!(
            iter_env.get_binding_value(&name("extra"), true).unwrap(),
            Value::Number(99.0)
        );
        assert_eq!(iter_decl.index_of(&name("extra")), Some(10));
    }

    fn fixed_env_from_names(names: &[JsString], value_at: impl Fn(usize) -> Value) -> EnvRef {
        let entries: Vec<SlotName> = names
            .iter()
            .map(|n| SlotName {
                name: n.clone(),
                mutable: true,
                strict: false,
            })
            .collect();
        new_fixed_environment(None, Handle::new(EnvNames::fixed(entries)), value_at)
    }

    #[test]
    fn large_binding_set_uses_indexed_lookups() {
        let env = declarative();
        let count = 200;
        for i in 0..count {
            let n = name(&format!("binding_{i}"));
            env.create_mutable_binding(&n, false).unwrap();
            env.initialize_binding(&n, Value::Number(i as f64)).unwrap();
        }
        let d = declarative_of(&env);
        for i in 0..count {
            let n = name(&format!("binding_{i}"));
            assert_eq!(d.index_of(&n), Some(i));
            assert_eq!(
                env.get_binding_value(&n, true).unwrap(),
                Value::Number(i as f64)
            );
            env.set_mutable_binding(&n, Value::Number((i * 2) as f64), true)
                .unwrap();
        }
        assert!(!env.has_binding(&name("missing")).unwrap());
        assert_eq!(d.index_of(&name("missing")), None);
        env.create_immutable_binding(&name("const_large"), true)
            .unwrap();
        env.initialize_binding(&name("const_large"), Value::Number(1.0))
            .unwrap();
        let err = env
            .set_mutable_binding(&name("const_large"), Value::Number(2.0), false)
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::TypeError);
        assert_eq!(
            err.message,
            "Assignment to constant variable \"const_large\""
        );
    }

    #[test]
    fn lazy_indexes_do_not_inflate_environment_records() {
        // The index storage is lazy and off the per-record footprint: 80 is
        // the pre-index DeclarativeEnv size and EnvNames carries only a
        // pointer-sized boxed index slot.
        if std::mem::size_of::<usize>() == 8 {
            assert_eq!(std::mem::size_of::<DeclarativeEnv>(), 80);
            assert_eq!(std::mem::size_of::<EnvNames>(), 32);
        }

        // Small scopes never allocate the extras box for lookups or clears.
        let env = declarative();
        env.create_mutable_binding(&name("small"), true).unwrap();
        env.initialize_binding(&name("small"), Value::Number(1.0))
            .unwrap();
        assert!(env.has_binding(&name("small")).unwrap());
        assert_eq!(
            env.get_binding_value(&name("small"), true).unwrap(),
            Value::Number(1.0)
        );
        let d = declarative_of(&env);
        assert!(d.extras.borrow().is_none(), "small scopes stay compact");
        assert!(env.delete_binding(&name("small")).unwrap());
        d.invalidate_name_index();
        assert!(d.extras.borrow().is_none());

        // At the threshold the index lives in the lazily allocated extras box.
        let big = declarative();
        for i in 0..NAME_INDEX_THRESHOLD {
            let n = name(&format!("b{i}"));
            big.create_mutable_binding(&n, false).unwrap();
            big.initialize_binding(&n, Value::Number(i as f64)).unwrap();
        }
        let big_d = declarative_of(&big);
        assert!(big.has_binding(&name("b0")).unwrap());
        assert!(
            big_d
                .extras
                .borrow()
                .as_ref()
                .is_some_and(|extras| extras.name_index.is_some()),
            "a large table builds its index in extras"
        );
    }
}
