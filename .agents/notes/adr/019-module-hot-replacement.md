# ADR 019 — Development-only module hot replacement

- Date: 2026-12-28
- Status: Accepted

## Context

A host that runs a long-lived application in development wants to update a
module's source without swapping the realm, so the application's existing
objects, module identity, cached namespace objects and `import.meta` stay
alive. The engine's module graph is cached once: `Realm.loaded_modules` maps a
resolved specifier to one `SourceTextModule`, and every importer holds an
indirect binding `(target environment, target binding name)` captured at link
time. Re-registering a source or replacing a cache entry leaves existing
importers bound to the old environment, and a partial replacement would leave
the live graph inconsistent if new code throws.

This is an embedding feature, not a language feature: no ECMAScript surface
changes, and compiled snapshots stay immutable.

## Decision

`Context::replace_modules(&[ModuleUpdate])` replaces a batch of already-loaded
JavaScript modules in place, and `Context::module_dependencies` /
`Context::module_importers` expose the resolved static module graph for a host
that plans updates.

- **Staging overlays the live graph.** Every updated module is parsed into a
  fresh `SourceTextModule` with the old record's name and JSX configuration.
  While staging is installed, import resolution maps updated keys to staged
  records, unchanged keys to `loaded_modules`, and newly imported keys
  registered through `add_module_source` to newly parsed staged records.
  Linking and evaluation never mutate live records.
- **The export interface must stay stable.** Before evaluating, every updated
  module's exported names and resolved targets (defining module and local name,
  or namespace/deferred/source kind) are compared with the live graph. Any
  added, removed or retargeted export is rejected as `IncompatibleExports`; the
  caller must do a full realm reload.
- **Staged evaluation is synchronous and all-or-nothing.** Only evaluated,
  error-free JavaScript modules without top-level await are eligible; an active
  async dependency is rejected as `UnsupportedModule`. The staged graph links
  and evaluates in dependency order. A failure discards the staging layer and
  leaves the live records, environments and importers untouched; top-level
  side effects performed before the throw are not rolled back.
- **Commit swaps the definition, not the identity.** An updated module keeps
  its handle, cached namespace object, cached deferred namespace, `import.meta`
  and value-object map entries. Its `ModuleDefinition` (AST, source text,
  import/export records), environment, status, top-level capability and cycle
  root are swapped at commit. Commit walks every loaded and staged module
  environment and retargets indirect import bindings whose target is an old
  updated-module environment to the matching new environment, so unchanged
  importers and cached namespaces observe the new bindings without being
  re-evaluated. Newly discovered modules are inserted into
  `loaded_modules` under their resolved keys.
- **Read-only graph introspection.** Dependency and importer queries resolve
  each module's static requests through the host's specifier resolver and
  return canonical keys; dynamic `import()` sites are not part of the static
  graph.

## Consequences

- A host can hot-update modules in development while keeping the realm,
  module identities and unrelated module state. This underpins React Fast
  Refresh in Korvid (ADR 022 there), while the engine primitive remains
  general.
- Module-level state in a re-evaluated module starts fresh; old closures keep
  the old environment (with import bindings retargeted to the new
  environments).
- Module snapshot format and `FORMAT_VERSION` are unchanged; the feature is a
  runtime embedding API only.
- Hosts must supply updated sources as UTF-8 text, keep module export surfaces
  stable for hot eligibility, and fall back to a full reload when the engine
  reports `IncompatibleExports` or `UnsupportedModule`.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Re-register the cache entry and re-run the module graph | Existing indirect import bindings keep pointing at the old environment; re-evaluating the whole graph destroys application state |
| Mutate the old module environment/definition in place | A failed evaluation leaves the live graph half-updated |
| Allow export interface changes and rewrite importer bindings | Import bindings are keyed by local name and can be shared through re-exports/namespaces; rejecting changes is safer |
| Expose an `import.meta.hot` language API | Language surface and accept/dispose semantics are a separate decision; a host-driven batch API is enough for the first step |

## References

- `crates/runtime/src/module.rs` — staging, interface validation, commit and graph introspection.
- `crates/runtime/src/embed.rs` — `Context::{replace_modules, module_dependencies, module_importers}`.
- `crates/runtime/src/env.rs` — `DeclarativeEnv::retarget_import_bindings`.
