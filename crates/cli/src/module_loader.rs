//! Filesystem loader for `--module`.
//!
//! The embed API resolves a relative import through two pieces: a name
//! resolver (`HostHooks::resolve_imported_specifier`) turns `./dep.js` written
//! in `dir/main.mjs` into a stable key, and a registry answers what that key
//! names. There is no file-backed `HostHooks` implementation in the runtime,
//! so this module registers the entry and everything reachable from it with
//! `Context::add_module_source`, then lets the engine parse, link and cache
//! the graph.
//!
//! The key is the file's canonical path. Registration is a pre-pass because
//! `resolve_imported_specifier` cannot read files: the walk follows static
//! imports, re-exports, literal `import('…')` calls, and the test262
//! `*_FIXTURE.*` sibling convention. A computed dynamic import whose target
//! was not registered cannot be resolved; the engine reports it as a missing
//! module.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::value::Value;
use runtime::api::ModuleStatus;
use runtime::{
    Context, HostHooks, JsModule, JsObject, JsString, JsValue, JsxConfig, ModuleSourceKind,
};

type Attribute = (syntax::ast::AttributeKey, Arc<[u16]>);

/// Whether `path` names a module by extension (`main.mjs`).
pub fn is_module_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mjs"))
}

/// Compile and evaluate a module graph rooted at `entry`. `drain` keeps
/// draining jobs while a top-level await is pending (the test262 async
/// protocol); without it a pending await is reported immediately.
pub fn run(context: &mut Context, entry: &Path, source: &str, drain: bool) -> Result<(), JsError> {
    let jsx = context.jsx_config().cloned();
    let aliases = Rc::new(RefCell::new(HashMap::new()));
    context.set_host_hooks(Box::new(FileModuleHooks {
        aliases: aliases.clone(),
    }));
    let entry_key = resolve_key(entry);
    let mut visited = HashSet::new();
    let mut alias_map = aliases.borrow_mut();
    register_bytes(
        context,
        &entry_key,
        source.as_bytes(),
        true,
        &mut visited,
        &mut alias_map,
        jsx.as_ref(),
    );
    if let Some(dir) = Path::new(&entry_key).parent() {
        register_fixture_siblings(context, dir, &mut visited, &mut alias_map, jsx.as_ref());
    }
    drop(alias_map);
    let module = context.compile_module(&entry_key, Some(&entry_key), source)?;
    // A self-import carrying `type: "text"|"bytes"` wants a synthetic module of
    // this file's bytes, not the running JavaScript record; aliasing the entry
    // would answer the cache first and ignore the attribute.
    if !entry_self_is_synthetic(&entry_key, source, &aliases.borrow(), jsx.as_ref()) {
        // A self-import must find this record, not a second parse of the file.
        context.register_module(&entry_key, &module)?;
    }
    context.instantiate_module(&module)?;
    context.evaluate_module(&module)?;
    if drain {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !module.stalled_top_level_await_modules().is_empty()
            && std::time::Instant::now() < deadline
        {
            context.drain_jobs()?;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    match module.status() {
        ModuleStatus::Evaluated => {
            if !module.stalled_top_level_await_modules().is_empty() {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "module evaluation did not settle: top-level await is still pending".into(),
                ));
            }
            Ok(())
        }
        ModuleStatus::Errored => {
            let Some(exception) = module.exception() else {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "module evaluation failed".into(),
                ));
            };
            let description = context.describe_thrown(&JsValue::from(exception));
            Err(JsError::new(ErrorKind::TypeError, description).with_value(exception))
        }
        status => Err(JsError::new(
            ErrorKind::TypeError,
            format!("module did not finish evaluating ({status:?})"),
        )),
    }
}

/// Run `entry` as a classic script whose `import()` calls resolve from the
/// filesystem. The script's name is the entry key, which is the referrer a
/// relative dynamic import resolves against.
pub fn run_script(context: &mut Context, entry: &Path, source: &str) -> Result<(), JsError> {
    let jsx = context.jsx_config().cloned();
    let aliases = Rc::new(RefCell::new(HashMap::new()));
    context.set_host_hooks(Box::new(FileModuleHooks {
        aliases: aliases.clone(),
    }));
    let entry_key = resolve_key(entry);
    let mut visited = HashSet::new();
    let mut alias_map = aliases.borrow_mut();
    register_dynamic_targets(
        context,
        &entry_key,
        source,
        &mut visited,
        &mut alias_map,
        jsx.as_ref(),
    );
    drop(alias_map);
    let script = context.compile_script_named(source, Some(&entry_key))?;
    context.run_compiled_script(&script)?;
    context.drain_jobs()?;
    Ok(())
}

/// Whether `source` contains an `import(…)` (including the `.source` and
/// `.defer` forms). A computed specifier still counts: the `_FIXTURE` sibling
/// scan may supply it.
pub fn uses_dynamic_import(source: &str) -> bool {
    scan_dynamic_imports(source).1
}

#[derive(Debug)]
struct FileModuleHooks {
    /// A raw specifier a dynamic import used, mapped to the module's canonical
    /// key. A dynamic import inside a promise callback has no referrer name,
    /// so the engine falls back to the raw specifier as the registry key; the
    /// alias lets that key resolve, and the map lets the aliased module's own
    /// relative imports resolve against the file's real directory.
    aliases: Rc<RefCell<HashMap<String, String>>>,
}

impl HostHooks for FileModuleHooks {
    fn resolve_imported_specifier(
        &self,
        specifier: &JsString,
        referrer: Option<&JsString>,
    ) -> Option<JsString> {
        let path = resolve_path(
            &specifier.to_string_lossy(),
            referrer,
            &self.aliases.borrow(),
        )?;
        Some(JsString::from_utf8(&resolve_key(&path)))
    }

    fn initialize_import_meta_object(
        &self,
        module: &JsModule,
        meta: &JsObject,
    ) -> Result<(), JsError> {
        let Some(name) = module.as_api_module().name() else {
            return Ok(());
        };
        let name = self.aliases.borrow().get(&name).cloned().unwrap_or(name);
        let url = file_url(&name);
        meta.set(
            "url",
            JsValue::from(Value::String(Handle::new(JsString::from_utf8(&url)))),
        )
    }
}

fn resolve_path(
    specifier: &str,
    referrer: Option<&JsString>,
    aliases: &HashMap<String, String>,
) -> Option<PathBuf> {
    if !is_file_specifier(specifier) {
        return None;
    }
    if is_absolute_specifier(specifier) {
        return Some(PathBuf::from(specifier));
    }
    let referrer = referrer?.to_string_lossy();
    let referrer = aliases.get(&referrer).cloned().unwrap_or(referrer);
    let parent = Path::new(&referrer).parent()?;
    Some(parent.join(specifier))
}

fn is_file_specifier(specifier: &str) -> bool {
    specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier == "."
        || specifier == ".."
        || is_absolute_specifier(specifier)
}

fn is_absolute_specifier(specifier: &str) -> bool {
    specifier.starts_with('/') || Path::new(specifier).is_absolute()
}

fn resolve_key(path: &Path) -> String {
    let path = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    path.to_string_lossy().into_owned()
}

fn register_bytes(
    context: &mut Context,
    key: &str,
    bytes: &[u8],
    recurse: bool,
    visited: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    if !visited.insert(key.to_string()) {
        return;
    }
    add_module_source(context, key, bytes, ModuleSourceKind::Js, jsx);
    if !recurse {
        return;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    // A dependency that does not parse is registered anyway: its parse error
    // surfaces when the importing module resolves it (test262 resolution-phase
    // negative fixtures depend on that).
    let parsed = match jsx {
        Some(config) => parser::parse_module_with_jsx(text, config),
        None => parser::parse_module(text),
    };
    let Ok(module) = parsed else {
        return;
    };
    for item in &module.body {
        match item {
            syntax::ast::ModuleItem::Import(import) => {
                register_request(
                    context,
                    key,
                    &String::from_utf16_lossy(&import.specifier),
                    &import.attributes,
                    visited,
                    aliases,
                    jsx,
                );
            }
            syntax::ast::ModuleItem::Export(syntax::ast::ExportDecl::From {
                specifier,
                attributes,
                ..
            }) => {
                register_request(
                    context,
                    key,
                    &String::from_utf16_lossy(specifier),
                    attributes,
                    visited,
                    aliases,
                    jsx,
                );
            }
            _ => {}
        }
    }
    let (dynamic, _) = scan_dynamic_imports(text);
    for specifier in dynamic {
        register_dynamic_request(context, key, &specifier, visited, aliases, jsx);
    }
}

fn add_module_source(
    context: &mut Context,
    key: &str,
    bytes: &[u8],
    kind: ModuleSourceKind,
    jsx: Option<&JsxConfig>,
) {
    match jsx {
        Some(config) => context.add_module_source_with_jsx(key, bytes, kind, config),
        None => context.add_module_source(key, bytes, kind),
    }
}

fn register_dynamic_targets(
    context: &mut Context,
    referrer: &str,
    source: &str,
    visited: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    let (dynamic, _) = scan_dynamic_imports(source);
    for specifier in dynamic {
        register_dynamic_request(context, referrer, &specifier, visited, aliases, jsx);
    }
    if let Some(dir) = Path::new(referrer).parent() {
        register_fixture_siblings(context, dir, visited, aliases, jsx);
    }
}

fn register_request(
    context: &mut Context,
    referrer: &str,
    specifier: &str,
    attributes: &[Attribute],
    visited: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    let referrer = Some(JsString::from_utf8(referrer));
    let Some(path) = resolve_path(specifier, referrer.as_ref(), aliases) else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        // A missing target is left unregistered; the engine reports it and the
        // negative resolution fixtures see their TypeError.
        return;
    };
    let key = resolve_key(&path);
    let recurse = should_recurse(&path, attributes);
    register_bytes(context, &key, &bytes, recurse, visited, aliases, jsx);
}

fn register_dynamic_request(
    context: &mut Context,
    referrer: &str,
    specifier: &str,
    visited: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    let referrer = Some(JsString::from_utf8(referrer));
    let Some(path) = resolve_path(specifier, referrer.as_ref(), aliases) else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let key = resolve_key(&path);
    let recurse = should_recurse(&path, &[]);
    register_bytes(context, &key, &bytes, recurse, visited, aliases, jsx);
    register_alias(context, specifier, &key, &bytes, aliases, jsx);
}

/// A dynamic import inside a promise reaction has no referrer name, so the
/// engine falls back to the raw specifier as the registry key. Register the
/// same bytes under that key; a raw specifier that already names a different
/// module keeps its first meaning.
fn register_alias(
    context: &mut Context,
    raw: &str,
    key: &str,
    bytes: &[u8],
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    if aliases.contains_key(raw) {
        return;
    }
    add_module_source(context, raw, bytes, ModuleSourceKind::Js, jsx);
    aliases.insert(raw.to_string(), key.to_string());
}

/// Whether the entry imports itself with `type: "text"|"bytes"`, which makes
/// the self-import a synthetic module of the entry's own bytes.
fn entry_self_is_synthetic(
    entry_key: &str,
    source: &str,
    aliases: &HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) -> bool {
    let parsed = match jsx {
        Some(config) => parser::parse_module_with_jsx(source, config),
        None => parser::parse_module(source),
    };
    let Ok(module) = parsed else {
        return false;
    };
    let referrer = Some(JsString::from_utf8(entry_key));
    for item in &module.body {
        let (specifier, attributes) = match item {
            syntax::ast::ModuleItem::Import(import) => (&import.specifier, &import.attributes),
            syntax::ast::ModuleItem::Export(syntax::ast::ExportDecl::From {
                specifier,
                attributes,
                ..
            }) => (specifier, attributes),
            _ => continue,
        };
        if !matches!(
            attribute_type(attributes).as_deref(),
            Some("text" | "bytes")
        ) {
            continue;
        }
        let specifier = String::from_utf16_lossy(specifier);
        if let Some(path) = resolve_path(&specifier, referrer.as_ref(), aliases)
            && resolve_key(&path) == entry_key
        {
            return true;
        }
    }
    false
}

fn should_recurse(path: &Path, attributes: &[Attribute]) -> bool {
    if matches!(
        attribute_type(attributes).as_deref(),
        Some("json" | "text" | "bytes")
    ) {
        return false;
    }
    !path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

fn attribute_type(attributes: &[Attribute]) -> Option<String> {
    for (key, value) in attributes {
        let is_type = match key {
            syntax::ast::AttributeKey::Ident(atom) => {
                crux::lookup(*atom).to_string_lossy() == "type"
            }
            syntax::ast::AttributeKey::Str(text) => String::from_utf16_lossy(text) == "type",
        };
        if is_type {
            return Some(String::from_utf16_lossy(value));
        }
    }
    None
}

fn register_fixture_siblings(
    context: &mut Context,
    dir: &Path,
    visited: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
    jsx: Option<&JsxConfig>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains("_FIXTURE.") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let recurse = should_recurse(&path, &[]);
        let key = resolve_key(&path);
        register_bytes(context, &key, &bytes, recurse, visited, aliases, jsx);
        register_alias(context, &format!("./{name}"), &key, &bytes, aliases, jsx);
    }
}

/// The string-literal specifiers of `import('…')`, `import.source('…')`, and
/// `import.defer('…')`, plus whether the source contains any dynamic import.
/// Computed specifiers are not discoverable here and stay unsupported unless
/// the target is one of the registered `_FIXTURE` siblings.
fn scan_dynamic_imports(source: &str) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut has_dynamic = false;
    let bytes = source.as_bytes();
    let mut index = 0;
    while let Some(offset) = source[index..].find("import") {
        let at = index + offset;
        index = at + "import".len();
        if at > 0 && is_identifier_continue(bytes[at - 1]) {
            continue;
        }
        let rest = source[index..].trim_start();
        let rest = rest
            .strip_prefix(".source")
            .or_else(|| rest.strip_prefix(".defer"))
            .unwrap_or(rest)
            .trim_start();
        let Some(args) = rest.strip_prefix('(') else {
            continue;
        };
        has_dynamic = true;
        let args = args.trim_start();
        let Some(quote) = args.chars().next().filter(|c| *c == '\'' || *c == '"') else {
            continue;
        };
        if let Some(end) = args[1..].find(quote) {
            out.push(args[1..=end].to_string());
        }
    }
    (out, has_dynamic)
}

fn is_identifier_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn file_url(path: &str) -> String {
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("slag-module-test-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Fixture { dir }
        }

        fn write(&self, name: &str, source: &str) {
            let path = self.dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, source).unwrap();
        }

        fn run(&self, entry: &str) -> (Context, Result<(), JsError>) {
            let path = self.dir.join(entry);
            let source = std::fs::read_to_string(&path).unwrap();
            let mut context = Context::new().unwrap();
            let result = super::run(&mut context, &path, &source, false);
            (context, result)
        }

        fn run_script(&self, entry: &str) -> (Context, Result<(), JsError>) {
            let path = self.dir.join(entry);
            let source = std::fs::read_to_string(&path).unwrap();
            let mut context = Context::new().unwrap();
            let result = super::run_script(&mut context, &path, &source);
            (context, result)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn result_number(context: &mut Context, name: &str) -> Option<f64> {
        context.eval(name).unwrap().as_number()
    }

    #[test]
    fn static_import_and_re_export() {
        let fixture = Fixture::new();
        fixture.write("dep.js", "export const value = 42;\n");
        fixture.write("reexport.js", "export { value } from './dep.js';\n");
        fixture.write(
            "main.mjs",
            "import { value } from './reexport.js';\nglobalThis.result = value;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(42.0));
    }

    #[test]
    fn a_cycle_evaluates_each_module_once() {
        let fixture = Fixture::new();
        fixture.write(
            "a.mjs",
            "import { b } from './b.mjs';\nexport function a() { return 'a'; }\nglobalThis.result = b();\n",
        );
        fixture.write(
            "b.mjs",
            "import { a } from './a.mjs';\nexport function b() { return a() + 'b'; }\n",
        );
        let (mut context, result) = fixture.run("a.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            context.eval("result").unwrap().as_string().as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn a_self_import_finds_the_running_record() {
        let fixture = Fixture::new();
        fixture.write(
            "main.mjs",
            "export const marker = {};\nimport { marker as self } from './main.mjs';\nglobalThis.result = self === marker;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(context.eval("result").unwrap().as_boolean(), Some(true),);
    }

    #[test]
    fn a_text_self_import_reads_the_entry_bytes() {
        let fixture = Fixture::new();
        fixture.write(
            "main.mjs",
            "import text from './main.mjs' with { type: 'text' };\nglobalThis.result = text;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        let text = context.eval("result").unwrap().as_string().unwrap();
        assert!(text.contains("import text"), "{text:?}");
    }

    #[test]
    fn json_import_attribute() {
        let fixture = Fixture::new();
        fixture.write("data.json", "{\"answer\": 42}\n");
        fixture.write(
            "main.mjs",
            "import data from './data.json' with { type: 'json' };\nglobalThis.result = data.answer;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(42.0));
    }

    #[test]
    fn literal_dynamic_import_is_registered() {
        let fixture = Fixture::new();
        fixture.write("dep.js", "export const value = 42;\n");
        fixture.write(
            "main.mjs",
            "const ns = await import('./dep.js');\nglobalThis.result = ns.value;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(42.0));
    }

    #[test]
    fn fixture_sibling_serves_a_computed_dynamic_import() {
        let fixture = Fixture::new();
        fixture.write("dep_FIXTURE.js", "export const value = 7;\n");
        fixture.write(
            "main.mjs",
            "const name = './dep' + '_FIXTURE.js';\nconst ns = await import(name);\nglobalThis.result = ns.value;\n",
        );
        let (mut context, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(7.0));
    }

    #[test]
    fn import_meta_is_initialized() {
        let fixture = Fixture::new();
        fixture.write(
            "main.mjs",
            "if (typeof import.meta.url !== 'string') throw new Error('no url');\n",
        );
        let (_, result) = fixture.run("main.mjs");
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn a_missing_module_is_a_resolution_error() {
        let fixture = Fixture::new();
        fixture.write("main.mjs", "import './missing.js';\n");
        let (_, result) = fixture.run("main.mjs");
        let error = result.unwrap_err();
        assert!(error.message.contains("Cannot find module"), "{error:?}");
    }

    #[test]
    fn a_dependency_parse_error_is_a_syntax_error() {
        let fixture = Fixture::new();
        fixture.write("bad.js", "export const = 1;\n");
        fixture.write("main.mjs", "import './bad.js';\n");
        let (_, result) = fixture.run("main.mjs");
        assert_eq!(result.unwrap_err().kind, ErrorKind::SyntaxError);
    }

    #[test]
    fn a_thrown_module_error_carries_its_value() {
        let fixture = Fixture::new();
        fixture.write("main.mjs", "throw new Error('boom');\n");
        let (mut context, result) = fixture.run("main.mjs");
        let error = result.unwrap_err();
        let value = error.value.expect("the thrown value");
        assert!(
            context
                .describe_thrown(&JsValue::from(value))
                .starts_with("Error: boom")
        );
    }

    #[test]
    fn a_script_dynamic_import_resolves_from_its_path() {
        let fixture = Fixture::new();
        fixture.write("dep.js", "export const value = 42;\n");
        fixture.write(
            "main.js",
            "import('./dep.js').then(ns => { globalThis.result = ns.value; });\n",
        );
        let (mut context, result) = fixture.run_script("main.js");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(42.0));
    }

    #[test]
    fn a_script_computed_dynamic_import_uses_a_fixture_sibling() {
        let fixture = Fixture::new();
        fixture.write("dep_FIXTURE.js", "export const value = 7;\n");
        fixture.write(
            "main.js",
            "const name = './dep' + '_FIXTURE.js';\nimport(name).then(ns => { globalThis.result = ns.value; });\n",
        );
        let (mut context, result) = fixture.run_script("main.js");
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(result_number(&mut context, "result"), Some(7.0));
    }

    #[test]
    fn detects_dynamic_imports() {
        assert!(!uses_dynamic_import("var value = 1;\n"));
        assert!(uses_dynamic_import("import('./dep.js');\n"));
        assert!(uses_dynamic_import("import(name);\n"));
        assert!(uses_dynamic_import("import.source('./dep.wasm');\n"));
    }

    #[test]
    fn an_unsettled_top_level_await_is_reported() {
        let fixture = Fixture::new();
        fixture.write("main.mjs", "await new Promise(() => {});\n");
        let (_, result) = fixture.run("main.mjs");
        let error = result.unwrap_err();
        assert!(error.message.contains("top-level await"), "{error:?}");
    }
}
