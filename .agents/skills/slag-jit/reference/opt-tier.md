# slag-jit — the optimizing tier

Guards, splices, lifting, LICM, the GC safe point, nested runs.

Part of the `slag-jit` skill; [`../SKILL.md`](../SKILL.md) is the index and
carries the gates. Open the file a trap points at, not all of them.

## 22. The optimizing tier's speculation guard (T1) — `vm.ip` is not per-step

The optimizing tier's guards (`Op::Check`, `Op::GuardType`) lower through
`opt_lower::emit_guard`: on failure it mirrors the live operand stack into the
working region (`Abi::work`), sets `ctx.suspend_sp` and `vm.ip` to the resume
step, and returns `DISPATCH_DEOPT`; `run_jit_body` rebuilds `vm.stack` from the
region and re-enters the body at `vm.ip`.

**Trap: `vm.ip` is NOT maintained per compiled step.** It is written only at a
try-exit and at a deopt probe — during normal compiled execution it holds a
stale value. No compiled code or helper may treat `vm.ip` as "the current
step"; it is meaningful only after a deopt has returned to the runtime.

- **The `vm.ip` write is null-guarded** (`ctx.vm == null` skips it), matching
  `emit_completion_store`, so the bare-ctx test scaffold (`run`) can execute a
  guard's deopt with a null `vm`. In production `run_jit_body` always passes a
  real `vm`, so the store happens.
- **A new guard op must be excluded from every pass.** `Op::Check` and
  `Op::GuardType` are `pure` by `default_effects` yet are explicitly kept by
  `dce`, skipped by `cse`, and refused by `licm::hoistable` — a guard's timing is
  observable (dropping or moving one changes when the body deopts).
- **`Op::GuardType` types its result value.** Its `Inst.ty` is the guarded type;
  a dominated op reads `types[operand]` to pick the tag-free path
  (`emit_bare_numeric`), so the guard result must be a *new* value, not the
  operand re-used. T1 implements `Type::Number` only (`is_double`); any other
  guarded type is `Unsupported` (the per-step path), never a silent guess.

## 23. Trial-inline splices must stay guard-free (I5c-2c-iv)

A guard's deopt resumes its `imm` step with a mirrored operand stack (section 22).
That `imm` is a step index in the body the guard was **lifted from**, so a callee
inlined into another body would carry deopt steps that are meaningless (and
wrong) in the caller. `spliceable` therefore refuses any callee holding
`Op::GuardType`/`Op::Check`.

- **The failure mode is a live crash, not a wrong number.** A callee
  `function getx(o) { return o.x + 1; }` spliced into a caller throws
  `TypeError: undefined is not a function` once `o.x` is a string and the guard
  fires: the caller resumes at the callee's step and re-runs the wrong step.
  `cargo test` and the sweeps will not catch it — the sweeps run with
  `SLAG_INLINE` off.
- **The resolver must run `pass::optimize` (fold/narrow/guard/cse/licm/dce) on
  the lifted callee, not just `mem2reg`.** A member-read callee's `GuardType` is
  pruned when its value feeds a call rather than arithmetic; without the guard
  pass on the callee, the guard-free gate would refuse *every* member-reading
  callee (a delegation chain `a → o.b → o.leaf` would never splice).
- **A nested splice's own `GuardCallee` must resume the OUTERMOST call** with its
  operands (`try_inline`'s `root`), not the nested call: the inlined region holds
  no frame state, so discarding it and re-running the outer call as a call is the
  only sound deopt target. A callee whose guard *is* consumed by arithmetic stays
  refused — re-running the outer call would re-fire the getter the guard followed
  (the read a `GuardType` trails may be a getter).
- **An op whose lowering reads the running body by step index is not
  spliceable.** `Op::NewObject` (`object_fast`) reads the property-names payload
  from the running body at `Imm::Int(step)`; spliced into the caller, that index
  is the callee's step, so `object_fast` aborts (`object_fast on a non-ObjectFast
  step`) or reads the wrong names. `spliceable` refuses `Op::NewObject` (census
  label `NewObject`); `would_splice` then refuses the respec rebuild too. This
  was the root cause of the splay respec abort (`perf.md` 2026-12-17).
  `Op::NewArray` carries the element count rather than a step index and stays
  spliceable. Any new op that lowers via `step_at(ctx, step)` (like the helper
  behind `Op::NewObject`; the template-join and function-decl payloads are
  already outside the allowlist) must be refused here — the allowlist admits by
  default, so add it to `op_blocker` and the refusal arm. Pinned by
  `leaves_an_object_literal_callee_alone` and
  `opt_tier_spliced_object_literal_callee_matches_the_interpreter`.

## 24. The lift-coverage census is a stack-delta count, not the real lift rate

`blocking_step_names` (`crates/jit/src/opt/lift/mod.rs`) enumerates blockers by
`stack_delta(step).is_err()` with terminators excluded. It therefore sees a step
only when the lift's *stack-delta model* refuses it — never when `emit_step`
refuses a *variant* of a step the model accepts. The fused-loop gate is exactly
this shape: `step_name` collapses the whole fused family to `"FusedLoop"`, and
`emit_step` accepts only the accumulator-path head plus the `None` builder/num
slots, refusing `FastLoopHead` with a `Slot`/`Global` counter and the `Some`
(Route-B `num` / string-builder) slots. `stack_delta` accepts all of those, so
the census reports such rows as "fully lifting" when the real lift `opt bail`s.

- **Never read the census as coverage.** A family dropping to 0 in
  `opt-blockers` means its steps now pass `stack_delta`, not that any body lifts.
  Measure the real rate by counting the IR actually produced: `JIT_DUMP_IR=1`
  prints one `--- IR ---` per accepted lift, `JIT_DUMP_CLIF=1` prints
  `opt bail: {reason}` per refusal (`scratch/probe_liftrate.sh` counts both).
  As of 2026-10-09 that rate is 11 of 77 corpus rows — far below the census's 48.
- **The first `opt bail` reason names the real blocker.** `opt bail:
  Step("FusedLoop")` is the `Some`-slot gate (a `Some`-slot `BuilderBind`/
  `BuilderStore`/`FastLoopBind`/`FastLoopStore`); `Step("FastLoopHead")` is the
  non-`Counter` head. Those two, not the argument-vector family, gate the
  canonical `for` loops and almost every arithmetic corpus row.
- **Assert on the per-cache opt count, not the global `OPT_COMPILED` delta.**
  `OPT_COMPILED` is process-global and the tests run in parallel, so any
  concurrently-lifting test supplies the delta and a test whose own body never
  lifted still passes — four `installed_jit_lifted_*` tests were vacuous this
  way until 2026-10-09. `JitEngine::compile_counted` + `JitCache::
  opt_compiled_count` (reached through `with_opt_jit_agent_counts`) give a
  per-cache count immune to that pollution. A test for a lift feature must also
  use a body the lift actually accepts (a straight-line body called past
  `JIT_COMPILE_THRESHOLD`, or the exact acc-path loop shape) — verify with
  `cargo test -p jit --lib <name> -- --test-threads=1`.

## 26. Lifting for-of/for-in: the fetch is a divergent terminator

The opt tier lifts the fused-bind `for-of`/`for-in` shapes: `Op::ForOfBegin`/
`ForOfNextBindLocal`/`ForOfClose`/`ForInBegin`/`ForInNext`/`ForOfBindLocal`
(all `Effects::call()`), plus `opt_lower::emit_for_of_bind` (the G17 fast-array
cursor port) and `licm`'s slot-store accounting. `ForOfNext` (the non-fused
stack form) is refused (`is_for_fetch` names it so the bail is explicit).

- **A fetch's two targets are `back` and `done`, NOT `[jump_target, end]`.** The
  prologue fetch's `back` IS its fall-through (`back = step_index + 1`), so the
  generic conditional shape collapses both edges onto one block. `starts` and
  `block_successors` special-case `for_fetch_targets`.
- **The bottom fetch's dead `ForOfClose` tail.** A `break`-less loop's
  `ForOfClose` (at `end_label`) is reachable only via a `break`, but it sits
  right after the bottom fetch, so `end - 1` is not the fetch. `terminator_index`
  finds the block's FIRST terminator, `starts[i+1]` is not marked for a fetch,
  and the dead tail is dropped.
- **A helper's raw `0`/`1` code is not a `Type::Bool` value.** The IR's
  `Term::Branch` lowering, for a `Type::Bool` condition, compares against the
  NaN-boxed `false` bits — a raw `0`/`1` fetch code always branched true (the
  done edge was never taken; a re-entry fetch then hit an empty for-of stack:
  `ForOfNext without a for-of`). `raw_code_to_bool` converts it to a canonical
  `Value` boolean.
- **`licm::slot_stores` must name EVERY frame-slot writer, not just
  `Op::FrameStore`.** `ForOfNextBindLocal`/`ForOfBindLocal` write their `imm`'s
  slot directly, so a loop's element `FrameLoad` was hoisted out of the body
  (`s` accumulated the first element only). `Op::FunctionDecl`'s slot is only in
  the step payload, so it flags `slots_unknown` and blocks all slot-load
  hoisting — an under-accounting here is a silent wrong value, never a refusal.
- **The for-in key is the fetch's value, with `undefined` as the done sentinel.**
  The IR's operand stack is SSA and cannot push-then-pop across the branch, so
  `Op::ForInNext` returns the key or `undefined` (a for-in key is always a
  string), and the terminator branches on `!= undefined` and passes the key to
  the bind block as an edge argument.
- **The `!= undefined` sentinel comparison must inline; by default it lowered to
  two helpers per element.** `lower_inst` mapped `Op::StrictEq` to `BinarySlow`
  and `Op::Not` to `UnarySlow`, so an opt for-in loop paid THREE helper calls
  per element (`for_in_next` plus the two) where the per-step pays one plus an
  inline `icmp`/`brif` — measured **2.2x** on an isolated for-in body. Both are
  now inline: `x === undefined` (either order) is a bits compare against the
  unique sentinel (sound — `undefined` is not a Number, so no `+0`/`-0`/NaN
  aliasing applies), and `!b` on a `Type::Bool` is a canonical-bits flip.

## 27. The non-`Counter` fused head needs a Number fast path

A fused canonical loop's head is `Counter` (the acc-path, Number-proven) or a
frame-slot `Slot` (`FastLoopVar::Slot`); `emit_fused_test` accepted only
`Counter` until 2026-10-09. The `Slot` head's semantics are `fast_loop_inc` — a
Number increments as `num ± 1`, anything else via `update_value` (ToNumeric,
BigInt-aware) — so it is a generic `++` plus a generic relational.

- **`Op::UpdateValue`'s lowering MUST inline the Number case.** It lowers
  through `update_value_slow`, but a plain helper call per iteration regressed
  `nested_loops` to 44.9ms vs the per-step's 29.3ms (~1.5x slower) — the head
  is the loop's whole cost and the per-step inlines `num ± 1`. The lowering
  branches on `is_double`, does an inline `f64` add with `canon_double`, and
  falls to the helper only for a non-Number. This is the read-parity contract:
  measure the head-dominated row (`nested_loops`), not a method-call-dominated
  one (`hof_methods`, ~parity either way).
- **A `Global` head is still refused.** Its `++` needs the identifier-update
  machinery (`update_ident`), a separate helper and name resolution.

## 28. The computed-read element read, and a const's type must match its value

`opt_lower::emit_element_read` (the `Op::ElementLoad` lowering, fed by
`Step::GetMemberComputed` and the register `LeafOp::GetMemberComputedLocal`)
ports the per-step emitter's three arms in order: the dense-Array element read,
the numeric-TypedArray read, and the G8 computed-read cell. The cell is the
key-identity probe (`JitCallContext.computed_read_cells`, its slot =
`runtime::ir::computed_read_cell_index` — the emitter and the runtime MUST
compute the identical slot, a divergence is silent) mapping a String key's
identity to its interned atom, then the `member_value_cells` value validated by
`(id, name, generation)`. Without the cell arm a lifted `o[k]`/`a[k]` falls to a
`get_member_computed` helper per iteration — the pessimization that had
`GetMemberComputedLocal` reverted once already.

- **A `Const`'s declared `Type` must match the value it holds; a mismatch is a
  silent optimization loss after CSE.** The lift emitted three `undefined`
  constants (the `this` for `CallFastSlot`/`CallFastGlobal`, and
  `emit_reg_body`'s accumulator seed) with `Type::Unknown`. CSE is block-local
  and merges a later same-op/same-imm value into an earlier one, so a same-block
  `Type::Undefined` for-in sentinel was merged into an `Unknown` `undefined`
  const and LOST its type — and anything keying on a value's static type (the
  the `=== undefined` inline above, `narrow`'s proofs) then silently degrades. Emit
  every constant with its exact type.

## 29. The LICM hoist guard is a real probe, not a free branch

`crates/runtime` compiles a certified fused loop whose body has loop-invariant
member/global reads into a `Step::HoistMemberGuard`/`HoistGlobalGuard` head plus
TWO copies of the loop: a GUARDED copy whose reads are hoisted into hidden frame
slots (the guard's hit path), and the general per-iteration copy (the miss
path). The opt lift must not model the guard as "always miss": that is a
*pessimization*, not a neutral choice — the per-step tier takes the hit and
reads once, while the opt tier then runs every read per iteration.

- Measured: `objects/own_read` (`s += o.a + o.b`) was **+571%** in the opt tier
  (19.8 vs 3.0ms) under the always-miss model, and the `globals/*` read rows
  ~+60% each. The lift now REFUSES the guard (`Err(Unsupported::Step)` in
  `emit_fused_test`) so those bodies run the per-step tier, which implements it.
- The refusal costs opt coverage (69 → 63 IR-producing rows) because the guarded
  copy already lifts (its reads lower to hoist-slot `FrameLoad`s) — only the
  guard's probe and hoist-slot stores are unmodelled. Implementing the guard in
  the lift is the follow-up that recovers both the coverage and the hoist.

## 31. A body's read guard must not cost it the leaf-call lane

`lift` emits `guard_read_value` — a `GuardType` asserting a read's value is a
Number so the arithmetic consuming it lowers tag-free — and any body carrying a
`GuardType` or `Check` is marked `deopts`. **Every machine-code inline lane
refuses a `deopts` callee** (`leaf_call_probe`, `certified_verdict`, the
self-call path), because the caller's compiled code has no deopt path. So a
*leaf* body that carries the read guard can never be inlined and its call falls
to `call_slow` — measured as `calls/construct_churn` (a prototype method called
on a fresh object) being 1.5x slower in the opt tier than the per-step tier,
whose bodies are not `deopts`.

- The fix: `lift` gates the guard on `!body.leaf`. A leaf body is a call-site
  inline candidate, so its inlinability is worth more than its own tag-free
  arithmetic; a non-leaf body, which no caller inlines, keeps the guard.
  Removing a speculation is always sound — the arithmetic falls back to its
  tag-checked path.
- Diagnose with `JIT_LEAF_TRACE=1` (the rejection reason — `deopts` here) and
  confirm with `JIT_HELPER_STATS=1` (`LeafCallFill` up, `CallSlow` to 0).

## 32. The int-op fast path's redundant work

`call_int_binary` (the inline path for `&`/`|`/`^`/`<<`/`>>`/`>>>`) is the whole
cost of an `opcost`-shaped loop (`k = i & MASK; s = (s + k) | 0`), ~24
instructions per bit op. Three pieces were free to remove:

- **The result needs no `canon_double`.** It is an integer `f64` (`fcvt` of an
  i32), and an integer's bits never land in the NaN-boxed tag region, so the
  canonicalization was three no-op instructions.
- **`is_double` is unnecessary for an operand the typer proves a Number** —
  mirror `call_numeric_binary`'s `known` pair. That needs `narrow`'s
  `is_numeric_inst` to include the bit ops (a bit op on Numbers is a Number; the
  arg-numeric guard is required because a BigInt operand yields a BigInt).
- **The `|x| < 2^63` range guard is elided for an operand proven an int32
  (2026-10-10).** `narrow` carries an `Int` lattice beside the `Number` one
  (`slot_int`/`value_ints`/`is_int_inst`/`is_int_const`), the lift's `Type::Int`
  on a `&`/`| 0` result reaches the lowering through the value table, and
  `trunc_i32(…, known_int)` returns the constant `1` guard when set, so
  `call_int_binary` skips the `fabs`/`fcmp`; a `(bool, bool)` int pair beside the
  `known` pair feeds it, and the `known && known` tag conjunction constant-folds.
- **Only `Const`, an `Int`-slot `FrameLoad`, and a bit op on numeric operands
  produce `Int` — an `Add` does NOT.** A sum of int32s can exceed `2^31`, so
  `narrow` types it `Number`. A counter stored `i = i + 1` therefore stays `num`
  and its `i & MASK` left operand keeps the guard; only `k = i & MASK` (a
  bit-op result), `s` (stored a bit-op result) and the constants are provably
  `Int`. Do not "fix" this by typing `Add` `Int` — it is unsound.
- **Keep `is_numeric_inst` (the `Number` lattice) alongside `is_int_inst`.**
  They are independent greatest fixpoints sharing `slot_flags`; replacing the
  former with the latter (a natural-looking edit) leaves `value_numerics`
  calling a function that no longer exists.

## 33. The optimizing tier must emit the GC safe point

`compiler.rs::emit_gc_probe` (the per-step loop-header poll) had no `opt_lower.rs`
twin until 2026-10-10, so **every loop that lifted into the optimizing tier ran
with NO GC probe**: it allocated in machine code without `gc_safepoint` ever
firing, the young cohort ballooned (1,503,182 boxes measured on a 300k-iteration
string loop, which made 0 safepoint calls), and the eventual collection was a
~46 ms pause. It is process-lifetime visible — a workload's JIT time depended on
what ran before it (`strings/search_slice` 60 -> 1739 ms in the whole-corpus
process) while `--jitless` was unaffected. Full write-up:
`.notes/archive/perf/corpus-regression.md`.

- **A new lowered-loop form needs its safe point.** The probe is emitted in
  `opt_lower::lower` at each loop header — a block targeted by a back edge
  (`target <= source`, which covers a self-branch). A terminator or loop shape
  that is not a back-edge target gets no probe.
- **The probe splits the header block; the IR parameters must flow through it.**
  `emit_gc_probe` creates a `poll`/`cont` diamond; `cont` carries the block's
  parameters (passed from the header) and the loop body runs there, so the
  parameter binding happens after the probe. The helper call goes through
  `call_helper`, whose pending check is the termination channel (an error bails
  the body).
- **"A compiled loop never collects" points here first.** The tell is a lifted
  allocating loop with no GC activity: `--gc-trace` shows collections far below
  the allocation volume, and the `gc_safepoint` helper's count (the
  `JIT_HELPER_STATS` histogram, indexed by helper) sits at zero. The regression
  test `installed_jit_opt_loop_safe_point_runs_minors` pins it (a lifted
  allocating loop runs minors and its cohort stays bounded).
- **A whole-corpus measurement is the only place this shows.** An isolated row
  is fine (its cohort is collected at the script boundary); the pathology needs a
  preceding allocating workload. `node tools/corpus/bench.js` at the README's
  commit vs HEAD is the check.
- **The probe's *gate* must be the heap's allocation counter, never an iteration
  countdown** (fixed 2026-11-30). The gate was `JitCallContext::gc_ticks`, a
  countdown reseeded to 1024 at every body entry, so a compiled body only asked
  the heap after 1024 iterations *of one call*; the interpreter compares the
  global `ALLOC_BUDGET` counter at every back edge. A program whose compiled
  loops are all **shorter than the interval per entry** — `raytrace`'s
  100-iteration loops nested in a 100-iteration render — never asked at all, and
  its collection cadence fell back to whatever `maybe_collect` applies at 100 k
  young boxes (one 584 ms minor sweeping 10.1 M, against 1 842 minors of ~186 µs
  interpreted). The header now loads `crux::heap::alloc_counter_ptr` from the
  ctx and compares it inline; the countdown survives only for the termination
  request, which has no allocation to ride on. `installed_jit_short_loop_safe_point_paces_the_cohort`
  and its `_opt_` twin pin the shape (every loop under 1024 iterations per
  call).

## 34. A nested run on the caller's Vm must restore every per-activation Vm field

The certified-callee lane (`run_certified_call_nested` → `run_compiled_body_on`)
runs the callee **on the caller's `Vm`**. `run_inner` recomputes
`Vm::globals_unshadowed` at every activation, and `VmScratch` is the contract
that puts the caller's state back. It did not list that field, so a callee whose
chain was shadowed (or that read no names — `global_reads_are_unshadowed`
returns `false` for an empty list) left the caller's flag `false` for the rest
of its run.

The failure is an internal `SyntaxError: StoreIdent without a resolution` at
the first global assignment after such a call: `ResolveIdentStore` skipped the
reference push while the chain looked clean, then `StoreIdent` re-read the
clobbered flag, took the dynamic path and popped an empty `var_ref_stack`.
Goats reproduced it in `terrainMesh = rl.makeModel(...)`.

- **The compiled tier hides it.** `LoadIdent`/`StoreIdent` in machine code read
  the per-call `JitCallContext`, so a compiled caller is unaffected; an
  *interpreted* caller reads the shared `Vm` field. `--jitless` and a warm JIT
  therefore diverge, and a trace showing `ctx_clean=true` next to
  `vm_clean=false` is the tell.
- **Every field `run_inner` writes is a candidate.** When adding one, check
  whether `save_scratch`/`restore_scratch` list it. The regression test is
  `ir::tests::a_nested_run_restores_the_callers_globals_unshadowed`.
- **The store sites are defensive now.** An empty reference stack falls back to
  `store_ident_value(..., true)` (the global binding the pre-resolve targeted)
  instead of throwing, in both the interpreter and `store_ident`.

## 37. A register body's read guard: sub-step resume, and the two traps

A certified body that lowered entirely to `LeafOp`s is a single
`Step::RunRegBody`, and its lift lowers the ops through `emit_leaf_op` with no
typer guard — a guard's resume point is a *step*, and a fused program has none
mid-run. Without a guard every read is `Type::Unknown`, so `Add` over it is
Unknown too, so `narrow` cannot prove the slot numeric, so `mem2reg` (which
exists — `SLAG_MEM2REG=0` is the seam, and its top-level promotion refuses only
heap-possible slots) leaves the accumulator round-tripping through the frame
every iteration.

The resume machinery now exists for the **computed element read**
(`LeafOp::GetMemberComputedLocal`): `Imm::RegResume { step, op, counter }` names
the `RunRegBody` step plus the op after the read, the lowering writes
`JitCallContext::reg_resume` (`op + 1`, 0 = none), and `run_jit_body`'s
`DISPATCH_DEOPT` arm hands it to `Vm::reg_resume`. The interpreter already
resumed a fused program at an op index for a *call withdrawal*, so the step
handler's `acc = self.pop()` then `run_leaf_ops(start)` needs no new work.
Effect: `arrays/index_loop` 14.6 -> 12.2 ms (-16.5%), `opcost/element_read`
-10.4%, `opcost/array_for_each_js` -4.8%, and `s` becomes a loop-carried
register (the CLIF's `load v0+16; addsd; store v0+16` becomes `addsd` alone,
with one flush per guard).

Four rules, each of which cost a measurement or a bug:

- **Guard only the computed element read.** Guarding `GetMemberNameLocal`
  (`.length`) too regressed every call- and member-heavy body that carries a
  fused run: `control/for_in` +32%, `builtins/json_roundtrip` +19%,
  `arrays/slice_concat` +3%. The narrow rule is a net win, the wide one is not.
- **Require an empty spill stack.** A resume re-enters the step and captures
  `stack_len` AFTER popping the accumulator, so a live `PushAcc` spill would
  survive the run's closing truncate and leak onto the operand stack.
- **Restore `Vm::loop_counter`.** This is the trap: a compiled counter loop
  keeps the induction variable in a register and never writes the field, but the
  interpreter's `fast_loop_inc`/`fast_loop_test` *test the field*. Without the
  restore, a mid-loop deopt re-ran 504 phantom iterations (`scratch/probe/
  reg_guard*.js`: 2004 chars instead of 1500, "x" appended 126 extra times).
  The guard's pre-branch flush has already stored the counter's frame slot, so
  the deopt block copies it into `VM_LOOP_COUNTER_OFFSET` — a counter is a
  Number, whose `Value` bits are its f64.
- **Decline bodies with a `BinStoreNum` slot.** `loop_num` is the same class of
  scratch (the interpreter reads the field, compiled code carries a frame slot)
  and is *not* restored, so such a body keeps the exact unguarded lowering. Two
  `BinStoreNum` slots in one run would make the restore ambiguous as well.

Note what is NOT needed — a stack map (C2): the promoted slot here is a Number,
not a GC root. And do not "fix" the unguarded case by typing `Add` numeric or
by promoting heap-possible slots: the first miscompiles `"a" + b`, the second
unroots a live object.

Correctness net: `a_fused_body_read_guard_deopts_and_resumes_the_program` asserts
value parity *and* a deopt for a loop whose element turns into a string at
i == 500 — the `calls` counter in the result is what proves the resume position
(a restart would re-apply the iteration's increments; value parity alone cannot
tell, since an unguarded lowering computes the same answer).

## 38. A helper signature's arity is part of the call, and a mismatch is silent

`call_helper` prepends the `JitCallContext` pointer and calls the helper through
one of the `Abi`'s shared signatures, so a signature is correct only when its
parameter count is exactly `args.len() + 1`. Cranelift does not check the
*signature* against the Rust function; it checks the call against the signature
at assembly time, and `opt_lower::compile` answers a verifier error with `None`
— by design, since a codegen failure is a bug rather than a refusal. The
consequence is the worst kind of silent: the whole body drops back to the
per-step tier, its IR dump still looks perfect, and nothing fails.

Three calls in the per-iteration environment family (`PerIterEnter`/
`PerIterNext`, `PerIterLoad`, `PerIterStore`) plus `StringSub` had a signature
one parameter too wide (`sig_binary` for a two-argument call, and so on). Every
body containing a per-iteration environment therefore failed to assemble: the
corpus's two largest rows, `head-let` (‑6% once fixed) and
`evaluation-order`, plus `installed_jit_template_rope_matches_the_interpreter`,
which is the only test that would have caught the fourth site.

Rules:

- **Pick the signature by the argument list you pass**, never by the shape of
the helper's name: `sig_binary` takes four `i64` (ctx + three arguments),
`sig_unary` three, `sig_bool` two, `sig_tdz` one. A call with two explicit
arguments belongs on `sig_unary`.
- **`call_helper` asserts it now** (debug builds): the message names the helper
and both counts, which is how the fourth site was found. Keep the assertion.
- **A body whose CLIF you have not looked at may not be running.**
`JIT_DUMP_CLIF=1` prints `jit codegen error: …` then `opt assemble failed`;
those two lines are the tell, and `grep -c "codegen error"` over one row per
process is how to find which rows pay. The dump names the offending
`call_indirect` with its `sigN`, so count the arguments in the message.
- **The fix must be measured as a tier change, not a code change**: the row's
value is unchanged either way, so only the timing (and the disappearance of
`opt assemble failed`) reports it.

## 39. Nothing may deopt inside a fused construct argument run

The lift fuses `ArgsBase; <args>; ArgsPush*; Construct` into one
`Op::ConstructArgs`, whose arguments ride the working region. The fusion is sound
only because the fused op also *drops* the VM's argument boundary: the
`construct_args` helper never touches `args_base_stack`. The bytecode compiler
now emits `Step::ConstructFast { argc, span }` directly for plain arguments ≤
`FAST_CALL_MAX_ARGS`; the lift maps it to the same `Op::ConstructArgs` in
`emit_step` (`stack_delta = -argc`), so the `pending_construct_args` fusion only
covers the remaining vector-form runs (spread / over-cap / old bodies).
`construct_args` takes `(ctx, callee, args, argc, sp)` where `sp` is the frame
carve base: the per-step tier passes the result slot at the bottom of the
`[callee, args..]` region (so `sp < args_end` and the helper copies the arguments
to a stack buffer before the frame can overlap them), while the opt tier passes
the end of the argument run and reads them in place.

Everything the run swallows is then invisible to a deopt. A guard emitted
anywhere between that `ArgsBase` and the `Construct` resumes the INTERPRETER at
the guarded step (no step boundary is mirrored mid-run), the run's remaining
steps execute, and the `Construct` that follows pops an empty
`args_base_stack` — `SyntaxError: Construct without an argument boundary`, raised
by `ir/`'s `Step::Construct` handler, not by the parser.

Octane's `earley-boyer` hit this: `SLAG_JIT_DEOPT_TRACE` showed the loop at
`earley-boyer.js:5030` deopting at step 32 where the ops were `ArgsBase` (29),
`LoadLocal`, `GetMemberName(.car)`, `Dup`, `StoreLocal` — the typer's read guard
on `.car`. The step loop now passes
`guard_reads && pending_construct_args.is_none()` to `emit_step`, so a step
inside the run gets no read guard and the fusion survives. The diagnostic probe
and the vector-form flush emit the boundary first, so they keep their guards.

The general rule, and the reason the probe's flush exists at all: a resume point
inside a fused run needs the boundary, and the only way to have it is to not
have swallowed it. If you add a fusion that swallows an effect, audit every
`Imm::Int` and `Imm::RegResume` the fused range can produce.

## 40. Tier-up is work-based; a script body is the only first-consult compile

`lookup_info` no longer keys on `has_loop`. `CompiledBody::jit_work`
accumulates interpreted steps (the body's step count per consult and per
interpreted loop back-edge), and a body compiles when it reaches
`work_threshold_for(steps)` = `max(JIT_WORK_THRESHOLD` (default 16 384),
`steps * JIT_WORK_PER_STEP` (default 8 192))`. There is no separate consult
threshold. The exception is a script/module top-level body with a loop: it is
entered once and has no second consult, so it keeps the first-consult rule (one
compile per script). An eviction clears `jit_work` as well as `jit_calls`, or
an evicted body would immediately recompile — the eviction thrash the reset
exists to prevent.

Traps, all paid for in the 2026-12-01 arc:

- **The back-edge check must be a register local, not a `Vm` field.**
  `run_inner_inner` computes `track_work = agent.jit_hook.is_some()` once per
  activation and passes it (with `work_limit`) to `cold_misc`. The first cut
  stored both on `Vm` and `--jitless` regressed **6.5%** (tight loops 20-29%)
  from the per-iteration memory access plus the `Vm` layout change; with the
  local it is back to 1.006x and `switch_dispatch` returns from 1.289x to
  1.029x.
- **A one-shot loop body needs the bounded eager budget.** A body that runs its
  whole loop in one call has no second consult to earn a work-based compile;
  `navier-stokes` fell from ~7 800 to 184 with work-only tier-up. The first
  consult may compile a non-script loop body while the *actual* compile time
  spent stays under `SLAG_JIT_EAGER_MS` (100 ms) and the body is
  <= `SLAG_JIT_EAGER_STEPS` (512); then tier-up is work-based again. Unbounded
  eager compiles bring the `regexp` storm back, so the budget is not optional.
  Reaching a body beyond it needs a static trip-count hint or an OSR entry.
- **The e2e tests use a thread-local eager seam.** `JitCache::new` sets it in a
  `cfg(test)` build so tests that assert compiled call lanes after one call
  still do. A test that asserts the production deferral policy calls
  `runtime::jit::force_lazy_compilation_for_tests()` first; the flag is
  thread-local so parallel tests do not race.
- **`SLAG_JIT_WORK` / `SLAG_JIT_WORK_PER_STEP` are the same-binary seams** for
  a policy sweep; `SLAG_JIT_STATS=1` prints the compile/refuse/evict/deopt
  counters at exit.
- **The step cap is a throughput knob, not a safety rail.** Release's
  `JIT_MAX_COMPILE_STEPS` is 4 096. At 1 024, `zlib`'s nine 1.3k-3k-step
  emscripten bodies never compiled and the interpreter served the row (28.5 s
  bounded); at 4 096 it reads 14.7 s, and the full row 146 s -> 65 s. 8 192 is
  worse (its 7.7k-step body compiles for a 5.5% loss), and `typescript` pays
  ~8% for the larger cap because its compiler bodies are large and cold. The
  cap and the work threshold are a pair: the size-scaled term
  (`SLAG_JIT_WORK_PER_STEP`, default 8 192 interpreted steps per body step)
  makes large bodies earn back their much larger compile while small bodies
  stay on the floor; measured on the Octane storm rows it cut compile time by
  roughly half to two-thirds (box2d 3.0 -> 2.0 s, gbemu 2.0 -> 1.3 s,
  typescript 13.2 -> 9.1 s, regexp 2.3 -> 0.4 s) with box2d/gbemu/pdfjs scores
  up 6-45%.
- **A heap frame's capacity is reused across calls, and `INLINE_FRAME` is 16.**
  `setup_frame` resizes the pooled `Vm`'s previous `Frame::Heap` instead of
  allocating a `Vec`, and only when its capacity covers the scope; the fill
  goes through `fill_frame_slots`, shared with `leaf_frame`. A frame over the
  inline size was 61% of a zlib run with the allocation.

## 41. The optimizing tier roots register-held values in the traced working region

The optimizing tier lifts operands into SSA registers, and a value held only
in a register is invisible to a precise collector. Before this landed the tier
produced Cranelift user stack maps (`Compiled::maps`) that **nothing consumed**,
because a map is keyed by the safepoint's return PC and a Rust helper cannot
recover the caller's return address portably — the machine code would have to
publish its code offset and SP into `JitCallContext` before every helper call.
The maps were inert; turning them on changed no sweep number.

The mechanism that replaced them needs no consumer: `opt_lower::lower` spills
every **heap-typed value live across a safepoint** into a slot in the **traced**
working region (a segment of `vm.stack` that `with_jit_run` already traces via
`Vm::trace`). Traps:

- **The slots must sit above the operand/arg scratch and the helper slack.**
  `spill_base = max_stack + runtime::jit::JIT_STACK_SLACK`; the operand/argument
  buffers (`abi.work[0..n)`, whose top pointer is passed to `array_fast`/
  `construct_args`) and the member-helper push slack live below it. `stack_usage`
  returned from `lower` is `max_stack + SLACK + spill_count`, so
  `run_jit_body`/`run_jit_leaf` size the region from it.
- **The value-stack guard must reserve `max(ir.max_stack, info.stack_usage)`**,
  not `info.stack_usage` alone. A *baseline* body's `info.stack_usage` (its
  compiled working area) can be smaller than the interpreter's `ir.max_stack`
  estimate; guarding at the smaller value lets the machine code write past
  `vm.stack` and corrupt adjacent heap (a throw inside a compiled
  `try`/`finally` surfaced as an out-of-bounds `try_stack.remove` in an
  unoptimized build). The spill-inclusive `info.stack_usage` is still reserved
  because it is the larger side for an optimizing body.
- **A block parameter is live across the loop-header GC probe.** Spill the raw
  block params *before* `emit_gc_probe`, not after: the probe can collect and
  the parameter is only in a register there. The probe's `cont` params are the
  same values, so the slot remains correct.
- **`is_safepoint` must be conservative, not `Call | Intrinsic`.** A value live
  across an allocating helper *inside* one op's lowering is not an IR value live
  across a call. `NewArray`'s `array_fast` (and `NewObject`, `ConstructArgs`,
  member/element slow paths) allocate; the `concat_small-typed-array` fixture
  was exactly this — the concat result was live across the next `NewArray`'s
  allocation and swept. `is_safepoint` is now "every op except a provable
  register-only whitelist".
- **`Number` and `Hole` are not GC references.** They are NaN-boxed inline
  (a `Value::Number` stores the f64 bits; the hole is a reserved tag), never
  heap pointers. Including them in the root set spills every numeric op and
  measured ~9% on a numeric loop; `may_be_heap` is `Unknown | Object | String`.
- **The spill is persistent, not per-safepoint.** A slot is written at the
  value's definition (and block params at entry) and never cleared, so a slot
  can still name a value that died at a later safepoint. That over-roots (it
  retains, never frees a live value) and is far simpler than re-deriving the set
  at every call site; the distinct-value count is bounded by the body.
- **The spill mechanism is also `SLAG_OPT_ROOTS=0`-gated** (diagnostic A/B). It
  only affects the optimizing tier; the per-step tier keeps operands on the
  traced `vm.stack` and is already precise, so a body that bails to it needs no
  change. Do not present "turned the maps on" as a fix — the maps are still
  unread; the roots come from the work-region slots.

## 42. An `Int` operand of a comparison needs `icmp`, or the loop test converts per iteration

`narrow` proves a value is an int32 (`Type::Int`) and `opt_lower` keeps it in an
i32 register; the ordering/equality compares had no int lane, so they lowered
through `emit_bare_numeric`, which `as_f64`s every operand. Two costs followed:

- `narrow::restrict_int_to_arith_use` demotes an int32 whose uses are not
  arithmetic. The comparisons were not in its `is_arith` set, so a loop bound's
  integral constant — and an induction variable read only by the test — were
  demoted to `Value` words, i.e. a `fcvt` per iteration on each side.
- Even with both operands typed `Int`, the compare did `fcvt` + `fcmp`.

Both are fixed: `emit_bare_numeric` emits `icmp` (`Signed…`/`Equal`) when both
operand types are `Int` — exact, since an int32 is never `-0` and never NaN —
and the comparisons joined `is_arith`. `census::preserves_int` mirrors the
lowering, so it must check that *all* args are `Int` (a mixed compare still
converts its int side). Same binary via `SLAG_INT_CMP=0`, min-of-3: `q_addimm`
−20%, `q_and` −19%, `p_twoslots` −30%, `q_or` −23%, `q_shl` −21%,
`arrays_index_loop` −10%; richards neutral (its loop counters were already int).

The remaining conversion on `s = i + 1023` is `Add(int, int) -> f64`: JS `+`
can exceed int32, so an int result needs a checked add that deopts on overflow.
That is a separate, deopt-correctness-sensitive cut — not a typing fix, and the
census (`int_widen` with `Cause::Compute`) is what sizes it.

### 42.1 `narrow` runs before the promotion that creates block params

The int32 lattice is solved *before* `promote_frame_slots`, so at that point a
loop accumulator is still a frame slot and the value's uses are a store and a
load — boundary uses, which `restrict_int_to_arith_use` demotes. Promotion then
turns the slot into a block parameter, and the demotion is already recorded:
`v5:num = BitAnd(param, const)` with the `sextend`+`fcvt`+`bitcast` tail of
`call_int_binary` inside the loop, where a `band` would do.

The pipeline therefore runs `narrow` a second time immediately after promotion
(`SLAG_RENARROW=0` disables it). Supporting changes in the pass:

- `param_flags` is part of the fixpoint, in both lattices: a param is a member
  when every incoming edge argument is. That is what makes `BitAnd(param, 1)`
  provable at all — params have no defining instruction.
- A **block-argument use is not a conversion**: `normalize_param_types` joins
  the param to `Int` when every incoming arg is one, so keeping the value an
  int32 moves the conversion from the loop body to the loop exit.

Same binary via `SLAG_RENARROW=0`, min-of-3: `q_and` −17%, `q_or` −21%,
`q_shl` −21%, `p_andimm` −14%; `q_addimm`/`p_addreg` neutral (their arithmetic
is not a bit op); richards neutral within its noise. Cumulative with §42 over
the original baseline: `q_and` 2.87 → 2.02 ms, `q_or` 2.94 → 1.86,
`q_shl` 3.01 → 2.00.

## 43. The loop back edge's safepoint is the loop's only memory dependency

Every loop header carries `emit_gc_probe`: it reads the heap's allocation
counter and decrements a termination ticker, polling `GcSafepoint` when either
is due. Both checks are load-bearing — the allocation counter is what paces a
collection when a *short* loop is re-entered with a fresh context (each
context seeds `gc_ticks` from `JIT_GC_PROBE_INTERVAL`), and the ticker is the
only check point a host interrupt can reach in a non-allocating loop.

The ticker used to be `load ctx.gc_ticks; sub; store ctx.gc_ticks` on **every
iteration**, which is the loop's only store, and therefore its only
loop-carried memory dependency. Carrying it in a CLIF `Variable` instead
(seeded in the entry block, written back at every `Return`/`Throw`) is −11…15%
on the pure-loop rows (`SLAG_TICK_REG=0` is the seam):

- **Gate the seed and the write-back on the body having a loop header.** A
  straight-line body never polls, so the seed load and the exit store are pure
  overhead — unconditional, they cost ~5% on a call-heavy workload's hot
  methods (richards), which swamps the loop win.
- **Reset the variable in the poll block** to `JIT_GC_PROBE_INTERVAL`, not just
  the context: otherwise the counter continues from zero and polls every
  iteration.
- **Every body exit must write it back.** A missed path leaves the *next* loop
  starting from a stale count, and enough of them starve the interrupt ticker.
  Returns from `call_helper`'s pending-error tail and the deopt tail are fine
  (the body is abandoning, and the interpreter has its own budget).
- **Do not also hoist the allocation-counter pointer.** It is immutable per
  run, and hoisting it looked free, but the extra live value in the loop cost
  **~47%** (`q_and` 1.79 → 2.63 ms) through added phi moves and an extra
  callee-saved register. The ticker hoist pays because it removes a *store*;
  the pointer hoist only removes a load that was not on a chain.

### 43.1 Branch the probe's two conditions separately

`bor(alloc_due, ticks_due)` then one `brif` materializes the conjunction on the
head of **every** loop: `setae` + `sete` + `or` + `test` + `jcc`, eight
instructions to combine two compares. Two `brif`s that both target the poll
block — `brif alloc_due, poll, ticks_check` then `brif ticks_due, poll, cont` —
collapse that to `jnb` + `jne`, and the `setcc` dependency chain (3 cycles
before the branch resolves) disappears. `SLAG_SPLIT_PROBE=0` restores the
combined form.

Same binary, min-of-4: `p_twoslots` 1.53 → 1.20 ms (−22%), `p_addreg` 1.53 →
1.20 (−22%), `micro_arith` 1.72 → 1.45 (−16%), `q_and` 1.61 → 1.42 (−12%),
`q_shl` −12%, richards 1427 → 1326 (−7%). This is the same "short-circuit the
conjunction" idea that was **neutral** for `Op::MemberGuard` (§1 of this file's
`perf-call-member` note): there the operands stayed live across the extra
blocks and the body grew; here the conjunction is two flag-producing compares
in the hottest block, with no values to preserve.

The lesson is not "short-circuit guards are good/bad" but **measure the shape
the conjunction lowers to**: `setcc`+`or`+`test` is 4 instructions and a 3-cycle
chain, which is free at a cold guard and expensive per loop iteration.

## 44. Unrolling a self-loop halves the safepoint, but the exit edge must not read the header by dominance

`pass::unroll` duplicates a loop block whose continue edge is itself (the shape
the lift and `loop_counter` produce for a test-at-the-bottom loop) and
interleaves the two copies along the back edge. The duplicate is appended after
the original, so the only remaining back edge is the duplicate's, and the
original stays the loop header — which is where `emit_gc_probe` sits. The probe
therefore runs once per two iterations. `SLAG_UNROLL=1` is the seam; `MAX_BODY_INSTS`
(32) keeps large bodies from doubling.

Same binary, min-of-4: `q_or` 1.19 → 0.70 ms (−41%), `p_addreg` 1.30 → 0.90
(−31%), `q_and` 1.42 → 0.91 (−36%), `micro_arith` 1.46 → 0.92 (−37%),
`p_twoslots` 1.19 → 0.96 (−19%), `q_addimm` 1.54 → 1.18 (−23%); the
element-index rows and richards are neutral.

**The trap (a real miscompile, caught by `opt_tier_bitwise_loop_matches_the_interpreter`):**
the lift often lets the *exit* block read a value from the header **by
dominance** instead of through an edge argument — `b1: …; branch c, b1(..), b2`;
`b2(): return v8` where `v8` is defined in `b1`. That is sound only while `b1` is
the exit's sole reaching definition. After duplication the copy reaches the same
exit with *its own* values while the exit still names the original's, and
`verify` accepts it because the original still dominates — a silently stale
read (a linear-congruential loop returned the value from two iterations earlier).

`exit_is_self_contained` therefore refuses to unroll when any block reachable
from the exit edge (the exit block itself, its successors, and their
terminators' conditions/arguments) names a value defined in the loop block.
Threading those values through the exit edge as parameters is the general fix;
none of the loops this pass targets need it, so the guard stays conservative.
Any future unroll (a factor of 4, or duplicating a two-block loop) inherits the
same rule.

### 44.1 The unroll factor is a knob, and 4 is not uniformly better

`SLAG_UNROLL_N` sets the number of interleaved copies (clamped to 1..=4, default
2); the copies chain along the back edge (`b → c1 → c2 → … → b`), so only the
original carries a probe. Correctness does not depend on the factor — the
`exit_is_self_contained` guard is evaluated once on the original and every copy
exits to the same self-contained exit — and all 29 corpus rows return identical
values at 1, 2, 3 and 4, as do the language/built-ins sweeps at 4.

Speed does depend on it, and not on body size:

| row | factor 2 | factor 4 |
|---|---|---|
| `q_and` | 0.99 ms | **0.81** |
| `q_shl` | 1.01 | **0.82** |
| `q_or` | 0.74 | **0.67** |
| `q_addimm` | 1.39 | **1.13** |
| `micro_arith` | 1.02 | **0.83** |
| `p_addimm` | 1.21 | **0.81** |
| `p_twoslots` | **0.99** | 1.12 |
| `p_addreg` | **0.97** | 1.12 |

`p_addreg`/`p_twoslots` have five-instruction bodies and the pure-arithmetic
rows have three to four, but `micro_arith` (five) prefers 4, so a size threshold
does not separate them — it is a register-allocation/code-placement effect.
Keep 2 as the default (it is never the loser by more than ~12%, while 4
quadruples the loop's code) and treat 4 as a per-workload experiment.

## 45. An element key proven an int32 must reach the dense arm as its i32 register

`emit_dense_element_read` started with `value_as_f64(key)` + `index_gate::canonical_index`
— 7 instructions (two `cvtsi2sd`/`cvttsd2si` plus three compares and two ands) to
prove a key is an integral index in range. `narrow`'s
`restrict_int_to_arith_use` demoted the `& mask` that produces an element key,
because `ElementLoad` was not in its `is_arith` set: the key's only use is a
"boundary". So every iteration of an indexed loop materialized the int as a
`Value` (`sextend`+`fcvt`+`bitcast`) and then canonicalized it back.

`ElementLoad` now joins `is_arith` (`SLAG_ELEM_INT=0` disables both halves), and
`emit_element_read` takes the key's *native* register plus a `key_int` flag. An
int32 key is already integral and below `2^31`, so the gate collapses to
`sextend`, and the existing **unsigned** bounds compare rejects a negative one
(it becomes a huge `u64`, so it takes the slow path). Same binary, min-of-4:
`arrays_index_loop` 12.19 → 9.05 ms (−26%), `real_index_loop` 12.07 → 9.14
(−24%); the pure-arithmetic rows are unchanged.

Traps:

- **The cold paths need the `Value` word, and materializing it eagerly defeats
  the change.** `is_string(key)`, the computed-read cell's key compare and the
  `get_member_computed` helper all take the word. It is built inside the two
  cold blocks (`non_object` for the tag failure, `cell` for the computed arm)
  and passed into `slow` as a block parameter — building it in the entry block
  puts three instructions on every iteration.
- **An instruction emitted after a terminator lands in the wrong block** and
  Cranelift panics in `blockorder` (`Option::unwrap` on a `None`) rather than
  refusing the body. In the typed arm `base` must be computed *before* the
  bounds branch, not after it.
- **The store's key stays demoted.** `emit_element_store`'s dense/typed arms
  decline straight to `slow` (unlike the read's `cell`), so every decline edge
  would have to carry the word; that is a separate cut. Leaving the key demoted
  keeps the store path byte-identical.

`built-ins --sample 3 --gc-stress` reports two `decodeURIComponent`
`S15.1.3.2_A1.11_*` hangs; they reproduce with `SLAG_ELEM_INT=0` and pass in a
normal sweep, so they are a pre-existing `--gc-stress` deadline artefact (those
fixtures build a large string with a major collection per allocation), not a
regression from this lane.

### 45.1 The element store takes the same int32 key

`emit_element_store`'s dense and typed arms decline *straight* to the slow
block (the read funnels through `cell`), and that block needs the key as a
`Value` word for `set_member_computed`. So every decline edge shares a `keyv`
block: it materializes the word (only when the key is an int32) and jumps to the
slow block, which takes it as a parameter. That is one cold conversion instead
of one per iteration, and it is why the store could take the int key without
threading the word through four decline sites.

The two arms then use the same shape as the read — `sextend` instead of
`canonical_index` under `key_int` — and `Op::ElementStore` joined `is_arith`
under the same `SLAG_ELEM_INT` seam. A write loop (`a[i & mask] = i`, 3M
iterations) measures 7.72 → 5.15 ms, **−33%**; `arrays_index_loop`,
`real_index_loop`, `arrays_push_pop` and the arithmetic rows are unchanged, and
all 29 corpus rows return identical values with the seam on and off.

### 45.2 The member guard's chain probe skips a gate the guard already proved

`Op::MemberGuard`'s slow path branches on `is_plain_object` and only the plain
tag reaches `chain_entry`, where `emit_chain_probe` re-ran the same
object/function/`props_pending` gate (`is_plain_object`, `is_function`,
`function_own_props_ready`) — ~10 instructions on every inherited read
(`a.at`, `a.push`). `emit_chain_probe` now takes an `Option<ClifValue>`: the
member-guard call site passes `Some(obj_ptr)` (the pointer it already computed)
and the probe jumps straight to `ptr_join`; the non-fused
`emit_member_chain_read` call site passes `None` and keeps the full gate.
`SLAG_CHAIN_SLIM=0` forces the gate back — the same-binary seam.

Soundness: `is_plain_object` requires `TAG_OBJECT` (not `TAG_FUNCTION`), so a
Function can never reach `plain_entry` and the function/`props_pending` arm is
dead there. The dense/typed/`named_version`/`props_deferred` loads after
`ptr_join` are **kept** — they drive the map cell's structural own-property
proof, not the receiver-type gate.

Same binary, min-of-4, seam on vs off: `arrays_push_pop` 1.478 → 1.398 ms
(**−5.4%**; every on-run beat every off-run), `opcost_array_at` 0.987 → 0.959
(−2.9%), `arrays_index_loop` 9.19 → 9.07 (−1.3%, mostly non-chain work). The
accumulated-value output is identical across seam states, both test262 samples
(`language`, `built-ins`, sample 2) pass 100%, and all GC modes run
`richards3.js` clean. `objects_proto_read` is unaffected — it runs the register
tier (`opt-refuse: HoistMemberGuard`), so `opt_lower` cannot move it.

### 45.3 Threading the guard's pointer into the chain path — rejected

The member guard's value-cell miss falls through `slow`, which re-runs
`is_plain_object`, and then `plain_entry` recomputes `object_data_ptr`. Threading
`check`'s already-computed pointer into `plain_entry` as a block parameter (so a
miss enters the shape probe directly) looked like a free ~9-instruction cut.

Static CLIF count says otherwise: with the slim probe on, the opt body **grows**
6473 → 6537 lines (+64) — the extra block parameter and the re-pointed `check`
edge cost more than the skipped tag check. The wall clock agrees on
`arrays_push_pop` (stable ~5% slower across 8 interleaved reps); the apparent
`opcost_array_at` gain was layout noise. Not adopted. The trap is the block
parameter: a value flowing into a two-predecessor block is a phi Cranelift does
not coalesce into the existing register, and it is on the hot edge.

## 46. A for-of body is a `RunRegBody`, but nothing types its element or accumulator

`arrays_for_of_dense` (`s += v` over a dense array) *does* lift to a
`RunRegBody` — the certified for-of routes through `compile_certified_for_loop`,
which segments the body — but the opt-tier lift of it (`emit_reg_body` →
`emit_leaf_op`) keeps `s` in the frame and leaves both operands `Unknown`:

```
v13:? = FrameLoad() slot4   // v, the element
v14:? = FrameLoad() slot2   // s
v15:? = Add(v14, v13)       // generic slow Add
FrameStore(v15) slot2
```

A `GuardType(v13, Number)` alone does **not** help: `Add(Unknown, Number)` is
still `Unknown`, so `s` stays `Unknown` and its slot never promotes. Typing it
needs *both* operands Number, i.e. a loop-carried number fixpoint (assume
`s: Number`; the body yields `s + Number`; consistent) — which the tier has no
pass for (`narrow` is the int lattice, `guard` is string propagation).

The counter-loop rows (`arrays_index_loop`) get this for free because
`compile_for` runs `plan_loop_num`/`plan_loop_int` over the `FastLoop*` body:
the RMW slot is promoted to a register and the element read is guarded with
`Imm::RegResume`. A for-of loop has no `FastLoop*` steps — it is
`ForOfNextBindLocal` plus a plain `RunRegBody` — so `plan_loop_*` never runs on
it and `s` stays a frame slot. Closing the gap is a new number-slot fixpoint or
a for-of number plan, not a `GuardType` at the bind. (Not a priority row: 4.3×
Node and not in the `ab-rows` timing loop.)

## 47. A promoted slot's materialization is deopt-only (`Op::DeoptStore`)

`mem2reg` used to write every promoted slot into its frame slot before each
guard (`FrameStore` + `Canon`), because a failing guard resumes the
interpreter, which reads the frame. The hot path paid a store and a
canonicalization per guard. The flush is now an `Op::DeoptStore` (one arg
`[value]`, `Imm::Slot(slot)`) placed immediately before its guard, and the
lowering writes it only in the guard's cold deopt branch:

- `opt_lower::emit_guard` canonicalizes by the **actual CLIF value type**
  (`F64` -> bitcast I64 + `canon_double`, `I32` -> `int_to_bits`, otherwise
  the Value word) before the live-operand mirror and counter copy, so a raw
  float register never leaks into the resumed frame.
- `unbox` skips `Canon` for a `DeoptStore`, so raw floats stay raw through
  the guarded operation.
- `DeoptStore` is deliberately **not** a GC safepoint (`live::is_safepoint`):
  it emits no helper and allocates nothing, so it must not force spill stores
  or a root set.
- Every guard that has flushes must consume them. Lowering returns
  `Unsupported::Step("opt:deopt-store-unconsumed")` if a block ends with
  pending flushes; `guard::run` drops the contiguous `DeoptStore` run before a
  guard it prunes. A new pass that removes or reorders guards must preserve
  the adjacency or drop the stores too.

A guard can also be pruned after `mem2reg` ran on the callee-splice path
(`run_for_callee` runs `mem2reg` before `pass::optimize`), which is why the
prune must drop the stores rather than leave them to attach to a later guard.

## 48. Guard live-stack operands are deopt-only; `UpdateValue` fills the `p++` lane

The trailing args of `Op::Check`, `Op::GuardType` (args `1..`) and
`Op::GuardCallee` (args `2..`) are the live operand stack, written into the
working-region mirror only in `emit_guard`'s cold deopt branch and read by the
resumed interpreter. They must **not** be canonicalized on the hot path:
`unbox` leaves raw floats there untouched, and `emit_guard` converts them to
Value words in the deopt block based on the actual CLIF type (`F64` ->
bitcast + `canon_double`, `I32` -> `int_to_bits`). Only the guard's hot prefix
(`Check`/`GuardType` args `0`, `GuardCallee` args `0..2`) stays canonical.
Forgetting this put ~26 `Canon` ops per inner iteration into a promoted stencil
loop.

`Op::UpdateValue` (the generic `p++`/`p--`) is typed `Number` by `narrow`
when its operand is proven numeric (pure effects, never `Int` because `i + 1`
can exceed int32). That lets `mem2reg` promote the slot and lets `opt_lower`
skip the tag branch/helper (inline `f64 ± 1` + canonicalize). `loop_counter`
accepts a bounded `UpdateValue` ±1 increment on a header parameter and rewrites
it to `IntAdd`/`IntSub` with an `Int` constant/init/param, giving `p++` loops
the i32 lane that `Add` counters already had. Guarding `ContextLoad` with a
Number read guard promotes even more slots. A first attempt regressed navier
-11% because `unbox` kept loop-carried parameters as raw f64 and then inserted
a hot `Canon` at every boundary use (`UpdateValue`, element keys). The refined
rule keeps a loop-header parameter raw only when every hot instruction use is
raw-friendly; a parameter with a boundary use stays a canonical `Type::Number`
word, which arithmetic still accepts as an f64 operand. With that rule the
guard is a win (navier +2.4% score, deterministic instructions -2.7% on top
of A3).
