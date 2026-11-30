---
name: slag-gc-rooting
description: Load when runtime/builtin code holds Slag GC values (`Value`, `Handle<T>`, `Gc<T>`) in Rust locals across an allocation, when a `--gc-stress` or nursery collection sweeps a value that was still live, or when the A2 write-barrier verifier reports an "old box holds a young reference the barrier never recorded". Covers the local-buffer rooting trap, `StressSuppress` (which must suppress the per-allocation *and* safe-point collections), why a `Vec<Value>` on the Rust heap is invisible to the conservative stack scan, and how such a barrier "miss" is often a freed-and-recycled slot (a dangling `Value`), not a missing barrier.
---

# Slag GC rooting: the local-buffer trap

The GC is a mark-sweep heap reached from precise roots (every live `Agent`)
plus a conservative native-stack scan. Neither sees a `Vec<Value>` /
`Vec<Handle<T>>` / `Vec<Gc<T>>` on the Rust heap: the scan only sees the
`Vec`'s *pointer* on the stack, and a heap-buffer address is not a box
address, so the elements are not retained. Any collection that runs between
"the buffer is filled" and "the values are rooted by a traced structure"
will **sweep them**, and the stale `Value` bits are then a use-after-free
when read.

## The guard: `StressSuppress`

Open a window for the vulnerable region:

```rust
let _stress = crate::ir::StressSuppress::new();
```

- It bumps `ir::SUPPRESS_STRESS`; `ir::is_compiling()` is then `true`
  (`is_compiling() = COMPILING || SUPPRESS_STRESS > 0`).
- `crux::heap::maybe_stress_collect` (the per-allocation `--gc-stress`
  collector) skips while `is_compiling()`.
- `Agent::maybe_collect` (the safe-point trigger) **also** honours
  `is_compiling()` now, so the window suppresses the safe-point minor *and*
  major too. That gate is load-bearing: before it, a `StressSuppress` window
  only suppressed the per-allocation collector, so a loop reached through a
  `then`/iterator/comparator call inside the window could still trigger
  `maybe_collect` and sweep the window's buffers. **If you add a new
  collection trigger, it must check `is_compiling()`.**

The idiom is used by ~20 builtins that build a local buffer and then hand it
to a constructor (`array_from_values`, `json_parse`, `sort_indexed_properties`,
`group_by`, `promise_all_settled`, the disposable/atomics drains, …). Wrap the
*build and any user-code calls in between*, not just the final store.

An alternative to `StressSuppress` is to keep the value in a **stack local**
(a plain `let x: Value` / `let h: Handle<T>`), which the conservative scan
*does* see. `promise_all`/`promise_any`/`promise_race` are safe this way (one
closure in a local); `promise_all_settled` was not, because it pushed two
closures into a `Vec` and the second allocation swept the first. A `Vec` is
the trap; a stack local is not.

## The A2 verifier is a symptom, not always the diagnosis

`write-barrier miss: N old box(es) hold a young reference the barrier never
recorded` (`crates/crux/src/heap.rs::verify_barrier`) means an **old** box's
`trace` yields a **young** child and the box is not in the remembered set. The
usual cause is a genuinely missing `write_barrier`/`barrier_property` call.
But it can also be a **dangling `Value`**: the container legitimately held an
old value, that value's box was swept while still referenced (a local-buffer
rooting miss), and the slot was **recycled** by a young allocation — so the
container's stale bits now read young at the same address.

Distinguish them: if the child address was freed earlier this run, it is the
dangling/reuse case, not a missing barrier. A quick probe is a TLS
`HashSet<usize>` of swept addresses (filled in both sweeps) checked against
the offending child at the miss. The container being *unreachable* (dead
garbage the verifier still walks) is a separate, benign false positive.

## A young survivor subgraph is usually the workload, not a stale root

A minor that promotes most of its cohort draws the "some precise root never
lets go" diagnosis. Size the surviving subgraph against the workload's
allocation shape before hunting roots. Drain it per seed — `trace` on young
boxes, `trace_dirty` on old ones — and print the subgraph size: the 159 boxes of
one Octane splay `GeneratePayloadTree(5)` (31 branch objects, plus 32 leaves
each with its Array object, `ArraySlots` buffer and string) appeared verbatim as
`young=159` seeds,
and the largest seed's 27 681 was exactly the ~172 payloads the run had attached
to the live tree since the previous minor. Nothing was unreachable.

The tell for genuine garbage is the *other* generation. If old-gen live climbs
without a major and a teardown major then sweeps nearly all of it, the dead
weight is what was promoted while live and detached afterwards (a removed splay
node carries its whole ~160-box payload). No root is wrong in that case; the
reclaim *policy* is, and a latency-scored row may still prefer the deferral.

## A payload's `Drop` runs at teardown too, from a dried-out thread

`Heap::drop_live_boxes` walks the arena and runs every live box's `vtable.drop`
before the chunks are freed. That is the only way a `Gc<T>` that owns an
external resource releases it — `ArenaChunk` is a `Box<[u8]>`, so nothing else
runs a payload destructor — and until 2026-11-30 nothing did, so the v8
facade's host-memory `ArrayBuffer` leaked unless a *sweep* happened to run
first (`array_buffer::tests::a_buffer_over_host_memory_releases_it_when_the_isolate_goes`
passed or failed on collection timing).

A test for a resource-releasing payload therefore needs no collection at all:
allocate, drop the handle, drop the `HeapState`, and assert the release ran.
`a_live_payloads_destructor_runs_when_the_heap_goes` is the model.

**`DROP_MAY_RELEASE = false` only pays where the drop does per-box work.** The
constant makes the sweep call `drop_releases_heap()` instead of running
`drop_in_place`, so it is a win only when the derived drop is expensive —
`JsObject` qualified because its drop is a chain of empty field checks on a
~450-byte payload. Opting `JsString` out the same way was built and measured as
a null (2026-11-30, `navier-stokes`), because its derived drop is already just a
match on five variants and the predicate is the same match. Measure the drop
glue before copying the pattern.

The constant is also not a promise that no instance owns — `JsObject` opts out
while a spilled property vector, a built key index or reserved private elements
still own a buffer — so a container holding elements of an opted-out type must
ask the elements, not the constant. `InlineArray::drop_releases_heap` does, and
a `false` there leaks the element's buffer.

Two rules follow for anything a payload destructor touches:

- **It must not read or allocate in the heap.** `&mut Heap` is outstanding for
  the whole walk; `with_state` debug-asserts the rule.
- **Anything thread-local must use `try_with`.** The walk also runs at thread
  exit, when those slots are already destroyed, and a `.with` panics with
  `cannot access a Thread Local Storage value during or after destruction` —
  from `Drop`, which aborts the process. `Function::drop`, `JsObject::drop` and
  `crux::host::request_finalize` are all `try_with` for this reason; a dead id
  or a finalizer nobody will drain is the right outcome there.

## Tests that need a value to be *unreachable*

A unit test that asserts the collector took a value must make the value
unreachable, and the conservative scan makes that harder than it looks: it
reads every word of `[sp, high)`, so a stale word the test's `scrub_stack`
was too shallow to overwrite can keep the box alive on some stack layouts
(`.notes/host-object-gc.md` §5). The pattern is create the value in an
`#[inline(never)]` helper, `scrub_stack` the region below the caller, and
**retry with a fresh object**: a fresh address cannot be named by an earlier
attempt's stale word, so a loop that gives up on the first attempt is the
only part of this that is deterministic. Assert the exact verdict (the id
finalized once, `[1, 2]` in order, handle empty) on the attempt that swept.
`crates/runtime/src/api/mod.rs`'s `a_swept_host_object_finalizes_through_the_isolate`
and `a_second_pass_arrives_after_the_first_through_the_isolate` are the model;
an attempt that did not sweep is not a failure, it is the next iteration.
A test that does not retry flakes in CI instead. Do **not** "fix" it with
`--test-threads=1` — the failure is a stack-layout property of one process,
not parallelism.

## Diagnosing

- Reproduce a single fixture: `sweep.exe built-ins --filter '<area>/<fixture>.js'
  --jobs 1 --batch 1 --timeout 15 --recheck-timeout 15 --gc-stress` (add
  `--jitless` to rule the JIT out).
- `--gc-stress` runs a major on every allocation *and* a minor at every safe
  point; both can sweep an unrooted local buffer under stress.
- The four sweep entry points are `Heap::collect*`/`collect_minor*`; the
  conservative scan is `stack_bounds`/`scan_stack`, and the write barrier is
  `crux::heap::write_barrier` → `remember_if_young`.
- `crux::heap::value_box_is_young`, `was_freed`-style registries, and
  `for_each_live_box` (public, yields `(GcAny, name, size, edges)` with
  `GcAny::cast::<T>()`) are the tools for a field-level probe without adding
  permanent code.

## Validating a change here

Run the differential battery: `sweep.exe all --gc-stress` (0 fail / 0 crash,
`Promise/allSettled` clean), normal sweep at baseline, `--gc-verify` at
baseline; the CLI `--gc-stress` and `--nursery-stress` benches 12/12
`ok=true`; `cargo test --workspace`; clippy `-D warnings`. A `runtime`/`crux`
change also owes the wasm suites (`wasmtest run --strict <dir>` per proposal
dir — the core root and each proposal dir separately, they clash on cache
names — plus `wasmtest jsapi waspec/test/js-api`).

## Relationship to the other skills

- `slag-property-writes` — the store-side barrier and the interpreter-bumps /
  JIT-does-not generation split.
- `slag-dense-arrays` — the cursor-based `ArraySlots` trace and its dirty-slot
  bounding.
- `slag-conformance` — the sweep/triage workflow and binary freshness.
