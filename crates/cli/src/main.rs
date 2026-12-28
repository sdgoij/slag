//! `slag` command-line runner and REPL (PLAN Phase 18 CLI polish).
//!
//! Usage: `slag [options] [file.js [args...]]`
//! - With a file: parse and evaluate it, exposing `process.argv` to the
//!   script; extra arguments are script arguments.
//! - Without a file: start the REPL (multi-line input; `.exit` or Ctrl-D
//!   quits).
//!
//! Flags: `--version`/`-V`, `--help`/`-h`, `--dump-ast`, `--dump-tokens`,
//! `--bench` (run the micro-benchmark suite; always the interpreter),
//! `--print-bytecode` (print the compiled step stream), `--jitless` (run
//! certified bodies in the interpreter; the Cranelift JIT is on by default
//! when the `jit` feature is compiled and this flag does not exist without
//! it), `--jit-bench` (run the JIT-vs-interpreter comparison suite),
//! `--module` (run the file as an ES module; `.mjs` implies it),
//! `--test262-object` (install test262's `$262` host object),
//! `--test262-agent` (install `$262.agent` with worker threads),
//! `--can-block` (let `Atomics.wait` block on the main agent),
//! `--drain-jobs` (keep draining jobs until quiet after the run), and
//! the accepted-no-op knobs `--stack-size N`,
//! `--max-old-space N`, `--harmony-*`, and `--allow-fs[=ROOT]` (install the
//! host `fs` global; without a root it is unrestricted, with one every path
//! is confined to that directory). `--help` lists the features this binary
//! was compiled with.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::time::Instant;

use crux::error::JsError;
use runtime::embed::{Context, JsValue};
use runtime::{JsxConfig, JsxPath};

mod module_loader;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The stack the headless runner's thread gets. A debug build's parser frame is
/// tens of kilobytes, and a JS engine's own recursion adds more, so the main
/// thread's default (1 MiB on Windows) is smaller than any real source needs.
#[cfg(not(feature = "raylib"))]
const RUNNER_STACK: usize = 16 * 1024 * 1024;

/// CLI knobs. The performance flags are accepted for CLI compatibility; the
/// GC knobs (`--gc-stress`, `--max-old-space`) are documented in
/// `.notes/gc-plan.md`.
#[derive(Debug, Default, Clone, PartialEq)]
struct Options {
    dump_ast: bool,
    dump_tokens: bool,
    bench: bool,
    print_bytecode: bool,
    gc_stress: bool,
    gc_verify: bool,
    gc_trace: bool,
    /// Accepted for compatibility: precise roots are always on (the
    /// conservative stack scan was removed, `.notes/gc-redesign.md`).
    precise_roots: bool,
    nursery_stress: bool,
    nursery_threshold: Option<usize>,
    jsx: bool,
    /// `--jsx-factory <path>`: classic JSX factory path (e.g.
    /// `React.createElement`); without `--jsx-fragment` fragments are
    /// unsupported. Setting it enables JSX.
    jsx_factory: Option<String>,
    /// `--jsx-fragment <path>`: classic JSX fragment path (e.g.
    /// `React.Fragment`); requires `--jsx-factory`.
    jsx_fragment: Option<String>,
    /// `--module`: run the file as an ES module. A `.mjs` file selects this
    /// without the flag.
    module: bool,
    /// `--test262-object`: install test262's `$262` host object (`global`,
    /// `evalScript`, `gc`, `createRealm`, `detachArrayBuffer`, `IsHTMLDDA`,
    /// `AbstractModuleSource`) before the script runs.
    test262_object: bool,
    /// `--test262-agent`: install `$262.agent` (worker threads and shared
    /// ArrayBuffer delivery) as well.
    test262_agent: bool,
    /// `--can-block`: let `Atomics.wait` block on the main agent (test262's
    /// `CanBlockIsTrue` flag). The default refuses it, matching a browser's
    /// main thread.
    can_block: bool,
    /// `--drain-jobs`: after the script/module runs, keep draining jobs until
    /// the queue is quiet (test262's async protocol: `waitAsync` timers and
    /// promise reactions can settle after the first drain).
    drain_jobs: bool,
    /// `--allow-fs[=ROOT]`: install the host `fs` global. Without a root the
    /// script gets the whole filesystem; with one, every path is confined.
    allow_fs: Option<Option<std::path::PathBuf>>,
    /// `--allow-rl-assets[=ROOT]`: let `rl.load*` read a path from disk (all of
    /// it, or confined to ROOT). Embedded assets always load.
    #[cfg(feature = "raylib")]
    allow_rl_assets: Option<Option<std::path::PathBuf>>,
    stack_size: Option<u64>,
    max_old_space: Option<u64>,
    #[cfg(feature = "jit")]
    jit_bench: bool,
    #[cfg(feature = "jit")]
    jitless: bool,
    /// `--corpus DIR`: time every `*.js` workload under DIR (recursive; each
    /// file defines `function bench() {...}` and ends with `bench();`) with
    /// the same steady-state protocol as `--jit-bench`. Prints one machine-
    /// readable line per workload:
    /// `bench\t<jit|jitless>\t<relpath>\t<ms>\t<result>`. Combined with
    /// `--jitless` to select which mode to measure (the corpus runner is the
    /// slag side of the tools/corpus cross-engine suite).
    #[cfg(feature = "jit")]
    corpus: Option<std::path::PathBuf>,
}

#[derive(Debug, PartialEq)]
enum Command {
    Version,
    Help,
    Run {
        file: String,
        args: Vec<String>,
        options: Options,
    },
    Repl(Options),
}

fn parse(args: &[String]) -> Command {
    let mut options = Options::default();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--version" | "-V" => return Command::Version,
            "--help" | "-h" => return Command::Help,
            "--dump-ast" => options.dump_ast = true,
            "--dump-tokens" => options.dump_tokens = true,
            "--jsx" => options.jsx = true,
            "--jsx-factory" => {
                index += 1;
                let Some(factory) = args.get(index) else {
                    eprintln!("slag: --jsx-factory needs a path");
                    return Command::Help;
                };
                options.jsx = true;
                options.jsx_factory = Some(factory.clone());
            }
            "--jsx-fragment" => {
                index += 1;
                let Some(fragment) = args.get(index) else {
                    eprintln!("slag: --jsx-fragment needs a path");
                    return Command::Help;
                };
                options.jsx_fragment = Some(fragment.clone());
            }
            "--module" | "-m" => options.module = true,
            "--test262-object" => options.test262_object = true,
            "--test262-agent" => options.test262_agent = true,
            "--can-block" => options.can_block = true,
            "--no-can-block" => options.can_block = false,
            "--drain-jobs" => options.drain_jobs = true,
            "--allow-fs" => options.allow_fs = Some(None),
            flag if flag.starts_with("--allow-fs=") => {
                let root = &flag["--allow-fs=".len()..];
                if root.is_empty() {
                    eprintln!("slag: --allow-fs= needs a directory");
                    return Command::Help;
                }
                options.allow_fs = Some(Some(std::path::PathBuf::from(root)));
            }
            #[cfg(feature = "raylib")]
            "--allow-rl-assets" => options.allow_rl_assets = Some(None),
            #[cfg(feature = "raylib")]
            flag if flag.starts_with("--allow-rl-assets=") => {
                let root = &flag["--allow-rl-assets=".len()..];
                if root.is_empty() {
                    eprintln!("slag: --allow-rl-assets= needs a directory");
                    return Command::Help;
                }
                options.allow_rl_assets = Some(Some(std::path::PathBuf::from(root)));
            }
            "--bench" => options.bench = true,
            "--print-bytecode" => options.print_bytecode = true,
            #[cfg(feature = "jit")]
            "--jit-bench" => options.jit_bench = true,
            #[cfg(feature = "jit")]
            "--corpus" => {
                index += 1;
                options.corpus = args.get(index).map(std::path::PathBuf::from);
            }
            #[cfg(feature = "jit")]
            "--jitless" => options.jitless = true,
            "--stack-size" => {
                index += 1;
                options.stack_size = args.get(index).and_then(|value| value.parse().ok());
            }
            "--max-old-space" => {
                index += 1;
                options.max_old_space = args.get(index).and_then(|value| value.parse().ok());
            }
            "--gc-stress" => options.gc_stress = true,
            "--gc-verify" => options.gc_verify = true,
            "--gc-trace" => options.gc_trace = true,
            "--precise-roots" => options.precise_roots = true,
            "--nursery-stress" => options.nursery_stress = true,
            "--nursery-threshold" => {
                index += 1;
                options.nursery_threshold = args.get(index).and_then(|value| value.parse().ok());
            }
            flag if flag.starts_with("--harmony") => {}
            flag if flag.starts_with('-') && flag != "-" => {
                eprintln!("slag: unknown flag {flag}");
                return Command::Help;
            }
            _ => positional.push(arg.clone()),
        }
        index += 1;
    }
    if options.jsx_fragment.is_some() && options.jsx_factory.is_none() {
        eprintln!("slag: --jsx-fragment requires --jsx-factory");
        return Command::Help;
    }
    if let Some(factory) = &options.jsx_factory {
        if let Err(error) = JsxPath::parse(factory) {
            eprintln!("slag: --jsx-factory: {error}");
            return Command::Help;
        }
        if let Some(fragment) = &options.jsx_fragment
            && let Err(error) = JsxPath::parse(fragment)
        {
            eprintln!("slag: --jsx-fragment: {error}");
            return Command::Help;
        }
    }
    let mut positional = positional.into_iter();
    match positional.next() {
        Some(file) => Command::Run {
            file,
            args: positional.collect(),
            options,
        },
        None => Command::Repl(options),
    }
}

fn main() -> ExitCode {
    // The guards bound recursion against the real stack (`runtime::stack`), so a
    // bigger stack also stops them refusing work that only the default stack
    // could not hold.
    #[cfg(not(feature = "raylib"))]
    {
        let runner = std::thread::Builder::new()
            .stack_size(RUNNER_STACK)
            .spawn(execute)
            .expect("the runner thread");
        match runner.join() {
            Ok(result) => match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => ExitCode::from(code),
            },
            // The runner panicked; its message is already on stderr.
            Err(_) => ExitCode::FAILURE,
        }
    }
    // A windowing host must create its window on the main thread, so the raylib
    // build stays where it is.
    #[cfg(feature = "raylib")]
    {
        match execute() {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => ExitCode::from(code),
        }
    }
}

fn execute() -> Result<(), u8> {
    // The parser bounds its recursion against the real stack, and a run that
    // never makes an agent (`--dump-ast`) has no other chance to install the
    // probe.
    runtime::stack::install_probe();
    // A flat self-time profile of this thread, printed when the run ends
    // (inert unless `SLAG_SAMPLE` is set).
    let _profile = runtime::sampler::Profiler::start();
    let args: Vec<String> = std::env::args().skip(1).collect();
    run(parse(&args))
}

fn run(command: Command) -> Result<(), u8> {
    match command {
        Command::Version => {
            println!("slag {VERSION}");
            Ok(())
        }
        Command::Help => {
            eprintln!("usage: slag [options] [file.js [args...]]");
            eprintln!("options:");
            eprintln!("  --version, -V");
            eprintln!("  --help, -h");
            eprintln!("  --dump-ast, --dump-tokens");
            eprintln!(
                "  --jsx                     parse the file/input with the JSX extension (rlx.h lowering)"
            );
            eprintln!(
                "  --jsx-factory PATH        classic JSX factory path (e.g. React.createElement)"
            );
            eprintln!(
                "  --jsx-fragment PATH       classic JSX fragment path (e.g. React.Fragment)"
            );
            eprintln!("  --module, -m              run the file as an ES module (.mjs implies it)");
            eprintln!("  --test262-object          install test262's $262 host object");
            eprintln!("  --test262-agent           install $262.agent (worker threads)");
            eprintln!("  --can-block               let Atomics.wait block on the main agent");
            eprintln!("  --drain-jobs              drain queued jobs until quiet after the run");
            eprintln!(
                "  --allow-fs[=ROOT]         install the host fs global (confined to ROOT when given)"
            );
            #[cfg(feature = "raylib")]
            eprintln!(
                "  --allow-rl-assets[=ROOT]  let rl.load* read files from disk (confined to ROOT when given)"
            );
            eprintln!("  --bench                   interpreter micro-benchmarks");
            #[cfg(feature = "jit")]
            eprintln!(
                "  --jitless                  disable the Cranelift JIT (it is on by default)"
            );
            #[cfg(feature = "jit")]
            eprintln!("  --jit-bench                JIT vs interpreter comparison");
            #[cfg(feature = "jit")]
            eprintln!(
                "  --corpus DIR               time every workload under DIR (one mode per run; see tools/corpus)"
            );
            eprintln!("  --print-bytecode");
            eprintln!("  --stack-size N            (no-op)");
            eprintln!("  --max-old-space N         bound the accounted heap at N bytes");
            eprintln!("  --gc-stress               collect both generations at every safe point");
            eprintln!("  --gc-verify               precise-mark check after every minor GC");
            eprintln!("  --nursery-stress          a minor GC at every safe point (barrier audit)");
            eprintln!(
                "  --nursery-threshold N     young boxes that pace a minor GC (default 8192)"
            );
            eprintln!("  --gc-trace                per-collection GC telemetry + an exit summary");
            eprintln!("  --precise-roots           root audit: skip the conservative stack scan");
            eprintln!("  --harmony-*               (no-op)");
            if cfg!(feature = "jit") {
                eprintln!();
                eprintln!("environment variables:");
                eprintln!(
                    "  SLAG_OPT=0                disable the optimizing JIT tier (default: on)"
                );
                eprintln!(
                    "  SLAG_TYPER=0              disable the typer's read guard (default: on)"
                );
                eprintln!(
                    "  SLAG_INLINE=1             enable the trial-inline splice (default: off)"
                );
                eprintln!("  SLAG_INLINE_BUDGET=N      inline code-growth budget (default: 256)");
                eprintln!(
                    "  SLAG_FEEDBACK=1           enable the call-site feedback probe (default: off)"
                );
                eprintln!(
                    "  SLAG_GUARD=0              disable the read-guard pruning pass (default: on)"
                );
                eprintln!("  SLAG_MEM2REG=0            disable frame-slot promotion (default: on)");
                eprintln!(
                    "  SLAG_WIDEN=0              disable narrow's effect widening (default: on)"
                );
                eprintln!(
                    "  SLAG_INT_CMP=0            disable the int32 comparison lane (default: on)"
                );
                eprintln!(
                    "  SLAG_JIT_WORK=N           executed-work floor that earns a compile (default: 16384)"
                );
                eprintln!(
                    "  SLAG_JIT_WORK_PER_STEP=N  executed work per body step required (default: 8192)"
                );
                eprintln!(
                    "  SLAG_JIT_VERIFY=1         keep Cranelift's IR verifier in release (default: off)"
                );
                eprintln!(
                    "  JIT_DUMP_IR=1             dump the optimizing tier's SSA IR to stderr"
                );
                eprintln!("                            and its materialization census");
                eprintln!(
                    "  JIT_DUMP_CLIF=1           dump Cranelift CLIF, disassembly, and bail reasons"
                );
                eprintln!(
                    "  JIT_DUMP_STEPS=1          dump blocking steps and shapes on a lift refusal"
                );
                eprintln!("  JIT_HELPER_STATS=1        print per-helper call counts at exit");
                eprintln!(
                    "  SLAG_CLOSURE_PHASES=1     print closure-creation phase cycles at exit"
                );
                eprintln!("  JIT_LEAF_TRACE=1          trace leaf-probe rejections");
                eprintln!("  SLAG_JIT_DEOPT_PROBE=N    force a deopt guard at step N");
                eprintln!("  SLAG_JIT_DEOPT_TRACE=1    trace each deopt");
                eprintln!("  see ENVIRONMENT.md for the full list (incl. test/tooling switches)");
            }
            eprintln!();
            eprintln!("compiled features: {}", compiled_features());
            Err(2)
        }
        Command::Run {
            file,
            args,
            options,
        } => run_file(&file, &args, &options),
        Command::Repl(options) => {
            #[cfg(feature = "jit")]
            {
                if options.jit_bench {
                    return run_jit_benchmarks(&options);
                }
                if let Some(dir) = &options.corpus {
                    return run_corpus(dir, !options.jitless, &options);
                }
            }
            if options.bench {
                let mut context = Context::new().map_err(report)?;
                context.set_gc_stress(options.gc_stress);
                // `--gc-stress` already forces the minor audit on; the
                // disjunction keeps `--gc-verify` from turning it back off.
                context.set_gc_verify(options.gc_verify || options.gc_stress);
                apply_nursery_options(&mut context, &options);
                return run_benchmarks(&mut context);
            }
            repl(&options)
        }
    }
}

fn report(error: impl std::fmt::Display) -> u8 {
    eprintln!("slag: {error}");
    1
}

/// The text the CLI prints for an escaping script error. A thrown value prints
/// the value itself — an `Error`'s `stack`, else its `console.log` rendering,
/// as Node's uncaught handler does — while an engine error with no thrown value
/// attached prints its kind and message.
fn render_error(context: &mut Context, error: &JsError) -> String {
    match error.value {
        Some(value) => context.describe_thrown(&JsValue::from(value)),
        None => error.to_string(),
    }
}

/// The surfaces this binary was compiled with, shown in `--help` so a user
/// can see what is active. The WebAssembly JS API ships behind the default-on
/// `wasm` cargo feature (the runtime gates the whole engine behind the same
/// feature), so a `--no-default-features` build drops it here instead of at
/// runtime. `cfg!` is a compile-time constant, so the list reflects this
/// build exactly.
fn compiled_features() -> String {
    let mut enabled = Vec::new();
    for (name, on) in [
        ("wasm", cfg!(feature = "wasm")),
        ("jit", cfg!(feature = "jit")),
        ("jsc", cfg!(feature = "jsc")),
        ("raylib", cfg!(feature = "raylib")),
        ("raygui", cfg!(feature = "raygui")),
    ] {
        if on {
            enabled.push(name);
        }
    }
    if enabled.is_empty() {
        enabled.push("(none)");
    }
    enabled.join(", ")
}

/// Parse and evaluate a script file (spec 16.1: ParseScript +
/// ScriptEvaluation in a fresh realm), exposing `process.argv`.
fn run_file(file: &str, args: &[String], options: &Options) -> Result<(), u8> {
    let source = std::fs::read_to_string(file).map_err(|e| {
        eprintln!("slag: {file}: {e}");
        1
    })?;
    run_file_inner(file, args, options, &source)
}

/// Build the context both the script and module runners use: the GC knobs,
/// the optional JIT, the host globals, and `process.argv`.
fn build_context(file: &str, args: &[String], options: &Options) -> Result<Context, u8> {
    let mut context = Context::new().map_err(report)?;
    if options.can_block {
        context.agent_mut().can_block = true;
    }
    context.set_gc_stress(options.gc_stress);
    // `--gc-stress` already forces the minor audit on; the disjunction keeps
    // `--gc-verify` from turning it back off.
    context.set_gc_verify(options.gc_verify || options.gc_stress);
    apply_nursery_options(&mut context, options);
    // The JIT is on by default when compiled; only `--jitless` turns it off.
    #[cfg(feature = "jit")]
    if !options.jitless {
        jit::install(context.agent_mut()).map_err(report)?;
    }
    if let Some(root) = &options.allow_fs {
        context.install_fs_in(root.as_deref()).map_err(report)?;
    }
    // JSX desugars to `rlx.h(...)` calls, so the declarative layer is part
    // of the legacy `--jsx` goal; a custom factory is an ordinary JS binding
    // the script must provide itself.
    let jsx = jsx_config(options);
    if jsx.as_ref() == Some(&JsxConfig::rlx()) {
        context.install_rlx().map_err(report)?;
    }
    context.set_jsx_config(jsx);
    // A raylib-enabled build always exposes the `rl` global; the feature is
    // the gate, and installing the module opens no window until the script
    // itself calls `rl.initWindow`. Only embedded assets load unless the host
    // grants disk access with `--allow-rl-assets`.
    #[cfg(feature = "raylib")]
    {
        let access = match &options.allow_rl_assets {
            None => runtime::raylib::AssetAccess::EmbeddedOnly,
            Some(None) => runtime::raylib::AssetAccess::Unrestricted,
            Some(Some(root)) => runtime::raylib::AssetAccess::Root(root.clone()),
        };
        context.install_raylib_with_access(access).map_err(report)?;
    }
    if !args.is_empty() {
        let mut argv = vec![
            std::env::current_exe()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "slag".to_string()),
            file.to_string(),
        ];
        argv.extend(args.iter().cloned());
        context.install_process_argv(&argv).map_err(report)?;
    }
    if options.test262_agent {
        #[cfg(feature = "jit")]
        let jitless = options.jitless;
        let init: runtime::test262_agent::WorkerInit = std::sync::Arc::new(move |agent| {
            #[cfg(feature = "jit")]
            if !jitless {
                jit::install(agent)
                    .map_err(|message| JsError::new(crux::error::ErrorKind::TypeError, message))?;
            }
            Ok(())
        });
        context.install_test262_agent(Some(init)).map_err(report)?;
    } else if options.test262_object {
        context.install_test262_host().map_err(report)?;
    }
    Ok(context)
}

fn run_file_inner(file: &str, args: &[String], options: &Options, source: &str) -> Result<(), u8> {
    let config = jsx_config(options);
    if is_module_entry(file, options) {
        return run_module_file(file, args, options, source);
    }
    if options.dump_tokens {
        dump_tokens(source)?;
    }
    if options.dump_ast {
        dump_ast(source, config.as_ref())?;
    }
    if options.print_bytecode {
        dump_bytecode(source, config.as_ref())?;
    }
    let mut context = build_context(file, args, options)?;
    let result = if config.is_none() && module_loader::uses_dynamic_import(source) {
        module_loader::run_script(&mut context, std::path::Path::new(file), source)
    } else if let Some(config) = &config {
        context.eval_with_jsx(source, config).map(|_| ())
    } else {
        context.eval(source).map(|_| ())
    };
    if options.drain_jobs && result.is_ok() {
        drain_until_quiet(&mut context, std::time::Duration::from_secs(15));
    }
    finish_gc_trace();
    dump_jit_stats();
    dump_jit_diagnostics(&context);
    match result {
        // A script file's completion value is not printed (matching node et
        // al.); the REPL prints its own results.
        Ok(_) => Ok(()),
        Err(error) => {
            eprintln!("slag: {}", render_error(&mut context, &error));
            Err(1)
        }
    }
}

/// The active JSX configuration the CLI options select: `--jsx` alone is the
/// legacy `rlx.h` config, `--jsx-factory` is classic lowering (fragments
/// unsupported unless `--jsx-fragment` names one).
fn jsx_config(options: &Options) -> Option<JsxConfig> {
    if !options.jsx {
        return None;
    }
    match &options.jsx_factory {
        Some(factory) => Some(
            match &options.jsx_fragment {
                Some(fragment) => JsxConfig::classic(factory, fragment),
                None => JsxConfig::classic_without_fragments(factory),
            }
            .expect("the JSX configuration is validated when options are parsed"),
        ),
        None => Some(JsxConfig::rlx()),
    }
}

/// Whether `file` runs as a module: `--module`, a `.mjs` extension, or a
/// `.jsx` extension when JSX is enabled.
fn is_module_entry(file: &str, options: &Options) -> bool {
    let path = std::path::Path::new(file);
    if options.module || module_loader::is_module_path(path) {
        return true;
    }
    options.jsx
        && path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsx"))
}

/// Compile and evaluate a module graph rooted at `file`.
fn run_module_file(file: &str, args: &[String], options: &Options, source: &str) -> Result<(), u8> {
    let mut context = build_context(file, args, options)?;
    let result = module_loader::run(
        &mut context,
        std::path::Path::new(file),
        source,
        options.drain_jobs,
    );
    if options.drain_jobs && result.is_ok() {
        drain_until_quiet(&mut context, std::time::Duration::from_secs(15));
    }
    finish_gc_trace();
    dump_jit_stats();
    dump_jit_diagnostics(&context);
    result.map_err(|error| {
        eprintln!("slag: {}", render_error(&mut context, &error));
        1
    })
}

/// Keep running the host job queue until it is quiet or `timeout` elapses.
/// A `waitAsync` resolution and its promise reactions can arrive after the
/// first drain, so the test262 async protocol needs more than one pass.
fn drain_until_quiet(context: &mut Context, timeout: std::time::Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if context.drain_jobs().is_err() || !context.has_pending_jobs() {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Lex `source` and print every token.
fn dump_tokens(source: &str) -> Result<(), u8> {
    let text = syntax::SourceText::from_utf8(source);
    let mut lexer = lexer::Lexer::new(&text, syntax::LexGoal::Div, true);
    loop {
        match lexer.next_token() {
            Ok(token) => {
                println!("{token:?}");
                if token.kind == syntax::TokenKind::Eof {
                    break;
                }
            }
            Err(error) => {
                eprintln!("slag: tokenize: {error}");
                return Err(1);
            }
        }
    }
    Ok(())
}

/// Parse `source` and print the AST.
fn dump_ast(source: &str, jsx: Option<&JsxConfig>) -> Result<(), u8> {
    let parsed = match jsx {
        Some(config) => parser::parse_script_with_jsx(source, config),
        None => parser::parse_script(source),
    };
    match parsed {
        Ok(program) => {
            println!("{program:#?}");
            Ok(())
        }
        Err(error) => {
            eprintln!("slag: parse: {error}");
            Err(1)
        }
    }
}

/// Parse `source` as a fast script, compile it, and print the bytecode
/// (`--print-bytecode`; the `.notes/bytecode-plan.md` Cut 5 debugging tool).
fn dump_bytecode(source: &str, jsx: Option<&JsxConfig>) -> Result<(), u8> {
    let parsed = match jsx {
        Some(config) => parser::parse_script_with_jsx(source, config),
        None => parser::parse_script(source),
    };
    match parsed {
        Ok(program) => {
            let strict =
                runtime::script::script_is_strict(&crux::JsString::from_utf8(source), &program);
            match runtime::ir::compile_statements(&program.body, strict, true, false) {
                Ok(body) => {
                    runtime::ir::debug_print_body(&body);
                    Ok(())
                }
                Err(error) => {
                    eprintln!("slag: compile: {error}");
                    Err(1)
                }
            }
        }
        Err(error) => {
            eprintln!("slag: parse: {error}");
            Err(1)
        }
    }
}

/// The REPL: read lines, continue while the input is syntactically
/// incomplete, evaluate complete inputs, and print the completion value.
fn repl(options: &Options) -> Result<(), u8> {
    let mut context = build_context("", &[], options)?;
    println!("slag {VERSION} REPL (type .exit or Ctrl-D to quit)");
    let stdin = io::stdin();
    let mut buffer = String::new();
    loop {
        let prompt = if buffer.is_empty() { "> " } else { "... " };
        print!("{prompt}");
        io::stdout().flush().map_err(|e| {
            eprintln!("slag: {e}");
            1
        })?;
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => {
                println!();
                break;
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("slag: {error}");
                return Err(1);
            }
        }
        if buffer.is_empty() && line.trim() == ".exit" {
            break;
        }
        buffer.push_str(&line);
        if !input_complete(&buffer) {
            continue;
        }
        let source = std::mem::take(&mut buffer);
        let result = match jsx_config(options) {
            Some(config) => context.eval_with_jsx(&source, &config),
            None => context.eval(&source),
        };
        match result {
            Ok(value) => {
                if value.type_name() != "undefined" {
                    println!("{value}");
                }
            }
            Err(error) => eprintln!("{}", render_error(&mut context, &error)),
        }
    }
    finish_gc_trace();
    Ok(())
}

/// Whether `source` looks like a complete program: no unclosed strings,
/// comments, templates, or bracket groups. Drives the REPL's `...` prompt.
fn input_complete(source: &str) -> bool {
    let chars: Vec<char> = source.chars().collect();
    let mut depth = 0i32;
    let mut in_string = None;
    let mut in_template = false;
    let mut line_comment = false;
    let mut block_comment = false;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if line_comment {
            if c == '\n' {
                line_comment = false;
            }
            index += 1;
            continue;
        }
        if block_comment {
            if c == '*' && chars.get(index + 1) == Some(&'/') {
                block_comment = false;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if let Some(quote) = in_string {
            if c == '\\' {
                index += 2;
            } else {
                if c == quote {
                    in_string = None;
                }
                index += 1;
            }
            continue;
        }
        match c {
            '/' if chars.get(index + 1) == Some(&'/') => {
                line_comment = true;
                index += 2;
            }
            '/' if chars.get(index + 1) == Some(&'*') => {
                block_comment = true;
                index += 2;
            }
            '\'' | '"' => {
                in_string = Some(c);
                index += 1;
            }
            '`' => {
                in_template = !in_template;
                index += 1;
            }
            '(' | '[' | '{' => {
                depth += 1;
                index += 1;
            }
            ')' | ']' | '}' => {
                depth -= 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    depth <= 0 && in_string.is_none() && !in_template && !block_comment
}

/// A5: apply the nursery and telemetry knobs. `--nursery-stress` sets the
/// threshold to 1 (a minor at every safe point); an explicit
/// `--nursery-threshold` then wins, so both flags together mean "minor as often
/// as the threshold says".
fn apply_nursery_options(context: &mut Context, options: &Options) {
    context.set_nursery_stress(options.nursery_stress);
    if let Some(threshold) = options.nursery_threshold {
        context.set_nursery_threshold(threshold);
    }
    if let Some(bytes) = options.max_old_space {
        context.set_max_old_space(bytes as usize);
    }
    context.set_gc_trace(options.gc_trace);
    if options.precise_roots {
        eprintln!(
            "slag: --precise-roots: precise roots are always on (the conservative \
             stack scan was removed); the flag is now a no-op"
        );
        context.set_precise_roots(true);
    }
}

/// A5 `--gc-trace`: the exit summary over every collection the run made. The
/// per-collection lines already went to stderr; this aggregates them, and the
/// `last_minor` line pairs the most recent minor's pause with the live set it
/// ran against — the "pause independent of the live set" check reads that
/// together with the live column of the per-collection lines.
/// `SLAG_JIT_STATS`: the process-global tier-up counters at exit. Diagnostic
/// only, so a benchmark can report how many bodies a run compiled.
fn dump_jit_stats() {
    if std::env::var_os("SLAG_JIT_STATS").is_none() {
        return;
    }
    let stats = runtime::jit::jit_stats();
    eprintln!(
        "jit-stats\tcompiled={}\trefused={}\tevicted={}\tdeopted={}",
        stats.compiled, stats.refused, stats.evicted, stats.deopted
    );
}

/// `SLAG_JIT_COVERAGE` / `JIT_HELPER_STATS`: the compiled-body coverage and
/// helper histogram at exit, for the S0 dashboard. Both are no-ops unless the
/// variable is set; the `--corpus` path takes its coverage snapshot in
/// `bench_once` (per row, before the context drops) and dumps helpers at the
/// end of the directory run.
#[cfg(feature = "jit")]
fn dump_jit_diagnostics(context: &Context) {
    jit::dump_coverage(context.agent());
    jit::dump_helper_counts();
    // The M1 member-probe census (`SLAG_MEMBER_STATS`): inert unless set. Dumped
    // here too so a single-file run classifies its member-read misses.
    runtime::jit::dump_member_stats();
    // The per-body self-time profile (`SLAG_BODY_STATS`); inert unless set.
    // Dumped here too so a single-file row profiles its compiled bodies.
    runtime::jit::dump_body_stats();
    // The C1 lane timer (`SLAG_LANE_STATS`): the certified-lane frame-build
    // cost per call, for a single-file run as well as the corpus. Inert unless
    // the variable is set.
    runtime::jit::dump_lane_stats();
    // The I5a call-site probe (`SLAG_FEEDBACK`), the trial inliner's site map
    // source. It records in the INTERPRETER, so a single-file run reports it
    // here too; inert unless the variable is set.
    jit::dump_feedback_summary();
    // The call-path lane census (`SLAG_CALL_CENSUS`); inert unless set.
    runtime::jit::dump_call_census();
}

#[cfg(not(feature = "jit"))]
fn dump_jit_diagnostics(_context: &Context) {
    runtime::jit::dump_call_census();
}

fn finish_gc_trace() {
    if !crux::heap::gc_trace_enabled() {
        return;
    }
    let records = crux::heap::take_gc_trace_records();
    if records.is_empty() {
        eprintln!("gc-trace\tsummary\tcollections=0");
        return;
    }
    let (mut minors, mut majors) = (0usize, 0usize);
    let (mut minor_pause, mut major_pause) = (0u64, 0u64);
    let (mut minor_max, mut major_max) = (0u64, 0u64);
    let mut swept = 0usize;
    let mut last_minor = None;
    for record in &records {
        swept += record.swept;
        if record.level == "minor" {
            minors += 1;
            minor_pause += record.pause_us;
            minor_max = minor_max.max(record.pause_us);
            last_minor = Some(*record);
        } else {
            majors += 1;
            major_pause += record.pause_us;
            major_max = major_max.max(record.pause_us);
        }
    }
    eprintln!(
        "gc-trace\tsummary\tcollections={}\tminors={}\tmajors={}\tswept={}",
        records.len(),
        minors,
        majors,
        swept,
    );
    eprintln!(
        "gc-trace\tsummary\tminor_pause_us\tavg={}\tmax={}\tmajor_pause_us\tavg={}\tmax={}",
        minor_pause / minors.max(1) as u64,
        minor_max,
        major_pause / majors.max(1) as u64,
        major_max,
    );
    if let Some(last) = last_minor {
        eprintln!(
            "gc-trace\tsummary\tlast_minor\tlive={}\tyoung={}\tremembered={}\tpause_us={}",
            last.live_before, last.young, last.remembered, last.pause_us,
        );
    }
}

/// Run the micro-benchmark suite: each snippet is evaluated once to warm up
/// (interning, hooks), then timed. The sources use `var` (not `let`) so a
/// second evaluation in the same realm is legal and the timed run measures
/// the real loop rather than a re-declaration error. The timings are only
/// comparable within a build profile; see `.notes/archive/perf/perf.md` for the benchmark
/// gates.
///
/// The last three rows exercise the Cut 3 continuation certification
/// shapes the first five predate: a closure reading an enclosing body's
/// captured binding (the context-chain slices), closures over a `for`
/// `let` head (the per-iteration machinery), and a constructor reading
/// `this` (the this slots + construct fast path). The `for (let i ...)`
/// head lives inside a function so re-evaluation stays legal.
fn run_benchmarks(context: &mut Context) -> Result<(), u8> {
    let benchmarks: &[(&str, &str)] = &[
        (
            "arithmetic",
            "var n = 0; for (var i = 0; i < 1_000_000; i++) { n += i * 2; } n",
        ),
        (
            "bare loop",
            "var n = 0; for (var i = 0; i < 1_000_000; i++) { n += 1; } n",
        ),
        (
            "indexed store",
            "var a = []; var l = 0; for (var i = 0; i < 1_000_000; i++) { a[l++] = i; } l",
        ),
        (
            "property access",
            "var o = { a: 1, b: 2 }; var n = 0; for (var i = 0; i < 1_000_000; i++) { n += o.a + o.b; } n",
        ),
        (
            "string concat",
            "var s = ''; for (var i = 0; i < 100_000; i++) { s += 'x'; } s.length",
        ),
        (
            "array iteration",
            "var a = [1,2,3,4,5,6,7,8,9,10]; var n = 0; for (var i = 0; i < 100_000; i++) { for (var v of a) { n += v; } } n",
        ),
        (
            "function calls",
            "function f(x) { return x + 1; } var n = 0; for (var i = 0; i < 1_000_000; i++) { n = f(n); } n",
        ),
        (
            "closure capture",
            "function make(base) { var x = base; return (y) => x + y; } var f = make(2); var n = 0; for (var i = 0; i < 1_000_000; i++) { n = f(n); } n",
        ),
        (
            "per-iteration",
            "function makeFns() { var fns = []; for (let i = 0; i < 16; i++) { fns.push(() => i); } return fns; } var fns = makeFns(); var n = 0; for (var j = 0; j < 100_000; j++) { n += fns[j & 15](); } n",
        ),
        (
            "construct churn",
            "function C(x) { this.x = x; } var n = 0; for (var i = 0; i < 100_000; i++) { var o = new C(i); n += o.x; } n",
        ),
        (
            "buildString shape",
            "var a = []; var l = 0; var c = 0; for (var i = 0; i < 3_000_000; i++) { a[l++] = i; if (l === 10000) { c++; a.length = l = 0; } } c",
        ),
        (
            "buildString full",
            "function buildString() { var lone = [0x2D, 0x58A, 0x5BE, 0x1400, 0x1806, 0x2053, 0x207B, 0x208B, 0x2212, 0x2E17, 0x2E1A, 0x2E40, 0x2E5D, 0x301C, 0x3030, 0x30A0, 0xFE58, 0xFE63, 0xFF0D, 0x10D6E, 0x10EAD]; var ranges = [[0xDC00, 0xDFFF], [0x0, 0x2C], [0x2E, 0x589], [0x58B, 0x5BD], [0x5BF, 0x13FF], [0x1401, 0x1805], [0x1807, 0x200F], [0x2016, 0x2052], [0x2054, 0x207A], [0x207C, 0x208A], [0x208C, 0x2211], [0x2213, 0x2E16], [0x2E18, 0x2E19], [0x2E1B, 0x2E39], [0x2E3C, 0x2E3F], [0x2E41, 0x2E5C], [0x2E5E, 0x301B], [0x301D, 0x302F], [0x3031, 0x309F], [0x30A1, 0xDBFF], [0xE000, 0xFE30], [0xFE33, 0xFE57], [0xFE59, 0xFE62], [0xFE64, 0xFF0C], [0xFF0E, 0x10D6D], [0x10D6F, 0x10EAC], [0x10EAE, 0x10FFFF]]; var CHUNK = 10000; var result = String.fromCodePoint.apply(null, lone); for (var i = 0; i < ranges.length; i++) { var start = ranges[i][0]; var end = ranges[i][1]; var codePoints = []; for (var length = 0, codePoint = start; codePoint <= end; codePoint++) { codePoints[length++] = codePoint; if (length === CHUNK) { result += String.fromCodePoint.apply(null, codePoints); codePoints.length = length = 0; } } result += String.fromCodePoint.apply(null, codePoints); } return result; } var s = buildString(); s.length",
        ),
    ];
    println!("slag {VERSION} micro-benchmarks");
    for (name, source) in benchmarks {
        let _ = context.eval(source);
        let start = Instant::now();
        let timed_ok = context.eval(source).is_ok();
        let elapsed = start.elapsed();
        println!("{name:18} {elapsed:?} ok={timed_ok}");
    }
    finish_gc_trace();
    Ok(())
}

/// Run the JIT-vs-interpreter comparison suite: each snippet is a certified
/// leaf callee whose body is inside the JIT's supported subset (the
/// counter-loop / arithmetic / member shapes the JIT lowers), so the JIT
/// column actually executes machine code. Each snippet runs in two fresh
/// contexts — one with the JIT hook installed, one without — each warmed by
/// one eval and timed on a second. The printed ratio is jit/interpreter
/// (below 1 means the JIT is faster; ~1 means the body did not JIT). Note
/// that re-evaluating the source re-parses the function into a fresh body,
/// so the JIT column's timed run includes one Cranelift compile (~1ms for
/// these tiny bodies) — the loop timings are therefore pessimistic. The
/// completion values are compared as a differential check that the machine
/// code agrees with the interpreter.
#[cfg(feature = "jit")]
fn run_jit_benchmarks(options: &Options) -> Result<(), u8> {
    // Timed samples are batched to this floor (bench_once's `batch_target`):
    // a sample shorter than the floor would be a single call, and the
    // allocation-heavy rows (string concat builds a 100k-node rope per call)
    // are bimodal at that scale — the mark-sweep collector's rare, large
    // pauses (safe-point gated) double an unlucky call, so min-of-3 single
    // calls swung the reported ratio run to run (measured 2026-09-09 on the
    // clean binary: string concat ratio 0.41-2.86 across suite runs, spread
    // ~2.5; every other row was stable at <=0.11). Batching ~25+ calls per
    // sample amortizes the row's own GC cadence into every sample: at a
    // 100ms floor the same row reads ~0.7-0.95 across runs (jit consistently
    // ahead, no parity/slower outliers), and the whole suite's worst spread
    // drops from ~2.5 to ~0.3. Rows whose single call already
    // clears the floor (reps = 1) are unchanged.
    const SAMPLE_FLOOR: std::time::Duration = std::time::Duration::from_millis(100);
    let benchmarks: &[(&str, &str)] = &[
        (
            "arithmetic",
            "function bench() { var n = 0; for (var i = 0; i < 1_000_000; i++) { n += i * 2; } return n; } bench();",
        ),
        (
            "bare loop",
            "function bench() { var n = 0; for (var i = 0; i < 1_000_000; i++) { n += 1; } return n; } bench();",
        ),
        (
            "property read",
            "function bench(o) { var n = 0; for (var i = 0; i < 1_000_000; i++) { n += o.a + o.b; } return n; } bench({ a: 1, b: 2 });",
        ),
        (
            "string concat",
            "function bench(x) { var s = x; for (var i = 0; i < 100_000; i++) { s += x; } return s.length; } bench('x');",
        ),
        (
            "function calls",
            "function bench(o, n) { var s = 0; for (var i = 0; i < n; i++) { s += o.f(i); } return s; }\n\
             bench({ f: function (x) { return x + 1; } }, 100_000);",
        ),
        (
            "builtin call",
            "function bench(n) { var s = 0; for (var i = 0; i < n; i++) { s += Math.abs(i - 50000); } return s; } bench(100_000);",
        ),
        (
            "non-leaf call",
            "function leaf(x) { return x + 1; }\n\
             function mid(x) { return leaf(x) + 1; }\n\
             function bench(n) { var s = 0; for (var i = 0; i < n; i++) { s += mid(i); } return s; }\n\
             bench(100_000);",
        ),
        (
            "global read",
            "var g = 1; function bench(n) { var s = 0; for (var i = 0; i < n; i++) { s += g; } return s; } bench(1_000_000);",
        ),
        (
            "compound assign",
            "function bench(o, n) { var s = 0; for (var i = 0; i < n; i++) { o.x += 1; s += o.x; } return s; }\n\
             bench({ x: 0 }, 100_000);",
        ),
        (
            "buildString shape",
            "function bench() { var a = []; var l = 0; var c = 0; for (var i = 0; i < 3_000_000; i++) { a[l++] = i; if (l === 10000) { c++; a.length = l = 0; } } return c; } bench();",
        ),
        (
            "buildString full",
            "function bench() { var lone = [0x2D, 0x58A, 0x5BE, 0x1400, 0x1806, 0x2053, 0x207B, 0x208B, 0x2212, 0x2E17, 0x2E1A, 0x2E40, 0x2E5D, 0x301C, 0x3030, 0x30A0, 0xFE58, 0xFE63, 0xFF0D, 0x10D6E, 0x10EAD]; var ranges = [[0xDC00, 0xDFFF], [0x0, 0x2C], [0x2E, 0x589], [0x58B, 0x5BD], [0x5BF, 0x13FF], [0x1401, 0x1805], [0x1807, 0x200F], [0x2016, 0x2052], [0x2054, 0x207A], [0x207C, 0x208A], [0x208C, 0x2211], [0x2213, 0x2E16], [0x2E18, 0x2E19], [0x2E1B, 0x2E39], [0x2E3C, 0x2E3F], [0x2E41, 0x2E5C], [0x2E5E, 0x301B], [0x301D, 0x302F], [0x3031, 0x309F], [0x30A1, 0xDBFF], [0xE000, 0xFE30], [0xFE33, 0xFE57], [0xFE59, 0xFE62], [0xFE64, 0xFF0C], [0xFF0E, 0x10D6D], [0x10D6F, 0x10EAC], [0x10EAE, 0x10FFFF]]; var CHUNK = 10000; var result = String.fromCodePoint.apply(null, lone); for (var i = 0; i < ranges.length; i++) { var start = ranges[i][0]; var end = ranges[i][1]; var codePoints = []; for (var length = 0, codePoint = start; codePoint <= end; codePoint++) { codePoints[length++] = codePoint; if (length === CHUNK) { result += String.fromCodePoint.apply(null, codePoints); codePoints.length = length = 0; } } result += String.fromCodePoint.apply(null, codePoints); } return result.length; } bench();",
        ),
        (
            "typed-array write",
            "function bench(ta) { for (var k = 0; k < ta.length; k++) { ta[k] = k & 255; } return ta.length; } bench(new Uint8Array(800000));",
        ),
        (
            "typed-array length",
            "function bench(ta) { var s = 0; for (var k = 0; k < ta.length; k++) { s += ta.length; } return s; } bench(new Uint8Array(800000));",
        ),
        (
            "typed-array read",
            "function bench(ta) { var s = 0; for (var k = 0; k < 2000000; k++) { s += ta[k & 65535]; } return s; } var ta = new Uint8Array(65536); ta.fill(7); bench(ta);",
        ),
        (
            "wide leaf call",
            "function bench(f) { var s = 0; for (var i = 0; i < 200000; i++) { s += f(i, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33); } return s; } bench(function (a, b, c, d, e, g, h, k, l, m, n, o, p, q, r, t, u, v, w, x, y, z, A, B, C, D, E, F, G, H, I, J, K) { return a + 1; });",
        ),
        (
            "apply leaf call",
            "function bench(f) { var s = 0; var arr = [1, 2, 3, 4, 5, 6, 7, 8, 9]; for (var i = 0; i < 200000; i++) { s += f.apply(null, arr); } return s; } bench(function (a, b, c, d, e, g, h, k, l) { return a + 1; });",
        ),
    ];
    println!("slag {VERSION} JIT vs interpreter micro-benchmarks");
    println!("(ratio < 1 means the JIT is faster; ~1 means the body did not JIT)");
    for (name, source) in benchmarks {
        let (interp, interp_result, _, _) = bench_once(source, false, Some(SAMPLE_FLOOR), options)?;
        let (jit, jit_result, _, _) = bench_once(source, true, Some(SAMPLE_FLOOR), options)?;
        let ratio = jit.as_secs_f64() / interp.as_secs_f64();
        let agrees = interp_result == jit_result;
        if agrees {
            println!("{name:18} interp {interp:12?}  jit {jit:12?}  ratio {ratio:5.2}  result-ok");
        } else {
            println!(
                "{name:18} interp {interp:12?}  jit {jit:12?}  ratio {ratio:5.2}  MISMATCH interp={interp_result:?} jit={jit_result:?}"
            );
        }
    }
    Ok(())
}

/// A per-row heap snapshot for `SLAG_HEAP_STATS`: the arena's committed bytes
/// (which never shrink — chunks are appended) against the live boxes' bytes
/// after a final collection. A large gap is arena retention of a transient
/// burst, not a leak.
#[cfg(feature = "jit")]
#[derive(Clone, Copy, Default)]
struct HeapSnapshot {
    arena_bytes: usize,
    live_bytes: usize,
    live_boxes: usize,
    chunks: usize,
    free_slots: usize,
    young: usize,
}

#[cfg(feature = "jit")]
fn heap_snapshot() -> HeapSnapshot {
    crux::heap::with_heap(|heap| HeapSnapshot {
        arena_bytes: heap.committed_bytes(),
        live_bytes: heap.allocated_bytes(),
        live_boxes: heap.live_count(),
        chunks: heap.chunk_count(),
        free_slots: heap.free_count(),
        young: heap.young_count(),
    })
}

/// Time every workload under `dir` in one mode. Each workload file defines
/// `function bench() {...}` and ends with `bench();` (the `--jit-bench` row
/// format); the steady-state protocol is `bench_once`'s (definition evaluated
/// once, warmed, min of timed calls). One `bench\t<mode>\t<relpath>\t<ms>\t
/// <result>` line per workload so a cross-engine runner can join the modes.
#[cfg(feature = "jit")]
fn run_corpus(dir: &std::path::Path, jit: bool, options: &Options) -> Result<(), u8> {
    // Timed samples should clear this floor on EVERY engine (a too-fast row
    // is quantization-dominated); bench_once batches calls to reach it and
    // reports the per-call min.
    const TIMING_FLOOR: std::time::Duration = std::time::Duration::from_millis(20);
    let mut files = Vec::new();
    collect_workloads(dir, &mut files)?;
    let mode = if !jit {
        "jitless"
    } else if std::env::var("SLAG_OPT").is_ok_and(|value| value == "0") {
        // `SLAG_OPT=0` runs every body on the per-step/register tier; label it
        // so a corpus runner can hold that column separately from the gated
        // default (which uses the register tier only for loop-free call bodies).
        "register"
    } else {
        "jit"
    };
    for path in &files {
        let source = std::fs::read_to_string(path).map_err(|e| {
            eprintln!("slag: {}: {e}", path.display());
            1
        })?;
        if source.trim().is_empty() {
            continue;
        }
        let name = path
            .strip_prefix(dir)
            .map(|rel| rel.display().to_string())
            .unwrap_or_else(|_| path.display().to_string())
            .replace('\\', "/");
        let (elapsed, result, steps_per_call, snapshot) =
            bench_once(&source, jit, Some(TIMING_FLOOR), options)?;
        let ms = elapsed.as_secs_f64() * 1000.0;
        match result {
            Some(value) => println!("bench\t{mode}\t{name}\t{ms}\t{value}"),
            None => println!("bench\t{mode}\t{name}\t{ms}\tNA"),
        }
        if let Some(h) = snapshot {
            println!(
                "heap\t{mode}\t{name}\tarena_mb={:.1}\tlive_mb={:.2}\tchunks={}\tfree={}\tlive_boxes={}\tyoung={}",
                h.arena_bytes as f64 / (1024.0 * 1024.0),
                h.live_bytes as f64 / (1024.0 * 1024.0),
                h.chunks,
                h.free_slots,
                h.live_boxes,
                h.young
            );
        }
        // The step census is its own line so the bench table's parser (which
        // keys on the `bench` tag) is unaffected. Off unless the crate was
        // built with `--features step-stats`.
        if runtime::step_stats::enabled() {
            println!("steps\t{mode}\t{name}\t{steps_per_call}");
        }
    }
    // Temporary helper instrument: one process runs exactly one mode over one
    // directory, so a one-workload directory attributes the histogram to that
    // row. Compiled bodies only run in `jit` mode; inert unless
    // `JIT_HELPER_STATS` was set when they were compiled.
    if jit {
        jit::dump_helper_counts();
    }
    // The closure-creation phase instrument (`SLAG_CLOSURE_PHASES`); inert
    // unless the variable is set.
    runtime::jit::dump_closure_phases();
    // The call-path lane census (`SLAG_CALL_CENSUS`); inert unless set.
    runtime::jit::dump_call_census();
    // The M1 member-probe census (`SLAG_MEMBER_STATS`): classifies why a
    // compiled member read/store missed to the helper; inert unless set.
    runtime::jit::dump_member_stats();
    // The C1 lane timer (`SLAG_LANE_STATS`): the certified-lane frame-build
    // cost per call, to size the call-lane rework; inert unless set.
    runtime::jit::dump_lane_stats();
    // The per-compiled-body self-time profile (`SLAG_BODY_STATS`); inert
    // unless set.
    runtime::jit::dump_body_stats();
    // The I5a call-site probe runs in the INTERPRETER (`--jitless`), so it dumps
    // in either mode; inert unless `SLAG_FEEDBACK` is set.
    jit::dump_feedback_summary();
    // The step census histogram, when the crate was built with
    // `--features step-stats` (one workload per process attributes it).
    runtime::step_stats::dump_buckets();
    // The per-variant axis: which arms a row actually executes, which is what a
    // structural split of the dispatch boundary is drawn from. Same feature
    // gate, inert otherwise.
    runtime::step_stats::dump_variants(40);
    // `--gc-trace`'s exit summary, aggregated over every row's collections (the
    // records are thread-global and accumulate across the suite).
    finish_gc_trace();
    Ok(())
}

/// Recursively collect `*.js` files under `dir`, sorted for a stable order.
#[cfg(feature = "jit")]
fn collect_workloads(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), u8> {
    collect_workloads_at(dir, out, 0)
}

/// Bounds the recursion so a pathological (or hostile) tree cannot exhaust the
/// stack. Real corpora nest a handful of levels.
#[cfg(feature = "jit")]
const MAX_WORKLOAD_DEPTH: usize = 32;

#[cfg(feature = "jit")]
fn collect_workloads_at(
    dir: &std::path::Path,
    out: &mut Vec<std::path::PathBuf>,
    depth: usize,
) -> Result<(), u8> {
    if depth > MAX_WORKLOAD_DEPTH {
        eprintln!(
            "slag: {}: corpus nesting deeper than {MAX_WORKLOAD_DEPTH}; skipped",
            dir.display()
        );
        return Ok(());
    }
    let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| {
            eprintln!("slag: {}: {e}", dir.display());
            1
        })?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| {
            eprintln!("slag: {}: {e}", dir.display());
            1
        })?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        // `symlink_metadata` does not follow the link: a symlinked directory
        // can point back at an ancestor and recurse forever, and a symlinked
        // file can escape the corpus root. Skip both.
        let file_type = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.file_type(),
            Err(e) => {
                eprintln!("slag: {}: {e}", path.display());
                continue;
            }
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_workloads_at(&path, out, depth + 1)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("js") {
            out.push(path);
        }
    }
    Ok(())
}

/// Time `source` at steady state: the snippet is `function bench(...) {...}
/// bench(ARGS);` — the definition is evaluated once (binding `bench` and the
/// ARGS to globals), the function is warmed with a few calls (paying any
/// Cranelift compile), then timed calls report the per-call mean. This
/// replaces the old single-timed-eval methodology, whose fresh parse per
/// eval re-created the function bodies and paid a fresh ~1ms Cranelift
/// compile inside the timed window — inflating the JIT column on rows with
/// small steady-state times (measured 2026-09-02: ~19ns/call harness vs
/// ~7ns/call steady on the call rows). The binding evaluates the ARGS
/// exactly once, so function-literal arguments stay the SAME object across
/// the timed calls (their bodies stay compiled and the per-site leaf cache
/// stays warm).
///
/// `batch_target`: when Some, a single call may be far below the timing
/// floor (corpus workloads that are tiny under a fast engine), so the
/// timed samples run BATCHES of calls sized so one sample is >= the
/// target, and the returned duration is the min PER-CALL time (batch /
/// reps). `--jit-bench` passes None (reps = 1, unchanged); the corpus
/// runner passes a floor so no row is quantization-dominated on any
/// engine. Returns the per-call min and the completion value's number
/// (the suite's snippets all complete with a Number).
#[cfg(feature = "jit")]
fn bench_once(
    source: &str,
    jit: bool,
    batch_target: Option<std::time::Duration>,
    options: &Options,
) -> Result<(std::time::Duration, Option<f64>, f64, Option<HeapSnapshot>), u8> {
    const WARMUP: u32 = 2;
    const TIMED: u32 = 3;
    // A batch-size cap so a pathological (closed-form-folded) workload
    // cannot blow up the run.
    const MAX_REPS: u64 = 1 << 20;
    // The arg split below assumes the source ends `);` — trim trailing
    // whitespace so corpus files (which end with a newline after `bench();`)
    // split the same way as the in-table rows.
    let source = source.trim_end();
    let mut context = Context::new().map_err(report)?;
    // These are per-agent settings, and every row gets a fresh Context, so they
    // have to be applied here rather than once by the caller. They used to be
    // ignored entirely on this path: `--gc-trace`, `--gc-stress`, `--gc-verify`
    // and `--nursery-*` were accepted and then never reached the row, which made
    // a corpus-mode GC measurement compare a configuration against itself (see
    // `.notes/perf.md` §2026-11-17).
    context.set_gc_stress(options.gc_stress);
    context.set_gc_verify(options.gc_verify || options.gc_stress);
    apply_nursery_options(&mut context, options);
    // A corpus directory may exercise the host surface (`rl.*`): install it
    // when the build has it, so those workloads are timed on the same protocol
    // as everything else. Installing binds raylib's window thread and is safe
    // without a window (a real one is opened by `rl.initWindow`). Corpus files
    // are trusted benchmarks, but they get embedded assets only: the corpus
    // runner has no host-granted asset root.
    #[cfg(feature = "raylib")]
    context
        .install_raylib_with_access(runtime::raylib::AssetAccess::EmbeddedOnly)
        .map_err(report)?;
    // The crux heap is thread-global and shared across the suite's rows, so
    // the previous row's garbage would otherwise carry into this one's first
    // collections (allocation-heavy rows are sensitive to where the first
    // big mark-sweep lands). Collect before warming so every row starts from
    // a bounded heap.
    context.agent().collect_garbage();
    if jit {
        jit::install(context.agent_mut()).map_err(report)?;
    }
    // `function bench(...) {...} bench(ARGS);` — split at the LAST `bench(`
    // (the invocation; the declaration's `bench(` comes first).
    let call_at = source.rfind("bench(").ok_or_else(|| {
        eprintln!("--jit-bench: no bench(...) invocation in: {source}");
        1
    })?;
    let def = &source[..call_at];
    let args_src = &source[call_at + "bench(".len()..source.len() - 2];
    context.eval(def).map_err(report)?;
    context
        .eval(&format!(
            "globalThis.__bench = bench; globalThis.__args = [{args_src}];"
        ))
        .map_err(report)?;
    let global = context.global().map_err(report)?;
    let bench_fn = global.get("__bench").map_err(report)?;
    let args_obj = global
        .get("__args")
        .map_err(report)?
        .as_object()
        .ok_or_else(|| {
            eprintln!("--jit-bench: the bound arguments are not an object");
            1
        })?;
    let argc = args_obj
        .get("length")
        .map_err(report)?
        .as_number()
        .ok_or_else(|| {
            eprintln!("--jit-bench: the bound arguments' length is not a number");
            1
        })? as usize;
    let mut args = Vec::with_capacity(argc);
    for i in 0..argc {
        args.push(args_obj.get(&i.to_string()).map_err(report)?);
    }
    let this = JsValue::undefined();
    // Warm-up calls: the first pays any Cranelift compile of the fresh
    // bodies (the compile is deliberately excluded from the timed window).
    for _ in 0..WARMUP {
        context.call(&bench_fn, &this, &args).map_err(report)?;
    }
    // The differential value: a call after the identical WARMUP prefix.
    // The timed samples below may run a different number of calls per
    // column once batching sizes `reps` from each column's probe, which
    // would leave a STATEFUL bench (compound assign mutates its argument
    // object) at a different state per column — the value must come from
    // the common prefix so the suite's interp-vs-jit result check stays
    // meaningful. (The corpus workloads are stateless, so this is their
    // normal single-call value too.)
    let value = context.call(&bench_fn, &this, &args).map_err(report)?;
    // Batch sizing: probe one call and, when it is below the target floor,
    // time batches of `reps` calls instead so each sample clears the floor
    // (a warm batch also absorbs any steady-state transition).
    let mut reps: u64 = 1;
    let mut calls: u64 = u64::from(WARMUP) + 1; // warm-up + the differential call
    if let Some(target) = batch_target {
        let probe = Instant::now();
        context.call(&bench_fn, &this, &args).map_err(report)?;
        calls += 1;
        let single = probe.elapsed().as_nanos().max(1);
        if single < target.as_nanos() {
            reps = ((target.as_nanos() / single).clamp(1, MAX_REPS as u128)) as u64;
        }
        if reps > 1 {
            for _ in 0..reps {
                context.call(&bench_fn, &this, &args).map_err(report)?;
            }
            calls += reps;
        }
    }
    // Timed samples: the MIN per-call time (the mean is skewed by the GC
    // pressure the previous timed calls' garbage creates on allocation-heavy
    // rows like the rope builds).
    let mut best = f64::INFINITY;
    let steps_before = runtime::step_stats::steps();
    for _ in 0..TIMED {
        let start = Instant::now();
        for _ in 0..reps {
            context.call(&bench_fn, &this, &args).map_err(report)?;
        }
        let per_call = start.elapsed().as_secs_f64() / reps as f64;
        if per_call < best {
            best = per_call;
        }
    }
    calls += u64::from(TIMED) * reps;
    // Steps per call over the SAME window as the timed samples, so a caller
    // that reports a row's time also reports the step count that time covers.
    let steps_per_call = if runtime::step_stats::enabled() {
        (runtime::step_stats::steps() - steps_before) as f64 / (TIMED as u64 * reps) as f64
    } else {
        0.0
    };
    // `SLAG_HEAP_STATS`: per-row arena-vs-live after a collection. The arena is
    // append-only (chunks are never freed), so `arena_bytes` is its high-water
    // mark; comparing it to a post-collect `live_bytes` tells arena retention of
    // a transient burst apart from a leak. Off by default (no extra collect).
    let snapshot = if std::env::var_os("SLAG_HEAP_STATS").is_some() {
        context.agent().collect_garbage();
        Some(heap_snapshot())
    } else {
        None
    };
    // S0: the compiled-body coverage snapshot, taken before the per-row
    // context (and its cache) drops. A no-op unless `SLAG_JIT_COVERAGE` is set.
    if std::env::var_os("SLAG_JIT_COVERAGE").is_some() {
        jit::dump_coverage(context.agent());
        // The exact number of `bench()` calls this process made (warm-up,
        // differential, batch probe, and timed); the helper histogram is
        // process-wide, so `helpers / calls` is the row's per-iteration
        // traffic.
        println!("bench-calls\t{calls}");
    }
    Ok((
        std::time::Duration::from_secs_f64(best),
        value.as_number(),
        steps_per_call,
        snapshot,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_flags() {
        assert_eq!(parse(&["--version".into()]), Command::Version);
        assert_eq!(parse(&["-V".into()]), Command::Version);
    }

    #[test]
    fn parses_script_path() {
        assert_eq!(
            parse(&["main.js".into()]),
            Command::Run {
                file: "main.js".into(),
                args: vec![],
                options: Options::default(),
            }
        );
    }

    #[test]
    fn allow_fs_flags_are_recognized() {
        assert_eq!(
            parse(&["--allow-fs".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    allow_fs: Some(None),
                    ..Options::default()
                },
            }
        );
        assert_eq!(
            parse(&["--allow-fs=public".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    allow_fs: Some(Some(std::path::PathBuf::from("public"))),
                    ..Options::default()
                },
            }
        );
    }

    #[test]
    fn no_args_starts_the_repl() {
        assert_eq!(parse(&[]), Command::Repl(Options::default()));
    }

    #[test]
    fn test262_object_flag_is_recognized() {
        assert_eq!(
            parse(&["--test262-object".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    test262_object: true,
                    ..Options::default()
                },
            }
        );
    }

    #[test]
    fn test262_agent_flag_is_recognized() {
        assert_eq!(
            parse(&["--test262-agent".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    test262_agent: true,
                    ..Options::default()
                },
            }
        );
    }

    #[test]
    fn can_block_flag_is_recognized() {
        assert_eq!(
            parse(&["--can-block".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    can_block: true,
                    ..Options::default()
                },
            }
        );
    }

    #[test]
    fn drain_jobs_flag_is_recognized() {
        assert_eq!(
            parse(&["--drain-jobs".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options: Options {
                    drain_jobs: true,
                    ..Options::default()
                },
            }
        );
    }

    #[test]
    fn module_flag_is_recognized() {
        for flag in ["--module", "-m"] {
            assert_eq!(
                parse(&[flag.into(), "a.js".into()]),
                Command::Run {
                    file: "a.js".into(),
                    args: vec![],
                    options: Options {
                        module: true,
                        ..Options::default()
                    },
                }
            );
        }
    }

    #[test]
    fn extra_args_become_script_arguments() {
        assert_eq!(
            parse(&["a.js".into(), "b.js".into(), "c".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec!["b.js".into(), "c".into()],
                options: Options::default(),
            }
        );
    }

    #[test]
    fn dump_flags_are_recognized() {
        let options = Options {
            dump_ast: true,
            dump_tokens: true,
            ..Options::default()
        };
        assert_eq!(
            parse(&["--dump-ast".into(), "--dump-tokens".into(), "a.js".into()]),
            Command::Run {
                file: "a.js".into(),
                args: vec![],
                options,
            }
        );
    }

    #[cfg(feature = "jit")]
    #[test]
    fn jit_flags_are_recognized() {
        let options = Options {
            jitless: true,
            ..Options::default()
        };
        assert_eq!(parse(&["--jitless".into()]), Command::Repl(options.clone()));
        let options = Options {
            jit_bench: true,
            ..Options::default()
        };
        assert_eq!(parse(&["--jit-bench".into()]), Command::Repl(options));
    }

    #[cfg(feature = "jit")]
    #[test]
    fn corpus_flag_takes_a_directory() {
        let options = Options {
            corpus: Some("tools/corpus/workloads".into()),
            ..Options::default()
        };
        assert_eq!(
            parse(&["--corpus".into(), "tools/corpus/workloads".into()]),
            Command::Repl(options)
        );
    }

    #[cfg(not(feature = "jit"))]
    #[test]
    fn jit_flags_are_rejected_without_the_feature() {
        // Without the JIT feature there is no JIT to disable or compare, so
        // the flags do not exist (they fall through to the unknown-flag path).
        assert_eq!(parse(&["--jitless".into()]), Command::Help);
        assert_eq!(parse(&["--jit-bench".into()]), Command::Help);
    }

    #[test]
    fn jsx_flag_is_recognized() {
        let options = Options {
            jsx: true,
            ..Options::default()
        };
        assert_eq!(
            parse(&["--jsx".into(), "file.jsx".into()]),
            Command::Run {
                file: "file.jsx".into(),
                args: vec![],
                options,
            }
        );
    }

    #[test]
    fn jsx_factory_flags_are_recognized_and_validated() {
        let options = Options {
            jsx: true,
            jsx_factory: Some("React.createElement".into()),
            ..Options::default()
        };
        assert_eq!(
            parse(&[
                "--jsx-factory".into(),
                "React.createElement".into(),
                "file.jsx".into(),
            ]),
            Command::Run {
                file: "file.jsx".into(),
                args: vec![],
                options,
            }
        );
        let options = Options {
            jsx: true,
            jsx_factory: Some("React.createElement".into()),
            jsx_fragment: Some("React.Fragment".into()),
            ..Options::default()
        };
        assert_eq!(
            parse(&[
                "--jsx-factory".into(),
                "React.createElement".into(),
                "--jsx-fragment".into(),
                "React.Fragment".into(),
            ]),
            Command::Repl(options)
        );
        assert_eq!(
            parse(&["--jsx-fragment".into(), "React.Fragment".into()]),
            Command::Help
        );
        assert_eq!(
            parse(&["--jsx-factory".into(), "React..createElement".into()]),
            Command::Help
        );
        assert_eq!(parse(&["--jsx-factory".into()]), Command::Help);
        assert_eq!(parse(&["--jsx-fragment".into()]), Command::Help);
    }

    #[test]
    fn runs_a_script_and_a_jsx_module_with_a_custom_factory() {
        let script =
            std::env::temp_dir().join(format!("slag_cli_jsx_factory_{}.js", std::process::id()));
        std::fs::write(
            &script,
            "globalThis.React = { \
               createElement: function (tag, props) { \
                 var children = Array.prototype.slice.call(arguments, 2); \
                 return { tag: tag, props: props || {}, children: children }; \
               }, \
               Fragment: 'React.Fragment', \
             }; \
             const v = <div id=\"x\"><span/></div>; \
             if (v.tag !== 'div' || v.props.id !== 'x' || v.children[0].tag !== 'span') \
               throw new Error('bad jsx');",
        )
        .unwrap();
        let options = Options {
            jsx: true,
            jsx_factory: Some("React.createElement".into()),
            jsx_fragment: Some("React.Fragment".into()),
            ..Options::default()
        };
        let script_result = run_file(script.to_str().unwrap(), &[], &options);
        std::fs::remove_file(&script).ok();
        assert_eq!(script_result, Ok(()));

        let dir = std::env::temp_dir().join(format!("slag_cli_jsx_module_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("main.jsx");
        std::fs::write(
            &entry,
            "globalThis.React = { \
               createElement: function (tag, props) { \
                 var children = Array.prototype.slice.call(arguments, 2); \
                 return { tag: tag, props: props || {}, children: children }; \
               }, \
               Fragment: 'React.Fragment', \
             }; \
             const tree = <section><span/></section>; \
             if (tree.tag !== 'section' || tree.children[0].tag !== 'span') \
               throw new Error('bad jsx module');",
        )
        .unwrap();
        let module_result = run_file(entry.to_str().unwrap(), &[], &options);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(module_result, Ok(()));
    }

    #[test]
    fn jsx_alone_still_installs_and_uses_rlx() {
        let path = std::env::temp_dir().join(format!("slag_cli_jsx_rlx_{}.js", std::process::id()));
        std::fs::write(
            &path,
            "const ops = rlx.render(<label>hi</label>); \
             if (ops[0].text !== 'hi') throw new Error('bad rlx');",
        )
        .unwrap();
        let result = run_file(
            path.to_str().unwrap(),
            &[],
            &Options {
                jsx: true,
                ..Options::default()
            },
        );
        std::fs::remove_file(&path).ok();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn unknown_flags_report_help() {
        assert_eq!(parse(&["--bogus".into()]), Command::Help);
    }

    #[test]
    fn harmony_flags_are_accepted_noops() {
        assert_eq!(
            parse(&["--harmony-something".into()]),
            Command::Repl(Options::default())
        );
    }

    #[test]
    fn gc_stress_flag_is_an_accepted_noop() {
        // The flag parses and sets the knob; GC-1 slice 3 made the stress
        // mode live (collect at every safe point).
        assert_eq!(
            parse(&["--gc-stress".into()]),
            Command::Repl(Options {
                gc_stress: true,
                ..Options::default()
            })
        );
    }

    #[test]
    fn runs_a_simple_script_file() {
        let path = std::env::temp_dir().join(format!("slag_cli_test_{}.js", std::process::id()));
        std::fs::write(&path, "42;").unwrap();
        let result = run_file(path.to_str().unwrap(), &[], &Options::default());
        std::fs::remove_file(&path).ok();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn test262_object_flag_installs_the_host_object() {
        let path = std::env::temp_dir().join(format!("slag_cli_test262_{}.js", std::process::id()));
        std::fs::write(
            &path,
            "if (typeof $262.evalScript !== 'function') throw new Error('missing evalScript'); \
             var buffer = new ArrayBuffer(1); \
             $262.detachArrayBuffer(buffer); \
             if (!buffer.detached) throw new Error('buffer not detached');",
        )
        .unwrap();
        let options = Options {
            test262_object: true,
            ..Options::default()
        };
        let result = run_file(path.to_str().unwrap(), &[], &options);
        std::fs::remove_file(&path).ok();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn test262_agent_flag_installs_the_worker_api() {
        let path =
            std::env::temp_dir().join(format!("slag_cli_test262_agent_{}.js", std::process::id()));
        std::fs::write(
            &path,
            "if (typeof $262.agent !== 'object') throw new Error('missing $262.agent');\n\
             $262.agent.start(\"$262.agent.report('worker-ok'); $262.agent.leaving();\");\n\
             var report = null;\n\
             for (var i = 0; i < 200 && report === null; i++) {\n\
               report = $262.agent.getReport();\n\
               if (report === null) $262.agent.sleep(5);\n\
             }\n\
             if (report !== 'worker-ok') throw new Error('bad report: ' + report);\n",
        )
        .unwrap();
        let options = Options {
            test262_agent: true,
            ..Options::default()
        };
        let result = run_file(path.to_str().unwrap(), &[], &options);
        std::fs::remove_file(&path).ok();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn runs_a_module_file_from_the_extension_and_the_flag() {
        let dir = std::env::temp_dir().join(format!("slag_cli_module_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dep.js"), "export const value = 42;\n").unwrap();
        let body = "import { value } from './dep.js';\n\
                    if (value !== 42) throw new Error('bad value');\n";
        let with_extension = dir.join("main.mjs");
        std::fs::write(&with_extension, body).unwrap();
        let extension_result = run_file(with_extension.to_str().unwrap(), &[], &Options::default());
        let with_flag = dir.join("main.js");
        std::fs::write(&with_flag, body).unwrap();
        let flag_result = run_file(
            with_flag.to_str().unwrap(),
            &[],
            &Options {
                module: true,
                ..Options::default()
            },
        );
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(extension_result, Ok(()));
        assert_eq!(flag_result, Ok(()));
    }

    #[test]
    fn render_error_prints_a_thrown_value_like_node() {
        let mut context = Context::new().unwrap();
        // A thrown Error renders its stack; an engine error with no thrown
        // value keeps its kind and message.
        let thrown = context.eval("throw new Error('boom')").unwrap_err();
        assert!(render_error(&mut context, &thrown).starts_with("Error: boom"));
        let engine = context.eval("null.x").unwrap_err();
        assert!(render_error(&mut context, &engine).starts_with("TypeError:"));
    }

    #[test]
    fn compiled_stores_into_a_promoted_container_record_the_barrier() {
        // A2: the JIT's inline stores must not create an old->young edge
        // without the write barrier. `--gc-stress` runs the collector after
        // every allocation AND (since A2) the barrier verifier with it, so a
        // compiled loop that keeps storing fresh values into a container the
        // collector has already promoted panics here if the machine code
        // skipped the barrier.
        let mut context = Context::new().unwrap();
        jit::install(context.agent_mut()).unwrap();
        // No `--gc-stress` here: the barrier verifier is on by default in a
        // debug build, and the loop allocates enough (a fresh string per
        // append) that the runtime's own allocation-budget safe point
        // collects mid-loop — which is what promotes the array while the
        // compiled append keeps storing young strings into it.
        //
        // `emit_dense_array_append_inline`: `a[a.length] = ...` into an array
        // promoted mid-loop. The stored value is a fresh string, so the store
        // is an old->young edge once the collector has promoted the array.
        context
            .eval(
                "var a = []; \
                 function cycle(n) { \
                   for (var k = 0; k < n; k++) { \
                     if (a.length === 5000) { a.length = 0; } \
                     a[a.length] = '' + k; \
                   } \
                 } \
                 cycle(200000); if (a.length > 5000) { throw new Error('len ' + a.length); }",
            )
            .unwrap();
        // `emit_deferred_hole_fill`: a constructor's pre-sized `this` filling
        // its map-described fields, alongside allocations that promote it.
        context
            .eval(
                "function C(x) { this.x = x; } var n = 0; \
                 for (var i = 0; i < 400; i++) { var o = new C({ tag: i }); if (o.x.tag === i) { n++; } } \
                 if (n !== 400) { throw new Error('n ' + n); }",
            )
            .unwrap();
    }

    #[test]
    fn a_declarative_cell_store_records_the_barrier() {
        // A global `let` written from a certified body's `StoreIdent` takes
        // the global value cell's cached binding index
        // (`try_declarative_cell_store`). The binding lives in the global
        // environment record, which the first minor promotes, so a later write
        // of a fresh string is an old->young edge whose only reachable path is
        // that record — a rope, not a global-object property.
        let mut context = Context::new().unwrap();
        jit::install(context.agent_mut()).unwrap();
        context.set_nursery_stress(true);
        context
            .eval(
                "let consoleInput = ''; \
                 function tick(n) { \
                   for (let i = 0; i < n; i++) { consoleInput = consoleInput + 'x'; } \
                 } \
                 tick(5000); \
                 if (consoleInput.length !== 5000) { throw new Error('len ' + consoleInput.length); }",
            )
            .unwrap();
    }

    #[test]
    fn a_compiled_global_cell_store_records_the_barrier() {
        // `StoreGlobal`'s compiled fast path writes the global object's
        // property slot in place (`set_global_slot`). A top-level `var` is an
        // own data property of the global object, which is old after the first
        // minor, so storing a fresh object through it is an old->young edge.
        let mut context = Context::new().unwrap();
        jit::install(context.agent_mut()).unwrap();
        context.set_nursery_stress(true);
        context
            .eval(
                "var g = null; \
                 for (var i = 0; i < 2000; i++) { g = { i: i }; } \
                 if (g.i !== 1999) { throw new Error('i ' + g.i); }",
            )
            .unwrap();
    }

    #[test]
    fn missing_script_file_reports_an_error() {
        let result = run_file("definitely-not-a-real-file.js", &[], &Options::default());
        assert_eq!(result, Err(1));
    }

    #[test]
    fn dumps_tokens_and_ast() {
        assert_eq!(dump_tokens("let x = 1;"), Ok(()));
        assert_eq!(dump_ast("let x = 1;", None), Ok(()));
    }

    #[test]
    fn input_completeness_detection() {
        assert!(input_complete("1 + 2"));
        assert!(input_complete("'it\\'s ok'"));
        assert!(!input_complete("function f() {"));
        assert!(!input_complete("const s = 'unterminated"));
        assert!(!input_complete("/* dangling"));
        assert!(input_complete("/* closed */ 1"));
        assert!(input_complete("`template`"));
        assert!(!input_complete("`template"));
    }
}
