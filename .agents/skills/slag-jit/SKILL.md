---
name: slag-jit
description: "Load when working on Slag's Cranelift JIT (crates/jit/src, crates/runtime/src/jit.rs, JIT-visible crates/runtime/src/ir/) — helper ABI registration, emit_step lowering, block sealing, dispatch sentinels, leaf-call probe, certified iterators (for-of/for-in/AsyncForOf*), suspension (Yield/Await resume dispatch), super access, new.target, or destructuring (Destructure* steps, flat binds). Traps: the four-file helper mirror, the pending-error ABI, the dispatch chain, the element-via-work-stack convention, the certified-callee lane's nested-context fields, the ForOfBegin boundary span, the compiled for-of close requirements, the sealed-block/back-edge rules, the for_of_advance core contract, resumable-body rules, the destructure rules (flat binds, for-head trap, close gates), the fused construct argument run (no deopt inside it), the script completion-register writes, the Cut 69 compile threshold, and the GC probe's allocation-counter gate."
---

# Slag JIT traps

The JIT (`crates/jit/src`) compiles certified `CompiledBody`s to Cranelift
machine code. `crates/runtime/src/jit.rs` owns the runtime side: the
`JitCallContext`, the `JitSlowPaths` helper table, and the helper
implementations that route compiled code back into the interpreter's
machinery. This skill covers the traps that cost real debugging time;
the interpreter-side VM traps live in `slag-bytecode-vm`.

## Where the traps live

The detail is split by area so you load only what the task touches. Every file
is under `reference/` beside this one. **Section numbers did not change in the
split** — an older note that cites `slag-jit` §18 means §18, wherever it lives:

```
§1-§4    reference/foundations.md
§5-§14   reference/syntax-features.md
§15      here
§16-§18  reference/call-lanes.md
§19      reference/member-reads.md
§20-§21  reference/call-lanes.md
§22-§24  reference/opt-tier.md
§25      reference/call-lanes.md
§26-§29  reference/opt-tier.md
§30      reference/member-reads.md
§31-§34  reference/opt-tier.md
§35-§36  reference/member-reads.md
§37      reference/opt-tier.md
§47      reference/call-lanes.md
```

| file | what is in it | open it when |
|---|---|---|
| [`reference/foundations.md`](reference/foundations.md) | the four-file helper mirror, helper signatures, the pending-error ABI and dispatch sentinels, the sealed-block rules | you add or change a helper, a call ABI, or a jump target |
| [`reference/syntax-features.md`](reference/syntax-features.md) | for-of/for-in lowering and close semantics, the register body, suspension (generators/async), destructuring, arguments/`typeof`, `super`, `new.target`, fused global/slot calls and the completion register | you touch a `Step` family or its interpreter counterpart |
| [`reference/call-lanes.md`](reference/call-lanes.md) | the leaf record and its revalidation, the compile threshold in `lookup_info`, the scope-vs-`emit_step` gates, the compiled self-call, the certified-callee lane, the optimizing tier's call lane | a call is slow, a body does not compile, or you touch `call_slow` |
| [`reference/member-reads.md`](reference/member-reads.md) | the read-side value cells and the store discipline, the helper-traffic census, the prototype-chain cell (identity and map-keyed arms, function receivers) | a member read misses its cell, or you add a cache |
| [`reference/opt-tier.md`](reference/opt-tier.md) | the speculation guard (`vm.ip` is not per-step), splice rules, the lift census, for-of/for-in lifting, the fused head, computed reads, the LICM hoist guard, read guards vs the leaf lane, the GC safe point, nested-run state restore | you work in `crates/jit/src/opt*` |

## The traps that cost the most, in one line each

Each of these has a section in the file named; none is guessable from the code.

- **A helper touches four files** (`foundations.md` §1) and its arity slip is
  silent — the runtime reads machine-code argument slots.
- **A shared helper signature's arity is part of the call** (`opt-tier.md` §38):
  one parameter too many and Cranelift's verifier rejects the body at assembly,
  `opt_lower::compile` answers `None`, and the body silently falls to the
  per-step tier (the two biggest corpus rows were doing exactly that).
  `call_helper` debug-asserts the count — pick the signature by the argument
  list, not by the helper's name.
- **Never add a jump into a sealed block** (`foundations.md` §4): Cranelift panics
  at compile time in `ssa::declare_block_predecessor`, and the *block name* you
  reuse is often the culprit (a duplicate `gated` did exactly that).
- **An intrinsic is selected by member NAME, and its runtime identity gate is
  ONE `%`-name**, so two intrinsics that share a name need a deliberate
  two-identity gate: the compile-time `find` in `compile_expr`'s
  `try_compile_intrinsic` picks the first `INTRINSICS` entry, and the JIT's
  `intrinsic_bits[kind]` holds a single expected callee. `has` is the worked
  case (`set_churn`/`map_churn`):
  - A UNIQUE name (`add`, `charCodeAt`, `split`, `forEach`) is a clean lane —
    `Set.add` landed this way (`"add"`, identity `%Set.prototype.add%`,
    receiver brand check in the helper): `set_churn` 27.3 -> 21.6 ms (-21%).
  - A SHARED name needs a second `Intrinsic` variant that is never
    name-selected (it reserves an `intrinsic_bits` slot via `intrinsic_name`),
    a gate `non_zero && (callee == bits[A] || callee == bits[B])`, and a fast
    block that BRANCHES on which matched to the matching helper. `Map.has`
    landed this way on the `SetHas` slot (`MapHas` reserves the bits): the two
    helpers each decline the other kind's receiver, so the callee-driven check
    is load-bearing — aliasing `Map.prototype.has = Set.prototype.has` makes
    `map.has(k)` a Set callee on a Map, which must still throw (the test
    `installed_jit_map_has_intrinsic_matches_the_interpreter` covers both
    directions). `map_churn` 20.7 -> 17.2 ms (-17%); `set_churn` unchanged.
  - The fast block's two branches each call `emit_intrinsic_hit` (baseline) /
    `emit_intrinsic_sentinel` (opt) to the shared `slow`/`merge`; seal each
    branch block right after the splitting `brif`, mirroring `ArrayAt`.
  - `String.indexOf` landed the same way on the `ArrayIndexOf` slot
    (`StringIndexOf` reserves the bits; the string helper declines a
    non-String receiver/search or non-Number `from`, and also skips the two
    `ToString` owned-clones the builtin paid): `strings/search_slice`
    9.9 -> 7.1 ms (-28%), the indexOf-only probe -51%.
  - `String.slice` is a single-identity lane (its name is unique — Array.slice
    is not intrinsically handled, so an Array `.slice` compiles to the kind and
    simply declines to the general call, unchanged): `StringSlice` returns the
    same `slice_view`, declining a non-String receiver or non-Number bound.
    `strings/search_slice` 7.1 -> 5.7 ms (9.9 -> 5.7 ms, -43% over both lanes);
    `arrays/slice_concat` unchanged (Array.slice's extra identity compare is
    negligible).
- **A body that bails the optimizing tier looks fine** (`opt-tier.md` §24,
  `call-lanes.md` §17): `JIT_DUMP_CLIF=1` prints `opt bail: Step("…")`, and a
  missing `emit_step`/lift arm is a silent 10-30% loss on exactly those rows.
- **Tier-up is work-based, and the back-edge check must stay a register local**
  (`opt-tier.md` §40): storing `track_work` on `Vm` regressed `--jitless` 6.5%;
  a script body with a loop is the only unbudgeted first-consult compile, and
  a one-shot loop body gets the bounded `SLAG_JIT_EAGER_MS` budget.
- **Per-step compiles run on background workers, so a lookup can return a
  sentinel** (`JitCache::lookup_inner`): when the runtime's `defer` flag is set
  (cleared for eager and script-loop compiles) and the body is at least
  `SLAG_JIT_ASYNC_MIN` steps, the cache lowers the body to CLIF on the main
  thread and hands Cranelift's pipeline (`compiler::compile_lowered`) to a
  worker; until the worker answers, `lookup` returns
  `runtime::jit::JIT_LOOKUP_DEFERRED` and the runtime interprets the body and
  reconsults on the next call (`CompiledBody::jit_deferred` keeps the
  `jit-compile` diagnostic logged once). The optimizing tier and
  `JIT_DUMP_CLIF` runs stay synchronous; `SLAG_JIT_ASYNC=0` and
  `SLAG_JIT_WORKERS` are the A/B seam. The worker touches only the CLIF
  function and the shared `TargetIsa` — never the interner, the GC heap or the
  body — and `ExecutableCode::new` still runs on the main thread.
- **A probe that never hits is indistinguishable from a fast one**
  (`member-reads.md` §35.1): check the table pointer *and* the slot arithmetic
  against the runtime's index function before touching the gates.
- **`vm.ip` is not the current step** (`opt-tier.md` §22): it is only meaningful
  after a deopt returned to the runtime.
- **The store paths keep the read cells current, and they do not always bump the
  generation** (`member-reads.md` §19) — a value cache keyed by anything but the
  atom cannot be refreshed.
- **An unsigned 64-bit float conversion is a software sequence, not an
  instruction** (`slag-dense-arrays` §8): `fcvt_to_uint_sat`/`fcvt_from_uint` on
  `i64` expand to `cvt_float64_to_uint64_sat_seq`/`u64_to_f64_seq` in the address
  chain; the signed pair is one instruction each. The canonical-index gate lives
  in `crates/jit/src/index_gate.rs` — use it, and grep a CLIF dump for `_seq`
  before blaming a probe.
- **A call-site record is keyed by the callee's box identity** (`call-lanes.md`
  §26): a closure created and called in a loop never hits it, so such a call
  pays a probe plus `call_slow` (~650 ns) where a stable callee's costs ~15 ns.
  A body-site key would fix it — `globals_unshadowed` is site-invariant, and a
  `uses_env` leaf additionally needs its environment compared.
- **A probe that runs and then falls to `call_slow` does its work twice**
  (`call-lanes.md` §26): the leaf probe computes the certified descriptor, and
  `call_slow` re-derives it. Reusing it measured only ~10% on that probe and is
  not worth the extra record load on every `call_slow`.
- **The primitive-receiver read is a measured non-lever** (`member-reads.md`
  §36): a string's `.length` and a number's `.valueOf` are ~12% of their own
  row, and `opcost/*`'s node column is a folded loop.
- **Inherited reads always miss the identity value cell** (`member-reads.md`
  §38): it is warmed only for own data properties because the L1c no-bump value
  write fronts only `member_value_cells[receiver.id, name]` — so a child-keyed
  cell caching an inherited value goes stale with no id/generation change to
  detect. The chain probe's value re-read is load-bearing; do not "cache it".
- **A register body can carry a read guard, but only on element reads**
  (`opt-tier.md` §37): the resume needs `Imm::RegResume` (a step *and* an op),
  an empty spill stack, and a restore of `Vm::loop_counter` — the field the
  interpreter's back-edge tests, which compiled code never writes.
- **A for-of element stays `Unknown` even inside a `RunRegBody`**
  (`opt-tier.md` §46): the number specialization (`plan_loop_num`/
  `plan_loop_int`) is tied to the counter-loop `FastLoop*` machinery, so a
  for-of body's `s += v` never promotes `s` or guards `v`. Typing it needs a
  number-slot fixpoint or a for-of number plan, not a `GuardType` alone.
- **A `crux` payload layout change must update every fixed-offset load in
  `crates/jit/src/cells.rs`** (`member-reads.md` §35.2): a function's object part
  is now its box payload (no field load), and the failure signature for missing
  this is a release-only segfault while the debug suite is green.
- **A lane's nested context must rebuild the callee's self-call verdict**
  (`call-lanes.md` §27): `certified_lane_inline` hardcoded
  `self_entry`/`self_inline_ok`, so a body with a `this` slot was served by
  `self_call_inline`, which never binds `this` — Octane's splay walker lost its
  deepest node *silently*, from the second nested call on.
- **The general nested activation lane runs calls and constructs on the caller
  Vm** (`call-lanes.md` §47): `VmScratch` now unwinds the `args`/`args_base_stack`
  watermarks, so `nested_call_eligible` admits vector-call/construct steps, and
  `run_nested_call`/`run_nested_construct` mirror `ordinary_call`'s env path and
  `ordinary_construct`'s certified path. The compiled `EnterTry` fast path must
  also write `TryFrame::saved_strict` (an unwritten bool byte tripped LLVM's
  validity trap as a `Vec<TryFrame>::remove` panic in gbemu). The lane also
  covers env-path constructors, bound-chain unwrap, and host callbacks on the
  active Vm via `current_active_vm`/`try_host_nested_call`/`try_host_leaf_entry`;
  `TailCall*` bodies are nested too: a per-activation `Vm::nested_floor` makes
  `reset_for_tail_call` preserve the caller's stacks/`SavedControl`/frame while
  the certified callee re-carves its frame on `vm.stack` (JIT tail cleanup and
  `tail_call_self_vector` rebind against `leaf_frame_base`).
- **Nothing may deopt inside a fused construct argument run** (`opt-tier.md`
  §39): the `ArgsBase; <args>; ArgsPush*; Construct` fusion drops the VM's
  argument boundary, so a guard on a step in the run resumes the interpreter
  mid-run and the following `Construct` throws "Construct without an argument
  boundary".
- **A function receiver's own properties may be deferred**
  (`member-reads.md` §35.2): the chain probe must decline while
  `Function::props_pending` is set, or it serves the prototype's `name` for a
  pending function.
- **A polymorphic closure site thrashed the single-entry context-run cache**
  (`.notes/context-read-inline-walk.md`): 64 closures alternating
  (`fns[i & 63](i)`) made the one-entry `ctx_run` cache miss on every read. A
  depth-0 capture read is now an inline env walk (`emit_context_slot_read` /
  `emit_context_read`; `SLAG_CTX_WALK` seam) that reads the `Declarative`
  record's `slots`/`run_len` cells behind a tag check and declines to the
  helper otherwise. It relies on `EnvRecord` being `#[repr(C, u8)]` (tag at
  offset 0), the new `DeclarativeEnv::run_len`, and
  `crux::heap::gc_payload_offset` (a `Gc<T>` stores the **box** pointer, not
  `&*gc`). Measured ~6% on `calls/closure_capture`. But the helper is only
  ~1.5 ns, so this proves the context read is **not** the closure-lane cost —
  the ~24 ns/iteration there is the call/frame/env-setup machinery. Do not
  re-derive a context-read win from a 1-vs-64-closure probe (it folds in
  megamorphic dispatch). The call-lane mechanism itself is in
  `.notes/call-lane-diagnosis.md`: a leaf body compiles at the per-step tier
  with a guarded binary (`x+1` ~30 instructions + a call prologue), and the
  existing feedback-driven inliner is off after a measured richards regression —
  and it sees **0 call records** for a statically-known local call (`bench`
  compiles eagerly, before any probe records one), so `SLAG_INLINE`/`SLAG_INLINE_LEAF`
  change nothing. The fix is static callee resolution, not a flag.
- **A helper's call count is not its cost.** Counting helpers names *who pays*
  a budget, not the budget. Forcing raytrace onto the opt tier removed ~18M
  helper calls per run (`AssignMemberName` 7.5M->29, `ArgsPush` 6.1M->2k via the
  fused `ConstructArgs`) and the interleaved score did not move (362/394/396 vs
  372/392/397): the cost is the work *inside* each op — allocation and the
  property-shape machinery — not the call overhead (~1.5 ns). Before cutting a
  helper, price one call on the real row (a seam) or check that the helpers
  removed are on the critical path. See `.notes/octane-dashboard.md`.

## 15. Validation

`cargo clippy --workspace --all-targets -- -D warnings` clean, then
`cargo test --workspace` green — then REBUILD the sweep
(`cargo build --release -p test262`) and run the full areas (see the
`slag-conformance` skill). The JIT (default) baselines as measured
2026-11-15: `language` 23726 pass / 0 fail (the same in `--jitless`),
`annexB` 1086/0 (both modes), `built-ins` 23821 fixtures — 23802 pass / 0 fail
/ 19 hang in JIT and 23805/0/16 in `--jitless`, every hang in
`RegExp/property-escapes/generated` (host-load wobble, not a regression: a
control tree from before the change hung 10, 191 and 9 times across three
interleaved runs). Diagnose a `built-ins` hang by dumping the `HANG` lines'
top-level directories, not by reading the count. A JIT e2e test lives in `crates/jit/src/lib.rs`
(`with_jit_agent` runs a script with the real runtime helpers and reports
the compiled-body count); the `installed_jit_*` tests are the behavioral
suite — new steps need one, including the iterator-close shapes
(break/return close, `next()` error does not, body error does).

## A test that counts JIT events must read the agent's own count

The process-global gauges (`JIT_DEOPT_COUNT`, `OPT_COMPILED`, `OPT_TYPER`,
`OPT_PROBE_DEPTH`) are shared by every test in a binary, and `cargo test` runs
tests on parallel threads. Two traps follow, both paid for:

- **Never assert on a delta of a global gauge.** Use the per-agent or per-cache
  count — `Agent::jit_deopts` and `JitCache::opt_compiled_count` exist for this —
  and `with_opt_jit_agent_deopts` returns them as a tuple. A global delta made
  `opt_tier_a_nested_body_rebuilds_once_instead_of_deopting_per_call` see 31
  deopts against a bound of 4 on both platforms, while in the other direction
  it lets a "the guard fired" assertion pass on another test's deopts.
- **A test that flips a switch must hold `OPT_SWITCH`** (the test module's
  mutex). Attribution alone is not enough: a sibling test resetting `OPT_TYPER`
  mid-run changes what the asserting test's bodies compile to, which moved that
  same count from 4 to 5 with the per-agent counter already in place.
