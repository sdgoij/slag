//! VM2: the register bytecode interpreter from `.agents/notes/vm-design.md`.
//!
//! Phase 1 runs **script bodies** behind `SLAG_VM=2`. It compiles the existing
//! AST to a 32-bit register bytecode ([`compiler`]) and executes it with one
//! dispatch loop over a contiguous register window ([`exec`]). Function bodies
//! are not recompiled: calls go through `crate::function::call`, so a callee
//! keeps the existing `Step`/JIT machinery. With the seam off nothing here is
//! reached.

mod bytecode;
mod compiler;
mod exec;

pub use bytecode::Chunk;
pub use compiler::compile_script;

use crux::error::JsError;
use crux::value::Value;
use syntax::ast::Program;

use crate::agent::Agent;

/// Whether `SLAG_VM=2` selected this interpreter. Read once at first use, as
/// every other engine switch is.
pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("SLAG_VM").is_ok_and(|value| value == "2"))
}

/// Compile `program` as a script body and run it on VM2.
pub fn run_script(agent: &mut Agent, program: &Program, strict: bool) -> Result<Value, JsError> {
    let chunk = compiler::compile_script(program, strict)?;
    exec::run(agent, &chunk)
}
