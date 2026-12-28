# Issue: React development bundle fails to parse with "Source is nested too deeply" on a 1 MiB stack

## Summary

An unminified React 19.3.1 development bundle (esbuild output, 842,970 bytes)
fails to parse in a debug Slag build on Windows with the SyntaxError
`Source is nested too deeply`. The bundle's maximum parser nesting is only
**26** (well below `MAX_PARSE_DEPTH = 96`) and it parses successfully when the
parse runs on a thread with a slightly larger stack. The failure is the
native-stack headroom check in `Parser::enter_nesting`, not the nesting count;
the same error text is returned for both conditions, which makes the failure
look like a depth-limit rejection and hides the real constraint.

This blocks unminified React development builds from being compiled by
Slag-based tooling (observed through Korvid `check` / snapshot compilation).
Minified development and production bundles parse fine.

## Environment

- Slag revision: `baa9810b9b38506038986a0ee5d946dfeb8ad0df` (`main` at report
  time)
- Platform: `x86_64-pc-windows-msvc`, Windows 11, debug build
  (unoptimized parser frames; default Windows main-thread stack is 1 MiB)
- Observed building the React bundle through Korvid 0.1.0 (Slag pinned at the
  revision above) and reproduced with Slag's parser directly at the same
  revision
- Release build was not tested; see "Scope" below

## Reproduction

### Minimal synthetic case

The issue reproduces without React. A module whose expression nesting is well
under the 96-level parser limit fails when parsed on a 1 MiB thread in debug
mode.

```js
// nest.js: 26 nested calls (parser depth 26, MAX_PARSE_DEPTH is 96)
const v = f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(f(1))))))))))))))))))))))))));
```

Calling `parser::parse_module` on this source from a thread created with
`.stack_size(1 << 20)` in a debug build returns:

```text
ErrorKind::SyntaxError: Source is nested too deeply
```

The same file parsed from a thread with a larger stack succeeds; depth 20 also
fails on a 960 KiB thread. (Reproduced with a temporary parser example that
spawns threads at fixed stack sizes; the example was removed afterwards.)

### Real-world case: React 19.3.1 development bundle

Generate the bundle that triggered the report:

```sh
npm install react@19.3.1 react-reconciler@0.34.0 esbuild
esbuild app.jsx --bundle --format=esm --platform=neutral --jsx=automatic \
  --define:process.env.NODE_ENV='"development"' \
  --external:korvid --external:korvid/* \
  --outfile=tests/react.dev.js
```

The resulting module is 842,970 bytes over 16,766 lines. In a Korvid project
whose `korvid.toml` includes `tests/**`:

```sh
korvid check
# error: tests/react.dev.js: Source is nested too deeply
```

- Minified with the same flags (`--minify`), the development bundle is 282,255
  bytes and `korvid check` succeeds (943,267-byte snapshot payload, 2 files).
- The production bundle (`NODE_ENV=production`, unminified 496,348 bytes or
  minified 147,441 bytes) also compiles successfully.
- Parsing the 842,970-byte development bundle directly with
  `parser::parse_module` on a shallow 1 MiB thread succeeds (max parser depth
  26); `korvid check` fails because its call chain consumes enough of the 1 MiB
  stack to cross the headroom threshold.

## Expected behavior

- A valid JavaScript module with parser nesting depth 26 should parse on the
  default Windows main-thread stack (1 MiB), as depth 20 does in a shallow call
  frame, or the engine should clearly report that the native stack is the
  constraint rather than reporting a nesting-limit error.
- Bundling and minification should not be required to parse ordinary valid
  modules in a debug build.

## Actual behavior

`Parser::enter_nesting` returns `SyntaxError: Source is nested too deeply` when
either the count limit or the stack probe fails. For this bundle the count is
never near the limit; `crux::stack::has_headroom()` returns false part-way
through the parse.

## Analysis

Relevant code at the reported revision:

- `crates/parser/src/parser.rs:79` — `MAX_PARSE_DEPTH: u32 = 96`.
- `crates/parser/src/parser.rs:216-227` — `enter_nesting`:

  ```rust
  if self.depth >= MAX_PARSE_DEPTH || !crux::stack::has_headroom() {
      return Err(JsError::new(
          crux::ErrorKind::SyntaxError,
          "Source is nested too deeply".into(),
      ));
  }
  ```

  It is called from `parse_assignment` (`crates/parser/src/expr.rs:52`) and
  `parse_statement_with` (`crates/parser/src/stmt.rs:43`).
- `crates/runtime/src/stack.rs:28-31` — `STACK_GUARD_RESERVE` is 256 KiB in
  debug builds (128 KiB in release).
- `crates/runtime/src/stack.rs:80-95` — `install_probe()` installs the runtime
  probe, so `crux::stack::has_headroom()` checks `current_sp >= low +
  STACK_GUARD_RESERVE`. `crates/stackprobe/src/lib.rs:50-53, 167-175` uses the
  same 256 KiB debug reserve when the runtime probe is not installed.

Measured with temporary instrumentation in `enter_nesting` (printing `depth`,
`headroom` and the token) and a parser example spawning threads at fixed stack
sizes:

| Thread stack | Result parsing the React dev bundle |
|---:|---|
| 768 KiB | fails at depth 16 (`headroom=false`) |
| 832 KiB | fails at depth 18 (`headroom=false`) |
| 896 KiB | fails at depth 22 (`headroom=false`) |
| 928 KiB | fails at depth 23 (`headroom=false`) |
| 960 KiB | fails at depth 23 (`headroom=false`) |
| 992 KiB | succeeds (max depth 26) |
| 1024 KiB | succeeds (max depth 26), from a shallow call frame |

The maximum nesting observed during the successful parse was **26**, confirming
the `MAX_PARSE_DEPTH` branch was not taken. On a 1 MiB Windows main thread the
256 KiB reserve leaves about 768 KiB for the parse itself; the parser's
unoptimized frames consume nearly all of that by depth 26, and the additional
call frames from `korvid check` (CLI → compile → Slag runtime → module parse)
push the parse below the watermark. On a 768 KiB stack the parser has only
~512 KiB above the reserve and fails at depth 16; the failing depth moves with
the available stack because `has_headroom` is checked at each nesting step.

The nested-call synthetic case shows the same behavior independent of React:
depth 26 fails on a 1 MiB thread; depth 20 succeeds at 1 MiB and fails at
960 KiB.

### Scope

The report is specifically about debug builds. The source comments at
`crates/runtime/src/stack.rs:5-20` note that debug frames are roughly 20x larger
than optimized frames (the interpreter's per-level cost is cited as ~160 KiB
unoptimized vs ~10 KiB optimized). Release builds are therefore expected to
have ample headroom at depth 26, but that has not been verified here; a fix
should test release behavior and keep the guard's margin intact.

The same check affects any embedder that parses on a thread with a small stack
or from a deep call chain, not only `korvid check`.

## Suggested fixes

1. **Report the actual cause.** Split the two conditions in `enter_nesting`:
   keep `SyntaxError` for `depth >= MAX_PARSE_DEPTH`, and when
   `!has_headroom()` return a distinct diagnostic (or at least a distinct
   message such as "not enough native stack to parse nested source") so this
   does not present as a language-level nesting error. This does not fix the
   parse failure by itself, but removes the misleading error.
2. **Make parsing not depend on the caller's 1 MiB stack.** Parse modules (and
   other large sources) on a worker thread with a generous fixed stack (the
   eval tests already use 64 MiB threads), or grow the stack for recursive
   descent. If a worker thread is used, keep the existing source/name/error
   mapping and cache identity intact.
3. **Reduce per-level stack cost in debug builds.** Measure the parser's frame
   sizes and shrink the largest locals (boxing large `Expr`/`Stmt` payloads or
   moving large match temporaries off the hot recursive path) so ordinary
   bundles fit comfortably in the Windows default stack in debug mode.
4. **Add a deterministic regression test.** Spawn a thread with
   `.stack_size(1 << 20)` inside the parser test suite (so it behaves the same
   on Windows and larger-stack platforms) and parse a depth-26 nested
   expression/module in a debug build; assert success. Pair it with a test that
   depth above `MAX_PARSE_DEPTH` still reports the depth error (now distinct
   from the headroom error).
5. **Workaround until fixed:** minify development bundles (`esbuild --minify`),
   use production bundles, or ensure parsing runs on a thread with a larger
   stack.

## Related observation

`crates/parser/src/jsx.rs`'s `parse_element`/`parse_children` recursion does
not call `enter_nesting` at all, so deeply nested JSX elements have no native
stack guard and could overflow the stack instead of returning a catchable
error. That is separate from this issue but touches the same guard; the
configurable-JSX proposal includes adding the guard there.
