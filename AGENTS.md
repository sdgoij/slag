# Working in Slag

Slag is a from-scratch, spec-faithful JavaScript engine in Rust (ECMAScript® 2027,
18th edition) with a Cranelift JIT, a full WebAssembly engine, an embedding API,
and drop-in JavaScriptCore C bindings. The pinned `test262` corpus is the
regression net. The crate map and the user-facing surface are in `README.md`.

This file is the working agreement: what a change must do, how it is tested,
gated, and committed, and the invariants it must not break. The `Justfile` is the
entry point for every command; `.github/workflows/ci.yml` is the source of truth
for what a gate is. If the two disagree, CI wins.

Where the rest lives:

- `README.md` — what the engine is and its user-facing surface.
- `PLAN.md` — the implementation plan, phase status, and spec coverage.
- `ENVIRONMENT.md` — every environment variable and diagnostic switch.
- `.agents/notes/adr/` — accepted architecture decisions (ADRs).
- `.agents/notes/` — design notes and the live performance journal.
- `.agents/skills/<name>/SKILL.md` — procedures and subsystem traps, loaded on demand.
- `.notes/` — **archived** (frozen journals, plans, and measurements; see
  `.notes/README.md`). Do not add to it, do not take a current number from it, and
  do not read it unless the user explicitly asks you to dive into the archive.

## The iron rule

**A passing test is not a passing suite.** The cases that name your change can
pass while one in a crate you never opened fails. Run what CI runs, in the order
CI runs it, before claiming anything is green.

A pre-commit hook is a floor, not a substitute. A claim that something is green
still means the whole relevant gate was run in that session, and its result was
observed.

## Change workflow

1. Make one focused change.
2. Add or update a test that fails without it. Prove the test is not vacuous:
   revert the change (or mutate the branch), watch the new test fail, then
   restore it.
3. Refresh editor diagnostics project-wide. A diagnostic is a failure just like a
   compiler warning.
4. Run the whole gate that covers the change.
5. Commit green, tested changes without asking.
6. Stop and ask only when a decision, a spec ambiguity, or a missing environment
   genuinely blocks progress.

Do not claim a gate passed unless the command was run in this session and its
result was observed. If a gate fails, fix the root cause when it is clear;
otherwise report the failing command and the relevant output.

Ask before committing when the change alters the language surface (a builtin's
semantics, a syntax form, the bytecode or trace format, the CLI interface, a
public C ABI), or when a required gate cannot be run.

## Verification gates

`just` is the one place to look. `just setup` points `core.hooksPath` at the
tracked `.githooks/pre-commit`, which runs the first three recipes and skips work
the commit cannot affect. The hook is a convenience, never a replacement for the
gate.

```sh
just fmt-check        # cargo fmt --all --check, workspace + fuzz
just clippy           # workspace + fuzz + both quickjs skins, -D warnings
just deny             # cargo deny check (licences, advisories, sources)
just audit            # cargo audit against Cargo.lock
just test             # cargo test --workspace (every crate, jsc included)
just test-wasm-free   # runtime --no-default-features; cli --no-default-features --features jit
just test-quickjs     # both facade skins, ng and bellard
```

`just lint` is `fmt-check clippy deny`; it is the inner loop, not the gate.

The conformance gates run the pinned corpora in release:

```sh
just sweep language     # then built-ins, annexB, intl402
just gc-stress          # the per-allocation GC regression gate
just wasm-sweep         # every wasm suite, each on its own invocation
```

`cargo-deny` and `cargo-audit` are not shipped with Cargo (`just setup-deny`
installs deny). A missing tool is reported by name, never turned into a silent
pass.

Docs-only changes require `just fmt-check` and `git --no-pager diff --check`.

CI runs the same recipes on three native targets, both sweep operating systems,
and the wasm suites. The toolchain is pinned in `rust-toolchain.toml` (1.98.0);
`rustup show` materialises it.

## Test layers

Coverage is a review property, not a percentage. Every public item, builtin,
command, error code, `Step` variant, and branch has a case that names it. If a
branch cannot be reached, delete it or explain why in the test.

| Layer | Home | Required for |
|-------|------|--------------|
| Unit | `#[cfg(test)]` in the module that owns the rule | lexing, parsing, conversion, property lookup, the value model, the bytecode compilers and their tiers, GC invariants |
| Integration | `crates/<crate>/tests/*.rs` | a builtin against the public API, agent/realm setup, module loading, the embedding API, the C-API surfaces |
| Conformance | `just sweep <area>` (test262) | every language, built-in, annexB and intl402 fixture: 0 fail / 0 crash / 0 hang |
| Wasm conformance | `just wasm-sweep` (`waspec`) | core, exceptions, simd, relaxed-simd, bulk-memory, memory64, multi-memory, gc, js-api: 0 fail |
| Differential | `just corpus` (the node corpus) | the scored rows agree across jit / register / jitless / node |
| Property / fuzz | `proptest` and `fuzz/fuzz_targets/*.rs` | parsers and decoders over untrusted input: JS, UTF-16 JS, wasm, RegExp |
| Performance | `#[ignore]`d harnesses, `just bench`, `just steady`, `.agents/notes/perf.md` | a change priced against a referee row; `just steady` measures ns per operation on six fixed-count loops; never a CI correctness gate |

A layer is required when it can catch a failure a lower layer cannot. Do not add
an end-to-end case for a pure rule; do not omit one for a user-visible flow.

## Test rules

- **Every bug fix gets a regression test** that fails before the fix and passes
  after it.
- **A conformance fix names its fixture**: the smallest `test262` (or `waspec`)
  case that reproduces the bug, and the sweep area that must stay at 0.
- **Every new `Step`, builtin, or syntax form reaches every tier and every
  conformance area it touches.**
- **No sleeps.** Use explicit synchronization; a timing-dependent test is a bug.
- **No network.** The default suite runs offline.
- **No shared state.** Test order must not matter.
- **No retries to hide flakiness.** A flaky test is a failure to fix.
- **No vacuous tests.** Prove the test fails without the change.
- **No golden re-baseline to make a failure green.** Expected values come from
  `spec.html`, the `test262`/`waspec` corpus, or a hand-computed example — never
  from re-running our own implementation. A deliberate re-baseline is explained
  in the commit.
- **A digest or golden pin is a compatibility boundary.** The Unicode property
  tables, the corpus manifest, a bytecode or trace golden: moving one is a
  version bump or an explicit decision, not a fix-up.
- **Subprocesses get a timeout.** A timeout is a verdict, not a reason to raise
  the deadline.
- **A missing external tool fails by name.** Do not turn it into a silent pass.
- **Fixtures live next to the test** under `crates/<crate>/fixtures/<case>/`.
  A reviewer must be able to add a case without touching test code.
- **No `TODO` reaches `main`.** No `todo!()`, `unimplemented!()`, or placeholder
  success. A deferred feature is not exposed.
- **No test-only branches in production logic.** `#[cfg(test)] mod tests` is
  fine; a `cfg(test)` fork inside a production function is not. If a test needs
  a seam, put it behind a feature.

## Sweep timeouts

**Hard rule: never run a test262 sweep with a timeout above 15 seconds.** Use
`--timeout 15 --recheck-timeout 15` (or the `just sweep` default). Anything that
cannot finish in 15 seconds is by definition too slow — a `hang` under the 15s
deadline is a real result, not something to reclassify with a longer deadline.
CI raises the pair to 30/60 only to absorb a slower runner VM; the local rule is
15. See the `slag-conformance` skill for the triage loop.

## Project invariants

These are not style preferences. A change that breaks one is wrong even if its
tests pass.

### Language and architecture

- Rust 1.98.0, edition 2024, pinned in `rust-toolchain.toml`. A feature that
  needs a newer compiler bumps the pin in the same commit.
- The runtime is std-only, with opt-in exceptions behind cargo features: Cranelift
  and `region` for `jit`, `raylib`/`raygui`, and the on-request `jsc`, `v8`, and
  `quickjs` surfaces. A new runtime dependency is a release decision, reasoned in
  the commit and cleared by `just deny`.
- `unsafe` is confined to the engine's edges — the GC heap (`crux`), the stack
  probe (`stackprobe`), the JIT/Cranelift glue, the wasm compiler, and the C-ABI
  surfaces (`ffi`, `jsc`, `quickjs`, `v8`). A new `unsafe` block says why the
  invariants it relies on hold; do not let it reach into code that does not need
  it.
- `fuzz/` is its own workspace. The root `--all`/`--workspace` flags never reach
  it, so it is formatted, linted, and fuzzed on its own manifest.
- The `quickjs` facade's two skins (`ng`, `bellard`) are mutually-exclusive
  features no workspace member enables; a facade change is linted and tested on
  each skin.
- `jsc` and `v8` are deliberately outside `default-members`; `xtask` is too, so a
  plain `cargo build` does not grow a tool binary.

### Spec fidelity

- The target is the pinned `ecma262` submodule's `spec.html`. Abstract operations
  keep the spec's names, ordering, and edge cases so a conformance bug diffs
  against the spec instead of against intuition.
- The `test262` corpus is the regression net. The README's standing total is
  51,998 pass / 0 fail / 0 crash / 0 hang across `language`, `built-ins`,
  `annexB`, and `intl402`; re-verify a count before quoting it, and treat a stale
  number in a doc as a docs bug.
- Planned deviations are recorded, not discovered. Intl/Temporal host-dependent
  behavior and any Annex B omission live in the plan with a reason.
- The Unicode property tables are generated from the pinned fixtures and checked
  in; they can never drift from what the tests assert
  (`cargo run -p xtask -- unicode-tables`).

### Execution tiers

- Three tiers share one front end: the per-step interpreter, the
  register/certified lane, and the Cranelift JIT (`jit` feature, on by default in
  the CLI; `--jitless` disables it). A new `Step` or lowering reaches every tier
  that compiles it, or the tier declines it explicitly.
- The interpreter is the oracle. A compiled body must reproduce the interpreter's
  result on the corpus before it is trusted; `--jit-bench` checks that both paths
  computed the same value.
- The wasm Cranelift backend (Cut 11) is on by default for native targets,
  compiles lazily per body, and falls back to the interpreter per body as the
  equivalence oracle. A wasm32 embed always runs the interpreter.

### Build and measurement

- `xtask build` keys a cache on the working tree's content
  (`target/build-cache`); trust a binary only through it, or check freshness with
  the `slag-binary-freshness` skill. A stale binary explains a result that
  contradicts the source.
- The release profile pins `codegen-units = 1` + `lto = "thin"`. It is part of the
  measurement environment: A/B two builds with the same profile, or the delta
  contains a layout confound.
- Price a performance change with a same-binary seam and a rotated arm order; a
  two-binary A/B cannot price a change smaller than the release layout. The
  protocol is the `slag-perf-measurement` skill; the journal is
  `.agents/notes/perf.md`.
- A structural change that cannot be one measured cut runs as a program with a
  phase table, budget, and kill criterion (`structural-programs` skill). A
  measured negative result is recorded, not retried.

## Rust coding guidelines

- Prioritize correctness and clarity. Speed and efficiency are secondary unless
  the task is explicitly a performance change.
- Do not write organizational comments that summarize the code. Comments explain
  *why* for a non-obvious reason.
  - No decorative separators, banners, or ornamental formatting. This applies to
    all comment styles (`//`, `///`, `//!`, `/* */`). Never draw a line, a box,
    or a repeated-symbol divider.
  - Do not remove an existing comment unless the code it describes is gone or the
    comment is factually wrong.
- Prefer implementing in an existing file unless the change is a new logical
  component.
- Avoid panicking functions like `unwrap()`; use `?` to propagate errors. Watch
  for panics from out-of-bounds indexing.
- Never silently discard errors with `let _ =` on a fallible operation.
- Avoid creative additions that were not requested.
- Use variable shadowing to scope clones in async contexts.
- Prefer `x.clamp(min, max)` over `x.max(min).min(max)`.
- **Always run `just clippy` (`cargo clippy -- -D warnings`) after every change,
  and resolve every compiler warning.**

## Commit rules

- Imperative subject with a type prefix: `feat:`, `fix:`, `perf:`, `test:`,
  `docs:`, `refactor:`, `chore:`. Keep it under about 50 characters, with no
  trailing period.
- Separate the subject from the body with a blank line. Explain what changed and
  why in the body; omit the body when the subject is enough.
- Write each body paragraph as one unwrapped line. Blank lines are the only
  meaningful breaks.
- One commit per change, documentation included — the ADR or `.agents/notes/`
  entry, the area doc, the skill section, the README row, the golden update. Never
  split code and its documentation into two commits: a revert of the code would
  leave the docs describing a mechanism that no longer exists. If a docs-only
  follow-up is already committed and unpushed, fold it back.
- A docs-only commit is legitimate only when the document is the deliverable (a
  plan, a measurement record, a policy), never a follow-up to someone else's
  change.
- Tracked text is LF in the index and the working tree on every platform;
  `.gitattributes` pins it.
- Never commit `target/`, `target/build-cache`, the generated `docs/slag.wasm`,
  downloaded corpora, `fuzz/artifacts/`, or secrets.
- Keep the tree clean after committing.
- The mechanics (folding, unwrapped paragraphs) are in the `git-commit-messages`
  skill.

## Documentation and rules hygiene

- This file is the working agreement. Architecture decisions go in ADRs under
  `.agents/notes/adr/`; design notes and the performance journal under
  `.agents/notes/`; procedures and subsystem traps in
  `.agents/skills/<name>/SKILL.md`; the user-facing surface in `README.md`, the
  plan and status in `PLAN.md`, the knobs in `ENVIRONMENT.md`.
- `.notes/` is **archived**: frozen, unmaintained, and the source for the ADR
  extraction. Do not add to it; new text goes to `.agents/notes/`. Do not read or
  cite it in a session unless the user explicitly asks you to dive into the
  archive: it is frozen history, not a plan of record, and finding something there
  is not evidence that a decision or a number is current. Historical citations
  from code and skills that point at `.notes/` stay valid — the files are frozen,
  so do not rewrite them.
- A change's documentation ships in the same commit. A change that moves a rule
  moves the paragraph that explains it.
- **A rule is a trap a change must avoid or follow**, non-obvious, repeatedly
  encountered, and actionable. It is not a map of the code and not a lesson in
  method.
- Keep this file high-signal. If a draft rule grows past a sentence or two, it is
  a skill or an area note wearing the wrong name.
- Do not add rules inline during feature or fix work. Propose them under a
  **"Suggested AGENTS.md additions"** heading in the PR; reviewers decide what
  lands.
- New rules must meet all three: (1) non-obvious, (2) repeatedly encountered,
  (3) specific enough to act on. Rules for a single crate belong in that crate's
  own `AGENTS.md` and are referenced from here.
- Keep the body a pointer list, not prose. Explanations, subsystem descriptions,
  procedures, methodology, and measured negative results are skills or area
  notes — never rules.
- No drive-by additions: note the pattern during a session → validate it in code
  review → a dedicated commit adds the rule with the context for *why* it exists.
- Keep every skill description at or under 1024 bytes; longer ones consume more
  model-context tokens.

## Definition of done

A change is done when:

- the rule or surface is implemented in the owning crate or module;
- a test fails without it and was proven to;
- the affected tiers agree (the interpreter is the oracle; the JIT and wasm
  compiled paths reproduce it);
- the affected conformance area is at 0 fail / 0 crash / 0 hang;
- the ADR or `.agents/notes/` entry, the area doc, the `README.md` row, and the
  `ENVIRONMENT.md` row are updated in the same commit;
- `just lint` and the suites that cover the change are green, run in this session.

## Review checklist

- Is there a test that fails without this change, and was it proven?
- Was the whole relevant gate run, not only the test named after the change?
- Does a new `Step`, builtin, or syntax form reach every tier and every
  conformance area it touches?
- Are malformed or untrusted inputs diagnostics rather than panics?
- Did the bytecode, trace, golden, or ABI change, and is that update in this
  commit?
- Are the GC-rooting rules respected (see `slag-gc-rooting`) for any new
  `Value`/`Gc`/`Handle` local held across an allocation?
- Is `.notes/` untouched (new text in `.agents/notes/`), and is the ADR or notes
  index updated?
- Is the tree clean, LF-only, with no generated artefacts?
