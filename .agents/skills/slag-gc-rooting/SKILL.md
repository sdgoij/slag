---
name: slag-gc-rooting
description: Load when runtime/builtin code holds Slag GC values (`Value`, `Handle<T>`, `Gc<T>`) in Rust locals across an allocation, when a `--gc-stress` or nursery collection sweeps a value that was still live, or when the A2 write-barrier verifier reports an "old box holds a young reference the barrier never recorded". Covers the local-buffer rooting trap, `StressSuppress` (which must suppress the per-allocation *and* safe-point collections), why a `Vec<Value>` or a plain stack local is invisible without a `RootScope`, and how such a barrier "miss" is often a freed-and-recycled slot (a dangling `Value`), not a missing barrier.
---

# Slag GC rooting: the local-buffer trap

The GC is a mark-sweep heap reached only from precise roots: traced
structures, `RootScope` slots, the `JsError` throw-root table, pins, and
registered `RootSource` tables. The conservative native-stack scan is gone.
The collector does not see a `Vec<Value>` /
`Vec<Handle<T>>` / `Vec<Gc<T>>` on the Rust heap, nor a plain `let x: Value`
local: only those explicit roots are traced, so the elements are not retained.
Any collection that runs between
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

A stack local is **not** a root any more: a plain `let x: Value` / `let h:
Handle<T>` is as invisible as a `Vec` is. Every value a call site needs to
keep across an allocation — one local or a buffer — must be in a `RootScope`
(`root_value`/`root_box`/`root_slice`) or the refcounted `root_keep_alive`,
or reachable from a registered root source or pin.

## A fresh crux-created object is unrooted when the constructor returns

A `JsObject::*_create` helper opens its own `RootScope` while it builds the
object and defines its properties, but that scope drops at return. The
caller's `let value = Value::Object(helper(...))` is not a root. If the
runtime then calls anything that allocates before storing `value` somewhere
traced — for example `attach_arguments_iterator` defining a new symbol key,
which forks a child map — a `--gc-stress` collection sweeps the object and
anything only it reaches (its `ArgumentsSlots`, parameter map, accessor
closures). The stale getter later reads a recycled slot (seen 2026-12-18 as
an out-of-bounds interner lookup in `string.rs`). Root the value in a
`RootScope` right after the constructor returns and keep that scope alive
across the follow-up allocation/define.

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

## The value stack's tail above `len` is a dangling-reference pocket

`impl Trace for Vm` traces `stack` wholesale, i.e. `[0, len)`. A nested
compiled run carves its frame and working region as a segment above the
caller's top and truncates it afterwards with a bare `Vec::truncate` (see
`Vm::save_scratch_init`/`restore_scratch`), so **the slots just above `len` keep
the heap `Value`s that run wrote into them**. They are untraced, so a minor
collection can sweep those boxes and hand the slots to a young allocation.

Consequently the `resize(base + buf_len, Value::Undefined)` that every lane
does before running is **a write barrier for the untraced tail, not just
initialisation**. It is load-bearing: skipping it to re-expose slots that hold
`Undefined` from an earlier, deeper fill is unsound even though the bits are a
valid `Value` encoding — the encoding may name a swept-and-recycled box, and
tracing it is type confusion.

What follows for a change in this area:

- **Do not amortise the fill with an "initialized high-water" watermark.** A
  2026-12-05 attempt (measured 4% on richards, reverted) was exactly this: a
  monotonic depth remembered per allocation, re-exposed with `set_len`. It
  passes every GC mode because the hazard needs a sweep between two lane calls
  at the same depth — a latent use-after-free, not a crash.
- **Do not clear on truncate either**: that is the same writes the entry fill
  does, and the tail is precisely the region that needs them.
- The only sound ways to shrink the fill are to shrink `buf_len` itself (a
  body that never carves an inline callee frame does not need
  `JIT_INLINE_HEADROOM` + `JIT_STACK_SLACK`), or to make the collector treat the
  tail as a root — which is strictly more work.
- `push`-then-read is safe in the interpreter: a push writes the slot before it
  is traced, so it decodes a live value. The hazard is only re-exposing a slot
  *without* writing it.

## Tests that need a value to be *unreachable*

With precise roots, a value is unreachable as soon as no traced root names it:
a plain `let a = Gc::new(...)` (or a `Handle<T>`) local is not a root, so
`heap.collect(&[])` sweeps it with no `scrub_stack` or retry. If the test
opened a `RootScope` (or registered a root source) for the value, drop or
unregister it first. The old conservative-scan workarounds (`scrub_stack`,
retry with a fresh object) are obsolete and should not be reintroduced.

## Diagnosing

- Reproduce a single fixture: `sweep.exe built-ins --filter '<area>/<fixture>.js'
  --jobs 1 --batch 1 --timeout 15 --recheck-timeout 15 --gc-stress` (add
  `--jitless` to rule the JIT out).
- `--gc-stress` runs a major on every allocation *and* a minor at every safe
  point; both can sweep an unrooted local buffer under stress.
- The collection entry points are `Heap::collect*`/`collect_minor*`; there is
  no stack scan. The write barrier is `crux::heap::write_barrier` →
  `remember_if_young`.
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
