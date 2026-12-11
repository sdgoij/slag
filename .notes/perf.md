# Performance

The standing record for speed work: where the engine is now, what it holds every
change to, and the one plan that carries the rest. This file was restarted
2026-11-14 when the register/materialization arc closed at parity; the history
before it, the dated journal, the failed-experiment register, and the per-arc
records, is at `.notes/archive/perf/` (indexed in its `README.md`).

## Where we are (2026-11-14)

Corpus, 81 workloads, `node tools/corpus/bench.js` medians of three runs on one
machine, parity exact across all four engine/mode combinations:

| Family | n | JIT gap | Interpreter gap |
|---|---|---|---|
| arrays | 6 | 9.60x | 3.21x |
| builtins | 7 | 21.00x | 14.72x |
| calls | 6 | 8.84x | 3.04x |
| control | 5 | 12.45x | 3.21x |
| globals | 4 | 2.19x | 0.74x |
| language | 3 | 5.14x | 4.56x |
| objects | 7 | 8.36x | 1.86x |
| opcost | 38 | 11.60x | 3.21x |
| strings | 5 | 9.48x | 4.15x |
| **All** | **81** | **10.75x** | **4.12x** |

`README.md` ("Against V8") carries the per-workload sample rows and the caveats
that make these numbers readable: `builtins` is the noisiest family and its
ratio is set by the two async rows against a sub-millisecond V8 baseline, and
the `globals` family is a controlled experiment rather than a workload. The
JIT-against-interpreter tables are there as well.

Two statistics that are not interchangeable: the corpus's own `mean-jitGap`
(above) is an unweighted mean of per-row ratios and is dominated by
sub-millisecond V8 rows; a total-milliseconds ratio over the same run is
roughly a quarter of it. Quote one or the other, never a mix.

## 2026-11-15: two register-lane refusals closed

Three cuts. The first two are refusals that had been silently costing whole rows; the third is a probe removed from the closure path.

- **The loop counter's entry constant** (`pass/loop_counter.rs`). The register-body lane emits `IntAdd`/`IntSub` for a counter its int plan proved, but the entry constant (often shared, as in `s = 0`) was still a `Number`, so `normalize_param_types` typed the loop parameter `Number` and `opt_lower` refused the body at `opt:int-operand`. Six rows ran the per-step tier on this alone.
- **The register body's accumulator named read** (`opt/lift/mod.rs`, `LeafOp::GetMemberName`), the other half of the `RunRegBody` blanket refusal, which also blocked six rows. Refused leaf ops are now named individually (`leaf_op_name`); the only register-body blocker left in the corpus is one row's `leaf:BinRemConst`.

Same-session, interleaved, min-of-15 isolated: `objects/warm_store` 41.3 to 24.1 ms and `objects/compound_assign` 49.9 to 30.9 (both bodies now lower through the tier), `opcost/prim_prop` 1.73 to 1.16, `objects/many_objects_read` 23.0 to 18.7. Corpus total, whole-corpus A/B over five alternating rounds against the pre-cut tree: **2623.5 to 2534.4 ms (-3.4%)**, 81/81 identical results.

- **An inlined prototype-chain read** (`compiler.rs`, `cells.rs`). The interpreter has cached prototype resolutions since Cut 23/75, but the cache is inside `get_member_name`, so compiled code paid the helper on every prototype read. Re-validating the identity-keyed cell in machine code (with the helper as the decline) takes `objects/proto_read` 58.0 to 30.6 ms (`SLAG_CHAIN_PROBE=0` against unset, one binary, min-of-9) and drops the corpus's `GetMemberName` traffic 82.8M to 71.5M. The register-body `LeafOp` lanes had their own read arms, so the step arm alone reached nothing, and the same seam showed that the +34..73% "regressions" the cross-binary A/B reported on three 1-2 ms array rows were layout (they are -2.9%, +0.9%, -1.5% within one binary).
- **The map-keyed chain probe is scoped in the plan, not landed.** It needs proof the receiver owns no `name`, and neither available substitute is sound: a map id does not imply it (a vector-only own property can sit on the shared canonical empty map, which is why the interpreter re-checks), and every exotic kind is created with that same empty map (so a Proxy can hit a plain object's cell). It is a `JsObject` layout cut — a kind mirror plus a properties-length mirror — not an emitter cut. Extending the *identity* probe to function receivers measured `apply_call` 6.5% slower and was reverted.
- **Inline truthiness in the optimizing tier** (`opt_lower.rs`). `Term::Branch` and `Op::Not` called `Helper::ToBooleanSlow` for any condition not typed `Bool`; the per-step tier's `emit_truthiness` was never ported. Corpus-wide `ToBooleanSlow` goes 10.7M to 0, and layout-neutral that is `head-let` -3.7%, `evaluation-order` -2.1%, `map_churn` -6.2%. The first attempt added the object/function/symbol tags to the fast path and measured *nothing* (and +8.7% on `object_keys`); the inline sequence has to stay as short as the call it replaces.
- **The per-iteration chain** (`function.rs`). A closure creation looked its own fresh record up again after registering it, only to install the creation site's per-iteration chain. Carrying the chain into `register_function` removes that probe: 3347.7 to 2501.0 TSC cycles per closure on a 3-captured-closures loop, and -5.7% on that loop (min-of-15, one aligned binary pair). It must be installed after `shared_compiled_body`, because the compile reads it and the compiled body is shared per site.

### The helper re-entry census (2026-11-15)

`python tools/corpus/helper_rows.py` runs one row per process with `JIT_HELPER_STATS` and attributes the histogram, which is the census that replaced guesswork after the closure-path cut landed and `head-let` did not move. Corpus-wide totals, largest first:

| helper | calls | where |
|---|---:|---|
| `GetMemberName` | 82.8 M | `objects/proto_read` 28.0 M (essentially all of it), `set_churn` 8.4 M, `apply_call` 7.0 M, `map_churn` 6.3 M, `prim_prop` 6.0 M |
| `CallSlow` | 39.6 M | `recursive_fib` 14.9 M (every `fib` call), `set_churn` 4.2 M, `map_churn` 2.1 M |
| `BinarySlow` | 12.7 M | `coercion_concat` 6.3 M, `head-let` 4.2 M |
| `ToBooleanSlow` | 10.7 M | `set_churn` 4.2 M, `map_churn` 2.1 M |
| `CertifiedCall` | 10.3 M | the certified lane working as designed |
| `UnarySlow` | 7.8 M | `head-let` 4.2 M + `evaluation-order` 3.5 M (`!is(...)` in `sameValue`) |

`head-let`, the biggest row, makes ~58 helper calls per iteration (`CertifiedCall` 9, `BinarySlow` 6, `UnarySlow` 6, `LeafCallProbe` 3, `LoadIdent` 3, `CreateFunction` 3, `AssignMemberName`/`AssignMemberComputed`/`FastArrayElementWrite` 3 each, `LoadPerIter`/`StorePerIter`/`PerIteration` 3 each, `ForInNext` 4, `TypeofTop` 3, `EnterPerIteration`/`InitContext`/`ObjectBegin`/`LeaveBlock`/`ForInBegin` 1 each). That surface, not closure creation, is what the row is bound by: a 25% cheaper closure path moved it 0.4%.

Three findings that size the next cuts:

- **`GetMemberName`'s traffic is prototype reads whose cache is *inside* the helper.** `proto_read` (one stable receiver, two prototype data properties, 4 M reads) takes 28 M helper calls because the compiled read probes only the own-property cell; `member_chain_get`'s identity- and map-keyed chain cells (Cut 75) then serve the body cheaply, but the call itself is already paid. Inlining the chain probe into the compiled named read is the cut, and the obstacle is the link walk being a variable-length loop.
- **`ToBooleanSlow` in a lifted body is a missing port, not a workload.** The per-step tier has `emit_truthiness` (numbers, tags, and a slow arm); `opt_lower`'s `Term::Branch` has no inline path at all for a non-`Bool` condition, so `if (st.has(k))` pays a helper per iteration even though the answer is a `Bool`. `set_churn` is 600 k such calls per `bench()` in a 49 ms row.
- **`recursive_fib`'s 14.9 M `CallSlow` is the self-call lane's own cost, not a funnel miss** (`JIT_LEAF_TRACE` says `leaf-lookup-miss` and the self path runs inside `call_slow`). 31 ns per self call against node's 4 ns lives in `self_call_inline`'s frame work, which the plan's §20 already records as a bloat-sensitive area.

Two things this arc re-confirmed about measuring here. A whole-corpus single pass per side is not an instrument: rows whose generated IR was *identical* moved by 30-40% between the two binaries, so the per-row isolated, many-round protocol is what decides a row. And `JIT_DUMP_IR` diffs are the way to establish which rows a tier change can even touch: `python` diffing the dump over all 81 rows (heap addresses stripped) named exactly six rows for each cut, which is what made the layout swings on the other 75 identifiable as noise.

## 2026-11-15 (later): the chain probe in both tiers, and the cell nothing warmed

The three remaining `GetMemberName` buckets (`set_churn` 8.4 M, `map_churn` 6.3 M, `construct_churn` 3.5 M) turned out not to be a layout problem. Two bugs sat in front of the emitter:

- **The optimizing tier's chain probe was keyed with a map id against the IDENTITY table.** `opt_lower::emit_chain_probe` computed `(map_id ^ name) & 15` and read `JitCallContext::member_chain_cells`, which the runtime fills at `(receiver id ^ name) & 15` — so it could only hit by accident, and its entry gate (`array_dense != 0 && named_version == 0`) admitted *only* dense Arrays, i.e. the one receiver the per-step probe declines. Every lifted body's prototype-method read therefore paid the helper: `SLAG_OPT=0` read `literal_proto` at 15.4 ms and the default build at 23.0 ms for the same loop. Porting the per-step probe's identity key into the opt tier (`opcost/proto_method_call` 3.6 M to 112 calls) is the first cut; the two tiers now read one table with one slot arithmetic.
- **Nothing ever warmed the identity cell for a second receiver.** `member_chain_get`'s map-keyed arm (Cut 75) serves a receiver whose own identity cell is cold, and it returned early — so `resolve_chain_cell` never ran, so the identity cell stayed empty, so the machine probe declined forever. Steady state: one helper call per read, for every instance created after the first one. This is why `set_churn`/`map_churn` (a fresh `Set`/`Map` per `bench()` call) and every `function f(){ var o = new Foo(); for(...) o.m(); }` shape never warmed up. The map arm now records the identity cell for the receiver it just validated (the record is exact — `chain_cell_read` validated the links against *this* receiver's live chain and re-checked own-name absence).

Three gates on that record, each measured rather than assumed:

| gate | why |
|---|---|
| `agent.jit_hook.is_some()` | a `--jitless` run has no machine reader; the unconditional record measured `set_churn` +10% and `push_pop` +9% there |
| `named_version == 0` | the compiled probes' generation escape (below); a receiver that owns names needs an unchanged generation, which a receiver with a cold identity cell has not demonstrated |
| not `Array`/`IntegerIndexed` | every compiled probe declines those up front (`array_dense`/`typed_array`), so the record could never be read — `arrays/push_pop` +37%, `opcost/array_push` +43% without this skip |

- **`named_version == 0` is the generation-free shadow proof, in machine form.** The identity probe's receiver-generation check exists to prove no own `name` appeared since the resolution was recorded, but `Set.add`/`Map.set` bump the generation through the internal slot without touching a named property. `named_version` advances on every string-keyed own-property define or delete (a symbol key does not), so `named_version == 0` is the same proof with no dependence on the generation — the Array escape `chain_shadow_free_without_generation` generalized to every ordinary receiver. Both tiers now accept `generation == cell.generation || named_version == 0`.

Same-session, isolated, interleaved, min-of-9..15, against a HEAD binary built the same way:

| row | control | variant | delta |
|---|---:|---:|---:|
| `builtins/set_churn` | 70.5 | 46.4 | -34% |
| `opcost/proto_method_call` | 3.7 | 2.2 | -42% |
| `opcost/map_get` | 4.1 | 3.6 | -14% |
| `builtins/map_churn` | 43.4 | 36.3 | -16% |
| `opcost/map_set` / `set_has` | 3.07 / 3.09 | 2.23 / 2.41 | -27% / -22% |
| `calls/construct_churn` | 68.5 | 72.4 | +6% |

Corpus `GetMemberName` traffic 83.3 M to 52.2 M. `construct_churn` is the one row that pays instead of gaining: its receiver is fresh every iteration, so the opt-tier probe runs and declines without ever hitting — 3.5 M declines, ~1 ns each. Serving it needs the map-keyed compiled probe, which needs the `kind_is_ordinary` mirror the plan's §4 scopes (a Proxy shares the canonical empty map with a plain object, so a map-keyed hit without a kind gate can run a plain object's resolution for a trap). That layout cut stays open, now for one row rather than three.

A measurement trap this arc paid for: **helper counts are not comparable across binaries when the row got faster.** `run_corpus` sizes `reps` from a timing floor, so a faster row runs *more* `bench()` calls and can show a *higher* helper total (`array_at` +9%, `array_includes` +17% while its per-read traffic fell). Read the counts per iteration (divide by the row's `bench` calls) or only for rows whose speed did not move.

### The map-keyed arm, without the layout cut (2026-11-15, later still)

The plan had scoped a `JsObject` layout change for the remaining buckets (a kind mirror plus a properties-length mirror). The kind mirror turned out to be unnecessary — the soundness proof falls out of two behaviours already in the tree — and only the length needed a real field.

**The arm.** After the identity cell declines, both probes now read the MAP-keyed chain cell (`Agent::member_chain_map_cells`, `Vm::member_map_cell_index`) and land on the same link/value tail. Its soundness rests on the receiver owning no `name`, proven structurally instead of scanned:

- the cell is only recorded for a name the receiver's map does NOT describe (new guard in `resolve_chain_cell`: `map.find(&key).is_none()`). Without it a described-but-unwritten hole — absent on the recording instance, so it resolved up the chain — would be recorded, and an instance that did write that field would read the prototype's value over its own;
- so `name` could only be a vector-only own key, which neither admitted shape can hold:
  * `props_deferred` — the vector is empty and every own key is a map descriptor (a boilerplate-presized instance, an object literal, a filled class instance). It also implies **Ordinary**, because `define_fresh` refuses every other kind, which is what makes the kind mirror unnecessary: no exotic (a Proxy most of all) can reach this arm;
  * a dense Array whose vector holds at most the creation's `length` entry and whose `named_version` is still 0 — no string-keyed define or delete has happened since, and an array-length write is in place and advances nothing. A spilled array clears `array_dense` and declines.

**The length mirror.** `properties.len()` was the one unaddressable input (`RefCell`'s payload offset is not guaranteed). It is now a `Props` wrapper — `RefCell<SmallProps>` plus a `Cell<u32>` mirror **outside** the cell — whose `borrow_mut` returns a guard that refreshes the mirror on drop. That makes the discipline structural rather than a rule to remember: a mutation reached through `borrow_mut` cannot forget it. The payload goes 424 → 432 B, which is exactly the old padding (with the 16-byte `GcHeader`, 448 — the same arena class), so the mirror is free and the guard test now pins 432 as the last byte of headroom.

**Results** (isolated, interleaved, min-of-9, both sides built the same way):

| row | control | variant | delta |
|---|---:|---:|---:|
| `opcost/array_at` | 1.9 | 1.1 | -42% |
| `opcost/array_push` | 2.2 | 1.4 | -38% |
| `arrays/push_pop` | 2.9 | 2.0 | -33% |
| `opcost/array_reverse` | 3.0 | 2.1 | -28% |
| `opcost/array_indexof` | 3.0 | 2.2 | -27% |
| `opcost/array_includes` | 3.3 | 2.6 | -22% |
| `calls/construct_churn` | 63.1 | 58.1 | -8% |
| `arrays/typed_array` | 19.4 | 18.3 | -6% |
| `objects/proto_read`, `objects/own_read`, `control/nested_loops` | | | +1.5 / +0.6 / +1.6 (layout noise) |

Corpus `GetMemberName` traffic: 83.3 M at the start of the session, 52.2 M after the identity cut, **27.9 M** now. What is left is `calls/apply_call` 7.0 M (the `Step::CallApply` shape, the banked negative), `opcost/prim_prop` 4.4 M (a primitive string's `.length`, whose native length is not a fixed-offset field), the string-concat pairs ~3.5 M, and `construct_churn` 875 k — the cold first read of each new instance, which is inherent.

**A gate trap.** The first version of the array gate used `named_version == 1` ("only `length` was ever defined"). Arrays measure `named_version == 0`: the creation's `length` define does not advance it, and an array-length write is in place. The `1` declined every array, so the arm looked inert until the census said so.

### Function receivers: `f.apply` in the machine tier (2026-11-15, last)

`calls/apply_call` was the last big `GetMemberName` bucket (7.0 M) and a banked negative: an earlier attempt extended the *identity* probe to function receivers and measured the row 6.5% slower. The reason it did nothing is that the read has to be served at all: `is_plain_object` rejects `TAG_FUNCTION` before the probe looks at a cell, so the read went to the helper both times.

Both chain probes now dispatch on the tag and read the **object part**: a Function value's payload is a `Function` box, and its own properties and `[[Prototype]]` live on `Function::object` — a separate box, which is the identity the interpreter records (`Vm::chain_object` keys function receivers there). The dispatch is a branch that passes the pointer through as a block parameter, *not* a `select` over both pointers: the `select` version cost `proto_read` **30%**, because its speculative load touches another cache line on every ordinary-object read. With the branch, an object receiver's code is unchanged and measures +1.0% (noise).

| row | control | variant | delta |
|---|---:|---:|---:|
| `calls/apply_call` | 41.9 | 26.5 | **-37%** |
| `calls/method_call` | 68.4 | 65.1 | -5% |
| `arrays/hof_methods` | 17.9 | 17.8 | -0.2% |
| `objects/proto_read`, `objects/own_read`, `control/nested_loops` | | | +1.0 / -0.3 / +0.1% |

Corpus `GetMemberName`: 83.3 M at the start of the session, **20.5 M** now. The remainder is `opcost/prim_prop` 7.2 M (a primitive string's `.length`, whose native length is not a fixed-offset field), the string-concat pairs ~3.5 M, `opcost/num_valueof` 1.6 M, and the per-row single digits.

### The canonical-index gate, and why the primitive-read lever was not one (2026-11-15, later)

The handoff said the next member-read cut was a primitive receiver's read: `opcost/prim_prop` 7.2 M and `opcost/num_valueof` 1.6 M `GetMemberName` calls, a string's `.length` (a virtual own property, so the `%String.prototype%` cell can never serve it) and a number's `.valueOf` (no number-prototype arm in either probe). Both are real. Neither is worth a cut, and the measurement is what says so:

- **The interpreter already short-circuits `s.length`** (`get_member_name` step 1), so the helper costs ~2 atom compares and `JsString::len()` past the call. Substituting a dedicated `StringLength` helper would save the generic dispatch, not a chain walk.
- **Sized against a cell-served read, the helper is worth ~12% of the row.** Probe shapes identical except for the read (`scratch/probe/`): own data field served from `member_value_cells` 1.05 ms/100k, primitive-string `.length` via the helper 1.20 ms, prototype-method read via the `%String.prototype%` cell 1.41 ms. A cell or inline-length cut would move `prim_prop` by ~0.15 ms of a 1.2 ms row.
- **The `opcost/*` node column cannot be compared at all.** Those rows are one op over a literal array, so node folds the loop: `array_at` 0.0255 ms for 100k iterations (`s = 300000`), `prim_prop` 0.065, `num_valueof` 0.239 — 18-45x "gaps" that no per-op change reaches and that say nothing about the op. The real rows that node cannot fold are `arrays/index_loop` 4.4x, `for_of_dense` 4.2x, `push_pop` 14x, with identical values.

What the same CLIF read did find is the canonical-index gate, duplicated verbatim at eight sites across both tiers, using the UNSIGNED conversion pair:

```
idx  = fcvt_to_uint_sat.i64 num   ; cvt_float64_to_uint64_sat_seq (multi-branch)
back = fcvt_from_uint.f64 idx     ; u64_to_f64_seq                (multi-branch)
```

x86-64 has no unsigned conversion, so Cranelift expands each into a software sequence — inside the element read's address chain, on every `a[i]`. The signed pair (`cvttsd2si`/`cvtsi2sd`) is one instruction each and exact inside `[0, 2^63)`, and the accepted key set is unchanged (the added `>= 0` bound rejects what `ToUint64Sat` saturated to 0; the round trip still rejects `1.5`, `NaN`, heap bits, and still accepts `-0.0` as 0). The gate and the post-gate conversions are now single-sourced in `crates/jit/src/index_gate.rs` (`canonical_index`, `index_from_number`, `number_from_index`) and every remaining `fcvt_*_uint` on an `i64` is gone from both tiers.

| row | control | variant | delta |
|---|---:|---:|---:|
| `arrays/typed_array` | 19.8 | 17.3 | **-12.6%** |
| `arrays/index_loop` | 15.0 | 14.5 | -3.0% |
| `arrays/push_pop` | 2.10 | 2.07 | -1.8% |
| `arrays/for_of_dense` | 9.60 | 9.69 | +0.9% (noise) |
| `objects/many_objects_read` | 19.44 | 19.35 | -0.5% |
| `objects/warm_store` | 25.27 | 25.34 | +0.3% (noise; +5.8% on a 9-round draw) |

**The next lever, with its evidence.** `arrays/index_loop` (3M iterations of `s += a[i & 199999]`) was 14.5 ms = 4.8 ns/iteration against node's 1.1 ns (4 cycles = one `fadd` latency), with the accumulator round-tripping through the frame every iteration. The cause was *not* missing promotion — `opt/pass/mem2reg.rs` promotes frame slots today — but a missing **resume point**: a fused register body is one `Step::RunRegBody`, a guard needs a step to resume at, and without a guard the element read stays `Type::Unknown`, so `Add` cannot be proven Number and the slot stays heap-possible. Sub-step resume points landed for the computed element read (`register-tier-plan.md` §1.4 has the mechanism and the two traps), and `index_loop` is now 12.2 ms (-16.5%) with `s` a loop-carried register.

### The register body's read guard: sub-step resume (2026-11-16)

The register-tier item the plan had queued as "keep the accumulator in a register" turned out to be a *resume-point* problem, not a promotion one: `mem2reg` already promotes frame slots, but a fused body is one `Step::RunRegBody`, a guard can only resume at a *step*, and without a guard the element read stays `Type::Unknown` (a `+` can be a string concat), so `s` is heap-possible and refused.

`Imm::RegResume { step, op, counter }` closes it for the computed element read. The lowering writes `JitCallContext::reg_resume` (`op + 1`), `run_jit_body`'s deopt arm hands it to `Vm::reg_resume`, and the interpreter's existing call-withdrawal resume pops the mirrored accumulator and continues at that op. Two guards had to be added and one extension refused:

- **Restore `Vm::loop_counter` on the deopt path.** A compiled counter loop keeps `i` in a register and never writes the field; the interpreter's `fast_loop_inc`/`fast_loop_test` *test* the field. Without the restore a mid-loop deopt produced 504 phantom iterations (2004 chars instead of 1500 on `scratch/probe/reg_guard5.js`). The guard's pre-branch flush has already stored the counter's frame slot, so the deopt block copies it into `VM_LOOP_COUNTER_OFFSET`.
- **Require an empty spill stack** — a resume re-enters the step and captures `stack_len` after popping the accumulator, so a live `PushAcc` would leak onto the operand stack.
- **Refused:** the same guard on `GetMemberNameLocal` (`.length`). It regressed every call- and member-heavy fused body (`control/for_in` +32%, `builtins/json_roundtrip` +19%, `arrays/slice_concat` +3.0%) while the narrow rule is a net win. Bodies with a `BinStoreNum` slot also keep the unguarded lowering (`loop_num` is the same class of unrestored scratch).

| row | control | variant | delta |
|---|---:|---:|---:|
| `arrays/index_loop` | 14.56 | 12.16 | **-16.5%** |
| `opcost/element_read` | 0.732 | 0.655 | -10.4% |
| `opcost/array_for_each_js` | 3.934 | 3.746 | -4.8% |
| `control/for_in` | 9.196 | 8.770 | -4.6% |
| `arrays/typed_array` | 18.52 | 17.65 | -4.7% |
| `calls/closure_capture` | 28.89 | 30.07 | +4.1% |
| `objects/many_objects_read` | 19.48 | 20.11 | +3.2% |
| `opcost/dyn_key_read`, `opcost/prim_prop` | | | +0.9 / -1.5% |

`arrays/index_loop`'s loop body is now `addsd` on a loop-carried xmm plus one flush per guard, instead of a load-add-store round trip. Correctness net: `a_fused_body_read_guard_deopts_and_resumes_the_program` asserts parity *and* a deopt on a loop whose element turns into a string at i == 500 — the result's `calls` counter is what proves the resume position, since an unguarded lowering computes the same value.

### The inline pop (2026-11-15, last)

`arrays/push_pop` was the largest real row-vs-node ratio in the corpus (14x) and the census explained it in one line: `ArrayPush` 120 calls, `ArrayPop` **1,439,232** — the append has had an inline machine path for a while, pop was a helper call per operation. `emit_array_pop_inline` in both tiers shears the tail when `array_dense` is live, `is_prototype == 0`, `length == elem_len` (a tail of holes is spec-absent), `elem_len != 0` and the element is not the hole sentinel; anything else keeps the helper. It skips the write barrier (removal only), the [[Extensible]] check (`length` is an existing own data property), the `properties[0]` mirror write (not offset-addressable — the append skips it too, and the cell is authoritative while dense) and the holed vacated slot (the cursor is the geometry, so `[elem_len, cap)` is neither traced nor readable).

| row | control | variant | delta |
|---|---:|---:|---:|
| `arrays/push_pop` | 2.554 | 1.703 | **-33.3%** |
| `opcost/array_push` | 1.607 | 1.495 | -7.0% (layout) |
| `arrays/index_loop` / `arrays/hof_methods` | | | +5.5 / +5.3% (layout) |

Those two contain no `pop` and are pure layout: `ir_diff.py` reports **0 of 81 rows** with different IR, which is the tell for a lowering-only change (the tier's IR is untouched; only the emitted code moves). For that class the helper census is the discriminator, and it is exact here — `ArrayPop` 1.44 M -> **0** with the row's value unchanged.

## 2026-11-17: a per-iteration closure was never a leaf (the empty `per_iteration_chain`)

`head-let`'s 3-per-iteration closure call was the last big measured lane item
(`call-lanes.md` §26). The attribution was wrong in the doc: it is not the call
lane, it is the **closure's own body**, and it had never been compiled as a
leaf at all.

`register_function` compiled the body (`shared_compiled_body`) and installed
`data.per_iteration_chain` **after** that compile, so the first (and only)
compilation of a closure body created inside `for (let i ...)` saw an empty
chain. `i` therefore lowered to `Step::LoadIdent` — a dynamic environment walk
per read — instead of `Step::LoadPerIteration`. `LoadIdent` is not a leaf step,
so the body was never leaf-certified, and every call fell to the certified
helper (`CertifiedCall` 7.0 M on a 1 M-iteration probe). Two further bugs
surfaced once the chain was actually used: `closure_per_iteration_chain`
recorded the *outer* enumeration position as the env hop, so a loop nested in
another loop read the wrong per-iteration env (`total - 1 - position`, matching
`per_iteration`); and a generator/async body must record no chain at all — its
per-iteration envs only exist while it is suspended, so a closure created there
resolves through the env walk (`resumable`).

With the body a leaf again, the call site needed the body-site keyed record that
was already in flight, plus:

- the env lane loads the **live** callee's [[Environment]] from the `Function`
  box (`Function::ENVIRONMENT_OFFSET`; the edge is now one traced word, not an
  16-byte `Option<GcAny>`), because a per-iteration closure is a new box each
  call and the record's copy belongs to an earlier one;
- the probe may record an `uses_env` leaf while a per-iteration env is open
  (the in-frame lane still requires the body's own env only);
- the stale-epoch route (`cert_ready`) offers the env lane before the certified
  helper, and a body-sited hit may use either lane — the frame descriptor is
  body-static, and the environment is the one fact taken from the live callee.

The sweep caught a real regression in the in-flight descriptor cache: serving
the record's certified verdict to `call_slow` while a `try` frame is open let a
throwing callee's error escape the caller's `catch` (test262
`language/statements/class/subclass/builtin-objects/TypedArray/super-must-be-called.js`).
That route now requires the same "Vm stacks clear" gate the compiled site uses
(`emit_leaf_cert_ready`), and derives the verdict otherwise.

| probe (min of 5 interleaved pairs) | control | variant | delta |
|---|---:|---:|---:|
| per-iteration capturing closure call, 1 M iterations | 657.6 | 379.6 | **−42.3%** |
| the same shape at 3 calls per head-let iteration (100 k) | 233.5 | 178.8 | **−23.4%** |
| fresh non-capturing closure call, 1 M | 371.2 | 298.4 | −19.6% |
| fresh non-capturing, 3 per iteration (100 k) | 113.7 | 106.7 | −6.2% |
| one closure per body, called 3× | 47.1 | 39.1 | −17.1% |
| one closure per body capturing an outer `var` | 53.1 | 41.5 | −21.9% |
| closure creation only | 298.3 | 303.1 | +1.6% (noise) |
| stable leaf call in a loop | 8.94 | 8.83 | −1.3% |

`CertifiedCall` on the 1 M probe drops **7,000,000 → 2,287**; what is left of
the row's ~380 ns per iteration is closure creation (~300 ns, a separate
lever) plus the loop's own per-iteration env bookkeeping. The call lane is no
longer the dominant term.

Gates: `sweep all` 48,633/48,633 (0 fail, 0 skip, 0 hang), `cargo test
--workspace` green, clippy `-D warnings` clean.

## 2026-11-17: the other half of the closure cost was the site's static facts

With the call lane fixed, the per-iteration closure row was ~380 ns per
iteration of which ~300 ns was **creation** — and creation re-derived, per
closure, four things that cannot differ between closures of one site: the
shared body, params and source texts (three thread-local `HashMap` probes), the
body-directive strictness (an AST scan), and the compiled body (a per-agent
`compiled_bodies` probe). None of them is large; together they are most of the
row.

> **Correction (2026-11-17, later).** This section originally argued "the cost is
the work, not the collector" from a nursery sweep that reported 309 / 293 / 312
ms across 256 / 8192 / 65536 boxes. That sweep measured nothing: `--corpus`
silently dropped `--nursery-threshold` (and `--gc-trace`, `--gc-stress`,
`--gc-verify`) — every run used the same configuration, and the 6% spread was
noise. With the option actually applied, a 1 M-creation probe reads **377 ms at
256 boxes and 175 ms at 8192**, and `--gc-trace` puts 100 ms of that 175 ms
inside collections (~57%). The creation work above is real and the cuts stand;
the conclusion that the collector was not paying was not.

`SiteTemplate`/`SiteCell` (`function.rs`), carried by `Step::CreateFunction`,
now hold those five facts; the site's first closure resolves and fills them and
the rest read them. The template lives in the agent's compiled body, so its
`Rc`s belong to the same agent as the closures. Arrows got one more cut on the
same pass: they materialized `length`/`name` eagerly while a plain function
deferred them to `ensure_function_properties`, so an arrow creation paid the
shape fork. Deferring it needed `ensure_function_properties` to derive
AddRestrictedFunctionProperties from `[[ThisMode]]` instead of strictness — a
lexical-this arrow must never get sloppy `caller`/`arguments`.

| probe (min of 5–7 interleaved pairs) | before | after | delta |
|---|---:|---:|---:|
| closure creation only, 1 M | 296.3 | 214.3 | **−27.7%** |
| arrow creation only, 1 M | 330.3 | 271.5 | **−17.8%** |
| per-iteration capturing closure + call, 1 M | 374.1 | 315.3 | −15.7% |
| the head-let shape (3 per iteration, 100 k) | 191.4 | 160.3 | −16.3% |

Cumulative against the pre-body-site control over both cuts: the per-iteration
capturing closure 643.9 → 313.4 ms (**−51.3%**), the head-let shape 247.0 →
158.8 (**−35.7%**), a stable closure −17%; the untouched stable-leaf row is
flat. What remains of the creation row is the `ecma_functions` insert (one
record per live function), the arena allocation and the per-closure context
reads.

Arrows then take the same template (`Step::CreateArrow` carries its own
`SiteCell`), which is where the rest of their creation cost was: **−34.6%** on a
1 M-arrow-creation probe and −20.3% on the per-iteration capturing arrow
against the previous commit (−31.3% / −38.4% against the pre-body-site
control), while the function-expression rows stay flat (c0 −1.2% at nine
interleaved pairs).

Gates: `sweep all` 48,633/48,633, `cargo test --workspace` green, clippy
`-D warnings` clean.

### Where the rest of the creation cost is: not the record (and the phase instrument cannot say)

`SLAG_CLOSURE_PHASES` reports `function_new` 299, `register` 155, `record` 92
per closure on the creation row. Those numbers do not reconcile with the wall
clock: the same row measures 239 ns per closure isolated, while the phase values
sum to ~430 after subtracting the instrument's own empty-block line (39 ns) — the
instrument's `callee_total`/`call_register` lines imply a 4–5x inflation. That is
`slag-object-layout` §5's effect: an `rdtsc` bracket cannot be overlapped by the
work between brackets, so a small phase reads far above its marginal cost, and
the empty-block calibration only measures the bracket (it has no work to
serialize). **Treat no sub-100 ns phase split from this instrument as
attribution.**

What is solid:

- `size_of::<JsObject>() = 432`, `size_of::<Function>() = 600`. That is ~10x a
  V8 object header, and it is the one number here that is not a measurement
  artefact.
- Isolated `crux` micros, 1 M *live* boxes: a bare 432-byte arena payload 110 ns,
  `ordinary_object_create` 132–140 ns, `Function::new_with_prototype` 203 ns,
  `canonical_empty_map`'s cached path 12–18 ns. These are **footprint-inflated**
  (432–600 MB of first-touch pages); `slag-object-layout` §5 records the
  recycled steady state as ~14 ns for `ordinary_object_create`, and a nursery
  sweep on the real row (256 → 262,144) moves nothing, which rules the same
  footprint effect out there too.
- So the ~239 ns is a long tail — the box, the `EcmaFunction` literal, the
  `ecma_functions` insert, four context reads, `canonical_empty_map`, `name`, and
  the return — with no single item large enough to justify the
  `Rc<SiteFacts>` refactor that was queued next (the insert writes into an
  existing hashbrown bucket array; there is no per-entry allocation to remove).
  **Not taken**, and a real profiler — not this instrument — is the prerequisite
  for the next attempt.

Isolated real rows (one workload per process) against this session's start and
against node v24:

| row | before | now | node | gap |
|---|---:|---:|---:|---:|
| `for-in/head-let-fresh-binding-per-iteration` | 511.6 | 460.7 | 62.0 | 7.4x |
| `calls/closure_capture` | 44.3 | 33.9 | 2.36 | 14.4x |

Both rows are call-heavy with stable callees, and node's advantage on them is
inlining, not allocation: `closure_capture` calls one of 64 closures through an
array index a million times, which V8 inlines away. The whole-corpus pass
(`bench.js`, 81 rows in one process per mode) reads mean-jitGap 12.85 overall
with result parity across all four modes.

## 2026-11-17: the optimizing tier was not running on the two biggest rows

A helper-call *signature* whose parameter count disagrees with the call is not a
refusal. Cranelift's verifier rejects it at assembly, `opt_lower::compile`
answers `None`, and the body silently drops to the per-step tier while its IR
dump still looks perfect. Four sites had a signature one parameter too wide
(`PerIterEnter`/`PerIterNext`, `PerIterLoad`, `PerIterStore`, `StringSub`), so
every body containing a per-iteration environment failed to assemble — which is
`head-let` and `evaluation-order`, 47% of the corpus's total gap.

Found with `JIT_DUMP_CLIF=1` (`jit codegen error: … mismatched argument count`
then `opt assemble failed`), attributed by running one row per process and
grepping for `codegen error`: exactly 2 of 81 rows, the two largest. `call_helper`
now debug-asserts `signature.params.len() == args.len() + 1`; that assertion
immediately caught the fourth site (`Op::StringSub`, which only
`installed_jit_template_rope_matches_the_interpreter` builds).

| row | control | variant | delta |
|---|---:|---:|---:|
| `head-let` (min of 9 interleaved pairs) | 487.1 | 456.2 | **−6.3%** |
| `evaluation-order` (min of 7) | 249.3 | 241.1 | −3.3% (medians flat) |

`evaluation-order` barely moves, and that is the useful part of the result: its
body enters the tier now, but its cost is template strings, per-body closure
creation and calls, none of which the tier lowers differently from the per-step
path. Being in the tier is a precondition, not a win.

**The second cut is a missing fast path, not a missing port.**
`Object.values`/`Object.entries` read each key's descriptor (to test
enumerability), then called the full `get_property` — a proxy check, a chain
walk and a getter dispatch — to read a value the descriptor already held. For an
own **data** property of an Ordinary object or an Array, `Get` cannot run user
code and cannot consult the chain, so the descriptor's value *is* the answer.
Accessors, exotic receivers (module namespace, Proxy, mapped `arguments`,
boxed strings, typed arrays) keep the general path; a function's deferred
boilerplate cannot be observed here, because every structural operation that
adds an enumerable own key materializes it first.

200k-iteration probe (`scratch/probe/ok/values_200k.js`), six interleaved pairs,
control built from the tree without the cut: `Object.values` 155.5 → 105.9 ms
(min), **every pair separated** — −32%. `Object.entries`
(`entries_200k.js`) is unchanged within noise, because its cost is the per-pair
array allocation (`array_create` + two element defines ≈ 230 ns per pair, against
a JS `[k, v]` literal's ~150 ns). The corpus row that exercises all three
(`builtins/object_keys`) reads 83.6 → 70.1 ms in a whole-corpus pass.

**The third cut is the same allocation, one layer down.** `array_from_values`
(CreateArrayFromList, the funnel every array-returning builtin uses) built its
array with one `create_data_property_index` per element. That is the dense
store's *slow* shape: a write barrier, an `elements_mut` borrow with a possible
buffer grow, a `length` mirror write and a generation bump **per element**
(~55 ns each), where `JsObject::array_extend_dense` — already the array
literal's fill (`slag-dense-arrays` §9) — does one borrow, one grow and one
length/generation update. The create must stay *empty*: `array_extend_dense`
appends at `length`, so pre-sizing to `values.len()` would pad holes first.

| probe | control | variant | delta |
|---|---:|---:|---:|
| `Object.keys` of a 100-key object (4 pairs) | 4.35 | 1.86 | **−57%** |
| `builtins/object_keys` (9 pairs, minima) | 45.7 | 37.8 | **−17%** (medians −8.6%) |

The 100-key probe is the one that reads the mechanism: the per-element term is a
*fixed* cost per element, so it is invisible on a 3-element array and dominant on
a hundred. A 6-element corpus row reads −8 to −17% with 7 of 9 pairs separated;
`strings/split_join` was inconclusive in this window (its arrays are small and
the host's spread on that row was ±25%), so it is not claimed either way. The
whole-corpus total is not quoted for this cut: three passes of the same tree in
this window read 2211, 2303 and 2429 ms against node's 913, 928 and 935, which is
host drift, not the change.

Whole corpus, same session, 5 interleaved rounds: **2511.5 → 2211.4 ms** across
the arc, with node 953.8 → 912.6 — the ratio reads 2.63× at the start and
**2.42×** at the end. Both engines drift with the host, so take the row-level
numbers and the disappearance of `opt assemble failed` as the evidence and the
ratio as the direction.

The census that follows from this arc is the *allocation* line: a 2-element
array literal costs ~150 ns, an empty array that escapes ~83 ns, and a GC box
~44 ns — one `JsObject` plus one `ArraySlots` box is the whole difference, and
that is what `Object.entries` and every string-building row pay per element.
Node's equivalents are 5-10 ns, so this is where the next structural cut is, not
in another register-tier lift.

The same session scoped the other half of that line — the call lane — and landed
neither: `slag-jit`'s `call-lanes.md` §26 has the census and the design. In
short, a closure created and called inside a loop (three of them per `head-let`
iteration) is keyed by its box identity, so it never hits the call-site record:
it pays a probe plus `call_slow` per call, ~650 ns against ~15 ns for the same
call through a stable callee. Serving it needs the record keyed by a *body site*
instead, and two facts make that sound (`globals_unshadowed` is site-invariant;
a `uses_env` leaf additionally needs its environment compared).
Two smaller experiments were measured and reverted rather than landed: reusing
the probe's certified verdict from `call_slow` (−10% on the capturing probe, flat
on `head-let`) and building an `Object.entries` pair through `array_from_values`
(neutral at two elements).

## 2026-11-17: a builtin call was paying the interpreter's bills

The opcost table was the tell: `num_valueof` 105x node's JIT and 11.5x its
*interpreter*, `array_slice` 10.3x the interpreter, `typed_array_for_each`
6.6x, `regexp_test` 5.6x, `string_indexof` 3.3x. A row that beats its own
`--jitless` run by only 25% (`num_valueof` 5.9 vs 7.4 ms) is not being run by
the JIT at all — it is running the interpreter's call machinery with a helper
call on top.

`JIT_HELPER_STATS` says why: every one of those rows is `GetMemberName` +
`CallSlow` per iteration (`string_charat` is the exception — it has an
intrinsic). The `prof` profile (`cargo build --profile prof -p cli`,
`SLAG_SAMPLE=500`, `tools/profile.py`) of an amplified `num_valueof` loop then
split the cost:

| share | symbol |
|---:|---|
| 27.9% | `runtime::jit::call_slow` |
| 21.9% | outside-image (the compiled loop) |
| 10.1% | `<crux::value::Value>::kind` |
| 7.3% | `Vm::primitive_proto_data_get` |
| 6.5% | `runtime::jit::certified_lane_inline` |
| 6.0% | `Agent::builtin_call_lookup` |
| 4.9% | `Vm::get_member_name` |
| 4.2% | `Vm::get_primitive_member` |

The cheap parts of that were three separate wastes, none of them an algorithm:

- `call_slow` read `std::env::var("SLAG_SLOW_TRACE")` **on every call** to
decide whether to print a 14-line trace. The codebase's own note puts an
`env::var_os` at ~140 ns; the whole builtin call was 220 ns. Cached behind a
`OnceLock` like the neighbouring `leaf_trace_on`.
- `get_member_name` ran the identity-keyed chain cache and the own-property
cell on a *primitive* receiver before `get_primitive_member`. Both decline a
primitive (`chain_object`/`cell_object` return `None`), and the two
`resolve_*_cell` calls after the read were no-ops — four `Value::kind` decodes
and three calls per read, purely to reach the same answer. The primitive now
takes `get_primitive_member` before those probes.
- `call_slow` probed the call-site record (`record_certified`, which
dereferences the callee's body site) and then `certified_lane_inline` (which
decodes the kind and immediately rejects) for callees that are not ECMAScript
functions — i.e. for every builtin. One decode now gates both lanes, and the
record probe only runs for an EcmaScript callee.

Isolated rows, interleaved min-of-N, control = the previous binary (a
cross-binary layout swing of ±7% on the short rows, from a same-binary null
control):

| row | before | after | delta |
|---|---:|---:|---:|
| `opcost/num_valueof` | 24.84 | 3.00 | **−87.9%** |
| `opcost/string_indexof` | 18.25 | 6.30 | −65.5% |
| `opcost/array_slice` | 42.31 | 17.66 | −58.3% |
| `opcost/object_keys` | 39.00 | 17.88 | −54.2% |
| `opcost/typed_array_for_each` | 44.12 | 21.55 | −51.2% |
| `opcost/object_keys_fresh` | 54.55 | 28.55 | −47.7% |
| `opcost/array_for_each` | 29.84 | 18.07 | −39.4% |
| `opcost/map_for_each` | 31.75 | 19.58 | −38.3% |
| `opcost/json_stringify` | 106.92 | 67.08 | −37.3% |
| `opcost/array_length_write` | 11.65 | 7.88 | −32.4% |
| `opcost/array_to_sorted` | 51.02 | 38.22 | −25.1% |
| `opcost/regexp_test` | 51.63 | 39.11 | −24.2% |
| `opcost/array_fill` | 19.00 | 6.01 | −68.4% |

The whole-corpus pass moves mean-jitGap **12.85 → 10.22** (81 rows, parity
exact in all four modes); `builtins` 29.57 → 17.45 and `opcost` fell with it.
The first of the three changes alone was −66% on `num_valueof`, so an
`env::var` on a per-call path is worth checking for before assuming a profile's
"call overhead" is intrinsic.

One caveat, recorded rather than explained: on the *interpreter* side the three
primitive rows read 5-16% slower against the control binary, and the change is
provably less work (`cell_object`/`chain_object` return `None` for a primitive).
`--jitless` rows in that size class move ±13% between two runs of the *same*
binary here, so this is the cross-binary layout sensitivity the skill warns
about, not a mechanism. The JIT is the measured, default mode; do not "fix"
the interpreter on the strength of a cross-binary `--jitless` number alone.

### The same shape in `JSON.stringify`: a key re-interned per member

A corpus-wide profile (`SLAG_SAMPLE=200` over all 81 workloads in one
process) put GC at ~11% and the call lane at ~7%, but nothing single-function
that large — the remaining time is spread. The per-row profile of
`opcost/json_stringify` (778 ns for a three-property object, 3.2x node) did
have one defect worth naming:

| share | symbol |
|---:|---|
| 7.5% | `JsObject::ordinary_property_lookup` |
| 4.1% | `string::intern` |
| 2.6% | `context::get_property_key` |
| 2.2% | `JsObject::get_own_property_key` |
| 2.1% | `string::lookup` |
| 1.7% | `JsString::from_utf8` |

`enumerable_string_keys` resolves the object's own keys as **atoms** (they come
from `own_keys_cached`), then threw the atom away to return `Vec<JsString>`, and
`serialize_json_property` passed that string to `get_property`, which
`PropertyKey::from_js_string` interns again — per member. So every member paid a
hash-and-intern plus the generic [[Get]] chain walk to read a property whose
key it already held. The key is now carried as a `PropertyKey` and read with
`get_property_key`, whose own-data fast path answers from the property vector.
The `"toJSON"` probe had the same shape one level up (`JsString::from_utf8` +
intern per object-valued member) and now uses a cached atom; the array path no
longer spells `index.to_string()` per element (a canonical-index atom instead,
with the text materialized only if a replacer/`toJSON` actually runs).

Isolated, interleaved min-of-7 against the previous binary:
`opcost/json_stringify` **−14.2%**, `builtins/json_roundtrip` **−20.5%**.
The values are still read per member, not up front — a replacer that mutates a
later property must see the mutation, so the pre-read shortcut is not available
and the atom is the whole win.

The reusable rule: `get_property` takes a `&JsString` and interns it. A caller
that already holds a `PropertyKey`/atom and hands it a string has thrown that
away — the pattern shows up as `intern` + `ordinary_property_lookup` in a
profile of a loop that only reads own data properties.

### `strings/split_join`: the row is allocation-bound, and it splits ~12x

The worst big row against node's *interpreter* (5.6x). Splitting it in two
probes (600k iterations each) localizes it:

| half | slag | node | node `--jitless` | vs interpreter |
|---|---:|---:|---:|---:|
| `"a,b,c,d,e,f,g,h".split(",")` | 690 ns | 32 ns | 58 ns | **12x** |
| `parts.join(",")` | 508 ns | 125 ns | 163 ns | 3.1x |

and the split half's own profile is flat rather than having one defect:
`dense_index_define` 16.5%, `Gc::new<JsString>` 11.7% (one box per piece),
split's own loop 10.6%, `collect_minor_inner` 8.1%, then `Heap::alloc`,
`string_index_of`, `as_slice` and the array/slots/map construction. Eight
pieces means eight string boxes plus the array, its slots and its empty-map
lookup — about eleven arena allocations per call. Node does the same shape in
32 ns because a V8 young-gen allocation is a pointer bump; these are 10-16 ns
each here once the header, the young-registry push and GC amortization are
counted.

Two mechanical wins landed, both from removing work a *builder* does not need:

- `JsObject::dense_append_fresh` + `publish_dense_length`. `dense_index_define`
stores the length mirror (`properties[0]`) and bumps the generation **per
element** because it must serve a live object. An array that a builtin is
still filling is unreachable and has no cached reader, so those two are
published once after the last element; the authoritative `slots.length`, the
write barrier and one `Vec::push` remain per element (the element must be
rooted against the boxing that follows). `String.prototype.split` fills its
result this way, with the exact `create_data_property_index` fallback.
- `Array.prototype.join` reserved its UTF-16 buffer from a floor
(`length + separator*(length-1)`, capped at 4096 because the length is an
arbitrary array-like property). It previously grew 4 -> 8 -> 16 units per call.

Isolated, interleaved min-of-7 against the previous binary: the full row
**−14.0%** (67.2 → 57.7 ms), the split half −15.0%, the join half −23.5%. The
row moves from 5.6x to **4.7x** node's interpreter, and the eight-rep control
on neighbouring rows holds within ±2% (a five-rep pass showed a spurious +28%
on `opcost/string_indexof`; it is noise at that size).

What is left on this row is the allocation itself. Eight boxes and a GC to
sweep them are ~40% of the split half, and no builtin-level change removes
them — a useful length of this row is spent in `Heap::alloc`,
`with_alloc_state` and `note_alloc`. That, and not another builtin, is the
next lever here.

### The allocation path has no removable chunk; a shared cell table did

Following that lever, `Gc::new` -> `with_alloc_state` -> `Heap::alloc` ->
`note_alloc` was read end to end. It is already lean: one `CURRENT` thread-local
load, one `RefCell<Heap>` borrow, a size-classed free-list pop (or a bump), three
header writes, one `Vec::push` into the young registry, and two cells (the
pacing counter and the stress flag). ~10-16 ns per box against V8's 2-4 is the
design (free list + young registry + borrow), not a missing optimization; there
is no single item to remove. Recorded so the next attempt does not re-derive it.

The same profile did pay off one level up, on `calls/construct_churn`:
`construct_this_object` 9.0% plus `JsString::from_utf8` 2.7%, which is the
signature of a *miss* on the constructor's `prototype` oracle (the miss path
builds and interns a fresh `"prototype"` string).

The cause is `MEMBER_CELLS = 16`. The constructor's `prototype` is served from
the shared `(object id, atom)` member-value cell — deliberately, because only
that cell is kept value-write-exact by the L1c record discipline — but the same
table serves own-data read cells, and `new Item(i).sum()` reads `this.x` and
`this.y` on a *fresh* object every iteration, writing two fresh cells per
construct into a 16-entry table. The `(Item, "prototype")` cell was therefore
nearly always evicted, and every construct re-resolved it.

The size was chosen from a read-loop probe (64 distinct same-map objects,
~4.2 ns/op) where a miss only reaches the map live-field path. That reasoning
does not carry: this table has a reader whose miss is a full `[[Get]]` plus a
fresh string and an intern, and a shared direct-mapped cache has to be sized for
its *most expensive* miss, not its dominant one.

256 entries (`MEMBER_CELLS`, 6 KB per agent) measured **-6.9%** on
`calls/construct_churn` against a 0.1% same-binary null control, held at 9 reps.
Flat everywhere else it was checked — `objects/{many_objects_read, own_read,
proto_read, compound_assign, warm_store, destructure}` within +-2%,
`opcost/{element_read, array_at, map_get, set_has, string_charat, num_valueof,
regexp_test, typed_array_for_each}` within +-2.7%, and the other call rows
unchanged. 1024 moved nothing further, so 256 is the knee.

This is a **state change** (a per-object cache), so the corpus is not the gate
that matters for it — see `slag-perf-measurement`'s "A row measures a lowering,
not the runtime's state machine". The gate is `tools/corpus/workloads/app` plus
the real workload's frame time, with `SLAG_JIT_DEOPT_TRACE=1` to catch a deopt
that a row cannot reach. Run against the same tree with the constant set to 16
and to 256:

| `MEMBER_CELLS` | `jit-deopt` lines | `jit-deopt-leaf` | `frame_render` |
|---|---:|---:|---:|
| 16 | 1 | 0 | 2.37-2.46 ms |
| 256 | 1 | 0 | 2.27-2.47 ms |

Interleaved min-of-7 the row is 2.335 vs 2.384 ms, against a **-2.4% same-binary
null control** — no interaction. The one deopt is the same single
`step=33 depth=2 steps=61 frame=3 arity=0` event either way, so the cache size
neither creates nor masks a state-machine pathology.

That gate also turned up something the corpus had hidden. Every binary built
during this session — 16 or 256, all of them — printed **474-762** `jit-deopt`
lines on `app`, all the identical `jit-deopt step=2 depth=1`: exactly the shape
the skill warns about, a deopt per call that never converges, invisible to all
81 rows. On the current HEAD the same run prints **one**. The commits in between
are not from this work (`b7eaf97c fix(jit): report a body the IR lowerer
declines` and three `test(runtime)` phase-instrument commits), so the fix is
theirs — but the episode is the skill's point made concrete: this family is the
only place that pathology shows, and a state change has to be gated on it.

### Pricing the minor collection: 8.8 ns per allocated box

The GC block could not be priced because the knobs were inert. `--corpus` (and
`--jit-bench`) build a **fresh `Context` per row** in `bench_once` and never
applied the per-agent options, so `--gc-trace`, `--gc-stress`, `--gc-verify` and
`--nursery-*` were parsed, accepted and dropped; `finish_gc_trace` was never
reached on that path either. `bench_once`/`run_corpus`/`run_jit_benchmarks` now
take `&Options` and apply them, and `run_corpus` calls `finish_gc_trace` at the
exit. Any corpus-mode GC measurement before this compared a configuration
against itself — which is how the closure section above came to claim a nursery
sweep "moves by nothing". A same-binary null control does **not** catch that
class of bug; the check that does is confirming the seam changes an *observable*
(the collection count), which is now the first thing to look at.

With `--gc-trace` working, `calls/construct_churn` (500k constructions, ~3.5M
box allocations across the protocol's calls):

| nursery | collections | avg pause | total pause | row |
|---|---:|---:|---:|---:|
| 64 | 3425 | 11 µs | 37.7 ms | 67.3 ms |
| 8192 (default) | 685 | 45 µs | 30.8 ms | 51.3 ms |
| 65536 | 685 | 45 µs | 30.8 ms | 51.3 ms |
| 262144 | 685 | 45 µs | 30.8 ms | 51.3 ms |

Three things fall out:

- **The collector is ~60% of the row** (30.8 of 51.3 ms), and ~8.8 ns per
allocated box (45 µs / 5113 boxes per minor). At a 64-box nursery the per-box
cost is *worse* (10.8 ns), so the cadence is not too rare.
- **The knob only turns one way.** `--nursery-threshold` above the default
changes nothing because the safe point also fires on `young_dominated`
(`young > 2 * last_collected_live`, `agent.rs`) and that trips first at ~5.8k
boxes. Lowering it works and is harmful. There is no "bigger nursery"
experiment available without changing that policy.
- The `1 M closure creation` probe re-reads **377 ms at 256 / 175 ms at 8192**,
with 100 ms of the latter inside collections.

Inside one 45 µs minor (5113-box cohort, 8030 live, 1423 stack words):

| step | measured | basis |
|---|---:|---|
| young-table `fill(0)` | 1.8 µs | `Instant` pair around the memset |
| young-table insert loop | 3.7 µs | `Instant` pair around the probe-insert |
| conservative stack scan | 1.4 µs | `Instant` pair around `scan_stack_young` |
| **sweep** | **36.2 µs** | `Instant` pair around the sweep loop |

The estimate in the first draft of this section — table rebuild ~30 µs, stack scan
~4, mark+sweep ~8 — was wrong by 5x in the one place it mattered. The table is
**6.9 µs of 45 (15%)**, and the **sweep is 80%, at 7.1 ns per swept box**. That
kills the obvious "replace the hash table with a granule bitset" plan before it
was written: it would have bought ~4 µs of a 45 µs minor, under 5% of the row.

Two sweep-loop optimizations were then implemented and measured, and **both are a
no-op**, so neither is landed:

- collapsing `set_live(false)` + `set_marked(false)` + `set_young(false)` into one
  read-modify-write of the same flags word (the three setters are `#[inline]`, and
  the compiler already merges the loads and stores);
- not building the swept-address list when no weak handle, iterator table or
  generator table will read it. `construct_churn` -0.2%, `head-let` -1.2%,
  `object_keys` +0.8% at 9 reps against a +0.2% null control — i.e. nothing. The
  push was already amortized and in-cache.

That second attempt also carried a trap worth recording: the sweep **count** paces
the collector (`note_minor_collection` sets `minor_disabled` when a collection
swept nothing), and the count was derived from the address list's length. Eliding
the list made every minor report zero swept, which disabled the minor level for
the rest of the body — the row went **-28%** in *time* (8 collections of 500k
boxes instead of 685 of 5k), and it took a `TRIGGER young=… minor_disabled=true`
line to find it. A count that drives a policy must not be derived from an
optional list.

So ~7 ns per dead box is the payload `drop` plus the free-list push, and it is
the **price of a non-moving nursery**: every dead box must be visited and
destructed. V8's scavenger copies the survivors into the other semispace and
abandons the dead cohort in O(1), never running a destructor per dead object —
that, not a micro-optimization, is the ~2 ns vs ~8.8 ns per allocation gap. A
copying nursery is the only cut that reaches it here, and it collides with the
design this heap rests on: handles are raw addresses into a non-moving arena
(stable across collections, which the FFI surface and the compiled cells both
rely on).

### A0: 182 ns per closure, and half of the collector's share was slot scanning

A0 (function-object creation) is the corpus's largest single term, so it got the
same treatment as the construct path: measure the components before cutting.
Same-shape probes, 300k iterations, min of 5, one workload per process:

| probe | ms | ns/iteration |
|---|---:|---:|
| `let i` + `var f = function () { return 1; }` | 56.8 | 189 |
| `var i` + the same closure | 57.5 | 191 |
| `let i` + `var f = 1` | 2.0 | 6.8 |
| `var i` + `var f = 1` | 2.0 | 6.5 |

So **the closure is 182 ns and the loop is nothing without it** (6.8 → 189), and
`let` vs `var` changes nothing — the per-iteration environment family is *not*
what these rows pay, because a closure that captures nothing needs no per-iteration
copy. That retires one hypothesis for A1/A1b's ordering.

The flat profile of the 1.8 M-iteration version (624 ms) then put **21.5% in
`register_function`**, 12.3% in allocation (`Function::allocate`, `new_in_place`,
`Heap::alloc`), ~8% in the instantiation glue, ~8% in drops, and **18% in tracing
the function table** (`FunctionTable::trace` 12.0% + `EcmaFunction::trace` 6.1%).

That last share was the surprise, and instrumenting it found a real defect.
`FunctionChunk::iter` walked all 256 slots and called `get` on each, and the
table is sparse in practice — a cohort of ~5 500 live records spread over ~100
chunks, a few dozen each — so the collector paid ~256 slot checks per chunk to
visit ~50 records, once per collection. Worse, `FunctionTable` is a slab indexed
by the never-reused function id, so the *directory* walks 8 204 entries by the
end of a 300k-iteration loop (5 500 live records): the linear form cost 62 us per
trace on a 1 284-entry directory and **120 us** on a 7 684-entry one.

`iter` now walks the chunk's live bitmap (`trailing_zeros` + `bits &= bits - 1`),
which is `count` iterations instead of 256 and cannot read an uninitialized slot
(a set live bit is written exactly by `insert` and cleared by `remove`). Same
probe, same measurement point: **120 us → 62.7 us** at an 8 204-entry directory,
and flat (61-63 us) from 8 164 to 8 204 entries instead of growing with it. The
row reads 50.8 → 48.7 ms (**-4.2%**, and -4.0% on the `var` form, 5 reps), but
that is inside this host's +-7% null-control floor for these rows, so the
mechanism number is the claim and the row number is the direction.

Gates: `sweep all` 48,633/48,633, `cargo test --workspace`, clippy `-D warnings`,
and the `app` family shows 1 deopt / 0 leaf (unchanged).

**What is left, in the order the profile puts it:** `register_function` (21.5%)
— the plan's A0c names a dense `Vec` indexed by the sequential id as the shape
that removes the record insert, and it is a table-wide change; allocation 12.3%
(A0d says there is little there beyond not allocating); and the *directory*
growth, which this cut made cheaper but not bounded — a live-chunk list would
make `iter` O(live chunks) and stop it growing with the id space over a long
session.

All three were then investigated, and only the first paid:

- **`register_function`, the phase guards.** Eleven `phases::enter` calls per
closure, each re-reading a `OnceLock` to learn the instrument is off. Ceiling
measured first by making `enter` return `None` outright: **-4.9%** on the
closure row (-2.8% on the `var` form). A `phases::Tracer` snapshots `enabled()`
once per creation and the eleven sites use it: **-1.7% / -2.9%** against a
-0.2% / -0.9% same-binary null control, i.e. most of the ceiling. Landed.
- **Allocation (12.3%) is already the fast shape.** `Function::allocate` uses
`Handle::new_in_place` and writes the 600-byte payload straight into the arena
slot — no stack temp, no memcpy — and `canonical_empty_map` is resolved before
the borrow. What remains is the field initialization a `JsObject` + function
slots require (`size_of::<Function>() = 600`), which is `slag-object-layout`'s
"layout is speed-neutral" case, not a missing fast path. Nothing to cut.
- **The directory walk is negligible, and the live-chunk list is not worth its
state.** Instrumented in the same warm context: 8 204 directory entries of which
**436 hold a chunk**, and the pure directory scan is **1.1 us of a 57 us trace
(2%)**. The trace is now ~10 ns per live record — memory latency on records that
are 208 bytes apart and ~13 to a 53 KB chunk, not iteration overhead. A
live-chunk list would remove 1 us and add a position field plus `insert`/`remove`
maintenance; refused on the measurement.

The remaining A0 term is `register_function`'s own body (the `EcmaFunction`
build and its ~5 `Rc` clones, the three execution-context walks) and the
per-record trace latency. The first is a struct-shape question and the second is
a locality question; neither is a cache-size knob.

### The construct path is already the fast path (measured against a factory)

`calls/construct_churn` was the next lever queued after the GC pricing, and the
first thing worth doing was to find out how much of it is the construct
machinery at all. Built with the same shape two ways, one workload per process,
min of 3 (500k iterations):

| shape | slag | node | node `--jitless` | vs interpreter |
|---|---:|---:|---:|---:|
| `new Item(i)` (+ `.x` read) | 38.3 ms | 10.2 | 20.6 | 1.86x |
| `make(i)` — `{}` + 2 stores + `.x` read, nested | 66.5 ms | 1.5 | 17.2 | 3.9x |
| same, `make` at top level | 63.3 ms | — | — | 3.7x |
| full `construct_churn` (`new` + `.sum()`) | 48.7 ms | 11.8 | 28.2 | 1.73x |

`new` is **1.7x faster than the factory function that does the same work**, so
the construct path is not the defect it looked like from a symbol table. (Re-read
at min of 7 on 500k, the same pair is 46.4 vs 78.6 ms, ratio 1.69 — the
*direction* is the finding; the absolute ratios in the table are single-run and
soft, see the measurement lesson two sections down.) The census says why: the
certified base-constructor leaf runs with the cached
boilerplate map and a vector-free receiver, so `this.x =` and `this.y =` are
**inlined machine stores** (`JIT_HELPER_STATS` on the `new` probe shows no
member-store helper at all, one construct helper per iteration). The factory
shape pays `ObjectBegin` once and `SetMemberName` once per store — 7.0M helper
calls for 3.5M iterations.

Within `construct_churn` the remaining cost is therefore not the construct
machinery: GC is ~60% (priced above) and `.sum()` on a fresh receiver is ~21
ns/iteration (the map-keyed chain read, whose identity cell can never hit on a
fresh object, plus the leaf-call lane probe). The per-construct items are all
small — `step_construct_from_args` 11.5%, object allocation 13.7% combined,
`construct_this_object` 3.7% (it was 9.0% before `MEMBER_CELLS`), `bind_this_value`
2.8%, `lookup_info` 2.1% — and the largest of them would be worth 1-2% of the row
if removed. Nothing here is worth a code change.

What the same probes did find is the shape that *is* slow: a function that builds
an object literal and stores into it, at 127 ns/iteration and 3.7x node's
interpreter against the construct's 1.86x. Two census facts there are worth
following up — `ObjectBegin` + one `SetMemberName` per store where the construct
path inlines both, and an `InitContext` **per call** for a *nested* function body
(top-level `make` drops it and saves ~4 ms of 67, so it is the nested-function
environment, ~6%). That, not the constructor, is the object-creation lever.

### The `{}`-plus-stores probe that lied: escape analysis, not the literal path

This section first claimed that `{}` + stores costs **21x** the same object
written as `{ x: i, y: i }`, and was about to justify a compiler feature on it.
The claim was an artifact of the probe, and the correction is worth more than the
claim would have been.

The first probe created the object, read it, and dropped it **inside the loop**:

```js
for (var i = 0; i < N; i++) { var o = { x: i, y: i }; s = (s + (o.x|0)) | 0; }
```

It measured 3.0 ms per 500k (6 ns/iteration) with **no helper call at all**, and
that is not the literal path — it is the optimizing tier's escape analysis
removing the object. It is the Slag-side twin of the trap the Measuring section
already records for node's own micro-probes ("V8 deletes the work"). A probe for
an allocation must make the value **escape**; `return { x: i, y: i }` from a
called function does, and the same literal then costs 125 ns/iteration.

With both variants escaping (2M iterations, min of 5; single runs of these rows
swing 30-50%, see below):

| shape | slag | node | node `--jitless` | slag ns/iter |
|---|---:|---:|---:|---:|
| `{ x: i, y: i }` returned from `mk` | 250.8 ms | 113.8 | 193.3 | 125 |
| `var o = {}; o.x = i;` returned | 212.5 ms | 103.4 | 190.9 | 106 |
| `var o = {}; o.x = i; o.y = i;` returned | 314.1 ms | 101.6 | 274.4 | 157 |

The escaping literal is **~20% cheaper**, not 21x — and it is not even the
cheapest of the three on this shape. Per store, the subtraction gives ~51 ns
(Slag) against ~41 ns for node's interpreter: **1.6x, not 8.6x**. Against node's
interpreter per iteration the whole family sits at 1.1-1.3x.

So there is no compiler feature to build here. The map transition per first
store is real work (profile of the two-store probe: `assign_member` 13.1%,
`define_fresh` 6.3%, `member_store_cell_probe` 5.5% — a guaranteed miss, the cell
is keyed by object id — `Map::find` 4.7%, `warm_store_put` 3.3%,
`Map::get_or_create_child` 2.7%, `get_own_property_key` 2.5%,
`ordinary_property_lookup` 2.3%, `field_offset` 2.0%, `get_prototype_of` 1.7%)
and the engine is within 60% of V8's *interpreter* on it. The boilerplate-map
idea (give an `ObjectBegin` site the same per-site map the constructor path gets
from `construct_property_patterns`) would recover part of the literal's ~20%, at
the cost of a shape change to how arbitrary code compiles. Not worth it on these
numbers; recorded so the idea is not re-derived from the same bad probe.

**The measurement lesson** (the reason this section is kept): these rows are
GC-paced, and the `bench_once` protocol's rep batching plus one GC landing badly
makes a single run swing 30-50%. One probe measured 83, 521 and 415 ms on three
consecutive runs of the *same binary and workload*; the 500k-iteration table that
produced the 21x claim differed from the 2M one by ~35% on every row. Minimum of
five at 2M iterations is the floor for this shape, and an allocation probe needs
an escape or it measures the optimizer.

## 2026-11-29: the first cross-engine Octane run

The zoo's `harness/bench.py` runs an engine binary, inlines the Octane script's
`load()` calls, and parses the engine's own `Name: score` lines. Slag needed no
harness change: `harness/config.yml` already carries a `slag:` entry, so
`bench.py <binary> -C slag -- <tests>` resolves the binary by path and passes
`--script`-style flags per engine.

Method: one machine (32 cores, 30 GB), Fedora 44 under WSL, `cargo build
--release -p cli` with the JIT on. The harness runs every engine on a test in
parallel, shuffles the order each round, and repeats; these are 3 rounds, mean ±
spread. Engines: this tree, node 24.18.0 (V8 15.0), deno 2.9.8 (V8 15.0),
quickjs-ng 0.18.0, hermes 0.12.0. SpiderMonkey and JavaScriptCore are absent —
neither ships a Linux shell binary and there is no Docker here to build the
zoo's images — so this is five engines, not the zoo's 130.

| Benchmark | slag | node | deno | qjs | hermes |
|---|---|---|---|---|---|
| Richards | 100.6 | 56 540 | 63 043 | 1 061 | 1 972 |
| DeltaBlue | 308 | 143 359 | 149 865 | 1 088 | 1 752 |
| RayTrace | 441 | 139 093 | 121 728 | 2 327 | 3 039 |
| RegExp | 39.7 | 14 775 | 15 097 | 476 | 893 |
| Splay | 1 821 | 42 275 | 47 664 | 3 618 | 3 944 |
| SplayLatency | 5 267 | 90 733 | 60 445 | 8 833 | 10 584 |
| NavierStokes | 131 | 59 954 | — | 2 890 | 2 944 |
| Crypto | — | 70 082 | — | 1 322 | 2 263 |
| EarleyBoyer | — | 118 092 | — | 3 126 | 5 717 |
| **gmean** | **352.8** | **68 149** | 60 701 | **1 989** | **2 909** |

Deno's row is not comparable as a whole: three of the eight tests fail before
they score (`setupEngine` is undefined, an octal escape in `earley-boyer` is a
SyntaxError once the file runs as a module, and `navier-stokes` sets a property
on `undefined`), and its gmean covers the five that ran.

So the Octane gap to V8 is **~193x on the gmean, 23x best row (Splay) to 562x
worst (Richards)** — two orders of magnitude, where the 81-row corpus measures
~10x. The corpus rows are microbenchmarks that fit the lift; Octane's are whole
programs, and something the corpus does not model dominates them.

One measurement towards that: the rows are not running in the optimizing tier.
On `deltablue.js` the interpreter alone scores 301, the default tier split
scores 301–310, and `SLAG_OPT=0` (baseline JIT, no optimizing tier) scores
481–584, reproducibly. The optimizing tier is therefore ~1.7x *slower* here than
the baseline JIT alone, and the row is exactly as fast as the interpreter — a
pessimization plus a non-participation, neither of which the corpus shows.
Re-measured on Windows after the fix below: `deltablue` 288 default / 576
`SLAG_OPT=0` / 278 interpreter, `richards` 94.7 / 104 / 83, so the ordering is
not a Linux artifact.

### The `splay` miscompile: a lane that assumes no `this` slot

Fixed the same day. The root cause is one line: `certified_lane_inline` builds
the nested `JitCallContext` with `self_inline_ok: true` and
`self_entry: entry` unconditionally, while `run_jit_body` sets both from the
body's `self_call_eligible()`. That predicate exists precisely because
`self_call_inline` rebuilds a frame from the arguments alone — it fills no
`this` slot — so it must never serve a body that has one.

The shape that reached it: a prototype method that reads `this`, loops, and
recurses through a member call (Octane's splay tree). The outermost call goes
through the interpreter funnel, which binds `this` correctly. Its body then
calls itself through the certified lane, which binds `this` correctly too and —
by hardcoding the flag — advertises itself as self-call eligible. The next
level's call is therefore served by the self lane, whose frame leaves the
`this` slot `undefined`, so the recursion's third level walks nothing.
`splay.js` exported 57 of 200 keys rather than throwing, and `Splay tree has
wrong size` is what surfaced it.

Three details made it hard to see. The wrong `this` is `undefined` and a sloppy
callee's `bind_this_value` never runs on the self lane, so nothing coerces it
to the global object and the body's `while (this)` skips its whole loop — the
symptom is *silence*, not an error. The failure tracks recursion *depth*, not
the call site, because the first nested call is laned correctly, so a two-node
tree passes. And the gate's two sides disagreed: `certified_callee_eligible`
tests `this_slot.is_none()` while the nested context it creates asserted
eligibility outright.

The fix carries `self_call_eligible()` on the certified record (`self_ok`) so
the cached path costs nothing extra; the derived path calls it. Pinned by
`installed_jit_recursive_method_call_keeps_its_receiver` (`crates/jit`), which
walks a three-node chain in a prototype method and requires `123`; restoring
the hardcoded flag makes it read `23`, the splay symptom exactly. The same fix
closes `earley-boyer.js` under `SLAG_OPT=0`, which now scores 411; the same
file's optimizing-tier failure is a separate bug, below.

### `earley-boyer` in the optimizing tier: a deopt inside a fused construct run

Fixed too. `SLAG_JIT_DEOPT_TRACE` named the body, the step and the ops: the
`while` loop at `earley-boyer.js:5030` deopted at step 32, in the middle of the
argument run that starts at `ArgsBase` (step 29) — `ArgsBase; LoadLocal;
GetMemberName(.car); Dup; StoreLocal`. The lift fuses
`ArgsBase; <args>; ArgsPush*; Construct` into one `Op::ConstructArgs`, which
carries its arguments in the working region and never touches the VM's argument
boundary. The typer's read guard on `.car` therefore deopted the INTERPRETER
into the middle of that run, where the run's later `Construct` found
`args_base_stack` empty.

The guard is pure speculation, so the fix drops the typer's read guard for any
step inside a pending construct run instead of giving up the fusion — the probe
and the vector-form steps flush the boundary first, so they keep theirs. Pinned
by `a_construct_argument_run_is_lifted_without_a_read_guard`, which lifts
`new C(o.x, 1)` and asserts the fused op carries no `GuardType`.

### The read-guard storm: the rebuild never ran while a frame was in flight

Fixed. `deopt_retries` was not the missing piece — the gate on the *rebuild* was.
`JitCache::lookup` replaced a deopted body's entry only when no frame was in
flight, on the reasoning that the entry's code may be live on the native stack.
But a body reached only from compiled code — a hot callee called by compiled
methods — is consulted with `agent.jit_depth > 0` on every call
(`lookup_info(hook, ir, agent.jit_depth > 0)`), so for exactly the bodies that
stormed the rebuild was never reached: every call reloaded the entry carrying
the guard that had already deopted, and deopted again.

The trace names the shape. All 940 467 deopts on `deltablue` carried
`caller_depth > 0`, and 864 389 of them were the same body (`steps=12 frame=1
arity=0`); the same tree recorded 208 164 on `earley-boyer` and 4 045 on
`splay`.

The fix rebuilds on the next consult regardless of `in_flight`, and retires the
replaced code instead of freeing it — the storming body can be running itself
higher on the stack — dropping the retired `Rc`s at the next consult with
nothing in flight. Counts after the fix, same session, same machine: `deltablue`
9, `earley-boyer` 10, `splay` 2 — one per body, not one per call.

Scores are not a usable measurement at this granularity: three identical
`deltablue` runs on the fixed binary gave 521, 4 979 and 513, so a single figure
is noise, and the pre-fix scores above are from an earlier session. The deopt
count is the measurement: one deopt per body instead of one per call. A score
A/B — 3 interleaved reps against a same-session control, median reported — is
owed before any speed claim is made here.

Pinned by `cache_rebuilds_a_deopted_body_while_a_frame_is_in_flight`
(`crates/jit`), which requires the in-flight consult to return new code, the
old code to be retired, and the retirement to be dropped only at an
out-of-flight consult, and by
`opt_tier_a_nested_body_rebuilds_once_instead_of_deopting_per_call`, which
requires the guard to deopt at most a handful of times over a thousand calls
rather than once per call.

### `crypto.js`: loose equality converted where the spec says not to

`crypto.js` scored 755 once the recursion below was understood. jsbn's
`bnpDivRemTo` guards its early-out with `r == null` on a `BigInteger` whose
`valueOf` is `toString`. Slag's `abstract_loosely_equal`
(`crates/runtime/src/expr.rs`) converted the object side to a primitive
*unconditionally* and only then looked at the other operand, so that guard ran
`toString()` → `toRadix` → `divRemTo` → the guard again, forever: `RangeError:
Maximum call stack size exceeded` after ~8 000 frames.

Spec 7.2.15 steps 10-11 name the primitive kinds an object converts against —
String, Number, BigInt, Symbol. Against null or undefined the answer is false
with **no** conversion (step 13), and that is observable: a `valueOf` may have
side effects, and here it re-entered the comparison. The fix converts only
against those four kinds, and moves the Boolean arm (steps 8-9) ahead of them,
which is the spec's order — a `Boolean` operand becomes a `Number` before an
object converts. The same defect was in `crux::ops::is_loosely_equal`, the path
the BigInt built-ins use; both now share the rule.

A probe makes the difference visible without any engine internals:

```js
var calls = 0;
var o = { valueOf: function () { calls++; return 1; } };
[o == null, o != null, null == o, o == undefined, o == 1].join(',') + '|' + calls
// was   false,true,false,false,true|1   (and every nullish compare coerced)
// now   false,true,false,false,true|1   with the conversion only on `o == 1`
```

The values were already right; only the conversion ran. That is why test262 did
not catch it — a fixture asserts the result of `o == null`, and the extra
`valueOf` changes nothing observable unless it has a side effect. Pinned by
`expr::tests::loose_equality_does_not_convert_an_object_against_nullish` (the
counter above, plus the four kinds that must still convert) and by
`ops::tests::loose_equality_does_not_convert_an_object_against_nullish` (a bare
object — no callable primitive methods — returns `false` against null but still
throws when converted against a Number).

### 2026-11-30: re-measured after the three fixes

The same 8-test subset, 3 interleaved reps, mean ± spread, on the replacement
Fedora 45 distro (one physical machine, 32 cores). Versions: this tree, node
v22.23.1 (V8 12.4), deno 2.9.8 (V8 15.0), quickjs-ng 0.18.0, hermes 0.12.0.
Node is older here than the 24.18 / V8 15.0 of the first run, so a cross-run
shift in a *ratio* is not engine-only; within this run every engine is on the
same machine and the order is shuffled per round.

| Benchmark | slag | node | deno | qjs | hermes |
|---|---|---|---|---|---|
| Richards | 410 | 52 739 | 60 481 | 1 005 | 1 781 |
| DeltaBlue | 509 | 129 783 | 148 023 | 1 071 | 1 716 |
| Crypto | 676 | 61 907 | — | 1 141 | 2 172 |
| RayTrace | 340 | 115 734 | 119 360 | 2 221 | 2 739 |
| EarleyBoyer | 388 | 98 246 | — | 3 002 | 5 251 |
| RegExp | 41.6 | 12 669 | 14 851 | 460 | 886 |
| Splay | 1 966 | 13 922 | 47 713 | 3 708 | 4 059 |
| SplayLatency | 5 497 | 17 553 | 60 218 | 9 220 | 10 826 |
| NavierStokes | 136 | 60 931 | — | 2 843 | 2 939 |
| **gmean** | **470.8** | **45 926** | 59 770 | **1 927** | **2 810** |

Every row scores now: `Crypto` 676 and `EarleyBoyer` 388 were the two that
threw before — the first through the `==` conversion against null, the second
through a deopt inside a fused construct argument run. `DeltaBlue` moved 308 →
509 on the same fixes.

Two numbers are worth keeping. Against V8 the gmean gap is ~98x (193x in the
first run, but with Node 24). Against **quickjs, an interpreter with no JIT,
Slag is still ~4x slower on every row** — closest on `Splay` (1 966 vs 3 708)
and furthest on `RegExp` (41.6 vs 460), so the JIT is not yet returning what a
plain bytecode interpreter gets from the same whole programs. deno's row covers
five tests: it runs the files as modules, so `crypto.js` (`setupEngine`
undefined), `earley-boyer.js` (an octal escape is a SyntaxError in strict mode)
and `navier-stokes.js` fail before they score.

### The compiled safe point paced collections on iterations

Found while asking why quickjs beats the JIT. The poll itself was never the
problem — both tiers emit `emit_gc_probe` at every loop header. Its *gate* was a
per-run iteration countdown: `JitCallContext::gc_ticks`, seeded to 1024 at every
body entry and decremented per loop-header visit. A compiled body therefore only
consulted the heap after 1024 iterations **of one call**, where the interpreter
reads the heap's global allocation counter at every back edge.

The two rules agree for one long loop and disagree for every program built out of
short ones, which is most programs. `raytrace` is the second kind: its loops run
100 iterations per call, so no body ever reached the countdown, and the heap's
only pacing was whatever `maybe_collect` applies when something else finally
calls it at 100 k young boxes.

```js
function inner(k) {
    var keep = [];
    for (var i = 0; i < 500; i++) { keep.push({ a: i + k }); }
    return keep.length;
}
function driver() {
    var t = 0;
    for (var j = 0; j < 20; j++) { t += inner(j); }
    return t;
}
var total = 0;
for (var r = 0; r < 10; r++) { total += driver(); }
```

100 000 boxes in loops of 500, 20 and 10 iterations:

| mode | collections | minor avg | young at the last minor |
|---|---|---|---|
| before — default | **40** | 3 830 µs | 100 401 |
| before — `SLAG_OPT=0` | **40** | 3 013 µs | 100 401 |
| before — `--jitless` | 787 | 93 µs | 5 120 |
| after — all three tiers | 787 | ~83 µs | 1 024 |

On `raytrace` that was the row: default 9.42 s → **6.52 s**, its 2 minors (one
584 ms sweeping 10.1 M boxes) → 1 842 minors averaging 186 µs. `SLAG_OPT=0` went
9.97 s → 5.40 s. The interpreted run is unchanged (6.53 s → 6.67 s, noise now
that it is the slower of the three).

`--nursery-threshold` could not compensate, and the table says why: the quantity
that was wrong is *how often the heap is asked*, and no threshold changes that.

Two red herrings from the first reading of this defect are worth keeping,
because both are easy to hit again. The twelve-line `work(k)` loop that sums
`({a: i + k}).a` reports `collections=2`, which looks like a missing poll — the
optimizing tier *elides the object*, so it allocates nothing; its CLIF carried
the probe all along. And the compiled and interpreted lanes disagreed by a row
in `raytrace` because the two lanes have different loop shapes, not because one
lane lacked an emitter.

The fix moves collection pacing onto the heap counter
(`crux::heap::alloc_counter_ptr` handed to the JIT call context) and leaves the
iteration countdown for the termination request, which has no allocation to ride
on. `slag-jit` carries the resulting rule.

#### What it costs: `earley-boyer`, and why that row is not a regression

The 8-row V8-V7 set, 3 interleaved reps, same machine:

| row | before | after | |
|---|---|---|---|
| RayTrace | 356 | 475 | +33% |
| DeltaBlue | 575 | 608 | +5.8% |
| Richards | 464 | 467 | +0.6% |
| Crypto | 752 | 754 | +0.4% |
| NavierStokes | 133 | 133 | 0 |
| RegExp | 40.1 | 38.7 | -3.7% (noise: a count, ±1) |
| Splay | 1 853 | 1 590 | score noise; wall 4.02 s → 3.30 s |
| EarleyBoyer | 407 | 209 | **-49%** |

The Splay row's *score* and its wall clock disagree (1 853/4.02 s versus
1 590/3.30 s), so the harness number there is inside the benchmark's own noise;
the direct binary runs say the fixed one is the faster of the two.

`earley-boyer` is the real change, and it is the expected one. Before the fix
the compiled tier collected **117** times where the interpreter collects
**1 282** — 11x fewer, letting the young cohort reach **8.7 M** boxes and the
heap 9.2 M live, at the price of a 611 ms minor. That was the bug seen from the
other side. With the pace corrected the compiled tier matches the interpreter's
cadence (`young` at each minor is 8 202, i.e. the documented 8 192 nursery), so
it lands at 42 s against the interpreter's 58 s — still 27% ahead, where the bug
had bought it 2.5x by not pacing at all.

That makes the honest statement about the engine: **a minor on this heap costs
~20 ms at a 4 M live set and the trace's `pause_us` only sees ~1 ms of it**, so
the cadence, not the cohort bound, is what an allocating benchmark pays. Two
follow-ups fall out, neither of them part of this fix:

- **`--nursery-threshold` was inert above ~11 k** (fixed 2026-11-30). The
  floor for `young_dominated` is `2 x last_collected_live`, and
  `last_collected_live` is re-derived only by a *major* — a major whose sweep
  freed nothing stays disabled until the next script boundary. A frozen early
  baseline pinned the minor cadence at a couple of ten-thousand young however
  large the flag was: `--nursery-threshold 524288` still collected every ~11 k
  on `earley-boyer`. The trigger is now floored at the configured threshold, so
  the flag is monotone.

  That change was held back for a session by one test,
  `v8::array_buffer::tests::a_buffer_over_host_memory_releases_it_when_the_isolate_goes`,
  which turned out to be a separate defect: **heap teardown ran no box
  destructors.** `ArenaChunk` is a `Box<[u8]>`, `Agent::drop` does not collect,
  and there was no `Drop for Heap`, so a payload's `Drop` ran only when its box
  was **swept** — a `Gc<T>` owning an external resource therefore leaked it at
  teardown unless a sweep happened to run first. Running the live boxes'
  `vtable.drop` before the arena goes fixes it; the re-entrancy rule it needs
  is `Trace::request_finalize`'s, and the audit was that a destructor touches
  only a thread-local id queue or the host's deleter. Making those queues
  `try_with` is part of the fix: the walk runs at thread exit, when the slots
  are already destroyed (`cannot access a Thread Local Storage value during or
  after destruction`).

  With both in, the nursery default moves from 8 192 to **32 768** — the
  measured knee over the eight V8-V7 rows, 3 interleaved reps each:

  | row | 8 k | 16 k | 32 k | 64 k |
  |---|---|---|---|---|
  | EarleyBoyer | 187 | 299 | 403 | 468 |
  | RayTrace | 467 | 462 | 443 | 453 |
  | Splay | 1 562 | 1 490 | 1 438 | 1 322 |
  | Richards | 472 | 478 | 462 | 466 |
  | DeltaBlue | 556 | 548 | 587 | 535 |
  | Crypto | 751 | 755 | 731 | 751 |
  | RegExp | 38.0 | 39.7 | 41.1 | 41.7 |
  | NavierStokes | 133 | 133 | 137 | 130 |
  | **gmean** | 329 | 348 | **361** | 361 |

  `earley-boyer` is the whole story: at an 8 k cohort its minor costs ~4 ms and
  runs 1 270 times, and no cohort that small is worth that; at 32 k the same 10.9 M
  allocations need 348 minors. `splay` is the only consistent loser — a longer
  cohort is a longer pause, which its latency metric feels — and 64 k buys
  `earley-boyer` another 65 points for another 100 lost there, so the knee is at
  32 k. The peak heap grows by the cohort (32 k boxes is ~1.5 MB), which the
  earlier `raytrace` work already showed is nothing next to the 9.3 M-box cohort
  it replaced.

  Net against the binary from before this whole thread (3 interleaved reps, the
  new default in place):

  | row | before | after | |
  |---|---|---|---|
  | RayTrace | 339 | 452 | +33% |
  | EarleyBoyer | 392 | 401 | +2% |
  | RegExp | 39.5 | 41.1 | +4% |
  | DeltaBlue | 577 | 588 | +2% |
  | Richards | 484 | 464 | -4% |
  | Crypto | 762 | 743 | -2% |
  | NavierStokes | 134 | 132 | -1% |
  | Splay | 1 795 | 1 439 | -20% |
  | **gmean** | 358 | **361** | +0.9% |

  The 8 k default would now be *worse* than the old binary (gmean ~336): the old
  compiled code bought its rows by collecting 11x less than the interpreter, so
  restoring the pace and keeping a small nursery pays twice. `splay` is that
  effect concentrated — it is the row that under-collection flattered most.
  Before the pacing fix it ran **8 minors in the whole benchmark**, one of
  674 ms, with a 7.5 M-box young cohort.

  #### Why `splay` is the row that feels the cohort

  Its score is the *RMS* of per-batch pauses (`SplayUpdateStats` squares each
  one), so a peak dominates quadratically — but the peak's size is set by
  something other than the nursery:

  | threshold | minors | minor avg | minor max | young/minor |
  |---|---|---|---|---|
  | 8 192 | 966 | 281 us | 1 808 us | 8 319 |
  | 32 768 | 249 | 1 774 us | 2 871 us | 33 270 |
  | 131 072 | 49 | 12 166 us | 19 328 us | 131 891 |

  A 4x cohort costs 6.3x and a 16x cohort costs 43x, i.e. the per-box cost rises
  from 34 ns to 92 ns as the cohort outgrows cache. The reason is that the arena
  it is walking is **not** the cohort's size: `splay`'s `live` climbs from 33 k
  to **6.6 M boxes** in one benchmark and is only reclaimed at the end. Each
  `SplayRun` inserts 80 nodes whose payload is a depth-5 binary tree
  (`GeneratePayloadTree`, ~160 boxes each), and **only ~19% of every young
  cohort is collected** — `swept=1 595` of `young=8 316` at 8 k and `swept=6 389`
  of `young=33 270` at 32 k. The other ~80% is promoted, every time, at every
  threshold. So the minor walks young boxes scattered across hundreds of MB.

  That 80% is where the cost lives, not the nursery, and the first hypothesis
  was: **`JsObject` does not override `trace_dirty`.** The default is
  `self.trace(visit)` — every field — while `ArraySlots` has A5.1's bounded
  version (`dirty_from`, plus a `--gc-verify` net that asserts the bound really
  is a superset of the young elements). So a minor seeding an old splay node
  because the write barrier recorded its rewired `left`/`right` would walk
  `payload` too, and a depth-5 payload tree that had just been detached would be
  marked and promoted. A few hundred remembered boxes x ~160 boxes per payload
  would have been the promoted volume, and at every threshold.

  The fix looked like the A5.1 treatment for ordinary objects — a per-slot dirty
  bound on `JsObject`'s inline fields — and that was **built and measured, and it
  is not the lever.** The bound works (it passes `--gc-verify` on five rows and
  the whole suite) but it does not move the promotion at all:

  | | `live` at the last minor | Splay |
  |---|---|---|
  | before | 6 710 968 | 1 614 |
  | inline fields bounded | 6 711 968 | 1 427 |
  | bounded, and the property vector skipped too | 6 361 271 | — |

  Bounding `JsObject` was reverted: it costs 8 bytes of payload
  (`432 -> 440`, i.e. the next arena size class, +16 bytes per object) for no
  measured gain.

  So the ~27 k young boxes that survive each minor are **not** reached through an
  object's fields at all, and the "detached payload tree" model above is wrong.
  The seed drain named what they are instead: one young `JsObject` root owns
  27 681 of them, and the small seeds are single payload trees. A
  `GeneratePayloadTree(5)` is exactly **159 boxes** — 31 branch objects plus 32
  leaves, each leaf an object whose `array` is an Array object and its
  `ArraySlots` buffer and whose `string` is a `JsString` (31 + 32 x 4) — and the
  diagnostic printed `young=159` for those seeds verbatim. 27 681 is ~172 of
  them, each with the `SplayTree.Node` and key tag inserted with it, i.e. the
  payloads `SplayRun` inserted since the previous minor, still attached to the
  tree.

  That is the resolution: **the 80% survival is the live tree, not a root bug.**
  `splayTree` is a global holding all 8 000 nodes, so every payload an insertion
  attaches is reachable from an old object and must be promoted; only the
  detached ones die, and those are the ~20% `swept` reports. A per-object tracing
  bound could not have moved it, because the boxes are not garbage.

  The **old** generation is the other half, and it is where the dead weight is.
  A node removed by `findGreatestLessThan` was promoted while live and then
  detached, so its ~160 boxes are old-gen garbage only a major can reclaim — and
  the latch below means the run gets none. That is why `live` climbs to several
  times the ~1.27 M live tree and the teardown major sweeps almost all of it,
  leaving a few thousand behind: the tell that everything it took was dead.

  Re-measured on the native Windows binary after reverting the instrument
  (counts, which are platform-independent; the timings are not, and the table
  above stays Linux): 334 minors, 2 majors, `young=33 270` and `swept=6 387` per
  minor, `remembered` ~510, `live` climbing to 9 020 435, the teardown major at
  898 ms leaving 2 351. Same shape as recorded, so the diagnostic left no
  residue.

  Two things from that attempt are worth keeping for whoever picks it up: the
  bound has to be cleared by its reader (no generation stamp needed, unlike
  `ArraySlots`), and the one machine-code writer of `in_fields` is the compiled
  constructor fill (`emit_deferred_field_store`) — every other inline store is
  Rust, through `map_set` / `write_data_property_slot` /
  `deferred_field_write*`.

  The nearby policy lever was measured and it loses. A major that sweeps nothing
  disables majors until the next script boundary (`note_collection`), and
  `splay` hits exactly that: the first major runs at 28 k live, sweeps **0**, and
  disables the level for the rest of the run. 5.86 M dead boxes then accumulate,
  and the only major left is the teardown's **654 ms** one that sweeps all of
  them. Making the backoff geometric (re-arm at 2x the live count it backed off
  at) bounds the heap — 5.86 M → 2.57 M peak — and is a net loss on the row:

  | | majors | pointless majors | Splay | SplayLatency |
  |---|---|---|---|---|
  | back off to the boundary | 2 | 1 | 1 584 | 5 863 |
  | re-arm at 2x of live | 8 | 4 (swept 4/8/16/32 boxes) | 1 331 | 1 274 |

  Four of the eight majors ran at 84 k / 195 k / 418 k / 863 k live and swept
  4, 8, 16 and 32 boxes — 237 ms of pure overhead — and the three that did
  reclaim landed *inside* the benchmark's samples, where the RMS metric prices
  them. The deferral is not free either (400 MB of dead promoted boxes, and a
  654 ms pause deferred to the teardown that the score does not sample), but on
  this row it is cheaper. So the backoff stays, and `splay`'s memory is the price
  of its score today.

  With the live-tree resolution above, both directions are now closed rather
  than merely measured: the promotion cannot be avoided (it is the tree), and
  the reclaim cannot be scheduled inside the run (the RMS metric squares whatever
  pause a major lands in). What is left is the minor's unit cost. A mark-sweep
  over a cohort that is ~80% live pays a full vtable walk — 34 to 92 ns per box
  by cohort size, the table above — to promote data it then keeps; a copying
  nursery copies the same survivors out and drops the semi-space, which is a
  memcpy per box. That is the structural change the row is pointing at, not a
  trigger knob.

  A follow-up this thread handed over, and the highest-value item it found:
  `raytrace`'s young cohort is a quarter `ArgumentsSlots` — 2 594 635 boxes —
  every one of them the Prototype.js `Class.create` shape
  `this.initialize.apply(this, arguments)`, which builds an arguments object
  only to have `CallApply` spread it back. See
  `.notes/arguments-forwarding.md`.

  Chasing this turned up a third defect on the way, now fixed: **a minor did
  not derive its weak dead set from a scan-free mark.** Three of the four tests
  it broke were vacuous and are corrected — `weak_map_ephemeron_lifetime_under_minor`
  and its `WeakSet` sibling created the "dead" key with a top-level `var`,
  which is a **global object property** (`globalThis.dead` is defined
  afterwards), so the key was strongly reachable and must not be swept; they
  passed only because `after < grown` compares whole-heap live counts and
  *unrelated* boxes were swept in its place, 1, 2 or 4 of them varying by run.
  They now scope the key and assert on the entry list.

  The fourth, `finalization_registry_cleanup_job_runs_under_minor`, is a
  genuine fixture (`fr.register({}, 'held')` registers an unnamed temporary),
  and it pointed straight at the defect: at the same point a *major* swept the
  target (`swept=2`) while a *minor* kept it (`swept=1`), and instrumenting the
  minor's stages showed the only difference was the conservative stack scan
  (`after roots: target_in=false`, `after scan: target_in=true`) — the returned
  script's address was still a word on the native stack. The major survives
  that because, with a weak structure present, it derives the compaction's dead
  set from a GC-4 **scan-free** mark; the minor had no such pass, so a stale
  word kept a weakly held target alive through every minor.
  `collect_minor_inner` now does the same (`resolve_precise_ephemerons` over a
  scan-free mark from the precise roots, restricted to the young cohort), gated
  on `weak_present` so the allocation benchmarks (no weak structures) pay
  nothing.
- **A minor is not proportional to its cohort.** `earley-boyer`'s 1 000-odd
  minors cost ~20 ms each at a 4 M live set while the recorded pause is ~1 ms,
  so the untimed half (root gathering, the conservative stack scan) dominates.
  That is where the next multiple is.

## What the current design has taken as far as it goes

The register and materialization work is exhausted, and it is exhausted at
parity: the lifts that admit more bodies to the optimizing tier, the
per-iteration environment family, `is()`, `!==`, measured 1.002–1.020x against
`SLAG_OPT=0`. That is coverage, not speed, and it is worth having, but it is not
a lever.

The remaining gap is structural. Function-object creation costs ~340 ns per
closure where node eliminates a non-escaping closure outright (0.6 ns per
iteration), and the two `language` fixtures, which create closures per
iteration inside a `for (let x in obj)` head, are ~45% of the corpus's total
gap. No amount of register traffic reaches that.

## What is next

`.notes/register-tier-plan.md` is the plan of record, and its §5 ordering is
not the phase list read top to bottom: **A0**, function-object creation itself,
the ~340 ns term, gates the corpus total, because the two `language` fixtures
are ~45% of the gap and the closure path is two thirds of the larger one. A1/A1b
(coverage) is a precondition on those rows but is not what has to move, **D5**
(the callback lane) must precede **E** (generalized escape analysis) because
escape analysis has nothing to work on until a call boundary disappears,
**F1/F2** (the effect oracle, then GVN/loads) follow, and **B** (the typed value)
is off the critical path, the §1.3 census says the materialization residue is
small. C2 (a stack map) is owed by the first cut that keeps a heap reference in
a register. §1 has the census and the ablation, §7 the traps.

## Gates

Every performance change carries its own documentation in the same commit, and
holds all of:

- the corpus differential exact, `mismatches=0` across `jit`, `jitless`, node,
  and node `--jitless`, with identical results under `--gc-stress` and
  `--nursery-stress`;
- test262 `language`, `built-ins`, and `annexB` at 0 fail in both modes;
- workspace tests, `cargo clippy --workspace --all-targets -- -D warnings`, and
  `cargo fmt --all -- --check`.

A refusal is a parity decision, not a gap: the tier declines a step kind rather
than miscompiling it, and `JIT_DUMP_IR` names every refusal. A lift that makes a
row slower by more than 2% is a missing parity port, not a result.

## 2026-11-30: constructors with captures, compound element assigns, `==`

Three defects made whole shapes run at interpreter speed *with the JIT on*.
Each was invisible to the corpus rows that exist today; they were found from
the javascript-zoo (Octane) suite and then reproduced as corpus-sized probes.

**A constructor whose body has captured locals ran on the AST/env path.**
`ordinary_construct`'s certified fast path required
`scope.context_names.is_empty()`, so a constructor that creates closures over
its `var`s (the overwhelmingly common object shape: `function C() { var x; this.m = function(){ return x; } }`) fell to
`eval_statement_list`, and the closures created there carried an empty
`outer_chain`. Every one of their free-variable reads then compiled to
`Step::LoadIdent` — a dynamic environment-record walk per access — instead of a
frame/context slot. The fix builds the call path's per-call capture context
(`ScopeInfo::new_body_context`) in the certified construct branch and runs the
compiled body with it (`crates/runtime/src/function.rs`).

Measured (Octane `NavierStokes`, whose `FluidField` is exactly this shape):
score **112 -> 7332** (release, same tree; node 64851, node `--jitless` 3067).
The extracted `update()` loop went from **4242 ms -> ~60 ms** per 3 frames. The
allocation-heavy `richards`/`splay` constructors gain less because they are
capture-free (they already certified) and are now bound by call/property
helpers (below).

**`a[i] op= v` bailed both JIT tiers.** The bytecode for a compound computed
assignment is `... Dup2; GetMemberComputedKeep; <rhs>; AssignMemberComputed`.
Neither tier had an arm for `Dup2` or `GetMemberComputedKeep`, so the whole
body fell to the interpreter (~500 ns/iteration), and the register body's
fusion does not cover this shape when the RHS reads another array
(`x[i] += dt*s[i]`). Added both lowerings plus an inline compound dense-element
store in the per-step tier (`crates/jit/src/compiler.rs`). `GetMemberComputedKeep`
leaves a primitive key unconverted (ToPropertyKey is idempotent and side-effect
free) so the numeric key stays on the inline dense path; only an
Object/Function key runs `ObjectKeyToPropertyKey` once and writes the converted
key into the write copy, preserving the spec's single `ToPrimitive`. Measured
on the `x[i] += dt*s[i]` probe: **1710 ms -> 5.3 ms**. This is what took
`NavierStokes` the rest of the way (the `addFields` and `project` bodies).

**`==` was a helper per use.** The optimizing tier sent every `Op::Eq` to
`BinarySlow`, including `x == null` and number==number; the per-step tier only
inlined number==number. Added the nullish shortcut (a nullish operand equals
only another nullish; no coercion runs) in both tiers and routed `Op::Eq`
through the numeric fast path in `opt_lower.rs`. `x == null` in a loop:
**70 ms -> 29 ms**; it removed `richards`' ~0.37 M slow binary calls per run
(~10% of the row).

Validation: `cargo test -p runtime -p jit` (1214 + 415 pass), `cargo clippy -p
runtime -p jit -p cli --all-targets -- -D warnings` clean, and a differential
(`jit` vs `--jitless` vs node) over compound assigns with numeric, string,
object and typed-array keys. Remaining `richards` cost is the certified-call
and member-read helpers (`CertifiedCall` ~0.35 M, `GetMemberName` ~0.13 M,
`SetMemberSlot` ~0.12 M per run) — the next lever, not addressed here.

## 2026-11-30: named member updates compile (`o.x++`)

The follow-up to the constructor/compound/`==` arc. `Step::UpdateMemberName` had
no arm in either JIT tier, so any body containing `this.x++` / `this.x--` (a
very common object-method shape) failed the optimizing lift and the per-step
lowerer and ran interpreted. In richards that is `Scheduler.queue`,
`holdCurrent` and `WorkerTask.run`; four bodies were interpreted outright.

Added a per-step arm: a Number old value has `ToNumeric(old) == old`, so
`old ± 1` is exact and side-effect free and the store runs through the existing
validated named-store path (`emit_validated_member_store`); the result is the
new value (prefix) or the old value (postfix). Every other old value (BigInt, a
string/object needing a user-code `valueOf`) goes to a new `UpdateMemberName`
helper that applies `update_value` and the general [[Set]] machinery, with the
receiver's nullish check ahead of the coercion to match spec order. The suite
must not fall back to a body-level bail: the compiled code computes the inline
result or calls the helper, not the interpreter.

Measured (same tree, release): richards 470 -> **706** (+50%); the extracted
`runRichards` corpus probe 7.07 -> 4.93 ms. DeltaBlue/Splay are unchanged
because their hot bodies do not use the shape.

**Optimizing-tier lift (same day).** The lift now lowers `UpdateMemberName` to a
dedicated `Op::MemberUpdate` (`Imm::MemberUpdate { name, op, prefix }`; the
lowering mirrors the per-step arm: inline Number `± 1` through the validated
store, runtime helper for every other old value), and compound
`AssignMemberName` to `old <binop> value` + `Op::MemberStore` (the logical
short-circuit forms `&&=`/`||=`/`??=` still refuse). That removed the
`UpdateMemberName` and `AssignMemberName` whole-body bails from
DeltaBlue/Splay/RayTrace (opt bodies 64/15/40 -> 66/16/43). The isolated
`this.n++` probe is **29.4 -> 20.1 ms** (~46% faster).

A caveat worth recording, now measured rather than assumed. On the
`runRichards` probe the optimizing tier looked 5-8% behind the per-step tier at
min-of-2/3, but that is allocation/GC noise: at min-of-5 the same binary reads
**4.83 ms (opt) vs ~4.69 ms (per-step)**, a ~3% delta inside the session's noise
band. Isolating further with the pass seams (same binary, so no layout
confound): `SLAG_GUARD=0` costs **32%** (7.13 ms — the read guard is
load-bearing), `SLAG_MEM2REG=0` costs ~3%, and quiet probes put the call lane at
**parity** (72.2 vs 72.3 ms) while arithmetic is opt +27% (48.5 vs 61.7) and
property-heavy opt +40% (69 vs 114). So there is no codegen defect to chase on
richards: the optimizing tier is near parity there and clearly ahead on the
shapes it targets. The four hottest richards methods still bail on
`Malformed("unreachable block")` and run per-step, which happens to be the
marginally faster tier for that allocation-heavy loop.

Verified: cargo test -p runtime -p jit 1214 + 415 pass; clippy -D warnings and
fmt clean; the 83-row corpus differential is mismatches=0; differentials over
prefix/postfix number, string, BigInt, object-`valueOf`, nullish receivers, and
compound member assigns (`+= -= *= /= %= **= <<= >>= >>>= &= ^= |=`, string and
BigInt operands, logical `||=`/`&&=`/`??=`) are identical to node and to
`--jitless`.

## 2026-11-30: typed-array element lanes were compiled out of the CLI

The `arrays/typed_array` row was 61.75 ms against node's 1.11 ms (~55x). The
cause was not the lane's codegen but a compile-time gate: `crates/cli/Cargo.toml`
builds `runtime` with `features = ["fs", "workers"]` (the test262 `$262.agent`
host needs it), `byteblock` defines `pub const WORKERS: bool =
cfg!(feature = "workers")`, and all four typed-array inline arms began with
`if crux::typed_array::WORKERS { jump(slow); return }`. So in the shipping CLI
**every** typed-array element read and store went through a helper — the row
showed 14M `GetMemberComputed` + 14M `SetMemberComputed` calls.

The gate was over-broad. `SharedBuffer::read`/`read_into`/`write` already take
the plain `copy_nonoverlapping` path for a *non-shared* block under `workers`
and the per-byte relaxed atomics only when `is_shared`; the block is a
byte-addressable base in both builds. Replaced the compile-time bail with a
runtime `is_shared` load from `BufferFlags` folded into the geometry gate: a
SharedArrayBuffer still declines to the helper (its bytes may be touched by
another agent thread), every other block takes the plain machine access in both
builds. Same change in `emit_typed_array_read_into` /
`emit_typed_array_store_inline` (compiler.rs) and
`emit_typed_element_read`/`emit_typed_element_store` (opt_lower.rs). The typed
length inline is un-gated too: it reads the engine-side `array_length` and
one-byte flags (identical offset in either cfg), never a block byte.

Measured (same release tree): `arrays/typed_array` **61.75 -> 15.5 ms** (~4x),
node gap ~55x -> ~14x; `--jitless` unchanged (153.7 ms), confirming this was
JIT-only. The 28M per-element helper calls are gone.

**The trap:** `WORKERS` is a compile-time constant, so gating a lane on it
silently deletes the fast path from every `workers` build — which is the
shipping CLI, not the single-agent test build. Gate on the live buffer state
(`is_shared`) instead. The three JIT tests that skipped their inline assertions
behind `if !crux::typed_array::WORKERS` now assert unconditionally and pass in
the `workers`-unified build.

Verified: `cargo test -p jit -p runtime` (415 + 1214) and `cargo test -p jit
-p cli` (workers unified) pass; clippy `-D warnings` and fmt clean; typed-array
element-kind/coercion/clamping/OOB/shared differentials and a `.length` /
resizable-view probe are identical to node and `--jitless`; the 83-row corpus
is mismatches=0.

## 2026-11-30: the regexp `test` scaffold, not the engine

`opcost/regexp_test` was 44-46 ms against node's 1.5 ms (~29x). The engine is not
the cost: `/z/.test("")` on empty input is ~218 ns, a plain JS method call is
20 ns, and `m.abs(x)` (a native through a member) is 6 ns, so ~218 ns is fixed
`RegExp.prototype.test` scaffold that runs before any matching. It did three
avoidable per-call things: encoded + interned `"exec"` (`JsString::from_utf8`
into `PropertyKey::from_js_string`), looked up `%RegExp.prototype.exec%` by name
in the intrinsics `HashMap<Rc<str>>` (SipHash over a 23-char key) just to compare
the resolved `exec` against it, and fetched the compiled program a *second* time
after reading `lastIndex` even when that read provably could not have run user
code.

Fixed with caches and one exactness-preserving skip: a cached `exec_atom()`
(mirroring `last_index_atom()`); a cached `Intrinsics::regexp_exec()` (mirroring
`apply_builtin`/`call_builtin`); and `read_last_index` now returns whether the
read *may* have run user code — only an accessor/absent own property or a heap
`lastIndex` whose `ToNumber` runs `valueOf` can call `compile()` and recompile,
so an own data property holding a primitive reuses the program fetched before
the read. `regexp_builtin_exec` uses the same flag to skip its second
`RegExpState` clone (source + flag text).

Measured (one-row corpus, interleaved min-of-3, same machine): **45.7 -> 39.4 ms**
(~14%); full-corpus row 45.0 -> 40.9. Validated: regexp sweeps green (built-ins
1899, language 279, annexB 62, 0 fail), `cargo test -p runtime -p crux` (1214 +
290), and a differential over own-`exec` shadowing, non-object `exec`, an object
`lastIndex` whose `valueOf` recompiles mid-read, and the g/y protocol — identical
to node and `--jitless`.

**Attributed: `builtins/async_churn` is allocation volume, not the stack
reservation.** That row is ~16 us per async call (~75x node). Three measured
facts, in order:

- **The timed region includes the post-call drain.** `bench_once` times
  `Context::call(bench)`, which runs through `entered` and drains the job queue
  (the `Auto` microtask policy) before returning. So each await that queues a
  resume job is *both* parked and resumed inside the timed window; the row is
  park + drain, not park alone (the corpus comment that says otherwise is
  wrong). A probe that awaits a never-settling promise (reactions attach, no
  job is queued) measures **~6.5 us/ call**; the real row measures **~16 us**, so
  the drain is **~9.5 us** of resume-job machinery plus the garbage each
  completion leaves.
- **The 512 KB `vm.stack` reservation is not it.** `--jitless` (which never
  reserves) is equally slow, and this body does not take the JIT path that
  reserves. Do not "fix" the reservation.
- **Park is ~6.5 us of async setup**, and `Function::create_builtin` is a
  recurring cost in it: an async call mints ~4 builtin closures (two capability
  resolving functions, two await resume handlers) and `new Promise(fn)` alone
  measures ~2 us. `create_builtin` still defines its `length`/`name` boilerplate
  through the slow general `define_property` path — the Cut 66
  `fresh_data_define_attrs` fast path (~100-140 ns/key) is used by
  `register_function` but not here. That is the next contained lever, but it is
  a `crux`-wide change (every builtin closure), so validate against the full
  workspace test + built-ins sweep, not one row.

Instrumenting the resume phases showed `settle_async_completion`'s own work is
~0.5 us, so the drain cost is the job/reaction dispatch and the GC of the freed
async state, not the settlement algorithm — and, as the next section shows, it
was really the builtin identity-chain scan. `--profile prof`/`SLAG_SAMPLE`
deadlocks on this workload, so the split was found with env-gated `Instant`
phase timers (removed).

## 2026-11-30: the async drain was the builtin dispatch scan

Following the attribution above, the drain (~8 us/resume) was the builtin
dispatch scan, not GC. An async resume handler is a fresh builtin closure minted
per async call (`make_resume_handler`), so its function id never recurs and the
per-id `builtin_dispatch_cache` can never warm. `call_inner` therefore ran the
full `resolve_builtin_dispatch` identity scan — arms 1..20, each an
`intrinsics.get` (SipHash over a `%`-name) — before reaching arm 21
(`dispatch_resume`) on *every* await resume. The same cold-id failure the
`new_promise_capability` comment records for the capability executor (18.3 us of
18.7 us).

Route it in O(1) first: on the cold path, before the `%eval%`/`%evalScript%`
probes, ask `async_await::dispatch_resume` once — a single `async_resume` id
lookup that returns `Some` only for a resume handler and leaves every other
builtin's cold resolve unchanged (one extra probe, once, before its cache warms).

`builtins/async_churn` **38.8 -> 14.6 ms** (2.7x; the isolated 2000-await row
31.5 -> 11.0, ~16 -> ~5.5 us/call); `--jitless` moves the same (39.0 -> 14.7), so
it is the interpreter dispatch, not the JIT. The builtins family mean drops
16.35 -> 10.06 and the corpus overall 10.09 -> 9.25.

The same fresh-closure-per-call pattern is in the sibling dispatches — arm 25
(`async_generator::dispatch_await`, `for await`), 22/34 (async-from-sync), 35
(async-body disposal), 37/38 (deferred module) — and each still pays the scan
until routed the same way; there is no `for await` corpus row to measure, so
that is a follow-up with its own probe rather than an unmeasured guess.

Verified: async/generator sweeps green (language await 2153, async 6033;
built-ins Promise 732, Async 442, Generator 157; 0 fail), `cargo test -p runtime
-p cli`, and the 83-row corpus mismatches=0 with no builtin-row regression.

## 2026-11-30: async iteration's sibling dispatches, and the memory it parks

Extended the O(1) cold route to the other async-iteration closures that are
minted fresh per step — arm 25 (`async_generator::dispatch_await`), 22
(`dispatch_async_from_sync`) and 34 (the async-from-sync value-unwrap
continuation) — because each has the same cold-id scan. A `for await`-over-an-
async-generator probe (3000 drains of `gen(3)`, `scratch/fa`) went **220 -> 124
ms** (~1.8x); the residual there is the async-generator state volume, not the
dispatch. Sweeps green (language for-await-of 1289, async 6033, built-ins
AsyncGenerator 72, AsyncIterator 13).

**Found while probing: this workload is also a memory scaling defect, and it is
why it is not a corpus row.** The probe parks ~500 MB for 3000 iterations (peak
RSS 528 MB; a plain 2000-`await` row peaks at 50 MB, so it is the async-
generator machinery, not the awaits). In one process that burst also slows
*unrelated* later rows that allocate heavily — `strings/concat_loop` goes 15 ->
255 ms after the 3000-iteration probe and 42 ms after a 300-iteration one, so
the cost scales with the burst and survives the per-row `collect_garbage`.
That is the thread-global arena staying large (the async-generator garbage is
reclaimed, but the pages are not returned and later GC/allocation scales with
them), consistent with the "retention is not pacing" trap. Adding the row to
the shared corpus would make every later row unreliable, so the probe stays in
`scratch/seq` (two-file dir: for-await then `concat_loop`) until the
async-generator footprint is bounded. The likely lever is the never-removed
`async_generator_awaits` entries (inserted per await at
`async_generator.rs:1019`, never reaped — the async-function
`release_resume_handlers` fix was never ported) plus the per-suspension
generator state/Vm; measure peak RSS, not a clock, before and after.

**Fixed 2026-11-30: the await-entry table was the leak.** The state now records
its current resume-closure pair (`AsyncGeneratorState::await_handlers`) and
removes the previous pair on the next `attach_await` (their promise already
settled — that is what resumed the generator) and on completion; completion
also drops the suspended `vm` and `body_env` (the async-function
`release_state_vm` equivalent). A single generator that awaits 200000 times
(400000 entries if unpruned) went **232 -> 22 MB peak RSS (~10x)**, and an
inline one-generator-at-a-time run 406 -> 373 MB. Sweeps green (for-await-of
1289, async 6033, AsyncGenerator 72, AsyncIterator 13, Promise 732; 0 fail).

What this does **not** fix, and the corrected diagnosis of the residual: the
parked-3000 shape still peaks ~518 MB, and it is **not GC garbage and not a
leak** — it is allocator RSS retained from cumulative Rust-heap churn across the
harness's ~6 calls (2 warmup + a differential + 3 timed, each draining), measured
on 2026-11-30:

- A **single** call of the same shape peaks at **86 MB** — the per-frame cost
  (~28 KB) is the same as a plain parked `await` (3000 `await num` = 84 MB).
  There is no per-for-await frame blowup.
- `--nursery-threshold 4096` leaves the 518 MB peak **unchanged** (513 -> 518),
  so it is not collected garbage that a tighter nursery would bound.
- Peak scales with the iteration count and the call count: 300 iterations x 6
  calls ~ 60 MB, 3000 x 6 ~ 504 MB, linear.

So the lever is **fewer Rust-heap allocations per async-iteration step** (each
await mints two `Function::create_builtin` closures + two `Rc` entries, and each
reaction a boxed job closure; caching a resume-handler pair per async generator
the way `AsyncFunctionState` caches `resume_ok`/`resume_err` would remove two
`create_builtin` per await), or a smaller corpus row. Do **not** chase GC pacing
here: the allocation counter and the minor/major triggers could not have moved
this number (the nursery test above rules it out). Until the churn is reduced, a
`for await` corpus row still perturbs later rows through the retained heap and
stays out of the shared corpus; the probe lives in `scratch/seq` (for-await then
`concat_loop`).

**Done 2026-11-30: the resume-handler pair is now reused.** `AsyncGeneratorState`
holds `resume_ok`/`resume_err` (created once) and the current `await_kind`; an
await attaches the cached pair and only updates the kind, so it mints no closures
(the `AsyncGeneratorAwaitEntry` lost its `kind`; `dispatch_await` reads it from
the state — exactly one await is pending at a time). A long-lived generator that
awaits 200000 times went **427 -> 262 ms (1.6x)** and 36 -> 20 MB peak RSS (those
awaits had each minted two builtins); a 300-iteration for-await probe 60 -> 37 MB;
the parked-3000 probe 504 -> 462 MB. Sweeps green (for-await-of 1289, async 6033,
AsyncGenerator 72, AsyncIterator 13, Promise 732, Generator 157; 0 fail).

The parked-3000 peak is still ~462 MB (dominated by the simultaneously parked
drain + generator states and the remaining per-reaction job-closure churn), so the
row still stays out of the shared corpus; the honest next step is the boxed job
closure per reaction (`PromiseReaction`/`Job`), not more handler work.

## 2026-11-30: the retained memory is the append-only arena, measured

Added `SLAG_HEAP_STATS` (per corpus row: `arena_mb` committed, `live_mb` and
`live_boxes` after a final collect, `chunks`, `free` slots, `young`). It settles
the question the earlier sections left open, and the answer is not GC garbage,
not a leak, and not the handler/context structures (all three measured and
ruled out):

```
for-await 3000 row   arena_mb=341.0  live_mb=0.70  chunks=341  free=1218003  live_boxes=2190
for-await 300 row    arena_mb=59.0   live_mb=0.70  chunks=59   free=208805   live_boxes=2190
concat alone         arena_mb=14.0   live_mb=0.69  chunks=14   free=200963   live_boxes=2181
concat after 300     arena_mb=69.0   live_mb=0.69  chunks=69   free=358295   live_boxes=2184
```

After a collection the live set is ~0.7 MB (about 2 190 boxes) in every case,
but the **arena** is 341 MB after the burst and 1.2 M swept slots sit on the free
lists. `Heap`'s arena is 1 MiB chunks ([`ARENA_CHUNK_SIZE`]) appended by the bump
and **never freed** (a swept slot is reused from `free`, but its chunk is kept),
so the high-water a transient burst reaches stays committed for the process's
life. That is the ~460 MB RSS, and it is why an unrelated later row is slow: the
sweep's arena walk is O(committed), so `concat_loop` at a 69 MB arena pays for it
(15 -> 35 ms after a 300-iteration burst). In a real process one async/GC-heavy
burst leaves the heap permanently larger.

**The fix (implemented in the next section): release fully-dead arena
chunks.** A chunk can be dropped when it holds no live box (every slot is in a
free list or was never bumped). On a major, when `committed_bytes` is far above
`allocated_bytes`, walk each chunk for a live box, and for the dead ones remove
their slot addresses from `free` (by `[start, end)` range), drop them from
`chunks`/`order`, and rebuild `arena_low`/`arena_high`. Addresses of live boxes
stay stable, so the JIT's baked pointers are unaffected; slot reuse already
recycles addresses, so no new conservative-mark hazard. Validate with the full
test262 sweep **and** `--gc-stress` (which the collector runs per allocation
and would catch a chunk freed under a live box), plus `SLAG_HEAP_STATS`
showing `arena_mb` collapsing to near `live_mb` after the burst.

## 2026-11-30: fully-dead arena chunks are released on a major

`Heap::release_dead_chunks` runs at the end of a successful major sweep. It
walks each chunk for a live box; a chunk with none returns its `[start, end)`
to the allocator, its slots are purged from the size-classed free lists (a
binary search over the released ranges, which are disjoint and sorted), and
`order` is rebuilt (its indices into `chunks` shifted) together with
`arena_low`/`arena_high`. A live box keeps its chunk, so its address is stable
(a JIT-baked pointer is unaffected), and slot reuse already recycled swept
addresses, so a released chunk adds no new conservative-scan hazard. The gate
`committed <= live*2 + 4 MiB` keeps the chunk walk off the steady-state path
(a churn loop reuses its free slots and stays within a chunk or two).

Measured with `SLAG_HEAP_STATS` on the same probes:

```
before  for-await 3000    arena_mb=341.0  live_mb=0.70  chunks=341
 after  for-await 3000    arena_mb=1.0    live_mb=0.70  chunks=1
before  concat after 300  arena_mb=69.0   live_mb=0.69  chunks=69
 after  concat after 300  arena_mb=3.0    live_mb=0.69  chunks=3
```

And the unrelated `concat` row after a burst no longer pays for the retained
chunks (the sweep's arena walk is O(committed)): it runs at its own ~11 ms with
a 3 MB arena instead of 35 ms behind a 69 MB one. Validated with `--gc-stress
--gc-verify` on an async-drain probe and a scattered-live allocation burst (a
chunk freed under a live box would fault), the full `built-ins`/`language`/
`annexB` test262 sweeps (the 11 TypedArray NaN-conversion failures were
already there, identical on the pre-change tree), and the cross-engine corpus
run (`mismatches=0`).

The for-await row still stays **out** of `tools/corpus/workloads/`, for a
second reason now that the pollution is gone: the corpus cannot time it fairly.
Slag drains the microtasks a `for await` queues at the end of each corpus call,
inside the timed region, while node defers the same jobs to its event loop
after the call, so node's number is the synchronous submission alone. Measured
on a 500-iteration, three-await-per-iteration row: slag 13.9 ms, node 0.1-0.4
ms — the latter is timer noise, and the gap swung 52x to 98x between runs. A
row that is that quantization-dominated on one engine would poison the family
mean while measuring the harness's asymmetry, not the engine. It becomes a
fair row only if the node runner drains to quiescence *inside* its timed
region (a `setImmediate` hop per call, which shifts every other row's node
time and needs a protocol change: `tools/corpus/README.md`), so the async
probes stay in `scratch/` until then.

## 2026-11-30: the per-await and per-promise cost, cut four ways

The async rows were the corpus's worst (async_churn ~36x off node). A temporary
rdtsc instrument (`SLAG_ASYNC_PHASES`, removed before commit) split one 2000-call
row into per-op phases. Cycles per op, on the shipping JIT (the rows read the
same under `--jitless`: the bodies are trivial and the cost is all machinery):

```
async call, no await   call_total 9178   cap 2926 (resolvers 1545, obj 350, proto 300)
async call, one await  call_total 17213  run 3160  attach 4464  resume 4848  job 6002
promise + then         new_promise 1831 x2   job 1097 (handler 905)
```

Four fixes, each measured against the pre-change binary interleaved
(`scratch/ab.py`, 5-6 paired rounds, min and median of B/A):

- **A resume handler is an internal builtin.** `make_resume_handler` minted two
  `create_builtin` closures per async call, each materializing own `length` and
  `name` properties that no script can ever read (the closure is only ever
  called by the engine as a reaction handler). `Function::create_internal_builtin`
  allocates the box with no boilerplate; `Function.prototype` still answers `0`
  and `""` if a host inspects it. This alone took the await row 11.2 -> 5.5 ms.
- **A promise resolving function takes an O(1) cold route.** It is a fresh
  builtin closure per promise (`create_resolving_functions`), so its id never
  recurs: `call_inner`'s 42-arm identity scan ran on every settle, and its memo
  insert grew `builtin_dispatch_cache` once per promise ever created. One
  `function.resolver()` field check now routes it, before the scan.
- **An async function's capability is internal.** Its resolving functions are
  never handed to script (the body's promise is settled only by the async
  machinery), so `new_internal_capability` builds the promise with no closures
  and the settle calls `resolve_promise`/`reject_promise` directly through
  `settle_capability`/`reject_capability`. `AsyncBodySettlement::Function`
  carries the capability for the disposal path, which settles the same way.
- **`%Promise%` and `%Promise.prototype%` are cached on the realm.**
  `GetPrototypeFromConstructor`'s `Get(constructor, "prototype")` was a generic
  keyed read per promise; `Promise.prototype` is non-writable and
  non-configurable, so for the realm's own `%Promise%` the cached intrinsic is
  exact. The constructor lookup replaced three `Intrinsics::get("%Promise%")`
  SipHash probes in the async entry and await-attach paths.

Paired, same session, pre-change binary vs the final one, on 10x scaled probes
(rows of 30-350 ms, above the cross-binary noise floor; B/A median of the
per-round ratio, 5-8 rounds): the async_churn shape **0.51-0.54** (-46 to
-49%), the no-await async call **0.64-0.67** (-33 to -36%), promise+then
**0.97-0.99** (unchanged — the 2000-iteration row sits at the floor, where
individual rounds read anywhere from -12% to +4%). The corpus run reads
async_churn 15.2 -> **7.2 ms** (gap 36.3 -> 25.3) and mean-jitGap 9.27 -> 8.68,
with the same result parity.

Validated: `cargo test --workspace` (all pass), clippy `-D warnings` clean,
`--gc-stress --gc-verify` on async probes covering await, rejection after a
suspension, a caught await-rejection, a returned thenable, and `using` inside an
async body; the three full test262 sweeps are byte-for-byte the baseline
(annexB 1086/1086, language 23726/23726, built-ins 23810/23821, the same 11
pre-existing TypedArray NaN-conversion failures); the corpus reports
`mismatches=0`. The filtered `language/*async*` sweep under `--gc-stress` shows
54 async-generator destructuring fixtures hanging on "never called $DONE" —
identical on the pre-change tree, so it is a pre-existing hole in that
instrument, not a regression here.

## 2026-11-30: the reaction-job path is tight; the resolver call was not

Profiling moved from the await entry to the job path. The reaction job itself
is ~1.1k cycles: the handler call is 905 of them, the capability settle 82, and
the rest is the two promise hooks plus the `run_job` preamble; the enqueue is a
`Job` box and a `VecDeque` push. Nothing structural was left to remove there
(a process-global gate on the promise hooks would save ~110 cycles/job, ~1% of
the row, and is not worth the branch on every promise operation).

What was expensive is the *resolver call* inside `new Promise(executor)`.
Shape probes at 20k iterations: `Promise.resolve(i)` (a bare promise, no
resolvers, no executor call) 0.12 us; `new Promise(function(){})` (two
resolvers plus the executor call) 1.01 us; `new Promise(function(r){r(i)})`
1.55 us — so `resolve(i)` cost ~0.54 us because it withdrew to the general
path (`PendingCall`, `function::call`, `call_inner`, the dispatch memo) even
after the previous section's id routing, which had only removed the scan, not
the call.

`BuiltinCall::Resolver` now classifies a resolving function in
`Agent::builtin_call_lookup` (final for the box's life, checked before the
registry probe), and the three dispatch sites run it in place: `Vm::fast_call_core`,
the JIT's `call_slow`, and `try_builtin_call`. It is engine code like a
registered handler, so the nested call it can trigger (a `then` getter, a
thenable's `then`, a promise hook) returns before it does; only a host callback
withdraws. `call_inner`'s field check stays as the route for every other
caller. The classification is gated by `SLAG_RESOLVER_INPLACE` (on by default;
`=0` is the control), read once per process.

Measured on the **same binary** through that seam, 8 paired rounds (the
cross-binary comparison read -13% on one build and parity on a rebuild, which
is the layout swing a 6 ms row is known for): `new Promise(r => r(i))` at 20k
iterations **0.884** median B/A (-12%), the promise_churn row **0.910** (-9%),
and async_churn 0.985 (that row has no user resolver call, as expected). The
corpus reads promise_churn 6.8 -> 6.1 ms with `mismatches=0`.

Verified: `cargo test --workspace` 6146 pass / 0 fail; clippy `-D warnings`
clean; `--gc-stress --gc-verify` on a thenable object, a `then` getter, a double
settle, self-resolution, await, post-suspension rejection, a caught await
rejection, a returned thenable, and `using` inside an async body; test262
annexB 1086/1086, language 23726/23726, built-ins 23821/23821 — all 100%, since
`080e9179` fixed the 11 TypedArray NaN-conversion fixtures that were the
tail of the previous baseline.

## 2026-12-01: a certified async body skips declaration instantiation

The async entry was the remaining per-call cost. An rdtsc phase instrument
(removed before commit) on the 2000-call async_churn row split a 10.4k-cycle
call: instantiation 3.9k (38%), attach 2.5k, run 1.5k, state 1.2k, resume
settle 1.3k, capability 0.5k, env 0.3k, fetch 0.1k.

`call_async_function` ran `function_declaration_instantiation` unconditionally,
and then `setup_certified_frame` filled the same params from the frame slots.
`ordinary_call` has skipped instantiation for a certified body since Cut 3 —
its certification excludes `this`/`arguments`/`new.target`/eval/import/private
names/Annex B, so the body's bindings are frame slots and no function-env
bindings are needed. The async path now takes the same branch when
`ir.scope.is_some()`; a non-certified body (eval, `arguments`, defaults) keeps
the instantiation.

Measured paired on shape rows of the same binary: async_churn **-30%** (median
B/A 0.696) and the 20k-iteration await row **-57%** (0.433 — at that size the
removed per-call bindings were also feeding the collector). The corpus reads
async_churn 6.1 -> **3.9 ms** (gap 14.7 -> 9.7) with `mismatches=0`.

Verified: `cargo test --workspace` 6146 pass / 0 fail; clippy `-D warnings`
clean; `--gc-stress --gc-verify` on await, rejection after a suspension, a
caught await rejection, a returned thenable, `using`, and a thenable resolver;
test262 annexB 1086/1086, language 23726/23726, built-ins 23821/23821, all
100%.

## 2026-12-01: a builtin's boilerplate keys are interned once

Splitting `create_builtin` with the same instrument: 723 cycles per call — the
box 188, the `length` define 293, the `name` define 242. Both defines went
through `PropertyKey::from_js_string`, which re-interns the key per call (the
thread-local interner memo, then possibly the global interner), and every
per-call builtin closure (a promise resolver, an engine handler) pays for both.

The two names are constant and Atoms are never collected, so `create_builtin`
caches the interned ids per thread and defines through `define_property_key`.
Paired same-session: the `new Promise(r => r(i))` shape **-4%** and the
promise_churn row **-6%** (median). What remains per define is the spec's own
path (`ValidateAndApplyPropertyDescriptor` on a fresh object); bypassing it for
a two-property object is not worth a second definition of the define rules.

## 2026-12-01: the per-await state and tables

After the instantiation cut, the same instrument put the remaining async call
at attach 2.5k, state 1.2k, run 1.5k, resume settle 1.3k. Three changes here,
each measured on the same binary against the previous build:

- The id-keyed tables on the await/promise path (`async_resume`,
  `promise_compound`, `promise_finally`, `generators`, `async_generators`) were
  std `HashMap`s with SipHash, which `IdMap`/`IdentityHasher` exists to replace:
  the keys are already unique sequential ids. await row (20k) **-5.6%**.
- `AsyncFunctionState.vm` was a bare `Vm`, while `take_vm` hands back a
  `Box<Vm>`: every async call moved the Vm (inline frame and all) into the
  state's `Rc` allocation, freed the pool's Box, and at completion moved it out
  again into a fresh Box. It is now `Option<Box<Vm>>` — the shape the generator
  states already use — so the pooled Box moves by pointer and `None` is the
  terminal state. await row **-8.7%**.
- The resume-handler record was stored as `Rc<ResumeHandler>` in the table, a
  second allocation per handler (two per async call) on top of the one
  reference to the state it already holds. Stored by value now. await row
  **-7.4%**.

Together, against the previous build: the 20k await row **-24%** (median B/A
0.763), async_churn **-11%** (0.887), promise_churn unchanged (0.976). The
corpus reads async_churn 3.9 -> **3.1 ms** with `mismatches=0`.

Verified: `cargo test --workspace` 6146 pass / 0 fail; clippy `-D warnings`
clean; `--gc-stress --gc-verify` on await, post-suspension rejection, a caught
rejection, a thenable, `using`, a thenable resolver, and a top-level-await
module; test262 annexB 1086/1086, language 23726/23726, built-ins 23821/23821.
(A CLI module that combines top-level await with `using` reports "did not
settle" identically on the pre-change build — pre-existing CLI behaviour; the
module fixtures in test262 cover that path.)

## 2026-12-01: `await` of a primitive skips the intermediate promise

What remained of `attach` was the spec's own structure: `PromiseResolve`
builds a promise, `PerformPromiseThen` attaches two reactions and enqueues one
job, and the await machinery minted two builtin handler functions for them.
For a primitive awaitable `PromiseResolve` runs no user code (`then` is never
read), and the promise it builds is never exposed — so with no promise hook
installed nothing can observe it. The rejection tracker cannot correlate it
either: it never saw an Init hook for that promise, and a fulfilled promise
produces no Reject event.

`attach_await` now enqueues the resumption directly for a primitive awaitable
in a hook-free realm, with the suspended body's own promise as
`current_task_promise` and the same queue position — no intermediate promise,
no handler functions, no reaction record. An object/function awaitable (a
thenable) and any realm with a hook installed take the full path; a new test
(`a_hook_installed_realm_still_makes_the_intermediate_await_promise`) pins
that guard.

The shortcut's job closure holds the state as a Rust `Rc`, which the
conservative closure-region scan cannot follow into the state's `Value`s —
`--gc-stress` proved it (a segfault on an async body with a `using` resource).
`AgentRoots::await_states` is the tracing edge: keyed by the state's address,
inserted at the attach and removed by `release_state_vm` at completion (and on
the engine-error path, which now hands the VM back instead of dropping it
unrooted).

Measured same-session against the previous build: async_churn **-47%** (median
B/A 0.526) and the 20k await row **-32.5%** (0.675); the no-await async call
and promise_churn are flat, as they must be. The corpus reads async_churn
**1.5 ms** (gap 6.6x) with `mismatches=0`.

Verified: `cargo test --workspace` 6147 pass / 0 fail; clippy `-D warnings`
clean; `--gc-stress --gc-verify` on await, a thenable, `using` (the case the
rooting edge fixed), rejection, a caught rejection, a thenable resolver and a
top-level-await module; test262 annexB 1086/1086, language 23726/23726,
built-ins 23821/23821, all 100%.

## 2026-12-01: a promise resolving function defers its boilerplate

Attribution first: temporarily creating the resolvers with no own properties
measured **-27%** on promise_churn and -10% on the 20k construct shapes. The
`length`/`name` defines were about a third of `new Promise`'s capability, and
their property-vector writes also feed the collector.

A resolving function is now built by `create_internal_builtin` with
`props_pending` set and its pending name (`""`) on the box;
`ensure_function_properties` materializes `length` 1 and `name` `""` from the
resolver record on the first own-property observation, through the same barrier
every other deferred function uses (a read's chain probe declines while the flag
is set, `getOwnPropertyNames` materializes the whole set). Snapshot-safe: a
builtin is only serializable through a host callback, so a resolver never
round-trips as a deferred builtin and cannot lose its properties to a restore.

Measured same-session against the previous build: promise_churn **-26%** (median
B/A 0.736), the construct shapes -10%, the async rows flat. The corpus reads
promise_churn 5.8 -> **4.8 ms** with `mismatches=0`.

Verified: `cargo test --workspace` 6148 pass / 0 fail; clippy `-D warnings`
clean; `--gc-stress --gc-verify` on await, a thenable, `using`, rejection, a
caught rejection, a thenable resolver and a top-level-await module; test262
annexB 1086/1086, language 23726/23726, built-ins 23821/23821, all 100%.

## 2026-12-01: an iteration result reuses its cached shape; a resume's context moves once

Flat self-time sampling on a 6M-`next()` probe priced the resume path in phases
(temporary rdtsc counters, gated on an env seam): lookup 49, pre-run 62, the
compiled run 137 and **post 246** cycles of ~630. `post` split into the iteration
result object (`ordinary_object_create` 106, adopt 36) and the context pop/store.
A same-binary seam that skipped the per-resume execution-context push/pop saved
~30 ns, so the 208-byte `ExecutionContext` moves are real, not noise.

`CreateIterResultObject` had a cached `{value, done}` shape but still resolved
the canonical empty map again to create the object on:
`ordinary_object_create` re-entered the empty-map cache (a TLS heap-cell lookup
plus a `TypeId` scan) on every iterator step. The fork's base is now cached
beside the shape and the object is created with `ordinary_object_create_with_map`
(`mark_prototype` already ran when the shape was forked, and is idempotent). The
resume path also stores the popped context straight into the state — the
`ok_or_else` + `Some(..)` pair copied it twice — and the compiled resume no
longer re-derives `suspended_at_delegate`, which is now computed only on the
interpreter arm that uses it.

Measured paired, same session, on `--corpus` (5 rounds each): generator_loop
**32.93 -> 30.99 ms** min (median 34.24 -> 32.24, ~-6%), and `for_of_dense`,
`array_for_each_js` and `destructure` flat. On the 6M-iteration probe: 1.021 ->
0.970 s min.

Verified: `cargo test --workspace` all pass; clippy `-D warnings` clean;
`--gc-stress` on the generator row and a yield/return/throw/`yield*` probe
(identical results stressed and not); test262 language 23726/23726, the
`generators` filter 556/556, `GeneratorPrototype` 109/109, `for-of` 779/779 and
the `Iterator` filter 780/780, all 100%.

## 2026-12-01: the execution context is 128 bytes, not 208

An `ExecutionContext` is pushed and popped on every call and moved four times per
generator/async resume (see `perf.md`'s `SLAG_GEN_NOPUSH` seam: skipping the
resume's push/pop alone was worth ~30 ns of a 173 ns `next()`). At the time it
was 208 bytes, and two thirds of that was cold state held by value:
`source: Option<JsString>` is 48 bytes because `JsString` inlines a small-string
buffer, and the Annex-B hoistable set is an inline `HashSet` (48) that almost no
activation ever writes.

`SourceInfo::full` is now an `Rc<JsString>` and `ExecutionContext::source` an
`Option<Rc<JsString>>`, so the per-call `parse_text().cloned()` is a refcount
bump rather than a 48-byte copy. The Annex-B set moved behind
`RefCell<Option<Box<HashSet>>>` with `annex_b_hoists`/`note_annex_b_hoist` on the
context; `Box` (not `Rc`) because a cloned context must not share the set. The
struct is 128 bytes, and `context::tests::the_execution_context_stays_small`
pins a bound so a new cold field has to be boxed.

Measured paired, same session, against the pre-shrink build: a 12k-iteration
`fib` probe **1.725 s vs 2.063 s jitless (-16%)**, a 20M-call method probe 0.483
vs 0.498 s (JIT, -3%) and flat jitless (its body is the property update, not the
call), generators 1.333 vs 1.444 s jitless and 0.909 vs 1.022 s with the previous
commit included. `direct_leaf` (the leaf lane pushes no context) is flat.

Verified: `cargo test --workspace` 56 binaries pass; clippy `-D warnings` clean;
`--gc-stress --gc-verify` on a closure/`toString`/Annex-B/`eval`/generator probe
and on the generator and `recursive_fib` rows; test262 language 23726/23726,
annexB 1086/1086, the `toString` filter 676/676 and the `eval` filter 69/69.

## 2026-12-01: the canonical empty map is direct-mapped

`canonical_empty_map` runs on every ordinary object creation, and it answered
with a linear scan of the per-heap `(prototype id, map)` list. A program with
many prototypes (every class in it) pays the whole list per object; the flat
profile of a creation-heavy probe put the whole function at ~40 cycles, of which
the scan is the only part that grows.

The list stays authoritative (the two prunes walk it) and a 64-slot direct table
sits in front: a multiplicative mix of the prototype id picks a 16-byte slot
(`u64` key + `Option<Handle<Map>>`; emptiness is `map: None`, since object ids
can be 0), and one comparison answers. A slot collision falls back to the list
and refills the slot; both prunes rebuild the table from the surviving list, so
a slot can never name a map the sweep dropped. The first cut used
`Option<(Option<u64>, Handle<Map>)>` slots, which are 32 bytes — a 2 KB table read
at a random index measured as a wash; the 16-byte slot keeps it to 1 KB.

Measured paired, same session: a probe creating 3M objects over 200 distinct
prototypes reads 0.330 vs 0.345 s median (JIT, -4.3%; min -4.5%) and 0.546 vs
0.569 s jitless (median -4.0%, min -5.3%). The monomorphic probe (`{}` plus
`Object.create(null)`) is flat with the JIT and 0.469 vs 0.491 s jitless (median
-4.5%), which is the expected shape: the fast path costs the same as a one-entry
scan and removes the growth.

Verified: `cargo test --workspace` 56 binaries (the new
`canonical_empty_map_direct_path_agrees_with_the_list` covers more prototypes
than slots and a second pass through the direct path); clippy `-D warnings`
clean; `--gc-stress --gc-verify` on a probe that churns 60k objects across 300
prototypes and then checks a fresh one's prototype, inherited property and own
keys; test262 language 23726/23726, built-ins 23821/23821, and the `Object/create`
(320) and `Object/defineProperty` (1131) filters.

## 2026-12-01: Object.entries builds its pairs with the array funnel

`Object.entries` made each `[key, value]` pair with a pre-sized array and two
`create_data_property_index` calls — the per-element define `slag-dense-arrays`
§9 prices at ~55 ns a slot, each paying its own write barrier, length mirror and
generation bump. A pair now comes from `array_from_values`, the one-extend
CreateArrayFromList funnel the other array-returning builtins use; nothing
observes a fresh pair between its creation and the fill, so the two are the same
array (the outer `array_of` already went through that funnel).

Same-session: a 10x `Object.entries` probe reads 0.222 vs 0.233 s min (-4.7%),
median flat; the `builtins/object_keys` row is flat (28.1 vs 29.5 ms min). The
honest reading is that the pair's *allocations* dominate, not the define: a
6-key call still boxes six key strings (`Handle::new(crux::lookup(id))`), six
pair arrays and the outer array, and `Object.keys` avoids the re-boxing only
because `Agent::enumerable_key_values` caches boxed key `Value`s per object
shape — a per-`AtomId` boxed-string cache is the follow-up that would let
`values`/`entries` skip their six boxes too.

Verified: `cargo test --workspace`; clippy `-D warnings` clean;
`--gc-stress --gc-verify` on a probe checking pair shape, element attributes and
the getter-hides-a-later-key case; test262 `Object/entries` 21/21,
`Object/values` 20/20, `Object/keys` 59/59.

## 2026-12-01: key materialization reuses the interned string's box

`Agent::atom_string_value` (an `AtomId` → boxed `Value::String`, direct-mapped,
64 cells) existed for `SetFunctionName` but the key-materialization paths never
used it: `Object.entries`/`getOwnPropertyNames`/`Reflect.ownKeys`, for-in's key
list and the JIT's computed-key helpers each boxed the same interned string again
(`Handle::new(crux::lookup(id))`), one GC allocation per key per call. All of
them now go through the cache; a string is immutable, so sharing the box is
indistinguishable from a fresh one (the enumerable-key cache already shares the
`Value`s it hands out).

Same-session, 200k-call probes: `Object.entries` median **0.235 → 0.217 s
(-7.7%)**, `Object.getOwnPropertyNames` 0.196 → 0.187 s (-4.6%), a for-in probe
flat (the JIT's per-object for-in cache already returns boxed keys, so the change
reaches the interpreter and the cache misses). `ir_diff.py` reports **0 of 83
rows** with different IR — the change is lowering-only — so the `opcost/object_keys`
row's +8% in the same pass is native layout, not this code (that row's loop
reaches none of the changed functions).

Verified: `cargo test --workspace` 56 binaries; clippy `-D warnings` clean;
`--gc-stress --gc-verify` on a probe covering keys/values/entries/
getOwnPropertyNames/Reflect.ownKeys, for-in and a computed key write; test262
`Object/getOwnPropertyNames` 45/45, `Reflect/ownKeys` 13/13, `Object/keys` 59/59,
`Object/entries` 21/21, `Object/values` 20/20, for-in 153/153 and language
23726/23726.

## 2026-12-01: the own-key listings build one array, not one define per key

`Object.getOwnPropertyNames`, `Object.getOwnPropertySymbols` and
`Reflect.ownKeys` pre-sized the result array and then wrote each element with
`create_data_property(&JsString::from_utf8(&index.to_string()), value)` — a
formatted index string *and* a per-element define (write barrier, length mirror,
generation bump) for every key. `Object.keys`'s exotic-receiver fallback boxed
the same way. They now collect the key values (already shared through
`atom_string_value`) into one `Vec` and hand it to `array_from_values`, which
`Object.keys` was already using; the GC-2 window that the per-element define was
avoiding is covered by a `StressSuppress`, so the `--gc-stress` audit still sees
nothing unrooted.

Same-session, 200k-call probes: `Object.getOwnPropertyNames` median **0.188 ->
0.098 s (-48%)**, `Reflect.ownKeys` **0.377 -> 0.285 s (-24%)**. The per-key
index-string allocation was most of what these builtins spent.

Verified: `cargo test --workspace` 56 binaries; clippy `-D warnings` clean;
`--gc-stress --gc-verify` on a probe covering names/symbols/ownKeys on a mixed
string+symbol object, `Object.keys`/`values`/`entries`, and a Proxy receiver for
the descriptor-re-reading fallback; test262 `Object/getOwnPropertyNames` 45/45,
`Object/getOwnPropertySymbols` 12/12, `Reflect/ownKeys` 13/13, `Object/keys`
59/59, `Object/entries` 21/21, `Object/values` 20/20, Proxy `ownKeys` 27/27,
`Object/*` 3411/3411 and language 23726/23726.

## 2026-12-01: the zoo Octane run, and why the JIT lost to the interpreter

This tree's Octane rows on one Windows host (node 24.12 / V8; same session,
one round, `javascript-zoo/bench/*.js` run directly because the zoo harness
needs POSIX `rusage`). Scores are Octane's own throughput metric, higher is
better.

| row | slag before | slag after | node |
|---|---|---|---|
| Richards | 697 | 744 | 60 243 |
| DeltaBlue | 584 | 618 | 166 664 |
| Crypto | 788 | 783 | 63 956 |
| RayTrace | 429 | 469 | 119 360 |
| EarleyBoyer | 435 | 445 | 123 004 |
| RegExp | 43 | 46 | 15 350 |
| Splay | 2 190 | 2 784 | 53 002 |
| NavierStokes | 7 686 | 7 834 | 65 083 |
| Mandreel | 604 | 644 | 61 539 |
| gbemu | 1 828 | 2 004 | 162 825 |
| Box2D | 655 | 839 | 194 648 |
| zlib | 1 046 (146 s) | 1 069 (143 s) | fails |
| typescript | timeout >180 s | **2 238 (62.5 s)** | 145 223 |

The table is one round of Octane's own scores per row; the defensible A/B
numbers are the interleaved ones below, because a single score moves several
percent between runs.

The flat-self-time sampler (`SLAG_SAMPLE`) named two different bottlenecks:

- `typescript` and `regexp` spent **~50-62% of the run inside Cranelift**
  (`Context::optimize`, the verifier, `libcall::signature`, settings, regalloc),
  not executing JavaScript. The old policy compiled **every loop body on its
  first consult**, so a program made of thousands of short-lived functions paid
  a compile each. `typescript`'s bounded two-compile probe recorded 624 compiles,
  ~22 ms each, plus 103 evictions of the 1024-entry cache.
- `zlib` spent **51% in `Vm::setup_frame`**: `leaf_frame` asked
  `tdz_store.get(index)` for every slot on every call. The JIT native code was
  only 18% of the run.

### The tier-up policy

`CompiledBody` now carries `jit_work` (executed-work estimate). Each consult
adds the body's step count; each interpreted loop back-edge adds one. A body
compiles once the work reaches `JIT_WORK_THRESHOLD` (default 16 384) **or** the
consult count reaches `JIT_COMPILE_THRESHOLD` (16). The one exception is a
script/module top-level body with a loop: it is entered once and has no second
consult in which to earn a compile, so it keeps the first-consult rule (one
compile per script). An eviction clears `jit_work` as well as `jit_calls`, so a
body that lost its slot re-earns it instead of recompiling on the next call.

The back-edge check is a **register-local `track_work`** read once per
activation in `run_inner_inner`, not a `Vm` field: the first cut stored the
flag and the limit on `Vm`, and `--jitless` regressed **6.5%** (some tight
loops 20-29%) from the per-iteration memory access plus the `Vm` layout change.
With the local, `--jitless` is back to 1.006x (noise) and `switch_dispatch`
went from 1.289x back to 1.029x. The `JIT_WORK`/`JIT_THRESHOLD` switches are
the A/B seam; the JIT crate's e2e tests use a thread-local eager seam so they
still exercise the compiled lanes after one call.

The single-call shape that remains is a loop body called once with all its work
inside the loop: work accumulated during that call cannot earn a compile for a
next call that never comes. `navier-stokes` is exactly this shape — with
work-only tier-up it fell from 7 808 to 184 (2.1 s -> 14.7 s) while the JIT
compiled 18 bodies, because the hot grid loops were called once each. Making
first-consult compiles unbounded again fixes it but brings back the `regexp`
storm (bounded probe: 0.68 -> 2.82 s). The policy is instead a **bounded
warm-up budget**: a non-script loop body's first consult may compile eagerly,
while the *actual* compile time spent stays under `SLAG_JIT_EAGER_MS` (default
100 ms) and the body is at most `SLAG_JIT_EAGER_STEPS` (512). Once the budget
is spent, tier-up is work-based again. Time, not step count, is the budget:
compile cost varies by two orders of magnitude with body size. Measured:
`navier-stokes` 23 bodies fit in the budget -> **2.07 s / 7 538** (control
2.09 s / 7 818); the bounded `regexp` pays ~0.1 s instead of ~2.1 s;
`typescript` is unchanged (18.4 s bounded, 62.5 s full).

### The frame fill

`leaf_frame` now bulk-fills (`[Value::Undefined; 8]` or a `vec!`) and only walks
`tdz_store` when the scope actually has a TDZ slot; params are one
`copy_from_slice`. The old per-slot `get(...).unwrap_or(false)` was the zlib
hotspot above.

### Measurements (same session, interleaved, min of 3)

| probe | before | after | |
|---|---|---|---|
| typescript, bounded 2 compiles | 22.82 s | **18.23 s** | -20% |
| typescript, full row | >180 s timeout | **62.5 s**, score 2 238 | completes |
| regexp, bounded 3 runs | 3.21-3.54 s | **0.71-0.79 s** | 4.5-5x |
| regexp, full row | 43.24 s | **37.9 s**, score 46 | execution-bound |
| zlib, bounded 2 runs | 28.43 s | 28.4-29.7 s | flat |
| zlib, full row | 146.2 s, score 1 046 | **143.0 s**, score 1 069 | ~2-5% |
| navier-stokes, full row | 2.09 s, score 7 686 | **2.07 s**, score 7 834 | restored by the eager budget |
| corpus, JIT total | 1 487-1 571 ms | 1 486-1 597 ms | 0.995-1.016x |
| corpus, `--jitless` total | 3 554-3 584 ms | 3 607-3 719 ms | 1.006-1.046x |

The `--jitless` total is the one number to read carefully. The first build with
the per-activation local read 1.006x; later builds read up to 1.046x, with
`switch_dispatch` moving 1.03-1.33x. A cached build identical to the final one
in `--jitless` (the eager-budget code is never reached in that mode) reads
1.038x against it on the same rows, so the movement is native layout, not a
per-iteration cost: the binary grew and the interpreter's hot functions moved.
Same-binary seams are the instrument for a claim about this path.

Release builds also skip Cranelift's verifier (`SLAG_JIT_VERIFY=1` forces it),
which was ~6% of codegen. A fast-compile ISA (`opt_level=none`) for large
bodies was measured and **not kept**: it bought ~3% on `typescript` and cost
~5% on `zlib`'s small hot bodies.

### The compile cap and the frame pool

The 1 024-step release cap was serving `zlib`'s hot emscripten bodies from the
interpreter: nine of them sit between 1.3k and 3k steps, just over it. Raising
`JIT_MAX_COMPILE_STEPS` to **4 096** compiles them, and the bounded row goes
28.5 s -> **14.7 s** (1.9x); the full row 146 s -> **65 s** (score 1 046 ->
2 333). 8 192 is worse than 4 096 — its 7.7k-step body also compiles and the
row reads 5.5% slower — so 3k is the knee. The price is `typescript`, whose
compiler bodies are large and cold: its full row moves 62.5 s -> ~68 s (+8%).
`SLAG_JIT_MAX_STEPS` prices a different cap without a rebuild.

A body-size-scaled work threshold was the obvious way to keep a large cold
body from compiling: `SLAG_JIT_WORK_PER_STEP` adds that many work units per
step. Measured at 16 and 32 it delayed zlib's 3k-step body enough to cost the
row 8-13% and recovered only ~3% on `typescript`, so the default is **0** and
the flat threshold stands.

`setup_frame` now reuses the pooled `Vm`'s previous `Frame::Heap` capacity
(`resize` plus the shared `fill_frame_slots`) instead of allocating a `Vec`
per call, and `INLINE_FRAME` is 16 (was 8) so the leaf lane covers the common
call shapes without a heap frame. The inline array is the enum's largest
variant, so every `Vm` carries all 16 slots even when its frame is a `Vec` —
about 128 B of `Vm` footprint, the documented cost of the raise. Reuse needs
the previous frame to have been a heap frame with capacity; a call that
alternates a >16-slot body with a small one falls back to `Inline` and
reallocates on the next large call. A spare `Vec` in its own `Vm` field would
make the reuse unconditional (future work).

### What is left

- Full `regexp` is now **execution-bound**: the row's score (46) is the regexp
  engine, not codegen. The engine's `search_checked`/`exec_checked` and
  `Flags::parse` are the next target.
- Full `typescript` is still 62.5 s against node's ~1 s. Its remaining split is
  compile (~624 bodies) plus interpreted compiler work (`setup_frame`, map
  lookups, property access). The cache still evicts ~103 times at 1024 entries.
- `zlib`'s next costs after the frame fix are typed-array `decode_element`/
  `encode_element_into` and `__udivti3` (128-bit division) in the element
  index math.
- A one-shot loop body over 512 steps, or one whose compile falls after the
  100 ms warm-up budget, still has no second consult in which to earn a
  work-based compile. Reaching those needs a static trip-count hint or an
  on-stack replacement entry at the loop header; the eager budget is the
  bounded approximation in this cut.

## 2026-12-02: the major level was latched off by one empty sweep

`note_collection` disabled majors for the rest of the script whenever a sweep
freed nothing. Octane `v8-v7` runs every benchmark in one file — one script —
so a single early major that found an 8.7k-box heap with nothing to free
turned the level off for the whole run: **1 major, 689 minors**, `live`
climbing past 3.1 M boxes and the completed run's peak RSS 4.4 GB. Standalone
`splay` peaked at 3.3 GB and `earley-boyer` at 1.7 GB. At the point the trace
last reported (a 1.5 GB kill), 3.1 M live boxes at 432 B each are ~1.34 GB of
that RSS — the bulk is promoted garbage the collector refused to look at, not
a Rust-side leak. The `bytes=`/`arena=` trace columns are what separate the
three cases: box payload bytes, committed-but-unreused arena, and RSS neither
explains (a Rust allocation outside the heap).

The latch is now a **bounded growth factor**: the old generation must exceed
`2x` the post-major live count normally, and `4x` after a sweep that freed
nothing. It still avoids a full mark per doubling on a growing live set, but
the heap can no longer exceed that multiple. Same-session interleaved:

| row | latch | factor 4 |
|---|---|---|
| v8-v7 score | 343 | **366** |
| v8-v7 peak RSS | 4 394 MiB | **2 444 MiB** |
| v8-v7 wall | 179 s | **149 s** |
| earley-boyer | 429 / 1 707 MiB | **498 / 123 MiB** |
| splay, standalone | 2 600 / latency 8 859 / 3 290 MiB / 3.8 s | 1 100 / latency 1 357 / 920 MiB / 2.8 s |

Standalone `splay` is the one loss. Its score samples a 1 s window, and the
three full-heap marks it now pays (270 ms each at 2.5 M boxes) land inside it,
where the latch deferred every one to the unsampled teardown; its wall time
and peak both improve. The factor is the whole policy — a boolean latch is an
unbounded heap for any long single-script run.

The **minor** level had the same latch and now has the same fix: a boolean
`MINOR_DISABLED` is replaced by `MINOR_GROWTH`, which doubles the cohort
multiple after a collection that reclaimed nothing (capped at 8) and resets on
one that reclaimed. The two safe-point pacing probes found it: one reported 2
minors over 100k allocations, and the other failed its count once the
safe-point budget became byte-based.

That budget is **128 KiB**. 512 KiB (the first byte-based value) halved the
minor count on the pacing probes; 128 KiB sits inside the range the old
1024-box budget covered — about 69 KiB for a small string box, 440 KiB for a
432-byte `JsObject` — so a small-object loop keeps its cadence while a large
box is caught after one or two allocations.

## Measuring

`.agents/skills/slag-perf-measurement` is the protocol and the trap list: same
session, interleaved, min-of-N; never compare across windows or across binaries
built from different trees; check binary freshness before trusting a number.

Instruments: `node tools/corpus/bench.js` (the cross-engine run that prints the
table above), `python tools/corpus/measure.py` (interleaved min-per-row totals),
`ab_lift.py`, `census_probe.py`, `refusal_probe.py` (now including the
`opt-lower bail` gate, which is a different refusal from `opt bail` and hid six
rows), `ir_diff.py` (which rows' IR two binaries actually differ on, so a
delta on any other row is known to be layout), `helper_rows.py` (the
`JIT_HELPER_STATS` histogram attributed per row, one row per process) and
`seam_ab.py` (a same-binary A/B of an env-gated pass, the only protocol that
resolves a row under ~5 ms); in the engine, `JIT_DUMP_IR`,
`JIT_DUMP_CLIF`, `JIT_HELPER_STATS`, and `--features step-stats`.
### Scoping the call-site inline cache

The question was whether to build a per-call-site `(receiver map, name) -> callee`
cache. Measured verdict: **most of it already exists, and the residual is too
small to pay for it.**

What is already in place: a per-callee `LeafCallRecord` keyed by body site with
the leaf and certified lanes (`crates/runtime/src/jit.rs`, `LEAF_CALL_RECORDS`),
a per-id builtin-handler verdict (`Agent::builtin_call_cells` via
`builtin_call_lookup`, `crates/runtime/src/agent.rs:3850`), per-site member
value cells with live id/generation, and an identity-keyed prototype-chain
probe for `GetMemberName` (`crates/jit/src/compiler.rs:1907`).

The `helper_rows.py` counts overstate the cost because a cached helper is a
few nanoseconds: on the corpus profile `runtime::jit` is 7.5% of samples, of
which `call_slow` is 2.0% and `get_member_name` 0.45%. So a cache that removed
*all* generic call traffic would move the corpus by ~2%, not the 2.19x.

The decoded census confirms the calls are already specialised where it matters:
the hot indices are direct builtin helpers (`MapGet` 130, `MapSet` 132,
`CharCodeAt` 127, `ArrayIndexOf` 129, `ArrayReverse` 137, `ArrayIncludes` 134),
and `CallSlow` remains only for builtins without a dedicated helper
(`Array.prototype.slice`, `JSON.stringify`, `valueOf`). Those want a
builtin-specific helper each, which is the existing pattern, not a new cache.

### What the 2.19x actually is

41% of samples are JIT native code, and the rows with the largest gaps show
**no helper traffic at all** in the census: `control/nested_loops` (7.5x),
`arrays/index_loop` (4.8x), `calls/recursive_fib` (6.8x), `objects/warm_store`
(9.5x). Their cost is the compiled body itself — which for the arithmetic rows
is the documented frame-slot loop-carried local (`load v0+16` … `fadd` …
`store v0+16`) — and the call ABI. So the next cut is codegen quality, not
capability:

- Keep loop-carried locals in registers across a back edge (the register tier's
  missing resume/promotion), priced on `arrays/index_loop` and
  `control/nested_loops` with `JIT_DUMP_CLIF` cycle counting — the excess is
  store-to-load forwarding around the arithmetic, as documented above.
- Gate it with `ir_diff.py` first (blast radius), then `ab_lift.py` against
  `SLAG_OPT=0` on rows over ~5 ms only, per the measurement skill.

`ENVIRONMENT.md` documents each switch.

## 2026-12-03: the cross-engine baseline, and what `setup_frame` is not

Baseline on the 83-row corpus, `python tools/corpus/measure.py --rounds 3`
(interleaved, min per row, one session):

| column | ms |
|---|---|
| slag jit | 1 548 |
| slag `--jitless` | 3 787 |
| node jit | 706 |
| slag / node | **2.19x** |
| jitless / jit | 2.45x |

The `javascript-zoo` harness is not the instrument for this host: it imports
`resource` (POSIX-only), its slag config forwards `--test262-object
--test262-agent` into bench runs, and accurate rusage needs a Linux Slag build
under WSL rather than Windows-exe interop. `tools/corpus/measure.py` runs the
same protocol (eval once, 2 warm calls, 3 timed, min) and the same 83 rows, so
it is the substitute until a Linux build exists.

### The flat sampler, and the trap in its names

`SLAG_SAMPLE=5000 target/release/slag.exe --corpus tools/corpus/workloads`,
then `python tools/profile.py <stderr> --group/--top`: 41.2% of samples are
outside the image (JIT native code), then `runtime::ir` 12.2%, `runtime::jit`
7.5%, `runtime::builtins` 6.4%, heap/GC ~7%, `crux::object` 4.2%. That is the
same verdict the GC arc reached from the other direction: **collection is
~5-7%, not the lever.**

A named row of `<runtime::ir::Vm>::setup_frame` in this profile is **not frame
setup** — it is the bytecode dispatch loop. The interpreter is one 41 KB
unwind range (`0x1406e3fa0..0x1406ee23a`) whose first public symbol is
`setup_frame`, and both `llvm-symbolizer` and the unwind+publics table name a
whole range after the symbol at its start. The tell is that a *call-free*
interpreted loop reports the same 95-99% label; `llvm-objdump` at the sampled
address shows the computed-goto dispatch (`leaq .../movslq .../addq/jmpq *%rax`).
So read that row as "the interpreter ran here", and expect the same shape for
any large unnamed function that follows a named one.

Corollary: a micro that is 98% `setup_frame` under `--jitless` is 98%
*interpreter dispatch*, which is exactly what `--jitless` should be. It says
nothing about `setup_frame`'s cost.

### Tier-up is not the lever

`SLAG_JIT_WORK=0 SLAG_JIT_THRESHOLD=1` (compile on first consult) on the same
binary, same session: 1 593 ms vs 1 627 ms control, about **2%**, and it is a
trade. `head-let` -12.3%, template `evaluation-order` -7.6%, `spread_assign`
-6.7%, `proto_read` -5.6%, `warm_store` -6.0%; but `recursive_fib` +8.2%,
`apply_call` +6.2%, `typed_array` +7.1%, `app/frame_render` +15.7%. Cold bodies
compiled eagerly pay for their compile; the hot ones were already compiling.

### Where the 2.19x actually sits

`python tools/corpus/helper_rows.py` (one row per process) attributes the
remaining calls: every method/builtin-call row pays `CallSlow` (18) +
`GetMemberName` (11) per call, i.e. a generic runtime helper for what V8 serves
from a call-site inline cache. `10` on every row is `GcSafepoint`, once per
interpreting back edge — expected.

The largest per-row gaps are *not* helper traffic. `control/nested_loops`
(7.5x), `arrays/index_loop` (4.8x), `calls/recursive_fib` (6.8x) and
`objects/warm_store` (9.5x) show no `CallSlow` in the census at all: they are
fully compiled, and their cost is the already-documented frame-slot loop-carried
locals (an `i`/`s` reload+store around the arithmetic) and call ABI, not
dispatch. That splits the next work into two structural projects — a call-site
inline cache, and registers for loop-carried locals — both multi-session, and
neither of them GC.

## 2026-12-05: ToInt32's modulo was a libm call in every bitwise op

The interpreter's per-iteration floor was re-examined with fused-loop probes
(all 2 dispatches/iteration, confirmed by the step census, so the cost is
inside `run_leaf_ops`, not dispatch):
empty loop 5.0 ns/iter, `s=(s+1)|0` 7.8, `s=i+1023` 9.9, but `s=i&1023`
**16.3** and `(s+i)|0` vs `(i&1023)|0` differed by ~10 ns/iter. A real `&`
was paying a conversion the `+` was not.

Cause: `crux::convert::to_int32`/`to_uint32` ran `trunc().rem_euclid(2^32)` on
every operand. `rem_euclid` is an `fmod` libm call, and a bitwise `BinImm` or
`BinReg` calls it twice. Two things hid the fix:

- the register lane's `BinImm`/`binary_inline` fast paths only cover
  `+ - * / % **`; bitwise fell through to the out-of-line `apply_binary` (the
  `BinImm` smi branch is dead — `Value::Number` is always a double, so nothing
  ever produces an smi, see `value.rs`'s `Number` comment);
- `to_int32`/`to_uint32` had no in-range fast path and were not `#[inline]`,
  so every masked index or `|0` paid one or two real calls that LLVM could not
  fold or hoist.

Fix (all semantically identical — ToInt32 of an in-range value is its
`trunc`, which `as i32`/`as u32` produce): an in-range fast path and
`#[inline]` in both conversions; `expr.rs`'s private duplicates now delegate
to `crux::convert` (one implementation for the step path and the register
lane); and `binary_inline` gained the six bitwise/shift arms so a `BinReg`
`&`/`|`/`<<` in a register body no longer calls `apply_binary`.

The measurement that is trustworthy here is the *relative* cost within one
binary, because cross-binary corpus A/B has a 10-17% noise floor from native
layout (new-vs-new control showed 17% on `strings/concat_loop`). Comparing
`q_and` (`s=i&1023`) against `q_addimm` (`s=i+1023`), both 3M iters, in each
binary: the delta fell from **18.4 ms to 6.5 ms** — the per-bitwise-op penalty
over `+` went from ~6.1 ns to ~2.2 ns. `arrays/index_loop` (masked
`a[i&199999]`) measured jitless 89.6 → 75.2 ms (~16%); the same row's JIT tier
is unchanged (12.6 ms both), since the JIT has its own int conversion. The
whole 83-row corpus returns identical values in both tiers against the
pre-change binary; crux 302/302 and runtime 1220/1220 pass.

A second, smaller win in the same arm: `LeafOp::BinImm` tried an `as_smi`
branch before the real path, but no value is ever an smi (`Value::Number` is
always a double; the three `Value::smi` callers are themselves behind
`as_smi`-gated branches, so they never fire), so the branch only cost a tag
check and a call setup before `reg_bin_imm` re-checked the tag. Replacing it
with one `as_number` that feeds `imm_binary_inline` directly (and deleting the
then-dead `smi_from_f64`) moved the immediate-op rows ~10% in the same binary:
`micro_counter` (`s=(s+1)|0`, two `BinImm`/iter) 26.7 -> 24.1 ms,
`micro_arith` 55.9 -> 50.6 ms, and `arrays/index_loop` 77.5 -> 69.0 ms
(jitless, min of 5). `p_addreg`, with only one `BinImm`, stayed flat — the
signature of a real per-`BinImm` saving rather than layout. Corpus values
identical in both tiers; runtime 1220/1220.

The same dead-smi block sat at the top of `binary_inline` (two `as_smi`
checks per `BinReg`/`BinConst`/context op, never taken). Removing it is a
smaller, mostly code-size cleanup: the same-binary delta was ~2-5% on the
`BinReg` rows (`s+i`, `s&m`) and inside the run-to-run spread, since those
checks were inline and predicted rather than a call setup like the `BinImm`
case. Kept for consistency and a slightly leaner hot inline.

## 2026-12-06: the zoo Octane baseline, the tier split, and the O(globals) cell scan

The `javascript-zoo` Octane rows (the eight V8 only, run directly on this
Windows host because the harness imports POSIX `rusage`), node 24.12, one round
per engine, release build from `main`. Octane's score is a throughput number
(higher is better), so a row's ratio is the speed gap:

| row | slag | node | gap |
|---|---:|---:|---:|
| Richards | 638 | 60 935 | 95x |
| DeltaBlue | 539 | 153 579 | 285x |
| Crypto | 679 | 61 130 | 90x |
| RayTrace | 350 | 117 510 | 336x |
| EarleyBoyer | 419 | 112 941 | 270x |
| RegExp | 37.2 | 15 365 | 413x |
| Splay (latency) | 3 227 | 68 029 | 21x |
| NavierStokes | 7 221 | 64 341 | 8.9x |

A single Octane score moves several percent between runs (EarleyBoyer read 419
here and 472-487 in the same session's later rounds), so the table is the shape,
not a precision number; the interleaved same-binary seam below is the measured
A/B.

The gap is not the corpus's 2.19x. Every row above the arithmetic ones is
call-, member- and object-heavy, and those are the paths the corpus does not
stress; `navier-stokes` (flat numeric arrays) is the only row near the corpus
ratio. So the Octane numbers are a *shape* signal, not a contradiction.

### Where the time goes

`cargo build --profile prof -p cli` (release codegen + line tables) and
`SLAG_SAMPLE=1000`, grouped by subsystem (`tools/profile.py --group`):

| row | JIT native | JIT helpers | interpreter | Cranelift | object | string/hash | heap/GC |
|---|---:|---:|---:|---:|---:|---:|---:|
| DeltaBlue | 34.9% | **24.3%** | 7.1% | ~10% | 3.8% | 2% | ~2% |
| RayTrace | 27.9% | 3.9% | 14.0% | ~7% | **15.1%** | 3.9% | 7.7% |
| EarleyBoyer | 13.4% | 8.1% | **14.6%** | ~6% | 9.0% | **~20%** | 7.7% |

(`runtime::function` is a further 6-8% on RayTrace/EarleyBoyer — arguments
objects and closure/constructor setup. The interpreter share is large because a
benchmark driven a handful of times never tiers up its one-shot bodies; the JIT
is only 1.09-1.17x faster than `--jitless` on RayTrace/EarleyBoyer.)

Function level, the largest single items were `certified_lane_inline` (15.5% of
DeltaBlue — the per-call frame build `perf-call-member.md` already prices at
~29% of richards), `Vm::resolve_global_cell` (7.3% of EarleyBoyer),
`Intrinsics::get` (~4%), `crux::string::{lookup,intern}` plus the `RandomState`
hashes (~8-10%), and `JsObject::ordinary_property_lookup` /
`get_own_property_key` (~6% of RayTrace).

### The optimizing tier is slower than the register tier on these rows

Same session, same binary, `SLAG_OPT=0` (per-step/register tier) against the
default (optimizing tier):

| row | default | `SLAG_OPT=0` | jitless |
|---|---:|---:|---:|
| Richards | 648 | **713** | 251 |
| DeltaBlue | 542 | **594** | 314 |
| RayTrace | 404 | **427** | 369 |
| EarleyBoyer | 465 | **481** | 396 |
| Splay | 3 319 | **3 462** | 3 491 |
| Crypto | 735 | 737 | 352 |
| RegExp | **41.7** | 39.3 | 41.2 |
| NavierStokes | **7 354** | 5 663 | 123 |

Forcing eager compiles (`SLAG_JIT_WORK=0 SLAG_JIT_THRESHOLD=1`) moved nothing, so
this is steady-state code quality, not compile time landing in the timed window.
The opt tier wins where the body is a numeric loop (NavierStokes) and loses on
straight-line call/member method bodies, where `opt_lower` expands each op into
its own tag-check block (the 990-block site 41 in `perf-call-member.md`). A
per-body shape gate captures that split; it landed below.

### Landed: the per-body tier gate (2026-12-06)

`compiler.rs::prefer_register_tier` sends a **loop-free body that both makes a
call and touches a member** to the per-step/register tier, and leaves every
other body on the optimizing tier. The member-op term is load-bearing: a pure
self-recursion body (`fib`) stays on opt, where its self-call lane is better
(the first cut gated on the call alone and cost `calls/recursive_fib` ~1.9% and
`calls/method_call` ~2%). Loop bodies stay on opt because the register tier
loses there (`SLAG_OPT=0` takes navier-stokes 7 354 → 5 663). `SLAG_TIER_GATE=0`
disables the gate for A/B.

Same-binary, interleaved, `SLAG_TIER_GATE=0` (lift everything) vs unset (gated):

| row | ungated | gated | delta |
|---|---:|---:|---:|
| Richards (4 rounds, median) | 631 | 697 | **+10.5%** |
| RayTrace (3 rounds, median) | 416 | 437 | **+5.0%** |
| Splay (3 rounds) | 3 522 | 3 600 | +2-3% |
| Crypto (3 rounds) | 714 | 725 | +1.5% |
| EarleyBoyer (2 rounds) | 512 | 519 | +1.4% |
| DeltaBlue, NavierStokes, RegExp | neutral | | ~0 |

The 83-row corpus total is neutral (gated 1 579 / 1 580 / 1 562 ms vs 1 574 /
1 584 / 1 577, one session; all values identical), and the sharpened gate
removed the `calls/*` regressions: `recursive_fib` +0.5%, `method_call` +0.2%,
`construct_churn` / `direct_leaf` 0.0% (7-9 round seam).

The corpus runners now carry a `SLAG_OPT=0` **register column** by default
(`tools/corpus/bench.js`, `measure.py`), so the fallback tier is timed and
value-checked on every run; `run_corpus` labels that mode `register`.

### Landed: the global-cell slot is an index lookup, not a scan

`Vm::resolve_global_cell` (the miss path of every global read's value cell) did
`global.properties.iter().position(...)` — O(number of top-level names) per
miss. `EarleyBoyer` has hundreds of globals, so its 14.6% interpreter share plus
the compiled `LoadIdent` misses paid a linear scan per uncached read (7.3% of the
run by itself). Above a 64-property crossover the slot now comes from
`JsObject::property_slot` (the lazily built name→position index), with the same
key/data-kind re-validation the scan performed; below it the short scan stays,
because `Crypto`'s ~30-name global measures ~2% *slower* on the index (a key
hash costs more than ~15 u32 compares). `SLAG_GLOBAL_INDEX=0` restores the scan
as a same-binary seam.

Interleaved, same binary, `SLAG_GLOBAL_INDEX=0` (scan) vs unset (index):

| row | scan | index | delta |
|---|---:|---:|---:|
| EarleyBoyer (3 rounds) | 485/480/479 | 508/514/507 | **+6%** |
| DeltaBlue (5 rounds, median) | 538 | 549 | +2% |
| Richards (5 rounds) | neutral | | ~0 |
| RayTrace (3 rounds) | neutral | | ~0 |
| Crypto (3 rounds, below crossover) | neutral | | ~0 |
| Splay (3 rounds) | neutral | | ~0 |

EarleyBoyer's word/grammar code is the one row with both a large global set and
a hot interpreted tail, which is why it moves most.

### What is left

- **The call frame build** (`certified_lane_inline`, 15.5% of DeltaBlue) and the
  compiled bodies' own probes. `perf-call-member.md` prices the removable piece
  at only ~5-8% and blocked it on the `ctx.body` ownership hazard; the larger
  lever is the opt-tier code shape above.
- **Object/property machinery** (~15% of RayTrace, ~9% of EarleyBoyer). The
  reads are already cell-served in the compiled tiers; the cost is the
  interpreter's share and the builtin-side `property_index`/`Map::find` scans,
  both `RandomState` hash maps over `PropertyKey`. Fx-hashing them is the cheap
  next experiment (the keys are internal atom ids / symbol pointers, not
  attacker-controlled), followed by an inline cache so a compiled read does not
  leave machine code.
- **String interning/hashing** (~20% of EarleyBoyer). `crux::string::lookup`
  linear-scans a ≤64-entry memo and the interner is a process-wide mutex; the
  memo wants the same direct-mapped shape as `intern`'s table.
- **RegExp** (413x, execution-bound in the regexp engine). It could not be
  sampled on this host (`SLAG_SAMPLE` did not finish the row), so its split is
  still the open item `perf.md` 2026-12-01 recorded.

The structural conclusion of this arc — the JIT is "interpreter minus dispatch"
because the optimizer has no feedback and leaves every dynamic op as a helper
call — and the staged redesign are in `.notes/jit-specialization.md`; the S0
baseline dashboard the redesign is judged against is `.notes/jit-baseline.md`.
The tier gate above is a stopgap around that, not a substitute for it.

## 2026-12-07: `property_index` is Fx-hashed, and the object shrinks 16 bytes

`JsObject::property_index` (the lazy name→position index, built once a
property vector crosses 16 entries) was the last hot `PropertyKey`-keyed map
on the default `RandomState`; `Map::transitions` had already moved to
`FxHasher` (Cut 66). Its keys are atom ids and symbol pointers, not
attacker-controlled, so Fx is as sound here as there.

The timing is **neutral within noise**: the 83-row corpus total read
1597.4 ms (5 rounds, this session) against 1601.4 ms for a build from before
the change, which is well inside the documented 15-25% cross-window drift and
was NOT a same-session interleaved A/B, so it is not a speedup claim.

The measured win is the layout: `RandomState`'s 16 bytes became `FxHasher`'s
8, so `size_of::<JsObject>()` dropped 432 → 416. It stays in the same 448-byte
arena class (16-byte `GcHeader`), which restores 16 bytes of headroom before
any further field moves every object up a class. The size pin in
`object::tests::the_internal_field_slot_costs_no_arena_bytes` was updated to
416 with that reasoning.

Corpus differential identical in jit / register / jitless, `cargo test
--workspace` green, clippy clean.

## 2026-12-07: the `lookup` memo as a direct-mapped table — measured neutral, reverted

`crux::string::lookup`'s per-thread memo is a linear scan over up to 64
entries, and the 2026-12-06 "what is left" list proposed giving it the same
direct-mapped shape as `intern`'s table. Implemented behind a same-binary
seam (`SLAG_LOOKUP_DIRECT=0` restores the scan) and A/B'd on the Octane rows
the notes attribute to string hashing, interleaved, best-of-8:

| row | direct | scan | delta |
|---|---:|---:|---:|
| EarleyBoyer | 519 | 511 | +1.6% |
| RayTrace | 422 | 427 | -1.2% |

A first 4-round pass read EarleyBoyer +6.5%, which did not reproduce; the
medians reverse between rows. Whole-corpus seam rows (`strings/*`,
`objects/*`) read -1% to +3%, all inside noise. Neutral, so reverted rather
than landed: the scan's few compares are not the cost the profile's
`string/hash` share is made of (that is `intern`'s process-wide mutex and the
`RandomState` hashes, and `lookup` hits are already cheap).

## 2026-12-07: `script_globals` is atom-keyed, not `String`-keyed

The EarleyBoyer profile (`--profile prof`, `SLAG_SAMPLE`) put ~5.6% of the run in SipHash of `String` keys plus 3.9% in `Intrinsics::get`. The only `String`-keyed set on a script's compile path is `CompiledBody::script_globals`, and `Compiler::binding` probed it per identifier with `globals.contains(&crux::lookup(name).to_string_lossy())` -- a `String` allocation and a SipHash for every identifier resolution, on names that are already interned `AtomId`s. The set is now `HashSet<AtomId>`, the same key type as its sibling `script_assigned`, so the probe is an integer compare. `analyze_script_scope` builds it as a clone of the `declared` atom set it already had.

A/B against a control binary from the same tree (interleaved, alternating order, best-of and median of 10 rounds, Octane scores): DeltaBlue +4.9% (median +4.9%), EarleyBoyer +1.5%, RayTrace ~0. Corpus values identical in jit / register / jitless; workspace tests green; clippy clean.

## 2026-12-07: the intrinsic registry is Fx-hashed

The same EarleyBoyer profile that named the `String`-keyed `script_globals` set also put 3.9% in `Intrinsics::get`, which hashes its `%…%` name through SipHash on every probe (the identity-chain dispatchers probe many names per call). The registry's `entries` and `derived` maps now use `FxHasher` (made `pub` in `crux::heap` for this): the names are the engine's own fixed spellings, not attacker-controlled, exactly the argument `Map::transitions` already made.

A/B against a control binary from the same tree (interleaved, alternating order, 14 rounds, Octane scores, best-of and median): RayTrace +2.9% / +3.2%, Richards and DeltaBlue neutral (within 1.5%), EarleyBoyer and Crypto neutral. The win is small and concentrated, so it is recorded as a cheap hasher swap rather than a lever. Corpus values identical in jit / register / jitless; workspace tests green; clippy clean.

## 2026-12-07: EarleyBoyer re-profile after the hasher swaps

After the `script_globals` atom keying and the intrinsic-registry Fx hasher, the same `SLAG_SAMPLE` profile of EarleyBoyer puts `Intrinsics::get` at 13.2% of samples, `runtime::function::is_constructor` at ~4.5%, `to_boolean` at 4.8%, `Vm::setup_frame` at 7.0%, and `array_spread` at 2.3%.

A `SLAG_INTRINSIC_COUNTS` census (per-name probe counts) attributes the `Intrinsics::get` share precisely: 16.7M probes each of `%Function%`, `%Function.prototype.toString%`, `.call%`, `.bind%`, `.apply%` and `@@hasInstance%` (all six with identical counts, so one path resolves them together), plus 333k each of `%Object.prototype%` and `%Array.prototype.values%`; every other name is noise (hundreds). The six-way group is the `Function` builtin dispatch (`builtins::function::dispatch_call` chains six identity probes per call) reached from `instanceof` (`get_method(constructor, "@@hasInstance")`) and from `f.apply`/`f.call`.

Two cuts this points at, not yet landed: a per-realm cache of the intrinsic lookup the dispatch chains probe (the registry is immutable after bootstrap, so a warm cell is exact), and avoiding the `@@hasInstance` chain probe in `instance_of` when the constructor's own `@@hasInstance` is absent.

## 2026-12-07: the Function prototype builtins dispatch in O(1)

The intrinsic census showed 16.7M probes each of `%Function%` and the five `%Function.prototype%` methods, because `builtins::function::dispatch_call` is a six-arm identity chain and `builtins::function::handler_for` did not exist -- so every `instanceof` (which runs `@@hasInstance`) and every `f.apply`/`f.call`/`f.bind` walked it. `handler_for` now registers `apply`/`call`/`bind`/`toString`/`@@hasInstance` as native handlers at `Intrinsics::define` time, so a warm call takes the O(1) `builtin_handler` path the other builtins already use. `%Function%` itself keeps the chain: the handler ABI passes `this`, not the callee, and the constructor reads the callee.

A/B against a same-tree control binary (interleaved, alternating order, 10 rounds, Octane scores): EarleyBoyer +13.6% best-of / +15.9% median, RayTrace +3.0% / +1.4%, DeltaBlue neutral. EarleyBoyer is the row whose unifier does `instanceof` in its inner loop, which is why it moves most. Corpus values identical in jit and jitless; `cargo test -p runtime` green; clippy clean.

## 2026-12-11: the Octane bottleneck survey (javascript-zoo, 15 rows)

The full Octane suite through `harness/bench.py` (slag.exe vs node 22.23.1, two
reps, `-t 600`, WSL), a tier split of every row (default opt tier vs `SLAG_OPT=0`
register tier vs `--jitless`, two rounds, rotated order), and sampling profiles
(`SLAG_SAMPLE` + `tools/profile.py` + the five census seams) of every row. Best
of rounds; the geomean node/jit gap over the 14 scored rows is **64.5x**. The
 slag column is the harness bench, the tier columns the tier split (separate
runs, same binary).

| Row | node | slag jit | gap | register | jitless | jit/reg | verdict |
|---|---|---|---|---|---|---|---|
| richards | 20916 | 249 | 84x | 275 | 90 | 1.03 | opt flat; register 3.1x jitless |
| deltablue | 47651 | 180 | 265x | 304 | 143 | 0.95 | opt flat |
| crypto | 31458 | 1443 | 22x | 1496 | 351 | 1.00 | opt flat |
| raytrace | 83101 | 342 | 243x | 246 | 260 | 1.09 | opt flat; jitless ties |
| earley-boyer | 40570 | 254 | 160x | 369 | 294 | 0.99 | opt flat |
| regexp | 5941 | 27 | 218x | 28 | 27 | 0.99 | opt flat; jitless ties |
| splay | 9125 | 790 | 12x | 912 | 465 | 0.69 | **opt hurts** |
| navier-stokes | 40917 | 4082 | 10x | 4471 | 461 | 1.32 | opt helps (best row) |
| pdfjs | 36450 | TypeError | — | 538 | 649 | — | **opt-tier TypeError** |
| mandreel | 31633 | 400 | 79x | 470 | 262 | 0.85 | **opt hurts** |
| gbemu | 44601 | 840 | 53x | 1441 | 1661 | 0.61 | **opt hurts; jitless 2x** |
| code-load | 28108 | 1016 | 28x | 1009 | 1044 | 1.02 | opt flat |
| box2d | 72256 | 380 | 190x | 521 | 796 | 0.66 | **opt hurts; jitless 2.1x** |
| zlib | 115245 | 1974 | 58x | 2138 | 500 | 0.78 | **opt hurts** |
| typescript | 90494 | 2580 | 35x | 3440 | 3366 | 0.82 | **opt hurts** |

The optimizing tier beats the register tier on exactly one row (navier, 1.32x),
ties on seven, and loses on six (gbemu 0.61, box2d 0.66, splay 0.69, zlib 0.78,
typescript 0.82, mandreel 0.85) plus pdfjs, where jit mode dies with
`TypeError: Cannot read properties of null` and scores nothing (tier split:
rc=0, no score line, both rounds). "Even pure interpreters outperform Slag" is
literal on gbemu and box2d: their jitless rows score 2x and 2.1x the full JIT.

### Where the compile time goes

The opt tier's compile cost is not amortized on the rows that compile the most
bodies. **gbemu**: 297 bodies compiled, 26 evicted, 5 deopted — the cache
churns — and the profile puts regalloc2 at 26.2% with egraph+machinst+isa+ir
another ~10%: ~36% of the run is compilation while JIT code is 15.7%.
**mandreel**: 147 compiled; regalloc2 16.3% (Env::run 6.3, bundle alloc 4.0,
init 2.6), total Cranelift ~24% of the run, JIT winning only 1.5x. **zlib**:
58.3% JIT code, 17.0% interpreter (`runtime::ir`), 6.8% `jit::opt`. **deltablue**:
regalloc2 ~10%, the same family. regalloc2 is the biggest compiler component on
every compile-heavy row; the tier gate compiles bodies whose lifetime does not
pay for ~0.4-1 ms of Cranelift.

### Where the runtime time goes (census)

| Row | compiled | ev/deopt | member reads | store_slot | lane calls | frame_build |
|---|---|---|---|---|---|---|
| raytrace | 53 | 0/0 | 2.22M (35.5% own_unrec, 16.0% proto) | 92.6K | 4.28M | 7.30% |
| regexp | 33 | 0/0 | 935K (**97.9% proto**) | 1.35M | 1.48M | 0.49% |
| splay | 30 | 1/0 | 256K | **1.67M** | 345K | 1.67% |
| navier | 22 | 0/0 | 24 | 0 | 4.7K | 0.06% |
| mandreel | 147 | 0/0 | 292 | 0 | 2.43M | 2.54% |
| gbemu | 297 | 26/5 | 824K (39.2% own_unrec) | **4.87M** | 549K | 0.99% |
| zlib | 37 | 0/0 | 113 | 10 | **4.41M** | 1.53% |
| code-load | 89 | 0/2 | 1.5K | 0 | 931 | 0.00% |

- **regexp** (218x, JIT flat): 97.9% of member reads walk the prototype chain
  (915K proto reads) plus 1.35M `store_slot` — the regex glue pays a proto walk
  and a store per match. The JIT compiles 33 bodies with zero deopts; the code
  is fine, the member path under it is the cost.
- **gbemu/box2d/splay** (the opt-hurts family): store-dominated — 4.87M / 1.67M
  `store_slot` calls against a fraction of the reads. The store path is the hot
  path and the opt tier's compile+evict+deopt churn sits on top of it.
- **raytrace** (243x, JIT flat): 4.28M lane calls (frame_build 7.3% of exec) and
  2.22M member reads of which 35.5% are `read_own_unrecorded` — own reads that
  never fill the side-table record, so they feed no JIT feedback.
- **zlib** (58x): 4.41M lane calls — the typed-array element path rides the
  lane; one GC collection in 106 s (buffers pre-allocated).
- **navier** (10x, the best row): 84.8% of samples in JIT code — the
  `outside <unknown> 0x0` bucket, because `module_of` collapses every
  non-module address to `<unknown>` rva 0, so that bucket IS the JIT code —
  22 bodies, near-zero member traffic. The row the tier system was built for.

GC is secondary on these rows: minor pauses 0.3-6.4 ms (3-10x V8's per pause,
but small live sets and few collections — raytrace ~25 collections is ~0.8% of
the run); the heap/object/map subsystems are 2-3% each in the profiles.

### The sampler hangs (root-caused)

Six of fifteen rows hung under the profiling driver (earley, splay, pdfjs,
box2d, typescript, code-load) at a 900 s timeout with the child alive at 0 CPU.
code-load was caught live and cured:

- `NtResumeThread` returns the previous suspend count, and each frozen child had
  **exactly one thread at count 1** — a suspended engine thread whose
  `ResumeThread` never ran. Specimens: code-load 16628, and a harness-era ghost
  22572 with no sampler at all showing the same signature.
- The watchdog loop (`sampler.rs`) is linear — `SuspendThread → GetThreadContext
  → ResumeThread` — so the only blocking call between suspend and resume is
  `GetThreadContext`: the watchdog is stuck there with the engine thread
  suspended. No panic message; the watchdog is alive, blocked.
- code-load's histogram holds 2039 samples ≈ 1.02 s of sampling at the 500 µs
  interval — the watchdog stopped sampling exactly when the freeze started.
  Resuming the thread (`scratch/prof-1211/ghost_forensics.py`, an
  `NtResumeThread`-per-thread probe) let code-load finish 4 s later
  (rc=0, 718.6 s wall).
- The hang rows are the compile-storm rows: pdfjs and box2d held 450 MB / 86 MB
  of *non-GC* memory (code pages) before their first collection — the
  deopt/rebuild/evict storm, consistent with the pdfjs TypeError.

Mitigation in the driver: 900 s timeout, file stdout, and the probe. The real
fix is cooperative self-sampling (the engine records its own RIP) or a watchdog
that cannot block between suspend and resume.

### Ranked bottlenecks

1. **The opt tier's price/benefit model** — flat-or-worse on 13/15 rows; the
   tier gate compiles short-lived bodies (gbemu 297, mandreel 147) whose compile
   is not amortized; regalloc2 is 10-26% of the run on compile-heavy rows.
   Direction: body-lifetime-aware gating, cache sizing (gbemu's 26 evictions),
   regalloc cost.
2. **The store/member path** — `store_slot` is the hot path on gbemu/splay
   (4.87M/1.67M), proto-chain reads on regexp (97.9%), lane frame_build 7.3% on
   raytrace, `read_own_unrecorded` 35.5% on raytrace feeding no feedback.
3. **The opt tier's correctness on pdfjs** — `TypeError: Cannot read properties
   of null` (the [[Set]] re-define row); jit mode scores nothing.
4. **The baseline per-op cost** — the register tier beats jitless 2-10x on the
   good rows, but the whole engine is 10-265x node per row; `runtime::ir` is
   17-21% of the mixed rows (zlib, gbemu).
5. **GC pause size** — 0.3-6.4 ms minors, 3-10x V8 per pause (secondary here;
   small live sets).

Data: `scratch/prof-1211/` (profiles, census, summary.json, gap_table.py,
gap-table.txt), `scratch/prof-census/` (raytrace/regexp with all seams),
`javascript-zoo/tier-split.json`, `javascript-zoo/{slag,node}.bench`.

The plan of record for these rows is `.notes/octane-perf-plan.md` (2026-12-11):
the compile/benefit model, the member paths, the two correctness hangs, and the
sampler — ordered in five phases against the corpus as the regression gate.
