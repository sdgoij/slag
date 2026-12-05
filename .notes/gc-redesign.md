# GC redesign: precise roots first, then incremental mark-sweep

## Status (stages A-D landed)

Stage A (accounting/policy), B (precise roots, scan and `StressSuppress`
deleted), C (incremental marking **and a sliced sweep**) and D (geometric
size-class ladder) are all landed on `main`. Stage E (a moving young
generation) is explicitly not planned; `Handle<T>` is still a raw box pointer,
so nothing that moves may be introduced by accident. The remaining work is
stage E's measurement and any follow-up tuning, not new collector structure.

Stage A's accounting is completed too: `Trace::heap_size()` (with the vtable
entry) reports a payload's out-of-line bytes — `JsString`'s `Arc<[u16]>` buffer
and node flatten cache, a spilled property vector, dense-array and typed-array
buffers, `Vec`/`VecDeque`/`HashMap`/`String` capacities. `Heap::payload_bytes()`
sums it over live boxes and `Heap::heap_bytes()` is arena bytes plus that sum.
The host near-limit callback and `--max-old-space` both measure `heap_bytes`, so
a run whose live data (strings included) cannot fit under the ceiling now
terminates instead of growing the arena forever.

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

`rest-parameters-produce-an-array.js` was the next one, and is now **fixed**.
It hung only under `--gc-stress` (it passed under `--precise-roots` and
`--precise-roots --gc-verify`), and any body read of `a` spun or crashed
(`return a` segfaulted) while `function af(...a){}` passed. The cause was the
environment split: for a non-simple parameter list `function_declaration_
instantiation` creates `param_env` and `variable_env` as **Rust locals** and
only installs `param_env` on the running context *later*; neither is reachable
from `function_env` (the edge runs param -> function), so a `--gc-stress` major
during the param-binding loop or the arguments-object creation swept them and
every later binding read resolved through a dead environment. Rooting
`variable_env` (which traces its outer `param_env`) and `param_env` across the
setup fixed it; the audit sample is now 24 pass / 1 fail / 0 crash / 0 hang.
The last one was `statements/async-generator/dstr/...` never reaching
`$DONE` (an async-generator machinery miss); it reproduced with `--jitless`,
so it was not the JIT. It is fixed: the promise capability's object/record/pair
were held only in Rust locals while `promise_object_create`, the resolving-pair
construction, and the constructor all allocated; `complete_step` then called a
capability taken out of the generator state, and `call_async_generator` dropped
the instantiated context before registering the state. The same pass rooted
`get_iterator` (the `@@iterator` method, the iterator object, and its cached
`next`), the binding/assignment iterator records and their rest buffers,
`call_inner`'s callee/receiver/arguments, the object-literal method/init path
and `object_method`, and `set_function_name`'s name-boxing window.

That takes `statements/async-generator/dstr` from 2/186 to **186 pass, 0 fail,
0 crash** at `--batch 1` under `--precise-roots --gc-stress` (the batch-8 run
is load-sensitive, so count the batch-1 column). The second pass closed five
more shapes:

1. The harness's `class Test262Error`. `build_class`'s `proto` and `ctor`
   (and `ClassScope`'s environments) were plain locals across the constructor
   instantiation and property defines; `ClassBegin`'s class env was likewise
   unrooted across binding creation. Rooted in the four `class.rs` entry
   points, `build_class`, `setup_class_scope`, and `ir/cold.rs::ClassBegin`.
   Repro: `scratch/probe/classvar.js` (`class C { constructor(){this.v=1} }
   new C()`).
2. The caught value. `CatchBind` takes `thrown` out of the traced `Vm::thrown`
   slot and then creates the catch envs and binds the parameter; the JIT's
   `catch_bind` does the same. Both now root the taken value.
3. The mapped `arguments` object (`propertyHelper.js`'s `verifyProperty` uses
   `arguments`). `mapped_arguments_object_create` held the new object, its
   parameter map, and `func` across the getter/setter allocations, and built
   the getter and setter one after the other with only a Rust local between
   them. Rooted; `crash` is now zero.
4. The property-descriptor object. `crux::property::from_property_descriptor`
   built the object as a bare handle across its own property appends; the same
   shape was unrooted in the object-literal accessor path.
5. The accessor/method target object. `ir::object_accessor` and
   `ir::object_method` receive the literal object popped off the VM stack and
   then call `instantiate_accessor`/`instantiate_method`, which allocate before
   the closure exists; the object is now rooted before that call, and the
   closure across `MakeMethod`/`SetFunctionName`/the descriptor define. The
   get/set arms of `eval_object_literal` root the accessor the same way.

The six `obj-ptrn-rest-*` fixtures were the last block. `verifyProperty`
receives its descriptor from `Object.getOwnPropertyDescriptor`, and
`crux::property::from_property_descriptor` built the descriptor object as a
bare handle across its own property appends: the object was swept, the builtin
returned a recycled slot, and every check inside `verifyProperty` then read
`undefined` fields (the combined-harness probe showed `originalDesc.value`
changing from `1` at capture time to `undefined` at the checks). Rooting the
descriptor object fixed five of the six; the last, `obj-ptrn-rest-getter.js`,
was the accessor object being popped before `instantiate_accessor` in the
machine-literal path, so the getter was defined on a swept object and the
rest copy saw no `v`. Repros: `scratch/probe/rest_harness.js` and
`scratch/probe/rest_getter.js`, now green.

That closes the async-generator/dstr slice. It is not the whole audit: the
language/built-ins/annexB/intl402 areas, the corpus, and the wasm suites still
need the same measurement before the scan can be deleted.

First language-area sample (`language --sample 16`, 408 fixtures) started at
364 pass / 10 fail / 32 crash / 2 hang, and is now **406 pass, 0 fail, 0
crash, 2 hang**. The roots this took:

- Computed-key literal/class definitions: the `Object*Computed` arms of
  `ir/cold.rs` popped the literal object and then converted the key / added
  the closure before rooting it, and `class.rs` held the method/accessor/
  static-block closures across
  `set_private_environment`/`MakeMethod`/`SetFunctionName`.
- Async-function settlement: `call_async_function` roots its capability,
  context, and function env through the call; `settle_async_completion` roots
  the state's `promise`/`resolve`/`reject`/`context` (the completion path pops
  the running context first); the rejection reason is rooted across the reject
  dispatch. This fixed the `dflt-params-*` and direct-eval `arguments`
  crashers.
- The error instance. `error_construct` built the object as a bare handle
  across the message ToString, cause install, and stack capture. This was the
  `GcCell<PromiseData> -> JsObject` verifier miss: a swept rejection reason
  stored into the promise record.
- Construction inputs. `construct_inner` roots callee/new.target/args, and
  `perform_promise_then` roots the result capability and handlers across the
  job-callback allocations.
- Arithmetic operands. `Step::Binary`/`Unary`/`BinaryImm` root the popped
  operands (ToPrimitive/ToString run user code), and the general string concat
  roots each primitive, each UTF-16 text, and each box before the next one is
  built (the two-temporary `Handle::new(a), Handle::new(b)` pattern).

The only sample hangs are `comments/S7.4_A5.js` and `S7.4_A6.js`: 65,536
direct `eval`s with a distinct source each, so per-allocation collection puts
them past 15 s. Both pass under `--precise-roots` alone, so they are a
stress-mode performance result, not a root miss.

The first full language sweep (`--jobs 8 --batch 32 --timeout 15
--recheck-timeout 15 --gc-stress --precise-roots`, 23,726 fixtures) is
`17,787 pass / 1,460 fail / 3,810 crash / 669 hang`. The crash count is
inflated by batch deaths (one verifier panic kills the rest of its 32-fixture
batch), so read the failure window, not the raw number. The largest directory
clusters are `expressions/class` (2,418), `statements/for-await-of` (890),
`statements/class` (748), `expressions/async-generator` (161),
`statements/for-of` (142), `expressions/dynamic-import` (129),
`module-code/top-level-await` (121), and `expressions/assignment` (106). The
verifier's offender pairs are dominated by `EnvRecord -> Function` (100),
`Map -> JsObject` (79), `JsObject -> Function` (68), and
`GcCell<PromiseData> -> Function` (24), all with `recycled = true` — still the
same class of Rust local / container edge, now concentrated in class
construction and async iteration. The language area is therefore the next
long tail, not a green gate.

Within `expressions/class`, most of the 2,418 are batch collateral (for
example `accessor-name-static/computed-err-to-prop-key.js` passes alone). The
reproduced crashers are
`accessor-name-inst-computed-in.js` (`JsObject -> Function`,
`recycled = true`, fired from `instantiate_arrow` inside
`class_definition_evaluation_with_scope` — an old class prototype/constructor
holding a young swept function) and
`elements/async-gen-private-method/yield-star-async-next.js`
(`JsObject -> JsObject`);
`elements/async-gen-private-method/yield-promise-reject-next.js` runs but never
calls `$DONE`. Those are the next probes.

After those batch-dependent misses are rooted, the last step is removing the
conservative stack scan and `StressSuppress` (the user's "make it not
conservative"). Every offender found so far has been the same class — a Rust
local or container edge the precise-root conversion has not covered yet — so
the audit, not a redesign, is what closes the gap.

The two `expressions/class` probes are fixed. The `yield*` one
(`JsObject -> JsObject`) was the `then` value of a thenable: `promise_resolve`
read it, `enqueue_resolve_thenable_job` created the resolving functions, and
the fresh `resolve`/`reject` boxes recycled the unrooted `then`'s slot — so the
job called a *resolver* as `then` (observed as a two-argument dispatch into a
resolver). Rooting `promise`/`thenable`/`then` across
`create_resolving_functions` fixed it. The `yield-promise-reject-next` one was
the async-generator request capability: `%AsyncGeneratorPrototype%.next/return/
throw` held the capability as a Rust local across `iterator_result` and the
queue push, and `resume_from_await`/`create_iter_result_object` held the awaited
value across the result build. Rooting the capability in all three methods, the
awaited value in `resume_from_await`, and the value in
`create_iter_result_object` closed it. (Along the way `Function::create_builtin`
now roots its function across the `length`/`name` defines, `attach_await` roots
its first resume handler across the second's creation, and `promise_resolve`
roots `x` so a sweep cannot recycle the awaited value's slot into the new
promise and fake a self-resolution cycle.)

The `yield*` over a sync iterable then exposed the AsyncFromSyncIterator:
`async_from_sync_iterator` created the wrapper *before* rooting the record, so
`ordinary_object_create`'s map resolve swept it; `run_async_from_sync` held its
capability and record unrooted across the user `next`, and its continuation
built the `{value, done}` result as a bare local across two property defines.
All rooted. The same shape was below the VM: `ArraySpread`/`ArrayElement`/
`ArrayEnd`/`ArgsSpread` popped the half-built array and the iterable off the
stack and then ran the iterator, and their JIT twins (`array_spread`,
`spread_elements`, `args_spread`) kept the collected elements in a Rust-heap
`Vec` the collector cannot see; both now root the array, the iterable, the
record and each collected value.

The class cluster then went green: `expressions/class` is now
**4059 pass / 0 fail / 0 crash / 0 hang** at `--batch 6` under
`--gc-stress --precise-roots` (it was 2,418 offenders in the first full sweep).
The last 10 were all `$262.createRealm` fixtures, i.e. a *second* realm's
`InitializeHostDefinedRealm` running under per-allocation collection. Realm
install is a long run of `proto = create; ctor = create_builtin; define(proto)`,
where the constructor's allocation sweeps the not-yet-registered prototype
(`object`, `function`, `wasm::install_interface`, `temporal::install_constructor`,
`intl`, the error stack/subclass accessors, the typed-array kinds, and the
getter/setter pairs). Those are rooted, and a scripted pass added a
`RootScope` + `root_box` for every `*_proto`/constructor creator in
`builtins/*.rs` and `builtins/intl/*.rs`.

Three more shapes fell out of the failure window: `to_object`'s boxing arms
root the wrapper across the `BoxedPrimitive::BigInt(Handle::new(..))`
allocation (the BigInt/number mix fixtures); `fulfill_promise`/`reject_promise`
root the reaction list they `mem::take` across the resolve hook (the
`top-level-await` reaction capabilities); and `throw_machinery` /
`run_abrupt_inner` root the thrown value across the escaping for-of/destructure
close (which runs user code). `dynamic_import` also roots its capability across
specifier conversion and attribute validation.

Measurements after those fixes: `statements/async-generator/dstr` **186/186**;
`language --sample 16` **406 pass / 0 fail / 0 crash / 2 hang** (the two known
`comments/S7.4_A*` eval-throughput hangs); the full `language` sweep at
`--batch 8` is **23,476 pass / 48 fail / 194 crash / 8 hang** of 23,726 (was
17,787 pass / 1,460 fail / 3,810 crash / 669 hang). The crash count is still
batch-inflated: re-running the 242 failures at `--batch 1` gives 132 pass /
57 fail / 53 crash, i.e. **110 stress-specific failures** left in the whole
language area.

The larger class the window exposed is **thrown-value retention**, and it is
fixed with a mechanism rather than call-site roots. A `JsError` is `Clone` and
crosses allocating Rust `Result` frames before a host reads it, so a
`JsError` local is exactly the native-stack local precise roots remove. The fix
is a refcounted, collector-visible table (`crux::heap::root_throw_value` /
`unroot_throw_value`, traced by `pinned_roots` next to the `RootScope` slots):
`JsError::with_value`, its `Clone`, and its `Drop` register/release the value,
so a thrown value stays reachable until the last clone is dropped. It is a
no-op outside `--precise-roots`. That took the `assignment/dstr` and
`for-of/dstr` clusters (and the `for-await-of` siblings) green.

The failure window then named two more:

- **Async-function await**: `attach_await`'s full (object/thenable) path held
the intermediate promise and the first resume handler as Rust locals across the
handler allocations — this was the `module-code/top-level-await` stall ("module
evaluation did not settle"), fixed by rooting both. `AsyncForOfTest` and
`AsyncForOfBind` (`ir/cold.rs`) also popped the iterator result/value and ran
the `.done`/`.value` getters with the object only in a Rust local, and
`YieldStarInspect`/the yield\* throw/return inspects had the same shape.
- **`import()`**: the import step pops the specifier and options off the stack,
and `dynamic_import` allocated a capability before validating them, so a
`{with: null}` options object was recycled and the invalid-attribute rejection
never fired (`Promise for null was not rejected`). Rooted at `dynamic_import`
entry.

The remaining 110 are now zero. The dominant stall was an async generator's
`for await` whose element is a **generator object** (`for await (const v of
[g()])`): a request holds only its own promise, not the generator, so an
`ag().next()` whose result is dropped let the object be swept while the request
was pending. `AsyncGeneratorState` now traces the generator object itself while
it is running or has a request in flight (an idle generator still drops it, so
`reap_dead_generators` can reclaim the state). The rest of the last round:

- **`Promise.prototype.finally`**: the `then`/`catch`/thunk closures were
  reachable only through `promise_finally`, which holds their *state* by id but
  not the closure objects. The `.then` lookup swept them, and the recycled slots
  dispatched to another chain's `FinallyState` (a `finally` callback ran a later
  `.then` handler). Each closure is rooted as it is made.
- **Errored-module re-evaluation**: the `ModuleStatus::Evaluated` branch builds
  a fresh capability and rejects it; the promise was a bare local across the
  reject call. `complete_dynamic_import` likewise held the evaluation promise and
  its `then` method across allocations. `propagate_module_error` and
  `notify_async_parents_fulfilled` `mem::take` the parent list out of the traced
  field and then call into user code, so the taken list is rooted.
- **Wrapper objects born with a swept inner box**: `string_create`,
  `integer_indexed_object_create`, `proxy_object_create`, and the
  arguments/module-namespace creators allocated their slots box inside the
  wrapper's initializer, so the outer allocation could sweep the inner. Same
  shape in `update_legacy_statics` (a dozen `Value::String`s built before the
  realm stores them), `from_property_descriptor`, `plain_data_snapshot` (a
  String wrapper's indexed chars), and the module-namespace `@@toStringTag` push
  (a raw vector push that bypassed the barrier).
- **Iteration / destructuring / disposal**: `iter_result` and `array_from_list`
  in the String iterator; `for_binding_put` (the popped loop value and the
  per-iteration environment, both interpreter and tree-walker);
  `DestructureObjRest`; `make_suppressed_error`; and `dispose_env_resources`
  (its drained resource list and the growing completion).

Measurements with the diagnostics removed: the 110 batch-1 failures are
**110/110** pass. A full `language` sweep at `--batch 8 --jobs 8` is
**23,717 pass / 1 fail / 0 crash / 8 hang**; the single fail is
`statements/using/throws-suppressederror-if-multiple-errors-during-disposal.js`,
which is *not* a batch flake — it reproduces alone at roughly 40-50%, with
`--jitless` and `SLAG_OPT=0` too, and always passes with the conservative scan.
Narrowed further this session: the dispose methods *do* read the right errors
(the repro records `e1 === keep[0]` inside each `[Symbol.dispose]()`), yet the
folded `SuppressedError{error, suppressed}` comes out with `error`/`suppressed`
`undefined`, even when the three `MyError`s are additionally rooted through
`globalThis.keep`. So the loss is in the `function::call` throw → `JsError` →
`error_value`/`fold_disposal_error` plumbing (a bare `Completion`/`VmOutcome`
value crossing allocations under per-allocation collection), not a plain
unrooted local, and `make_suppressed_error` roots its inputs. `PendingDisposal`
traces its resources and completion, so the remaining window is on the abrupt
`throw_machinery`/disposal-error side. The 8 hangs are the two
known `comments/S7.4_A*` eval-throughput fixtures plus six `tco-*`/`S7.8.5_*`
recursion/regexp fixtures that all pass under `--precise-roots` alone —
stress-mode throughput, not a root miss, so the 15 s deadline is not raised.
Workspace tests, `clippy -D warnings` and `fmt --check` are clean.

The other areas — `built-ins`, `annexB`, `intl402`, the corpus, and the wasm
suites — still need the same measurement before the conservative scan and
`StressSuppress` can be deleted. A first `built-ins --sample 3` (192 fixtures)
is 183 pass / 1 fail / 2 crash / 6 hang, so built-ins does carry real misses
(e.g. `ShadowRealm/WrappedFunction` reports `EnvRecord -> Function`); the same
audit applies. The language area is the template: every offender was a Rust
local, a container edge, or a captured closure the precise-root conversion had
not covered yet.

Built-ins audit. The full sweep (`--batch 8 --jobs 8 --timeout 15 --gc-stress
--precise-roots`, 23,821 fixtures) is **23,673 pass / 31 fail / 55 crash /
62 hang**. The crash and hang columns are batch- and throughput-inflated;
rechecking the failure window at `--batch 1` leaves 42 fixtures (44 of the
rechecked list pass). Of those 42, **28 pass under `--jitless`** — i.e. they are
JIT-only — and **14 remain on the interpreter side** (10 distinct fixtures plus
four `--jitless` throughput hangs). The interpreter roots this took are all the
same class as the language area:

- `Array.prototype`: `concat`/`filter`/`map`/`slice`/`flat`/`flatMap`/`splice`
  root their species result and each copied value; `reduce`/`reduceRight` root
  the accumulator across the element read; and a primitive receiver's
  `to_object` wrapper (a fresh box only the Rust local names) is rooted by a
  `to_object_rooted` helper in every method. The callback-taking fixtures
  (`filter.call(false, …)`, `map.call(true, …)`, `indexOf.call("abc", …)`,
  `with.call(true, …)`, `concat.call(101)`) were reading a recycled wrapper.
- `Array.from`/`fromAsync`, the String/RegExp iterators, `Promise.race`/`any`/
  `try`/`withResolvers` (plus the keyed combinators' `settle`/result object),
  and `Object.fromEntries`/`getOwnPropertyDescriptors`/`assign`/`create`/
  `defineProperties` root their iterator records, capabilities, result objects,
  and per-entry values. `fromEntries` and `getOwnPropertyDescriptors` also root
  the primitive-argument wrapper across the result object's creation.
- `JSON.rawJSON`'s object and text, the stringify replacer wrapper and each
  replacer/toJSON result, and the per-property value.
- `TypedArray`: `map` roots its species result — a callback's fresh `arguments`
  object recycled the result's slot, so the per-element store wrote into the
  callback's `arguments` (`arguments[0]` read 0 for the first element and the
  test's third argument was not the array); `reduce`/`reduceRight` root the
  accumulator; `set` roots a primitive source's wrapper; `with` roots the
  coerced value and result; `setFromHex`/`setFromBase64` root the `{written,
  read}` result and the options object.
- The Proxy `defineProperty` trap roots the `FromPropertyDescriptor` object and
  key value across the trap call (an old target holding the recycled descriptor
  object was the `JsObject -> JsObject` verifier miss behind the `Object.freeze`
  / `Object.seal` / `Proxy.defineProperty` crashes).
- `ordinary_construct` roots the freshly constructed `this` until it lands in
  the frame slot (both the certified and the general path). A constructor whose
  body creates an `arguments` object before reading `this` let the collector
  recycle `this` into it; the species-constructor fixtures then saw the
  arguments object as the slice result and set its `length` to 0.

Remaining on the interpreter side: three ShadowRealm `evaluate` wrappers
(returning `undefined` / throwing across realms), two
`Iterator.prototype.chunks`/`windows` "generator already running" checks, two
`Temporal.Duration.prototype.total` exact-math NaN results, one
`AsyncDisposableStack.disposeAsync` crash, one `Proxy/revocable` crash, and one
`RegExp.prototype[@@split]` species constructor.

The JIT roots (fixed). `--jitless` cleared 28 of the batch-1 built-ins
failures, and those were exactly the optimizing tier: it lifts operands into
SSA registers, and a value held only in a register is invisible to a
precise collector. The old plan was to consume `Compiled::maps` (Cranelift
user stack maps) from a runtime root source, but that needs the machine code
to publish each safepoint's code offset and the frame's SP, because Cranelift
keys maps by return PC and a Rust helper cannot recover the caller's return
address portably. The maps were therefore produced but never consumed, and
turning them on changed no sweep number.

The fix keeps the mechanism simpler: the optimizing tier now spills every
**heap-typed value live across a safepoint** into a slot in the **traced**
working region (a segment of `vm.stack`), which `with_jit_run` already traces,
so no PC/SP consumer is needed at all. The slots sit above the operand/arg
scratch (`max_stack`) and above `JIT_STACK_SLACK`, are initialized to
`undefined` (always a valid `Value`), are written at each value's definition
and at each block parameter (before the loop-header GC probe, which can
collect), and are never cleared — a slot may name a value that is dead at a
later safepoint, which retains it but cannot free a live one. `stack_usage`
grows by the spill count, so `run_jit_body`/`run_jit_leaf` size (and the
value-stack guard checks) include it. Two further corrections: `Number` and
`Hole` are NaN-boxed **inline** (never heap pointers), so they are excluded
from the root set — spilling them cost ~9% on a numeric loop; and `is_safepoint`
is now conservative (every op except a provable register-only whitelist),
because a value live across an allocating helper *inside* one op's lowering
(`NewArray`'s `array_fast`, a member-read slow path) is not captured by the
old `Op::Call | Op::Intrinsic` set. The `Array.prototype.concat_small-typed-array`
fixture — which failed only with the optimizing tier and only under precise
roots — was exactly that shape: the concat result was live across the next
`NewArray`'s allocation and swept.

Measured: the full `built-ins` sweep at `--batch 8 --jobs 8 --gc-stress
--precise-roots` went from **23,673 pass / 31 fail / 55 crash / 62 hang** to
**23,745 pass / 6 fail / 0 crash / 70 hang** of 23,821 (after the script-boundary
and async-disposal fixes below). Rechecking the failure window at `--batch 1`
leaves **0 pass / 6 fail / 0 crash** of 6; the hang column is throughput-
inflated, and the numeric loop's `SLAG_OPT_ROOTS=0` A/B is within noise
(0.148 s vs 0.154 s; `objs` identical). The per-step tier already keeps operands
on the traced `vm.stack`, so it needed no change; a body that bails to it is
already precise.

The batch-1 residuals are precise-root misses (all pass with the conservative
scan), and the two biggest are fixed. **A script boundary collected its own
completion value.** `Agent::run_script_boundary` computes `result` and then, at
a quiescent point, calls `maybe_collect()` — but `result` is a Rust local, so a
heap completion (`$262.evalScript("(function(){})")` returns a function) was
invisible to precise roots and swept before the caller stored it, which is why
storing a value from a `$262.createRealm().evalScript(...)` into `globalThis.F`
left a dangling address. The boundary now roots the `Ok` completion across the
trigger (a thrown value is already rooted by `JsError`). That fixed
`Proxy/revocable/tco-fn-realm.js` (and the same-realm `evalScript` shapes).

**The async-disposal driver held the throw and the dispose promise unrooted.**
`settle_async_completion` rooted the state's promise/resolve/reject but not the
`Completion` itself, and `drive_async_disposal` held the dispose method's
returned promise and the resolved promise as Rust locals across
`promise_resolve`, the continuation build, and `perform_promise_then` — all of
which allocate. Under `--gc-stress` the thrown `MyError` was freed and the
promise then rejected with the dangling value (the `GcCell<PromiseData> ->
JsObject` panic). Rooting the completion in `settle_async_completion`, the
`result`/`promise` pair in `drive_async_disposal`, and the first continuation
closure in `make_async_disposal_continuations` cleared **all six**
`AsyncDisposableStack/prototype/disposeAsync/*` fixtures. Also fixed on the way:
`Iterator.prototype.chunks`/`windows` (`create_helper` built the helper object
while its `HelperState` was only a Rust local) and the `Proxy`/
`Proxy.revocable` construct path (target/handler rooted across `proxy_create`
and `materialize_deferred_own_value`).

The remaining `built-ins` tail at `--batch 1` is six fixtures, all non-crashing
precise-root misses and each a separate shape: the three
`ShadowRealm/prototype/evaluate/*` realm-identity fixtures (a `TypeError` from
the wrong realm; the wrapped-function pair reports `undefined is not a
function`), `RegExp/prototype/Symbol.split/species-ctor-ctor-non-obj.js`
(`RegExp exec called on an incompatible receiver`), and the two
`Temporal/Duration/prototype/total/precision-exact-mathematical-values-*`
fixtures (a NaN result — the handoff had called these non-root-miss, but they
pass with the scan, so they are root misses in Temporal's exact-math path too).
The `using` disposal flake in `language` (below) is a sibling of the async-
disposal cluster and is the last crash-free async tail.

`annexB` is green: 1,083 pass / 0 fail / 0 crash / 3 hang of 1,086 (the hangs
are the stress-mode throughput class).

`intl402` is now audited. The full sweep went from **2,753 / 213 / 394 / 5** to
**3,320-3,332 pass / 1 fail / 1 crash / 31-43 hang** of 3,365 (the hang column is
the formatting-under-per-allocation-stress throughput class and varies with
machine load; the pass column moves with it). The roots that took were the same
result-object shape at Intl scale:

- Every `resolvedOptions` builder (`NumberFormat`, `DateTimeFormat`,
  `DurationFormat`, `Collator`, `DisplayNames`, `ListFormat`, `PluralRules`,
  `RelativeTimeFormat`, `Segmenter`, `Locale.get*Info`) roots the options
  object for the whole build and each freshly boxed string across its define.
  The `str(...)` calls that build the next value allocate *before* the define
  closure roots it, so the options object has to be rooted outside the closure,
  not inside it.
- Every `formatToParts`/`formatRangeToParts` builder roots the parts array (a
  Rust `Vec`), each part object, and each part string; a per-iteration scope is
  not enough because the assembled part lands in the `Vec` unrooted.
- `supportedValuesOf`, `getCanonicalLocales`, `supportedLocalesOf` and
  `Locale.getCollations`/`getHourCycles`/`getNumberingSystems`/`getTimeZones`
  no longer collect a `Vec<Value>` first: a new
  `array_from_value_iter` roots each value as the array is built.
- `PluralRules`' `pluralCategories` array, the Segmenter `Segments`/Segment
  Iterator string slots (and their `iterator_result`, which must root its value
  *before* allocating the result object), and the legacy `[[FallbackSymbol]]`
  constructor chain root their fresh objects.

The residual is two fixtures: `DurationFormat/prototype/format/duration-out-of-range-3.js`
fails with and without precise roots (an engine range/BigInt bug, not a root
miss), and `Locale/proto-from-ctor-realm.js` is the cross-realm function/object
store shape above (`JsObject -> JsObject`, passes with the scan).

Next: the remaining precise-root clusters — (1) the `using`/SuppressedError
flake in the IR interpreter (the `AsyncDisposableStack` crash itself is fixed;
`PendingDisposal` traces its resources/completion, so the missed edge is now
narrower — likely the same-throw value or a disposal-error `Value` on the
abrupt `throw_machinery` path); (2) the second-realm intrinsics/constructor
path (`ShadowRealm`, `Locale/proto-from-ctor-realm`, `RegExp` species) —
separate from the now-fixed script-boundary completion; (3) the Temporal
exact-math NaN. Then the corpus and the wasm suites against the new
optimizing-tier spill, then delete the conservative scan and `StressSuppress`.
The scan's deletion is gated on those clusters, not on the JIT gap, which is
now closed.

**Stage B audit complete (this session).** The last four clusters are fixed and
every area is green under `--gc-stress --precise-roots`: **0 fail / 0 crash**,
with only the known per-allocation-stress throughput hangs left.

- **`ShadowRealm` construct swept its own instance.** `construct` created the
  instance, then called `initialize_host_defined_realm`, which installs a whole
  realm's intrinsics under per-allocation collection. The instance was a plain
  Rust local and its slot was recycled before `construct` returned it, so
  `realm.evaluate` read `undefined` from the recycled slot (the three
  `ShadowRealm/prototype/evaluate/*from-caller-realm` and
  `throws-error-from-ctor-realm` fixtures). Rooted in `shadow_realm.rs`.
- **`RegExp` construct / alloc.** `regexp_alloc` created the object and then
  defined `lastIndex` (the first define allocates the property vector) with the
  object unrooted; `regexp_construct` held the fresh object and the
  source/flags strings across `regexp_initialize`'s pattern compile. Both
  rooted, which cleared `RegExp/prototype/Symbol.split/species-ctor-ctor-non-obj`
  (`RegExp exec called on an incompatible receiver` = a recycled splitter).
- **Computed-member read kept a value across the key re-box.**
  `GetMemberComputedKeep` / `GetSuperComputedKeep` read the element, then
  re-boxed the converted key (`Value::String(Handle::new(lookup(id)))`) — an
  allocation — before pushing the read value. A typed-array BigInt read was
  recycled into the RHS (e.g. `-1n`) and the fused compound added the recycled
  slot to itself. Rooted the read value; also rooted the popped operands of
  `AssignMemberComputed`/`AssignSuper{Name,Computed}`/`AssignPrivate` and the
  cached `old`/new in `assign_member`/`assign_super_value` across the key
  conversion and the compound. That is what made the two
  `Temporal/Duration/prototype/total/precision-exact-mathematical-values-*`
  fixtures report `NaN` — their `nextDown` helper's `u64[0] += -1n`.
- **Catch binding held the folded throw unrooted.** The `using`/SuppressedError
  flake (`statements/using/throws-suppressederror-if-multiple-errors-during-
  disposal.js`, ~50%): `CatchBind`'s `thrown_roots` scope rooted only the
  *pre-disposal* throw, but the disposal driver replaces `self.thrown` with the
  folded `SuppressedError`; that folded value crossed the catch-env creation
  and parameter binding unrooted and was swept (verifier: `EnvRecord ->
  JsObject`, `recycled = true`), so the caught `e` was a recycled object with
  no `error`/`suppressed`. Rooting the post-disposal `thrown` fixes it.

Final measurements (`--batch 8 --jobs 8 --timeout 15 --recheck-timeout 15
--gc-stress --precise-roots`): `built-ins` **23,750 pass / 0 fail / 0 crash /
71 hang** of 23,821; `language` **23,718 / 0 / 0 / 8** of 23,726 (the `using`
flake is gone); `annexB` **1,083 / 0 / 0 / 3** of 1,086; `intl402` **3,325 / 0 /
0 / 40** of 3,365 (`DurationFormat/duration-out-of-range-3` is now green too).
The hang columns are the per-allocation-stress throughput class (the two
`comments/S7.4_A*` eval-throughput fixtures plus numeric/TypedArray/formatting
loops), not root misses. The corpus (`arrays`, `globals`, `app`, `builtins`)
runs clean under the audit; `calls` is throughput-bound. The wasm suites are
0 fail / 0 pending (`core` 20,662 + all proposal dirs; js-api 1,001 tests), the
workspace test suite, `clippy -D warnings` and `fmt --check` are clean, and the
temporary verifier diagnostics (`SLAG_VERIFY_DUMP` / `dump_offender`) are
removed.

That clears stage B's exit criterion (test262 + corpus + JIT e2e + weak tables
+ async all green under `--precise-roots`). The remaining stage-B *exit action*
— making precise roots the default, deleting the native-stack scan, and deleting
`StressSuppress` — was then attempted and is **not yet safe**, which is itself
an important result:

- A bulk removal of the ~57 `StressSuppress` windows (rooting each buffer as it
  is built) took `built-ins` from **0** to **~700 fail / ~580 crash** under
  `--gc-stress --precise-roots`. The suppressed windows are load-bearing, and —
  more importantly — removing them showed the green audit is **not exhaustive**:
  it passed partly because those windows hid misses and because the prevailing
  allocation layout kept some unrooted buffers accidentally reachable.
- Two concrete latent misses surfaced in code that had **no** suppression, so
  neither was a hidden window: `Set.prototype.intersection` / `difference` /
  `symmetricDifference` (a local `Vec<Option<Value>>` of iterated keys held
  across the `has`/iterator user calls) and `Intl.Locale.prototype.getCollations`
  (an array built from a live locale across an `Intl.Locale` construct, exposed
  once array-build allocation timing shifted). Both are ordinary precise-root
  misses the green run happened not to hit.

The suppressions were therefore **restored** (`StressSuppress` retained). Deleting
the scan and `StressSuppress` needs a broader root audit that also covers these
latent sites — a dedicated pass, not a mechanical conversion of the 57 windows.
Two conversions are kept because they are provably covered where a `RootScope`
cannot be used: `new_promise_capability`'s capture cell (a non-LIFO buffer,
rooted with the new refcounted `crux::heap::root_keep_alive` /
`unroot_keep_alive`) and `JsonParser`'s record tree (a `RootScope` field held
through the reviver's internalize walk). `root_slice` casts one slots borrow
over a whole slice for the array-builder paths.

**The audit is fully green under `--precise-roots` alone.** The scan-disabled
mode — the one the deletion actually needs — passes *every* fixture in all four
areas: built-ins 23,821, language 23,726, annexB 1,086, intl402 3,365, each
**0 fail / 0 crash / 0 hang**. That is the proof the conservative scan can be
deleted: with it off, no fixture depends on it at the normal (safe-point,
growth-paced) collection cadence.

The `--gc-stress --precise-roots` *deep* mode still hangs a handful of loop-heavy
fixtures, and that is inherent, not a bug: a full major after **every**
allocation is O(allocations x live) (~200 us/major measured; the 65k-iteration
`decodeURI/S15.1.3.1_A1.*` fixtures exceed 15 s). Bounding it needs incremental
marking (stage C), so a per-allocation collection is O(1) amortized. A stopgap
cadence (a major every `live/16` allocations) cut those to ~6 s and built-ins
hangs 66 -> 6, but it **exposes a real latent barrier bug that K = 1 masks**: an
old `GcCell<PromiseData>` holding a young `JsObject` the barrier never recorded,
which a safe-point minor sweeps once majors are sparse
(`statements/class/elements/*privatename-identifier*`). The per-allocation major
re-traces that child before a minor can run, which is why the thorough run never
sees it. Fixing that barrier write is a prerequisite for the cadence, so the
stress audit stays at K = 1 and its hangs are a documented throughput result,
not a correctness gate.

The current collector is a working stop-the-world mark-sweep with a
size-classed arena, but its *policy* is a pile of local heuristics, and its
*roots* are conservative. Both have to go. This note is the target, the
dependency order, and the exit criteria for each stage.

**Stage B lands: precise roots are the only mode.** The conservative
native-stack scan is deleted — `Heap::stack_bounds` (all four platform
variants), `scan_stack`/`scan_stack_young`, `collect_with_stack`,
`collect_minor_with_stack`, the `young_table` scratch, and the per-heap
`PRECISE_ROOTS` flag. Every collection is seeded from `pinned_roots`
alone: the `RootScope` slot stack, the throw-root table, the pins, and the
registered `RootSource` tables. `RootScope::new`/`root_value`/
`root_slice` and `root_throw_value` are unconditional (there is no audit
flag to disengage them), and `--precise-roots` is a compatibility no-op.
`scan_regions` is untouched: it reads explicitly registered memory regions
(a queued job's captured locals), not the native stack, and still uses
`live_sorted`/`young_slot`/`live_range` and the address-sorted arena walk.

Audit: the scan-disabled mode — the one the deletion needed — passes every
fixture in all four areas at the normal cadence (**0 fail / 0 crash / 0
hang**): built-ins 23,821, language 23,726, annexB 1,086, intl402 3,365.
Under the stricter `--gc-stress` (per-allocation) mode the same areas are
0 fail / 0 crash at `--batch 1`; the loop-heavy fixtures in that mode
exceed the 15 s deadline because a full major after every allocation is
O(allocations x live), which stage C's incremental marking removes. The
language and built-ins stress samples re-run here are green apart from the
documented 65k-iteration `decodeURI` throughput hangs.

Two precise-root misses surfaced only on the unit-test path, and both are
fixed:

- **Construct arguments.** `step_construct_from_args` detached the
  arguments into a Rust buffer (`args_buf` / `split_off`) before the leaf or
  certified lane allocated the instance, and the general lane's
  `StressSuppress` covered only its own branch. A `new C({ ... })` under
  per-allocation collection swept the literal before `this.x` stored it.
  One `RootScope` at the top of `step_construct_from_args` roots the callee
  and every argument for all lanes.
- **The value-stack guard.** The JIT entry's guard had been changed to
  `check_value_stack(info.stack_usage)` so the optimizing tier's spill
  slots are reserved, but a baseline body's `info.stack_usage` can be
  smaller than the interpreter's `ir.max_stack`; the JIT then wrote past
  `vm.stack` and corrupted adjacent heap (a throw inside a compiled
  `try`/`finally` surfaced as an out-of-bounds `try_stack.remove` in an
  unoptimized build). The guard is now
  `max(ir.max_stack, info.stack_usage)`.

`StressSuppress` is deliberately **retained** (its counter is the part of
`is_compiling()` that skips collections inside a window). The bulk-removal
experiment below measured ~700 failures under `--gc-stress`. Two latent
misses the green audit did not hit are now rooted: the `Set` combinators'
`Vec<Option<Value>>` of copied/iterated keys (`intersection`/`difference`/
`symmetricDifference`, which run `has`/iterator user code between pushes) and
the `Intl.Locale` array builders whose one-element `string_value` was boxed
before `array_create` allocated (`getCalendars`, `getCollations`,
`getHourCycles`, `getNumberingSystems`). With those fixed, neutralizing the
suppression gate exposed, on a `built-ins --sample 3 --gc-stress` run at
`--batch 1`, 7 fail / 2 crash. Rooting the constructor/iterator ownership
fixed all but three: the `Map`/`Set`/`WeakMap`/`WeakSet` constructors and
the map/set iterator creators held the fresh object only in a Rust local
across the side-table insert (`register_map`/`register_set`/
`register_weak_map`/`register_weak_set`/`register_map_iter`/
`register_set_iter`, none of which traces the object), and the tail-call
lanes copied their arguments into a Rust `Vec` before the callee setup
allocated. Remaining: `AsyncIteratorPrototype/Symbol.asyncDispose/
invokes-return` (a resume handler dispatched to its placeholder) and the two
`AsyncFromSyncIteratorPrototype/next/for-await-*-rejected-promise-close`
crashes, still the `EnvRecord -> EnvRecord` (`recycled = true`) barrier miss
collected during async-function resume frame setup (`dispatch_resume` ->
`reset` -> `setup_frame` -> `ContextStack::push`). A field probe shows the
holder and child are both `Declarative` envs, the child is a *live* young box
at a recycled address allocated just before the holder, and the holder is old:
the holder's edge names a slot that was freed and reused, so it is a dangling
environment edge rather than a fresh unremembered one. `Gc::new` initializes
the payload before the stress collection runs, so a create-time barrier is not
the miss; the next probe is which edge reaches the child (`outer` vs a shared
slot vs an `indirect` module binding) and what freed the original.

Validation for this landing: `cargo test --workspace`, `clippy -D warnings`
and `fmt --check` are clean; the four test262 areas and their stress samples
are green (the only stress hangs are the throughput class above).

**Stage B completes: `StressSuppress` is deleted.** Every window is now
converted to explicit roots instead of a collection gate. The two remaining
audit crashes were a dangling environment edge, not a create-time barrier:
`resume_state`/`call_async_function` hold the `AsyncFunctionState` only in a
Rust `Rc` until `attach_await` (or the resume table) registers it, and the
state owns the suspended Vm's block-scope environment chain. A collection in
that window swept a block env, and the saved `Vm.lexical_env`/`env_stack` then
named a recycled slot — the `EnvRecord -> EnvRecord` (`recycled = true`) miss.
Both entry points root the whole state across the run. The `asyncDispose`
fixture was the same class one level up: the builtin's `PromiseCapability` was
a bare local across the user `return` call and the promise allocations, so its
resolve box was swept and a later `settle_capability` called the recycled box
(the placeholder "async resume handler" error). `async_dispose` roots the
capability, the receiver and the resolved `return` method.

Every former suppression window now roots its buffer: the keyed-constructor
iterable helper (its iterator record, target, adder and each entry value — a
swept entry array made the array iterator's side-table lookup fail with
"Incompatible receiver"), the promise combinators' capabilities/handlers/
iterators, the string-method result buffers, the typed-array collectors,
the for-in key buffers, JSON.parse's text/reviver/root, and the module
link/evaluation/namespace walkers. `is_compiling()` is now only the
compile-time guard (the `steps` literal buffer), and the suppression counter,
struct and all call sites are gone.

Validation for the landing: `cargo test --workspace`, `clippy -D warnings`,
`fmt --check`; `built-ins --sample 8` (507 fixtures), `language --sample 16`
(408), `annexB --sample 16` and `intl402 --sample 8` all **0 fail / 0 crash**
under `--gc-stress --batch 1`, with only the known per-allocation-throughput
hangs; `language --sample 32` at the normal cadence is 751/751.

**Stage C lands: incremental marking.** The major mark is now a resumable
cycle. A cycle starts at a safe point when the growth threshold fires, and each
following safe point drains up to `MARK_SLICE_BUDGET` (32 768) marked boxes.
`Heap::collect_incremental` keeps the grey worklist, re-seeds the precise roots
at every slice (so a `RootScope`/pin/throw root registered mid-cycle is reached),
and finishes with the same `sweep_marked` the full collector uses (ephemeron
fixpoint, weak compaction, arena sweep). Two safety rules make it sound with the
existing barrier:

- a store during a cycle shades a white child whatever the target's colour;
- a box allocated during a cycle is shaded at allocation, which also covers a
  store that skips the barrier (the known young-value-into-old-cell shape).

Minors are disabled while a cycle is active (a minor could sweep a white young
box the major has not reached). A full collection (host `gc()`, stress mode)
*abandons* a cycle in flight, so it first clears every mark and grey bit: the
full mark skips a set bit without tracing its children, and a leftover grey from
the abandoned cycle would otherwise be swept while reachable. That reset is what
the sibling-context unit test caught. `--gc-stress` still takes the complete
stop-the-world path, so the root audit is unchanged.

**Stage D lands: size-class ladder + large-object reuse.** Free classes are the
same 16-byte ladder to 4096 and then geometric (8192, 16384, … 2 GiB). A box's
arena footprint is its class size (the header records it, so the arena walk
stays exact), and a slot from a geometric class is reused by any request in that
class. A large-box churn now recycles its chunk instead of bumping a new one per
box; a chunk with no live box is still released whole (with its free-list
entries purged). Unit tests cover the ladder and a 16-iteration 900 KB churn
staying within one extra 2 MiB of committed arena.

**Stage C completes: the major sweep is sliced too.** Marking was sliced at
landing but the sweep still ran as one O(live) step, so the finishing slice was
unbounded. `collect_incremental` now has a mark→sweep phase: once the worklist
drains, `begin_incremental_sweep` prunes the untraced caches (and runs the
weak-compaction hook, the one full O(live) step, only when a weak structure
exists), then `sweep_incremental_slice` walks `SWEEP_SLICE_BYTES` (16 MiB) of
arena chunks per safe point, accumulating the swept addresses and finishing
weak handles, the young cohort and chunk release on the last slice. Mark slices
call `reset_allocation_clock` (which clears only the allocation counter, not the
growth backoff) so the next slice waits for a fresh allocation budget instead of
firing at every loop back edge.

Two rules make a sweep that continues while the program runs sound:

- a box *allocated* after the mark finished was never shaded (the mark is off),
  so `note_alloc` tags it with the grey bit and the sweep treats grey as a
  survivor. The pre-cycle young cohort is **not** blanket-retained: the mark
  already classified it, so an unmarked pre-cycle young box is swept like any
  other white box (retaining it would pin chunks the sweep could release);
- the finishing slice promotes the whole live cohort (clearing mark, grey and
  young). Without this a box allocated into a chunk the cursor had already swept
  kept its young bit, a later minor reached it through a remembered edge and
  marked it but never swept it (it is not in `self.young`), and the stranded
  mark made the next major skip tracing its children. That is the splay
  corruption (`Key not found: undefined`), now covered by
  `a_box_born_during_the_sweep_survives_and_is_promoted`.

`maybe_collect` advances the in-flight cycle (instead of starting a minor) while
`marking_active() || sweeping_active()`, and only a completed cycle moves the
major's growth baseline. Minors stay disabled for the whole cycle, so a large
arena's sweep window accrues some nursery; the 16 MiB slice keeps that small
while the pause stays in single-digit milliseconds.

**The incremental mark must also trace the scope roots.** `collect_incremental`
re-seeded only the agent roots and never called `pinned_roots`, so a
`RootScope`/pin/root-source/throw root was invisible to an incremental major
while the full and minor paths reached it. A script boundary roots its
completion value in a `RootScope` and then triggers the major, so that value was
swept; the runtime unit tests share one thread heap, so a boundary major fires
only once enough tests have grown it — which is why
`typed_array::tests::uint8_hex_and_base64` failed only in the full run, and only
for a string long enough to hold an out-of-line buffer (an inline `Small` string
survives a swept payload until the slot is reused). The path now starts from
`pinned_roots(roots)`, and `an_incremental_major_traces_root_scope_slots`
guards it.

Measured (release, `javascript-zoo/bench/splay.js`): major pause max **4.3 ms**
(was **157 ms** with the unsliced sweep), peak arena **827 MB** against the
previous commit's 812 MB (+2%, the accrued nursery), and the final live set is
in the same range (2.3–2.6 M vs 2.6 M). Unit suite, `clippy -D warnings` and
`fmt --check` are clean; `built-ins --sample 8` is 507/507, `language --sample
16` is 408/408, `built-ins --sample 3 --gc-stress` is 186 pass / 0 fail / 0
crash with only the known `decodeURI` throughput hangs, and `--gc-verify` on
splay completes without an invariant break. Intermediate `major-sweep` rows
report `swept=0` on purpose so the exit summary does not double count; the
finishing `major` row carries the cycle's total, and `major-mark`/`major-sweep`
are new trace levels (`finish_gc_trace` treats any non-`minor` level as a
major).

**Throughput is at parity.** An interleaved A/B (min of 3, same session, both
binaries built the same way) against the parent commit `0fb1e41b` on the
eight V8-V7 rows put wall time within ±0.6% on richards, deltablue, crypto,
raytrace, earley-boyer and navier-stokes, splay −3.7% and regexp +3.8% (the
regexp row is its own score noise); the score deltas are the benchmarks' timing
noise, not a mechanism. The redesign moved no benchmark point: it bought the
bounded pause with the *same* total mark+sweep work as the unsliced collector,
just spread over safe points. On splay that work is ~40% of the wall time
(minors 394 ms, mark slices 374 ms, sweep slices 277 ms over ~2.6 s), and it is
memory-traffic-bound — a bigger nursery loses splay on its own latency row and
fewer majors means more peak memory, so there is no policy knob left that
improves throughput without breaking the pause/memory contract. The one wasted
step the slicing introduced — rebuilding the whole agent root set on every
*sweep* safe point, even though the sweep consumes no roots — is gone (the sweep
slice passes no roots and skips `pinned_roots`); it is strictly less work but
inside the ~1% measurement floor.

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
3. **Non-moving incremental mark-sweep.** Mark and sweep in bounded slices at
   existing safe points; a write barrier maintains the tricolor invariant, and a
   box allocated after the mark is tagged so the continuing sweep keeps it.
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
| compiled frames | traced working region (register values spilled at each safepoint) | unchanged — already precise |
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
under it. Precise roots are now the default and the scan is **deleted**
(see the landing note at the end of this section). `StressSuppress` and the
address-sorted arena remain: the former needs the exhaustive root audit of
the suppressed windows, the latter still backs the job-closure region scan.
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
