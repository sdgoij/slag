//! VM2: the register bytecode interpreter from `.agents/notes/vm-design.md`.
//!
//! Runs **script bodies** and their function bodies behind `SLAG_VM=2`. The
//! compiler lowers the existing AST to a 32-bit register bytecode and the
//! executor runs it over one contiguous register window with its own frame
//! stack. Calls between VM2 functions push a VM2 frame; builtins and every
//! other callee go through `crate::function::call`. Captured bindings live in
//! declarative environment records, which the existing closure machinery
//! already retains; uncaptured locals stay in frame registers. With the seam
//! off nothing here is reached.

mod bytecode;
mod compiler;
mod exec;
mod superinsn;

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
    exec::run(agent, chunk)
}

#[cfg(test)]
mod tests {
    use crux::error::ErrorKind;
    use crux::string::JsString;
    use crux::value::Value;

    use super::*;
    use crate::context::ExecutionContext;

    fn run_vm2_with_fusion(source: &str, fuse: bool) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm()?;
        let program = parser::parse_script(source)?;
        let text = JsString::from_utf8(source);
        let strict = crate::script::script_is_strict(&text, &program);
        let global_env = realm.global_env();
        agent.roots.execution_context_stack.push(ExecutionContext {
            function: None,
            realm,
            script_or_module: None,
            lexical_environment: global_env,
            variable_environment: global_env,
            private_environment: None,
            source: Some(std::rc::Rc::new(text)),
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        });
        let result = crate::script::global_declaration_instantiation(
            &mut agent,
            &program,
            &global_env,
            strict,
        )
        .and_then(|()| {
            let chunk = compiler::compile_script_with(&program, strict, fuse)?;
            exec::run(&mut agent, chunk)
        });
        agent.roots.execution_context_stack.pop();
        result
    }

    fn run_vm2(source: &str) -> Result<Value, JsError> {
        run_vm2_with_fusion(source, true)
    }

    fn number(source: &str) -> f64 {
        match run_vm2(source) {
            Ok(value) => value
                .as_number()
                .unwrap_or_else(|| panic!("expected a number, got {value:?}")),
            Err(error) => panic!("script failed: {error}"),
        }
    }

    #[test]
    fn lexical_declarations_shadow_and_enforce_tdz_and_const() {
        assert_eq!(
            number("let x = 1; var inside = 0; { let x = 2; inside = x; } x * 10 + inside"),
            12.0
        );

        let read_tdz = run_vm2("{ x; let x = 1; }");
        assert_eq!(
            read_tdz.map_err(|error| error.kind),
            Err(ErrorKind::ReferenceError)
        );

        let assign_tdz = run_vm2("{ x = 1; let x = 2; }");
        assert_eq!(
            assign_tdz.map_err(|error| error.kind),
            Err(ErrorKind::ReferenceError)
        );

        let self_tdz = run_vm2("let x = 1; { let x = x + 1; }");
        assert_eq!(
            self_tdz.map_err(|error| error.kind),
            Err(ErrorKind::ReferenceError)
        );

        let const_assign = run_vm2("const c = 1; c = 2;");
        assert_eq!(
            const_assign.map_err(|error| error.kind),
            Err(ErrorKind::TypeError)
        );

        let block_const_assign = run_vm2("{ const c = 1; c = 2; }");
        assert_eq!(
            block_const_assign.map_err(|error| error.kind),
            Err(ErrorKind::TypeError)
        );
    }

    #[test]
    fn member_cache_rechecks_on_shape_prototype_and_accessor_changes() {
        assert_eq!(
            number(
                "var p = { x: 40 };\n\
                 var o = Object.create(p);\n\
                 function readX(obj) { return obj.x; }\n\
                 function writeX(obj, v) { obj.x = v; return obj.x; }\n\
                 var a = readX(o);\n\
                 writeX(o, 2);\n\
                 var b = readX(o);\n\
                 o.y = 1;\n\
                 var c = readX(o);\n\
                 var d = writeX(o, 5);\n\
                 Object.defineProperty(o, 'x', { value: 7 });\n\
                 var e = readX(o);\n\
                 Object.defineProperty(o, 'x', { get: function () { return 11; }, configurable: true });\n\
                 var f = readX(o);\n\
                 Object.setPrototypeOf(o, { x: 99 });\n\
                 Reflect.deleteProperty(o, 'x');\n\
                 var g = readX(o);\n\
                 a + b * 10 + c * 100 + d * 1000 + e * 10000 + f * 100000 + g * 1000000"
            ),
            100_175_260.0
        );

        assert_eq!(
            number(
                "var q = {};\n\
                 var seen = 0;\n\
                 Object.defineProperty(q, 'v', {\n\
                   get: function () { return 11; },\n\
                   set: function (x) { seen = x; }\n\
                 });\n\
                 function readV(obj) { return obj.v; }\n\
                 function writeV(obj, v) { obj.v = v; }\n\
                 var r = readV(q);\n\
                 writeV(q, 5);\n\
                 r + readV(q) + seen * 100"
            ),
            522.0
        );
    }

    #[test]
    fn member_cache_handles_write_shape_changes_and_inherited_reads() {
        assert_eq!(
            number(
                "function writeX(obj, v) { obj.x = v; return obj.x; }\n\
                 var o = { x: 1 };\n\
                 writeX(o, 2);\n\
                 o.y = 1;\n\
                 writeX(o, 3);\n\
                 o.x + o.y * 10"
            ),
            13.0
        );

        assert_eq!(
            number(
                "function writeX(obj, v) { obj.x = v; }\n\
                 var proto = { x: 1 };\n\
                 var obj = Object.create(proto);\n\
                 writeX(obj, 5);\n\
                 obj.x + proto.x * 10"
            ),
            15.0
        );

        assert_eq!(
            number(
                "var p = { x: 9 };\n\
                 var o = Object.create(p);\n\
                 var s = 0;\n\
                 for (var i = 0; i < 4; i++) { s += o.x; }\n\
                 s"
            ),
            36.0
        );
    }

    #[test]
    fn fused_sequences_match_unfused_results() {
        for source in [
            "var s = 0; for (var i = 0; i < 200; i++) { s = (s + i) | 0; } s",
            "var o = { a: 1, b: 2, c: 3 }; var t = 0; for (var i = 0; i < 10; i++) { o.a = i; o.b = i + 1; t += o.a + o.b + o.c; } t",
            "var a = [1, 2, 3, 4]; var s = 0; for (var i = 0; i < 8; i++) { s += a[i & 3]; } s",
            "var s = 0; for (var i = 0; i < 10; i++) { if (i < 5) { s += i; } } s",
        ] {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused, unfused, "source: {source}");
        }
    }

    #[test]
    fn functions_use_vm2_frames_and_closures_capture() {
        assert_eq!(
            number(
                "function fact(n) {\n\
                   if (n <= 1) { return 1; }\n\
                   return n * fact(n - 1);\n\
                 }\n\
                 fact(5)"
            ),
            120.0
        );

        assert_eq!(
            number("const sq = function (x) { return x * x; }; sq(6)"),
            36.0
        );

        assert_eq!(number("const add = (a, b) => a + b; add(20, 22)"), 42.0);

        assert_eq!(
            number(
                "function make(x) {\n\
                   return function () { return x; };\n\
                 }\n\
                 const get = make(99);\n\
                 get()"
            ),
            99.0
        );

        assert_eq!(
            number(
                "function counter() {\n\
                   let n = 0;\n\
                   return function () { n = n + 1; return n; };\n\
                 }\n\
                 const next = counter();\n\
                 next(); next(); next()"
            ),
            3.0
        );

        assert_eq!(
            number("let f; { let x = 7; f = function () { return x; }; } f()"),
            7.0
        );
    }
}
