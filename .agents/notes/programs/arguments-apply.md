# The arguments/apply program: stop building the arguments object a body only forwards

- Date: 2026-12-28
- Status: **Closed 2026-12-28 — target met.** Phase 1 landed 2026-12-28 — 1.1+1.2 (rt22 +10.8% median vs rt21), 1.3+1.4 (flat within noise). Phase 2 landed 2026-12-28 — 2A (deferred state, `CallArgs`, `Step::DeferArguments`, JIT live-record fix; rt24 +3.9% median vs rt23), 2B (compiler classification + `ApplyKind::OwnArguments` elision; rt25 +26.6% median vs rt24, wall 4.2 s -> 3.1 s). Program total, same-session rt21 vs rt25 (3 rounds): median 1023 -> 1307 (+27.8%), mean 993 -> 1274.7 (+28.4%); arguments-lifecycle profile share 15.1% -> below 0.2% per symbol.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `baa9810b` (`main`); baseline binary `/root/slag-re-rt21`.
- Supersedes: the "Mapped arguments + apply path on raytrace" referee entry of [`core-runtime.md`](core-runtime.md), which recorded 45.9% at `b3a7b5c2` and left the target at <= 10%. This program owns the remaining 15.1% and the mechanism that produces it.

## 0. The thesis

Raytrace defines its prototype factory as
`Class.create = function() { return function() { this.initialize.apply(this, arguments); } }`.
Every constructed object runs that wrapper: a sloppy, zero-formal function whose
only statement forwards `arguments` to `Function.prototype.apply`. Per call the
engine builds a mapped arguments object (board its shared shape, boxes an
`ArgumentsSlots` cell, write-barriers every value, forks the map to define
`@@iterator` after looking the well-known symbol up by name), records it on the
execution context, and `apply` reads it back on the next step through
`arguments_fast_read` / `arguments_fast_extend_read`. Nothing ever observes the
object: it is created only to be consumed by `apply` and dies immediately.

That is not a tuning problem. It is a per-call allocation and half a dozen
shape/barrier/define operations whose only user is the next frame. The fix is
structural: make the object cheap in phase 1 and stop creating it at all when
the compiler can prove the body only forwards it in phase 2.

The same shape (a function that owns `arguments` and never looks at it as an
object) is a standard JS wrapper idiom, and V8 answers it the same way:
arguments-object elision / lazy materialization with a stack-frame
materializer for the legacy accessor.

## 1. Target

- **Primary metric**: the Octane `raytrace` row on the VM (interleaved rounds
  against `/root/slag-re-rt21`). Phase 0: score median 874 (866..878), wall
  4.16 s; node 103,746 (2.03 s), gap 118.7x.
- **Program target**: `raytrace` **>= +8% score** (874 -> >= 944) and the
  arguments-lifecycle profile share **<= 5%** (from 15.1%).
- **Never worse**: no scored row below its phase-0 value at a phase boundary;
  corpus differential `mismatches=0` across jit / register / jitless / node;
  test262 language / built-ins / annexB / intl402 0 fail / 0 crash / 0 hang;
  `just gc-stress`; `cargo test --locked --workspace`; fmt / clippy / deny;
  docs in the same commit.
- **Not a target**: the other Octane rows (the wrapper shape is raytrace's), the
  `regexp` row, a new tier, or a general escape-analysis framework.

**Mechanism referees** (frame-pointer profile of `raytrace` at rt20,
`/root/slag-re-rt20fp`, 7,658 samples over 8 runs, 25 s window):

| Referee (inclusive unless marked self) | rt20 | Target |
|---|---:|---:|
| `create_mapped_arguments_object_atoms` + `create_unmapped_arguments_object` (creation) | 12.5% | <= 5% |
| `do_call_apply` arguments read (`arguments_fast_read` 2.13 + `extend` 0.35 + `length` 0.26) | 2.6% | <= 0.5% |
| Arguments object lifecycle total (creation + apply read + GC overlap) | 15.1% | <= 5% |
| `adopt_arguments_fields` (self 2.29, inclusive 3.42) | 3.42% | <= 1% |
| `attach_arguments_iterator` (well_known 0.60, define_fresh 0.31, child map 0.40) | 3.15% | 0% |
| `Gc<ArgumentsSlots>::new` (self 1.20) + `drop_glue<Vec<ArgumentBinding>>` 0.85 | 2.1% | <= 0.5% |

## 2. Measured baseline (2026-12-28, HEAD `baa9810b`, VM)

### 2.1 Row

| binary | scores | median | wall (median) |
|---|---|---:|---:|
| slag `rt21` | 874 / 866 / 878 | 874 | 4.16 s (4.16 / 4.26 / 4.17) |
| node v24.24.0 | 104190 / 103746 / 102710 | 103746 | 2.03 s |

Gap: 118.7x. Command: `cd /root/zoo/bench && <bin> --test262-object --test262-agent raytrace.js`.

### 2.2 Profile breakdown

| symbol | inclusive | self | called from |
|---|---:|---:|---|
| `create_mapped_arguments_object_atoms` | 11.97% | 0.39% | `Step::CreateArguments` (cold) and the JIT `create_arguments` helper |
| `mapped_arguments_object_build` | 7.86% | 0.85% | `create_atoms` |
| `adopt_arguments_fields` | 3.42% | 2.29% | `mapped_arguments_object_build` |
| `attach_arguments_iterator` | 3.15% | — | `finish_arguments_object` |
| - `well_known("iterator")` / `well_known_slot` | — | 0.60% | string list scan + heap cell |
| - `fresh_arguments_data_define` | — | 0.31% | define on the fresh object |
| - `Map::get_or_create_child_ref` | — | 0.40% | @@iterator map fork |
| `Gc<ArgumentsSlots>::new` | 1.27% | 1.20% | `mapped_arguments_object_build` |
| `RootScope::root_value` | 0.99% | — | `build` + `finish_arguments_object` |
| `drop_glue<Vec<ArgumentBinding>>` | 0.85% | — | box drop when the object is swept |
| `remember_if_young` (write barrier) | 1.45% | — | 0.77% from `adopt_arguments_fields` |
| `canonical_empty_map_of_kind` (arguments build share) | — | 0.35% | `canonical_arguments_empty_map` |
| `do_call_apply` | 17.41% | 1.03% | `Step::CallApply` slow path (arguments objects are not the JIT's dense-Array fill) |
| - `arguments_fast_read` | 2.13% | 0.85% | layout validation, `Map::find` per element |
| - `arguments_fast_extend_read` | 0.35% | — | value append |
| - `arguments_fast_length` | 0.26% | — | length read |
| `Map::find` (overall) | 1.85% | — | |

Sampling shares are self-time unless marked inclusive; huge single-instruction
values in `movups`/`movdqu` are copy-attribution smears and were not used.

### 2.3 The trigger, per call

For `function() { this.initialize.apply(this, arguments); }` (sloppy, zero
formals, `observes_arguments` true):

1. `Step::CreateArguments { slot, mapped: Some(formals) }` at body entry
   (`crates/runtime/src/ir/compile.rs` entry emission) runs
   `create_mapped_arguments_object_atoms` —
   - `mapped_arguments_object_create_atoms` scans `formals` (empty for the
     wrapper) and calls `mapped_arguments_object_build` (`crates/crux/src/object.rs`);
   - `build` roots prototype/func/env/slots/obj, allocates `Gc<ArgumentsSlots>`,
     gets `canonical_arguments_empty_map(prototype)`, creates the object in
     place, calls `adopt_arguments_fields(args, func)` — which hits the cached
     `(mapped, count)` arguments shape, write-barriers `count` args + `length` +
     `callee`, writes the inline fields, sets the map and `props_deferred`,
     bumps the named version;
   - `finish_arguments_object` opens another `RootScope` and calls
     `attach_arguments_iterator`: `crux::symbol::well_known("iterator")`
     (linear string scan + heap-cell RefCell), then `fresh_arguments_data_define`
     which forks the map to add the symbol descriptor;
   - `Step::CreateArguments` records the object on the running execution
     context (`context.arguments_object`), for the legacy
     `Function.prototype.arguments` accessor.
2. `this.initialize.apply(this, arguments)` compiles to the member read of
   `apply` plus `Step::CallApply { argc: 2, kind: Apply }`
   (`crates/runtime/src/ir/compile.rs::try_compile_apply_call`). The JIT's
   `CallApply` fast path (`crates/jit/src/compiler.rs`) only fills a dense
   Array (`apply_args_fill`, `crates/runtime/src/jit.rs`); the arguments object
   falls to the `call_apply` helper -> `Vm::do_call_apply`
   (`crates/runtime/src/ir/vm.rs`), which takes the
   `ObjectKind::Arguments` branch (`slots.bindings.is_empty()`) ->
   `arguments_fast_read` -> `arguments_fast_extend_read`, then `do_call_fast`.

The wrapper is compiled (the `create_arguments` JIT helper is what reaches the
runtime creation in the profile), and the same `Step::CreateArguments` /
`Step::CallApply` pair backs the interpreter and register tiers, so the step
changes cover every tier.

## 3. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|-------|--------|---------|----------|-------------|
| 0 | Baseline | row, profile, trigger (this doc) | raytrace row; §2.2 shares | — | recorded; rt21 stays as the referee binary |
| 1 | One-step arguments object | @@iterator inside the shared `(mapped, count)` shape with the realm's `%Array.prototype.values%` value passed by the runtime; direct well-known iterator accessor; canonical shared empty-bindings `ArgumentsSlots` cell; trimmed root scopes | creation share; raytrace row | creation 12.5% -> <= 7%; row +3..5% | phase end: no row below phase-0; creation share still > 9% -> stop and reconsider |
| 2 | Forwarding elision | compiler classifies a body whose only `arguments` reference is the argArray operand of `.apply`; a dedicated step forwards the activation's own argument list when the resolved method is the intrinsic `apply` and the callee is callable; the slow path materializes the arguments object on demand; legacy `.arguments` observation stays exact | creation + apply-read share; raytrace row | creation -> 0, apply read -> 0; cumulative +8..10% | legacy exactness needs a per-call allocation -> drop phase 2, keep phase 1 |

No phase 3: the apply-read trim (`arguments_fast_read` 2.13%) rides on phase 1/2
and has no independent target.

## 4. Slices

### Phase 1 — cheaper construction (no semantic change on any path that creates an arguments object)

1.1 **@@iterator in the shared arguments shape.**
`adopt_arguments_fields` (`crates/crux/src/object.rs`) caches one shape per
`(mapped, count)` on the canonical Arguments empty map. Include the
`@@iterator` descriptor (configurable true, enumerable false, writable true) in
that shape after `length` (and after `callee` when mapped), and write the
iterator value as the last inline field in `adopt_arguments_fields`. The runtime
already resolves `%Array.prototype.values%` in `attach_arguments_iterator`
(`crates/runtime/src/function.rs`); pass it into the creation entry point instead
of defining after the fact, so `attach_arguments_iterator` becomes a no-op on the
adopted path (it stays as the fallback when the shape does not fit
`INLINE_FIELDS`). Attributes must match spec 10.4.4.2 step 25 / 10.4.4.9 step 6.
`arguments_fast_state` already accepts the `callee` + `@@iterator` tail
(`mapped` tail_len 1..=2, `unmapped` tail_len 0..=1) and expects the iterator
last, so the read path stays valid. Saves the whole `attach_arguments_iterator`
3.15% (define, map fork, symbol lookup).

1.2 **Direct well-known iterator accessor.**
`crux::symbol::well_known("iterator")` takes the string-list scan plus
`with_heap_cell` and a `RefCell` borrow on every call (self 0.60%). Add a
dedicated `symbol::iterator()` (a const slot index, no name scan) or cache the
handle in the runtime's realm intrinsics; use it in `attach_arguments_iterator`
and the 1.1 shape setup.

**Landed 1.1 + 1.2 (2026-12-28, `perf.md` entry):** iterator in the cached
shape, runtime-supplied value, adoption flag, `symbol::iterator()`; raytrace
rt21 -> rt22 +10.8% median (4 rounds, 4/4 pairs), corpus `mismatches=0`.

1.3 **Canonical shared empty-bindings `ArgumentsSlots`.**
When `bindings` is empty the `env` edge is dead (the mapped binding hook only
reads it through `bindings`), and the unmapped form never has bindings. Keep two
canonical immutable cells per heap (`mapped-empty`, `unmapped-empty`, with
`env: None`) rooted with the heap cell table, and hand those to
`mapped_arguments_object_build` / `unmapped_arguments_object_create` instead of
allocating a fresh `Gc<ArgumentsSlots>`. Verify: `detach_binding` cannot run on
an empty list; `Trace for ArgumentsSlots` for the shared cells; snapshot restore
keeps its own binding-carrying cell. Saves `Gc::new` 1.27% + the box drop 0.85%.
Also stop building the `seen`/`bindings` `Vec`s in `_create_atoms` when
`formals` is empty (the wrapper) — no change in observable semantics.

1.4 **Root-scope trim.**
`mapped_arguments_object_build` roots prototype/func/env/slots/obj/bindings and
`finish_arguments_object` roots the object again across the @@iterator join. With
1.1 the join is a field write inside `build`; keep one scope for the allocating
steps, not two.

**Landed 1.3 + 1.4 (2026-12-28, `perf.md` entry):** shared canonical empty
`ArgumentsSlots` on the canonical map (traced), owned cell only with bindings,
empty-formals scan skipped, build roots trimmed; raytrace rt23 vs rt22 flat
within noise (+1.2% mean, -0.5% median, 4 interleaved rounds), corpus
`mismatches=0`.

### Phase 2 — stop building the object the body only forwards

2.1 **Classification.** In the compile-time analysis beside `observes_arguments`
(`crates/runtime/src/ir/compile.rs`), a body qualifies when every reference to
`arguments` is exactly the argArray operand of a `.apply` call on a member
expression (the shape `try_compile_apply_call` already recognizes), and nothing
else in the body mentions `arguments`: no `arguments[i]`, `arguments.length`,
`arguments.callee`, `typeof arguments`, assignment/delete, member read of
`.arguments`, spread `...arguments`, nested closure mention (the walker already
descends into arrows that inherit the binding — qualification requires none),
direct `eval`, `with`, or a parameter/`var`/function named `arguments`.
Disqualified bodies keep today's `CreateArguments`.

2.2 **IR step.** Emit a dedicated step (an `ApplyKind` extension or
`Step::CallApplyOwnArguments`) for the qualified call site. It carries the
arguments slot identity so the fast path can forward the activation's own
argument list (`Vm::call_args` / the JIT's arg buffer) instead of reading an
object. Fast path: resolved method is the realm's intrinsic `apply`, callee is
callable — build the direct-call layout from the activation's args exactly as
the dense-Array branch of `do_call_apply` does. Slow path (shadowed `apply`,
non-callable callee): materialize the arguments object at that point with the
existing mapped/unmapped creation (the activation's args are still in hand) and
run the resolved function with it, so a shadowing `apply` receives a real mapped
arguments object.

2.3 **Equivalence.** The arguments object's indices are own data properties
0..len-1 in order holding the passed values, so
`CreateListFromArrayLike(arguments)` is exactly the passed values in order. No
other property (`length`, `callee`, `@@iterator`) is reached. Mapped aliasing
with formals is irrelevant: the callee receives the values, not the object, and
the object is unobservable by qualification.

2.4 **Legacy `Function.prototype.arguments` (the design gate).** With creation
skipped, the activation's context would record no arguments object and the
legacy getter (`agent::activation_arguments` -> `builtins::function::
running_arguments`) would return null where today it returns the object. Resolve
this before landing 2.2, with no per-call allocation:
- (a) context records a deferred marker and the getter materializes from the
  activation's frame args (requires an arg slice the getter can reach for both
  the VM and the JIT frame — investigate; the VM owns its value stack per
  activation, the JIT frame holds its own arg region);
- (b) if no sound cheap hook exists, narrow the elision to bodies the legacy
  accessor cannot reach — note this excludes sloppy zero-formal wrappers
  (`legacy_eligible` requires sloppy), so it does not solve the target; then
  drop phase 2 and keep phase 1;
- (c) never accept an approximation (first-observation null, or dropping the
  recorded object): the engine's own test
  `arguments.callee.arguments === arguments` and spec fidelity forbid it.
The engine's `legacy_eligible` restricts the accessor to sloppy non-method,
non-async, non-generator functions; that is the wrapper class, so this is not
avoidable by tier.

**Landed 2B (2026-12-28, `perf.md` entry):** `deferred_arguments_qualified` classification (all `arguments` uses are `X.apply(thisArg, arguments)` sites; no shadowing/eval/with/member-read/arrow capture/async-or-generator; mapped bodies assign no formal), `Step::DeferArguments` at entry, `Step::CallApply { kind: OwnArguments }` without compiling the `arguments` operand, VM forwarding from `call_args` (or from the materialized object after the legacy accessor), `ensure_activation_arguments` for a shadowed `apply`, JIT `CallApply` helper kind 2. Raytrace rt25 vs rt24 +26.6% median; program target met and closed.

**Landed 2A (2026-12-28, `perf.md` entry):** `ArgumentsState { Unset, Live, Deferred(CallArgs) }` on the execution context, `CallArgs = Option<Rc<[Value]>>` shared by `Vm::call_args`/`InlineCallFrame`, `Step::DeferArguments` (cold + JIT helper) recording the deferred state, `materialize_deferred_arguments` in `activation_arguments`, JIT `create_arguments` now records `Live`; nothing emits `DeferArguments` in production yet (slice 2B). Raytrace rt24 vs rt23 +3.9% median.

**Design memo (2026-12-28, read-only analysis; answers the gate).**
- `Step::CreateArguments` runs in the VM interpreter (`cold.rs`) and via the JIT
  helper (`runtime/src/jit.rs::create_arguments`); the register tier does not
  lower it. Both read `Vm::call_args`; the JIT helper does NOT record
  `context.arguments_object` today (an existing asymmetry with `cold.rs`).
- Every ordinary call pushes an `ExecutionContext`; leaf-inlined calls push
  none. `Vm::call_args` is a per-Vm `Vec<Value>` copied at entry when the scope
  has an `arguments_slot` (already paid today). Same-Vm nested activations park
  the caller's args in `InlineCallFrame.call_args`; some Rust-local save/restore
  windows (`run_nested_call_impl` etc.) are unreachable from `Agent`.
- `ACTIVE_RUNS` (thread-local, `ir/vm.rs`) holds every running Vm and is already
  read from `Agent` by `is_running_activation`.
- Recommended option (a): make `ExecutionContext.arguments_object` a small
  allocation-free state (`Unset | Live(Value) | Deferred`); the getter on
  `Deferred` locates the activation's Vm/frame via `ACTIVE_RUNS`, materializes
  with the existing creators using the matched context's function/realm/lexical
  env, and caches `Live`; the elided apply step consults the state (forward the
  materialized object if one appeared, else forward `call_args`). Keeping
  `call_args` (existing per-call Vec) is what makes this cost no new allocation.
  Fix the JIT helper's recording asymmetry in the same slice and add
  interpreter+JIT tests for `f.arguments` during nested calls.
- Engine coverage for the live accessor: `builtins/function.rs`
  `restricted_caller_arguments_properties` (interpreter only); test262 only
  checks descriptors/throws (no live-object return fixture).

## 4.5 Program outcome (2026-12-28)

Target: raytrace >= +8% and arguments-lifecycle share <= 5%. Achieved:

| slice | raytrace score (VM, interleaved) | delta |
|---|---:|---:|
| rt21 baseline (proposal) | 852 median (same-session; 1023 in the final session) | — |
| 1.1+1.2 iterator in shape + `symbol::iterator` | 944 median vs 852 | +10.8% median |
| 1.3+1.4 shared empty `ArgumentsSlots` + root trim | 1000.5 vs 1006 | flat |
| 2A deferred state + `CallArgs` + JIT live record | 968 vs 932 (3 rounds) | +3.9% median |
| 2B compiler elision (`OwnArguments`) | 1218 vs 962 (4 rounds) | +26.6% median |
| program total, rt21 vs rt25 same session (3 rounds) | 1307 vs 1023 | **+27.8% median / +28.4% mean** |

Arguments-lifecycle profile share: 15.1% at rt20 -> ~0 at rt25 (no
`create_mapped_arguments_object*`/`adopt_arguments_fields`/`arguments_fast_read` >0.2%;
`record_arguments_state` 0.84% self and `do_call_apply` 1.16% self remain).
Remaining follow-up (not this program): `record_arguments_state`'s per-call
`running_context()` check and the `do_call_apply` self time; a wrapper body in
sloppy mode that assigns a formal still keeps the eager object by design.

## 5. Measurement plan and acceptance

- Row: `cd /root/zoo/bench && <bin> --test262-object --test262-agent raytrace.js`,
  3+ interleaved rounds alternating the candidate and `/root/slag-re-rt21`,
  min 3 rounds, report score + wall medians (the host swings 5-10% same-binary).
- Profile: frame-pointer build (`RUSTFLAGS="-C force-frame-pointers=yes"`),
  `perf record -F 299 --call-graph fp`, report the §2.2 symbols as self and
  inclusive shares; compare against rt20's 7,658-sample record.
- Control rows: `regexp` and `deltablue` (must stay within noise); corpus
  differential 83 rows `mismatches=0`.
- Gates per slice: `just fmt-check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings`, `just deny`, `cargo test --locked --workspace`,
  `just gc-stress`, test262 language / built-ins / annexB / intl402, corpus.

## 6. Budget, rollback, kill

- Budget: phase 1 in 3 commits, phase 2 in 3 commits, 2 days.
- Rollback: each phase is a standalone revert; the phase-0 binary
  `/root/slag-re-rt21` is the referee for the whole program.
- Kill criterion: after phase 1 + phase 2, if `raytrace` is below **+5%**
  (interleaved median) or the arguments-lifecycle share is above **8%**, stop,
  record the negative result in `perf.md`, and do not open another phase.
  If phase 2's legacy-arguments exactness cannot be kept without a per-call
  allocation, drop phase 2 and keep phase 1.
