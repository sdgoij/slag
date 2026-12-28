# Configurable JSX factory: design proposal

- Date: 2026-12-28
- Status: Proposal (no decision taken; changes no code)
- Scope: make the JSX extension's factory and fragment lowering configurable,
  enable JSX for ES modules, and carry the configuration through the runtime,
  CLI, embedding API and snapshots
- Related: `crates/parser/src/jsx.rs`, `crates/parser/src/lib.rs`,
  `crates/runtime/src/embed.rs`, `crates/runtime/src/script.rs`,
  `crates/runtime/src/module.rs`, `crates/runtime/src/snapshot.rs`,
  `crates/cli/src/main.rs`, `crates/cli/src/module_loader.rs`

## Summary

Slag's JSX parser is an opt-in parser extension, but its lowering is hardcoded:
every element becomes `rlx.h(type, props, ...children)` and every fragment
becomes an array literal. It is reachable only from
`parse_script_jsx`/`Context::eval_jsx`/`slag --jsx`; ESM modules cannot use
JSX at all.

The proposal replaces the `jsx: bool` parser switch with a `JsxConfig` value:

- **Classic factory mode**: a validated dotted callee path
  (for example `React.createElement` or `h`) and an explicit fragment strategy
  (an element path such as `React.Fragment`, the legacy array form, or
  "fragments unsupported").
- **Module-level JSX**: `parse_module_with_jsx` and the module pipeline accept
  the same config, so `.jsx`/JSX ESM modules can be compiled and snapshotted.
- **Path-consistent configuration**: the parser, runtime (`ScriptRecord`,
  module records), CLI flags, embedding API and snapshot records all carry the
  same value. The legacy `rlx.h` behavior remains the default for the existing
  `--jsx`, `eval_jsx` and `parse_script_jsx` entry points.
- **Automatic runtime**: reserved for a follow-up phase (it needs synthetic
  module imports and key/spread handling); the config type is shaped so it can
  be added without a second redesign.

The change is additive: JSX stays off by default, spec parsing and test262
behavior are untouched, and no existing public function changes behavior.

## Current implementation

- `Parser` has `pub(crate) jsx: bool`
  (`crates/parser/src/parser.rs:99`). `parse_script_jsx`
  (`crates/parser/src/lib.rs:60`) enables it; `parse_module`
  (`crates/parser/src/lib.rs:159`) never does; `parse_script_in_module` also
  ignores it.
- `parse_element` in `crates/parser/src/jsx.rs` always builds the callee
  `rlx.h` (ident `rlx` + member `h`, around lines 88-92) and passes
  `(tag, props, ...children)` as call arguments.
- Fragments (`<></>`) become a plain array literal via `fragment_expr`
  (`crates/parser/src/jsx.rs:340`), which only makes sense for a factory that
  flattens array children (`rlx.h`/`render`).
- Tag resolution (`element_tag`, `crates/parser/src/jsx.rs:420`) already
  matches classic JSX: single capitalized identifiers and dotted paths become
  references; lowercase, dashed and namespaced names become string literals.
- Attributes already support string literals, `{expression}`, bare-boolean
  attributes and `{...spread}` in source order
  (`parse_attributes`, `crates/parser/src/jsx.rs:175`), and text children use
  Babel's whitespace cleaning (`clean_text`, around line 360).
- JSX recursion (`parse_element`/`parse_children`) does not call
  `enter_nesting`, so deeply nested JSX elements are not covered by the parser's
  stack guard. This should be fixed in the same change.

Runtime/CLI touchpoints today:

- `ScriptRecord` stores `jsx: bool` (`crates/runtime/src/script.rs:44`); the
  compiled-body cache key includes that bool (`crates/runtime/src/eval.rs:50`,
  and the related tuple around line 405). `Agent::run_script_jsx` and
  `script::parse_script_jsx` call the parser entry directly.
- `Context::eval_jsx` (`crates/runtime/src/embed.rs:2039`) is documented as
  `rlx.h` lowering. `Context::compile_module` (`embed.rs:2325`) and
  `Context::add_module_source` (`embed.rs:2349`) have no JSX configuration;
  host-registered module sources are parsed later with
  `module::parse_module` (`crates/runtime/src/module.rs:312`) through
  `parse_module_of_kind` (`module.rs:331`), whose JS branch calls
  `parser::parse_module` (`module.rs:394`).
- `ModuleSourceKind` (`embed.rs:4407`), `ModuleKind` (`module.rs:674`) and
  import attributes describe how a module is evaluated (JS/JSON/text/bytes),
  not whether it contains JSX. JSX should be a parse mode layered on a `Js`
  module, not a fifth `ModuleKind`.
- The snapshot `Record::Module` carries `name`, `source`, `synthetic`, `kind`,
  `status`, `environment`, `error` (`crates/runtime/src/snapshot.rs:3527`
  write, `:4533` read). Restore recompiles the module from its source with
  `parse_module_of_kind` (`snapshot.rs` around `:5515`). A JSX module restored
  without its config would be parsed as plain JS and fail on `<`, so the config
  must travel in the record (and `FORMAT_VERSION`, currently 2 at
  `snapshot.rs:207`, must move if the record shape changes).
- CLI: `Options.jsx` (`crates/cli/src/main.rs:60`) is set by `--jsx`
  (`main.rs:126`), installs the `rlx` global (`main.rs:450-453`), and selects
  `eval_jsx` for scripts and the REPL (`main.rs:512`, `:665`). Module mode
  ignores `--jsx`. `module_loader::is_module_path` (`crates/cli/src/module_loader.rs:33`)
  recognises only `.mjs`; the loader's two static-import scans parse with
  `parser::parse_module` (`module_loader.rs:231`, `:352`) and would need to see
  JSX imports too.

## Goals

1. A caller can select a classic JSX factory and fragment expression without
   source-level pragmas or a hardcoded `rlx.h` dependency.
2. JSX works in ESM modules, not only classic scripts, with the same lowering.
3. The parser stays strict by default: JSX is opt-in and spec parsing is
   unchanged.
4. The configuration is part of the runtime's identity for compiled scripts,
   module parse cache and snapshots, so the same source under two configs cannot
   collide.
5. Existing `--jsx`, `parse_script_jsx`, `eval_jsx` and `rlx` behavior is
   preserved byte-for-byte in generated code.
6. JSX nesting is covered by the same native-stack guard as the rest of the
   parser.

## Non-goals

- Resolving or bundling `react`/`react/jsx-runtime` packages (the host or the
  app's bundler still supplies module resolution).
- TypeScript/TSX parsing.
- Full Babel parity for every JSX corner case in this change. Known gaps to
  decide separately: HTML entity decoding in JSX text/string attributes,
  comment-only expression containers (`{/* … */}`), and details of the
  automatic/dev runtime.
- Changing `rlx` itself or its runtime; `rlx` remains a consumer of the legacy
  configuration.

## Design

### 1. `JsxConfig` (parser crate)

Add a value type in `crates/parser/src/jsx.rs`, re-exported from the parser
crate and (for embedders) from the runtime/slag facade:

```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JsxConfig {
    transform: JsxTransform,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsxTransform {
    Classic {
        factory: JsxPath,
        fragment: JsxFragment,
    },
    // Phase 2 (see below):
    // Automatic { import_source: String, dev: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JsxPath {
    segments: Vec<String>, // validated dotted identifier path
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsxFragment {
    /// Legacy rlx behavior: a fragment becomes an array literal.
    Array,
    /// A fragment becomes `factory(fragment_path, {}, ...children)`.
    Element(JsxPath),
    /// Using a fragment literal is an error naming the missing setting.
    Unsupported,
}
```

Constructors and validation:

- `JsxConfig::rlx()` returns the legacy configuration:
  `Classic { factory: rlx.h, fragment: Array }`.
- `JsxConfig::classic(factory: &str, fragment: &str)` parses and validates both
  dotted paths and sets `fragment: Element(...)`.
- `JsxConfig::classic_without_fragments(factory: &str)` sets
  `fragment: Unsupported`; a `<>…</>` in the source reports a clear syntax
  error ("JSX fragment used without a configured fragment expression").
- `JsxConfig::automatic(import_source: &str, dev: bool)` is the reserved phase-2
  constructor.
- Path validation accepts dotted JavaScript identifiers (`React.createElement`,
  `globalThis.React.createElement`, `h`, `rlx.h`) and rejects empty segments,
  non-identifier characters, call expressions, commas and whitespace. The parser
  already interns identifiers through `crux::intern_utf8`; store validated
  strings in the config and intern when building the AST (or intern at parse
  entry once for the whole parse).
- A config constructor returns a dedicated error (or a `SyntaxError`/`TypeError`
  `JsError`) that names the invalid path; it is a configuration error, not a
  source-positioned parse error.

`Parser` changes from `jsx: bool` to `jsx: Option<JsxConfig>` (or keeps the
config by reference); `expr.rs` and `jsx.rs` check "is JSX enabled" and read the
active config. The field is internal; no public `Parser` API changes are needed
beyond the new parse entry points.

### 2. Parser entry points

Add, keeping the existing ones as thin wrappers:

```rust
pub fn parse_script_jsx(source: &str) -> Result<Program, JsError>; // existing; = with_jsx(rlx())
pub fn parse_script_with_jsx(source: &str, config: &JsxConfig) -> Result<Program, JsError>;
pub fn parse_module_with_jsx(source: &str, config: &JsxConfig) -> Result<Module, JsError>;
```

Internally factor `parse_script_units` and `parse_module` to accept
`Option<&JsxConfig>`, with `parse_script`, `parse_script_in_module` and
`parse_module` passing `None`. UTF-16/eval entry points (`parse_script_utf16*`)
keep JSX off; if eval-time JSX is wanted later it can take the same config
without changing the design.

`parse_module_with_jsx` parses the module item list with the config enabled and
then runs the existing module early errors on the desugared AST. For classic
mode, the desugared AST contains no synthetic imports, so module records and
import scanning work unchanged.

### 3. Classic lowering details

`parse_element` becomes a function of the config:

- **Callee**: build the call callee from the configured `JsxPath`. For
  `rlx.h` this produces exactly the current AST (identifier `rlx`, member `h`).
  For `React.createElement` it produces identifier `React`, member
  `createElement`.
- **Arguments**: unchanged order `(tag, props, ...children)`. Props are always
  the object literal built from attributes (spreads preserved in source order).
  Keeping `{}` for an attribute-less element preserves rlx compatibility and is
  accepted by `React.createElement` (which treats `null` and `{}` alike).
- **Tag**: unchanged `element_tag` rules, which already match classic JSX:
  capitalized single identifiers and dotted paths are references; dashed,
  namespaced and lowercase names are string literals.
- **Fragment** (`JsxFragment`):
  - `Array`: current `fragment_expr`, an array of children (legacy rlx).
  - `Element(path)`: a call to the configured factory with the fragment path as
    the tag, an empty props object and the children as separate arguments:
    `React.createElement(React.Fragment, {}, ...children)`. Nested fragments go
    through the same rule.
  - `Unsupported`: return a syntax error at the fragment's span naming the
    configuration gap.
- **Nesting guard**: wrap `parse_element` (and thus the recursion through
  `parse_children` for nested elements/fragments) in
  `parser.enter_nesting()?` / `parser.leave_nesting()`, ensuring the leave runs
  on every return. This closes the existing stack overflow gap for deeply nested
  JSX and gives the same "Source is nested too deeply" behavior as other
  recursive constructs (see the separate parser-headroom issue for why the
  underlying message can be improved).
- **Text/attributes**: unchanged in this phase. HTML entity decoding and
  comment-only containers are intentionally out of scope; note whether a config
  flag is needed before changing legacy rlx output.

No `Element`/`Stmt` AST node is added: the desugaring stays an ordinary call
expression with the element's span, so the evaluator, JIT, JSON, snapshots and
tests need no new IR.

### 4. Automatic runtime (phase 2)

React 17+ and modern tooling normally use the automatic JSX runtime:

```js
import { jsx as _jsx, jsxs as _jsxs, Fragment as _Fragment } from "react/jsx-runtime";
_jsx("div", { id: "x", children: "hi" });
_jsxs("ul", { children: [_jsx("li", { children: "a" }), …] });
_jsx(_Fragment, { children: "a" });
```

Design constraints:

- The parser would synthesize one import declaration per module for the runtime
  helpers from `import_source` (for example `react/jsx-runtime`), with local
  names that cannot collide with user bindings. Those imports become part of
  the `Module` AST and therefore part of static import scanning, module
  instantiation, snapshots and host resolution: the host must provide the
  configured runtime module.
- `jsx` vs `jsxs` is selected by whether the element has multiple static
  children; `key` must be extracted to the third argument, with spread/key
  ordering handled as Babel does (key after a spread may require computing it at
  runtime); `ref` and other props stay in the props object.
- Development mode adds `jsxDEV` with `isStaticChildren` and source
  `line/column`/`self`; it needs the source name and spans, so it should be a
  separate `dev: bool` switch rather than silently changing production output.
- Fragments use the imported `Fragment` reference instead of a configured path.
- Because imports are synthesized, this phase also changes the snapshot record
  definition and cache identity; both are already included in the config design
  below.

Phase 2 is deliberately separate so classic factory support (including React's
`React.createElement` workflow) can land and be tested without designing import
synthesis at the same time.

### 5. Runtime, module and snapshot plumbing

**Agent/Context configuration**

- Add a JSX configuration slot to the agent/context used when parsing new
  scripts/modules (for example `Context::set_jsx_config(Option<JsxConfig>)`;
  the exact name follows the embedding API style). `compile_module` and module
  resolution read it when compiling.
- Keep `Context::eval_jsx` exactly as it is: it uses `JsxConfig::rlx()`. Add
  `Context::eval_with_jsx(&mut self, source: &str, config: &JsxConfig)` (name
  open) for the rlx-or-custom script path; CLI `--jsx` with default config can
  keep calling `eval_jsx`, while a custom factory calls the configured entry.
- An embedder that wants JSX in a module graph sets the context config (or uses
  a per-module registration variant) before compiling. Prefer storing the config
  on `HostModuleSource` when a source is registered (`HostModuleSource { bytes,
  kind, jsx: Option<JsxConfig> }`) so changing the context later cannot silently
  reparse an already-registered module under another transform; resolution in
  `module.rs` passes that config to `parse_module_of_kind`.

**Module parsing**

- Extend `module::parse_module_of_kind` to take `Option<&JsxConfig>`; for
  `ModuleKind::Js`, call `parser::parse_module_with_jsx` when configured and
  `parser::parse_module` otherwise. `ModuleKind::Json`/`Text`/`Bytes` are
  unchanged (their generated wrapper JS has no JSX).
- `SourceTextModule` records the config it was compiled with (for snapshots
  and possible later re-parses).
- `api::Module` and any other direct `module::parse_module` call sites use the
  context's configured value; a module compiled as JSX is still a `Js` module
  for import attributes and `requested_modules` purposes.
- Do not add `ModuleKind::Jsx` or a `type: "jsx"` import attribute: JSX is a
  parse mode, not a module evaluation kind.

**Scripts and cache identity**

- `ScriptRecord.jsx: bool` becomes `jsx: Option<JsxConfig>` (or a config id).
  The compiled-body cache key in `crates/runtime/src/eval.rs` and the script
  identity key must include the full config, not just "JSX yes/no", so the same
  source evaluated with `h` and `React.createElement` cannot reuse the wrong
  compiled body. `JsxConfig` derives `Eq`/`Hash`; alternatively the runtime
  interns configs to a small id.
- `Agent::run_script_jsx` (currently takes a bool path) takes the config for the
  new entry; the legacy wrapper passes `JsxConfig::rlx()`.

**Snapshots**

- `Record::Module` gains a serialized `jsx` field (tag byte plus path strings,
  or an interned config id in the writing realm). `snapshot.rs` writes it from
  `SourceTextModule` and the reader passes it to `parse_module_of_kind` during
  restore, so a restored JSX module compiles with the same transform and the
  same synthetic imports (phase 2).
- This changes the record layout and requires bumping `FORMAT_VERSION`
  (`snapshot.rs:207`, currently 2). The format is pre-release but the version
  mechanism is exact-match, so bump it rather than rely on the old reader.
- `Context::write_snapshot_with_modules` / `read_snapshot_with_modules` keep
  their JSON-independent shape; the config is carried per module record rather
  than requiring the reading context to be preconfigured.

**Snapshot cache/source identity**

- A restored module's `source` remains the original JSX source (for
  `Function.prototype.toString` and diagnostics); the config makes recompilation
  repeatable. No desugared source is stored.

### 6. CLI

Add flags without changing `--jsx` alone:

| Flag | Behavior |
|---|---|
| `--jsx` | Enable JSX with the legacy rlx config (as today) |
| `--jsx-factory <path>` | Enable JSX (if not already) with a classic factory path; default fragment `Unsupported` unless `--jsx-fragment` is given |
| `--jsx-fragment <path>` | Fragment element path (requires a factory; with `--jsx` alone it switches the factory from rlx? Keep it explicit: use with `--jsx-factory`) |
| `--jsx-runtime automatic` | Phase 2; selects the automatic runtime |
| `--jsx-import-source <specifier>` | Phase 2; defaults to `react`; runtime module is `<source>/jsx-runtime` |

- `build_context` installs the `rlx` global only when the active config is the
  legacy `JsxConfig::rlx()`; a custom factory is a normal JS binding the
  embedder/script must provide (no implicit global installation).
- For script mode, select `eval_with_jsx(source, &config)` when a config is
  active; for module mode (`--module`, `.mjs`, or a `.jsx` file when JSX is
  enabled), register the module source with the config and let the module
  loader parse with it.
- Thread the config into `module_loader`'s pre-pass walk and
  `entry_self_is_synthetic` (`module_loader.rs:231`, `:352`); otherwise JSX
  imports/static scans miss synthetic imports (phase 2) and the walk parses JSX
  files as plain JS. Consider treating `.jsx` as a module path when JSX is
  enabled, while keeping `.mjs` detection unchanged.
- REPL and `--dump-ast`/`--dump-tokens` use the same configured entry.
- Update `--help` and README's JSX section (currently says desugars to
  `rlx.h(...)`).

### 7. Errors and diagnostics

- Invalid factory/fragment config: a configuration error before parsing (CLI
  exits with a message naming the flag and path; embed API returns an error).
- Fragment without a configured fragment strategy: a source-positioned error at
  the fragment span, naming the missing fragment configuration.
- Nesting/headroom: keep the parser's existing guard; optionally change
  `enter_nesting` to distinguish "maximum parse depth" from "native stack
  headroom" in the message (tracked separately as a parser issue).
- Desugared call spans continue to be the whole JSX element; stack traces point
  into the source file as today. Phase-2 synthetic imports should use synthetic
  spans and not disturb existing spans/line numbers.

## Tests

Parser unit tests (`crates/parser/src/jsx.rs`):

- Keep all existing `parse_script_jsx` tests passing unchanged.
- Inspect the desugared AST (not just `is_ok`) to assert:
  - default `rlx.h` callee and props/children shape are identical to today;
  - `React.createElement` factory produces a dotted callee;
  - fragment `Array` vs `Element(React.Fragment)` shapes; nested fragments;
  - `Unsupported` fragments error at the fragment span;
  - uppercase/dotted/lowercase/dashed/namespaced tag resolution under a custom
    factory;
  - spreads, boolean/string/expression attributes and text cleaning under a
    custom factory.
- Config validation rejects empty/invalid paths and accepts dotted paths.
- `parse_module_with_jsx` parses imports/exports plus JSX; default
  `parse_module` still rejects JSX; `parse_script_in_module` unchanged.
- Deeply nested JSX hits the nesting guard and returns the syntax error rather
  than overflowing (construct a synthetic source over the depth bound; avoid
  relying on the host stack).

Runtime tests (`crates/runtime`):

- Evaluate with a host-installed factory (e.g. a native `h` or a test `React`)
  through `eval_with_jsx` and assert the calls/props/children seen by JS.
- `eval_jsx` still produces rlx calls; existing `rlx` tests unchanged.
- Module: register/evaluate a JSX module with a custom factory; a JSX module
  importing another JSX/JS module; verify import scanning and `requested_exports`.
- Cache: evaluate the same source with two configs in one agent; assert the
  second transform is used (cache key includes the config).
- Snapshot: write/read a context containing JSX modules with classic config and
  evaluate the restored module; assert config survives and the code compiles;
  old version is refused.

CLI tests (`crates/cli/src/main.rs`):

- Parse flags (`--jsx-factory`, `--jsx-fragment`, invalid path, fragment without
  factory) and help text.
- Run a small `.jsx` script with a custom global factory, and a `--module` JSX
  graph; check output/errors.
- `.jsx` module detection (if added) and that `--jsx` alone still installs rlx
  and uses rlx.

Conformance: JSX remains off by default, so test262 sweeps and existing
`--jsx`/rlx tests are the regression net; run `just test`, `just clippy`,
`just fmt-check`, and a language sweep if parser internals move.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Keep the parser hardcoded to `rlx.h` and rely on external bundlers for React JSX | Works today (esbuild transform), but Slag's own CLI, module mode and embedders cannot run JSX directly; the engine's JSX extension stays tied to one host library |
| Runtime global lookup (for example `globalThis.__jsxFactory`) | Late binding defeats static validation, makes snapshot reproducibility depend on ambient globals, and still needs fragment handling; explicit config is simpler to reason about |
| Emit a generic IR node and lower in the evaluator | Adds a new AST/bytecode surface and touches every tier for no gain; existing call-expression lowering already carries spans and works in snapshots |
| Add `ModuleKind::Jsx` / `type: "jsx"` attribute | Conflates evaluation kind (JS/JSON/text/bytes) with parse mode; import attributes are a resolution contract, and snapshot kinds would grow for no semantic need |
| Implement classic and automatic in one step | Automatic needs synthetic imports, key/spread rules and dev metadata; splitting keeps the classic change reviewable and testable while shaping the config for phase 2 |
| Desugar at snapshot-write time and store plain JS | Loses original source positions/`toString` and makes stack traces and diagnostics diverge between source and snapshot runs |

## Risks and open questions

- **Snapshot compatibility**: adding a config to `Record::Module` bumps
  `FORMAT_VERSION`; any blobs outside the tree (build caches, Korvid snapshots)
  must be regenerated. Confirm whether the pre-release policy allows a small
  record extension without a bump instead; the conservative choice is a bump.
- **Config identity in caches**: `JsxConfig` must be part of the compiled-body
  cache key and script identity; a pointer/id or derived hash must include the
  factory and fragment paths and future automatic fields.
- **Synthetic imports (phase 2)**: collisions with user locals, import order,
  module records and snapshot restore all need explicit tests; this is why it is
  a separate phase.
- **JSX parity gaps**: HTML entities and comment-only expression containers are
  observable differences from Babel/React. Decide whether they belong in this
  change or a follow-up; changing them changes legacy rlx output if applied
  unconditionally.
- **Recursion guard on JSX**: adding `enter_nesting` to JSX parsing means deep
  JSX now fails at the parser's depth/headroom limit instead of overflowing;
  verify existing JSX tests are well below the limit and consider improving the
  headroom error message separately.
- **Host module configuration**: storing the config on `HostModuleSource` vs
  reading the agent's current config at resolution time. The former is
  deterministic but needs an API for registering with config; the latter is
  simpler but order-dependent. Prefer the former.
- **Automatic runtime `key` edge cases**: `<div {...p} key="k">` and
  `<div key="k" {...p}>` need Babel-compatible behavior; plan dedicated tests
  before implementing phase 2.

## Suggested implementation order

1. Add `JsxConfig`/`JsxPath`/`JsxFragment` and validation; change `Parser.jsx`
   to `Option<JsxConfig>`; make `parse_script_jsx` a wrapper over
   `parse_script_with_jsx(rlx())`; thread config through `jsx.rs`; add
   `parse_module_with_jsx`; add the JSX nesting guard; parser tests.
2. Runtime: `ScriptRecord`/cache key config; `Context::eval_with_jsx` (keep
   `eval_jsx` = rlx); `HostModuleSource` config and `parse_module_of_kind`
   plumbing; module/script tests.
3. Snapshot: carry config in `Record::Module`, restore path, version bump and
   round-trip tests.
4. CLI flags, `module_loader` config threading, help/README updates and CLI
   tests.
5. Phase 2 automatic runtime: synthetic imports, `jsx`/`jsxs`/`Fragment`,
   dev mode, key/spread rules, snapshot and loader coverage.
