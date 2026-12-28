//! The `slag` embedding API: the host-facing surface of the Slag engine.
//!
//! One crate to depend on — a [`Context`] per agent/realm, [`JsValue`] and
//! [`JsObject`] handles, host callbacks and hooks, and (with the `jit`
//! feature) the Cranelift JIT hook. Everything else in the workspace is
//! internal; nothing else is part of the embedding contract.
//!
//! ```
//! use slag::{Context, JsValue};
//!
//! let mut context = Context::new().unwrap();
//! let value = context.eval("1 + 2").unwrap();
//! assert_eq!(value.as_number(), Some(3.0));
//! ```

pub use crux::error::{ErrorKind, JsError};
pub use crux::heap::GcObserver;
pub use crux::string::JsString;
pub use crux::typed_array::SharedBuffer;
pub use crux::value::Value;
pub use crux::{BigInt, SourceLocation};
pub use runtime::HostHooks;
pub use runtime::dump;
pub use runtime::embed::{
    BindingView, BufferInfo, CallbackWindow, CompiledScript, Context, FunctionCall, HostCallbacks,
    HostFn, JsModule, JsObject, JsValue, ModuleNamespacePhase, ModuleReplaceError,
    ModuleSourceKind, ModuleUpdate, OwnProperty, OwnPropertyView, PROPERTY_DONT_DELETE,
    PROPERTY_DONT_ENUM, PROPERTY_READ_ONLY, PauseInfo, PauseReason, PausedScopeKind,
    PromiseHandles, PromiseState, RequestedExports, ScopeView, StepMode, TemplateInstance,
    TypedArrayInfo, TypedArrayKind, buffer_info, typed_array_info, value_is_constructor,
    value_type_mask,
};
pub use runtime::embed::{OutputFn, RandomFn};
pub use runtime::sampler;
pub use runtime::{JsxConfig, JsxConfigError, JsxFragment, JsxPath, JsxTransform};

/// The V8-shaped Rust surface — [`Isolate`](api::Isolate), [`Context`](api::Context),
/// [`Local`](api::Local), [`Module`](api::Module) and the rest — re-exported so a
/// host porting from the `v8` crate depends on this crate alone.
pub use runtime::api;

pub mod buffers;
pub mod objects;

/// Re-export the WebAssembly engine, so an embedder can drive a module from
/// Rust (`Store`/`Instance`/`Memory`/`Value`) instead of through the JS API.
#[cfg(feature = "wasm")]
pub use runtime::wasm;

/// Install the Cranelift JIT hook on `context`'s agent (feature `jit`).
///
/// The hook is what makes hot certified bodies run at machine speed; the
/// CLI and conformance sweep enable it by default.
#[cfg(feature = "jit")]
pub fn install_jit(context: &mut Context) -> Result<(), String> {
    jit::install(context.agent_mut())
}

/// The process-global JIT counters: bodies compiled, bodies refused (which run
/// interpreted), evictions, and deopts. A host reads this after loading its
/// scene to see how many bodies the JIT accepted versus refused — the
/// per-verdict signal the refusal census used to dump, now available from the
/// embedding surface. A single-context host reads that context's totals.
#[cfg(feature = "jit")]
pub use runtime::jit::{JitStats, jit_stats};

#[cfg(test)]
mod tests {
    use super::*;

    /// The types a host must name to call the embed API or implement a hook are
    /// reachable from this crate alone: `JsString`, `Value`, `BigInt` and
    /// `SourceLocation` appear in the module, value and hook signatures, and
    /// `ModuleSourceKind` is an argument to `Context::add_module_source`.
    #[test]
    fn the_public_signatures_types_are_reachable_from_the_facade() {
        let specifier: JsString = JsString::from_utf8("m.js");
        assert_eq!(specifier.to_string_lossy(), "m.js");
        assert_eq!(ModuleSourceKind::Js, ModuleSourceKind::Js);
        let _: Option<Value> = None;
        let _: Option<BigInt> = None;
        let _: Option<SourceLocation> = None;
        let _: Option<Box<dyn GcObserver>> = None;
        let _: Option<SharedBuffer> = None;
        let update = ModuleUpdate::new("m.js", "export const x = 1;");
        let _: Result<(), ModuleReplaceError> = Ok(());
        assert_eq!(update.specifier, "m.js");
    }

    #[test]
    fn eval_works_through_the_facade() {
        let mut context = Context::new().unwrap();
        let value = context.eval("1 + 2").unwrap();
        assert_eq!(value.as_number(), Some(3.0));
    }

    #[test]
    fn snapshot_modules_round_trip_through_the_facade() {
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        let module = writer
            .compile_module("entry.js", Some("entry.js"), "export const answer = 42;")
            .unwrap();
        writer.instantiate_module(&module).unwrap();
        writer.evaluate_module(&module).unwrap();
        let blob = writer
            .write_snapshot_with_modules(std::slice::from_ref(&module))
            .unwrap();

        let mut reader = Context::new().unwrap();
        let restored = reader.read_snapshot_with_modules(&blob).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].name().as_deref(), Some("entry.js"));
        assert_eq!(restored[0].status(), api::ModuleStatus::Evaluated);
    }

    #[test]
    fn two_contexts_on_one_thread() {
        let mut a = Context::new().unwrap();
        let mut b = Context::new().unwrap();
        assert_eq!(a.eval("1 + 1").unwrap().as_number(), Some(2.0));
        assert_eq!(b.eval("2 + 2").unwrap().as_number(), Some(4.0));
    }

    #[test]
    fn contexts_stored_together_survive_moves() {
        // The host shape the sibling-GC bug bit: several contexts kept in one
        // container, so pushing reallocates and moves the earlier ones, and a
        // sibling collection roots the non-current ones.
        let mut contexts: Vec<Context> = Vec::new();
        for i in 0..4 {
            let mut context = Context::new().unwrap();
            context.eval(&format!("globalThis.tag = {i};")).unwrap();
            contexts.push(context);
        }
        // A collection driven by the last context must root the earlier ones.
        contexts[3].agent_mut().collect_garbage();
        for (i, context) in contexts.iter_mut().enumerate() {
            assert_eq!(
                context.eval("globalThis.tag").unwrap().as_number(),
                Some(i as f64)
            );
        }
    }

    #[cfg(feature = "jit")]
    #[test]
    fn two_jit_contexts_on_one_thread() {
        let mut a = Context::new().unwrap();
        install_jit(&mut a).unwrap();
        assert_eq!(a.eval("1 + 1").unwrap().as_number(), Some(2.0));
        let mut b = Context::new().unwrap();
        install_jit(&mut b).unwrap();
        // Compile bodies and allocate in `b`, then evaluate in `a`.
        b.eval("var acc = []; for (var i = 0; i < 20000; i++) { acc.push({ i: i }); } acc.length")
            .unwrap();
        assert_eq!(a.eval("1 + 1").unwrap().as_number(), Some(2.0));
        assert_eq!(b.eval("2 + 2").unwrap().as_number(), Some(4.0));
    }

    #[cfg(feature = "jit")]
    #[test]
    fn jit_stats_report_compiled_bodies() {
        let mut context = Context::new().unwrap();
        install_jit(&mut context).unwrap();
        let before = jit_stats();
        // A certified loop body compiles on its first consult; run it hot.
        context
            .eval(
                "function f() { var s = 0; for (var i = 0; i < 1000; i++) s += i; return s; } \
                 for (var k = 0; k < 10; k++) f();",
            )
            .unwrap();
        let after = jit_stats();
        assert!(
            after.compiled > before.compiled,
            "a loop body compiled ({} -> {})",
            before.compiled,
            after.compiled
        );
    }

    /// A host that installs its own global object implements [`api::HostOps`],
    /// so that trait is part of the boundary: this names it through `slag` alone
    /// — no `crux` dependency — builds a context over it, and calls the
    /// finalizer drain a host drives.
    #[test]
    fn a_host_defined_global_is_reachable_through_the_facade() {
        use crate::api::{Context, HostOps, Isolate};

        #[derive(Debug)]
        struct Global;

        impl HostOps for Global {}

        let mut isolate = Isolate::new();
        let context =
            Context::new_with_global_ops(&mut isolate, Some(std::rc::Rc::new(Global))).unwrap();
        let value = context.try_eval("1 + 1").expect("eval");
        assert_eq!(value.as_number(), Some(2.0));
        isolate.run_finalizers();
    }

    /// The V8-shaped surface, module loading included, is reachable from the
    /// embedding entrypoint alone — a host depends on `slag`, not `runtime`.
    #[test]
    fn the_v8_shaped_surface_is_reachable_through_the_facade() {
        use crate::api::{Isolate, Module, Object};
        let mut isolate = Isolate::new();
        let context = crate::api::Context::new(&mut isolate).expect("context");
        let module = Module::compile(&context, "m", "export const x = 41;").expect("compile");
        module.register(&context, "m").expect("register");
        module.instantiate(&context).expect("instantiate");
        module.evaluate(&context).expect("evaluate");
        let namespace = module.namespace(&context).expect("namespace");
        assert_eq!(
            Object::get(&context, &namespace, "x")
                .expect("get")
                .as_number(),
            Some(41.0)
        );
    }

    #[cfg(feature = "jit")]
    #[test]
    fn jit_hook_installs_and_runs_a_loop() {
        let mut context = Context::new().unwrap();
        install_jit(&mut context).unwrap();
        let value = context
            .eval("function f(n) { var s = 0; for (var i = 0; i < n; i++) { s += i; } return s; } f(1000)")
            .unwrap();
        assert_eq!(value.as_number(), Some(499500.0));
    }

    #[cfg(feature = "fs")]
    #[test]
    fn fs_globals_install_through_the_feature() {
        let mut context = Context::new().unwrap();
        context.install_fs().unwrap();
        assert!(context.eval("typeof fs").is_ok());
    }

    #[cfg(feature = "raylib")]
    #[test]
    fn raylib_namespace_installs_through_the_feature() {
        let mut context = Context::new().unwrap();
        context.install_raylib().unwrap();
        assert_eq!(
            context.eval("typeof rl").unwrap().as_string().as_deref(),
            Some("object")
        );
        assert!(context.eval("rl.drawCircle").is_ok());
    }

    #[test]
    fn rlx_demo_renders_headlessly_against_a_stub_rl() {
        // Run the actual rlx_demo.js (render + draw path) against a stub `rl`
        // backend so the demo file is exercised without a window. This keeps
        // the demo honest headlessly — a bad `rl`/`rlx` reference or a draw
        // mistake fails here instead of at the first frame on a display.
        let mut context = Context::new().unwrap();
        context.install_rlx().unwrap();
        context
            .eval(
                "if (typeof console === 'undefined') { globalThis.console = { log: function () {} }; }\n\
                 let frames = 0;\n\
                 globalThis.rl = {\n\
                     DARKGRAY: 1, RAYWHITE: 2,\n\
                     initWindow: function () {}, setTargetFPS: function () {},\n\
                     windowShouldClose: function () { frames += 1; return frames > 1; },\n\
                     beginDrawing: function () {}, endDrawing: function () {},
                     clearBackground: function () {}, drawText: function () {},
                     getFPS: function () { return 60; }, closeWindow: function () {},
                     getFrameTime: function () { return 0.016; },
                     drawRectangle: function () {}, drawCircle: function () {},
                     color: function (r, g, b, a) {
                         return ((r & 255) << 24) | ((g & 255) << 16) | ((b & 255) << 8) | (a & 255);
                     },
                     guiPanel: function () {}, guiLabel: function () {},
                     guiSlider: function () {}, guiCheckBox: function () {},
                     guiToggle: function () {}, guiTextBox: function () {},
                     guiButton: function () { return false; },
                     guiStatusBar: function () {},\n\
                 };\n",
            )
            .unwrap();
        context
            .eval_jsx(include_str!("../examples/rlx_demo.jsx"))
            .unwrap();
    }
}
