# GC redesign: precise roots first, then incremental mark-sweep

## Status (stage B started)

- `crux::heap::RootScope` (with `root_value` / `root_box`) roots a box
  explicitly; `trace_root_scopes` feeds the slots into every collection
  through `pinned_roots`, so no collection path can miss them.
- `set_precise_roots` and `--precise-roots` disable the native-stack scan.
  It is an **audit mode**, not a supported production mode yet: a value held
  only in a Rust local is collectible under it.
- First audit result (`scratch/probe-roots.js`, debug): `--gc-stress` alone
  passes, `--precise-roots` alone passes, **together** they fail in the
  write-barrier verifier with `JsObject -> ArraySlots` — an array's box is
  reachable only from a Rust local in object construction. That is the first
  conversion target; the mode is working as intended.

The remainder of this note is the target and the dependency order.

Stage A progress: the byte-paced safe-point budget is 128 KiB (512 KiB
under-collected for the safe-point pacing probes), and the minor level now uses
the same bounded backoff as the major (`MINOR_GROWTH`, doubling to 8) instead
of a boolean latch — an empty minor used to turn minors off for the rest of the
script.

Stage B progress — the audit has found four missing roots so far:

1. `JsObject::array_create` held the `ArraySlots` handle across the JsObject
   allocation (the array was born pointing at a freed box).
2. `eval_array_literal` / `eval_object_literal` held the array/object and each
   element/property value across allocating calls.
3. `store_global_value` / `store_ident_value` / `put_value`'s environment arm
   held the stored value across a resolve that can create a property.

Still open after the first pass: `box.v = m(i)` / `globalThis.o = m(i)` in a loop failed
while a single store passed. That turned out to be the *verifier*, not the
collector: it judged every allocated old box, including unreachable dead
garbage, whose stale slot can legitimately name a recycled young address. The
verifier now computes reachability from the precise roots once and judges only
reachable containers. With that, the probe set and the `arrays` and `globals`
corpus categories pass under `--precise-roots --gc-stress`.

Roots added on the way (all in the interpreter's store funnels, where the value
is a Rust local across an allocating define): `assign_member`,
`assign_computed_plain`, the literal evaluators, `array_create`, and the
global/environment store paths. `RootScope` is *disengaged* unless
`--precise-roots` is on, so a scope on a hot path costs one thread-local read
in production and nothing else.

Next: run the audit over the rest of the corpus and test262, then delete the
scan and `StressSuppress`, then incremental marking.

Corpus audit (release, `--precise-roots --gc-stress`): `arrays` and `globals`
pass; `app`, `builtins`, `calls`, `objects` and `control` name more missing
roots, and they are a long tail rather than one bug — `Function -> EnvRecord`,
`Function -> JsObject`, `ArraySlots -> JsObject`, `JsObject -> Function`, and a
segfault in `control` (a use-after-free the verifier did not catch first). All
report `recycled = true`, so each is a Rust local swept before it was stored.
Roots added for this round: the `Map` prototype in `canonical_empty_map`, and
the value in `JsObject::set`, `create_data_property_key` and
`array_element_write`. Each remaining offender needs its own shrunk probe; the
corpus files are the source.

Function prototypes, found by shrinking `control/generator_loop.js`: both
`ensure_function_prototype` (the lazy plain-function path) and the eager
generator path hold the freshly created prototype object across
`make_constructor`, which defines `function.prototype` and
`prototype.constructor` and can allocate — rooted now. That fixes the plain
case (`Object.create(f.prototype)` with a dead `f` passes).

The generator case still failed, and the cause was the opposite of the first
guess: an id watch showed the **function box itself** was swept by a
`--gc-stress` major inside `register_function`, *before* the prototype existed.
`Function::new` is deliberately built before the shared-body compile (the
compiled body's literals root through the record), but nothing rooted the
function handle across the compile, the `length`/`name` defines, or the
generator prototype creation. The box was recycled, then `make_constructor` and
the property defines wrote into freed memory, and the prototype (also only
reachable through that dead function) was swept a collection later. The
`Map -> JsObject`/`Function -> JsObject` readings were *symptoms*: a map had
been created with a prototype handle whose box the missed root had freed.
`register_function` now holds the function in a `RootScope` for the rest of the
registration. `call_generator` additionally roots its callee, receiver,
arguments and the popped instantiation context (the execution stack was the
only thing rooting that environment, and it pops before `GeneratorState` takes
ownership). The generator probe (`function* c(){ yield 1; } var g = c(); g.next()`)
now passes, and `control`/`calls` no longer trip the verifier (only the
per-allocation audit's slowness remains).

`app/frame_render` then named `Function -> EnvRecord`, and had two causes, both
the same shape as the function-box miss. First, the setters that store a
function's raw/cell edges — `set_environment_edge` (a bare address),
`set_home_object_edge`, `set_resolver` — never called the write barrier, so a
box `Function::new` had already promoted could receive a young environment
without joining the remembered set, and a minor never walked the edge. They now
barrier (`heap::write_barrier_any` was added for the type-erased address form).
Second, a named function expression's *self-binding scope* is created in
`instantiate_function_expression` and passed to `register_function` as a Rust
argument; the `Function::new` collection inside registration swept it before
the edge stored it. `register_function` now roots its `environment` for the
whole registration, and `instantiate_function_expression` roots the returned
function and the scope across `create_immutable_binding`/`initialize_binding`.

The `ArraySlots -> JsObject` offender (`app/frame_render`, the `objects`
category) shrank to `for (r){ rows.push({fg:r}); }`. An id/free watch showed the
row object was **swept by a major before the push stored it**: the fused
object-literal create `object_fast_create` builds the object with
`ordinary_object_create` and then forks its shape with `get_or_create_child`,
which allocates a `Map` box. The object is a Rust local across that fork (and
the field adopts), so the `--gc-stress` collection there recycled it, and the
literal returned/adopted into a dead box. It is the same local-buffer trap one
layer below the VM stack. `object_fast_create` and `array_fast_create` now root
the fresh object/array and the value slice for the whole create. With that,
`app` (both JIT and `--jitless`) and every `objects` workload pass under
`--precise-roots --gc-stress`; the corpus-wide runs that still stop early are
stopping on the audit's per-allocation cost, not a verifier miss.

The `builtins` offender was `async_churn`'s promise record:
`JsObject -> GcCell<PromiseData>`. It shrank to two `await` calls. The promise
cell is created first, then `Self::with_kind` builds the promise object — and
*that* constructor resolves `canonical_empty_map`, which allocates a Map box on
a cache miss. The object struct (holding `ObjectKind::Promise(cell)`) is only a
stack value at that point, so the `--gc-stress` collection inside
`canonical_empty_map` recycled the cell and the promise object was born holding
a dead record. `with_kind` now roots its `kind` (and the prototype) across the
map resolution. Every `builtins` workload passes individually under
`--precise-roots --gc-stress`; a corpus-wide run still stops after
`async_churn`, but the same stop happens under `--gc-stress` alone, where this
round's changes are no-ops, so it is a pre-existing cross-file stress
interaction, not a barrier miss.

Corpus audit status (file-by-file, `--precise-roots --gc-stress`, release):
**all seven categories now run without a verifier miss** — `arrays`, `globals`,
`app`, `objects` (7/7), `builtins` (7/7), `calls` (7/7), `control` (5/5),
`opcost` (38/38), `strings` (5/5), `language` (3/3). The batch runner is still
impractical: each collection is O(live), so the loop rows hit the memwatch
deadline, and `--corpus builtins` stops after `async_churn` on a pre-existing
cross-file stress interaction (reproduced under `--gc-stress` alone, where the
precise-root changes are no-ops).

`sweep` now forwards `--precise-roots` (the harness sets
`Agent::set_precise_roots` on each fixture agent), so `sweep <area>
--precise-roots --gc-stress --gc-verify` is the test262 audit. A first
`language --sample 4 --filter '*array*'` run is 25/25 without precise roots but
20 pass / 3 crash / 1 fail / 1 hang with them, so test262 covers real gaps the
corpus did not. The crashes are **batch-dependent** —
`import/import-attributes/json-value-array.js` passes on its own and dies only
in a batch, the same composition sensitivity as the known TypedArray/reduce
flake — so reproducing one needs the batch's exact fixture list (`--list` with
`--print-fixtures` gives it). The reported pair there was
`JsObject -> Function`.

That pair localized to the **global object** (`id=1`, 109 own keys) and the key
`__join` — `test262/harness/propertyHelper.js`'s
`var __join = Function.prototype.call.bind(Array.prototype.join)`. The bound
function itself was the swept one, not the store: `bind` calls
`Function::bound_function_create`, whose own allocation collect promotes the
new bound function to **old** under `--gc-stress`, and then defines its
`length`/`name` (and reads the target's) while `bound` is only a Rust local.
The next major swept it and `bind` returned a dead handle, which the script
stored into the global — the global was merely where the miss was detected.
Rooting `bound` for the rest of `bind` fixes it; the sample goes 20 pass / 3
crash / 1 fail / 1 hang → **23 pass / 1 fail / 1 hang** and the crashes are
gone. Rooting the realm's global directly was tried and did not help (it was
the wrong box). The repro is `scratch/probe/l23.txt` (json-extensibility +
json-value).

Two remain in that sample. `rest-parameters-produce-an-array.js` hangs, but
**only under `--gc-stress`**: it passes under `--precise-roots` alone and under
`--precise-roots --gc-verify`, so it is a per-allocation-major window, not the
normal collection path. A 90s budget still spins, so it is a real loop and not
the audit's setup cost; an id/free probe showed the **bound rest array itself
was not the freed box** (it stayed live while a nearby id was swept), so the
body's `a` read may come from a different slot than the one `bind_rest_element`
filled. The call itself is fine (`function af(...a){}` passes), but **any read
of `a` in the body** spins or crashes (`a.length`, `a[0]`, `a.constructor` hang;
`return a` segfaults). A standalone `function af(...a){ return a.constructor
=== Array; } af(1)` passes (CLI), and rooting the array across
`bind_rest_element` in `iterator_binding_initialization` did **not** fix it (and
was reverted). The array is created by `array_from_values` under its own
`StressSuppress` and stored in `param_env` (`lexical_env -> variable_env ->
param_env -> function_env`), which the context trace covers, so the next probe
is whether the body's `a` read actually loads that slot (the compiled frame
path) or whether the loop is in a prototype/chain walk on a corrupted value. The other is `statements/async-generator/dstr/...` never
reaching `$DONE` (an async-generator machinery miss). Both reproduce with
`--jitless`, so neither is the JIT.

After those batch-dependent misses are rooted, the last step is removing the
conservative stack scan and `StressSuppress` (the user's "make it not
conservative"). Every offender found so far has been the same class — a Rust
local or container edge the precise-root conversion has not covered yet — so
the audit, not a redesign, is what closes the gap.

The current collector is a working stop-the-world mark-sweep with a
size-classed arena, but its *policy* is a pile of local heuristics, and its
*roots* are conservative. Both have to go. This note is the target, the
dependency order, and the exit criteria for each stage.

## Why the present design cannot be tuned into a good one

Three blind spots, each measured:

- **It does not know how much memory exists.** `JsString::Flat(Arc<[u16]>)`
  keeps the bytes outside the box. At 400 MB RSS the heap reported
  `bytes=4.8 MB`, `arena=13 MB`. `--max-old-space` is a no-op. Nothing can
  bound the heap.
- **It cannot bound a pause.** A major is a full stop-the-world mark: 270 ms
  at 2.5 M live boxes (~120 ns/box, memory-bound). The only lever was to stop
  running majors, which is how `v8-v7` (1 major / 689 minors) and `typescript`
  grew without bound.
- **It only reuses slots up to 4 KiB** (`free_index`), so larger boxes bump
  forever and a chunk is released only when *fully* dead.

And the root set is conservative, which is the constraint behind most of the
rest:

- the arena walk is kept address-sorted (`Heap::order`) solely because the
  stack scan binary-searches it;
- a stale stack word pins whatever it used to point at, so retention is
  over-approximated and `--gc-verify` must tolerate imprecision;
- `StressSuppress` / `is_compiling` exist because a compile holds unrooted
  handles in Rust locals the scan cannot see;
- **incremental marking is unsound with it** — the stack changes between
  slices, so a value can be created or moved onto the stack after the roots
  were scanned;
- **moving collections are impossible with it**, because a `Gc<T>` is a raw
  pointer and the scan only knows addresses.

Precise roots are therefore the prerequisite, not an optimization.

## Target

1. **Precise roots.** No stack scan. Every live reference is reachable from a
   traced structure, a `Handle<T>`, or a `RootScope`.
2. **Truthful byte accounting.** `Trace::heap_size()` reports out-of-line
   payload bytes; `heap_bytes = box bytes + payload bytes`; the heap limit is
   enforced against it.
3. **Non-moving incremental mark-sweep.** Mark in bounded slices at existing
   safe points; a write barrier maintains the tricolor invariant.
4. **Size-class ladder + large-object space.** Geometric classes past 4 KiB;
   boxes above the ladder release per object.
5. **Moving young generation — only after 1-4, and only if measured to pay.**
   Requires indirect handles (`Handle<T>` as a slot index rather than a raw
   pointer) so a move can update every reference. Do not start here.

## Root model

| holder | today | target |
|---|---|---|
| interpreter frame slots | traced (`Frame::trace`) | unchanged — already precise |
| interpreter value stack / active-run state | traced | unchanged |
| compiled frames | stack maps per body | unchanged — already precise |
| builtin / runtime Rust locals | conservative scan | `RootScope` + `Handle<T>` |
| JIT compile-time locals | `StressSuppress` | explicit roots |

The work is therefore concentrated in `crates/runtime/src/builtins/**` and
the helper paths, not in the VM. That is what makes it tractable.

Rules after this lands:

- a `Value`, `Gc<T>`, or `Handle<T>` local may not outlive an allocation or a
  safe point unless it is in a `RootScope` or is a `Handle<T>`;
- a scope's slots are traced as one root record, so a builtin pays one
  registration per scope, not per value;
- `Handle<T>` stays the cross-call form; `Value` stays `Copy` for slot and
  stack traffic (no per-value registration).

## Migration

Stages are ordered by dependency, not by size. Each has a mechanical exit
criterion; none is "looks fine".

**A. Accounting + policy (independent, do first).**
`Trace::heap_size()` + vtable entry; `box_bytes` / `payload_bytes`;
`--max-old-space` enforced; one allocation-paced policy (young byte target,
major at `live_after_last_major x growth`, growth adaptive on the swept
fraction); delete `MAJOR_DISABLED` / `MINOR_DISABLED` and the empty-sweep
special cases. Exit: the 400 x 1 MiB probe stays under ~32 MiB; `typescript`
and `v8-v7` bounded; `heap_bytes <= limit` invariant test.

**B. Precise roots (the foundation).**
Add `RootScope` (a traced slot buffer) and convert builtins to it. Add a
debug-only `--precise-roots` that *disables* the scan and opts the run into
`--gc-stress`-style aggressive collection, so every unrooted local crashes in
CI instead of surviving silently. Convert until the whole suite is green
under it. Then make precise the default, delete the scan, delete
`StressSuppress`, and drop the address-sorted arena requirement.
Exit: test262 (language/built-ins/annexB/intl402), the corpus, JIT e2e, weak
tables, and the async suite green under `--precise-roots`.

**C. Incremental marking (needs B).**
Tricolor state on the existing mark bit; grey worklist; the write barrier
shades a white value stored into a black object; a marking cycle drains a
step budget per safe point and finishes with the sweep. Roots are exact, so
no stack snapshot is needed and there is no floating garbage from stale
words. Exit: splay's major pause bounded by `slices x budget` while peak RSS
does not regress; `--gc-stress` and `--gc-verify` still green.

**D. Ladder + LOS (independent, can run beside B).**
Free classes 16, 32, 48 ... 4096, 8192, 16384 ...; multi-chunk boxes get a
per-object release path. Exit: `arena` stops growing on a large-box churn
probe; chunk count bounded by live bytes / chunk size.

**E. Moving young generation (gated).**
Only if C and D leave fragmentation or young-promotion cost dominant.
Requires indirect handles and updating rooted slots on move. Not planned as
part of this effort; recorded so nobody starts it by accident.

## Invariants and guards

- `heap_bytes <= limit`; `peak <= live x growth + floor`.
- A run with growing `live` cannot report `majors=0`.
- The big-box probe stays under ~32 MiB; the 1 MiB-string cohort arms a
  collection.
- Major pause <= slice budget; no unbounded sweep on one collection.
- `--precise-roots` is a CI job, not a local convenience: an unrooted local
  must be a hard failure, not a rare crash.

## Do not

- Do not move objects before E — `Gc<T>` is a raw pointer and every Rust
  local would be stale.
- Do not keep the conservative scan "just in case" after B. It is the reason
  incremental marking is unsound; a fallback mode hides the bugs the audit
  exists to find.
- Do not retune the growth factors as a substitute for C. The memory-versus-
  pause tradeoff we measured on splay is what incremental marking removes.
