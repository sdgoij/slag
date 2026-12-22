//! The resumable-function IR (PLAN §4.5): generator and async function bodies
//! compile to a linear `Vec<Step>` with an explicit instruction pointer, so
//! `yield`/`await` suspend and resume exactly like the spec's generator
//! resume algorithm. This is the seed of the Phase 18 bytecode VM.
//!
//! Every expression and statement compiles to `Step`s; suspension is just
//! more bytecode (`Yield`/`Await`), so generators and async functions are
//! ordinary compiled bodies. Control flow is explicit jumps; lexical
//! environments mirror the compiler's scope stack on the VM side;
//! `try`/`catch`/`finally` use a handler table plus a runtime try stack and
//! a pending-control slot.

use std::collections::{HashMap, HashSet};

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};
use syntax::ast::{
    Argument, ArrayBindingElement, ArrayElement, ArrowBody, AssignOp, BinaryOp, BindingElement,
    BindingPattern, Block, Class, ClassElement, ClassElementName, Expr, ExprKind, ForBinding,
    ForInit, Function, LogicalOp, MemberExpr, MemberProperty, ObjectLiteral, ObjectProperty,
    PropertyName, Stmt, StmtKind, SwitchCase, UnaryOp, UpdateOp, VarDeclKind, VarDeclarator,
};

mod bytecode;
mod cells;
mod cold;
mod compile;
mod core_body;
mod debug;
mod exec;
pub mod isa;
mod lower;
#[cfg(test)]
mod tests;
mod vm;

pub use bytecode::*;
pub use cells::*;
pub(crate) use cold::StepControl;
pub use compile::*;
pub use core_body::{
    ClosureSite, CoreBody, CoreBodyCache, CoreModeTestGuard, DeclSite, GlobalGuard, MemberGuard,
    SideTables, force_core_mode_for_tests,
};
pub(crate) use core_body::{core_body_for, core_jit_selected, core_selected};

/// Whether the core interpreter and its Cranelift tier are both selected.
/// This is the gate for every core-JIT call-path hook: `SLAG_IR=core` alone
/// stays on the core interpreter, and the default `step` path is untouched.
pub(crate) fn core_jit_active() -> bool {
    core_selected() && core_jit_selected()
}
pub use debug::*;
pub(crate) use exec::{
    enter_declaration_block, enter_loop_env, eval_declaration_function, set_function_name_inferred,
    sync_context_env,
};
pub use vm::*;

use crate::agent::Agent;
use crate::context::{
    get_new_target, get_super_base, get_super_constructor, get_this_environment,
    resolve_this_binding,
};
use crate::env::{
    DeclarativeEnv, EnvNames, EnvRecord, EnvRef, SlotName, new_declarative_environment,
};
use crate::eval::block_declaration_instantiation;
use crate::expr::{get_iterator, iterator_close, iterator_step};
use crate::flow::Completion;
use crate::function::EcmaFunction;
