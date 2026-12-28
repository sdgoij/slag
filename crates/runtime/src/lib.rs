//! Realms, environment records, execution contexts, job queue, evaluator,
//! module linking, and all standard built-ins (spec ch. 9-10, 13-26).
//!
//! Phase 4 adds the execution model: the agent (ch. 9.7), realms and
//! intrinsics (ch. 9.3), environment records with every ch. 9 abstract
//! method (ch. 9.2), execution contexts and reference resolution (ch. 9.4),
//! and the job queue machinery (ch. 9.5), plus a minimal evaluator that
//! satisfies Phase 4's exit criteria. Phases 5-17 add the object model,
//! full evaluation, modules, and built-ins.

pub mod agent;
pub mod api;
pub mod async_await;
pub mod async_generator;
pub mod binding;
pub mod builtins;
pub mod call_census;
pub mod class;
pub mod context;
pub mod decorators;
pub mod diag;
pub mod dump;
pub mod embed;
pub mod env;
pub mod eval;
pub mod expr;
pub mod feedback;
pub mod flow;
pub mod function;
pub mod generator;
pub mod host;
pub mod ir;
pub mod jit;
pub mod job;
pub mod module;
pub mod promise;
#[cfg(feature = "raylib")]
pub mod raylib;
pub mod realm;
mod rlx;
pub mod sampler;
pub mod script;
pub mod snapshot;
pub mod stack;
pub mod step_stats;
#[cfg(feature = "workers")]
pub mod test262_agent;
pub mod test262_host;
mod time;
#[cfg(feature = "workers")]
pub mod workers;

pub use agent::{Agent, evaluate};
pub use context::{ExecutionContext, Reference, ReferenceBase};
/// The `crux` types the embed and host-hook signatures name: a string, a
/// value, a BigInt, a source location, a GC observer, and a shared buffer.
pub use crux::heap::GcObserver;
pub use crux::string::JsString;
pub use crux::typed_array::SharedBuffer;
pub use crux::value::Value;
pub use crux::{BigInt, SourceLocation};
pub use embed::{
    Context, HostCallbacks, JsModule, JsObject, JsValue, ModuleReplaceError, ModuleSourceKind,
    ModuleUpdate,
};
pub use env::{EnvRecord, EnvRef};
pub use host::HostHooks;
pub use parser::{JsxConfig, JsxConfigError, JsxFragment, JsxPath, JsxTransform};
pub use realm::{Intrinsics, Realm};
pub use script::ScriptRecord;

/// Re-export the raw WebAssembly engine, so an embedder that wants to drive a
/// module itself (rather than through the JS `WebAssembly` global) can own a
/// `Store` and its memory. Gated on the `wasm` feature, the same feature that
/// brings the crate in.
#[cfg(feature = "wasm")]
pub use wasm;

#[cfg(test)]
mod litbench;
#[cfg(test)]
pub(crate) mod test_support;
