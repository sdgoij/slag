---
name: slag-bytecode-vm
description: "Load when working on Slag's bytecode VM and compiler (crates/runtime/src/ir/) — the Step enum, the Vm dispatch loop, compile_expr/compile_statement lowering, the LeafOp register executor, the certified-function frame-slot gate, or the compiled-path stack protocol. Documents the non-obvious traps: optional-call short-path stack discipline, assignment-reference timing, super base capture before key conversion, destructure/for-of close semantics, template cache keys, the leaf-inline caller-Vm contract, the register-leaf lowering/aliasing contracts, the fused global-call ordering tradeoff, the frame-slot certification gate, the TCO frame-replacement protocol (incl. the try/catch/finally eligibility gate and the slow-path env reset), and the bench-noise reality."
---

# Slag bytecode VM traps

## Proper tail calls (34/34 `tco-*` fixtures)

TCO is a driver-level frame replacement: the compiler emits a `TailCall*`
step for a `return <call>` whose call is in tail position, and
`run_inner`'s driver loops on `VmOutcome::TailCall(next)` (swapping
`CurrentBody`) instead of recursing — `tail_prepare_ordinary` pops the
caller's execution context, pushes the callee's, and reuses THIS Vm via
`self.reset(...)`. The non-ordinary/uncertified callee falls back to
`call_inner` + `return_completion`. Two self-tail-call forms jump in the
JIT instead of round-tripping (each needs a certified capture-free,
arguments-free body — those re-create no per-call env, so the in-place
frame rebind is exactly the frame replacement): `TailCallSelf` (Cut 46,
a named function expression's immutable self-binding — statically the
running body, no check) and `TailCallSelfCheck` (Cut 47, a top-level or
enclosing declaration's own name — the name could be reassigned, so the
machine code compares the resolved callee against
`JitCallContext::current_function`, the exact bits of `Vm::current_function`
set at entry by `run_compiled_body` and updated by `tail_prepare_ordinary`
on a replacement). The interpreter routes `TailCallSelfCheck` through the
shared `tail_call_fast` machinery (no check needed — the frame replacement
is the general path). Two traps cost real debugging time:

- **The slow-path env reset must use the RUNNING CONTEXT's lexical env,
  not `function_env`** (Set-method regression, `set-like-class-order`):
  `tail_prepare_ordinary`'s uncertified branch calls
  `function_declaration_instantiation`, which for a SLOPPY body creates a
  fresh declarative wrapper over the function env (holding the `let`
  bindings) and installs it as the running context's lexical env. Resetting
  the Vm with `function_env` lets the dispatch loop's per-step context sync
  clobber the context env back to `function_env`, so `let x = v`
  (`Step::DeclInit` → `binding_initialization` → `initialize_binding`)
  throws `Binding "x" does not exist`. Reset with
  `agent.running_context()?.lexical_environment` after instantiation —
  exactly what `run_compiled_body` does.
- **The try eligibility gate is `tail_safe_depth == try_depth <= 1`**: a
  return is tail-eligible only in the INNERMOST try's own
  catch-without-finally or finally clause, with no enclosing trys. The
  try's frame is already consumed when the clause runs (the catch entered
  via `throw_machinery`, the finally via `control_transfer` — both remove
  the frame), so the replacement loses no handler coverage; an enclosing
  try (catch OR finally) would observe a throw from the callee or run
  after the call, so `try_depth >= 2` stays a normal call. The pending
  control a finally was processing needs no explicit discard: the
  `Replaced(ir)` path's `self.reset()` clears it, and the leaf/`call_inner`
  paths' `return_completion` pops it via `control_transfer`'s finally-
  running branch. The compiler tracks `tail_safe_depth` per clause in
  `compile_try` (try Block → 0; catch → depth iff no finally; finally →
  depth).

## The v8 reference checkout is gitignored
The engine compiles every expression and statement to `Step` bytecode
(`crates/runtime/src/ir/`) and runs ordinary calls/constructs, generators,
async functions, and top-level scripts on the `Vm` dispatch loop. The old
tree-walker survives only as isolated single-expression helpers (computed
keys, destructuring defaults, class heritage) — never route statement or
control-flow structure back through it. These are the traps that cost real
debugging time; the vendored unit suite stayed green throughout, so the
full conformance sweep is the regression test for this file.

## The v8 reference checkout is gitignored

The proper reference for the VM work is the vendored V8 checkout in
`v8/` (`src/interpreter/bytecodes.h`, `bytecode-generator.cc`
`BuildVariableLoad`, `src/ast/scopes.cc` `AllocateNonParameterLocal`,
`src/contexts.h`). It is in the repo's local `.gitignore`, so the agent
file tools (`read_file`/`grep`/`find_path`) treat it as absent — read it
via the **terminal** (shell grep/sed/`ls`) instead. Never conclude from
an empty agent-tool result that the checkout is missing.

## 1. Optional-call short paths must pop the receiver too

`compile_optional_call_tail`'s nullish path runs with `[receiver, callee,
callee-dup]` on the stack — the `Dup`'d callee was pushed back by
`JumpIfNullishKeep`. Popping two leaves the receiver on the stack, and
every later stack read in the enclosing expression shifts (a leaked
`this`/object lands where the next operand, callee, or arg is expected).
Pop three, then push `undefined`. All four callers (plain `f?.(x)`,
`obj.m?.(x)` with and without `member.optional`, `super.m?.(x)`) have the
same 3-value shape at the short label. Regression tests live in
`eval.rs::tests::optional_call_nullish_callee_short_circuits`.

## 2. Assignment targets resolve their reference before the RHS

`ResolveVarIdent` + `GetVarReference` run BEFORE the RHS evaluates, and the
reference is kept on the `var_ref_stack` until `PutVarReference` /
`PutVarReferenceOp` / `UpdateVarReference`. PutValue must use the initially
created reference even when the binding disappears while the RHS evaluates
(spec 13.15.3 — a `with` scope whose binding the RHS deletes). The
short-circuit `&&=`/`||=`/`??=` paths drop the reference with
`PopVarReference`.

## 3. Super reads/writes capture the base before the key evaluates

`GetSuperBase` runs the this-binding check and captures the base BEFORE the
computed key's expression evaluates — a key whose `toString` mutates the
prototype must see the original base. The compound/update paths
(`GetMemberComputedKeep` / `GetSuperComputedKeep` + `Dup2`) must run
ToPropertyKey once before the read when the key is an Object/Function (its
ToPrimitive can run user code) and leave the CONVERTED key on the stack for the
write (spec 13.15.4). A PRIMITIVE key (Number/String/Symbol/Boolean/nullish/
BigInt) has a pure, repeatable ToPropertyKey, so `GetMemberComputedKeep` keeps
the ORIGINAL key Value on the stack and the write step reconverts it (Number ->
`index_atom`, String -> the computed-read cell); re-boxing the converted atom
with `crux::lookup` + `Handle::new` allocated a fresh string box per compound
op whose bits missed the cell and re-interned on the write (navier-stokes
jitless: lookup 3.6% + intern 6.3% self gone, cycles -12.3%).

The destructuring pre-push (`compile_member_reference`) shares one helper for
plain and super targets, so `emit_member_assign` must branch on
`member.object == Super`: a super base from `GetSuperBase` is the prototype,
and writing through a plain `AssignMember*` reference there uses the prototype
as the setter receiver (`this` becomes the prototype, not the instance). Emit
`AssignSuperName`/`AssignSuperComputed` so the write is
`Set(base, key, value, this)`.

## 4. Destructure/for-of close ordering

- `DestructureClose` pops its iterator before closing — a throwing `return`
  method must not re-close the iterator when the error unwinds through
  `run_inner`'s close-from-error path.
- The `for_of_stepping` / `destructure_stepping` flags must stay set on the
  error path: they guard `run_inner`'s close-from-error, so a `next()`
  error must NOT close the iterator (spec: IteratorClose only on normal
  completion).
- `restore_per_iteration` is emitted ONLY for lexical `for` heads — an
  unconditional env unwind broke `var`/expr-head loops.
- An exhausted pattern element must NOT step `next()` again: `destructure_done`
  is consulted at every element AND the rest collector, in the cold step, the
  JIT helper, and both tree-walker array patterns. The element still receives
  `undefined` so its default initializer can run (spec 13.15.5.5).

## 5. Template cache keys are not parse-node pointers

The template-object cache key is `(generation, realm, span.start,
span.end)`, NOT the AST node pointer — the compiled path embeds a clone of
the quasi per compilation, so a node pointer changes identity between
compilations of the same source text.

## 6. CallFast stack layout and the vector-form escape hatch

`CallFast { argc, direct_eval }` expects `[this, callee, arg1..argN]` on
the value stack and reads the argument slice in place (no args-vector
build, no `Vec` alloc). `compile_arguments(args, allow_fast)` returns
`Some(argc)` for ≤ `FAST_CALL_MAX_ARGS` (64) plain arguments, `None` for the
vector form — `allow_fast` is false only for `SuperCall`, whose VM handler still
pops from `args_base_stack`. `new` with plain arguments uses the same fast form:
`Step::ConstructFast { argc, span }` expects `[callee, arg1..argN]` and runs the
shared construct core without the vector protocol (`do_construct_fast` in the
interpreter, `Helper::ConstructArgs` in the per-step JIT, `Op::ConstructArgs`
in the opt lift); spread or >64 arguments keep `ArgsBase`/`ArgsPush`/`Construct`.
`BinaryImm { op, imm }` is emitted only
when the RHS is a `Number` literal (a `Str`/`Null`/`Boolean` RHS goes
through coercions and must stay a generic `Binary`).

## 7. Leaf-inline runs on the CALLER'S Vm (Cut 25)

`CompiledBody::leaf` marks a certified body whose steps let a call to it
run in place on the caller's Vm (`do_call_fast` / `Step::Construct` →
`run_leaf_body`): no execution-context push, no pool round-trip, no frame
re-alloc (~82ns/call). Three contracts keep it correct; break any of them
and you get wrong behavior only when an uncertified caller with try/with/
for-of/destructure state calls a leaf:

- **`steps_are_leaf` must exclude every step that reads the running
  execution context or writes a shared VM stack.** An inlined body sees
  the CALLER'S env (`CreateFunction`/`CreateArrow` capture
  `running_context()?.lexical_environment` — a leaf closure would capture
  the caller's bindings), so all reference machinery (`LoadIdent`,
  `Resolve*Ref*`/`GetVarReference`/`Put*VarReference`), `NewTarget`,
  super/private steps, env-machinery steps, and sloppy mapped
  `CreateArguments` (reads the context's `function`; strict unmapped is
  fine — it reads only `call_args`) are out. When you ADD a new Step,
  decide its leaf safety explicitly — the default for anything touching
  `agent.running_context()` or `try_stack`/`pending`/`for_of_*`/
  `for_in_stack`/`destructure_*`/`env_stack` is exclusion.
- **`Break`/`Continue` are excluded from leaves (2026-09-02).** The
  COMPILED (JIT) leaf run of a certified body whose fast/general loop
  contains a transfer OUT of the loop corrupted the CALLER when the leaf
  was inlined onto its Vm: the statement after the call blanked output,
  called the wrong function, or panicked with an args-boundary underflow.
  The interpreter's in-place leaf routes breaks through
  `control_transfer` correctly (the "leaf's own Break/Continue are safe"
  reasoning below holds for `run_leaf_body`, not the machine code's
  loop-exit path), so the fix was to reject the steps in `steps_are_leaf`
  outright — such bodies run the general path (their own frame/buffer),
  which is exact. A switch's breaks never reach a leaf (the switch steps
  are excluded anyway).
- **`can_inline_leaf` guards the call site, not the body**: the caller's
  stacks must be EMPTY and the env chain at rest — `try_stack`, `pending`,
  `for_of_stack`, `for_of_boundaries`, `for_in_stack`,
  `async_for_of_stack`, and `destructure_stack` all empty, and
  `env_stack.len() == 1` (the JIT's compiled re-validation, Cut 68,
  mirrors this exact list plus `agent.realm_count == 1` — if you add a
  stack to `can_inline_leaf`, update `emit_leaf_state_at_rest` in
  `crates/jit/src/compiler.rs` and the `VM_*_LEN_OFFSET` constants in
  `crates/runtime/src/jit.rs` in the same change, or a stale-epoch cache
  re-stamp can wrongly reuse a verdict across a real state change). This
  is what makes the leaf's own
  `Return`/`Throw`/`Break`/`Continue` safe — they route through
  `control_transfer`/`throw_machinery`, which walk the SHARED stacks with
  the LEAF's (empty) handler table; with caller frames present,
  `find_finally_frame`'s `?` short-circuits and the close helpers would
  close the caller's iterators.
- **Run via `run_inner_inner`, never `run_inner`**: a leaf error must
  propagate raw to the caller's `run_inner`, which applies handler
  coverage, iterator close, and disposal with the caller's body and the
  restored `ip`. `run_inner`'s own error machinery would run those
  against the leaf's empty stacks/tables and close iterators that the
  caller's try was about to catch.

The inline save/restores every field the leaf can touch (`ip`, frame swap,
stack/list/completion/var_ref/array_index stack lengths, `completion`,
`acc`, `strict`, `body_context`, `chain_short`, `call_args`) on BOTH paths;
`self.global` needs no save because the path is gated on a single realm
(cross-realm dispatches fall through to `call_inner`). Construct inlining
needs the certified-construct conditions PLUS `is_method`: `{ method() {} }
is a certified leaf whose `new` must throw "not a constructor" — the
language-area sweep fixture
`expressions/object/method-definition/name-invoke-ctor.js` caught exactly
this. Edge-case matrix: `scratch/leaf_inline_probes.js` (gitignored).

## 8. Register leaf bodies (Cut 35 slice 1)

A leaf body whose steps all lower to `LeafOp`s (`CompiledBody::leaf_ops`
is `Some`) runs on a dedicated register executor (`run_leaf_regs` /
`run_leaf_ops`) instead of the step dispatch loop. The register model is a
single accumulator (`Vm.acc`) plus the leaf's frame segment, capture
context, and (for per-iteration reads) lexical env — no value-stack
push/pop, no `ip`, no completion, no `strict`, no `chain_short`/array-index/
arguments state.

- **`lower_leaf_ops` accepts only left-leaning straight-line shapes**: a
  binary's left operand must be the accumulated value and its right a
  directly-addressable operand (frame slot, depth-0 context slot, depth-0
  per-iteration slot, or const). A right-leaning `a + (b + c)` temp, a
  `Dup`/`Pop`, a `return` followed by dead code, any jump/branch, any
  depth ≥ 1 context read, or a fall-off body → `None` (step path). This is
  a strict subset — when in doubt, a body stays on the step path.
- **`LoadContext`/`BinContext` must skip context-transparent envs**: the
  step path's `context_chain_env(0)` walks out past a named function
  expression's self-binding scope (holds the function itself at slot 0)
  and per-iteration copies before reading the capture context. Missing
  this walk, a `return (x) => x + a` inside `function mid() {...}` reads
  `mid` instead of `a` (the self-binding env's slot 0).
- **The frame can alias the caller's argument region**: `LeafFrame::Alias`
  when `this_slot.is_none()`, `frame_size == arity` (every slot a param),
  and `argc >= frame_size` — no argument copy, no frame push, and the
  post-run truncate is skipped (the caller discards the aliased slots).
  `LeafFrame::Pushed` covers the rest (missing args → `undefined`, `this`
  slot, var/TDZ slots). A register body's `StoreReg` may write the aliased
  slots — the writes are discarded by the caller's truncate.
- **`do_call_fast` runs register leaves directly**: no
  `run_leaf_call`/`run_leaf_body` indirection and no completion
  round-trip (a register body always completes `Return`); the
  `OrdinaryCallBindThis` logic is the shared `bind_this_value` helper. The
  construct path (`run_leaf_construct`) still routes through
  `run_leaf_body` → `run_leaf_regs` with `LeafFrame::Pushed` (it needs the
  completion for the base-constructor object-return rule).
- **A leaf's capture context is always empty** (leaves create no closures,
  so nothing is captured into them), so `new_body_context` always returns
  `None` for a register body and the env setup never uses the arguments —
  which is what makes the aliased path safe passing no argument slice.
- **`StoreMemberName` rejects an `Acc` value** (Cut 35 slice 6): a
  computed-value store like `this.y = a + b` computes the value into the
  accumulator, and the object load would then overwrite it — the same
  restriction as the binary ops' right operand. The `Function/S15.3.5_A3_T2`
  fixture (`new Function("arg1,arg2", "...; this.y=arg1+arg2;...")`)
  wrote the object into `y` until the rejection was added. `SetCompletion`
  is skipped by the lowering (the register path's `Empty` maps identically
  to the step path's `Normal` for leaf callers), and a body ending in a
  store — or empty — now lowers (fall-off completes `Empty`).
- **`StoreMemberComputed` shares the step path's machinery** (Cut 35 slice
  7): `o[k] = v` lowers with the key + value as operands (neither may be
  `Acc` — the object load clobbers), and both the op and the
  `AssignMemberComputed` step's plain `=` branch call the extracted
  `assign_computed_plain` (nullish check, fast array element write,
  `to_property_key` + `assign_member`) — extend the helper, not the two
  call sites separately.
- **A `tdz=false` frame-slot receiver fuses into the computed store**
  (`StoreMemberComputedSlot`): `o[k] = v` lowers to one op instead of
  `LoadReg` + `StoreMemberComputed`. It reads the object from its slot
  BEFORE the key/value operands resolve — the order the separate
  `LoadReg` gave — so a `PostInc` key that writes the receiver's own slot
  cannot change what was captured. The JIT arm emits that same order
  (`load_slot` → operands → `emit_computed_store`); do not move the load
  after the operands. Adding ANY `LeafOp` means the full mirror set:
  `run_leaf_ops`, `lower_step`, `lower_leaf_ops`' accept-list,
  `trace_leaf_op_heaps`, `leaf_op_touches_slot`, `leaf_op_has_heap_const`,
  `leaf_op_reads_per_iter`, and the JIT's `load_const` reg-operand table
  (`crates/runtime/src/jit.rs`) — that last one is in another crate, so a
  missing arm is not a compile error but `unreachable!` at runtime.
- **`GetMemberName`/`GetMemberComputed` reads** (Cut 35 slice 8): `o.x` /
  `o[k]` in value position lower with the object in the accumulator (the
  computed key a direct operand, never `Acc`), sharing the step path's
  `get_member_name`/`get_member_computed` helpers (nullish check,
  member-cell cache, fast array element read, property-key conversion).
  Reads compose with the other register ops (`return o.x + 1` lowers),
  and getters run through the same agent-side machinery on this Vm.
- **`RunRegBody` runs register-lowered LOOP bodies** (Cut 35 slice 9): the
  certified canonical `for` and for-of/in bodies lower via
  `lower_leaf_ops` (the value-free `ListBegin`/`ListEnd`/reset/normalize
  wrappers are skipped) and run in one dispatch against the current
  frame. The register ops address slots via `frame_get`/`frame_set` — the
  leaf path resolves through `leaf_frame_base` (the stack segment), the
  script path through the inline `Frame` — so the same ops serve both. A
  body with a jump/`PushAcc`/two-read shape stays on the step path; the
  accumulator-loop counter survives via the step's save/restore.
- **Fused member reads + spills** (Cut 35 slice 10): `GetMemberNameLocal`/
  `GetMemberComputedLocal` fuse a frame-slot object into the read (one
  dispatch, `tdz` carried); `PushAcc` spills the live accumulator onto the
  value stack when an op must overwrite it; `BinAccPop` pops it back as
  the binary's left operand; `BinLeftReg` computes `frame[slot] op acc`
  for a combine whose left is a frame slot and whose right is the
  accumulator's live value. The shadow stack gained `RegOperand::Spilled`
  (consumed only by `BinAccPop`; any other load of a spilled operand
  rejects the body). `n += o.a + o.b` now lowers to a six-op body in one
  dispatch.
- **`BinLeftReg` reads the frame slot at the combine — after the
  accumulator value was computed** (Cut 35 slice 10). That is safe ONLY
  for `tdz=false` slots: a member read's getters cannot reach the body's
  own frame slots (they run in other functions with no handle on this
  frame), and the accepted shapes write no slot between the load and the
  combine. The lowering rejects `tdz=true` slots (the step path must
  throw the TDZ ReferenceError before the reads run). The op preserves
  operand order (`n + sum`, never `sum + n`) — the string-concat probe
  catches a swap. A captured/constant left with a computed right (`x +
  o.a` with `x` captured) still cannot lower: the capture context is
  reachable by other closures, so its slot can be mutated by a getter.
  The spill is only emitted when the value below the popped object is a
  live `Acc` — a computed `Acc` key is rejected in the fused computed
  read because the spill would push the key, not the live value.
- **The member value cache is generation-validated** (Cut 35 slice 11):
  `member_cell_get` fronts its slot cache with (object id, name,
  generation, value) — a generation match returns the value with no
  property-vector borrow. This is sound ONLY because every own-property
  mutation of an Ordinary/Array object bumps the generation, including
  the in-place paths that previously missed it: `set_key`'s in-place
  write, `array_element_write`'s element write and dense append, and
  `array_define_own_property`'s dense append (`length` update). If you
  add a new path that mutates a property-vector entry in place (a
  `*slot = value` on `props`), it MUST bump — a stale cached value would
  be returned otherwise. The extra bumps cost the write-side chain cache
  and for-of caches spurious misses (re-validated, correct), never stale
  `GetMemberNameLocal` reads its frame slot by reference and
  tries `member_cell_get` before cloning the value for the full fallback
  (one fewer refcount bump per hit).
- **Call-site leaf caches** (Cut 35 slice 12): `fast_call_core`'s
  leaf-run block is extracted into `run_inline_leaf` (takes the
  `LeafEntry` by value), and the resolved entry is cached per call site
  on the first call. The global cache (`global_leaf_cells`, name →
  entry) is validated by the global object's identity + generation —
  sound only because slice 11 made every global mutation bump. The slot
  cache (`slot_leaf_cells`, frame-slot index → entry) is validated by
  the callee's `heap_payload` (the raw leaked-Rc pointer): the cache
  holds the callee Value so the closure's allocation can never be
  recycled, making a payload match exact — a reassigned slot misses and
  re-resolves. Both cache-hit paths must re-check `can_inline_leaf` and
  `realms` per call (they are per-call-site state, not callee
  properties). `Value::heap_payload` is `None` for doubles.
- **The array element and length reads are generation-validated** (Cut 35
  slice 13): `array_element_get` fronts its slot cache with (id, index,
  generation, value) and `array_length` with (id, generation, length) —
  a generation match skips the property-vector borrow and validation.
  Sound for the same reason as the member value cache: slice 11 made
  every array mutation (in-place element writes via `set_key`/
  `array_element_write`, dense appends, length updates, defines,
  deletes) bump the generation. The for-of fast path re-reads the
  length and each element every step (stock iterator semantics), so
  these caches are what make the array-iteration row fast.
- **Leaf binary fusions** (Cut 35 slice 14): `BinImmLocal` fuses
  `LoadReg`+`BinImm` (a frame-slot left with an immediate — `return x
  + 1`) and `BinCtxReg` fuses `LoadContext`+`BinReg` (a captured left
  with a frame-slot right — `(y) => x + y`), each one dispatch with the
  `tdz`/env-walk semantics of the parts preserved. Safe because the
  two reads (env + frame) have no side effects between them, so the
  step path's evaluation order is unchanged. The `Binary` arm's `else`
  is a `match (left, right)` with the fused case first — add further
  fused source pairs there (e.g. `Reg`+`Reg`) rather than emitting
  `load_operand` + `Bin*`.
- **The `Construct` step shares the leaf cache** (Cut 35 slice 15): the
  certified construct-inline verdict (`construct_inline` — leaf body,
  base kind, no fields/private methods) rides on `LeafEntry`, and the
  `Construct` handler reads `leaf_lookup` instead of the
  `ecma_functions` HashMap. A construct-inline body is always a leaf,
  so the leaf cache's filter is correct; arrows/classes/derived
  constructors are not `construct_inline` and fall to the general
  `fast_call_core`. If you extend `LeafEntry`, update both the agent
  `leaf_lookup` population and the slice-12 cache-write clone in
  `fast_call_core`.
- **The accumulator-loop counter read lowers too** (Cut 35 slice 16):
  `RunRegBody` gained `push_counter` (the saved counter is pushed at
  entry) and `LeafOp::LoadCounter` pops it; `Step::PushAcc` lowers to a
  `RegOperand::Counter` shadow entry consumed by `load_operand`. At most
  one counter read per body (the counter is pushed once), and a counter
  in a store key/value or binary right position is rejected (the
  operand loader cannot pop there). The two `RunRegBody` emission sites
  scan the body slice for `Step::PushAcc` to set the flag — if you add a
  third site, mirror that.
- **The slot-callee call-store fusion** (Cut 35 slice 17):
  `emit_statement_store` recognizes the tail pattern `LoadLocal(args),
  CallFastSlot, FusedStoreLocal` and replaces it with
  `CallFastSlotStore` (arg slots read in order with `LoadLocal` TDZ
  checks, the slot-callee call via `do_call_fast_slot`, the result
  stored with the `FusedStoreLocal` TDZ check). The pattern only fires
  on a real `CallFastSlot` emission (its guards already passed) with
  plain slot args — member/nested/compound/expression-position shapes
  keep the step path. `CallFastSlotStore` is excluded from
  `steps_are_leaf` like the other call steps.
- Errors propagate raw to the caller's `run_inner` exactly like a
  step-path leaf (a register body may throw from `apply_binary`/TDZ
  checks). Register-op semantics mirror the step semantics 1:1 — when you
  extend `LeafOp`, extend both `lower_leaf_ops` and `run_leaf_ops` and
  keep the mirror exact.
- **Do not wrap `run_leaf_ops_inner` in `let result = …; if result.is_err()
  …; result`.** `Result<Completion, JsError>` is 48 bytes; binding it and
  returning the binding makes the wrapper materialize and copy it on every
  `RunRegBody` visit (measured `opcost --jitless` 78→91 ms, `own_read`
  jitless 27→33 ms). Match on the call result directly and handle the error
  in the `Err` arm (the append-loop builder flush belongs there).

## 9. Fused global calls reorder GetValue after the arguments (Cut 35 slice 2)

`CallFastGlobal` (compiler branch in `compile_call`, handler
`do_call_fast_global`) fuses a plain call to a declared top-level
`var`/function global into one step: the receiver push and the callee load
vanish, the handler reads the global cell (`load_global_value`) and passes
`undefined` as `this`. The compile-time guard is narrow — no `?.`, no
`with`, no `eval` identifier, `chain_depth == 0`, ≤ 2 plain args, and
`binding(name) == BindingLoc::Global` (only certified top-level scripts
carry `script_globals`, so the fuse never fires inside function bodies).

- **The callee GetValue runs AFTER the arguments** (spec 13.4.3 evaluates
  the callee in step 2, the args in step 4): the fused handler reads the
  global cell only once the args are on the stack. This is unobservable
  for a declared var's data property; the divergence needs a declared
  global redefined as an accessor with side effects, which the
  certified-script model (direct-mapped `global_cells` cache) treats as
  out of scope. If you extend the fused shape, keep this tradeoff in
  mind — a fixture could someday catch it.
- **The global fuse requires the callee NEVER-ASSIGNED and no call-like
  args** (the slice-2 probe caught `f(f = g)` calling the NEW `f` on the
  global-only path): the compiler checks the script's assigned set
  (prepass, now walking function bodies so an uncertified function's
  write to the name counts) and that no argument contains a
  `Call`/`New`/tagged template (a builtin like
  `Object.defineProperty(globalThis, ...)` could rewrite the global
  callee). `CallFastSlot` (a frame-slot callee — a certified-value var)
  needs only the direct-arg-write check (`expr_assigns_name`): a
  certified script's args can write a declared var only directly, and a
  slot read is side-effect-free.
- **`compile_call_args_guarded` skips the guard at `chain_depth == 0`**:
  `chain_short` is set only inside a chain and cleared by the outermost
  chain node's `ClearChainShort`, so the `JumpIfChainShort`/`Jump` pair is
  dead outside a chain. The skip also covers paren'd chain callees
  (`(a?.b)()`, `(a?.(x))(y)`): the chain ends at the paren, so the call
  must RUN on the chain's value (throwing on `undefined`) — a stale guard
  there would wrongly skip it.

## 10. The frame-slot gate certifies global-blind callables (Cut 35 slice 3)

A slotified script (Cut 16: declared vars live in frame slots, the loop
counter in the accumulator, epilogue write-back) is a stale-global window:
while the slots are authoritative, the global object holds the initial
values, so ANY callable that can observe the global object (read/write a
declared var, touch `globalThis`, run `eval`/`with`, escape a closure)
forces the whole script back onto the global path. Slice 3 certifies
callables that provably cannot observe it:

- `certified_functions` (fixpoint over the top-level function
declarations): a body may read/write only its params, locals, undeclared
names (real global properties — never stale), and the stable
entry-instantiated bindings of other certified functions (whose names are
never assigned); it may create certified closures (function/arrow
expressions with global-blind bodies) and call certified functions, but
no `this`/`super`/`eval`/`with`/`try`/`switch`/`for-in`/`using`/
`globalThis`-family names, no uncertified calls. Recursion never
certifies; an assigned name is never a candidate.
- `certified_value_expr` + `collect_var_certs` extend the top-level call
gate to vars holding a certified value: a certified closure, a literal,
or a certified-call result (the callee's return is itself certified —
`certified_return_certs` fixpoint over the declarations' `return`s).
Multiple assignments AND; compound/`++`/`--` marks the var unknown.
- **Certified functions stay GLOBAL bindings** — never slotted: their
  stable entry-instantiated function objects sit on the global object
  (`global_declaration_instantiation` hoists them), so `binding()` returns
  `Global`, top-level calls fuse (`CallFastGlobal`), and the `FunctionDecl`
  statement compiles to nothing on the frame path.
- **The gate is all-or-nothing per script** and the analyses are purely
  syntactic (they run in `analyze_script_scope` before compilation, with
the assigned set collected by a prepass). When you extend it, the danger
is a WRONG CERTIFICATION (a stale-global read inside a certified body) —
the 15-case probe `scratch/certified_fns_probe.js` has the regression
cases; the full sweep is the backstop.

## 11. The certified for-of/for-in do-while back edge (Cut 35 slice 18)

The certified loop was `[Fetch; body; Jump(top)]` — the back-jump was one
of the three per-element dispatches. The protocol steps
(`ForInNext`/`ForOfNext`/`ForOfNextBindLocal`) now carry `back`, and the
loop shape is a do-while: the prologue fetch at `top`, the body, then a
**duplicate fetch at the loop bottom that IS the back edge** (its `back`
targets the head bind / body start above). A straight-line body has no
per-element jump dispatch (the array row drops ~2-8ms).

- **`back` = the step right after the PROLOGUE fetch** (`step_index + 1`):
  the head bind when not fused, the body start when fused. Pointing it at
the body start for a NON-fused head leaves every element on the value
stack (the bind never runs) and grows the stack per iteration.
- **The `continue` target is the per-iteration copy (captured heads) or
the loop-bottom fetch itself** — the copy must run between the body and
the fetch, exactly the old `Jump(top)` ordering. A `continue` falls into
the copy/fetch and re-runs it.
- **`resolve`'s `Fixup::ForInNext`/`Fixup::ForOfNext` must pattern-match
`{ done, .. }`** to preserve the compiler-patched `back` — reconstructing
the variant would reset it to 0. `ForOfNextBindLocal` already did this.
- **The generic (uncertified) paths keep the `Jump`**; their `back` is
just the next step (fall-through equivalent, no behavior change) because
their back-edge restore steps (`ForOfRestore`/`ForInRestore`) must still
run per iteration.
- **The `ForOfBoundary` span `[top, end]` is unchanged** — the loop-bottom
fetch sits inside it, so `close_for_of_upto` (external transfers) behaves
identically.
- A body that lowers to `RunRegBody` can't contain a continue (register
ops reject jumps), so the do-while applies there unconditionally; the
`RunRegBody` truncation keeps the prologue fetch (it precedes
`body_steps`), so the patched `back` stays valid.

## 12. The dedicated loop-counter field must be contained at leaf runs (Cut 35 slice 21)

`Vm::loop_counter` holds the accumulator-path fast loop's counter (since
slice 21; previously `Vm::acc`). `steps_are_leaf` ALLOWS the fast-loop
steps (`FastLoopHead`/`RunRegBody`/`PushAcc`/... are not in the exclusion
list), so a leaf-inline body can itself contain a fast loop that runs on
the CALLER's Vm. `run_leaf_body` saves and restores `loop_counter`
alongside `acc` — a leaf's `FastLoopBind` overwrites the field, its
`FastLoopStore` writes it back to the leaf's own binding, and the restore
brings the caller's live counter back. If you touch the leaf save/restore
set, `loop_counter` must stay in it; the probe
(`scratch/slice21_probe.js` checks 7-9) covers a leaf-with-loop called
from a fast loop, two-level nesting, and a throwing leaf (the error path
restores too).

- A register body (`RunRegBody`) no longer touches the field's storage:
  `LoadCounter` reads it directly (no entry push), and the body ops clobber
  the accumulator freely. The old `push_counter` field is gone — do not
  reintroduce a stack round-trip for counter reads.
- `FastLoopVar::Acc` is renamed `Counter` (it means "the dedicated field").
  `FastLoopBind`/`FastLoopStore` are emitted with the SLOT/Global var (they
  move the counter between the field and the binding); `Counter` appears
  only in `FastLoopHead`.
- **Labeled transfers OUT of the loop are not acc-safe (2026-09-02).**
  The acc path syncs the counter to its binding with a single
  `FastLoopStore` at the loop's END step, so a `break`/`continue` to a
  label OUTSIDE the body (the loop's own label or an enclosing label)
  jumps past the sync — the binding then keeps its pre-loop value,
  observable after the transfer (`outer: for (var i = 0; i < n; i++) {
  ... break outer; }` leaves i = 0). `compile_for`'s acc decision now
  also requires `acc_body_label_transfers_inside(body)` (every labeled
  transfer in the body must target a label declared INSIDE it) and falls
  back to the slot path, whose head writes the binding every iteration.
  Unlabeled breaks/continues stay acc-safe (they land at the loop's own
  end/continue steps, before/at the sync). This is the compile-side
  counterpart of the section-7 leaf exclusion for `Break`/`Continue`.
- **The M6 hoist's body-read redirect (slice 3) has two hard gates.**
  A hoisted `for (…; K <op> RECV.length; …)` loop's fast copy lowers
  body reads of `RECV.length` to `LoadLocal` of the hidden hoist slot
  (`Compiler.hoisted_length`, set around the fast copy's `compile_for`;
  `compile_member` → `try_hoisted_length_read`). (1) Match the receiver
  by RESOLVED binding slot, never by name — a block `let`/`var`
  shadowing the name resolves to a different slot and must keep the
  member read. (2) The redirect must be OFF while compiling the
  guard-miss fallback copy — its hidden slot was never initialized, so
  a redirected read there would serve garbage. Nested hoists inside the
  fast copy save/restore the field (the outer redirect resumes after).
  The redirect is sound only because the probe verified the
  IntegerIndexed/no-own-`length` receiver and the slice-2 purity (no
  calls, no RECV writes) makes the length loop-invariant.

## 13. The loop counter is a raw f64 — the acc-path gates admit only Numbers (Cut 35 slice 22)

`Vm::loop_counter` is an `f64` since slice 22 (previously a `Value`): the
head's test is a direct f64 compare (JS relational semantics for two
numbers — NaN compares false, matching Rust) and the increment is
`self.loop_counter += delta`; `LoadCounter`/`PushAcc`/`FastLoopStore`
wrap the field into a `Value` once per read/write, never per head
dispatch. This is the FIRST structural lever that measured a real win
since the step-fusion floor: 5M-iteration isolated A/B (alternating
order, min-of-3, 14 runs per binary against the slice-21 tree) shows the
empty-head loop 59→35ms and the counter-read/arith rows 165→132/122ms.

**The soundness trap — an f64 cannot hold a non-Number, and the old Value
field kept them verbatim.** Two compile gates now restrict the acc path,
and every rejected shape falls back to the fused SLOT path (behaviorally
identical — the general machinery coerces):

- `for_init_counter_number` (the init): must be provably a Number — a
  numeric literal, `+expr` (always Number or throws, and the throw
  propagates before the store), or `-expr` on a provably-Number operand
  (unary minus on a BigInt yields a BigInt — excluded). A missing init,
  an expression head, or a multi-decl head whose LAST counter
  initializer isn't a Number (each initializer compiles in order, the
  last write wins) is rejected. There is NO conversion at `FastLoopBind`:
  binding a String init to `ToNumber` would make the body read the
  coerced number instead of the raw String — wrong on the first
  iteration.
- `acc_expr_safe`'s statement-position `counter = expr`: the RHS must be
  provably a Number (same `expr_is_number` set). `i = i`/`i = i + 1`/
  `i = "x"`/`i = 1n` all reject to the slot path; `i = 5` stays on the
  acc path.

The runtime carries `debug_assert!(value.is_number())` on the gated
bind/store conversions (`unwrap_or(0.0)` in release — a gate bug must
never panic the process). `run_leaf_body` still saves/restores the field
(now a plain f64 copy), and `Vm::new`/`reset` seed `0.0`.

## 14. Fused call args read straight from the caller's frame slots (Cut 35 slice 23)

The fused `CallFastGlobalStore`/`CallFastSlotStore` steps used to push
each argument from a caller frame slot onto the value stack, then the
leaf-inline callee re-read it from that stack region. Since slice 23 the
steps TDZ-check the slots and pass their base to the call core; a
**register leaf whose frame is exactly its parameters** runs with
`LeafFrame::CallerSlots { base }` — the caller's `leaf_frame_base` stays
active and a new `Vm::leaf_frame_offset` addresses its slots directly
(no push, no aliased stack region, nothing unwound). This is the second
structural lever to measure a real win: the call rows drop ~12-16%
(`n = f(n)` 5M 254→223ms, closure-capture 303→253ms on a min-of-5
Rust-side probe, both worktrees).

- **The gate is `ScopeInfo::args_alias`**: `frame_size == arity` (no
  `this`/`arguments`/`var` slots) AND no param is ever assigned — the
  assigned-name collection walks nested closures too (a closure writing
  a captured param writes the binding). The runtime also requires
  `ir.leaf_ops` (register body) and `argc == frame_size`.
- **Read-only is what makes the alias sound**: the callee's `StoreReg`
  can only target a param (the frame IS the params), and the gate makes
  those impossible, so the aliased region is never written. A
  param-writing leaf, a var-slot leaf, `this`, `arguments`, a step-path
  leaf, or a non-leaf falls back to materializing the args on the stack
  and the normal Alias/Pushed/step paths — behaviorally identical.
- **The fused steps keep their TDZ checks** (moved ahead of the call —
  the callee would otherwise read an uninitialized caller slot). The
  `CallFastGlobal`/`CallFastSlot` (non-store) steps still pass `None`
  (their args are compiler-pushed stack values).
- **`leaf_frame_offset` is never active across a nested call**: a
  `CallerSlots` leaf contains no call steps (it's a register leaf), so
  the offset needs no save/restore in `run_leaf_body` or the construct
  path. `run_leaf_regs` saves/restores it like `leaf_frame_base`.
- **Do NOT add a second `run_leaf_regs` call site in `run_inline_leaf`**
  (the debug-stack trap): with `#[inline(always)]`, the whole register
  dispatcher gets duplicated into `fast_call_core`'s per-recursion-level
  debug frame — a step-path leaf recursion (`fast_path_function_
  declarations`' `g(5)`) that passed at the default test-thread stack
  overflowed and needed `RUST_MIN_STACK` 4MB. Decide the `LeafFrame`
  first, keep ONE `run_leaf_regs` call and ONE result-placement tail
  (the `pre_call` base: `stack.len()` for a fused site, `stack.len() -
  argc` otherwise).

## 15. `Vm::acc` is dead at every leaf-inline call site (Cut 35 slice 25)

`run_leaf_regs` and `run_leaf_body` no longer save/restore the
accumulator: `acc` is read ONLY by the register executor (`run_leaf_ops`
— the `LeafOp` match), the step path never reads it, and every
leaf-inline call site (the `CallFast*`/fused-store/`Construct` steps)
sits in a step-path body where the caller's `acc` is dead. A register
body's first op always loads the accumulator from scratch (the lowering
starts from a load), so no leaf reads a pre-existing `acc`. If you add a
step that reads `acc`, or a leaf-inline caller that can hold a live
`acc`, the saves must come back. The `loop_counter` save in
`run_leaf_body` stays (a step-path leaf's own fast loop must not
clobber the caller's live counter); `run_leaf_regs` never needs it (a
register body cannot contain a loop — the register lowering rejects
jumps).

## 16. The number-number binary inline must cover the full arithmetic set (Cut 35 slice 26)

`run_leaf_ops`' `BinImm`/`BinConst`, the step `BinaryImm`, and
`binary_inline` all inline `apply_binary` for two numbers (skipping the
coercion call). `Sub`/`Mul`/`Div`/`Rem` were covered everywhere, but
`Add` — the most common op — was missing from the acc-combine arms and
`Exp` from all of them, so `(x + 1) + 1` chains went through the general
evaluator (~7ns/op vs ~3.7ns inlined). When you extend the inline sites,
keep all six arithmetic ops (`Add`/`Sub`/`Mul`/`Div`/`Rem`/`Exp`)
consistent — the fused shapes (`BinImmLocal`/`BinCtxReg`/`BinAccPop`/
`BinLeftReg`) already had `Add` via `binary_inline`; `apply_binary` for
two numbers is a plain float op, so the inlines are exact. The
`BinContext`/`BinPerIter` arms route through `binary_inline` too.

**The string-string `Add` case is handled the same way (Cut 35 slices
29-30).** `binary_inline`'s Add arm routes two strings to the rope concat
via a `#[inline(never)]` `concat_strings` helper. Two traps: (1) do NOT
inline the concat body into `binary_inline` — it's large and gets
replicated at every register-op call site, costing +3-6ns/call on the
closure/call rows (icache); (2) the rope `concat` takes
`&Handle<JsString>` and returns `Handle<JsString>` (the node IS the
box), so use `Value::as_string` (the Rc round-trip) rather than a
borrow — `as_string_ref` was removed as dead. Route new binary leaf ops
through `binary_inline` (not a bare `apply_binary` call) so the number
AND string fast paths automatically apply — `BinConst` was the last
straggler and the bench's `s += 'x'` body needed it to see the win.

**The string box IS the rope node (Cut 35 slice 30).** `JsString` is one
enum — `Flat(Arc<[u16]>)` or `Rope { left/right:
`Option<Handle<JsString>>, len, depth, flat }` — so an append is a single
allocation; the children are the operands' own `Handle`s (Rc bumps).
That makes `JsString` `!Send` (the well-known-symbol table went
`thread_local` — per-agent anyway) and its `Drop` must be iterative
(`Option::take` + `Rc::try_unwrap` worklist — cloning the children
instead silently recurses at dealloc and overflows the stack). Rope
clones get fresh flat caches (no sharing). The 56-byte enum also trips
clippy's `large_enum_variant` on AST nodes embedding it (`ExportDecl`,
`StaticElement`) — targeted allows with comments.

**Small strings live INLINE in the box (Cut 67).** `JsString::Small { len,
units: [u16; 16] }` holds ≤ 16 code units in the box — one arena
allocation instead of a Vec + Arc + box for tiny strings (literals via
`from_utf16`/`from_utf8`, concat results ≤ the threshold via `concat`'s
small path). Traps: (1) `as_slice` on a `Small` borrows the BOX (not an
Arc) — valid while the owning handle is alive because the arena never
moves boxes, but never hold the slice across a path that could drop the
last handle; (2) every JsString match (`Trace`, `len`, `as_slice`,
`depth`, `flatten_into`, `Clone`) must cover the new variant — the enum
is fully encapsulated in `crates/crux/src/string.rs`, so a new variant
breaks only that file; (3) the concat leaf-merge branch (`len` 17-128)
accepts `Small` operands alongside `Flat` — a `Small` + `Small` of total
> 16 must not fall through to a ConsString node; (4) the JIT's
`concat_strings` helper and the interpreter's `binary_inline` share the
same `JsString::concat`, so a string-representation change shows up in
both paths — measure both when A/B-ing.

## The Vm pool hands out only reset Vms

`Agent::vm_pool` is `Vec<Box<Vm>>` — boxed so a take/return moves a pointer
instead of the ~1.1KB `Vm` (the non-leaf call was memcpy-bound before: 37.6%
of the profile under `run_compiled_body`/`return_vm`). The `vec_box` allow on
the field is deliberate: `Vec<Vm>` moves the element, which is the cost being
removed. `take_vm` returns `Box<Vm>` and `return_vm` takes one; every
non-leaf call (`run_compiled_body`, both construct paths, `eval_program`,
`try_leaf_call`) takes and returns one, and the pool's `Trace` iterates the
boxes (`Vm` must still be `Trace`, and `vec_box` does not change that).

- **The invariant is "a pooled Vm is clean by construction"**: `return_vm`
  ALWAYS fully resets the Vm before pooling (the GC-4 frame/stack/env reset,
  with `Vm::reset_for_pool` keeping the Vm's own env when no context is
  running), and `take_vm` only calls `Vm::rebind` (env + strict + env_stack).
  So any NEW path that puts a Vm into `vm_pool` must reset it first — the take
  side no longer covers a dirty push, and a dirty pooled Vm means a leak of
  WeakRef/FinalizationRegistry targets *and* a caller inheriting the previous
  run's state.
- The reset moved to the return side because it was 9% of a non-leaf call run
  twice (once per side). The GC-4 semantics are unchanged: a direct probe (a
  `WeakRef` to a frame-slot object created in a non-leaf call, 64 calls under
  `--gc-stress`) reports the same single-live target on both sides of the
  change.
- The pool is now the **fallback**, not the main call path: ordinary calls
  (certified, env-path, bound chains, tail-call bodies) and constructs (base,
  class-field, and derived including default-derived) run as nested activations
  on the caller's `Vm` (`Vm::run_nested_call` / `Vm::run_nested_construct`), host
  callbacks re-enter the innermost active Vm, and nested tail replacements
  preserve the caller below `Vm::nested_floor`. `VmScratch` carries the
  `args`/`args_base_stack` watermarks and full `SavedControl` isolation when the
  caller has control state. A new nested activation lane must save/restore every
  per-activation Vm field and env field it writes (see
  `slag-jit/reference/call-lanes.md` §47); what still takes a pooled Vm:
  script/eval/module entries, generators/async, builtin constructors,
  class-field-initializer constructors, cross-realm, debug-attached,
  terminating, `Yield`/`Await` bodies. A derived constructor's `SuperCall` is
  admitted by `nested_construct_eligible` (`construct_gate`), while
  `nested_call_eligible`/`same_stack_eligible` keep excluding it.

## 17. A nested closure's `this` bails the ENCLOSING body's scope certification

`closure_expr_allows` (ir/, reached from `analyze_scope` via
`collect_captures`) rejects `ExprKind::This` (and `Super`/`Class`/
`PrivateIn`/`TaggedTemplate`/`MetaProperty`/`ImportCall`) inside ANY
nested closure — including a NON-arrow nested function whose `this` is
its own binding. So `function outer() { function C(x) { this.x = x; } ... }`
fails `collect_captures` → `analyze_scope` returns `None` → the WHOLE
outer body drops to the env-machinery path. The rejection is correct for
arrows (their `this` is lexical — it observes the enclosing body's
`this`), but a non-arrow nested function's `this` is its own and does not
need to bail the enclosing body. If you relax it, the sweep is the
backstop (a wrong certification here can read the wrong `this`).

Two consequences that look like separate bugs are the same gate:

- The body never reaches the JIT at all: `scope = None` → `ordinary_call`
  skips `run_compiled_body` (see the slag-jit skill's scope gate) — the
  JIT cache never sees the body, so "doesn't JIT with no lookup" is a
  scope failure, not an `emit_step` failure.
- The env path resolves loop `var`s through the environment chain per
  iteration. The construct-churn micro-bench measured ~5x slower in the
  function-wrapped form (107ms vs 21.5ms flat) purely from this: the
  timed body contained a nested `function C(x) { this.x = x }`,
  uncertified the whole body, and every `var n/i/o` access paid the env
  walk.

## The JIT back edge cannot target the function's entry block

Cranelift verifies a jump to the function's ENTRY block with "invalid
reference to entry block blockN" — a self-tail-call back edge to the body's
entry (Cut 46) must jump to a dedicated RE-ENTRY block instead: the entry
binds the params and falls into the re-entry block, which re-seeds the
per-run variables (working-stack base, loop counter, accumulator) and jumps
to step 0; the back edge targets the re-entry block. The entry block is the
first block to RECEIVE AN INSTRUCTION (not the first `create_block`), so the
entry's jump must be emitted before the re-entry block's contents, or the
re-entry block silently becomes the entry and the verifier fires. Step-0's
block is a plain block in this shape (the entry carries the params), so it
must not be sealed eagerly — `seal_all_blocks` closes it with the loop.

## Bench reality (Cut 2)

`cargo run -p cli --release -- --bench` bounces ±15% on this machine (the
array-iteration benchmark has ranged 13.7–19.1s across identical runs) —
only judge consistent multi-run deltas, never a single run. An empty
1M-iteration `var` loop alone is ~630ms of the ~1.19s arithmetic bench: the
loop machinery (dispatch + env resolution) dominates, so encoding fusion
moves numbers within noise, and the .notes/archive/perf/perf.md ≥5x gate needs structural work
(registers/accumulator, i.e. the plan's Cut 3), not more step fusion.

**The direct-mapped caches thrash with many keys — a realm-wide
measurement artifact (Cut 35 slice 5).** The bench evaluates each row
twice in ONE realm, so by the construct row ~30+ globals exist and the
32-entry `global_cells` cache (Cut 5) collides: the construct row's
`C`/`i`/`n`/`o` took the reference path on every access and the row
measured ~74ms vs ~36ms standalone for the identical loop. A bigger
`GLOBAL_CELLS` (256) fixed it; a row that measures slow only inside the
bench, but fast standalone, is a cache-collision artifact — check the
cache sizes before optimizing the machinery. The other direct-mapped
tables (`MEMBER_CELLS`, `LEAF_CACHE`, the for-of/element cells) are 16
entries and have the same failure mode at scale.

**Step fusion has hit the floor (Cut 35 slices 19-20, measured 2026-08-23).**
The dispatch is a jump table: removing a dispatch per iteration measures
ZERO (fusing the `FastLoopHead` into the register body — slice 19,
reverted — and fusing the global `CallFastGlobal`+store into one step —
slice 20 — both measured ~0ms on 5M-iteration A/B runs). The remaining
per-iteration costs are REAL WORK: the loop head's inc+test was ~11ns/iter
(the empty 1M `var` loop is ~12ms regardless of the dispatch count), and
the leaf-call core (cache check + frame setup + `run_leaf_ops` + truncate)
is ~20ns. Don't propose another step-fusion slice expecting a win. The
structural levers DID move numbers: the raw-f64 loop counter (slice 22)
cut the head and counter-read rows by ~5-9ns/iter (5M-iteration A/B:
empty-head 59→35ms, counter-read 166→132ms), and the caller-frame
argument aliasing (slice 23) cut the fused call rows by ~6-10ns/call
(5M: `n = f(n)` 254→223ms, closure-capture 303→253ms) — the first real
wins since the floor. The result-store side of the fused call (the
callee writing the target slot directly instead of the pop+store round
trip) was measured and REVERTED (slice 24, 2026-08-24): the direct
store needed `result_target`/bool plumbing through `run_inline_leaf`
and the store's TDZ check moved into the inlined tail, and the
5M-iteration probe showed a ~1.3ns/call REGRESSION on both call rows
(new ~237ms vs base ~229ms, consistent in both pair orders) — the
amortized Vec push+pop were cheaper than the plumbing to remove them.
Don't propose removing the result round trip again. The leaf-call core's
plumbing was then shaved (slice 25, 2026-08-24): the cache-hit global
validation reads the cached handle without cloning it (`global_matches`),
`bind_this_value` is skipped for the common no-`this`-slot leaf, the
`realms.borrow().len() == 1` check is a plain `Agent::realm_count`
`Cell` (exact: `realms` is only ever pushed), and the accumulator
save/restore is gone from `run_leaf_regs`/`run_leaf_body` — ~-1.6ns/call
on the call rows (z 198→190ms, f1 228→220ms). What remains in the core
is real work (`run_leaf_ops` dispatches + the required frame/completion/
env saves).

**External picture vs node --jitless (measured 2026-08-24).** The Cut 11
interp-vs-interp ratios (12-40x) collapsed to 2.1-13.3x across all 8
bench rows; function calls (the old 40x standout) is 2.4x after slices
23/25, array iteration is the closest row at 2.1x. The remaining gaps are
the non-core machinery: string concat ~12x after slice 28 (the rope
append/fold work — node's cons-string ropes)
and construct churn 12.9x (fast allocation) lead, then per-iteration 6.8x
(closure call/env). Measure node per-row in a clean context (`new
Function`, warmup then timed call) — an eval-in-shared-global harness
under-states V8's JIT badly (node array iteration measured 62ms vs 0.6ms
clean) and its jitless numbers too (88ms vs 25ms: the accumulated global
`var`s push the global object to dictionary mode). Cut 11's node numbers
reproduce only with the clean harness.

**A/B bench methodology: alternate the order.** The machine drifts within
seconds (a base-then-new pair can show a consistent +2-5ms "regression"
that is pure order bias — this mis-attributed slice 19's zero to code
bloat). Interleave base/new per pair and cancel the order; use a
5M-iteration isolated timer (not the full bench) to amplify the signal
above the load noise.

## Script/eval compiled bodies cache per source (Cut 63)

`run_script`/`perform_eval` re-parse the same source into a fresh AST every
call, so `eval_program` now consults a per-agent `script_bodies` cache
(`Agent::script_bodies`) keyed by the EXACT source `JsString` +
`(strict, fast_script)` — the compiled IR (and, via the shared per-body
`jit_info` fast pointer, the JIT machine code) no longer recompiles on
re-evaluation. Traps if you extend it:

- **The key is sound because the eval parse context only gates SUCCESS,
  never the AST.** The `EvalContext` (`in_function`/`in_method`/private
  names) decides whether `new.target`/`super`/`#x` parse (early errors)
  — a source that parses produces the same `Program` in every context, so
  the same compiled body is correct for all of them. The one flag that
  DOES change the compile is a direct eval's caller-inherited strictness
  (`strict_eval = strict_caller || script_is_strict(...)`) — it is part
  of the key.
- **The cache must be traced** (the bodies hold literal `Value`s) — the
  source KEY is a heap edge too, so trace it manually like
  `host_modules` (the generic HashMap trace visits values only).
- **Certified scripts still never JIT** — `eval_program` runs through
  `vm.start` (the pure interpreter); `run_jit_body` is only reached from
  `run_compiled_body` (ordinary calls) and the generator/async drivers.
  The cache's JIT benefit is latent: a shared body's `jit_info` would be
  warm if scripts ever become JIT-eligible.

## Function params are a shared site-level slice (Cut 64)

`EcmaFunction.params` is `Rc<[BindingElement]>`, shared across every
closure from the same declaration site via `shared_params` (keyed by the
shared body `Rc<Block>` — `shared_function_body`/`shared_arrow_body`/
`shared_accessor_body` are the canonical site identities). Traps:

- **The slice is immutable by contract** — it is shared across closures, so
  never mutate it (readers take `&[BindingElement]` via deref coercion;
  `record.params.clone()` in `ordinary_call`/`tail_prepare_ordinary` is a
  cheap Rc clone now, not a deep copy).
- **Keying on the body pointer is sound only because every body that reaches
  the caches is pinned**: a shared `Rc<Block>` from `shared_function_body`/
  `shared_arrow_body`/`shared_accessor_body` is held by an unbounded cache,
  so its address is never reused. The same pointer keys `compiled_bodies`
  (the compiled IR), not just `PARAMS_CACHE`, so a *transient* body is not
  benign even when its params are empty: the default constructor used a
  fresh `Rc::new` empty body, cached its empty compiled body, and dropped the
  body — a later real body allocated at the reused address then served that
  empty compiled body, so a real derived constructor ran an empty body, never
  called `super()`, and threw `this before initialization` at completion.
  Both default constructors now use `function::default_constructor_body`,
  pinned in a thread-local (base and derived separately). **Never hand
  `register_function`/`shared_compiled_body`/`shared_params` a body that is
  not pinned by one of those caches.**
- The compiler/analyzer (`analyze_scope`) iterates `function.params` —
  unchanged via deref.

## Closure instantiation is measured in the boilerplate (Cut 66)

The per-closure cost of `register_function`/`instantiate_arrow` (the JIT's
`create_function`/`create_arrow` helpers route through them) is dominated
by the fresh-function setup, and the fast paths have traps:

- **Use `JsObject::fresh_data_define_attrs(key, value, writable, enumerable,
  configurable)` for the function/prototype boilerplate** (`length`/`name`/
  `prototype`/`constructor`, restricted `caller`/`arguments`) — the
  explicit-attributes sibling of `fresh_data_define`. It skips the descriptor
  clone + ValidateAndApplyPropertyDescriptor table AND transitions the map
  with the non-default attributes (the old `define_property` path did NOT
  transition the map for non-all-true attributes, so the map read path
  never served `fn.length` etc. — the new path does, keep the dual-write in
  sync: a later set/define on the mapped key goes through
  `sync_map_after_define`/`map_set` and updates the inline field). Call it
  only on fresh ordinary objects with absent keys (a duplicate push would
  double the vector entry).
- **`shared_arrow_body`/`shared_function_body` recompute the cache key on
  EVERY closure** — `capture_source` cloned the running source + built a
  `JsString` slice per closure. Use `source_hash_at` (hashes the slice
  in place, no allocation) when the caller only needs the key.
- **`set_function_prototype` used to re-look-up `ecma_functions` by id** to
  pick the intrinsic (a second HashMap hit per closure) and the intrinsics
  table's `get` built a `JsString` per call. It now takes the
  generator/async flags from the caller and reads a fixed per-realm cache
  (`Intrinsics::function_prototype`) — when the intrinsic table grows, keep
  the function-creation names on that cache (the array is indexed by
  `function_prototype_index`).
- **`Map::transitions` is Fx-hashed** — every shape fork (property append)
  hashed the key with SipHash before. Don't reintroduce a slow hasher on a
  per-append hot map; the keys (atom ids / symbol pointers) are not
  attacker-controlled.
- **A creation site's static facts are cached once, not per closure**
  (`SiteTemplate`/`SiteCell`): the shared body/params/source, the body-directive
  strictness and the compiled body. See `.notes/perf.md` §2026-11-17 for the
  numbers. Do not resolve any of them per closure again — and do not defer a
  closure's boilerplate own properties without checking that
  `ensure_function_properties` derives AddRestrictedFunctionProperties from
  `[[ThisMode]]` (an arrow is lexical-this in both strictness modes).
- The residual floor is `ecma_functions` insert (identity-hashed already)
  + the two per-closure object allocations; the JIT's per-closure FFI
  overhead (~0.4µs) is the other half. A closure-creation loop measures
  ~1.4µs/closure after this cut (~20% faster than before).

## 18. The feedback probe keys by step index — account for the run loop's pre-increment

The `run_inner_inner` loop does `let step = &body.steps[self.ip]; self.ip += 1;`
**before** the dispatch match, so inside every step handler `self.ip` is
already `step_index + 1`. Any probe that records against a step index must
pass `self.ip - 1`, not `self.ip`: `Feedback`'s store is one record per step
(`Feedback::new(body.steps.len())`), and the JIT's `sites_from_feedback` — and
the lift's `Op::Call` `Imm::Int` — key by the true step index. Recording at
`self.ip` files every site one step too high, so the consumer finds no site and
the transform silently never fires (this is exactly the bug that kept I5c trial
splices inert). The regression is pinned by
`feedback::tests::records_key_by_the_executing_step_not_the_next`; mutate the
recorder back to `self.ip` and it bites.

## 19. Profile with `--profile prof`, not the release image's symbols

`tools/profile.py` names a sample by the PE unwind range containing it and
the PDB's *public* symbol at that range's start. The interpreter's dispatch
loop is one ~100 KB merged function whose start has no public symbol, so it
reports as whatever public symbol precedes it — which produced a confident
"57% in `Vm::setup_frame`" for a workload that never called it, and a
`builtin_handler::closure$0` that was really a hashbrown probe. Any
attribution from the release image is a guess about a neighbour.

`cargo build --profile prof -p cli` gives the same codegen with line tables,
and `llvm-symbolizer -f -i --obj target/prof/slag.exe 0x<base+offset>` names
the exact line and the inlined frames (`crate::ir::Vm::run_inner_inner
ir/`). Timings from that build are still release timings. Two traps:
- A sample outside the image is code in *another module*, not necessarily JIT
  code. The sampler resolves it to `(module, offset)` — `profile outside
  VCRUNTIME140.dll 0x1c17b 192` is the CRT's `memmove`, ~15% of the same-stack
  call lane on a recursion benchmark.
- Resolve that module **when printing**, never while sampling: the loader's
  API deadlocks if the sampling thread calls it while the engine thread — which
  may be inside a load — is suspended.
- Naive bisection by "which function is hot" wastes a build per guess. The
  flat self-time table cannot say which *caller* paid, so a slice chosen from
  it must still be A/B'd against its own previous commit, with a control row.

## 20. Annex B block-function slots: keep the var binding live and unstamped

The certified scan gives each sloppy block function a `block_slot` and, when the
hoist applies, a `var_slot`. Five traps live in that pairing:

- **Do not retire the var slot when the block closes.** `close_scope` adds a
  block's declared names to `retired`, which marks a flat slot free for reuse.
  A block function's name may also own the *live, function-scoped* Annex B var
  binding in `slots[name]`; retiring it lets a later `let x` reuse (and clobber)
  that slot. Skip retiring any name with an `annex_b` entry whose `var_slot` is
  `Some` (`{ function x(){} } { let x; }` in one body).
- **The block entry must not reset an existing var binding.** B.3.2.1 only
  *creates* the var binding when absent (initialized to `undefined`); an
  existing binding is left untouched, and B.3.3.3 copies the block closure in
  when the declaration statement is evaluated. A closure created before the
  block must still see the old value (node: `read()` before the declaration is
  the pre-block value). The old code emitted `Push(Undefined); InitLocal{var_slot}`
  at block entry — remove it.
- **A shadowing `let` must write its `shadow_slots` entry, with or without an
  initializer.** The init path consults `shadow_slots`, but the `let x;`
  (no-init) `BindingLoc::Slot` arm originally wrote `self.binding(name)`'s slot
  — the live var slot — with `undefined`. Route it through the declarator-span
  lookup too.
- **The fast-script path must bail on a nested block function/class that
  shadows a declared top-level name.** `analyze_script_scope` resolves a
  declared name to `LoadGlobal`/a frame slot regardless of the open block, so
  `{ log += f(); function f(){} }` at script level would read the global `f`.
  `script_stmt_allows` admits a nested `FunctionDecl` unconditionally; add the
  name-collision check (`block_decl_shadows_declared`) and return `None`.
- **Duplicate block declarations are *last wins*, not first wins.** B.3.3.4
  step 3 instantiates every declaration and `SetMutableBinding`s each in order;
  the env path must create/initialize the binding once and overwrite it for
  later declarations, and `FastScopeScan` must bail a duplicate to the env path.

A block function named `arguments` is **not** hoisted: step 22.f appends
`"arguments"` to `parameterNames`, so keep `param_bindings.contains` in the
hoist skip. Two SpiderMonkey staging fixtures expect the opposite; the
normative `annexB/language/function-code/block-decl-func-skip-arguments.js`
(which node also fails) requires the skip, so the spec wins.

## 21. `delete` over an optional chain yields `true`, not a TypeError

`delete a?.b` (and `delete a?.b.c`) is a chain expression whose operand
is a VALUE, not a reference, when the chain short-circuits — the delete
is `true` and no key expression runs. `compile_delete` handles a member
operand directly, bypassing `compile_expr_inner`'s chain wrapper, so it
must own BOTH halves:

- the chain-flag lifecycle: `enter_chain(operand)` before the member arm
  and `leave_chain(entered)` after it, or the `SetChainShort` a short
  circuit just emitted leaks into the next statement;
- the short-circuit result. `compile_delete_member` mirrors the
  optional-member READ discipline: `object; Dup;
  JumpIfNullishKeep(short); <DeleteMember…>; Jump(end); short: Pop; Pop;
  Push(true); SetChainShort`.

A NON-optional link whose object can short-circuit needs
`jump_if_chain_short` AFTER the object compiles (the stack then holds the
short-circuit `undefined`): `delete a?.b.c` with `a` nullish is `true`,
but `delete o?.missing.deep` throws — the `?.` did not short-circuit, so
`.deep` is a real member read on `undefined`. `delete a?.()` already
comes out right through the generic value arm (compile, `Pop`,
`Push(true)`). `expr_may_short_circuit` is false for a `Paren` object, so
`delete (a?.b).c` correctly throws.

## 22. The legacy `Function.prototype.caller`/`arguments` pair

The web-legacy shape (what V8, SM and the built-ins fixtures expect) is split
in two:

- `%Function.prototype%`'s `caller`/`arguments` MUST stay the
  `%ThrowTypeError%` accessors (get === set, enumerable false, configurable
  true): `test/built-ins/Function/prototype/{caller,arguments}/prop-desc` and
  `caller-arguments/accessor-properties` assert that identity.
- A SLOPPY ordinary function (`this_mode == Sloppy`, not a method, async or
  generator) gets its OWN `caller`/`arguments` accessors, materialized with
  its deferred boilerplate in `ensure_function_properties`
  (`define_legacy_accessors`). Their getters/setters are dispatched by
  intrinsic identity in `builtins::function::dispatch_call`.

`f.arguments` is the activation's arguments object, recorded on its
`ExecutionContext` (`arguments_object`) by function instantiation (env path)
or `Step::CreateArguments` (certified) and read back by matching the
context's `function`. `f.caller` is the nearest enclosing function context,
censored to null when the caller is not itself a sloppy ordinary function.

Traps:

- **A `.arguments` member read is an observation route** for the arguments
  object: `analyze_scope`'s scan and `script::body_observes_arguments` must
  mark it (otherwise the object is bound as `undefined`, or no slot is
  allocated, for a body that never names the identifier). An arrow's own
  `arguments` stays lexical (`allow_arguments`).
- **Every execution-context lane must fill `function`.** The certified
  construct lane and `tail_prepare_ordinary` skipped the store unless the
  body had an arguments slot; without it `f.caller`/`f.arguments` cannot find
  the activation and silently report null. Store it unconditionally.
- **An inlined activation has no context of its own.** A certified leaf runs
  on its caller's Vm and `tail_prepare_ordinary` replaces the frame; the
  caller is then the nearest enclosing function context, returned only while
  the innermost active run's `current_function` is that activation
  (`ir::is_running_activation`). A tail call's "caller" is the grandcaller.
- The `CreateArguments` record must be skipped when the running context names
  a different function (a leaf run pushes no context), so the caller's
  recorded object is never clobbered.

## 23. Fresh arguments objects: deferred storage, isolated maps, direct parameter bindings

- `ArgumentsSlots` carries `mapped: bool` and `bindings: Vec<ArgumentBinding>`
  (index -> formal name in ascending index order; empty when nothing maps).
  The runtime's read/write hooks (`crux::object::install_mapped_argument_hooks`,
  installed in `runtime::function::ensure_ecma_hook`) reach the parameter
  environment through `ArgumentsSlots.env`; there is no internal parameter-map
  object or per-formal getter/setter Function to allocate. Never use
  `bindings.is_empty()` as mappedness — use `is_mapped()` (snapshot does).
- The bindings are installed after the object-level `fresh_arguments_data_define`
  defines (index/length/callee), so that contract's "unmapped key" holds
  during creation.
- Small mapped arguments objects created through `fresh_arguments_data_define`
  live in the vector-free `props_deferred` map/field state, not in
  `properties`. `delete_key`'s Arguments arm must `materialize_properties()`
  before scanning `self.properties`, or `delete arguments[i]`/`length`/
  `callee` silently no-ops and snapshot restore leaves absent indices behind.
- Arguments shapes start from `canonical_arguments_empty_map(prototype)`, not
  `canonical_empty_map`: the Arguments kind bit in the EmptyMapCache key keeps
  their map ids out of the Ordinary transition tree. Their `in_fields` can be
  stale for mapped indices (the binding hooks own those reads), so a compiled
  map-id cell filled from an Ordinary object must never validate on an
  Arguments map.
- `fresh_arguments_data_define` skips the Arguments [[DefineOwnProperty]]
  hooks and assumes an absent, unmapped key; only the creation-time index/
  length/callee defines and the runtime's single `@@iterator` join may call it
  (the bindings are installed after the object-level defines).
- `arguments_fast_list` is the CreateListFromArrayLike/apply fast path and
  declines mapped (`!bindings.is_empty()`), accessor/absent indices and
  non-number/out-of-range lengths to the spec [[Get]] loop.

## 21. Canonical array-index checks must not use `f64::fract`/`trunc`

On the baseline x86-64 target (no SSE4.1) `number.fract() == 0.0` lowers to a
libm `trunc` call, which shows as a bare `trunc` symbol at ~4.5% self in the
`--jitless` navier-stokes profile (and is paid on every computed member
read/write with a Number key). Use `crux::convert::canonical_index(number)`
(an integral/range compare with an `as i64` round-trip, no libm) in
`to_property_key`, `get_member_computed`, `assign_computed_plain`,
`compound_member_computed`, `update_member_computed` and the JIT's
`fast_array_element_write`. `update_value` likewise checks `old.as_number()`
first: the generic `to_numeric` match inlined into it was 6.8% self on navier
jitless.

Cold step families (`cold_misc`/`cold_call`/`cold_scope`/...) return the
1-byte `ColdFlow { Next, Outcome, Error }` with the rare `Outcome`/`Error`
payloads parked on `Vm::{cold_outcome,cold_error}` and taken immediately by
`run_inner_inner`. Never return `Result<StepControl, JsError>` from them: the
~60-byte sret buffer makes the dispatch loop copy the `VmOutcome` payload
speculatively before reading the tag (8% of `run_inner_inner` on navier
jitless). Keep each handler body in an `#[inline(always)] cold_*_body` method
called once by the wrapper; a locally-invoked closure (or a `_inner` call) is
not inlined and moves the stall inside the wrapper (navier +3.8%).

## Validation loop

`cargo clippy --workspace --all-targets -- -D warnings` clean, then
`cargo test --workspace` green — then REBUILD the sweep
(`cargo build --release -p test262`) and run the full areas; the compiled
path is shared, so a local fix can regress anywhere. For an A/B regression
check, diff the fail+crash union against the parent worktree at
`C:/Users/T/Desktop/jsrt-parent` (at `8c2f0cf`; its sweep binary must be
rebuilt from that source). See the `slag-conformance` skill for the sweep
workflow and the load-dependent classification trap.
