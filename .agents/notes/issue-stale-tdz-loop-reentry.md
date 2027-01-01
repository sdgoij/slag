# Issue: certified bodies read a stale slot instead of throwing on a re-entered block's TDZ read

## Summary

In a certified body (a body whose `ScopeInfo` is `Some`), a block-scoped
`let`/`const` lives in a flat frame slot and the slot's TDZ marker is applied
**once per activation** (`fill_tdz_and_args`), not once per execution of the
block. A read of the binding *before* its declaration is the block's own TDZ
read — the scan accepts it on purpose — so on the first execution it throws
`ReferenceError`, but when the declaring block is re-entered (a loop body, a
`switch` case, `do`/`while`, `for`/`of`) the second execution reads the value
the previous execution left behind and returns it.

The environment path is correct for the same source. The divergence is
certified-path only and reproduces with `--jitless`, so it is the compiled step
stream, not the JIT.

**Resolved in `a14bc73b`** (option 1 below): `Step::ResetTdz { slots }` plus
`ScopeInfo::tdz_reset_scopes` re-arm the marker at the entry of a block that
references one of its own bindings before the declaration (and, unconditionally,
at the entry of a `switch` block). A block with no TDZ read emits no reset.

## Environment

- Slag revision: `0a54e130d66b2e0682455d4a90cb37e8cc558458` (`main` at report
  time)
- Platform: `x86_64-pc-windows-msvc`, Windows 11; reproduced with a debug
  `slag` binary and with `--jitless`
- Node 24 as the reference

## Reproduction

```js
function run(name, fn) {
  try { console.log(name + " -> " + String(fn())); }
  catch (e) { console.log(name + " -> throws " + e.constructor.name); }
}

run("A block let, loop re-entry", function () {
  let r = "none";
  for (let k = 0; k < 3; k++) {
    if (k > 0) r = x;
    let x = 1;
  }
  return r;
});

run("B block const, loop re-entry", function () {
  let r = "none";
  for (let k = 0; k < 3; k++) {
    if (k > 0) r = x;
    const x = 1;
  }
  return r;
});

run("D2 switch case re-entry in a loop", function () {
  let r = "none";
  for (let v = 1; v <= 2; v++) {
    switch (v) {
      case 1: let x = 5; r = x; break;
      case 2: r = x; break;
    }
  }
  return r;
});

run("K for-of body re-entry", function () {
  let r = "none";
  let first = true;
  for (const item of [1, 2, 3]) {
    if (!first) r = x;
    first = false;
    let x = 8;
  }
  return r;
});
```

`node` and `slag` disagree:

| Case | Node 24 | Slag `0a54e130` |
|---|---|---|
| A `for` body, `let` | throws `ReferenceError` | `1` (stale value) |
| B `for` body, `const` | throws `ReferenceError` | `1` |
| C `while` body | throws `ReferenceError` | `7` |
| D2 `switch` case in a loop | throws `ReferenceError` | `5` |
| F `if` block inside a loop | throws `ReferenceError` | `9` |
| J `do`/`while` body | throws `ReferenceError` | `4` |
| K `for`/`of` body | throws `ReferenceError` | `8` |
| E straight-line pre-declaration read | throws `ReferenceError` | throws `ReferenceError` (agrees) |
| G read after the declaration | `2` | `2` (agrees) |
| H `let x = x` in a loop body | throws `ReferenceError` | throws `ReferenceError` (agrees — the first execution throws before the slot is written) |
| I same source as A but with `eval("")` in the body (env path) | throws `ReferenceError` | throws `ReferenceError` (agrees) |

`slag --jitless` prints the same stale values as the default build, and a
`switch` whose cases run in *different* activations (call `pick(1)` then
`pick(2)`) is correct — the marker is re-applied per frame, so only re-entry
within one activation diverges.

## Expected behavior

Every execution of a block creates a fresh binding: a read before its
declaration throws `ReferenceError` on every execution, as it does on the
first one and as the environment path does.

## Actual behavior

The read returns the value written by the previous execution of the same
block in the same activation.

## Analysis

Relevant code at the reported revision:

- `crates/runtime/src/ir/vm.rs:123` — `fill_tdz_and_args` writes
  `Value::uninitialized()` into every `tdz_store`-marked slot, but it runs at
  frame entry only (frame build and frame reuse both call it once per
  activation). Nothing re-applies the marker when a block is entered again.
- `crates/runtime/src/ir/bytecode.rs:256` — `Step::InitLocal` is "the
  declaration's first write": it stores the value with no TDZ check
  (`crates/runtime/src/ir/vm.rs:8057`), so the slot is initialized for the rest
  of the activation.
- `crates/runtime/src/ir/compile.rs:1970` / `:1975` —
  `compile_block_contents`/`compile_block_body` skip the block environment for
  a certified body whose block lexicals are slot-bound (`fast_block`), so a
  re-entered block emits nothing at entry either.
- The scan *allows* the in-scope forward reference on purpose:
  `scope_binds_name` (`crates/runtime/src/ir/compile.rs:13620`) treats a
  reference to a name an open scope will bind as that scope's own TDZ read,
  not an environment read (contrast `shadow_reference`, `:13632`, which bails a
  reference before a *shadowing* declaration). The
  `ir::tests::add_chain_compiles_from_a_pure_left_spine` test
  (`crates/runtime/src/ir/tests.rs:2883`) relies on it to prove that a
  `1 + 2 + x` TDZ read is not hoisted into an `AddChain`.
- The compiled read is a `LoadLocal` on a `tdz_store`-marked slot, so the first
  execution's read does throw. The bug is purely that the slot is still
  initialized on the next execution.

What makes the shape reachable: the block lexical must be a **fresh slot**
(no live binding of that name in the body), so the declaration does not go
through the shadow path. With an outer `x` live in the body, the inner
`let x` is a shadow declaration and a reference before it bails the body to the
environment path (`shadow_reference` → `Some(false)`), which throws correctly.

The pinned test262 sweep is 0 fail at this revision, so no fixture in the
corpus exercises the re-entered-block TDZ read.

## Suggested fixes

1. **Re-arm the TDZ marker at block entry.** Emit a step for each slot-bound
   lexical of a block that is not the body's top level (store
   `Value::uninitialized()` into the slot) at `compile_block_contents`, or fold
   the reset into `EnterBlock`/a new `ResetLocal` step. The register lane and
   the JIT need the lowering too (the JIT's `tdz_store`-marked loads already
   check the marker; only the reset store is missing). This also fixes
   `let x = x` in a re-entered block for any future shape that certifies.
2. **Or bail conservatively.** In the scan, a reference to an in-scope
   name whose declaration has not been scanned yet, inside a scope that can be
   re-entered (the `open_loop_body_depths` record already tracks loop bodies;
   add `switch`), returns the body to the environment path. Cheap and keeps
   `add_chain_compiles_from_a_pure_left_spine` certified (its block is not
   re-entered).
3. **Add regression tests** for the shapes above (loop body `let`/`const`,
   `while`/`do`/`for`/`of`, `switch` in a loop, nested `if` block), asserting
   `ReferenceError`, plus a test that the straight-line shape E and the
   after-declaration shape G are unchanged, and that a body without re-entry
   still certifies.

## Related observation

A `for`-head binding is not affected: its declarator initializers run at the
`for` statement's entry, before any head test/update or body reference, so the
only TDZ read possible for a head binding is inside the head's own declarator
list (`for (let a = b, b = 1;;)`), which throws on the first execution of the
statement and so cannot show a stale value. Only block-declared lexicals that a
loop, `switch`, `do`/`while` or `for`/`of` re-enters diverge.
