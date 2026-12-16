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

/// Compile `program` as a script body and run it on VM2. `Ok(None)` means the
/// top-level script uses a construct VM2 does not lower; the caller runs it on
/// the default engine path instead.
pub fn try_run_script(
    agent: &mut Agent,
    program: &Program,
    strict: bool,
) -> Result<Option<Value>, JsError> {
    let chunk = match compiler::compile_script(program, strict) {
        Ok(chunk) => chunk,
        Err(error) if compiler::is_unsupported(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    exec::run(agent, chunk).map(Some)
}

/// Call `callee` through VM2 when it carries a registered VM2 template, and
/// through the legacy call path otherwise. Used by the class initializer
/// paths, whose closures are created from VM2 class templates but may be
/// AST-backed fallbacks.
pub(crate) fn call_with_vm2(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    crux::function::with_agent(
        agent as *mut Agent as *mut (),
        || match exec::try_call_function(agent, callee, this, args)? {
            Some(value) => Ok(value),
            None => crate::function::call(agent, callee, this, args),
        },
    )
}

#[cfg(test)]
mod tests {
    use crux::error::ErrorKind;
    use crux::string::JsString;
    use crux::value::Value;

    use super::*;
    use crate::context::ExecutionContext;

    fn eval_vm2_in_realm(
        agent: &mut Agent,
        realm: crux::handle::Handle<crate::realm::Realm>,
        source: &str,
        fuse: bool,
    ) -> Result<Value, JsError> {
        let program = parser::parse_script(source)?;
        let text = JsString::from_utf8(source);
        let strict = crate::script::script_is_strict(&text, &program);
        eval_vm2_program_in_realm(agent, realm, &program, &text, strict, fuse)
    }

    fn eval_vm2_program_in_realm(
        agent: &mut Agent,
        realm: crux::handle::Handle<crate::realm::Realm>,
        program: &Program,
        text: &JsString,
        strict: bool,
        fuse: bool,
    ) -> Result<Value, JsError> {
        let global_env = realm.global_env();
        agent.roots.execution_context_stack.push(ExecutionContext {
            function: None,
            realm,
            script_or_module: None,
            lexical_environment: global_env,
            variable_environment: global_env,
            private_environment: None,
            source: Some(std::rc::Rc::new(text.clone())),
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        });
        let result = crux::function::with_agent(agent as *mut Agent as *mut (), || {
            crate::script::global_declaration_instantiation(agent, program, &global_env, strict)
                .and_then(|()| {
                    let chunk = compiler::compile_script_with(program, strict, fuse)?;
                    exec::run(agent, chunk)
                })
        });
        agent.roots.execution_context_stack.pop();
        result
    }

    fn eval_default_in_realm(
        agent: &mut Agent,
        realm: crux::handle::Handle<crate::realm::Realm>,
        source: &str,
    ) -> Result<Value, JsError> {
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
        let result = crux::function::with_agent(agent as *mut Agent as *mut (), || {
            crate::script::global_declaration_instantiation(agent, &program, &global_env, strict)
                .and_then(|()| {
                    crate::eval::eval_program(agent, &program, strict, true, false, None)
                })
        });
        agent.roots.execution_context_stack.pop();
        result
    }

    fn run_vm2_with_fusion(source: &str, fuse: bool) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm()?;
        eval_vm2_in_realm(&mut agent, realm, source, fuse)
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

    fn text(source: &str) -> String {
        let value = run_vm2(source).expect("script failed");
        value
            .as_string()
            .expect("expected a string")
            .to_string_lossy()
    }

    fn assert_number_both(source: &str, expected: f64) {
        let fused = run_vm2_with_fusion(source, true)
            .unwrap_or_else(|error| panic!("fused run failed: {error}"));
        let unfused = run_vm2_with_fusion(source, false)
            .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
        assert_eq!(fused.as_number(), Some(expected), "source: {source}");
        assert_eq!(unfused.as_number(), Some(expected), "source: {source}");
        assert_eq!(fused, unfused, "source: {source}");
    }

    fn assert_text_both(source: &str, expected: &str) {
        for fuse in [true, false] {
            let value = run_vm2_with_fusion(source, fuse)
                .unwrap_or_else(|error| panic!("run failed: {error}"));
            let text = value
                .as_string()
                .expect("expected a string")
                .to_string_lossy();
            assert_eq!(text, expected, "source: {source}, fuse: {fuse}");
        }
    }

    fn compiled_chunk(source: &str, fuse: bool) -> Chunk {
        let program = parser::parse_script(source).expect("parse");
        compiler::compile_script_with(&program, false, fuse).expect("compile")
    }

    fn import_call_imm(chunk: &Chunk) -> u32 {
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::bytecode::unpack(chunk.code[ip]);
            let len = if super::bytecode::has_imm(opcode) {
                2
            } else {
                1
            };
            if opcode == super::bytecode::op::IMPORT_CALL {
                return chunk.code[ip + 1];
            }
            ip += len;
        }
        panic!("no IMPORT_CALL instruction");
    }

    fn promise_fulfilled_value(agent: &Agent, promise: &Value) -> Option<Value> {
        let crux::value::ValueKind::Object(object) = promise.kind() else {
            return None;
        };
        let data = agent.promise_data(&object)?;
        match &data.borrow().state {
            crate::promise::PromiseState::Fulfilled(value) => Some(*value),
            _ => None,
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
    fn using_declarations_dispose_at_scope_exit() {
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             { using a = d('a'), b = d('b'); log.push('body'); }\n\
             log.join(',')",
            "body,b,a",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             function f() { using x = d('f'); return 'ret'; }\n\
             f() + ':' + log.join(',')",
            "ret:f",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             { using a = null; using b = undefined; log.push('ok'); }\n\
             log.join(',')",
            "ok",
        );
        assert_text_both(
            "var names = [];\n\
             try { { using x = 1; } } catch (e) { names.push(e.name); }\n\
             try { { using x = {}; } } catch (e) { names.push(e.name); }\n\
             try { { using x = { [Symbol.dispose]: true }; } } catch (e) { names.push(e.name); }\n\
             names.join(',')",
            "TypeError,TypeError,TypeError",
        );
    }

    #[test]
    fn using_declarations_handle_closures_and_recursion() {
        assert_text_both(
            "var out;\n\
             var obj = { [Symbol.dispose]() {} };\n\
             { using x = obj; out = () => x; }\n\
             '' + (out() === obj)",
            "true",
        );
        assert_text_both(
            "var log = [];\n\
             function rec(n) { using r = { [Symbol.dispose]() { log.push(n); } }; if (n > 0) rec(n - 1); }\n\
             rec(2); log.join(',')",
            "0,1,2",
        );
    }

    #[test]
    fn using_declarations_enforce_tdz_and_immutability() {
        let read_tdz = run_vm2("{ x; using x = null; }");
        assert_eq!(
            read_tdz.map_err(|error| error.kind),
            Err(ErrorKind::ReferenceError)
        );
        let self_init = run_vm2("{ using x = x; }");
        assert_eq!(
            self_init.map_err(|error| error.kind),
            Err(ErrorKind::ReferenceError)
        );
        let assign = run_vm2("{ using x = null; x = 1; }");
        assert_eq!(
            assign.map_err(|error| error.kind),
            Err(ErrorKind::TypeError)
        );
        assert_text_both(
            "var seen = '';\n\
             { function f() { return x + 1; } try { f(); } catch (e) { seen = e.name; } using x = null; }\n\
             seen",
            "ReferenceError",
        );
    }

    #[test]
    fn using_declarations_apply_named_evaluation() {
        assert_text_both(
            "Function.prototype[Symbol.dispose] = function () {};\n\
             var names = [];\n\
             { using f = function() {}; using c = class {}; names.push(f.name, c.name); }\n\
             delete Function.prototype[Symbol.dispose];\n\
             names.join(',')",
            "f,c",
        );
    }

    #[test]
    fn using_declarations_dispose_on_transfer_and_fold_errors() {
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             function f() { try { { using x = d('x'); return 1; } } finally { log.push('fin'); } }\n\
             f() + ':' + log.join(',')",
            "1:x,fin",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             for (let i = 0; i < 3; i++) { using x = d(i); if (i === 0) continue; if (i === 1) break; }\n\
             log.join(',')",
            "0,1",
        );
        assert_text_both(
            "var errors = [];\n\
             var e1 = new Error('body'), e2 = new Error('dispose');\n\
             try { using x = { [Symbol.dispose]() { throw e2; } }; throw e1; }\n\
             catch (e) { errors.push(e instanceof SuppressedError, e.error === e2, e.suppressed === e1); }\n\
             errors.join(',')",
            "true,true,true",
        );
        assert_text_both(
            "function f() { using x = { [Symbol.dispose]() { throw new Error('d'); } }; return 1; }\n\
             var out; try { f(); } catch (e) { out = e.message; }\n\
             out",
            "d",
        );
        assert_text_both(
            "var log = [];\n\
             try { { using x = { [Symbol.dispose]() { log.push('d'); } }; throw new Error('b'); } }\n\
             catch (e) { log.push(e.message); }\n\
             log.join(',')",
            "d,b",
        );
    }

    #[test]
    fn using_declarations_lower_in_functions_methods_and_classes() {
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             var o = {\n\
               m() { using x = d('m'); return 1; },\n\
               get g() { using x = d('g'); return 2; },\n\
               set s(v) { using x = d('s'); },\n\
             };\n\
             o.m(); o.g; o.s = 3;\n\
             var af = () => { using x = d('a'); return 4; }; af();\n\
             var fe = function () { using x = d('e'); }; fe();\n\
             class B {}\n\
             class D extends B { constructor() { using x = d('c'); super(); } }\n\
             new D();\n\
             log.join(',')",
            "m,g,s,a,e,c",
        );
        assert_text_both(
            "class B {}\n\
             class D extends B { constructor() { using x = { [Symbol.dispose]() {} }; super(); return 1; } }\n\
             try { new D(); } catch (e) { e.name }",
            "TypeError",
        );
    }

    #[test]
    fn using_declarations_lower_in_switch_and_nested_blocks() {
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             switch (1) { case 1: { using x = d('case'); log.push('body'); } break; }\n\
             { using x = d(1); { using y = d(2); log.push('inner'); } }\n\
             log.join(',')",
            "body,case,inner,2,1",
        );
    }

    #[test]
    fn using_declarations_fold_nested_scope_disposals() {
        assert_text_both(
            "var log = [];\n\
             var e1 = new Error('e1'), e2 = new Error('e2'), e3 = new Error('e3');\n\
             try {\n\
               {\n\
                 using a = { [Symbol.dispose]() { log.push('a'); throw e1; } };\n\
                 {\n\
                   using b = { [Symbol.dispose]() { log.push('b'); throw e2; } };\n\
                   throw e3;\n\
                 }\n\
               }\n\
             } catch (e) {\n\
               log.push(String(e instanceof SuppressedError));\n\
               log.push(String(e.error === e1));\n\
               log.push(String(e.suppressed.error === e2));\n\
               log.push(String(e.suppressed.suppressed === e3));\n\
             }\n\
             log.join(',')",
            "b,a,true,true,true,true",
        );
        assert_text_both(
            "var log = [];\n\
             function f() {\n\
               try {\n\
                 using x = { [Symbol.dispose]() { log.push('d'); throw new Error('d'); } };\n\
                 return 1;\n\
               } finally {\n\
                 log.push('fin');\n\
               }\n\
             }\n\
             try { f(); } catch (e) { log.push(e.message); }\n\
             log.join(',')",
            "d,fin,d",
        );
    }

    #[test]
    fn using_declaration_for_head_lives_until_loop_end() {
        assert_text_both(
            "var log = [];\n\
             var res = { [Symbol.dispose]() { log.push('disposed'); } };\n\
             for (using r = res; log.length < 2; ) { log.push('body'); }\n\
             log.join(',')",
            "body,body,disposed",
        );
    }

    #[test]
    fn using_declarations_are_per_iteration_in_for_of() {
        assert_text_both(
            "var log = [];\n\
             var res = { disposed: false, [Symbol.dispose]() { this.disposed = true; } };\n\
             function* g() { yield res; log.push('after:' + res.disposed); }\n\
             for (using x of g()) { log.push('body:' + res.disposed); }\n\
             log.join(',')",
            "body:false,after:true",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             var i = 0;\n\
             for (using x of [d(1), d(2), d(3)]) { log.push('b' + i); if (i++ === 0) continue; break; }\n\
             log.join(',')",
            "b0,1,b1,2",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             function f() { for (using x of [d(1), d(2)]) { log.push('b'); return 1; } }\n\
             f(); log.join(',')",
            "b,1",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             try { for (using x of [d(1)]) { log.push('b'); throw new Error('err'); } }\n\
             catch (e) { log.push(e.message); }\n\
             log.join(',')",
            "b,1,err",
        );
    }

    #[test]
    fn using_declarations_lower_in_for_heads() {
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             for (using r = d('head'); false; ) {}\n\
             log.join(',')",
            "head",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             for (using r = d('head'); ; ) { log.push('b'); break; }\n\
             log.join(',')",
            "b,head",
        );
        assert_text_both(
            "var log = [];\n\
             function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\n\
             for (using x of [d(1), d(2)]) { log.push('it'); }\n\
             log.join(',')",
            "it,1,it,2",
        );
        assert_text_both(
            "var objs = [{ [Symbol.dispose]() {} }, { [Symbol.dispose]() {} }, { [Symbol.dispose]() {} }];\n\
             var fs = [];\n\
             for (using x of objs) { fs.push(() => x); }\n\
             fs.map(f => f() === objs[fs.indexOf(f)]).join(',')",
            "true,true,true",
        );
    }

    fn top_level_program(source: &str) -> Program {
        let parsed = parser::parse_script(source).expect("parse");
        let syntax::ast::Program { body, .. } = parsed;
        let syntax::ast::Stmt { kind, .. } = body.into_iter().next().expect("block");
        let syntax::ast::StmtKind::Block(block) = kind else {
            panic!("expected block");
        };
        Program {
            body: block.stmts,
            span: block.span,
        }
    }

    #[test]
    fn using_top_level_script_disposes_base_environment() {
        let source = "{ var disposed = 0; using r = { [Symbol.dispose]() { disposed = 1; } }; disposed = 2; disposed; }";
        let program = top_level_program(source);
        let text = JsString::from_utf8(source);
        for fuse in [true, false] {
            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            let value = eval_vm2_program_in_realm(&mut agent, realm, &program, &text, false, fuse)
                .unwrap_or_else(|error| panic!("script run fuse {fuse}: {error:?}"));
            assert_eq!(value.as_number(), Some(2.0), "fuse {fuse}");
            // The disposal ran after the script completion value was computed.
            let probe = parser::parse_script("disposed").expect("probe parse");
            let probed_text = JsString::from_utf8("disposed");
            let probed =
                eval_vm2_program_in_realm(&mut agent, realm, &probe, &probed_text, false, fuse)
                    .expect("probe run");
            assert_eq!(probed.as_number(), Some(1.0), "fuse {fuse}");
        }
    }

    #[test]
    fn using_top_level_script_binding_is_immutable() {
        let source = "{ using r = null; r = 1; }";
        let program = top_level_program(source);
        let text = JsString::from_utf8(source);
        for fuse in [true, false] {
            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            let error = eval_vm2_program_in_realm(&mut agent, realm, &program, &text, false, fuse)
                .expect_err("immutable global using binding");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse {fuse}");
        }
    }

    #[test]
    fn using_top_level_script_error_folds_and_replaces_completion() {
        let source = "{ using r = { [Symbol.dispose]() { throw 'boom'; } }; 42; }";
        let program = top_level_program(source);
        let text = JsString::from_utf8(source);
        for fuse in [true, false] {
            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            let result = eval_vm2_program_in_realm(&mut agent, realm, &program, &text, false, fuse);
            let error = result
                .err()
                .unwrap_or_else(|| panic!("disposal throw must replace completion fuse {fuse}"));
            let value = error
                .value
                .unwrap_or_else(|| panic!("fuse {fuse}: {error:?}"));
            assert_eq!(
                value.as_string().map(|s| s.to_string_lossy()),
                Some("boom".to_string()),
                "fuse {fuse}"
            );
        }
    }

    #[test]
    fn primitive_member_cache_rechecks_prototype_changes_and_shadowing() {
        assert_eq!(
            text(
                "var orig = String.prototype.charAt;\n\
                 var a = 'abc'.charAt(1);\n\
                 String.prototype.charAt = function () { return 'X'; };\n\
                 var b = 'abc'.charAt(1);\n\
                 String.prototype.charAt = orig;\n\
                 var c = 'abc'.charAt(1);\n\
                 Reflect.deleteProperty(String.prototype, 'charAt');\n\
                 Object.setPrototypeOf(String.prototype, { charAt: function () { return 'Z'; } });\n\
                 var d = 'abc'.charAt(1);\n\
                 a + b + c + d"
            ),
            "bXbZ"
        );
        assert_eq!(
            text(
                "var s = 'abc';\n\
                 Object.defineProperty(String.prototype, '0', { value: 'PATCH', configurable: true });\n\
                 s[0] + ':' + s.length + ':' + s.charAt(1)"
            ),
            "a:3:b"
        );
    }

    #[test]
    fn char_code_at_intrinsic_matches_and_falls_back() {
        assert_eq!(
            text(
                "var orig = String.prototype.charCodeAt;\n\
                 var a = 'abc'.charCodeAt(1);\n\
                 String.prototype.charCodeAt = function () { return 7; };\n\
                 var b = 'abc'.charCodeAt(1);\n\
                 String.prototype.charCodeAt = orig;\n\
                 var n = { valueOf: function () { return 2; } };\n\
                 var c = 'abc'.charCodeAt(n);\n\
                 var d = String.prototype.charCodeAt.call(123, 1);\n\
                 var e = 'abc'.charCodeAt(9);\n\
                 a + ':' + b + ':' + c + ':' + d + ':' + e"
            ),
            "98:7:99:50:NaN"
        );
    }

    #[test]
    fn primitive_member_cache_rechecks_accessors() {
        assert_eq!(
            text(
                "var orig = String.prototype.charAt;\n\
                 var a = 'abc'.charAt(1);\n\
                 Object.defineProperty(String.prototype, 'charAt', {\n\
                   get: function () { return 'G'; },\n\
                   configurable: true,\n\
                 });\n\
                 var b = 'abc'.charAt;\n\
                 Object.defineProperty(String.prototype, 'charAt', {\n\
                   value: orig, writable: true, enumerable: false, configurable: true,\n\
                 });\n\
                 var c = 'abc'.charAt(1);\n\
                 a + b + c"
            ),
            "bGb"
        );
    }

    #[test]
    fn primitive_member_cache_handles_non_string_primitives() {
        assert_eq!(
            text(
                "var n = Number.prototype.toFixed;\n\
                 var a = (1.25).toFixed(1);\n\
                 Number.prototype.toFixed = function () { return 'N'; };\n\
                 var b = (1.25).toFixed(1);\n\
                 Number.prototype.toFixed = n;\n\
                 var c = (1.25).toFixed(1);\n\
                 Object.defineProperty(Number.prototype, 'toFixed', {\n\
                   get: function () { return 'G'; },\n\
                   configurable: true,\n\
                 });\n\
                 var d = (1.25).toFixed;\n\
                 a + b + c + d"
            ),
            "1.3N1.3G"
        );
        assert_eq!(
            text(
                "var b = Boolean.prototype.toString;\n\
                 var g = BigInt.prototype.toString;\n\
                 var s = Symbol.prototype.toString;\n\
                 var a = true.toString() + (123n).toString() + Symbol('x').toString();\n\
                 Boolean.prototype.toString = function () { return 'B'; };\n\
                 BigInt.prototype.toString = function () { return 'I'; };\n\
                 Symbol.prototype.toString = function () { return 'S'; };\n\
                 var c = true.toString() + (123n).toString() + Symbol('x').toString();\n\
                 Boolean.prototype.toString = b;\n\
                 BigInt.prototype.toString = g;\n\
                 Symbol.prototype.toString = s;\n\
                 var d = true.toString() + (123n).toString() + Symbol('x').toString();\n\
                 a === c || c === d ? 'bad' : a + ':' + c + ':' + d"
            ),
            "true123Symbol(x):BIS:true123Symbol(x)"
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
    fn member_cache_falls_back_for_non_plain_receivers() {
        assert_eq!(
            number(
                "var a = [1, 2];\n\
                 a.x = 3;\n\
                 var o = { x: 4 };\n\
                 function readX(v) { return v.x; }\n\
                 var s = 0;\n\
                 for (var i = 0; i < 4; i++) { s += readX(o) + readX(a) * 10; }\n\
                 s"
            ),
            136.0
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
            "var o = { a: 1, b: 2, c: 3 }; var t = 0; for (var i = 0; i < 10; i++) { t += o.a + o.b + o.c; } t",
            "function f(x) { return x + 1; } var s = 0; for (var i = 0; i < 10; i++) { s = f(s) | 0; } s",
            "var str = 'abcdefghijklmnopqrstuvwxyz012345'; var s = 0; for (var i = 0; i < 32; i++) { s += str.charCodeAt(i); } s",
        ] {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused, unfused, "source: {source}");
        }
    }

    #[test]
    fn int_region_guards_match_the_boxed_path() {
        for source in [
            "var s = 1.5; for (var i = 0; i < 10; i++) { s = (s + i) | 0; } s",
            "var s = 0 / 0; for (var i = 0; i < 5; i++) { s = (s + i) | 0; } s",
            "var s = -0; for (var i = 0; i < 5; i++) { s = (s + i) | 0; } s",
            "var s = 2147483648; for (var i = 0; i < 5; i++) { s = (s + i) | 0; } s",
            "var s = '7'; for (var i = 0; i < 5; i++) { s = (s + i) | 0; } s",
            "var s = 2147483647; for (var i = 0; i < 3; i++) { s = s + 1; } s",
            "var s = 0; for (var i = 2147483647; i <= 2147483647; i++) { s = (s + 1) | 0; } s",
            "var s = 0; for (var i = 0; i < 3; i++) { s = -s; } 1 / s",
            "var s = 0; for (var i = 0.5; i < 3; i++) { s = (s + i) | 0; } s",
            "var s = 0; for (var i = '0'; i < 3; i++) { s = (s + i) | 0; } s",
            "function local() { var s = 2147483647; for (var i = 0; i < 2; i++) { s = s + i; } return s; } local()",
            "function local() { var s = 0; for (var i = 0; i < 20; i++) { s = (s + i) | 0; } return s; } local()",
            "var s = 0; for (var i = 5; i > 0; i--) { s = (s + i) | 0; } s",
            "var s = 0; for (var i = 5; i >= 0; i--) { s = (s + i) | 0; } s",
            "var s = 0; for (var i = 0; i <= 9; i++) { s = (0 | (s * 2)) | 0; } s",
            "function local() { var s = 1; for (var i = 0; i < 3; i++) { s = (0 | s * 2) | 0; } return s; } local()",
            "var o = { a: 1, b: 2, c: 3 }; var s = 0; for (var i = 0; i < 10; i++) { s += o.a + o.b + o.c; } s",
            "var o = { a: 1.5, b: 2 }; var s = 0; for (var i = 0; i < 5; i++) { s += o.a + o.b; } s",
            "var o = { a: 'x', b: 2 }; var s = 0; for (var i = 0; i < 5; i++) { s = o.a; } s",
            "var o = { a: 1 }; var n = 0; Object.defineProperty(o, 'a', { get: function () { n++; return 1; } }); var s = 0; for (var i = 0; i < 5; i++) { s += o.a; } s * 100 + n",
            "var p = { a: 1 }; var o = Object.create(p); var s = 0; for (var i = 0; i < 5; i++) { s += o.a; } s",
            "var o = 'abc'; var s = 0; for (var i = 0; i < 5; i++) { s += o.length; } s",
            "function local() { var o = { a: 2, b: 3 }; var s = 0; for (var i = 0; i < 5; i++) { s += o.a + o.b; } return s; } local()",
        ] {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused, unfused, "source: {source}");
        }

        let negative_zero = number("var s = 0; for (var i = 0; i < 3; i++) { s = -s; } s");
        assert!(negative_zero.is_sign_negative());
        assert_eq!(negative_zero, 0.0);
        assert_eq!(
            number("var s = 2147483647; for (var i = 0; i < 3; i++) { s = s + 1; } s"),
            2_147_483_650.0
        );
    }

    #[test]
    fn dense_array_reads_compile_to_an_int_region() {
        let source = "var a = [1, 2, 3, 4, 5, 6, 7, 8]; var s = 0;\
                      for (var i = 0; i < 2000; i++) { s += a[i & 7]; } s";
        let fused = compiled_chunk(source, true);
        assert_eq!(fused.int_regions.len(), 1);
        assert_eq!(fused.int_regions[0].dense.len(), 1);
        let mut has_super = false;
        let mut ip = 0;
        while ip < fused.code.len() {
            let (opcode, _, _, _) = super::bytecode::unpack(fused.code[ip]);
            if opcode == super::bytecode::op::SUPER_INT_GET_INDEX_ADD {
                has_super = true;
            }
            ip += 1 + usize::from(super::bytecode::has_imm(opcode));
        }
        assert!(has_super, "the dense read and add fuse");

        let direct = "var a = [1, 2, 3, 4]; var s = 0;\
                      for (var i = 0; i < 4; i++) { s += a[i] * 2; } s";
        let chunk = compiled_chunk(direct, true);
        let mut has_get_index = false;
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::bytecode::unpack(chunk.code[ip]);
            if opcode == super::bytecode::op::INT_GET_INDEX {
                has_get_index = true;
            }
            ip += 1 + usize::from(super::bytecode::has_imm(opcode));
        }
        assert!(has_get_index, "a non-add consumer emits INT_GET_INDEX");
    }

    #[test]
    fn dense_array_reads_match_the_boxed_path() {
        let steady = "var a = [1, 2, 3, 4, 5, 6, 7, 8]; var s = 0;\
                      for (var i = 0; i < 2000; i++) { s += a[i & 7]; } s";
        assert_number_both(steady, 9000.0);

        let boxed = "var a = [1, 2, 3, 4, 5, 6, 7, 8]; var s = 0;\
                     for (var i = 0; i < 2000; i++) { s += a[i & 7]; if (i < 0) {} } s";
        assert_eq!(number(boxed), 9000.0);
        assert_number_both(
            "var a = [1, 2, 3, 4]; var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i] * 2; } s",
            20.0,
        );
        assert_number_both(
            "var a = [1, 2, 3, 4]; var s = 0;\
             for (var i = 0; i < 4; i++) { s = a[i] * 2; } s",
            8.0,
        );
    }

    #[test]
    fn dense_array_invalid_indices_bail_to_the_boxed_path() {
        assert_number_both(
            "var a = [1, 2, 3]; var s = 0;\
             for (var i = 0; i < 5; i++) { s += a[i] | 0; } s",
            6.0,
        );
        assert_number_both(
            "var a = [10, 20, 30]; var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i - 1] | 0; } s",
            60.0,
        );
        assert_number_both(
            "var a = [1, 2, 3]; var s = 0;\
             for (var i = 0; i < 3; i++) { s += a[-1] | 0; } s",
            0.0,
        );
        assert_number_both(
            "var a = [1, 2, 3, 4]; var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i * 0.5] | 0; } s",
            3.0,
        );
        assert_number_both(
            "var a = [1, 2, 3]; var s = 0;\
             for (var i = 0.5; i < 3; i++) { s += a[i & 0] | 0; } s",
            3.0,
        );
    }

    #[test]
    fn dense_array_holes_bail_to_the_boxed_path() {
        assert_number_both(
            "var a = [1, 2, 3]; Reflect.deleteProperty(a, '1'); var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i] | 0; } s",
            4.0,
        );
        assert_number_both(
            "var a = [1, 2, 3, 4]; Reflect.deleteProperty(a, '2'); var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i] | 0; } s",
            7.0,
        );
    }

    #[test]
    fn dense_array_guard_declines_non_arrays() {
        assert_number_both(
            "var a = { length: 1 }; a[0] = 7; var s = 0;\
             for (var i = 0; i < 3; i++) { s += a[i & 0] | 0; } s",
            21.0,
        );
        assert_number_both(
            "var a = new Int32Array([1, 2, 3, 4]); var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i]; } s",
            10.0,
        );
    }

    #[test]
    fn dense_array_reads_refresh_after_mutation_and_reassignment() {
        assert_number_both(
            "var a = [1, 2, 3, 4]; var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i]; }\
             a[1] = 20;\
             for (var i = 0; i < 4; i++) { s += a[i]; }\
             a = [10, 20, 30, 40];\
             for (var i = 0; i < 4; i++) { s += a[i]; } s",
            138.0,
        );
        assert_number_both(
            "function sum(a) { var s = 0; for (var i = 0; i < 3; i++) { s += a[i]; } return s; }\
             var first = sum([1, 2, 3]); var second = sum([10, 20, 30]);\
             first * 100 + second",
            660.0,
        );
    }

    #[test]
    fn dense_array_non_int_elements_bail_to_the_boxed_path() {
        assert_number_both(
            "var a = [1, 2, 1.5, 4]; var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i]; } s",
            8.5,
        );
        assert_number_both(
            "var a = ['2', '3']; var s = 0;\
             for (var i = 0; i < 2; i++) { s += a[i] * 1; } s",
            5.0,
        );
        assert_number_both(
            "var a = [2147483648, 1]; var s = 0;\
             for (var i = 0; i < 2; i++) { s += a[i]; } s",
            2_147_483_649.0,
        );
    }

    #[test]
    fn dense_array_accessors_bail_to_the_boxed_path() {
        assert_number_both(
            "var n = 0;\
             var a = [1, 2, 3];\
             Object.defineProperty(a, '1', { get: function () { n++; return 5; } });\
             var s = 0;\
             for (var i = 0; i < 3; i++) { s += a[i]; }\
             s * 10 + n",
            91.0,
        );
        assert_number_both(
            "var proto = {};\
             var n = 0;\
             Object.defineProperty(proto, '1', { get: function () { n++; return 7; } });\
             var a = [1];\
             Object.setPrototypeOf(a, proto);\
             a.length = 2;\
             var s = 0;\
             for (var i = 0; i < 2; i++) { s += a[i]; }\
             s * 10 + n",
            81.0,
        );
    }

    #[test]
    fn dense_array_mixed_named_and_computed_reads_decline_the_int_region() {
        let source = "var a = [1, 2]; var s = 0;\
                      for (var i = 0; i < 2; i++) { s += a[i] + a.length; } s";
        assert!(compiled_chunk(source, true).int_regions.is_empty());
        assert_number_both(source, 7.0);
    }

    #[test]
    fn hoisted_member_reads_match_the_boxed_path() {
        for source in [
            "var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
             var s = 0;
             for (var i = 0; i < 100; i++) {
               s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
             }
             s",
            "function run() {
               var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
               var s = 0;
               for (var i = 0; i < 100; i++) {
                 s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
               }
               return s;
             }
             run()",
        ] {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused.as_number(), Some(3600.0), "source: {source}");
            assert_eq!(fused, unfused, "source: {source}");
        }

        let self_compound = "var s = 1;
             for (var i = 0; i < 4; i++) {
               s += s;
             }
             s";
        let fused = run_vm2_with_fusion(self_compound, true).expect("fused self compound");
        let unfused = run_vm2_with_fusion(self_compound, false).expect("unfused self compound");
        assert_eq!(fused.as_number(), Some(16.0));
        assert_eq!(fused, unfused);

        let mixed_compound = "var o = { a: 1 };
             var s = 1;
             for (var i = 0; i < 4; i++) {
               s += o.a + s;
             }
             s";
        let fused = run_vm2_with_fusion(mixed_compound, true).expect("fused mixed compound");
        let unfused = run_vm2_with_fusion(mixed_compound, false).expect("unfused mixed compound");
        assert_eq!(fused.as_number(), Some(31.0));
        assert_eq!(fused, unfused);
    }

    #[test]
    fn hoisted_member_read_guards_decline_getters_and_prototypes() {
        let getter = "var o = { a: 1 };
             var n = 0;
             Object.defineProperty(o, 'a', { get: function () { n++; return 2; } });
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += o.a;
             }
             s * 100 + n";
        let fused = run_vm2_with_fusion(getter, true).expect("fused getter run");
        let unfused = run_vm2_with_fusion(getter, false).expect("unfused getter run");
        assert_eq!(fused.as_number(), Some(1005.0));
        assert_eq!(fused, unfused);

        let prototype = "var p = { a: 4 };
             var o = Object.create(p);
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += o.a;
             }
             s";
        let fused = run_vm2_with_fusion(prototype, true).expect("fused prototype run");
        let unfused = run_vm2_with_fusion(prototype, false).expect("unfused prototype run");
        assert_eq!(fused.as_number(), Some(20.0));
        assert_eq!(fused, unfused);
    }

    #[test]
    fn hoisted_member_read_guards_decline_non_int_values() {
        let cases = [
            (
                "var o = { a: 1.5 };
                 var s = 0;
                 for (var i = 0; i < 4; i++) {
                   s += o.a;
                 }
                 s",
                6.0,
            ),
            (
                "var o = { a: '2' };
                 var s = 0;
                 for (var i = 0; i < 4; i++) {
                   s = o.a * 2;
                 }
                 s",
                4.0,
            ),
            (
                "var o = { a: 2147483648 };
                 var s = 0;
                 for (var i = 0; i < 3; i++) {
                   s += o.a;
                 }
                 s",
                6_442_450_944.0,
            ),
        ];
        for (source, expected) in cases {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused.as_number(), Some(expected), "source: {source}");
            assert_eq!(fused, unfused, "source: {source}");
        }
        assert_eq!(
            number("var o = { a: -0 }; var s = 5; for (var i = 0; i < 2; i++) { s = o.a; } 1 / s"),
            f64::NEG_INFINITY
        );
    }

    #[test]
    fn hoisted_member_reads_refresh_before_each_loop_entry() {
        let source = "var o = { a: 1 };
             o.a = 5;
             var s = 0;
             for (var i = 0; i < 4; i++) {
               s += o.a;
             }
             s";
        assert_eq!(number(source), 20.0);

        let repeated = "function sum(o) {
               var s = 0;
               for (var i = 0; i < 3; i++) {
                 s += o.a;
               }
               return s;
             }
             var o = { a: 1 };
             var first = sum(o);
             o.a = 4;
             var second = sum(o);
             first * 100 + second";
        let fused = run_vm2_with_fusion(repeated, true).expect("fused repeated run");
        let unfused = run_vm2_with_fusion(repeated, false).expect("unfused repeated run");
        assert_eq!(fused.as_number(), Some(312.0));
        assert_eq!(fused, unfused);
    }

    #[test]
    fn invariant_int_expressions_match_the_boxed_path() {
        for source in [
            "var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
             var s = 0;
             for (var i = 0; i < 100; i++) {
               s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
             }
             s",
            "var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
             var s = 0;
             for (var i = 0; i < 100; i++) {
               s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
               if (i < 0) {}
             }
             s",
            "var o = { a: 2147483647, b: 1 };
             var s = 0;
             for (var i = 0; i < 3; i++) {
               s += o.a + o.b;
             }
             s",
            "var o = { a: 1.5, b: 2 };
             var s = 0;
             for (var i = 0; i < 4; i++) {
               s += o.a + o.b;
             }
             s",
            "var o = { a: 2, b: 3, c: 4 };
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += -o.a + (o.b * o.c) + (~o.a) + (o.b << 1) + ((o.a & o.b) | 1);
             }
             s",
            "var o = { a: 2147483647, b: 1 };
             var s = 0;
             for (var i = 0; i < 3; i++) {
               s = (s + ((o.a + o.b) | 0)) | 0;
             }
             s",
            "var o = { a: 2, b: 3 };
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += (o.a + o.b) * i;
             }
             s",
            "var o = { a: 2, b: 3 };
             var s = 1;
             for (var i = 0; i < 4; i++) {
               s += o.a + o.b + s;
             }
             s",
            "var s = 0;
             for (var i = 0; i < 5; i++) {
               s += 1 + 2;
             }
             s",
            "var s = 1;
             for (var i = 0; i < 4; i++) {
               s += s;
             }
             s",
        ] {
            let fused = run_vm2_with_fusion(source, true)
                .unwrap_or_else(|error| panic!("fused run failed: {error}"));
            let unfused = run_vm2_with_fusion(source, false)
                .unwrap_or_else(|error| panic!("unfused run failed: {error}"));
            assert_eq!(fused, unfused, "source: {source}");
        }

        assert_eq!(
            number(
                "var o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
\
                 var s = 0;
\
                 for (var i = 0; i < 100; i++) {
\
                   s += o.a + o.b + o.c + o.d + o.e + o.f + o.g + o.h;
\
                 }
\
                 s"
            ),
            3600.0
        );
        assert_eq!(
            number(
                "var o = { a: 2147483647, b: 1 };
\
                 var s = 0;
\
                 for (var i = 0; i < 3; i++) { s += o.a + o.b; }
\
                 s"
            ),
            6_442_450_944.0
        );
        assert_eq!(
            number(
                "var o = { a: 1.5, b: 2 };
\
                 var s = 0;
\
                 for (var i = 0; i < 4; i++) { s += o.a + o.b; }
\
                 s"
            ),
            14.0
        );
        assert_eq!(
            number(
                "var o = { a: 2, b: 3, c: 4 };
\
                 var s = 0;
\
                 for (var i = 0; i < 5; i++) {
\
                   s += -o.a + (o.b * o.c) + (~o.a) + (o.b << 1) + ((o.a & o.b) | 1);
\
                 }
\
                 s"
            ),
            80.0
        );
        assert_eq!(
            number(
                "var o = { a: 2147483647, b: 1 };
\
                 var s = 0;
\
                 for (var i = 0; i < 3; i++) { s = (s + ((o.a + o.b) | 0)) | 0; }
\
                 s"
            ),
            -2_147_483_648.0
        );
        assert_eq!(
            number(
                "var o = { a: 2, b: 3 };
\
                 var s = 0;
\
                 for (var i = 0; i < 5; i++) { s += (o.a + o.b) * i; }
\
                 s"
            ),
            50.0
        );
        assert_eq!(
            number(
                "var o = { a: 2, b: 3 };
\
                 var s = 1;
\
                 for (var i = 0; i < 4; i++) { s += o.a + o.b + s; }
\
                 s"
            ),
            91.0
        );
        assert_eq!(
            number("var s = 0; for (var i = 0; i < 5; i++) { s += 1 + 2; } s"),
            15.0
        );
        assert_eq!(
            number("var s = 1; for (var i = 0; i < 4; i++) { s += s; } s"),
            16.0
        );

        let string_source = "var o = { a: 'x', b: 'y' };
\
             var s = '';
\
             for (var i = 0; i < 3; i++) { s += o.a + o.b; }
\
             s";
        let fused = run_vm2_with_fusion(string_source, true).expect("fused string run");
        let unfused = run_vm2_with_fusion(string_source, false).expect("unfused string run");
        assert_eq!(
            fused
                .as_string()
                .map(|value| value.to_string_lossy().to_string()),
            Some("xyxyxy".to_string())
        );
        assert_eq!(fused, unfused);
    }

    #[test]
    fn builder_loops_match_boxed_string_concatenation() {
        assert_number_both(
            "function f() {\
               var s = '';\
               var n = 0;\
               for (var i = 0; i < 1000; i++) { s += 'x'; n += s.length; }\
               return n;\
             }\
             f()",
            500_500.0,
        );
        assert_text_both(
            "function f() {\
               var s = 5;\
               var n = 0;\
               for (var i = 0; i < 4; i++) { s += 'x'; n += s.length; }\
               return s + '|' + n;\
             }\
             f()",
            "5xxxx|14",
        );
        assert_text_both(
            "function f() {\
               var s = '';\
               for (var i = 0; i < 4; i++) { s += i; }\
               return s;\
             }\
             f()",
            "0123",
        );
        assert_text_both(
            "function f() {\
               var s = '';\
               var n = '5';\
               for (var i = 0; i < 3; i++) { s += 'x'; n += s.length; }\
               return s + '|' + n;\
             }\
             f()",
            "xxx|5123",
        );
        assert_text_both(
            "function f() {\
               var s = '';\
               var v = 7;\
               for (var i = 0; i < 3; i++) { s += v; }\
               return s;\
             }\
             f()",
            "777",
        );
    }

    #[test]
    fn number_regions_handle_f64_accumulation_and_loop_var_decls() {
        assert_number_both(
            "const K = 3;\
             function f() {\
               var k = K;\
               var s = 0;\
               for (var i = 0; i < 100000; i++) { s += i * 3 + k; }\
               return s;\
             }\
             f()",
            15_000_150_000.0,
        );
        assert_number_both(
            "function f() {\
               var MASK = 1023;\
               var s = 0;\
               for (var i = 0; i < 100000; i++) {\
                 var k = i & MASK;\
                 s = (s + k) | 0;\
               }\
               return s;\
             }\
             f()",
            51_031_728.0,
        );
        assert_number_both(
            "function f(x) {\
               var s = 0;\
               for (var i = 0; i < 4; i++) { s += (i * x) | 0; }\
               return s;\
             }\
             f(1.5)",
            8.0,
        );
        assert_number_both(
            "function f() {\
               var a = 2147483647;\
               var b = 1;\
               var s = 0;\
               for (var i = 0; i < 3; i++) { s = (s + ((a + b) | 0)) | 0; }\
               return s;\
             }\
             f()",
            -2_147_483_648.0,
        );
        assert_number_both(
            "function f() {\
               var k = 10;\
               var s = 0;\
               for (var i = 0; i < 3; i++) { s += k; var k = i; }\
               return s;\
             }\
             f()",
            11.0,
        );
    }

    #[test]
    fn int_regions_support_remainder_and_read_only_globals() {
        assert_number_both(
            "var s = 0;\
             for (var i = 0; i < 4; i++) { s += (-7 - i) % 3; }\
             s",
            -4.0,
        );
        assert_number_both(
            "const K = 3;\
             var s = 0;\
             for (var i = 0; i < 5; i++) { s += (i * 7 + K) % 4; }\
             s",
            9.0,
        );
        assert_number_both(
            "function f() {\
               const K = 4;\
               var s = 0;\
               for (var i = 0; i < 5; i++) { s += i * K; }\
               return s;\
             }\
             f()",
            40.0,
        );
        assert_text_both(
            "var d = 0;\
             var s = 0;\
             for (var i = 0; i < 3; i++) { s += (i + 1) % d; }\
             s + ''",
            "NaN",
        );
        assert_number_both(
            "var k = 2;\
             var s = 0;\
             for (var i = 0; i < 4; i++) { s += i * k; k = k + 1; }\
             s * 100 + k",
            2606.0,
        );
    }

    #[test]
    fn invariant_int_expressions_decline_getters_and_prototypes() {
        let getter = "var o = { a: 1, b: 2 };
             var n = 0;
             Object.defineProperty(o, 'a', { get: function () { n++; return 3; } });
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += o.a + o.b;
             }
             s * 100 + n";
        let fused = run_vm2_with_fusion(getter, true).expect("fused getter run");
        let unfused = run_vm2_with_fusion(getter, false).expect("unfused getter run");
        assert_eq!(fused.as_number(), Some(2505.0));
        assert_eq!(fused, unfused);

        let prototype = "var p = { a: 4, b: 1 };
             var o = Object.create(p);
             var s = 0;
             for (var i = 0; i < 5; i++) {
               s += o.a + o.b;
             }
             s";
        let fused = run_vm2_with_fusion(prototype, true).expect("fused prototype run");
        let unfused = run_vm2_with_fusion(prototype, false).expect("unfused prototype run");
        assert_eq!(fused.as_number(), Some(25.0));
        assert_eq!(fused, unfused);
    }

    #[test]
    fn invariant_int_expressions_refresh_before_each_loop_entry() {
        let source = "var o = { a: 1, b: 2 };
             o.a = 5;
             var s = 0;
             for (var i = 0; i < 4; i++) {
               s += o.a + o.b;
             }
             s";
        assert_eq!(number(source), 28.0);

        assert_number_both(
            "var o = { a: 1, b: 2 };
\
             var s = 0;
\
             for (var i = 0; i < 2; i++) { s += o.a + o.b; }
\
             o.a = 10;
\
             for (var i = 0; i < 2; i++) { s += o.a + o.b; }
\
             s",
            30.0,
        );

        let repeated = "function sum(o) {
               var s = 0;
               for (var i = 0; i < 3; i++) {
                 s += o.a + o.b;
               }
               return s;
             }
             var o = { a: 1, b: 2 };
             var first = sum(o);
             o.a = 4;
             var second = sum(o);
             first * 100 + second";
        let fused = run_vm2_with_fusion(repeated, true).expect("fused repeated run");
        let unfused = run_vm2_with_fusion(repeated, false).expect("unfused repeated run");
        assert_eq!(fused.as_number(), Some(918.0));
        assert_eq!(fused, unfused);
    }

    #[test]
    fn register_window_resizes_across_calls_and_returns() {
        let source = "function inner(x) {\n\
               var a = x + 1;\n\
               var b = a * 2;\n\
               return a + b;\n\
             }\n\
             function outer(x) {\n\
               var p = x + 3;\n\
               var q = inner(p);\n\
               var r = q + bonus;\n\
               return r + p;\n\
             }\n\
             var bonus = 5;\n\
             var s = 0;\n\
             for (var i = 0; i < 4; i++) { s = outer(s); }\n\
             s";
        assert_eq!(number(source), 1700.0);
        let fused = run_vm2_with_fusion(source, true).expect("fused run");
        let unfused = run_vm2_with_fusion(source, false).expect("unfused run");
        assert_eq!(fused, unfused);
    }

    #[test]
    fn global_cache_handles_shape_changes_deletes_and_lexical_bindings() {
        assert_eq!(
            number(
                "var p = 1;\n\
                 var x = 13;\n\
                 var g = globalThis;\n\
                 function readX() { return x; }\n\
                 var a = readX();\n\
                 g.added = 1;\n\
                 var b = readX();\n\
                 Reflect.deleteProperty(g, 'p');\n\
                 var c = readX();\n\
                 a * 100 + b * 10 + c"
            ),
            1443.0
        );

        assert_eq!(
            number(
                "let n = 1;\n\
                 function bump() { n = n + 2; return n; }\n\
                 bump(); bump(); n"
            ),
            5.0
        );
    }

    #[test]
    fn array_index_fast_paths_fall_back_to_the_generic_property_path() {
        assert_eq!(
            number(
                "var seen = 0;\n\
                 var proto = {};\n\
                 Object.defineProperty(proto, '1', {\n\
                   get: function () { return 77; },\n\
                   set: function (v) { seen = v; }\n\
                 });\n\
                 var a = [1];\n\
                 Object.setPrototypeOf(a, proto);\n\
                 a.length = 2;\n\
                 var before = a[1];\n\
                 a[1] = 5;\n\
                 before + a[1] * 10 + seen * 1000"
            ),
            5847.0
        );

        assert_eq!(
            number(
                "var a = [10, 20, 30];\n\
                 var r1 = a[1];\n\
                 Reflect.deleteProperty(a, '1');\n\
                 var r2 = a[1];\n\
                 var r3 = a[9];\n\
                 a[1] = 4;\n\
                 var o = {};\n\
                 o[0] = 7;\n\
                 var r4 = o[0];\n\
                 var b = [1, 2];\n\
                 Object.defineProperty(b, '0', { value: 5, writable: false, enumerable: true, configurable: true });\n\
                 var r5 = b[0];\n\
                 var r6 = b[1];\n\
                 var s = r1;\n\
                 if (r2 === undefined) { s = s + 1; }\n\
                 if (r3 === undefined) { s = s + 2; }\n\
                 s + a[1] * 10 + r4 * 100 + r5 * 1000 + r6 * 10000"
            ),
            25763.0
        );
    }

    #[test]
    fn call_cache_handles_monomorphic_and_changing_callees() {
        assert_eq!(
            number(
                "function f(x) { return x + 1; }\n\
                 function g(x) { return x * 2; }\n\
                 function apply(fn, x) { return fn(x); }\n\
                 var a = apply(f, 1);\n\
                 var b = apply(f, 2);\n\
                 var c = apply(g, 3);\n\
                 var d = apply(f, 4);\n\
                 a + b * 10 + c * 100 + d * 1000"
            ),
            5632.0
        );
    }

    #[test]
    fn call_cell_replaces_the_cached_chunk_when_the_callee_changes() {
        assert_eq!(
            number(
                "function f(a) { return a + 1; }\n\
                 function g(a) { return a * 3; }\n\
                 var s = 1;\n\
                 for (var i = 0; i < 6; i++) {\n\
                   s = (i % 2 === 0 ? f : g)(s);\n\
                 }\n\
                 s"
            ),
            66.0
        );
    }

    #[test]
    fn context_free_callees_preserve_semantics_for_numbers_and_other_arguments() {
        assert_eq!(
            number(
                "function add(a, b) { return a + b; }\n\
                 var s = 0;\n\
                 for (var i = 0; i < 20; i++) { s = add(s, i); }\n\
                 s + add(1, 2)"
            ),
            193.0
        );
        assert_eq!(
            text(
                "function add(a, b) { return a + b; }\n\
                 add('a', 'b') + ':' + add(1.5, 2.5) + ':' + add({}, {})"
            ),
            "ab:4:[object Object][object Object]"
        );
        assert_eq!(
            number(
                "function add(a, b) { return a + b; }\n\
                 function outer(x) { return add(x, 1) + globalThis.base; }\n\
                 globalThis.base = 10;\n\
                 outer(4)"
            ),
            15.0
        );
        assert_eq!(
            number(
                "function make(x) { return function (y) { return x + y; }; }\n\
                 var add3 = make(3);\n\
                 add3(4)"
            ),
            7.0
        );
    }

    #[test]
    fn leaf_lane_marks_numeric_and_env_read_bodies_only() {
        let program = parser::parse_script(
            "function add(a, b) { return a + b; }\n\
             function branchy(a) { if (a) { return 1; } return 2; }\n\
             function captured(x) { return function (y) { return x + y; }; }\n\
             function readGlobal(a) { return a + outside; }\n\
             function calls(a) { return add(a, 1); }\n\
             add(1, 2)",
        )
        .expect("parse");
        let chunk = compiler::compile_script_with(&program, false, true).expect("compile");
        assert!(super::exec::leaf_eligible(&chunk.functions[0].chunk));
        assert!(chunk.functions[0].chunk.context_free);
        assert!(!super::exec::leaf_eligible(&chunk.functions[1].chunk));
        assert!(!super::exec::leaf_eligible(&chunk.functions[2].chunk));
        assert!(!chunk.functions[2].chunk.env_leaf);
        assert!(super::exec::leaf_eligible(
            &chunk.functions[2].chunk.functions[0].chunk
        ));
        assert!(chunk.functions[2].chunk.functions[0].chunk.env_leaf);
        assert!(!chunk.functions[3].chunk.context_free);
        assert!(chunk.functions[3].chunk.env_leaf);
        assert!(!super::exec::leaf_eligible(&chunk.functions[4].chunk));
    }

    #[test]
    fn leaf_calls_handle_numbers_arity_and_non_number_fallbacks() {
        assert_eq!(
            number(
                "function add(a, b) { return a + b; }\n\
                 var s = 0;\n\
                 for (var i = 0; i < 1000; i++) { s = add(s, i) | 0; }\n\
                 s"
            ),
            499500.0
        );
        assert_eq!(
            number(
                "function add(a, b) { return a + b; }\n\
                 function probe() {\n\
                   var a = add();\n\
                   var b = add(1);\n\
                   var c = add(1, 2, 3);\n\
                   return (a !== a ? 100 : 0) + (b !== b ? 10 : 0) + (c === 3 ? 1 : 0);\n\
                 }\n\
                 probe()"
            ),
            111.0
        );
        assert_eq!(
            text(
                "function add(a, b) { return a + b; }\n\
                 add('a', 'b') + ':' + add(1, 2, 3)"
            ),
            "ab:3"
        );
        assert_eq!(
            number("function add(a, b) { return a + b; } add(1.5, 2.5)"),
            4.0
        );
    }

    #[test]
    fn leaf_calls_preserve_recursion_closures_methods_and_constructors() {
        assert_eq!(
            number(
                "function fib(n) { if (n < 2) { return n; } return fib(n - 1) + fib(n - 2); }\n\
                 fib(10)"
            ),
            55.0
        );
        assert_eq!(
            number(
                "function add(a, b) { return a + b; }\n\
                 function outer(x) { return add(add(x, 1), 2); }\n\
                 outer(4)"
            ),
            7.0
        );
        assert_eq!(
            number(
                "function make(x) { return function (y) { return x + y; }; }\n\
                 make(3)(4)"
            ),
            7.0
        );
        assert_eq!(
            number(
                "function make() { return function (a, b) { return a + b; }; }\n\
                 make()(2, 5)"
            ),
            7.0
        );
        assert_eq!(
            number(
                "var o = { v: 10, m: function (x) { return this.v + x; } };\n\
                 o.m(5)"
            ),
            15.0
        );
        assert_eq!(
            number("var o = { m: function (a, b) { return a * b; } }; o.m(3, 4)"),
            12.0
        );
        assert_eq!(number("function C(x) { this.x = x; } new C(7).x"), 7.0);
        assert_eq!(
            number(
                "function C(x) { return x + 1; }\n\
                 var o = new C(5);\n\
                 (o instanceof C ? 100 : 0) + (typeof o === 'object' ? 10 : 0)"
            ),
            110.0
        );
    }

    #[test]
    fn leaf_call_cache_invalidates_when_callee_changes() {
        assert_eq!(
            number(
                "function f(a) { return a + 1; }\n\
                 function g(a) { return a * 2; }\n\
                 var s = 1;\n\
                 for (var i = 0; i < 5; i++) { s = ((i & 1) === 0 ? f : g)(s); }\n\
                 s"
            ),
            11.0
        );
    }

    #[test]
    fn leaf_and_generic_calls_preserve_caller_int_regions() {
        let source = "function add(a, b) { return a + b; }\n\
             function pick(a) { if (a > 0) { return a; } return -a; }\n\
             function caller(n) {\n\
               var s = 0;\n\
               for (var i = 0; i < n; i++) { s = (s + i) | 0; }\n\
               var t = 0;\n\
               for (var j = 0; j < n; j++) { t = add(t, j) | 0; }\n\
               var present = 0;\n\
               for (var k = 0; k < n; k++) { present = present + pick(k - 5); }\n\
               var u = 0;\n\
               for (var m = 0; m < n; m++) { u = (u + 1) | 0; }\n\
               return s + t + present + u;\n\
             }\n\
             caller(10)";
        let chunk = compiled_chunk(source, true);
        assert!(
            chunk
                .functions
                .iter()
                .any(|template| template.chunk.has_int_regions)
        );
        assert_number_both(source, 125.0);
    }

    #[test]
    fn leaf_calls_survive_gc_stress_in_allocation_heavy_caller() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        agent.set_gc_stress(true);
        let result = eval_vm2_in_realm(
            &mut agent,
            realm,
            "function add(a, b) { return a + b; }\n\
             function make(seed) { var object = { v: seed }; return object; }\n\
             var s = 0;\n\
             for (var i = 0; i < 40; i++) {\n\
               var o = { v: i };\n\
               var m = make(i);\n\
               var a = [o, m, { v: i + 1 }];\n\
               s = add(s, a.length + o.v + m.v) | 0;\n\
             }\n\
             s",
            true,
        );
        agent.set_gc_stress(false);
        let value = result.expect("gc-stress leaf calls");
        assert_eq!(value.as_number(), Some(1680.0));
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

    #[test]
    fn closure_binding_path_cache_tracks_instances_values_and_shadowing() {
        assert_number_both(
            "function bench() {\
               var base = 10;\
               var fns = [];\
               for (var i = 0; i < 4; i++) {\
                 fns.push((function (k) {\
                   return function (x) { return base + k + x; };\
                 })(i));\
               }\
               var s = 0;\
               for (var j = 0; j < 8; j++) { s += fns[j & 3](j); }\
               return s;\
             }\
             bench()",
            120.0,
        );
        assert_number_both(
            "var base = 100;\
             function bench() {\
               var base = 1;\
               var get = (function (k) {\
                 return function (x) { return base + k + x; };\
               })(2);\
               var s = 0;\
               for (var i = 0; i < 4; i++) { s += get(i); }\
               return s;\
             }\
             bench()",
            18.0,
        );
        assert_number_both(
            "function counter() {\
               let n = 0;\
               var inc = function () { n = n + 1; };\
               var get = function () { return n; };\
               inc(); inc(); inc();\
               return get();\
             }\
             counter()",
            3.0,
        );
        assert_number_both(
            "function make() {\
               const x = 7;\
               return function () { return x; };\
             }\
             var f = make();\
             f() + f()",
            14.0,
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion(
                "function outer() {\
                   const x = 1;\
                   var set = function () { x = 2; };\
                   set();\
                 }\
                 outer()",
                fuse,
            )
            .expect_err("writing a captured const must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
            let error = run_vm2_with_fusion(
                "function outer() {\
                   var read = function () { return x; };\
                   read();\
                   let x = 1;\
                 }\
                 outer()",
                fuse,
            )
            .expect_err("reading a captured binding before initialization must throw");
            assert_eq!(error.kind, ErrorKind::ReferenceError, "fuse: {fuse}");
        }
    }

    #[test]
    fn method_leaf_preserves_this_updates_and_falls_back() {
        assert_number_both(
            "function make(v) {\
               return {\
                 value: v,\
                 inc: function (x) { this.value += x; return this.value; },\
               };\
             }\
             var c = make(10);\
             var s = 0;\
             for (var i = 0; i < 5; i++) { s += c.inc(i); }\
             s * 100 + c.value",
            7020.0,
        );
        assert_text_both(
            "var o = { value: 10, add: function (x) { this.value += x; return this.value; } };\
             o.add('2') + ':' + o.value",
            "102:102",
        );
        assert_number_both(
            "function C() { this.x = 2; this.y = 3; }\
             C.prototype.sum = function () { return this.x + this.y; };\
             var s = 0;\
             for (var i = 0; i < 4; i++) { s += new C().sum(); }\
             s",
            20.0,
        );
    }

    #[test]
    fn constructor_presize_preserves_setters_order_and_skipped_fields() {
        assert_number_both(
            "function C(x) { this.a = x; }\
             var called = 0;\
             Object.defineProperty(C.prototype, 'a', {\
               set: function (v) { called = v; },\
             });\
             var o = new C(7);\
             called * 10 + (o.hasOwnProperty('a') ? 1 : 0)",
            70.0,
        );
        assert_number_both(
            "function C(x) { this.a = x; }\
             var first = new C(1);\
             var seen = 0;\
             Object.defineProperty(C.prototype, 'a', {\
               set: function (v) { seen = v; },\
             });\
             var second = new C(5);\
             seen * 10 + (second.hasOwnProperty('a') ? 1 : 0) + first.a",
            51.0,
        );
        assert_text_both(
            "function C(x) { this.y = x; this.x = x + 1; }\
             var o = new C(3);\
             Object.keys(o).join(',') + ':' + o.x + ':' + o.y",
            "y,x:4:3",
        );
        assert_number_both(
            "function C(x) {\
               this.a = x;\
               if (x < 0) { this.b = x; }\
             }\
             var o = new C(3);\
             ('b' in o ? 1 : 0) + o.a",
            3.0,
        );
    }

    #[test]
    fn nested_generator_keeps_its_own_loop_binding_local() {
        assert_number_both(
            "function bench() {\
               function* counter() {\
                 var i = 0;\
                 while (true) { yield i++; }\
               }\
               var s = 0;\
               var g = counter();\
               for (var i = 0; i < 20; i++) { s += g.next().value; }\
               return s;\
             }\n\
             bench()",
            190.0,
        );
    }

    #[test]
    fn constructors_set_prototype_this_and_apply_return_rule() {
        assert_eq!(
            number(
                "function C(x) { this.x = x; }\n\
                 C.prototype.get = function () { return this.x; };\n\
                 (new C(5)).get()"
            ),
            5.0
        );
        assert_eq!(
            number(
                "function C() { this.x = 1; return { y: 2 }; }\n\
                 var o = new C();\n\
                 (o.x === undefined ? 0 : 100) + o.y"
            ),
            2.0
        );
        assert_eq!(
            number("function C() { this.x = 1; return 7; } new C().x"),
            1.0
        );
        assert_eq!(
            number(
                "function C() {}\n\
                 C.prototype = 5;\n\
                 var o = new C();\n\
                 Object.getPrototypeOf(o) === Object.prototype ? 1 : 0"
            ),
            1.0
        );
    }

    #[test]
    fn method_calls_bind_this_to_the_receiver() {
        assert_eq!(
            number(
                "var o = { v: 3, inc: function (x) { this.v = this.v + x; return this.v; } };\n\
                 o.inc(4) + o.inc(5)"
            ),
            19.0
        );
    }

    #[test]
    fn this_binding_respects_strict_and_sloppy_modes() {
        assert_eq!(
            number("var g = this; function f() { return this === g; } f() ? 1 : 0"),
            1.0
        );
        assert_eq!(
            number(
                "\"use strict\";\n\
                 function f() { return this === undefined; }\n\
                 f() ? 1 : 0"
            ),
            1.0
        );
        assert_eq!(
            number(
                "function f() { \"use strict\"; return this === undefined; }\n\
                 f() ? 1 : 0"
            ),
            1.0
        );
    }

    #[test]
    fn direct_this_slot_preserves_this_binding_modes() {
        assert_number_both(
            "var g = this;\n\
             function f() { return this === g; }\n\
             f() ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "function f() { return this; }\n\
             var o = {};\n\
             f.call(o) === o ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "\"use strict\";\n\
             function f() { return this === undefined; }\n\
             f() ? 1 : 0",
            1.0,
        );
        assert_text_both("function f() { return typeof this; } f.call(5)", "object");
        assert_number_both(
            "\"use strict\";\n\
             function F() { var a = () => this; return a(); }\n\
             F.call(42) === 42 ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "function C(x) { this.x = x; }\n\
             new C(7).x",
            7.0,
        );
    }

    #[test]
    fn non_leaf_calls_preserve_recursion_arity_and_extra_arguments() {
        assert_number_both(
            "function make(k) {\n\
               return function rec(n) {\n\
                 if (n < 2) { return this.x + k + n; }\n\
                 return rec.call(this, n - 1) + rec.call(this, n - 2);\n\
               };\n\
             }\n\
             make(10).call({ x: 100 }, 5)",
            885.0,
        );
        assert_number_both(
            "function f(a, b) {\n\
               return (a === undefined ? 100 : 0) + (b === undefined ? 10 : 0) + this.z;\n\
             }\n\
             f.call({ z: 1 }, 5, 6, 7) * 1000 + f.call({ z: 1 })",
            1111.0,
        );
    }

    #[test]
    fn non_leaf_calls_propagate_throws_across_frames() {
        let source = "function deep(n) {\n\
             if (n === 0) { throw 7; }\n\
             return this.step + deep.call(this, n - 1);\n\
           }\n\
           var o = { step: 1, deep: deep };\n\
           o.deep(4)";
        for fuse in [true, false] {
            let error = run_vm2_with_fusion(source, fuse).expect_err("throw must cross frames");
            assert_eq!(error.value, Some(Value::Number(7.0)));
        }
    }

    #[test]
    fn non_leaf_calls_handle_rotating_closures_and_computed_callees() {
        assert_number_both(
            "function make(k) { return function (x) { return k + x; }; }\n\
             var fns = [];\n\
             for (var i = 0; i < 40; i++) { fns.push(make(i)); }\n\
             var s = 0;\n\
             for (var j = 0; j < 120; j++) { s += fns[j % 40](j); }\n\
             s",
            9480.0,
        );
        assert_number_both(
            "var a = [function (x) { return x + 1; }, function (x) { return x + 2; }];\n\
             var k = { toString: function () { return '1'; } };\n\
             a[0](1) * 100 + a[k](1)",
            203.0,
        );
    }

    #[test]
    fn non_leaf_calls_preserve_caller_int_regions() {
        let source = "var o = { base: 1, add: function (x) { return this.base + x; } };\n\
             function caller(n) {\n\
               var s = 0;\n\
               for (var i = 0; i < n; i++) { s = (s + i) | 0; }\n\
               var t = 0;\n\
               for (var j = 0; j < n; j++) { t = (t + o.add(j + s)) | 0; }\n\
               var u = 0;\n\
               for (var k = 0; k < n; k++) { u = (u + k) | 0; }\n\
               return s + t + u;\n\
             }\n\
             caller(10)";
        assert_number_both(source, 595.0);
        let chunk = compiled_chunk(source, true);
        assert!(
            chunk
                .functions
                .iter()
                .any(|template| template.chunk.has_int_regions)
        );
    }

    #[test]
    fn non_leaf_calls_survive_gc_stress() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        agent.set_gc_stress(true);
        let result = eval_vm2_in_realm(
            &mut agent,
            realm,
            "function make(k) {\n\
               return function (x) {\n\
                 this.total = (this.total | 0) + k + x;\n\
                 return this;\n\
               };\n\
             }\n\
             var s = 0;\n\
             for (var i = 0; i < 40; i++) {\n\
               var obj = { total: 0, f: make(i) };\n\
               var r = [{ v: i }, { v: i + 1 }];\n\
               obj.f(1);\n\
               s += obj.total + r[0].v + r[1].v;\n\
             }\n\
             s",
            true,
        );
        agent.set_gc_stress(false);
        let value = result.expect("gc-stress non-leaf calls");
        assert_eq!(value.as_number(), Some(2420.0));
    }

    #[test]
    fn for_head_let_closure_capture_is_per_iteration() {
        assert_eq!(
            number(
                "var fns = [];\n\
                 for (let i = 0; i < 3; i++) {\n\
                   fns.push(function () { return i; });\n\
                 }\n\
                 fns[0]() + fns[1]() + fns[2]()"
            ),
            3.0
        );
    }

    #[test]
    fn switch_selects_cases_and_honours_break_and_fallthrough() {
        assert_eq!(
            number(
                "var r = 0;\n\
                 for (var i = 0; i < 4; i++) {\n\
                   switch (i & 3) {\n\
                     case 0: r += 1; break;\n\
                     case 1: r += 2;\n\
                     case 2: r += 4; break;\n\
                     default: r += 8; break;\n\
                   }\n\
                 }\n\
                 r"
            ),
            19.0
        );
    }

    #[test]
    fn unsupported_top_level_scripts_fall_back() {
        let mut agent = Agent::new();
        let _realm = agent.initialize_host_defined_realm().expect("realm");
        let program = parser::parse_script("typeof arguments").expect("parse");
        assert!(matches!(
            super::try_run_script(&mut agent, &program, false),
            Ok(None)
        ));
    }

    #[test]
    fn template_literal_concatenates_substitutions_in_order() {
        assert_eq!(
            text(
                "var log = [];\n\
                 var obj = { toString: function () { log.push('S'); return 'T'; } };\n\
                 var i = 0;\n\
                 var r = `a${ log.push('1'), i++ }b${ obj }c${ log.push('2'), i }d`;\n\
                 r + ':' + log.join('')"
            ),
            "a0bTc1d:1S2"
        );
    }

    #[test]
    fn regexp_literal_creates_a_fresh_object_per_evaluation() {
        assert_eq!(
            text(
                "function make() { return /ab/g; }\n\
                 var a = make();\n\
                 var b = make();\n\
                 a.lastIndex = 3;\n\
                 (a === b ? 1 : 0) + ':' + a.source + ':' + b.flags + ':' + b.lastIndex"
            ),
            "0:ab:g:0"
        );
    }

    #[test]
    fn script_re_evaluation_accumulates_values_in_slots() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        let source = "var total; total = (total || 0) + 1; total";
        let first = eval_vm2_in_realm(&mut agent, realm, source, true).expect("first");
        let second = eval_vm2_in_realm(&mut agent, realm, source, true).expect("second");
        assert_eq!(first.as_number(), Some(1.0));
        assert_eq!(second.as_number(), Some(2.0));
    }

    #[test]
    fn cross_script_closures_observe_flushed_and_reloaded_slots() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        eval_vm2_in_realm(
            &mut agent,
            realm,
            "var x = 0;\n\
             function probe() { return x; }\n\
             function bump(v) { x = v; return x; }",
            true,
        )
        .expect("prior script");
        let accumulated = eval_vm2_in_realm(
            &mut agent,
            realm,
            "var x = 0;\n\
             var seen = 0;\n\
             for (var i = 0; i < 3; i++) {\n\
               x = x + 1;\n\
               seen = seen + probe();\n\
             }\n\
             bump(42);\n\
             seen * 100 + x",
            true,
        )
        .expect("slot script");
        assert_eq!(accumulated.as_number(), Some(642.0));
    }

    #[test]
    fn patched_char_code_at_fallback_syncs_slots() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        eval_vm2_in_realm(
            &mut agent,
            realm,
            "var x = 0;\n\
             function bumpCodeAt(i) { x = x + i; return x; }",
            true,
        )
        .expect("prior script");
        let result = eval_vm2_in_realm(
            &mut agent,
            realm,
            "var x = 100;\n\
             var str = 'abc';\n\
             var orig = String.prototype.charCodeAt;\n\
             String.prototype.charCodeAt = bumpCodeAt;\n\
             var code = str.charCodeAt(5);\n\
             String.prototype.charCodeAt = orig;\n\
             var after = x;\n\
             code * 1000 + after",
            true,
        )
        .expect("patched charCodeAt");
        assert_eq!(result.as_number(), Some(105_105.0));
    }

    #[test]
    fn slot_script_throw_skips_the_epilogue() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        let thrown = eval_vm2_in_realm(&mut agent, realm, "var x = 5; throw 2;", true);
        assert!(thrown.is_err());
        let value = eval_vm2_in_realm(&mut agent, realm, "x", true).expect("read x");
        assert!(value.is_undefined());
    }

    #[test]
    fn slot_script_hoisting_duplicates_and_unassigned_vars() {
        assert_eq!(number("x; var x = 1; x"), 1.0);
        assert_eq!(number("var x; var x = 1; x"), 1.0);
        assert_eq!(
            text("var x = 5; typeof x + ':' + typeof missing"),
            "number:undefined"
        );
        assert!(number("'use strict'; var Infinity; Infinity").is_infinite());
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        eval_vm2_in_realm(&mut agent, realm, "var x = 7;", true).expect("first");
        let kept = eval_vm2_in_realm(&mut agent, realm, "var x; x", true).expect("second");
        assert_eq!(kept.as_number(), Some(7.0));
        let via_global = eval_vm2_in_realm(&mut agent, realm, "x", true).expect("global");
        assert_eq!(via_global.as_number(), Some(7.0));
    }

    #[test]
    fn slot_script_global_accessors_observe_slot_sync() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        eval_vm2_in_realm(
            &mut agent,
            realm,
            "var seen = [];\n\
             Object.defineProperty(globalThis, 'x', {\n\
               get: function () { seen.push('g'); return 10; },\n\
               set: function (v) { seen.push('s' + v); },\n\
               configurable: true,\n\
             });",
            true,
        )
        .expect("define accessor");
        let result = eval_vm2_in_realm(&mut agent, realm, "var x = 5; x = x + 1; x", true)
            .expect("slot accessor");
        assert_eq!(result.as_number(), Some(6.0));
        let seen = eval_vm2_in_realm(&mut agent, realm, "seen.join(',')", true).expect("seen");
        assert_eq!(
            seen.as_string().map(|s| s.to_string_lossy()),
            Some("g,s6".into())
        );
    }

    #[test]
    fn slot_script_strict_write_to_non_writable_global_throws() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        eval_vm2_in_realm(
            &mut agent,
            realm,
            "Object.defineProperty(globalThis, 'locked', { value: 1, writable: false, configurable: true });",
            true,
        )
        .expect("define locked");
        let direct = eval_vm2_in_realm(&mut agent, realm, "'use strict'; var locked = 2;", true);
        assert_eq!(direct.map_err(|e| e.kind), Err(ErrorKind::TypeError));
        eval_vm2_in_realm(&mut agent, realm, "function consume() {}", true).expect("consume");
        let flushed = eval_vm2_in_realm(
            &mut agent,
            realm,
            "'use strict'; var locked = 2; consume();",
            true,
        );
        assert_eq!(flushed.map_err(|e| e.kind), Err(ErrorKind::TypeError));
    }

    #[test]
    fn slot_script_int_region_writes_back() {
        let source = "var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; } s";
        let chunk = compiled_chunk(source, true);
        assert_eq!(chunk.int_regions.len(), 1);
        assert!(
            chunk.int_regions[0]
                .binds
                .iter()
                .all(|b| matches!(b.target, super::bytecode::IntBindingTarget::Local { .. }))
        );
        assert_number_both(source, 45.0);
    }

    #[test]
    fn arguments_scripts_decline_vm2_and_run_default() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        for source in ["typeof arguments", "arguments[0]"] {
            for fuse in [true, false] {
                let program = parser::parse_script(source).expect("parse");
                let error = compiler::compile_script_with(&program, false, fuse)
                    .expect_err("top-level arguments must decline VM2");
                assert!(compiler::is_unsupported(&error), "{}", error.message);
                assert!(matches!(
                    super::try_run_script(&mut agent, &program, false),
                    Ok(None)
                ));
            }
        }
        let typeof_arguments =
            eval_default_in_realm(&mut agent, realm, "typeof arguments").expect("default path");
        assert_eq!(
            typeof_arguments
                .as_string()
                .expect("expected a string")
                .to_string_lossy(),
            "undefined"
        );
    }

    #[test]
    fn top_level_direct_eval_reads_and_mutates_script_bindings() {
        assert_text_both(
            r#"
            let a = 1; const b = 2; var c = 3;
            function f() { return 4; }
            class K { m() { return 5; } }
            eval("a = 10; c = 30; var d = 40; function g() { return 50; }");
            [a, b, c, d, typeof g, g(), new K().m(), f()].join('|')
            "#,
            "10|2|30|40|function|50|5|4",
        );
        assert_number_both("let x = 2; eval('x = x * 3'); x", 6.0);
        assert_number_both(
            "var n = 0; for (var i = 0; i < 3; i++) n += eval('i'); n",
            3.0,
        );
        assert_text_both(
            r#"
            var out = [];
            for (var i = 0; i < 30; i++) { var o = { v: i }; out.push(eval("o.v")); }
            out.length + ':' + out[10] + ':' + out[29]
            "#,
            "30:10:29",
        );
    }

    #[test]
    fn top_level_direct_eval_result_strictness_and_errors() {
        assert_text_both(
            "var o = {}; [String(eval(o) === o), String(eval()), String(eval(42)), \
             String(eval('1', '2'))].join('|')",
            "true|undefined|42|1",
        );
        assert_number_both("eval('1; 2; 3')", 3.0);
        assert_number_both("'use strict'; var x = 1; eval('var x = 2'); x", 1.0);
        assert_text_both(
            r#"
            'use strict';
            var caught = '';
            try { eval("undeclaredEvalStrict = 1"); } catch (e) { caught = e.name; }
            caught
            "#,
            "ReferenceError",
        );
        assert_text_both(
            r#"
            var out = '';
            try { eval('let let = 1'); } catch (e) { out += e.name + ':'; }
            try { eval('throw new TypeError("t")'); } catch (e) { out += e.name; }
            out
            "#,
            "SyntaxError:TypeError",
        );
        assert_text_both(
            r#"
            var log = [];
            function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }
            { using x = d(1); eval("log.push(2)"); }
            log.join(',')
            "#,
            "2,1",
        );
    }

    #[test]
    fn top_level_direct_eval_in_nested_scopes_with_and_classes() {
        assert_text_both(
            r#"
            var out = [];
            { let x = 1; eval("x = 2"); out.push(x); }
            for (let i = 0; i < 3; i++) { out.push(eval("i")); }
            try { throw 5; } catch (e) { eval("e = e + 1"); out.push(e); }
            switch (1) { case 1: let s = 1; eval("s = 9"); out.push(s); break; }
            out.join(',')
            "#,
            "2,0,1,2,6,9",
        );
        assert_text_both(
            r#"
            try { throw null; } catch (err) {
              eval('function err() {}');
              eval('function* err() {}');
              eval('async function err() {}');
              eval('async function* err() {}');
              eval('var err;');
              eval('for (var err; false; ) {}');
              eval('for (var err in []) {}');
              eval('for (var err of []) {}');
            }
            typeof err
            "#,
            "function",
        );
        assert_text_both(
            r#"
            var seen = '';
            var obj = { x: 7 };
            with (obj) { eval("seen = x"); }
            seen + ':' + obj.x
            "#,
            "7:7",
        );
        assert_text_both(
            r#"
            var r;
            with ({ eval: function (s) { return this.tag + ':' + s; }, tag: 'with' }) {
              r = eval('ignored');
            }
            r
            "#,
            "with:ignored",
        );
        assert_text_both(
            "function eval(s) { return 'shadow:' + s; } eval('arg')",
            "shadow:arg",
        );
        assert_text_both(
            r#"
            var out = [];
            class B {}
            class C extends (eval("B"), B) {
              #p = eval("5");
              [eval("'n'")]() { return eval("this.#p + 1"); }
              static { eval("out.push('sb')"); }
            }
            out.push(new C().n());
            out.join('|')
            "#,
            "sb|6",
        );
        assert_text_both(
            r#"
            function d(v) { return function (k) { k.tag = v; return k; }; }
            @d(eval("'tagged'")) class C {}
            C.tag
            "#,
            "tagged",
        );
    }

    #[test]
    fn function_templates_with_direct_eval_fall_back_and_run() {
        assert_text_both(
            r#"
            function f(a) {
              var b = 2;
              eval("a = a + 1; b = b + 2; var c = 3; function g() { return 4; }");
              return [a, b, c, g(), arguments[0]].join(',');
            }
            f(10)
            "#,
            "11,4,3,4,11",
        );
        assert_text_both(
            "function f(a, b) { return eval('arguments.length + \":\" + arguments[1]'); } f(1, 2)",
            "2:2",
        );
        assert_number_both(
            "function outer() { var v = 1; function inner() { eval('v = v + 1'); } inner(); return v; } outer()",
            2.0,
        );
        assert_text_both(
            r#"
            function F() {
              this.x = 5;
              this.get = () => eval("this.x + ':' + (new.target === F)");
            }
            var f = new F();
            f.get()
            "#,
            "5:true",
        );
        assert_text_both(
            r#"
            class Base { m() { return 'base'; } }
            class C extends Base {
              #p = 7;
              m() { return eval("super.m() + ':' + this.#p"); }
            }
            new C().m()
            "#,
            "base:7",
        );
        assert_number_both("function f(a = eval('2 + 3')) { return a; } f()", 5.0);
        assert_number_both(
            "function f() { 'use strict'; var x = 1; eval('var x = 9; x = 8'); return x; } f()",
            1.0,
        );
        assert_text_both(
            r#"
            class C {
              #p = eval("3");
              f = eval("4");
              static s = eval("this === C");
              static { eval("this.t = 'sb'"); }
              m() { return eval("this.f + this.#p"); }
            }
            var c = new C();
            [c.f, String(C.s), C.t, c.m()].join('|')
            "#,
            "4|true|sb|7",
        );
        assert_text_both(
            "function add(a, b) { return a + b; } function e() { return eval('add(2, 3)'); } e() + ':' + add(1, 1)",
            "5:2",
        );
        assert_number_both(
            r#"
            class B { constructor(x) { this.x = x; } }
            class C extends B { constructor() { eval("super(4)"); } }
            new C().x
            "#,
            4.0,
        );
    }

    #[test]
    fn indirect_eval_runs_globally_from_script_and_vm2_functions() {
        assert_number_both("(0, eval)('1 + 2')", 3.0);
        assert_text_both(
            "var gx = 'g'; function f() { var x = 1; return (0, eval)(\"typeof x + ':' + gx\"); } f()",
            "undefined:g",
        );
        assert_text_both(
            "const e = eval; e('var addedByIndirect = 5'); String(addedByIndirect)",
            "5",
        );
        assert_number_both("globalThis.eval('2 + 3')", 5.0);
        assert_number_both("var args = ['3 + 4']; (0, eval)(...args)", 7.0);
        assert_text_both(
            "var o = {}; var s = new String('1 + 1'); \
             [String((0, eval)(o) === o), String((0, eval)(s) === s)].join('|')",
            "true|true",
        );
    }

    #[test]
    fn direct_eval_spread_and_shadowed_spread() {
        assert_number_both("eval(...['1 + 2'])", 3.0);
        assert_number_both("var args = ['3 + 4']; eval(...args)", 7.0);
        assert_number_both("eval('1', '2')", 1.0);
        assert_number_both("function eval(a, b) { return a + b; } eval(...[1, 2])", 3.0);
    }

    #[test]
    fn arguments_functions_fall_back_to_ir_with_fuse_parity() {
        assert_number_both(
            "function f(a, b) { return arguments.length + arguments[0] + arguments[2]; }\
             f(1, 2, 3)",
            7.0,
        );
        assert_number_both(
            "var f = function (a) { return arguments[0] + arguments.length; }; f(4, 5)",
            6.0,
        );
        assert_number_both(
            "function outer(a) {\
               function inner() { return arguments.length + arguments[0]; }\
               return inner(a, 2);\
             } outer(7)",
            9.0,
        );
        assert_number_both(
            "function outer(a) {\
               function inner() { return arguments.length + a; }\
               return inner(2, 3);\
             } outer(7)",
            9.0,
        );
        assert_number_both(
            "function outer(a) {\
               var inner = function () { return a + arguments[0]; };\
               return inner(3);\
             } outer(4)",
            7.0,
        );
        assert_number_both(
            "function f() { return (() => arguments[1])(); } f(1, 2)",
            2.0,
        );
        assert_number_both(
            "class C { m() { return arguments.length; } n() { return 40; } }\
             var c = new C(); c.m(1, 2, 3) * 10 + c.n()",
            70.0,
        );
        assert_number_both(
            "var o = { m() { return arguments.length; }, get x() { return arguments.length; } };\
             o.m(1, 2) * 10 + o.x",
            20.0,
        );
        assert_number_both("function f(a) { arguments[0] = 9; return a; } f(1)", 9.0);
        assert_number_both("function f(a) { a = 7; return arguments[0]; } f(1)", 7.0);
        assert_number_both(
            "function f(a) { 'use strict'; arguments[0] = 9; return a; } f(1)",
            1.0,
        );
        assert_number_both(
            "function f(a, b = 1) { arguments[0] = 9; return a; } f(1)",
            1.0,
        );
        assert_number_both(
            "function f() { var s = 0; for (var x of arguments) s += x; return s; } f(1, 2, 3)",
            6.0,
        );
        assert_number_both(
            "function f() { arguments.length = 1; return arguments.length; } f(1, 2)",
            1.0,
        );
        assert_text_both(
            "function f() { return typeof arguments.callee; } f()",
            "function",
        );

        let outer = compiled_chunk(
            "function outer(a) {\
               function inner() { return arguments.length; }\
               return inner(a);\
             } outer(1)",
            true,
        );
        assert!(!outer.functions[0].fallback, "outer stays VM2");
        assert!(outer.functions[0].chunk.functions[0].fallback);

        let class = compiled_chunk(
            "class C { m() { return arguments.length; } n() { return 1; } } new C().m(1, 2)",
            true,
        );
        assert!(class.functions[0].fallback);
        assert!(!class.functions[1].fallback);
        assert!(!class.functions[2].fallback);
    }

    #[test]
    fn top_level_arrow_arguments_falls_back_with_fuse_parity() {
        assert_text_both("var f = () => typeof arguments; f()", "undefined");
        for fuse in [true, false] {
            let error = run_vm2_with_fusion("var f = () => arguments[0]; f(1)", fuse)
                .expect_err("top-level arrow arguments access must throw");
            assert_eq!(error.kind, ErrorKind::ReferenceError, "fuse: {fuse}");
        }
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        let error = eval_default_in_realm(&mut agent, realm, "var f = () => arguments[0]; f(1)")
            .expect_err("legacy top-level arrow arguments access must throw");
        assert_eq!(error.kind, ErrorKind::ReferenceError);
    }

    #[test]
    fn new_target_in_arrow_reads_enclosing_function_env() {
        assert_number_both(
            "var functionInvocationCount = 0;\n\
             var newInvocationCount = 0;\n\
             function F() {\n\
               if ((_ => new.target)() !== undefined) { newInvocationCount++; }\n\
               functionInvocationCount++;\n\
             }\n\
             F();\n\
             new F();\n\
             functionInvocationCount * 10 + newInvocationCount",
            21.0,
        );
        assert_number_both(
            "function F() { this.af = _ => new.target ? 1 : 2; }\n\
             var f = new F();\n\
             f.af()",
            1.0,
        );
        assert_number_both(
            "function F() { return _ => new.target; }\n\
             var fromNew = new F();\n\
             var fromCall = F();\n\
             (fromNew() === F && fromCall() === undefined) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn new_target_plain_construct_and_this_binding() {
        assert_number_both(
            "function F() { this.t = new.target; }\n\
             function G() { return new.target; }\n\
             var plain = G();\n\
             var instance = new F();\n\
             (plain === undefined && instance.t === F && instance instanceof F && new G() === G) ? 1 : 0",
            1.0,
        );
        assert_text_both(
            "function sloppy() { return [new.target === undefined, this === globalThis].join(','); }\n\
             function strict() { 'use strict'; return [new.target === undefined, this === undefined].join(','); }\n\
             function boxed() { return [new.target === undefined, typeof this, this.valueOf()].join(','); }\n\
             var o = { x: 5, f: function () { return [new.target === undefined, this.x].join(','); } };\n\
             [sloppy(), strict(), strict.call(null), sloppy.call(3), boxed.call(4), o.f(),\n\
              o.f.call({ x: 9 }), sloppy.apply({})].join('|')",
            "true,true|true,true|true,false|true,false|true,object,4|true,5|true,9|true,false",
        );
    }

    #[test]
    fn new_target_in_nested_arrows_and_functions() {
        assert_number_both(
            "function F() { var read = () => new.target; return read(); }\n\
             var fromNew = new F(); var fromCall = F();\n\
             (fromNew === F && fromCall === undefined) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "function outer() {\n\
               var chain = () => () => new.target;\n\
               function inner() { return new.target; }\n\
               function Inner() { if (new.target) { this.own = new.target; } }\n\
               var viaNew = new Inner();\n\
               return {\n\
                 ok: chain()() === new.target && inner() === undefined && viaNew.own === Inner && Inner() === undefined,\n\
                 target: new.target,\n\
               };\n\
             }\n\
             var plain = outer();\n\
             var constructed = new outer();\n\
             (plain.ok && plain.target === undefined && constructed.ok && constructed.target === outer) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn new_target_in_classes_methods_accessors_and_function_expressions() {
        assert_number_both(
            "class C { constructor() { this.t = new.target; this.arrow = (() => new.target)(); }\n\
               m() { return new.target; } n() { return (() => new.target)(); } get g() { return new.target; } }\n\
             var c = new C();\n\
             (c.t === C && c.arrow === C && c.m() === undefined && c.n() === undefined && c.g === undefined) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "class B { constructor() { this.b = new.target; } }\n\
             class D extends B { constructor() { super(); this.d = new.target; } }\n\
             var d = new D(); (d.b === D && d.d === D) ? 1 : 0",
            1.0,
        );
        assert_text_both(
            "var o = {\n\
               m() { return new.target === undefined ? 'm' : 'bad'; },\n\
               get g() { return new.target === undefined ? 'g' : 'bad'; },\n\
               set s(v) { this.setTarget = new.target; },\n\
             };\n\
             o.s = 1;\n\
             var F = function () { this.t = new.target; };\n\
             var instance = new F();\n\
             [o.m(), o.g, o.setTarget === undefined, instance.t === F].join('|')",
            "m|g|true|true",
        );
    }

    #[test]
    fn typeof_parenthesized_unresolvable_is_undefined() {
        assert_text_both("typeof (x)", "undefined");
        assert_text_both("typeof (((missing)))", "undefined");
        assert_text_both("var y = 5; typeof (y)", "number");
    }

    #[test]
    fn postfix_update_returns_to_numeric_old_value() {
        assert_number_both(
            "var x = false; var y = x++; (y === 0 && x === 1) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = new Boolean(true); var y = x++; (y === 1 && x === 2) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = '1'; var y = x++; (y === 1 && x === 2) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = 'x'; var y = x++; (isNaN(y) && isNaN(x)) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = new String('-1'); var y = x++; (y === -1 && x === 0) ? 1 : 0",
            1.0,
        );
        assert_number_both("var x; var y = x++; (isNaN(y) && isNaN(x)) ? 1 : 0", 1.0);
        assert_number_both(
            "var x = null; var y = x++; (y === 0 && x === 1) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = -0.1; var y = x++; (y === -0.1 && x === 0.9) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var x = 5n; var y = x++; (y === 5n && x === 6n) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { valueOf: function () { return 7n; } };\n\
             var x = o; var y = x++; (y === 7n && x === 8n) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = {}; var y = o.foo++; (isNaN(y) && 'foo' in o) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { a: 1 }; var y = o.a++; var g = 2; var r = g++;\n\
             (y === 1 && o.a === 2 && r === 2 && g === 3) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var log = []; var o = { valueOf: function () { log.push('v'); return 3; } };\n\
             var x = o; var y = x++;\n\
             (y === 3 && x === 4 && log.join('') === 'v') ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn postfix_computed_key_converts_once() {
        assert_number_both(
            "var calls = 0;\n\
             var base = {};\n\
             var prop = { toString: function () { calls++; return '1'; } };\n\
             base[prop]++;\n\
             (calls === 1 && isNaN(base['1'])) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var calls = 0;\n\
             var base = { 1: 5 };\n\
             var prop = { toString: function () { calls++; return '1'; } };\n\
             var y = ++base[prop];\n\
             (calls === 1 && y === 6 && base['1'] === 6) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn discarded_for_update_keeps_postfix_conversion() {
        assert_number_both(
            "var i = '1'; var count = 0;\n\
             for (; i < 3; i++) { count++; }\n\
             count * 10 + i",
            23.0,
        );
        assert_number_both(
            "var x = 5n; var count = 0;\n\
             for (; x < 8n; x++) { count++; }\n\
             (count === 3 && x === 8n) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var calls = 0;\n\
             var o = { valueOf: function () { calls++; return 0; } };\n\
             for (var x = o; x < 1; x++) {}\n\
             (calls === 2 && x === 1) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn annex_b_block_function_in_function_body_falls_back() {
        assert_number_both(
            "function f() {\n\
               { function g() { return 7; } }\n\
               return g();\n\
             }\n\
             f()",
            7.0,
        );
        assert_number_both(
            "function f() {\n\
               switch (1) { case 1: function g() { return 5; } }\n\
               return g();\n\
             }\n\
             f()",
            5.0,
        );
    }

    #[test]
    fn object_computed_key_converts_before_value_evaluation() {
        assert_number_both(
            "var value = 'bad';\n\
             var key = { toString: function () { value = 'ok'; return 'p'; } };\n\
             var obj = { [key]: value };\n\
             obj.p === 'ok' ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn compound_computed_key_converts_once_in_order() {
        assert_number_both(
            "var calls = 0; var order = []; var base = { '1': 5 };\n\
             var prop = { toString: function () { calls++; order.push('k'); return '1'; } };\n\
             var rhs = function () { order.push('v'); return 3; };\n\
             base[prop] *= rhs();\n\
             (calls === 1 && order.join('') === 'kv' && base['1'] === 15) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn object_literal_init_creates_own_data_and_handles_proto() {
        assert_number_both(
            "Object.defineProperty(Object.prototype, 'p',\n\
               { value: 100, writable: false, configurable: true });\n\
             var o = { p: 12 }; (o.hasOwnProperty('p') && o.p === 12) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "Object.defineProperty(Object.prototype, 'g',\n\
               { get: function () { return 1; }, configurable: true });\n\
             var o = { g: 2 }; (o.hasOwnProperty('g') && o.g === 2) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { get foo() { return 1; }, foo: 2 };\n\
             (o.hasOwnProperty('foo') && o.foo === 2) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "Object.defineProperty(Object.prototype, '__proto__',\n\
               { set: function () { throw new Error('called'); }, configurable: true });\n\
             var p = {}; var o = { __proto__: p };\n\
             (!o.hasOwnProperty('__proto__') && Object.getPrototypeOf(o) === p) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var p = {}; var o = { __proto__: p };\n\
             (!o.hasOwnProperty('__proto__') && Object.getPrototypeOf(o) === p) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { __proto__: null }; Object.getPrototypeOf(o) === null ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { __proto__: 5 };\n\
             (!o.hasOwnProperty('__proto__') && Object.getPrototypeOf(o) === Object.prototype) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var p = {}; var o = { '__proto__': p };\n\
             (!o.hasOwnProperty('__proto__') && Object.getPrototypeOf(o) === p) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var __proto__ = 2; var o = { __proto__, __proto__ };\n\
             (o.hasOwnProperty('__proto__') && o.__proto__ === 2) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { __proto__() { return 4; } };\n\
             (o.hasOwnProperty('__proto__') && o.__proto__() === 4) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var o = { ['__proto__']: 3 };\n\
             (o.hasOwnProperty('__proto__') && o.__proto__ === 3) ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn object_literal_supports_methods_accessors_and_spread() {
        assert_eq!(
            text(
                "var base = { a: 1 };\n\
                 var p = {\n\
                   ...base,\n\
                   b: 2,\n\
                   m(x) { return this.a + x; },\n\
                   get p() { return this.b * 10; },\n\
                   set p(v) { this.b = v; },\n\
                 };\n\
                 var d = Object.getOwnPropertyDescriptor(p, 'p');\n\
                 var before = p.p;\n\
                 p.p = 5;\n\
                 p.m(7) + ':' + before + ':' + p.p + ':' + p.a + ':' + p.m.name\
                   + ':' + d.get.name + ':' + d.set.name + ':' + ('prototype' in p.m ? 1 : 0)"
            ),
            "8:20:50:1:m:get p:set p:0"
        );
    }

    #[test]
    fn anonymous_function_definitions_infer_names() {
        assert_text_both(
            "var assigned; assigned = () => {};\n\
             var fnAssigned; fnAssigned = function() {};\n\
             var named; named = function own() {};\n\
             var xCover; xCover = (0, function() {});\n\
             var cover; cover = (function() {});\n\
             var varArrow = () => {};\n\
             let letFn = function() {};\n\
             const constArrow = () => {};\n\
             var explicit = function keep() {};\n\
             [assigned.name, fnAssigned.name, named.name, xCover.name,\n\
              cover.name, varArrow.name, letFn.name, constArrow.name,\n\
              explicit.name].join(',')",
            "assigned,fnAssigned,own,,cover,varArrow,letFn,constArrow,keep",
        );
        assert_text_both(
            "var f = function() {};\n\
             var d = Object.getOwnPropertyDescriptor(f, 'name');\n\
             [f.name, d.writable, d.enumerable, d.configurable].join(',')",
            "f,false,false,true",
        );
        assert_text_both(
            "var namedSym = Symbol('test262'); var anonSym = Symbol();\n\
             var o = {\n\
               id: () => {},\n\
               fn: function() {},\n\
               [anonSym]: () => {},\n\
               [namedSym]: function() {},\n\
               explicit: function own() {},\n\
               skipped: (0, function() {}),\n\
             };\n\
             [o.id.name, o.fn.name, o[anonSym].name, o[namedSym].name,\n\
              o.explicit.name, o.skipped.name].join('|')",
            "id|fn||[test262]|own|",
        );
    }

    #[test]
    fn switch_case_block_has_shared_lexical_scope() {
        assert_text_both(
            "let x = 'outside'; var probe1, probe2;\n\
             switch (null) {\n\
               case null:\n\
                 let x = 'inside';\n\
                 probe1 = function() { return x; };\n\
               case null:\n\
                 probe2 = function() { return x; };\n\
             }\n\
             [probe1(), probe2(), x].join(',')",
            "inside,inside,outside",
        );
        assert_text_both(
            "let x = 'outside'; var probeExpr, probeSelector, probeStmt;\n\
             switch (probeExpr = function() { return x; }, null) {\n\
               case probeSelector = function() { return x; }, null:\n\
                 probeStmt = function() { return x; };\n\
                 let x = 'inside';\n\
             }\n\
             [probeExpr(), probeSelector(), probeStmt()].join(',')",
            "outside,inside,inside",
        );
        assert_text_both(
            "let x = 'outside'; var probeDefault, probeCase;\n\
             switch (null) {\n\
               default:\n\
                 let x = 'inside';\n\
                 probeDefault = function() { return x; };\n\
               case 0:\n\
                 probeCase = function() { return x; };\n\
             }\n\
             [probeDefault(), probeCase(), x].join(',')",
            "inside,inside,outside",
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion("switch (0) { case 0: x; let x = 1; }", fuse)
                .expect_err("TDZ in switch case");
            assert_eq!(error.kind, ErrorKind::ReferenceError);
        }
        assert_text_both(
            "var result = '';\n\
             switch (1) {\n\
               case 1:\n\
                 const c = 'const';\n\
                 result += c;\n\
                 break;\n\
               default:\n\
                 result += 'bad';\n\
             }\n\
             switch (2) {\n\
               default:\n\
                 let l;\n\
                 l = 'default';\n\
                 result += ':' + l;\n\
             }\n\
             result",
            "const:default",
        );
        assert_text_both(
            "let outer = 'outer'; var probe;\n\
             switch (0) {\n\
               case 0:\n\
                 let inner = 'switch';\n\
                 {\n\
                   let y = 'block';\n\
                   probe = function() { return outer + inner + y; };\n\
                   break;\n\
                 }\n\
               case 1:\n\
                 probe = function() { return 'bad'; };\n\
             }\n\
             outer + ':' + probe()",
            "outer:outerswitchblock",
        );
    }

    #[test]
    fn assignment_resolves_identifier_reference_before_rhs() {
        for fuse in [true, false] {
            let error =
                run_vm2_with_fusion("'use strict'; undeclared = (this.undeclared = 5);", fuse)
                    .expect_err("strict assignment to an unresolvable reference");
            assert_eq!(error.kind, ErrorKind::ReferenceError, "fuse: {fuse}");
        }
        assert_number_both("undeclared = (this.undeclared = 5, 7); undeclared", 7.0);
        assert_number_both("freshGlobal = 3; freshGlobal", 3.0);
        assert_number_both("'use strict'; var g = 1; g = 2; g", 2.0);
        assert_number_both("this.h = 1; var r = (h = 2); r * 10 + this.h", 22.0);
        assert_number_both("var x = 10; var y = (x += 5); x + y", 30.0);
    }

    #[test]
    fn typed_array_index_fast_paths_match_the_generic_property_path() {
        assert_number_both(
            "var ta = new Uint8Array(4);\
             ta[0] = 300; ta[1] = -1; ta[2] = 7; ta[3] = 2.9;\
             var o = { toString: function () { return '2'; } };\
             var before = ta[0] + ta[1] * 10 + ta[o] * 1000;\
             var a = ta[4];\
             var b = ta[-1];\
             var c = ta[1.5];\
             ta[4] = 99;\
             ta[-1] = 99;\
             ta[1.5] = 99;\
             ta.foo = 5;\
             var after = ta.length * 100000\
               + (a === undefined ? 1 : 0) * 10000\
               + (b === undefined ? 1 : 0) * 1000\
               + (c === undefined ? 1 : 0) * 100\
               + ta[0] * 10 + ta.foo;\
             before + after",
            421139.0,
        );

        assert_number_both(
            "var ta = new Uint8Array(16); var s = 0;\
             for (var k = 0; k < 1000; k++) { ta[k & 15] = k & 255; s += ta[k & 15]; } s",
            124716.0,
        );

        assert_number_both(
            "var a = new Int32Array([1, -2, 3, 4]); var s = 0;\
             for (var i = 0; i < 2000; i++) { s += a[i & 3]; } s",
            3000.0,
        );

        assert_number_both(
            "var a = new Int32Array([1, 2, 3]); var s = 0;\
             for (var i = 0; i < 5; i++) { s += a[i] | 0; } s",
            6.0,
        );

        assert_number_both(
            "var a = new Float64Array([1.5, 2, 3, 4]); var s = 0;\
             for (var i = 0; i < 4; i++) { s += a[i]; } s",
            10.5,
        );

        assert_number_both(
            "var a = new BigInt64Array(2); a[0] = 5n; a[1] = 7n;\
             (a[0] + a[1] === 12n) ? 1 : 0",
            1.0,
        );

        for fuse in [true, false] {
            let error = run_vm2_with_fusion(
                "var a = new Uint8Array(2); var i = 0;\
                 for (; i < 2; i++) { a[i] = 1n; }",
                fuse,
            )
            .expect_err("BigInt value must not convert to a Number TypedArray element");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
            let error = run_vm2_with_fusion("var a = new BigInt64Array(1); a[0] = 1;", fuse)
                .expect_err("Number value must not convert to a BigInt TypedArray element");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
        }
    }

    #[test]
    fn typed_array_detached_and_immutable_buffers_match_the_generic_path() {
        assert_number_both(
            "var b = new ArrayBuffer(4); var a = new Uint8Array(b); a[0] = 7;\
             b.transfer();\
             var r = a[0]; a[1] = 9;\
             (r === undefined && a[1] === undefined) ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var b = new ArrayBuffer(4); var a = new Uint8Array(b); a[0] = 3;\
             var ib = b.transferToImmutable(); var ia = new Uint8Array(ib); ia[0]",
            3.0,
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion(
                "var b = new ArrayBuffer(4); var ib = b.transferToImmutable();\
                 var ia = new Uint8Array(ib); ia[1] = 5;",
                fuse,
            )
            .expect_err("writing an immutable TypedArray buffer must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
        }
    }

    #[test]
    fn typed_array_reads_compile_to_an_int_region() {
        let source = "var a = new Int32Array([1, 2, 3, 4]); var s = 0;\
                      for (var i = 0; i < 2000; i++) { s += a[i & 3]; } s";
        let chunk = compiled_chunk(source, true);
        assert_eq!(chunk.int_regions.len(), 1);
        assert_eq!(chunk.int_regions[0].dense.len(), 1);
        assert_number_both(source, 5000.0);
    }

    #[test]
    fn dense_array_growth_and_generic_fallbacks_match_the_boxed_path() {
        assert_number_both(
            "var a = [];\
             for (var i = 0; i < 100; i++) { a[i] = i; }\
             a.length * 1000 + a[99] * 100 + a[50]",
            109950.0,
        );
        assert_number_both(
            "var a = new Array(4);\
             for (var i = 0; i < 2000; i++) { a[i] = i; }\
             a.length * 10000 + a[1999]",
            20001999.0,
        );
        assert_number_both("var a = [1, 2, 3]; a[1] = 20; a[0] + a[1] + a[2]", 24.0);
        assert_number_both("var a = []; a[1000] = 7; a.length * 10 + a[1000]", 10017.0);
        assert_number_both("var a = [1, 2]; a[5] = 9; a[5] * 100 + a.length", 906.0);

        assert_number_both(
            "var n = 0;\
             var proto = {};\
             Object.defineProperty(proto, '1', { get: function () { n++; return 77; } });\
             var a = [1];\
             Object.setPrototypeOf(a, proto);\
             a.length = 2;\
             var r = a[1];\
             r * 10 + n",
            771.0,
        );
        assert_number_both(
            "var seen = 0;\
             var proto = {};\
             Object.defineProperty(proto, '1', { set: function (v) { seen = v; } });\
             var a = [1];\
             Object.setPrototypeOf(a, proto);\
             a.length = 2;\
             a[1] = 5;\
             seen * 100 + (a[1] === undefined ? 1 : 0)\
               + (Object.prototype.hasOwnProperty.call(a, '1') ? 10 : 0)",
            501.0,
        );
        assert_number_both(
            "var a = [1, 2, 3];\
             Object.preventExtensions(a);\
             a[1] = 9;\
             a[3] = 4;\
             a.length * 100 + a[1] * 10 + (a[3] === undefined ? 1 : 0)",
            391.0,
        );
        assert_number_both(
            "var a = [1, 2];\
             Object.defineProperty(a, 'length', { writable: false });\
             a[0] = 5;\
             a[2] = 3;\
             a.length * 100 + a[0] * 10 + (a[2] === undefined ? 1 : 0)",
            251.0,
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion(
                "'use strict'; var a = [1, 2, 3];\
                 Object.preventExtensions(a); a[3] = 4;",
                fuse,
            )
            .expect_err("strict write past a non-extensible array must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
            let error = run_vm2_with_fusion(
                "'use strict'; var a = [1, 2];\
                 Object.defineProperty(a, 'length', { writable: false }); a[2] = 3;",
                fuse,
            )
            .expect_err("strict write past a non-writable array length must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
        }
    }

    #[test]
    fn proto_chain_reads_revalidate_against_chain_mutations() {
        assert_number_both(
            "var proto = { m: 2, n: 3 };\
             var o = Object.create(proto);\
             var s = 0;\
             for (var i = 0; i < 1000; i++) { s += o.m + o.n; }\
             proto.m = 10;\
             for (var i = 0; i < 100; i++) { s += o.m; }\
             o.m = 100;\
             s += o.m;\
             Reflect.deleteProperty(o, 'm');\
             s += o.m;\
             s",
            6110.0,
        );
        assert_number_both(
            "var proto = { get m() { return this.base + 1; } };\
             var o = Object.create(proto);\
             o.base = 41;\
             var s = 0;\
             for (var i = 0; i < 100; i++) { s += o.m; }\
             o.base = 1;\
             s += o.m;\
             s",
            4202.0,
        );
        assert_number_both(
            "var p1 = { v: 5 };\
             var p2 = { v: 9 };\
             var o = Object.create(p1);\
             var s = 0;\
             for (var i = 0; i < 50; i++) { s += o.v; }\
             Object.setPrototypeOf(o, p2);\
             for (var i = 0; i < 10; i++) { s += o.v; }\
             s",
            340.0,
        );
        assert_number_both(
            "var root = { v: 1 };\
             var mid = Object.create(root);\
             var o = Object.create(mid);\
             var s = 0;\
             for (var i = 0; i < 100; i++) { s += o.v; }\
             mid.v = 7;\
             for (var i = 0; i < 10; i++) { s += o.v; }\
             o.__proto__ = root;\
             s += o.v;\
             var freshRoot = { v: 100 };\
             o.__proto__ = freshRoot;\
             s += o.v;\
             s",
            271.0,
        );
        assert_number_both(
            "Object.prototype.zzz2 = 4;\
             var o = {};\
             var s = 0;\
             for (var i = 0; i < 100; i++) { s += o.zzz2; }\
             Object.prototype.zzz2 = 8;\
             s += o.zzz2;\
             Reflect.deleteProperty(Object.prototype, 'zzz2');\
             s += (o.zzz2 === undefined ? 1 : 0);\
             s",
            409.0,
        );
        assert_number_both(
            "var proto = { m: 2 };\
             var o = Object.create(proto);\
             var s = 0;\
             for (var i = 0; i < 100; i++) { s += o.m; }\
             Object.defineProperty(proto, 'm', { get: function () { return 11; } });\
             s += o.m;\
             s",
            211.0,
        );
        assert_number_both(
            "var backing = 5;\
             var p = new Proxy({}, { get: function (t, k) {\
               return k === 'v' ? backing : undefined;\
             } });\
             var o = Object.create(p);\
             var s = 0;\
             for (var i = 0; i < 10; i++) { s += o.v; }\
             backing = 9;\
             s += o.v;\
             s",
            59.0,
        );
    }

    #[test]
    fn nested_env_global_reads_and_stores_revalidate() {
        assert_number_both(
            "globalThis.K = 3;\
             function bench() {\
               var bias = 0;\
               function kernel() {\
                 var s = bias;\
                 for (var i = 0; i < 100; i++) { s += K; }\
                 return s;\
               }\
               return kernel();\
             }\
             var a = bench();\
             globalThis.K = 5;\
             var b = bench();\
             a * 100 + b",
            30500.0,
        );
        assert_number_both(
            "globalThis.K = 3;\
             function outer() {\
               var K = 7;\
               return function inner() {\
                 var s = 0;\
                 for (var i = 0; i < 100; i++) { s += K; }\
                 return s;\
               };\
             }\
             outer()() + K",
            703.0,
        );
        assert_number_both(
            "globalThis.K = 1;\
             function inc() { K = K + 1; }\
             for (var i = 0; i < 5; i++) { inc(); }\
             K",
            6.0,
        );
    }

    #[test]
    fn intrinsic_calls_match_the_generic_path_and_decline_on_identity_mismatch() {
        assert_number_both(
            "var s = 0;\
             for (var i = 0; i < 100; i++) {\
               s += Math.floor(2.7) + Math.abs(-3) + Math.sqrt(9);\
             }\
             s",
            800.0,
        );
        assert_number_both(
            "Math.floor = function (x) { return x + 100; };\
             Math.floor(2.7)",
            102.7,
        );
        assert_number_both(
            "var o = { floor: function (x) { return x * 2; } }; o.floor(4)",
            8.0,
        );
        assert_number_both(
            "var v = { valueOf: function () { return 3.9; } }; Math.floor(v)",
            3.0,
        );
        assert_number_both(
            "var m = new Map();\
             for (var i = 0; i < 10; i++) { m.set(i, i * 2); }\
             var s = 0;\
             for (var i = 0; i < 10; i++) { if (m.has(i)) s += m.get(i); }\
             var st = new Set();\
             for (var i = 0; i < 10; i++) { st.add(i); }\
             for (var i = 0; i < 10; i++) { if (st.has(i)) s += 100; }\
             m.set(999, 7);\
             s + m.get(999)",
            1097.0,
        );
        assert_number_both(
            "var a = [1, 2, 3, 4];\
             a.push(5);\
             var r = a.indexOf(3) * 1000 + a.indexOf(99) * 100\
               + (a.includes(4) ? 10 : 0) + a.at(-1) + a.pop() + a.length;\
             a.reverse();\
             r * 1000 + a[0] + a.length * 10",
            1924044.0,
        );
        assert_number_both("[1, 2, 3].slice(1).length", 2.0);
        assert_number_both(
            "\"hello\".indexOf(\"ll\") * 100 + \"hello\".charCodeAt(1)",
            301.0,
        );
        assert_text_both("\"hello\".slice(1, 3) + \"x\"", "elx");
        assert_number_both(
            "var t = 0;\
             [1, 2, 3].forEach(function (x) { t += x; });\
             t",
            6.0,
        );
        assert_number_both(
            "Array.prototype.indexOf = function () { return 99; };\
             [1, 2].indexOf(2)",
            99.0,
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion("Map.prototype.get.call([], 1)", fuse)
                .expect_err("Map.get on a non-Map receiver must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
            let error = run_vm2_with_fusion("Set.prototype.has.call(new Map(), 1)", fuse)
                .expect_err("Set.has on a Map receiver must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
        }
    }

    #[test]
    fn apply_and_call_dispatch_match_the_generic_path() {
        assert_number_both(
            "function add(a, b, c, d) { return a + b + c + d; }\
             var args = [1, 2, 3, 4];\
             var s = 0;\
             for (var i = 0; i < 100; i++) {\
               s += add.apply(null, args) + add.call(null, 1, 2, 3, 4);\
             }\
             s",
            2000.0,
        );
        assert_number_both(
            "function getThis(a) { return this.x + a; }\
             var o = { x: 7 };\
             getThis.apply(o, [1]) * 100 + getThis.call(o, 2)",
            809.0,
        );
        assert_number_both(
            "function one(a) { return a === undefined ? 0 : a; }\
             one.apply(null, [5, 6, 7]) * 100\
               + one.apply(null, null) * 10 + one.call(null) + one.apply()",
            500.0,
        );
        assert_text_both(
            "function add(a, b) { return a + b; } add.apply(null, [\"a\", \"b\"])",
            "ab",
        );
        assert_number_both(
            "var n = 0;\
             var proto = {};\
             Object.defineProperty(proto, '1', {\
               get: function () { n++; return 20; }\
             });\
             var args = [10];\
             args.length = 2;\
             Object.setPrototypeOf(args, proto);\
             function add(a, b) { return a + b; }\
             var r = add.apply(null, args);\
             r * 10 + n",
            301.0,
        );
        assert_number_both(
            "function add(a, b) { return a + b; }\
             add.apply(null, { length: 2, 0: 4, 1: 5 })",
            9.0,
        );
        assert_number_both(
            "var f = function (a) { return a + 1; };\
             f.apply = function (t, arr) { return arr[0] * 2; };\
             f.apply(null, [21])",
            42.0,
        );
        assert_number_both(
            "function sum(n) {\
               var t = 0;\
               for (var i = 0; i < n; i++) { t += i; }\
               return t;\
             }\
             sum.apply(null, [10])",
            45.0,
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion(
                "var o = { apply: Function.prototype.apply }; o.apply(null, [])",
                fuse,
            )
            .expect_err("apply on a non-callable receiver must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
            let error = run_vm2_with_fusion(
                "var o = { call: Function.prototype.call }; o.call(null)",
                fuse,
            )
            .expect_err("call on a non-callable receiver must throw");
            assert_eq!(error.kind, ErrorKind::TypeError, "fuse: {fuse}");
        }
    }

    #[test]
    fn loop_break_continue_and_labels_lower_natively() {
        assert_number_both(
            "var s = 0;\
             for (var i = 0; i < 10; i++) {\
               if (i === 5) continue;\
               if (i === 8) break;\
               s += i;\
             }\
             s",
            23.0,
        );
        assert_number_both(
            "var s = 0; var i = 0;\
             while (i < 10) {\
               i++;\
               if (i % 2 === 0) continue;\
               if (i > 7) break;\
               s += i;\
             }\
             s",
            16.0,
        );
        assert_number_both(
            "var s = 0; var i = 0;\
             do {\
               i++;\
               if (i === 3) continue;\
               s += i;\
             } while (i < 6);\
             s",
            18.0,
        );
        assert_number_both(
            "var s = 0; var seen = '';\
             outer: for (var i = 0; i < 4; i++) {\
               for (var j = 0; j < 4; j++) {\
                 if (j === 2) continue outer;\
                 if (i === 3) break outer;\
                 seen += i + '' + j;\
               }\
             }\
             seen.length * 1000 + seen.charCodeAt(0) + s",
            12048.0,
        );
        assert_number_both(
            "var s = 0;\
             block: {\
               s += 1;\
               if (s === 1) break block;\
               s += 100;\
             }\
             s",
            1.0,
        );
        assert_number_both(
            "var s = 0;\
             outer: switch (1) {\
               case 1:\
                 s += 2;\
                 switch (2) { case 2: break outer; }\
                 s += 50;\
             }\
             s",
            2.0,
        );
        assert_number_both(
            "var s = 0;\
             for (var k in { a: 1, b: 2, c: 3 }) {\
               if (k === 'b') continue;\
               s += k === 'a';\
             }\
             s",
            1.0,
        );
        assert_number_both(
            "var s = 0;\
             for (var x of [1, 2, 3, 4]) {\
               if (x === 2) continue;\
               if (x === 4) break;\
               s += x;\
             }\
             s",
            4.0,
        );
        assert_number_both("debugger; 7", 7.0);
    }

    #[test]
    fn try_finally_lowers_natively() {
        assert_number_both(
            "var s = 0;\
             try { s = 1; } finally { s = s * 10 + 2; }\
             s",
            12.0,
        );
        assert_text_both(
            "var s = '';\
             try { s += 'a'; throw 1; } catch (e) { s += 'b'; } finally { s += 'c'; }\
             s",
            "abc",
        );
        assert_text_both(
            "var s = '';\
             try { try { throw 1; } finally { s += 'f'; } } catch (e) { s += e; }\
             s",
            "f1",
        );
        assert_number_both(
            "var log = '';\
             function f() { try { return 1; } finally { log += 'f'; } }\
             var r = f();\
             r * 10 + log.length",
            11.0,
        );
        assert_number_both(
            "function f() { try { return 1; } finally { return 2; } } f()",
            2.0,
        );
        assert_number_both(
            "var log = []; var s = 0;\
             for (var i = 0; i < 5; i++) {\
               try { if (i === 2) break; s += i; } finally { log.push(i); }\
             }\
             s * 100 + log.length",
            103.0,
        );
        assert_number_both(
            "var log = ''; var s = 0;\
             for (var i = 0; i < 4; i++) {\
               try { if (i === 1) continue; } finally { log += i; }\
               s += i;\
             }\
             s * 1000 + log.length",
            5004.0,
        );
        assert_text_both(
            "var s = '';\
             try { throw 2; } catch (e) { s += 'c' + e; } finally { s += 'f'; }\
             s",
            "c2f",
        );
        assert_text_both(
            "var s = '';\
             try {\
               try { throw 1; } catch (e) { s += 'c'; throw 2; } finally { s += 'f'; }\
             } catch (e) { s += e; }\
             s",
            "cf2",
        );
        assert_text_both(
            "var log = '';\
             function f() {\
               try {\
                 try { return 'a'; } finally { log += '1'; }\
               } finally { log += '2'; }\
             }\
             var r = f();\
             r + log",
            "a12",
        );
        assert_number_both(
            "var s = 0;\
             for (var i = 0; i < 3; i++) {\
               try { s += i; } finally { if (i === 1) break; }\
             }\
             s",
            1.0,
        );
    }

    #[test]
    fn destructuring_patterns_lower_natively() {
        assert_number_both(
            "let { a, b: c = 5, d: { e }, ...rest } =\
               { a: 1, b: undefined, d: { e: 3 }, f: 4 };\
             a * 1000 + c * 100 + e * 10 + rest.f",
            1534.0,
        );
        assert_number_both(
            "var [x, , y = 9, ...z] = [1, 2, 3, 4, 5];\
             x * 10000 + y * 100 + z.length * 10 + z[1]",
            10325.0,
        );
        assert_number_both(
            "var [x, , y = 9, ...z] = [1, 2];\
             x * 10000 + y * 100 + z.length",
            10900.0,
        );
        assert_number_both(
            "var [a, b, c] = []; a === undefined && b === undefined && c === undefined ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var a = 0, p = 0; var o = { p: 0 };\
             var r = [a, { q: o.p }, ...rest] = [1, { q: 2 }, 3, 4];\
             r.length * 1000 + a * 100 + o.p * 10 + rest.length",
            4122.0,
        );
        assert_number_both(
            "var k = 'x';\
             var { [k]: v = 7, ['y' + 1]: w } = { x: undefined, y1: 8 };\
             v * 10 + w",
            78.0,
        );
        assert_number_both(
            "var k = 'a';\
             var { [k]: v, ...r } = { a: 1, b: 2, c: 3 };\
             v * 100 + r.b * 10 + (r.a === undefined ? 5 : 0) + r.c",
            128.0,
        );
        assert_number_both(
            "var s = 0;\
             for (const [i, { v = 1 }] of [[1, { v: 2 }], [3, {}]]) {\
               s += i * 10 + v;\
             }\
             s",
            43.0,
        );
        assert_number_both(
            "var a = 0, b = 0;\
             for ([a, b] of [[1, 2], [3, 4]]) {}\n             a * 10 + b",
            34.0,
        );
        assert_number_both(
            "var o = { x: 0 }; var sum = 0;\
             for (o.x of [1, 2, 3]) sum += o.x;\
             sum * 10 + o.x",
            63.0,
        );
        assert_text_both(
            "var s = '';\
             try { throw { a: 4, b: 5 }; } catch ({ a, b: c }) { s += a + c; }\
             s",
            "9",
        );
        assert_text_both(
            "var probeParam, probeBlock;\
             let x = 'outside';\
             try {\
               throw [];\
             } catch ([_ = probeParam = function () { return x; }]) {\
               probeBlock = function () { return x; };\
               let x = 'inside';\
             }\
             probeParam() + ',' + probeBlock()",
            "outside,inside",
        );
        assert_text_both(
            "var probeBefore = function () { return x; };\
             var probeTry, probeParam;\
             var x = 'outside';\
             try {\
               probeTry = function () { return x; };\
               throw ['inside'];\
             } catch ([x, _ = probeParam = function () { return x; }]) {}\n             probeBefore() + ',' + probeTry() + ',' + probeParam()",
            "outside,outside,inside",
        );
        assert_number_both(
            "var closed = 0;\
             var iterable = {};\
             iterable[Symbol.iterator] = function () {\
               var i = 0;\
               return {\
                 next: function () {\
                   return i < 5 ? { value: ++i, done: false } : { done: true };\
                 },\
                 return: function () { closed++; return { done: true }; }\
               };\
             };\
             var a, b;\
             [a, b] = iterable;\
             a * 10 + b + closed",
            13.0,
        );
    }

    #[test]
    fn non_simple_parameter_lists_lower_natively() {
        assert_number_both(
            "function f(a, b = 10) { return a + b; }\
             f(1) * 10 + f(1, 2)",
            113.0,
        );
        assert_number_both(
            "function f(a, b = a * 2) { return b; }\
             f(3) * 10 + f(3, 4)",
            64.0,
        );
        assert_number_both(
            "function f(a = b, b = 1) { return a; }\
             try { f(); 0; } catch (e) { e instanceof ReferenceError ? 1 : 0; }",
            1.0,
        );
        assert_number_both(
            "function f({ a, b = 2 }, [c, ...d]) {\
               return a + b * 10 + c * 100 + d.length * 1000;\
             }\
             f({ a: 1 }, [3, 4, 5])",
            2321.0,
        );
        assert_number_both(
            "function f(a, ...r) { return a * 100 + r.length * 10 + r[0] + r[1]; }\
             f(1, 2, 3, 4)",
            135.0,
        );
        assert_number_both(
            "function f(a, ...r) { return a * 100 + r.length; }\
             f(7)",
            700.0,
        );
        assert_number_both(
            "function f(...r) { return r.length * 10 + r[0]; }\
             f(5, 6)",
            25.0,
        );
        assert_number_both(
            "var f = (a = 3, ...r) => a + r.length;\
             f() * 10 + f(1, 2, 3)",
            33.0,
        );
        assert_number_both(
            "function f(a = 1) { return function () { return a; }; }\
             f()()",
            1.0,
        );
        assert_number_both(
            "function f(a = function () { return 9; }) { return a(); }\
             f()",
            9.0,
        );
        assert_text_both(
            "var x = 'g';\
             function f(a = x) { var x = 'l'; return a; }\
             f()",
            "g",
        );
        assert_number_both(
            "function f(a = 1) { var a; return a; }\
             f()",
            1.0,
        );
    }

    #[test]
    fn logical_assignment_delete_and_optional_chains_lower_natively() {
        assert_number_both(
            "var a = 0, b = 1, c = null;\
             a ||= 5; b &&= 7; c ??= 9;\
             var o = { x: 0, y: 1, z: null };\
             o.x ||= 3; o.y &&= 4; o.z ??= 6;\
             a * 100000 + b * 10000 + c * 1000 + o.x * 100 + o.y * 10 + o.z",
            579346.0,
        );
        assert_number_both(
            "var n = 0;\
             function f() { n++; return 7; }\
             var a = 0, b = 1, c = 2, d = 0;\
             a &&= f(); b ||= f(); c ??= f(); d ||= f();\
             (a === 0 ? 1 : 0) * 1000 + n * 100 + d",
            1107.0,
        );
        assert_number_both(
            "var o = { k: 0 }, n = 0;\
             function key() { n++; return 'k'; }\
             o[key()] ||= 5;\
             n * 100 + o.k",
            105.0,
        );
        assert_number_both(
            "var o = { a: 1, b: 2 };\
             var r = delete o.a;\
             var r2 = delete o.b;\
             (r ? 1 : 0) * 100 + (r2 ? 1 : 0) * 10 + ('a' in o ? 1 : 0)",
            110.0,
        );
        assert_number_both(
            "var o = { x: 1 }; var k = 'x';\
             var r = delete o[k];\
             (r ? 1 : 0) * 10 + ('x' in o ? 1 : 0)",
            10.0,
        );
        assert_number_both(
            "var o = {}; Object.defineProperty(o, 'x', { value: 1, configurable: false });\
             (function () {\
               'use strict';\
               try { delete o.x; return 0; }\
               catch (e) { return e instanceof TypeError ? 1 : 0; }\
             })()",
            1.0,
        );
        assert_number_both(
            "var x = 1;\n             var r = delete x;\n             (r === false ? 1 : 0) * 100 + (delete undeclaredName ? 1 : 0) * 10 + (delete (1 + 1) ? 1 : 0)",
            111.0,
        );
        assert_number_both(
            "var o = { a: { b: 5 } };\
             (o?.a?.b ?? 9) * 10 + (null?.a.b.c ?? 7)",
            57.0,
        );
        assert_number_both(
            "var calls = 0;\
             function f() { calls++; return { x: 2 }; }\
             (f()?.x ?? 0) * 10 + calls",
            21.0,
        );
        assert_number_both(
            "var n = null; var c = 0;\
             function g() { c++; }\
             n?.[g()];\
             (n?.[g()] === undefined ? 1 : 0) * 10 + c",
            10.0,
        );
        assert_number_both(
            "var o = { v: 3, m() { return this.v; } };\
             (o?.m() ?? 0) * 10 + (null?.() === undefined ? 1 : 0)",
            31.0,
        );
        assert_number_both(
            "var a = null;\
             try { (a?.b).c; 0; }\
             catch (e) { e instanceof TypeError ? 1 : 0; }",
            1.0,
        );
        assert_number_both(
            "var o = { x: 1 };\
             var r1 = delete null?.x;\
             var r2 = delete o?.x;\
             (r1 ? 1 : 0) * 10 + (r2 ? 1 : 0) * 2 + ('x' in o ? 1 : 0)",
            12.0,
        );
        assert_text_both(
            "var a = { b() { return this._b; }, _b: { c: 42 } };\
             [a?.b().c, (a?.b)().c, a.b?.().c, (a.b)?.().c,\
              a?.b?.().c, (a?.b)?.().c].join(',')",
            "42,42,42,42,42,42",
        );
        assert_number_both(
            "var o = { x: { y: 6 } };\n             o?.x?.['y'] ?? 0",
            6.0,
        );
        assert_number_both(
            "var a = [...[1, 2], , 3];\
             a.length * 1000 + ('2' in a ? 0 : 100) + a[0] + a[1] + a[3]",
            4106.0,
        );
        assert_text_both("[...'abc'].join('-') + ':' + [...[1, 2]].length", "a-b-c:2");
        assert_number_both(
            "function add(a, b, c) { return a + b + c; }\
             add(...[1, 2, 3]) * 10 + add(4, ...[5], 6)",
            75.0,
        );
        assert_number_both(
            "var o = { v: 10, add(a, b) { return this.v + a + b; } };\
             o.add(...[1, 2])",
            13.0,
        );
        assert_number_both(
            "function C(a, b) { this.s = a + b; }\
             var c = new C(...[2, 3]);\
             c.s * 10 + (new C(4, ...[5])).s",
            59.0,
        );
        assert_number_both(
            "var o = { f(a, b) { return a * b; } };\n             o.f?.(...[2, 3])",
            6.0,
        );
        assert_text_both(
            "var log = [];\
             function t(x) { log.push(x); return x; }\
             function sum(a, b, c) { return a + b + c; }\
             sum(t(1), ...[t(2), t(3)]);\
             log.join('')",
            "123",
        );
    }

    #[test]
    fn literal_folds_and_object_fast_path_match_the_generic_path() {
        assert_number_both(
            "var n = 0;\
             function bump() { n = n * 10 + 1; return n; }\
             var o = { a: bump(), b: bump() };\
             o.a * 100 + o.b * 10 + n",
            221.0,
        );
        assert_number_both(
            "var o = { a: 1, b: 2, c: 3, d: 4 };\
             o.a + o.b * 10 + o.c * 100 + o.d * 1000",
            4321.0,
        );
        assert_number_both("var o = { a: 1, a: 2 }; o.a", 2.0);
        assert_number_both(
            "var p = { x: 5 };\
             var o = { __proto__: p, y: 6 };\
             o.x * 10 + o.y",
            56.0,
        );
        assert_text_both(
            "var o = { f: function () { return 7; } }; o.f.name + ':' + o.f()",
            "f:7",
        );
        assert_number_both("var o = { m() { return 8; } }; o.m()", 8.0);
        assert_number_both("var k = 'z'; ({ [k]: 9 }).z", 9.0);
        assert_number_both(
            "var a = { x: 1 }; ({ ...a, y: 2 }).x + ({ ...a, y: 2 }).y",
            3.0,
        );
        assert_number_both("var o = { a: 1, c: { d: 2 } }; o.a + o.c.d", 3.0);
        assert_number_both(
            "var n = 0;\
             function t() { n++; return n; }\
             var r = [t(), t()].length;\
             r * 10 + n",
            22.0,
        );
        assert_number_both("[1, , 3].length", 3.0);
        assert_number_both(
            "var n = 0;\
             function t() { n++; return [n]; }\
             var a = [t(), t()];\
             a[1][0] * 10 + a[0][0] + n",
            23.0,
        );
        assert_text_both("var o = { b: 1, a: 2 }; Object.keys(o).join(',')", "b,a");
    }

    #[test]
    fn dynamic_import_lowers_and_keeps_specifier_options_order() {
        assert_text_both(
            "var log = '';\
             import((log += 'S', './m.js'), (log += 'O', {}));\
             log",
            "SO",
        );
        assert_text_both(
            "var log = '';\
             import((log += 'S', './m.js'));\
             log",
            "S",
        );

        let without_options = compiled_chunk("import('./m.js');", false);
        let with_options = compiled_chunk("import('./m.js', {});", false);
        let source_phase = compiled_chunk("import.source('./m.js');", false);
        let defer_phase = compiled_chunk("import.defer('./m.js');", false);
        let imm = import_call_imm(&without_options);
        assert_eq!(imm & 0b111, 0, "omitted options must set no flag or phase");
        assert_eq!(import_call_imm(&with_options) & 0b1100, 0b100);
        assert_eq!(import_call_imm(&with_options) & 0b11, 0);
        assert_eq!(import_call_imm(&source_phase) & 0b11, 1);
        assert_eq!(import_call_imm(&defer_phase) & 0b11, 2);
    }

    #[test]
    fn dynamic_import_promise_resolves_and_rejects_through_jobs() {
        for fuse in [true, false] {
            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            agent.add_module("./vm2-dep.js", "export var x = 42; export default 'd';");
            let promise = eval_vm2_in_realm(
                &mut agent,
                realm,
                "import('./vm2-dep.js').then(function (ns) { return ns.x + ':' + ns.default; })",
                fuse,
            )
            .unwrap_or_else(|error| panic!("import failed (fuse {fuse}): {error}"));
            assert!(
                crate::promise::is_promise(&promise),
                "import() must produce a promise (fuse {fuse})"
            );
            assert_eq!(promise_fulfilled_value(&agent, &promise), None);
            agent.run_jobs().expect("jobs");
            let settled = promise_fulfilled_value(&agent, &promise);
            assert_eq!(
                settled
                    .and_then(|value| value.as_string())
                    .map(|s| s.to_string_lossy()),
                Some("42:d".to_string()),
                "fuse {fuse}"
            );

            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            let promise = eval_vm2_in_realm(
                &mut agent,
                realm,
                "import('./vm2-missing.js').then(
                   function () { return 'fulfilled'; },
                   function () { return 'rejected'; },
                 )",
                fuse,
            )
            .unwrap_or_else(|error| panic!("import failed (fuse {fuse}): {error}"));
            assert!(crate::promise::is_promise(&promise));
            agent.run_jobs().expect("jobs");
            let settled = promise_fulfilled_value(&agent, &promise);
            assert_eq!(
                settled
                    .and_then(|value| value.as_string())
                    .map(|s| s.to_string_lossy()),
                Some("rejected".to_string()),
                "fuse {fuse}"
            );
        }
    }

    #[test]
    fn base_classes_lower_with_methods_accessors_and_descriptors() {
        assert_text_both(
            "class A {
\
             constructor(x) { this.x = x; }
\
             m(y) { return this.x + y; }
\
             get g() { return this.x * 2; }
\
             set s(v) { this.x = v; }
\
             static st() { return 'st'; }
\
             }
\
             var a = new A(3);
\
             a.s = 5;
\
             var d = Object.getOwnPropertyDescriptor(A.prototype, 'm');
\
             var p = Object.getOwnPropertyDescriptor(A, 'prototype');
\
             [
\
               a.m(2), a.g, A.st(), A.name, A.length,
\
               typeof A.prototype.m, d.writable, d.enumerable, d.configurable,
\
               p.writable, p.enumerable, p.configurable,
\
               Object.keys(A.prototype).length, a instanceof A,
\
             ].join('|')",
            "7|10|st|A|1|function|true|false|true|false|false|false|0|true",
        );
        assert_number_both(
            "class A { constructor(x) { this.x = x; } m() { return this.x; } }
\
             var a = new A(4);
\
             a.m.call({ x: 9 })",
            9.0,
        );
        assert_number_both(
            "class A { constructor() { return { z: 7 }; } }
\
             new A().z",
            7.0,
        );
        assert_number_both(
            "class A { constructor() { return 5; } }
\
             new A() instanceof A ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn computed_class_element_names_lower_in_source_order() {
        assert_text_both(
            "var key = 'comp';
\
             var str = { toString() { return 'str'; } };
\
             class C {
\
               [key]() { return 1; }
\
               get [str]() { return 2; }
\
               set [str](v) { this.v = v; }
\
             }
\
             var c = new C();
\
             c.str = 9;
\
             [c.comp(), c.str, c.v, C.prototype.comp.name].join(':')",
            "1:2:9:comp",
        );
        assert_text_both(
            "var order = '';
\
             function key(name) { return { toString() { order += name; return name; } }; }
\
             class C {
\
               [key('a')]() {}
\
               [key('b')]() {}
\
               m() {}
\
               [key('c')]() {}
\
             }
\
             order",
            "abc",
        );
    }

    #[test]
    fn class_default_constructor_and_named_evaluation() {
        assert_text_both(
            "let C = class {};
\
             var D; D = class {};
\
             var obj = { foo: class {} };
\
             class E {}
\
             [C.name, D.name, obj.foo.name, E.name, C.length,
\
              new E() instanceof E, typeof new C().constructor].join(':')",
            "C:D:foo:E:0:true:function",
        );
        assert_number_both(
            "var obj = { m: class { n() { return this.constructor.name; } } };
\
             new obj.m().n() === 'm' ? 1 : 0",
            1.0,
        );
    }

    #[test]
    fn class_captures_outer_bindings_and_enforces_tdz() {
        assert_number_both(
            "function make(x) {
\
               class C { m() { return x; } get g() { return x + 1; } }
\
               var c = new C();
\
               return c.m() * 10 + c.g;
\
             }
\
             make(4)",
            45.0,
        );
        assert_number_both(
            "class K { self() { return K; } }
\
             new K().self() === K ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var out = 0;
\
             try { { C; class C {} } } catch (e) { out = e instanceof ReferenceError ? 1 : 2; }
\
             out",
            1.0,
        );
        assert_number_both(
            "var out = 0;
\
             try { class C { [undefined_key = 1]() {} } }
\
             catch (e) { out = e instanceof ReferenceError ? 1 : 2; }
\
             out + (typeof undefined_key === 'undefined' ? 10 : 20)",
            11.0,
        );
        assert_number_both(
            "var out = 0;
\
             try { class C { [(() => { throw new Error('x'); })()]() {} } }
\
             catch (e) { out = 1; }
\
             class D {}
\
             out * 10 + (new D() instanceof D ? 1 : 0)",
            11.0,
        );
        assert_number_both(
            "var out = 0;
\
             try { class C { [(() => { throw new Error('x'); })()]() {} } }
\
             catch (e) { out = 1; }
\
             leaked_after_class_error = 9;
\
             out + leaked_after_class_error",
            10.0,
        );
        assert_number_both(
            "function test() {
\
               let result;
\
               { class C { m() { return C; } } result = new C().m() === C; }
\
               return result;
\
             }
\
             test() ? 1 : 0",
            1.0,
        );
        assert_number_both(
            "var cached = 5;
\
             cached;
\
             let C = 5;
\
             C;
\
             var out = 0;
\
             try { var X = class C { [C]() { return 1; } }; }
\
             catch (e) { out = e instanceof ReferenceError ? 1 : 2; }
\
             out",
            1.0,
        );
        assert_number_both(
            "let x = 1;
\
             function outer() {
\
               let x = 7;
\
               let capture = () => x;
\
               function inner() {
\
                 class C { [x]() { return 1; } }
\
                 return new C()[7]();
\
               }
\
               return inner();
\
             }
\
             outer()",
            1.0,
        );
    }

    #[test]
    fn derived_classes_wire_prototype_chain_and_statics() {
        assert_text_both(
            "class B {
\
             m() { return 1; }
\
             get g() { return 3; }
\
             static s() { return 2; }
\
             }
\
             class C extends B {
\
             n(x) { return x + 4; }
\
             static t() { return 5; }
\
             }
\
             var c = new C();
\
             [
\
               c.m(), c.g, C.s(), c.n(1), C.t(),
\
               c instanceof C, c instanceof B,
\
               Object.getPrototypeOf(C) === B,
\
               Object.getPrototypeOf(C.prototype) === B.prototype,
\
               C.prototype.constructor === C,
\
               C.name, C.length,
\
             ].join('|')",
            "1|3|2|5|5|true|true|true|true|true|C|0",
        );
    }

    #[test]
    fn derived_constructor_and_super_methods_run_with_heritage() {
        assert_text_both(
            "class B {
\
             constructor(x) { this.x = x; }
\
             m() { return this.x; }
\
             }
\
             class C extends B {
\
             constructor(x) { super(x * 2); this.y = 1; }
\
             m() { return super.m() + 10; }
\
             n() { return this.x + this.y; }
\
             }
\
             var c = new C(3);
\
             [c.x, c.y, c.m(), c.n(), c instanceof B].join('|')",
            "6|1|16|7|true",
        );
    }

    #[test]
    fn derived_class_handles_null_and_invalid_heritage() {
        assert_text_both(
            "var log = '';
\
             class N extends null {}
\
             try { new N(); } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             try {
\
               class M extends null { constructor() { super(); } }
\
               new M();
\
             } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             try { class A extends 1 {} } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             try { class A extends undefined {} } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             [
\
               Object.getPrototypeOf(N) === Function.prototype,
\
               Object.getPrototypeOf(N.prototype) === null,
\
               N.prototype.constructor === N,
\
               log,
\
             ].join('|')",
            "true|true|true|TTTT",
        );
    }

    #[test]
    fn heritage_resolution_precedes_computed_element_names() {
        assert_text_both(
            "var log = '';
\
             var Base = function () {}.bind();
\
             Object.defineProperty(Base, 'prototype', {
\
               get: function () { log += 'P'; return null; },
\
               configurable: true,
\
             });
\
             class C extends (log += 'H', Base) {
\
               [(log += 'K', 'm')]() { return 7; }
\
             }
\
             var c = new C();
\
             [c.m(), log].join('|')",
            "7|HPK",
        );
        assert_text_both(
            "var log = '';
\
             var Base = function () {}.bind();
\
             Object.defineProperty(Base, 'prototype', {
\
               get: function () { log += 'P'; return 42; },
\
               configurable: true,
\
             });
\
             try {
\
               class C extends (log += 'H', Base) {
\
                 [(log += 'K', 'm')]() {}
\
               }
\
             } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             log",
            "HPT",
        );
        assert_text_both(
            "var log = '';
\
             try {
\
               class C extends (log += 'H', 5) {
\
                 [(log += 'K', 'm')]() {}
\
               }
\
             } catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             try { class D extends (log += 'U', undefined) {} }
\
             catch (e) { log += e instanceof TypeError ? 'T' : 'X'; }
\
             log",
            "HTUT",
        );
    }

    #[test]
    fn class_name_is_in_tdz_during_heritage_evaluation() {
        assert_number_both(
            "var out = 0;
\
             try { class C extends C {} }
\
             catch (e) { out = e instanceof ReferenceError ? 1 : 2; }
\
             var A = function () {};
\
             try { (class A extends A {}); }
\
             catch (e) { out = out * 10 + (e instanceof ReferenceError ? 1 : 2); }
\
             out",
            11.0,
        );
    }

    #[test]
    fn class_state_restores_after_heritage_and_key_errors() {
        assert_text_both(
            "var log = '';
\
             function her() {
\
               try { throw new Error('h'); } catch (e) { log += 'h'; }
\
               return function () {};
\
             }
\
             class D extends her() {
\
               [(function () {
\
                 try { throw new Error('k'); } catch (e) { log += 'k'; return 'm'; }
\
               })()]() { return 9; }
\
             }
\
             var d = new D();
\
             var out = 0;
\
             try { class E extends (function () { throw new TypeError('x'); })() {} }
\
             catch (e) { out += e instanceof TypeError ? 1 : 2; }
\
             leaked_after_heritage_error = 4;
\
             [d.m(), log, out, leaked_after_heritage_error].join('|')",
            "9|hk|1|4",
        );
    }

    #[test]
    fn class_constructors_require_new() {
        assert_number_both(
            "class C {}
\
             var out = 0;
\
             try { C(); } catch (e) { out = e instanceof TypeError ? 1 : 2; }
\
             try { C.call(null); } catch (e) { out += e instanceof TypeError ? 10 : 20; }
\
             try { C.apply(null, []); } catch (e) { out += e instanceof TypeError ? 100 : 200; }
\
             out",
            111.0,
        );
    }

    #[test]
    fn instance_fields_lower_in_order_with_this_args_and_captures() {
        assert_number_both(
            r#"
            function make(base) {
              let outer = 10;
              class C {
                a = base + outer;
                b = this.a * 2;
                constructor(v) { this.v = v; }
                sum() { return this.a + this.b + this.v; }
              }
              return new C(3).sum();
            }
            make(1)
            "#,
            36.0,
        );
        assert_text_both(
            r#"
            var log = '';
            class C {
              x = (log += 'f', 1);
              constructor() { log += 'c'; }
            }
            new C();
            log
            "#,
            "fc",
        );
        assert_text_both(
            r#"
            class C {
              x = 2;
              f = function () { return this.x; };
              g = () => this.x;
            }
            var c = new C();
            [c.f(), c.g(), c.f.name, c.g.name].join('|')
            "#,
            "2|2|f|g",
        );
    }

    #[test]
    fn static_fields_and_blocks_run_in_source_order_with_constructor_this() {
        assert_text_both(
            r#"
            var log = '';
            class C {
              static a = (log += 'a', 1);
              static { log += 'b'; this.b = this.a + 1; }
              static c = (log += 'c', this.b + 1);
              static { log += 'd' + (this === C); }
            }
            [C.a, C.b, C.c, log].join('|')
            "#,
            "1|2|3|abcdtrue",
        );
    }

    #[test]
    fn computed_field_names_evaluate_in_source_order_with_other_elements() {
        assert_text_both(
            r#"
            var log = '';
            function key(name) {
              return { toString() { log += name; return name; } };
            }
            class C {
              [key('a')]() {}
              [key('b')] = 1;
              static [key('c')] = 2;
              [key('d')]() {}
              static [key('e')] = 3;
              static { log += 's'; }
            }
            log + '|' + new C().b + C.c + C.e
            "#,
            "abcdes|123",
        );
    }

    #[test]
    fn fields_initialize_on_derived_and_default_constructors() {
        assert_text_both(
            r#"
            class B { constructor(x) { this.x = x; } m() { return this.x; } }
            class C extends B {
              y = this.x + 1;
              constructor(x) { super(x * 2); this.after = this.y + 1; }
              n() { return this.y; }
            }
            var c = new C(3);
            [c.x, c.y, c.after, c.n()].join('|')
            "#,
            "6|7|8|7",
        );
        assert_text_both(
            r#"
            class B { x = 5; m() { return this.x; } }
            var b = new B();
            b.x + '|' + b.m()
            "#,
            "5|5",
        );
        assert_text_both(
            r#"
            class B { a = 1; }
            class C extends B { b = 2; }
            var c = new C();
            [c.a, c.b].join('|')
            "#,
            "1|2",
        );
        assert_text_both(
            r#"
            function make(k) {
              class C {
                f = k;
                static s = k * 2;
                static { this.t = k * 3; }
              }
              return [new C().f, C.s, C.t].join(':');
            }
            make(5)
            "#,
            "5:10:15",
        );
        assert_text_both(
            r#"
            var out;
            { class C { x = 4; } out = new C().x; }
            function f() { class C { x = 3; } return new C().x; }
            out + '|' + f()
            "#,
            "4|3",
        );
    }

    #[test]
    fn instance_field_initializers_run_as_vm2_methods() {
        assert_text_both(
            r#"
            class Base { get seed() { return 10; } }
            class C extends Base {
              #y = 1;
              #x = this.#y + 1;
              plain = this.#x + 1;
              sup = super.seed + this.plain;
              fn = function () {};
              #klass = class {};
              get klassName() { return this.#klass.name; }
            }
            var c = new C();
            [c.plain, c.sup, c.fn.name, c.klassName].join('|')
            "#,
            "3|13|fn|#klass",
        );
        assert_text_both(
            r#"
            class C {
              t = new.target;
              arrow = () => new.target;
              #n = 4;
              get n() { return this.#n; }
            }
            var c = new C();
            [c.t === undefined, c.arrow() === undefined, c.n].join('|')
            "#,
            "true|true|4",
        );
        assert_text_both(
            r#"
            var key = 'q';
            class C { [key] = 5; [key + '2'] = this[key] + 1; }
            var c = new C();
            c.q + '|' + c.q2
            "#,
            "5|6",
        );
    }

    #[test]
    fn static_field_and_block_initializers_run_as_vm2_methods() {
        assert_text_both(
            r#"
            class Base {
              static get sseed() { return 20; }
              static get sfield() { return 7; }
            }
            class C extends Base {
              static #priv = 5;
              static selfName = C.name;
              static sup = super.sfield + 1;
              static fn = function () {};
              static klass = class {};
              static { this.block = super.sfield + this.#priv; }
              static readPriv() { return this.#priv; }
            }
            [C.selfName, C.sup, C.fn.name, C.klass.name, C.block, C.readPriv()].join('|')
            "#,
            "C|8|fn|klass|12|5",
        );
        assert_text_both(
            r#"
            class C {
              static st = new.target;
              static { this.blockT = new.target; }
              static fn = function () {};
            }
            [C.st === undefined, C.blockT === undefined, C.fn.name].join('|')
            "#,
            "true|true|fn",
        );
    }

    #[test]
    fn auto_accessor_storage_initializers_and_decorators_run_on_vm2() {
        assert_text_both(
            r#"
            function d(value, context) {
              const get = value.get, set = value.set;
              return {
                get() { return 'G:' + get.call(this); },
                set(v) { set.call(this, v * 2); },
                init(v) { return (v === undefined ? 0 : v) + 100; }
              };
            }
            class C {
              accessor plain = 1;
              accessor unset;
              @d accessor wrapped = 2;
              @d static accessor swrapped = 3;
              static accessor sempty;
            }
            var c = new C();
            c.unset = 5;
            C.sempty = 6;
            [c.plain, c.unset, c.wrapped, C.swrapped, C.sempty].join('|')
            "#,
            "1|5|G:102|G:103|6",
        );
    }

    #[test]
    fn field_decorator_transforms_vm2_initializer_values() {
        assert_text_both(
            r#"
            function d(value, context) { return function (init) { return init + 1; }; }
            class C { @d x = 41; @d static s = 50; }
            [new C().x, C.s].join('|')
            "#,
            "42|51",
        );
    }

    #[test]
    fn field_initializer_errors_propagate_and_leave_vm2_usable() {
        assert_text_both(
            r#"
            var caught = '';
            class C { bad = (() => { throw new Error('f'); })(); }
            try { new C(); } catch (e) { caught += e.message + ':'; }
            try { class D { static bad = (() => { throw new Error('s'); })(); } } catch (e) { caught += e.message + ':'; }
            try { class D2 { static { throw new Error('b'); } } } catch (e) { caught += e.message; }
            class T { x = (() => { try { throw 3; } catch (e) { return e + 1; } })(); }
            class Ok { x = 4; static y = 5; }
            var o = new Ok();
            caught + '|' + new T().x + '|' + o.x + '|' + Ok.y
            "#,
            "f:s:b|4|4|5",
        );
    }

    #[test]
    fn fallback_field_and_static_initializers_still_run() {
        assert_text_both(
            r#"
            class C {
              f = async function () { return 1; };
              static g = function* () { yield 2; };
              static { this.h = typeof this.g; }
            }
            var c = new C();
            [typeof c.f, typeof C.g, C.h, c.f.name, C.g.name].join('|')
            "#,
            "function|function|function|f|g",
        );
    }

    #[test]
    fn legacy_construct_runs_vm2_instance_field_initializers() {
        for fuse in [true, false] {
            let mut agent = Agent::new();
            let realm = agent.initialize_host_defined_realm().expect("realm");
            let ctor = eval_vm2_in_realm(
                &mut agent,
                realm,
                "class C { x = 41; y = this.x + 1; } C;",
                fuse,
            )
            .expect("class");
            let global_env = realm.global_env();
            agent.roots.execution_context_stack.push(ExecutionContext {
                function: None,
                realm,
                script_or_module: None,
                lexical_environment: global_env,
                variable_environment: global_env,
                private_environment: None,
                source: None,
                annex_b_hoistable: Default::default(),
                arguments_object: Default::default(),
                position: None,
            });
            let (x, y) = crux::function::with_agent(
                &mut agent as *mut Agent as *mut (),
                || -> Result<(Option<f64>, Option<f64>), JsError> {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(ctor);
                    let instance = crate::function::construct(&mut agent, &ctor, &[], &ctor)?;
                    roots.root_value(instance);
                    let x = crate::context::get_property(
                        &mut agent,
                        &instance,
                        &JsString::from_utf8("x"),
                        instance,
                    )?;
                    let y = crate::context::get_property(
                        &mut agent,
                        &instance,
                        &JsString::from_utf8("y"),
                        instance,
                    )?;
                    Ok((x.as_number(), y.as_number()))
                },
            )
            .expect("construct");
            agent.roots.execution_context_stack.pop();
            assert_eq!(x, Some(41.0), "fuse {fuse}");
            assert_eq!(y, Some(42.0), "fuse {fuse}");
        }
    }

    #[test]
    fn decorated_class_elements_run_on_vm2() {
        assert_text_both(
            r#"
            function d(value, context) { return value; }
            @d class A {}
            class B { @d x = 1; }
            class C { @d m() { return 2; } }
            class D { @d accessor x = 3; }
            [typeof A, new B().x, new C().m(), new D().x].join('|')
            "#,
            "function|1|2|3",
        );
    }

    #[test]
    fn class_decorators_context_order_replacement_and_init() {
        assert_text_both(
            r#"
            let seen;
            function d(value, context) {
              seen = context.kind + ':' + context.name + ':' + (context.access === undefined) + ':' + Object.keys(context).sort().join(',');
            }
            @d class C {}
            seen;
            "#,
            "class:C:true:addInitializer,kind,name",
        );
        assert_text_both(
            r#"
            let log = [];
            function a(value, context) { log.push('a'); }
            function b(value, context) { log.push('b'); }
            @a @b class C {}
            log.join(',');
            "#,
            "b,a",
        );
        assert_number_both(
            r#"
            function d(value, context) { return class extends value { extra() { return 7; } }; }
            @d class C {}
            new C().extra();
            "#,
            7.0,
        );
        assert_number_both(
            r#"
            let seen;
            function d(value, context) { context.addInitializer(function () { seen = this.x; }); }
            @d class C { static x = 5; }
            seen;
            "#,
            5.0,
        );
        assert_text_both(
            r#"
            let seen;
            function d(value, context) { seen = String(context.name); }
            let C = @d class {};
            seen;
            "#,
            "undefined",
        );
    }

    #[test]
    fn element_decorators_shape_replacement_and_initializers() {
        assert_text_both(
            r#"
            let seen = [];
            function d(value, context) { seen.push(context.kind + ':' + context.name + ':' + Object.keys(context.access).sort().join(',')); return value; }
            class C { @d m() {} @d get g() { return 1; } @d set s(v) {} @d f; }
            seen.join(' ');
            "#,
            "method:m:get,has getter:g:get,has setter:s:has,set field:f:get,has,set",
        );
        assert_text_both(
            r#"
            function d(value, context) { return function () { return 'wrapped'; }; }
            class C { @d m() { return 'orig'; } }
            new C().m();
            "#,
            "wrapped",
        );
        assert_text_both(
            r#"
            function dg(value, context) { return function () { return 'G:' + value.call(this); }; }
            function ds(value, context) { return function (v) { value.call(this, v * 2); }; }
            class C {
              @dg get g() { return this._x; }
              @ds set s(v) { this._x = v; }
            }
            let c = new C();
            c.s = 5;
            c.g;
            "#,
            "G:10",
        );
        assert_number_both(
            r#"
            function d(value, context) { return function (init) { return init + 1; }; }
            class C { @d f = 41; }
            new C().f;
            "#,
            42.0,
        );
        assert_text_both(
            r#"
            let order = [];
            function d(value, context) { context.addInitializer(function () { order.push('init'); }); return value; }
            class C { @d m() {} f = (order.push('field'), 1); }
            new C();
            order.join(',');
            "#,
            "init,field",
        );
        assert_text_both(
            r#"
            let order = [];
            function d(value, context) { context.addInitializer(function () { order.push('init'); }); return value; }
            class C { @d static m() {} static f = (order.push('field'), 1); }
            order.join(',');
            "#,
            "init,field",
        );
        assert_text_both(
            r#"
            let log = [];
            function a(value, context) { log.push('a'); return value; }
            function b(value, context) { log.push('b'); return value; }
            class C { @a @b m() {} }
            log.join(',');
            "#,
            "b,a",
        );
        assert_text_both(
            r#"
            function d(value, context) { return 5; }
            let message;
            try { class C { @d m() {} } message = 'no-throw'; } catch (e) { message = e.constructor.name; }
            message;
            "#,
            "TypeError",
        );
    }

    #[test]
    fn accessor_decorators_wrap_get_set_init_and_access() {
        assert_text_both(
            r#"
            let seen;
            function d(value, context) { seen = context.kind + ':' + context.name + ':' + Object.keys(value).sort().join(',') + ':' + Object.keys(context.access).sort().join(','); return value; }
            class C { @d accessor x = 1; }
            seen;
            "#,
            "accessor:x:get,set:get,has,set",
        );
        assert_text_both(
            r#"
            function d(value, context) {
              const get = value.get, set = value.set;
              return { get() { return 'G:' + get.call(this); }, set(v) { set.call(this, v * 2); }, init(v) { return v + 100; } };
            }
            class C { @d accessor x = 1; }
            let c = new C();
            let before = c.x;
            c.x = 5;
            before + ',' + c.x;
            "#,
            "G:101,G:10",
        );
        assert_text_both(
            r#"
            let acc;
            function d(value, context) { acc = context.access; return value; }
            class C { @d accessor x = 7; }
            let c = new C();
            let first = acc.get(c);
            acc.set(c, 3);
            acc.has(c) + ',' + first + ',' + c.x;
            "#,
            "true,7,3",
        );
        assert_text_both(
            r#"
            let log = [];
            function k(name) { log.push(name); return name; }
            function d(value, context) { return value; }
            class C { @d accessor [k('a')] = 1; [k('b')]() { return 'B'; } }
            let c = new C();
            log.join(',') + '|' + c.a + '|' + typeof c.b;
            "#,
            "a,b|1|function",
        );
    }

    #[test]
    fn private_element_decorators_context_and_replacement() {
        assert_text_both(
            r#"
            let seen = [];
            function d(value, context) { seen.push(context.kind + ':' + context.name + ':' + context.private + ':' + Object.keys(context.access).sort().join(',')); return value; }
            class C { @d #m() {} @d #f; }
            seen.join(' ');
            "#,
            "method:#m:true:get,has field:#f:true:get,has,set",
        );
        assert_text_both(
            r#"
            let acc;
            function d(value, context) { acc = context.access; return value; }
            class C { @d #f = 41; get() { return this.#f; } }
            let c = new C();
            acc.set(c, 99);
            acc.get(c) + ',' + c.get() + ',' + acc.has(c);
            "#,
            "99,99,true",
        );
        assert_text_both(
            r#"
            let acc;
            function d(value, context) { acc = context.access; return value; }
            class C { @d #m() { return 'M'; } call() { return this.#m(); } }
            let c = new C();
            acc.has(c) + ',' + acc.has({}) + ',' + acc.get(c).call(c);
            "#,
            "true,false,M",
        );
        assert_number_both(
            r#"
            function d(value, context) { return function (init) { return init * 2; }; }
            class C { @d #f = 21; get() { return this.#f; } }
            new C().get();
            "#,
            42.0,
        );
        assert_text_both(
            r#"
            function d(value, context) { return function () { return 'W'; }; }
            class C { @d #m() { return 'M'; } call() { return this.#m(); } }
            new C().call();
            "#,
            "W",
        );
        assert_text_both(
            r#"
            let seen;
            function d(value, context) { seen = context.kind + ':' + context.name + ':' + context.private + ':' + Object.keys(value).sort().join(',') + ':' + Object.keys(context.access).sort().join(','); return value; }
            class C { @d accessor #x = 5; getX() { return this.#x; } }
            new C().getX() + '|' + seen;
            "#,
            "5|accessor:#x:true:get,set:get,has,set",
        );
        assert_text_both(
            r#"
            function d(value, context) { const get = value.get, set = value.set; return { get() { return 'G:' + get.call(this); }, set(v) { set.call(this, v); } }; }
            class C { @d accessor #x = 1; getX() { return this.#x; } setX(v) { this.#x = v; } }
            let c = new C(); let before = c.getX(); c.setX(9); before + ',' + c.getX();
            "#,
            "G:1,G:9",
        );
    }

    #[test]
    fn decorator_expressions_capture_function_locals() {
        assert_text_both(
            r#"
            function f(tag) {
              let local = 'L';
              var count = 0;
              function make(a, b, c) {
                return function (klass) {
                  count += c;
                  return class extends klass { m() { return a + b + count; } };
                };
              }
              @make(tag, local, count + 2) class C {}
              return count + '|' + new C().m();
            }
            f('P');
            "#,
            "2|PL2",
        );
        assert_text_both(
            r#"
            var out;
            {
              let dec = function (klass) { return class extends klass { m() { return 'B'; } }; };
              @dec class C {}
              out = new C().m();
            }
            out;
            "#,
            "B",
        );
        assert_text_both(
            r#"
            var out = [];
            for (let dec of [
              function (klass) { return class extends klass { m() { return 'L1'; } }; },
              function (klass) { return class extends klass { m() { return 'L2'; } }; }
            ]) {
              @dec class C {}
              out.push(new C().m());
            }
            out.join(',');
            "#,
            "L1,L2",
        );
        assert_text_both(
            r#"
            var out = '';
            try {
              throw function (klass) { return class extends klass { m() { return 'C'; } }; };
            } catch (e) {
              @e class C {}
              out = new C().m();
            }
            out;
            "#,
            "C",
        );
        assert_text_both(
            r#"
            function f(base) {
              let suffix = '!';
              @((() => function (klass) { return class extends klass { m() { return base + suffix; } }; })()) class C {}
              return new C().m();
            }
            f('A');
            "#,
            "A!",
        );
        assert_text_both(
            r#"
            function f() {
              let prefix = 'P';
              function d(klass) {
                return class extends klass { m() { return prefix; } };
              }
              @d class C {}
              return new C().m();
            }
            f();
            "#,
            "P",
        );
        assert_text_both(
            r#"
            var seen = '';
            var obj = {
              tag: 'T',
              run() {
                @((seen = this.tag, function (klass) { return klass; })) class C {}
                return seen;
              }
            };
            obj.run();
            "#,
            "T",
        );
    }

    #[test]
    fn decorator_expressions_see_new_target_and_super() {
        assert_text_both(
            r#"
            var ok = false;
            function F() {
              @((ok = new.target === F, function (klass) { return klass; })) class C {}
            }
            new F();
            ok ? 'true' : 'false';
            "#,
            "true",
        );
        assert_text_both(
            r#"
            var seen = '';
            class Base { tag() { return 'B'; } }
            class Derived extends Base {
              m() {
                @((seen = super.tag(), function (klass) { return klass; })) class C {}
                return seen;
              }
            }
            new Derived().m();
            "#,
            "B",
        );
    }

    #[test]
    fn script_level_decorators_resolve_global_bindings() {
        assert_text_both(
            r#"
            let topLet = 'L';
            var topVar = 'V';
            function topFn() { return 'F'; }
            let seen = '';
            @((value, context) => { seen = topLet + topVar + topFn(); return value; }) class C {}
            seen + '|' + typeof C;
            "#,
            "LVF|function",
        );
        assert_text_both(
            r#"
            let topLet = 'L';
            var topVar = 'V';
            function topFn() { return 'F'; }
            function d(value, context) { return value; }
            @d class C {}
            topLet + topVar + topFn() + typeof C;
            "#,
            "LVFfunction",
        );
    }

    #[test]
    fn decorator_errors_route_through_try_catch() {
        assert_text_both(
            r#"
            var log = [];
            function bad() { throw new Error('boom'); }
            try {
              @bad class C {}
              log.push('class-ok');
            } catch (e) {
              log.push('caught:' + e.message);
            }
            log.push('after');
            log.join(',');
            "#,
            "caught:boom,after",
        );
        assert_text_both(
            r#"
            var log = [];
            function bad() { throw new TypeError('kaboom'); }
            try {
              class D { @bad m() {} }
              log.push('class-ok');
            } catch (e) {
              log.push(e.name + ':' + e.message);
            }
            log.push('after');
            log.join(',');
            "#,
            "TypeError:kaboom,after",
        );
        assert_text_both(
            r#"
            function f() {
              let msg = 'local';
              function boom() { throw new Error(msg); }
              try { @boom class C {} } catch (e) { return e.message; }
              return 'none';
            }
            f();
            "#,
            "local",
        );
    }

    #[test]
    fn decorator_expressions_resolve_with_bindings() {
        assert_text_both(
            r#"
            var holder = {
              dec: function (klass) { return class extends klass { m() { return 'W'; } }; },
              tag: 'before'
            };
            var result;
            with (holder) {
              @dec class C {}
              tag = 'after';
              result = tag + ':' + new C().m() + ':' + typeof C;
            }
            result + '|' + holder.tag;
            "#,
            "after:W:function|after",
        );
    }

    #[test]
    fn decorator_evaluation_order_matches_class_definition() {
        assert_text_both(
            r#"
            var log = [];
            function key(n) { log.push('key:' + n); return n; }
            function make(tag) {
              log.push('expr:' + tag);
              return function (value, context) {
                log.push('call:' + tag);
                if (tag === 'class') context.addInitializer(function () { log.push('class-init'); });
                if (tag === 'static') context.addInitializer(function () { log.push('static-extra'); });
                return tag === 'method' || tag === 'class' ? value : undefined;
              };
            }
            @make('class') class C {
              @(make('method')) [key('m')]() {}
              @(make('field')) [key('f')] = (log.push('field-init'), 1);
              @make('static') static s = (log.push('static-init'), 2);
            }
            log.join(',');
            "#,
            "key:m,key:f,expr:method,call:method,expr:field,call:field,expr:static,call:static,expr:class,call:class,static-init,static-extra,class-init",
        );
    }

    #[test]
    fn private_instance_fields_read_write_compound_update_and_logical() {
        assert_text_both(
            r#"
            class C {
              #x = 1;
              constructor(v) { this.#x = v; }
              read() { return this.#x; }
              add(v) { this.#x += v; return this.#x; }
              post() { return this.#x++; }
              pre() { return ++this.#x; }
              or(v) { this.#x ||= v; return this.#x; }
              nullish(v) { this.#x = null; this.#x ??= v; return this.#x; }
            }
            var c = new C(2);
            var a = c.add(3);
            var b = c.post();
            var d = c.pre();
            var e = c.or(9);
            var f = c.nullish(4);
            [a, b, d, e, f, c.read()].join('|')
            "#,
            "5|5|7|7|4|4",
        );
        assert_text_both(
            r#"
            class C {
              #u;
              uninitialized() { return typeof this.#u; }
              write(v) { this.#u = v; return this.#u; }
            }
            var c = new C();
            [c.uninitialized(), c.write(6)].join('|')
            "#,
            "undefined|6",
        );
    }

    #[test]
    fn private_static_fields_and_methods_use_the_class_receiver() {
        assert_text_both(
            r#"
            class C {
              static #s = 10;
              static #m() { return this.#s; }
              static inc() { this.#s += 5; return this.#s; }
              static read() { return C.#m(); }
              static has(o) { return #s in o; }
            }
            var c = new C();
            [C.inc(), C.read(), C.has(C), C.has(c)].join('|')
            "#,
            "15|15|true|false",
        );
    }

    #[test]
    fn private_getters_and_setters_run_on_private_access() {
        assert_text_both(
            r#"
            var log = '';
            class C {
              #v = 0;
              get #x() { log += 'g'; return this.#v; }
              set #x(v) { log += 's'; this.#v = v; }
              read() { return this.#x; }
              write(v) { this.#x = v; }
              bump() { return ++this.#x; }
            }
            var c = new C();
            c.write(4);
            var a = c.read();
            var b = c.bump();
            [a, b, c.read(), log].join('|')
            "#,
            "4|5|5|sggsg",
        );
    }

    #[test]
    fn private_method_calls_pass_the_receiver_as_this() {
        assert_text_both(
            r#"
            class C {
              #v;
              constructor(v) { this.#v = v; }
              #m(a) { return this.#v + a; }
              call(a) { return this.#m(a); }
              callOn(o, a) { return o.#m(a); }
              once() {
                var n = 0;
                var self = this;
                function get() { n++; return self; }
                return get().#m(1) + n;
              }
            }
            var c = new C(10);
            var d = new C(20);
            [c.call(2), c.callOn(d, 3), c.once()].join('|')
            "#,
            "12|23|12",
        );
    }

    #[test]
    fn private_in_checks_brands_and_requires_an_object() {
        assert_text_both(
            r#"
            class C {
              #x = 1;
              static has(o) { return #x in o; }
            }
            var c = new C();
            var out = '';
            try { C.has(5); } catch (e) { out = e instanceof TypeError ? 'T' : 'X'; }
            [C.has(c), C.has({}), C.has(new C()), out].join('|')
            "#,
            "true|false|true|T",
        );
    }

    #[test]
    fn wrong_brand_private_access_throws_type_error() {
        assert_text_both(
            r#"
            class A {
              #x = 1;
              static get(o) { return o.#x; }
              static set(o, v) { o.#x = v; }
              static add(o, v) { o.#x += v; }
            }
            class B { #x = 2; }
            var out = '';
            try { A.get(new B()); } catch (e) { out += e instanceof TypeError ? 'T' : 'X'; }
            try { A.set(new B(), 3); } catch (e) { out += e instanceof TypeError ? 'T' : 'X'; }
            try { A.add(new B(), 3); } catch (e) { out += e instanceof TypeError ? 'T' : 'X'; }
            try { A.get({}); } catch (e) { out += e instanceof TypeError ? 'T' : 'X'; }
            out
            "#,
            "TTTT",
        );
    }

    #[test]
    fn private_names_are_isolated_between_classes_and_shadowed_by_inner_classes() {
        assert_text_both(
            r#"
            class A { #x = 1; get() { return this.#x; } static is(o) { return #x in o; } }
            class B { #x = 2; get() { return this.#x; } static is(o) { return #x in o; } }
            var a = new A();
            var b = new B();
            [A.is(a), A.is(b), B.is(a), B.is(b), a.get(), b.get()].join('|')
            "#,
            "true|false|false|true|1|2",
        );
        assert_text_both(
            r#"
            class Outer {
              #x = 7;
              make() {
                class Inner { #x = 9; own() { return this.#x; } }
                class Reader { peek(o) { return o.#x; } }
                return [new Inner().own(), new Reader().peek(new Outer())].join('|');
              }
            }
            new Outer().make()
            "#,
            "9|7",
        );
    }

    #[test]
    fn private_access_works_inside_nested_arrows_and_functions() {
        assert_number_both(
            r#"
            class C {
              #v = 3;
              arrow() { return (() => this.#v)(); }
              fn() { return (function (self) { return self.#v; })(this); }
            }
            var c = new C();
            c.arrow() + c.fn()
            "#,
            6.0,
        );
    }

    #[test]
    fn private_field_initializers_observe_declaration_order_and_constructors() {
        assert_text_both(
            r#"
            var log = '';
            class C {
              #x = (log += 'f', 10);
              #y = (log += 'y', this.#x + 1);
              constructor() { log += 'c'; this.z = this.#x + this.#y; }
            }
            var c = new C();
            [c.z, log].join('|')
            "#,
            "21|fyc",
        );
    }

    #[test]
    fn auto_accessors_support_reads_writes_updates_and_overrides() {
        assert_text_both(
            r#"
            class C {
              accessor x = 5;
              bump() { return ++this.x; }
              read() { return this.x; }
            }
            var c = new C();
            var a = c.x;
            c.x = 10;
            var b = c.x;
            var u = c.bump();
            [a, b, u, c.read()].join('|')
            "#,
            "5|10|11|11",
        );
        assert_text_both(
            r#"
            class C { accessor x = 1; }
            class D extends C {
              get x() { return 42; }
              set x(v) { this.saved = v; }
            }
            var d = new D();
            d.x = 5;
            [d.x, d.saved].join('|')
            "#,
            "42|5",
        );
        assert_text_both(
            r#"
            class C {
              static accessor s = 2;
              static bump() { return ++this.s; }
            }
            [C.s, C.bump(), C.s].join('|')
            "#,
            "2|3|3",
        );
        assert_text_both(
            r#"
            class C {
              accessor #x = 4;
              get() { return this.#x; }
              set(v) { this.#x = v; }
              bump() { return this.#x++; }
            }
            var c = new C();
            var a = c.get();
            c.set(8);
            var b = c.get();
            var p = c.bump();
            [a, b, p, c.get()].join('|')
            "#,
            "4|8|8|9",
        );
    }

    #[test]
    fn super_property_access_and_calls_use_receiver_this() {
        assert_text_both(
            r#"
            var log = '';
            class B {
              constructor() { this.x = 1; this._p = 5; }
              m(t) { return 'B.m:' + this.x + ':' + t; }
              get g() { return 'B.g:' + this.x; }
              set s(v) { log += 's(' + v + ',' + (this === obj) + ')'; }
              get p() { return this._p; }
              set p(v) { this._p = v; }
              static sm(t) { return 'B.sm:' + this.name + ':' + t; }
              static get sg() { return 'B.sg:' + this.name; }
            }
            class C extends B {
              constructor() { super(); this.x = 2; }
              callM(t) { return super.m(t); }
              callMComputed(k, t) { return super[k](t); }
              callMParen(t) { return (super.m)(t); }
              callMSpread(t) { return super.m(...[t]); }
              static callSM(t) { return super.sm(t); }
              static readSG() { return super.sg; }
              readG() { return super.g; }
              writeS(v) { super.s = v; return log; }
              writeP(v) { super.p = v; return this._p; }
              compound(v) { return super.p += v; }
              pre() { return ++super.p; }
              post() { return super.p++; }
              computedRead(k) { return super[k]; }
              arrow(t) { return (() => super.m(t))(); }
              del() {
                try { delete super.p; return 'no'; }
                catch (e) { return e instanceof ReferenceError ? 'ref' : 'bad'; }
              }
              delComputed(k) {
                try { delete super[k]; return 'no'; }
                catch (e) { return e instanceof ReferenceError ? 'ref' : 'bad'; }
              }
            }
            var obj = new C();
            [
              obj.callM('a'), obj.callMComputed('m', 'b'), obj.callMParen('c'),
              obj.callMSpread('d'), obj.arrow('f'),
              C.callSM('e'), C.readSG(), obj.readG(), obj.writeS('q'),
              obj.del(), obj.delComputed('p'),
            ].join('|')
            "#,
            "B.m:2:a|B.m:2:b|B.m:2:c|B.m:2:d|B.m:2:f|B.sm:C:e|B.sg:C|B.g:2|s(q,true)|ref|ref",
        );
        assert_text_both(
            r#"
            class B {
              get p() { return this._p; }
              set p(v) { this._p = v; }
            }
            class C extends B {
              constructor() { super(); this._p = 5; }
              writeP(v) { super.p = v; return this._p; }
              compound(v) { return super.p += v; }
              pre() { return ++super.p; }
              post() { return super.p++; }
              computedRead(k) { return super[k]; }
            }
            var obj = new C();
            [obj.writeP(7), obj.compound(3), obj.pre(), obj.post(), obj.computedRead('p')].join('|')
            "#,
            "7|10|11|11|12",
        );
        assert_text_both(
            r#"
            var log = '';
            class B {
              get p() { return this._p; }
              set p(v) { this._p = v; }
            }
            class C extends B {
              constructor() { super(); this._p = 0; }
              andAssign(v) { return super.p &&= (log += 'A', v); }
              orAssign(v) { return super.p ||= (log += 'O', v); }
              nullishAssign(v) { return super.p ??= (log += 'N', v); }
              writeP(v) { super.p = v; }
              readP() { return super.p; }
            }
            var c = new C();
            var a = [c.andAssign(9), c.readP()].join(':');
            log = '';
            var b = [c.orAssign(5), c.readP(), log].join(':');
            c.writeP(6);
            log = '';
            var d = [c.nullishAssign(8), c.readP(), log].join(':');
            c.writeP(null);
            log = '';
            var e = [c.nullishAssign(4), c.readP(), log].join(':');
            [a, b, d, e].join('|')
            "#,
            "0:0|5:5:O|6:6:|4:4:N",
        );
    }

    #[test]
    fn super_deep_chain_and_static_and_accessor_inheritance() {
        assert_text_both(
            r#"
            class A {
              constructor() { this.tag = 'A'; }
              m() { return 'A' + this.tag; }
              get v() { return 'Av'; }
              static sm() { return 'sA'; }
            }
            class B extends A {
              constructor() { super(); this.tag += 'B'; }
              m() { return 'B>' + super.m(); }
              get v() { return 'Bv>' + super.v; }
              static sm() { return 'sB>' + super.sm(); }
            }
            class C extends B {
              constructor() { super(); this.tag += 'C'; }
              m() { return 'C>' + super.m(); }
              get v() { return 'Cv>' + super.v; }
              static sm() { return 'sC>' + super.sm(); }
            }
            var c = new C();
            [c.m(), C.sm(), c.v, c.tag].join('|')
            "#,
            "C>B>AABC|sC>sB>sA|Cv>Bv>Av|ABC",
        );
    }

    #[test]
    fn super_in_object_methods_arrows_base_constructor_and_derived_fallback() {
        assert_text_both(
            r#"
            var proto = { m() { return 'proto:' + this.x; }, get g() { return 'g:' + this.x; } };
            var obj = {
              __proto__: proto,
              x: 3,
              m() { return 'obj:' + super.m(); },
              ar() { return (() => super.m())(); },
              get gg() { return super.g; },
            };
            [obj.m(), obj.ar(), obj.gg].join('|')
            "#,
            "obj:proto:3|proto:3|g:3",
        );
        assert_text_both(
            r#"
            var captured = '';
            class B {
              constructor() { captured = super.toString(); this.ok = captured === '[object Object]'; }
              static s() { return super.toString === Object.prototype.toString ? 'o' : 'f'; }
            }
            var b = new B();
            [b.ok, B.s(), b instanceof B].join('|')
            "#,
            "true|f|true",
        );
        assert_text_both(
            r#"
            class B { constructor(x) { this.x = x; } m() { return this.x; } }
            class D extends B { constructor(x) { super(x); } n() { return super.m() + 1; } }
            var d = new D(4);
            [d.x, d.n(), d instanceof B].join('|')
            "#,
            "4|5|true",
        );
    }

    #[test]
    fn super_computed_key_ordering_matches_the_super_base_capture() {
        assert_text_both(
            r#"
            var proto = { p: 'ok' };
            var proto2 = { p: 'bad' };
            var obj = { __proto__: proto, m() { return super[key]; } };
            var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } };
            obj.m()
            "#,
            "ok",
        );
        assert_text_both(
            r#"
            var result = '';
            var proto = { set p(v) { result = 'ok'; } };
            var proto2 = { set p(v) { result = 'bad'; } };
            var obj = { __proto__: proto, m() { super[key] = 10; } };
            var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } };
            obj.m();
            result
            "#,
            "ok",
        );
        assert_number_both(
            r#"
            var proto = { p: 1 };
            var proto2 = { p: -1 };
            var obj = { __proto__: proto, m() { return super[key] += 1; } };
            var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } };
            obj.m()
            "#,
            2.0,
        );
        assert_number_both(
            r#"
            var proto = { p: 1 };
            var proto2 = { p: -1 };
            var obj = { __proto__: proto, m() { return ++super[key]; } };
            var key = { toString() { Object.setPrototypeOf(obj, proto2); return 'p'; } };
            obj.m()
            "#,
            2.0,
        );
        assert_text_both(
            r#"
            var caught, evaluated = false;
            class C extends Object {
              constructor() {
                try { super[(evaluated = true, 'x')]; } catch (e) { caught = e; }
              }
            }
            try { new C(); } catch (_) {}
            [caught instanceof ReferenceError, evaluated].join('|')
            "#,
            "true|false",
        );
    }

    #[test]
    fn class_name_binding_shadows_enclosing_locals_in_heritage_and_keys() {
        assert_number_both(
            r#"
            function f() {
              var x = 5;
              try { var y = class x extends x {}; return 2; }
              catch (e) { return e instanceof ReferenceError ? 1 : 3; }
            }
            f()
            "#,
            1.0,
        );
        assert_number_both(
            r#"
            function f() {
              var x = 5;
              try { class x { [x]() {} } return 2; }
              catch (e) { return e instanceof ReferenceError ? 1 : 3; }
            }
            f()
            "#,
            1.0,
        );
        assert_number_both(
            r#"
            function f() {
              var B = class {};
              var x = class x extends B { get() { return x; } };
              return new x().get() === x ? 1 : 2;
            }
            f()
            "#,
            1.0,
        );
    }

    #[test]
    fn derived_constructor_super_call_binding_and_return_rules() {
        assert_text_both(
            r#"
            function kind(e) { return e instanceof ReferenceError ? 'R' : e instanceof TypeError ? 'T' : 'X'; }
            function check(fn) { try { var v = fn(); return 'ok' + (v === undefined ? 'u' : ':' + v); } catch (e) { return kind(e); } }
            class B { constructor() { this.v = 7; } m() { return 5; } }
            class DThis extends B { constructor() { this.a = 1; } }
            class DSuperProp extends B { constructor() { super.m(); } }
            class DAfter extends B { constructor() { super(); this.a = this.v + 1; } }
            class DTwice extends B { constructor() { super(); super(); } }
            class DObject extends B { constructor() { return { z: 9 }; } }
            class DUndef extends B { constructor() { return undefined; } }
            class DPrimBefore extends B { constructor() { return 5; } }
            class DPrimAfter extends B { constructor() { super(); return 5; } }
            class DDefault extends B {}
            var caught = false;
            class DCatch extends B { constructor() { super(); try { return 0; } catch (e) { caught = true; } } }
            class DCatchSuper extends B { constructor() { try { return 0; } catch (e) { super(); } } }
            [
              check(function () { new DThis(); }),
              check(function () { new DSuperProp(); }),
              check(function () { return new DAfter().a; }),
              check(function () { new DTwice(); }),
              check(function () { return new DObject().z; }),
              check(function () { new DUndef(); }),
              check(function () { new DPrimBefore(); }),
              check(function () { new DPrimAfter(); }),
              check(function () { return new DDefault().v; }),
              check(function () { new DCatch(); }),
              check(function () { new DCatchSuper(); }),
              caught,
            ].join('|')
            "#,
            "R|R|ok:8|R|ok:9|R|T|T|ok:7|T|T|false",
        );
    }

    #[test]
    fn derived_constructor_super_call_fields_private_and_arrows() {
        assert_text_both(
            r#"
            class B { constructor() { this.x = 10; } }
            class D extends B {
              y = this.x + 1;
              #p = this.x * 2;
              constructor(makeObj) {
                super();
                this.after = this.y;
                if (makeObj) { return { custom: 1 }; }
              }
              p() { return this.#p; }
            }
            var d = new D(false);
            var o = new D(true);
            var fieldInits = 0;
            function bump() { fieldInits += 1; return 5; }
            class F extends B { w = bump(); constructor() { super(); return { custom: 2 }; } }
            var f = new F();
            var skipped = 0;
            function mark() { skipped += 1; return 1; }
            class E extends B {
              publicField = 5;
              #priv = 6;
              skippedField = mark();
              constructor() { return { kept: true }; }
              static hasPriv(o) { return #priv in o; }
            }
            var e = new E();
            class BA { constructor(x) { this.x = x; } }
            class DA extends BA {
              constructor(x) {
                var f = () => { super(x); this.y = this.x + 1; };
                f();
              }
            }
            var da = new DA(4);
            [
              d.x, d.y, d.after, d.p(), o.custom,
              f.custom, fieldInits,
              e.kept, 'publicField' in e, E.hasPriv(e), skipped,
              da.x, da.y, da instanceof BA,
            ].join('|')
            "#,
            "10|11|11|20|1|2|1|true|false|false|0|4|5|true",
        );
    }

    #[test]
    fn derived_constructor_super_call_spread_order_new_target_and_builtins() {
        assert_text_both(
            r#"
            var log = '';
            class B { constructor(v) { this.v = v; log += 'B'; } }
            class Other { constructor(v) { this.o = v; log += 'O'; } }
            var args = ['a', 2];
            class D extends B {
              constructor() { super(...args); this.arg = this.v; }
            }
            var d = new D();
            function mutateAnd(v) { Object.setPrototypeOf(E, Other); return v; }
            class E extends B {
              constructor() { super(mutateAnd(1)); }
            }
            var e = new E();
            [
              d.v, d.arg, d instanceof D, log,
              e.v, typeof e.o, e instanceof B,
              Object.getPrototypeOf(E) === Other,
            ].join('|')
            "#,
            "a|a|true|BB|1|undefined|true|true",
        );
        assert_text_both(
            r#"
            class Base { constructor() { this.b = new.target; } }
            class Derived extends Base {
              constructor() { super(); this.d = new.target; this.a = (() => new.target)(); }
              m() { return new.target; }
            }
            var d = new Derived();
            class A { fa = 1; }
            class AB extends A { fb = 2; constructor() { super(); this.sum = this.fa + this.fb; this.nt = new.target; } }
            var ab = new AB();
            class Err extends Error { constructor(m) { super(m); this.name = 'E'; } }
            var err = new Err('boom');
            var X = function () {};
            var rx = Reflect.construct(Derived, [], X);
            [
              d.b === Derived, d.d === Derived, d.a === Derived, d.m() === undefined,
              ab.fa, ab.fb, ab.sum, ab.nt === AB,
              err instanceof Err, err instanceof Error, err.message, err.name,
              rx.b === X, rx.d === X, rx.a === X,
            ].join('|')
            "#,
            "true|true|true|true|1|2|3|true|true|true|boom|E|true|true|true",
        );
    }

    #[test]
    fn derived_constructor_super_call_deep_chain() {
        assert_text_both(
            r#"
            class B { constructor(x) { this.x = x; } m() { return 1; } }
            class D extends B {
              constructor(x) {
                var f = () => { super(x); this.y = this.x + 1; };
                f();
              }
              n() { return super.m() + this.y; }
            }
            var d = new D(4);
            class A { constructor() { this.tag = 'A'; } }
            class M extends A { constructor() { super(); this.tag += 'M'; } }
            class N extends M { constructor() { super(); this.tag += 'N'; } }
            var n = new N();
            [d.x, d.y, d instanceof B, d.n(), n.tag].join('|')
            "#,
            "4|5|true|6|AMN",
        );
    }

    #[test]
    fn annex_b_block_functions_hoist_and_copy_natively() {
        assert_text_both(
            r#"
            function f() {
              var before = typeof g;
              { function g() { return 1; } }
              return before + ':' + typeof g + ':' + g();
            }
            f()
            "#,
            "undefined:function:1",
        );
        assert_text_both(
            r#"
            function f() { L: { break L; function g() {} } return typeof g; }
            function h() { if (false) { function g() {} } return typeof g; }
            function k() { { g = 1; function g() { return 2; } } return String(g); }
            function m() { { function g() {} g = 5; } return typeof g; }
            [f(), h(), k(), m()].join('|')
            "#,
            "undefined|undefined|1|function",
        );
        assert_text_both(
            r#"
            function dup() { { function g() { return 'a'; } function g() { return 'b'; } } return g(); }
            function sib() {
              var first;
              { function g() { return 'a'; } }
              first = g();
              { function g() { return 'b'; } }
              return first + g();
            }
            function cap() {
              var getter = () => g;
              { function g() { return 7; } }
              return typeof g + ':' + getter()();
            }
            function blockCap() {
              var arr = [];
              { function g() { return 3; } arr.push(() => g); }
              return arr[0]()();
            }
            [dup(), sib(), cap(), String(blockCap())].join('|')
            "#,
            "b|ab|function:7|3",
        );
    }

    #[test]
    fn annex_b_statement_functions_hoist_and_update() {
        assert_text_both(
            r#"
            function f(cond) { if (cond) function g() { return 1; } return typeof g; }
            function before() { var a = typeof g; if (false) function g() {} return a + ':' + typeof g; }
            [f(true), f(false), before()].join('|')
            "#,
            "function|undefined|undefined:undefined",
        );
        assert_text_both(
            r#"
            function sum() {
              var s = 0;
              for (var i = 0; i < 3; i++) {
                if (true) function g() { return i; }
                s += g();
              }
              return s;
            }
            function values() {
              var arr = [];
              for (var i = 0; i < 3; i++) {
                if (true) function g() { return i; }
                arr.push(g);
              }
              return arr[0]() + ':' + arr[1]() + ':' + arr[2]();
            }
            function cap() {
              var getter = () => g;
              if (true) function g() { return 9; }
              return getter()();
            }
            [String(sum()), values(), String(cap())].join('|')
            "#,
            "3|3:3:3|9",
        );
    }

    #[test]
    fn annex_b_strict_and_lexical_only_forms() {
        assert_text_both(
            "'use strict'; var r; { function f() { return 2; } r = f(); } typeof f + ':' + r",
            "undefined:2",
        );
        assert_text_both(
            "function f() { 'use strict'; var r; { function g() { return 3; } r = typeof g; } return r + ':' + typeof g; } f()",
            "function:undefined",
        );
        for fuse in [true, false] {
            let error = run_vm2_with_fusion("'use strict'; { function f() {} } f;", fuse)
                .expect_err("strict block function stays scoped");
            assert_eq!(error.kind, ErrorKind::ReferenceError);
            let parse = run_vm2_with_fusion("'use strict'; if (true) function f() {}", fuse)
                .expect_err("strict statement-position function is a syntax error");
            assert_eq!(parse.kind, ErrorKind::SyntaxError);
        }
        assert_text_both(
            r#"
            function f() { { async function g() {} return typeof g; } }
            function h() { { function* g() {} return typeof g; } }
            function out1() { { async function g() {} } return typeof g; }
            function out2() { { function* g() {} } return typeof g; }
            [f(), h(), out1(), out2()].join('|')
            "#,
            "function|function|undefined|undefined",
        );
    }

    #[test]
    fn annex_b_conflicts_and_existing_bindings() {
        assert_text_both(
            r#"
            function letConflict() {
              let g = 1;
              var inside;
              { function g() { return 2; } inside = g(); }
              return inside + ':' + g;
            }
            function constConflict() {
              const g = 1;
              var inside;
              { function g() { return 2; } inside = g(); }
              return inside + ':' + g;
            }
            function classConflict() {
              class g {}
              var keep = g;
              var inside;
              { function g() { return 2; } inside = g(); }
              return inside + ':' + (g === keep);
            }
            function paramConflict(g) {
              var inside;
              { function g() { return 3; } inside = g(); }
              return inside + ':' + g;
            }
            [letConflict(), constConflict(), classConflict(), paramConflict(1)].join('|')
            "#,
            "2:1|2:1|2:true|3:1",
        );
        assert_text_both(
            r#"
            function catchConflict() {
              var inside = 0;
              try { throw { x: 1 }; } catch ({ x }) {
                { function x() { return 2; } inside = x(); }
              }
              return inside + ':' + typeof x;
            }
            function existingVar(cond) {
              var g = 1;
              if (cond) { function g() { return 2; } }
              return typeof g === 'function' ? g() : String(g);
            }
            function existingFn() {
              function g() { return 1; }
              { function g() { return 2; } }
              return g();
            }
            function nested() {
              function inner() { { function g() { return 4; } } return typeof g; }
              return typeof g + ':' + inner();
            }
            [catchConflict(), existingVar(false), existingVar(true), existingFn(), nested()].join('|')
            "#,
            "2:undefined|1|2|2|undefined:function",
        );
    }

    #[test]
    fn annex_b_non_simple_params_recursion_switch_and_label() {
        assert_text_both(
            r#"
            function nonSimple(a = 1) { { function g() { return a; } } return typeof g + ':' + g(); }
            function nonSimpleParam(a = 1) { { function a() { return 2; } } return typeof a + ':' + a; }
            function nonSimpleStatement() { if (true) function g() { return 4; } return typeof g + ':' + g(); }
            function nonSimpleCaptured(a = 1) {
              var getter = () => g;
              var arr = [];
              { function g() { return a; } arr.push(() => g); }
              return getter()() + ':' + arr[0]()();
            }
            function recBlock() { { function f(n) { return n <= 1 ? 1 : n * f(n - 1); } } return f(5); }
            function recStatement() { if (true) function f(n) { return n <= 1 ? 1 : n * f(n - 1); } return f(5); }
            function stmtSelf() {
              if (true) function f() { return f; }
              var old = f;
              f = 1;
              return typeof old() + ':' + (old() === old);
            }
            function blockSelf() {
              var old;
              { function f() { return f; } old = f; }
              f = 1;
              return old() === old;
            }
            function sw(x) {
              switch (x) {
                case 1: function g() { return 1; } break;
                default: function g() { return 2; }
              }
              return typeof g === 'function' ? g() : String(g);
            }
            function lab() { label: function g() {} return typeof g; }
            function blab() { { label: function g() {} } return typeof g; }
            [
              nonSimple(), String(nonSimpleParam()), nonSimpleStatement(),
              nonSimpleCaptured(),
              String(recBlock()), String(recStatement()),
              stmtSelf(), String(blockSelf()),
              String(sw(1)), String(sw(2)), String(sw(9)), lab(), blab(),
            ].join('|')
            "#,
            "function:1|number:1|function:4|1:1|120|120|function:true|true|2|2|2|function|function",
        );
    }

    fn assert_matches_default(source: &str) {
        let mut expected_agent = Agent::new();
        let expected_realm = expected_agent
            .initialize_host_defined_realm()
            .expect("default realm");
        let expected = eval_default_in_realm(&mut expected_agent, expected_realm, source)
            .map_err(|error| error.kind);
        for fuse in [true, false] {
            let actual = run_vm2_with_fusion(source, fuse).map_err(|error| error.kind);
            assert_eq!(actual, expected, "source: {source}, fuse: {fuse}");
        }
    }

    #[test]
    fn with_bindings_reads_getters_prototype_and_unscopables() {
        assert_number_both("var o = { x: 3 }; var r; with (o) { r = x; } r", 3.0);
        assert_text_both(
            "var o = { get x() { return this === o ? 4 : 0; } }; var r; with (o) { r = x; } String(r)",
            "4",
        );
        assert_number_both(
            "var p = { x: 3 }; var o = Object.create(p); var r; with (o) { r = x; } r",
            3.0,
        );
        assert_number_both(
            "var o = { x: 1, [Symbol.unscopables]: { x: true } }; var x = 2; var r; with (o) { r = x; } r",
            2.0,
        );
        assert_number_both(
            "var o = { x: 1, [Symbol.unscopables]: { x: false } }; var r; with (o) { r = x; } r",
            1.0,
        );
        assert_text_both(
            "var o = { x: 2 }; var x = 1; var r = []; with (o) { r.push(x); delete o.x; r.push(x); } r.join(',')",
            "2,1",
        );
        assert_number_both("var o = {}; var x = 5; var r; with (o) { r = x; } r", 5.0);
        assert_text_both(
            "function f() { let x = 7; let o = {}; let r; with (o) { r = x; } return r; } String(f())",
            "7",
        );
    }

    #[test]
    fn with_boxes_primitives_and_rejects_nullish() {
        assert_text_both("var r; with (42) { r = toString(); } r", "42");
        assert_text_both("var r; with ('ab') { r = toUpperCase(); } r", "AB");
        for source in ["with (null) {}", "with (undefined) {}"] {
            for fuse in [true, false] {
                let error = run_vm2_with_fusion(source, fuse).expect_err("nullish with");
                assert_eq!(
                    error.kind,
                    ErrorKind::TypeError,
                    "source: {source}, fuse: {fuse}"
                );
            }
        }
    }

    #[test]
    fn with_nested_scopes_shadowing_and_closures() {
        assert_text_both(
            "var a = { x: 1 }, b = { x: 2, y: 3 }; var r; with (a) { with (b) { r = [x, y].join(','); } } r",
            "2,3",
        );
        assert_text_both(
            "var o = { a: 1 }; var r; with (o) { let a = 2; r = a; } r + ':' + o.a",
            "2:1",
        );
        assert_text_both(
            "var o = { x: 1 }; function f() { with (o) { var x = 2; } return x; } f() + ':' + o.x",
            "undefined:2",
        );
        assert_text_both(
            "var o = {}; function f() { with (o) { var x = 2; } return x; } f() + ':' + ('x' in o)",
            "2:false",
        );
        assert_text_both(
            "var o = { v: 7 }; var r; with (o) { let x = 8; r = () => x + v; } o.v = 9; String(r())",
            "17",
        );
        assert_text_both(
            "var o = { v: 5 }; function f() { with (o) { function g() { return v; } return g(); } } String(f())",
            "5",
        );
        assert_text_both(
            "var o = { f: function () { return this === o; }, g: 3 }; var r; with (o) { (function () { r = f() + ':' + g; })(); } r",
            "true:3",
        );
        assert_text_both(
            "function f() { return 1; }\
             var o = { f: function () { return this === o ? 'o' : 'no'; } };\
             var r; with (o) { r = f(); } r + ':' + f()",
            "o:1",
        );
        assert_text_both(
            "function outer() { with ({}) { { function g() { return 5; } } } return g(); } String(outer())",
            "5",
        );
    }

    #[test]
    fn with_identifier_calls_and_delete_typeof() {
        assert_text_both(
            "var o = { f: function () { return this === o; } }; var r; with (o) { r = f(); } String(r)",
            "true",
        );
        assert_text_both(
            "var log = []; var o = { f: function (a, b) { log.push(this === o, a, b); return 'ok'; } };\
             with (o) { f(log.push('arg1'), log.push('arg2')); } log.join(',')",
            "arg1,arg2,true,1,2",
        );
        assert_text_both(
            "var log = []; var o = { get f() { log.push('get'); return function () { log.push('call'); }; } };\
             with (o) { f(log.push('arg')); } log.join(',')",
            "get,arg,call",
        );
        assert_text_both(
            "var o = { a: 1 }; var r = []; with (o) { r.push(delete a, typeof a, delete missing, typeof missing); }\
             r.join(',')",
            "true,undefined,true,undefined",
        );
        assert_text_both(
            "var x = 1; var o = {}; var r; with (o) { r = [x, typeof x, delete x]; } r.join(',')",
            "1,number,false",
        );
        assert_text_both(
            "var o = {}; Object.defineProperty(o, 'x', { value: 1, configurable: false });\
             var r; with (o) { r = delete x; } String(r)",
            "false",
        );
    }

    #[test]
    fn with_assignments_resolve_references_before_rhs() {
        assert_text_both(
            "var o = { x: 2 }; var r = [];\
             with (o) { r.push(x++, x, ++x, x, x += 3, x, x &&= 9, x, x ||= 10); }\
             r.join(',') + ':' + o.x",
            "2,3,4,4,7,7,9,9,9:9",
        );
        assert_text_both(
            "var log = []; var o = { set x(v) { log.push('set', v, this === o); } };\
             with (o) { x = 5; } log.join(',')",
            "set,5,true",
        );
        assert_text_both(
            "var o = { x: 1 }; with (o) { x = (delete o.x, 2); } String(o.x) + ':' + ('x' in o)",
            "2:true",
        );
        assert_text_both(
            "var o = {}; var x = 10; with (o) { x = (o.x = 5, 7); } String(o.x) + ':' + String(x)",
            "5:7",
        );
        assert_text_both(
            "var o = { x: 1 }; with (o) { var x = (delete o.x, 2); }\
             String(o.x) + ':' + ('x' in o)",
            "2:true",
        );
        assert_text_both(
            "var o = {}; var z = 5; with (o) { var z = (o.z = 9, 4); } String(o.z) + ':' + String(z)",
            "9:4",
        );
        assert_text_both(
            "var o = { x: 1 }; var r; with (o) { (function () { x = (delete o.x, 5); })(); }\
             String(o.x) + ':' + ('x' in o)",
            "5:true",
        );
        assert_matches_default(
            "var o = { x: 1 }; with (o) { x = (delete o.x, 2); } String(o.x) + ':' + ('x' in o)",
        );
        assert_matches_default(
            "var o = {}; var x = 10; with (o) { x = (o.x = 5, 7); } String(o.x) + ':' + String(x)",
        );
        assert_matches_default(
            "var o = { x: 0 }; with (o) { for (var x in { a: 1, b: 2 }) {} } String(o.x) + ':' + String(this.x)",
        );
    }

    #[test]
    fn with_binding_pattern_evaluation_order() {
        assert_text_both(
            "var log = [];\
             var sourceKey = { toString: () => { log.push('sourceKey'); return 'p'; } };\
             var source = { get p() { log.push('get source'); return undefined; } };\
             var env = new Proxy({}, { has(t, pk) { log.push('binding::' + pk); return false; } });\
             var defaultValue = 0; var varTarget;\
             with (env) { var { [sourceKey]: varTarget = defaultValue } = source; }\
             log.join(',')",
            "binding::source,binding::sourceKey,sourceKey,binding::varTarget,get source,binding::defaultValue",
        );
        assert_text_both(
            "var log = [];\
             var source = { get p() { log.push('get source'); return undefined; } };\
             var env = new Proxy({}, { has(t, pk) { log.push('binding::' + pk); return false; } });\
             var defaultValue = 0; var varTarget;\
             with (env) { var { p: varTarget = defaultValue } = source; }\
             log.join(',')",
            "binding::source,binding::varTarget,get source,binding::defaultValue",
        );
        assert_text_both(
            "var log = [];\
             var it = { [Symbol.iterator]() { let done = false; return { next() {\
               log.push('next'); return done ? { done: true } : (done = true, { value: undefined, done: false });\
             } }; } };\
             var env = new Proxy({}, { has(t, pk) { log.push('binding::' + pk); return false; } });\
             var defaultValue = 0; var varTarget;\
             with (env) { var [varTarget = defaultValue] = it; }\
             log.join(',')",
            "binding::it,binding::varTarget,next,binding::defaultValue",
        );
    }

    #[test]
    fn with_control_flow_unwinds_the_environment() {
        assert_number_both("function f(o) { with (o) { return x; } } f({ x: 4 })", 4.0);
        assert_text_both(
            "var o = { x: 2 }; function f() { with (o) {\
               for (var i = 0; i < 5; i++) { if (i === 1) continue; if (i === 3) break; }\
               return x; } } String(f())",
            "2",
        );
        assert_text_both(
            "var o = { x: 1 }; var r; outer: { with (o) { r = x; break outer; } r = 99; } String(r)",
            "1",
        );
        assert_text_both(
            "function f() { var x = 2; var r; try { with ({ x: 9 }) { throw 1; } }\
             catch (e) { r = x + ':' + e; } return r; } f()",
            "2:1",
        );
        assert_text_both(
            "var log = []; var o = { x: 1 }; with (o) { try { log.push(x); throw 'e'; }\
             catch (e) { log.push(e, x); } finally { log.push('f', x); } } log.join(',')",
            "1,e,1,f,1",
        );
        assert_text_both(
            "var log = []; var d = { [Symbol.dispose]() { log.push('d'); } };\
             with ({ x: 1 }) { { using u = d; log.push('body', x); } } log.join(',')",
            "body,1,d",
        );
        assert_text_both(
            "var log = []; function d(n) { return { [Symbol.dispose]() { log.push(n); } }; }\
             function f() { using a = d('a'); with ({ x: 1 }) { log.push('in', x); } log.push('out'); }\
             f(); log.join(',')",
            "in,1,out,a",
        );
        assert_text_both(
            "var r = []; with ({}) { for (let i = 0; i < 3; i++) { r.push(() => i); } }\
             var s = ''; for (var k = 0; k < 3; k++) s += r[k](); s",
            "012",
        );
    }

    #[test]
    fn with_lowers_in_functions_arrows_methods_and_script_top() {
        assert_number_both(
            "var o = { x: 3 }; var f = () => { var r; with (o) { r = x; } return r; }; f()",
            3.0,
        );
        assert_number_both(
            "var o = { x: 4 }; var obj = { m() { var r; with (o) { r = x; } return r; } }; obj.m()",
            4.0,
        );
        assert_text_both(
            "var o = { x: 5 }; function f(a = 1, b = 2) { with (o) { return [x, a, b].join(','); } } f()",
            "5,1,2",
        );
        assert_number_both(
            "var obj = { get x() { with ({ y: 3 }) { return y + 1; } }, set x(v) { with ({}) { this.saved = v; } } };\
             obj.x = 9; obj.x * 10 + obj.saved",
            49.0,
        );
        assert_text_both(
            "var o = { x: 1 }; function F() { with (o) { this.x = x + 1; } } var inst = new F();\
             inst.x + ':' + o.x",
            "2:1",
        );
        assert_number_both(
            "var o = { x: 6 }; var r; with (o) { r = (function () { return arguments.length + (x - 6); })(1, 2); } r",
            2.0,
        );
        assert_number_both("with ({ x: 1 }) { var y = x + 1; } y", 2.0);
        assert_text_both(
            "with ({ x: 1 }) { let z = x + 1; var r = z; } String(r)",
            "2",
        );
        assert_number_both(
            "let v = 3; var r; with ({ v: 4 }) { r = v; } r * 10 + v",
            43.0,
        );
    }

    #[test]
    fn with_statement_completion_value_is_normalized() {
        for fuse in [true, false] {
            assert_eq!(
                run_vm2_with_fusion("1; with ({}) { }", fuse).expect("compile"),
                Value::Undefined
            );
            assert_eq!(
                run_vm2_with_fusion("2; with ({}) { 3; }", fuse).expect("compile"),
                Value::Number(3.0)
            );
            assert_eq!(
                run_vm2_with_fusion(
                    "1; do { 2; with ({}) { 3; break; } 4; } while (false);",
                    fuse
                )
                .expect("compile"),
                Value::Number(3.0)
            );
            assert_eq!(
                run_vm2_with_fusion("5; do { 6; with ({}) { break; } 7; } while (false);", fuse)
                    .expect("compile"),
                Value::Undefined
            );
        }
    }

    #[test]
    fn annex_b_script_global_forms() {
        assert_text_both(
            "{ function f() { return 4; } } typeof f + ':' + f()",
            "function:4",
        );
        assert_text_both(
            "if (true) function h() { return 5; } typeof h + ':' + h()",
            "function:5",
        );
        assert_text_both(
            "if (false) { function z() {} } typeof z + ':' + ('z' in globalThis)",
            "undefined:true",
        );
        assert_text_both(
            "var v = 1; { function v() { return 6; } } typeof v + ':' + v()",
            "function:6",
        );
        assert_text_both(
            "let f = 1; { function f() { return 2; } } typeof f",
            "number",
        );
        assert_text_both(
            r#"
            var first = 0;
            var current = 0;
            if (true) function f() { first = f; f = 123; current = f; return 'decl'; }
            var method = f;
            method();
            [typeof first, String(current), f()].join('|')
            "#,
            "function|123|decl",
        );
    }

    #[test]
    fn class_chunks_keep_global_cells_outside_class_env() {
        assert_text_both("class C { static self = C; } String(C.self === C)", "true");
        assert_text_both(
            "function f() { class C { static self = C; } return C.self === C; } String(f())",
            "true",
        );
        assert_text_both(
            "var threw = false; try { class C { [C]() {} } } catch (e) { threw = e instanceof ReferenceError; } String(threw)",
            "true",
        );
        assert_text_both(
            "function f() { var threw = false; try { class C { [C]() {} } } catch (e) { threw = e instanceof ReferenceError; } return threw; } String(f())",
            "true",
        );
        assert_text_both(
            "function f() { var X = 1; class C { [X]() { return 2; } } return new C()[X](); } String(f())",
            "2",
        );
        assert_text_both(
            "function outer() { var C = 'outer'; function inner() { class C { static self = C; } return C.self === C; } return inner() + ':' + C; } String(outer())",
            "true:outer",
        );
        assert_text_both(
            "function f() { let C = 5; let D = class C { static self = C; static outer = C === 5; }; return (D.self === D) + ':' + D.outer; } String(f())",
            "true:false",
        );
        assert_text_both(
            "function f() { var x = 1; class C { static { x = 2; } } return x; } String(f())",
            "2",
        );
        assert_text_both("var x = 1; class C { static { x = 2; } } String(x)", "2");
        assert_number_both(
            "class C { m(x) { return x + 1; } } var s = 0; for (var i = 0; i < 100; i++) s = (s + new C().m(i)) | 0; s",
            5050.0,
        );
        assert_text_both("class C { static { x = 5; } } var x = 0; String(x)", "0");
        assert_text_both("class C { static { x = 5; } } var x; String(x)", "5");
        assert_text_both(
            "class C { static v = 1; } var v = 2; String(C.v + ':' + v)",
            "1:2",
        );
        assert_text_both(
            "class C { static m() { return x; } } var x = 1; var a = C.m(); x = 7; var b = C.m(); String(a + ':' + b)",
            "1:7",
        );
        assert_text_both(
            "class C { m() { return x; } } var x = 1; var c = new C(); var a = c.m(); x = 7; var b = c.m(); String(a + ':' + b)",
            "1:7",
        );
    }

    #[test]
    fn base_constructor_fast_path_initializes_instance_elements() {
        assert_text_both(
            "class C { x = 1; constructor(n) { this.n = n; } sum() { return this.x + this.n; } } String(new C(2).sum())",
            "3",
        );
        assert_text_both(
            "var log = ''; class C { a = (log += 'a', 1); constructor() { log += 'c' + this.a; } } new C(); log",
            "ac1",
        );
        assert_text_both(
            "class C { #p = 4; #m() { return this.#p + 1; } constructor() { this.seen = this.#m(); this.has = #p in this; } } var c = new C(); String(c.seen + ':' + c.has)",
            "5:true",
        );
        assert_text_both(
            "function d(value, context) { return function (init) { return init + 1; }; } class C { #p = 5; #m() { return this.#p + 1; } @d f = 10; read() { return this.#m() + ':' + this.f; } } new C().read()",
            "6:11",
        );
        assert_number_both(
            "class C { x = 7; #m() { return this.x + 1; } get() { return this.#m(); } } new C().get()",
            8.0,
        );
        assert_number_both("class C { x = 7; } new C().x", 7.0);
        assert_text_both(
            "var n = 0; class B { b = (n += 1, 1); } class D extends B { d = (n += 1, 2); constructor() { super(); } } var x = new D(); x.b + x.d + ':' + n",
            "3:2",
        );
        assert_text_both(
            "var n = 0; class B {} class D extends B { d = (n += 1, 5); } var x = new D(); x.d + ':' + n",
            "5:1",
        );
        assert_text_both(
            "var log = ''; class C { a = (log += 'a', 1); b = (() => { log += 'b'; throw new Error('boom'); })(); constructor() { log += 'c'; } } var caught = ''; try { new C(); } catch (e) { caught = e.message; } log + ':' + caught",
            "ab:boom",
        );
        assert_text_both(
            "var log = ''; class C { x = (log += 'x', 1); constructor(n) { this.n = eval('n'); } } var c = new C(2); c.x + ':' + c.n + ':' + log",
            "1:2:x",
        );
        assert_number_both(
            "class C { x = 1; constructor(n) { this.n = n; } sum() { return this.x + this.n; } } var s = 0; for (var i = 0; i < 500; i++) s = (s + new C(i).sum()) | 0; s",
            125250.0,
        );
    }

    #[test]
    fn default_base_constructor_runs_natively() {
        assert_text_both(
            "class C {} var c = new C(); String(c instanceof C && Object.getPrototypeOf(c) === C.prototype)",
            "true",
        );
        assert_number_both("class C { x = 1; } new C().x", 1.0);
        assert_number_both(
            "class B { constructor(n) { this.n = n; } } class C extends B {} new C(4).n",
            4.0,
        );
        assert_number_both(
            "class C { x = 2; } var s = 0; for (var i = 0; i < 100; i++) s += new C().x; s",
            200.0,
        );
    }

    #[test]
    fn default_derived_constructor_runs_natively() {
        assert_text_both(
            "class B { constructor(n) { this.n = n; } } class D extends B {} String(new D(5).n)",
            "5",
        );
        assert_text_both(
            "class B {} class D extends B { x = 3; } var d = new D(); d.x + ':' + (d instanceof D)",
            "3:true",
        );
        assert_text_both(
            "class B { constructor() { this.from = 'base'; } } class D extends B {} Object.setPrototypeOf(D, function () { this.from = 'patch'; }); new D().from",
            "patch",
        );
        assert_text_both(
            "class B { constructor() { return { z: 9 }; } } class D extends B { x = 1; } var d = new D(); d.z + ':' + d.x + ':' + (d instanceof D)",
            "9:1:false",
        );
        assert_text_both(
            "class D extends null {} try { new D(); 'no' } catch (e) { String(e instanceof TypeError) }",
            "true",
        );
        assert_number_both(
            "class B { constructor(n) { this.n = n; } } class D extends B {} var s = 0; for (var i = 0; i < 500; i++) s = (s + new D(i).n) | 0; s",
            124750.0,
        );
    }
}
