# Issue: Concurrent realms intermittently fail with "Function body is not registered" and corrupted string values

## Summary

When several realms run concurrently in one process on separate threads,
JavaScript execution intermittently loses live function bodies or string
values. In the reported case a suite of 19 tests in one realm runs 13 cases
successfully, then every remaining case fails with:

```text
TypeError: Function body is not registered
    at <anonymous> (korvid:6492:22)
```

In another failing run the harness received corrupted JSON from the realm:
the `name` field of a test result contained freed-looking bytes
(`\u0000\u0001\n\nǭ臲翶\u0000...`, rejected with "lone leading surrogate in hex
escape"). Both symptoms appear after enough JavaScript has run for a garbage
collection to occur, and only when other realms are active on other threads.

The error originates in the runtime's function-record lookups
(`agent.ecma_function(&function.id())` returning `None`) or in string storage,
not in the host code that triggered it.

## Environment

- Slag revision: `5e4949a6a8fcb9b79230551087b298494ee44584` (the revision
  pinned by the Korvid checkout that observed it; local `slag/main` at report
  time was `1fe07884`, one formatting commit later)
- Platform: `x86_64-pc-windows-msvc`, Windows 11, debug build
- Observed through Korvid 0.1.0 (`cargo test -p cli --test conformance`),
  which runs many in-process `Headless` realms in one test binary. Each test
  thread owns its own `Shared`/realm and its own Slag heap.

## Reproduction

Run the conformance test binary with the default parallel test threads:

```sh
cargo test -p cli --test conformance
```

On this host the run fails intermittently, roughly 1 in 5-10 attempts
(observed failures across 3 separate runs; the command takes ~8 s per run).
When it fails, the same test always fails first:

```text
test react_packages_from_npm_compile_and_pass_the_example_suite ... FAILED
```

That test compiles an unminified React 19.3.1 development bundle, then runs a
19-case JS test suite inside one `Headless` realm via
`korvid::testing::run_tests`. The first 13 cases pass; from case 14 on, each
case throws `TypeError: Function body is not registered` at
`<anonymous> (korvid:6492:22)`.

A run can instead fail earlier with corrupted string contents, e.g.:

```text
Error: "test: __korvid_test_run returned invalid JSON: lone leading surrogate
in hex escape at line 1 column 115:
{"name":"\u0000\u0001\n\nǭ臲翶\u0000...","passed":false,...}"
```

Conditions that do **not** reproduce it:

- `cargo test -p cli --test conformance -- --test-threads=1` — 2/2 runs pass
  (takes ~52-56 s).
- Running only `react_packages_from_npm_compile_and_pass_the_example_suite`
  in isolation — 5/5 runs pass (~8 s each).
- Skipping the native-addon test (`-- --skip napi_addon_loads`) still failed
  once in 6 parallel runs, so the N-API bridge is not required.

So the trigger is concurrency: at least two realms executing JavaScript
simultaneously on different threads in the same process.

## Expected behavior

- A realm's live function bodies and string values survive collections
  regardless of what other realms on other threads are doing.
- Concurrent `Headless` realms in one process are independent and safe.

## Actual behavior

After a period of normal execution, a live function call throws
`TypeError: Function body is not registered`, meaning the function value
exists but its `EcmaFunction` record was removed (or never belonged to this
agent). In other runs a live string's contents are corrupted/reused.

## Analysis

Relevant code at the reported revision:

- `crates/runtime/src/function.rs` — every "Function body is not registered"
  error is returned when a lookup like `agent.ecma_function(&function.id())`
  finds no record (`ensure_function_prototype` ~L1426, `recompile_record`
  ~L2582/L2596, `ordinary_call` ~L4201/L4334, `ordinary_construct`
  ~L5292/L5480, plus the async/generator/IR lanes).
- `crates/runtime/src/agent.rs` — `reap_dead_functions` (L5493) drains
  `crux::function::take_dead_function_ids()` and removes each id's record
  from `ecma_functions`; `maybe_collect` calls it at every collection.
  `take_dead_function_ids` pops a `thread_local!` queue
  (`crates/crux/src/function.rs`), while ids come from a process-global
  `NEXT_FUNCTION_ID` atomic.
- `crates/runtime/src/function.rs:50-76` (`ensure_ecma_hook`) explicitly
  notes: "GC multi-agent: every agent that enters a `with_agent` window is a
  precise GC root while it lives (the heap is thread-local and shared, so a
  sibling agent's boxes would be swept otherwise)." `agent.rs` has a unit
  test `sibling_agent_state_survives_other_agents_gc_stress` (L6116) for the
  same-thread multi-agent case.
- `crates/crux/src/heap.rs` keeps heap state in thread-locals (`OWN`,
  `CURRENT`, `MARK_WORK`, `SWEEP_*`, `ROOT_SCOPE_SLOTS`, ...); the atom
  interner (`crates/crux/src/string.rs:717`) is process-global behind a mutex.

The two failure signatures point at a GC/rooting defect rather than a
call-site problem:

1. `Function body is not registered` on a function that was previously
   callable implies its record was reaped while the function value remained
   reachable — a liveness/root-tracing miss (or a wrong-id death-queue reap)
   around `ecma_functions`.
2. Raw garbage in a returned string implies the string's backing storage was
   reclaimed and reused while the `JsValue` was still live.

Because the issue only appears with concurrent threads and debug builds make
GC timing/allocation layout vary, the leading suspects are:

- process-global state in `crux::function` / `crux::heap` that is not
  per-heap or not properly synchronized when heaps exist on several threads
  (the multi-agent rooting hooks were written for multiple agents sharing one
  thread-local heap; confirm the cross-thread story);
- a missing root/barrier for a container that holds functions or strings
  across a collection window (e.g. the `ecma_functions` table, a snapshot-
  carried function set, or values held in Rust locals across an allocation);
- the per-thread `DEAD_FUNCTION_IDS` queue combined with process-global
  function ids, if a queue entry can be drained by an agent that is not the
  owner or after an id was reused/altered.

## Suggested fixes / next steps

1. **Reproduce with GC assertions.** Enable `Agent::set_gc_verify` (and
   `set_gc_stress` on a reduced case) while running several realms on
   threads; any missing root or dead-list error should surface deterministically.
2. **Audit `ecma_functions` and the death queue under concurrency.** Confirm
   whether function records are ever removed for values still reachable from
   another agent's roots, and whether `take_dead_function_ids` can deliver an
   id across heap/thread boundaries.
3. **Audit string rooting in host-facing paths** (`Shared::call_global`,
   JSON result strings) for values held across allocations/collections.
4. **Add a deterministic concurrency regression test** in Slag: two or more
   agents on separate threads, each running a loop of closures and strings
   that triggers major/minor collections, asserting every call finds its
   function body and every string round-trips unchanged.
5. **Short-term workaround for embedders:** run tests/realms that share a
   process with `--test-threads=1` (or otherwise serialize realm execution).
