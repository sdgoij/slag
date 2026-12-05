# Call and member helpers: why richards is 57x Node, and the staged fix

Measured 2026-12-05 on the current `main`. This note is the design record for the
two structural levers the perf arc has left after the GC redesign and the
interpreter arithmetic work (`perf.md`, 2026-12-05). It is deliberately a plan:
each stage is a multi-session change with its own gate, not a one-shot patch.

## The measurement that frames it

`target/ab-rows/richards/workload.js` is Octane richards truncated after
`runRichards` and driven 200x (`for (n=0;n<200;n++) runRichards();`), `COUNT`
left at 1000. Same machine, same session:

| tier | ms | vs Node |
|---|---|---|
| Node v24 | 17.8 | 1x |
| Slag optimizing JIT | ~1006 | **57x** |
| Slag `--jitless` | ~2564 | 144x |

The JIT is only 2.5x faster than the interpreter here — so the cost is shared
runtime machinery, not codegen. `JIT_HELPER_STATS=1` on the JIT run, over the
200 iterations:

| helper | index | count |
|---|---|---|
| `CertifiedCall` | 22 | 49,934,884 |
| `GetMemberName` | 11 | 15,780,540 |
| `SetMemberSlot` | 37 | 12,563,866 |
| `SetMemberName` | 14 | 5,203,068 |
| `CallSlow` | 18 | 3,906,107 |
| `LeafCallFill` | 20 | 2,811,180 |
| `LeafCallProbe` | 19 | 223 |

`~12.7 ns` per helper op (1006 ms / (250k calls + 142k member ops per run)). The
`LeafCallProbe` count near zero and `CertifiedCall` at 50M is the whole story on
the call side: the leaf-inline lane is essentially never taken, and every call
round-trips a Rust helper.

## Why calls take the helper (the call lane)

`Op::Call` lowers to `emit_leaf_call` (`crates/jit/src/opt_lower.rs:1582`,
`~5860-6090`). Its block structure, in order, is: cached-record hit →
`entry_zero`? → `cert`; else `live` → env? `env_lane` : `fast` → aliased? inline
direct call : `not_aliased` → `fill_ok`? `LeafCallFill` → direct call : `cert`;
`cert` → `certified.entry != 0`? → `CertifiedCall` helper : `slow` →`CallSlow`.

richards' hot callees are `Scheduler`/`TaskControlBlock` methods that call each
other, so `steps_are_leaf` disqualifies every one of them (`crates/runtime/src/ir.rs`
`~26470`), `leaf_inline.entry` is recorded 0, and the site branches straight to
`cert`. `certified.entry` is nonzero, so it runs `CertifiedCall`.

`certified_call` (`crates/runtime/src/jit.rs:3074`) → `certified_lane_inline`
(`:2646`), which per call: resolves `ecma_function(function.id())`, runs the
eligibility gates, `save_scratch`, swaps the env/`body_context`/`current_function`
fields, `vm.stack.resize(buf_base + buf_len)` + `reserve`, fills `frame_len`
slots in a Rust loop, then calls the callee's compiled `entry`. That per-call
Rust frame build behind a helper call is the ~12.7 ns; Node does the equivalent
in machine code.

**Stage C1 (call): a direct certified-callee machine-call lane.** The helper
already has everything static per body site (`entry`, `stack_usage`,
`frame_size`, `this_slot`, `arity`, `strict`) in `CertifiedInlineInfo`. The
work is to move the frame build the helper does into emitted CLIF behind the
same record-identity/generation gates the machine probe already checks, so a
monomorphic non-leaf call becomes an inline frame fill + `call entry` with the
helper only on a cold/mismatched record. This is the existing C1a/C1b/C1c
prior art (`.notes/archive/perf/call-frame-plan.md`,
`.notes/archive/perf/jit-quality-plan.md`, `optimizing-tier-impl.md`) carried to
the non-leaf case. Gate: richards JIT, same-session A/B, and the `calls/*`
corpus rows must not regress; `--gc-stress` on the call rows (the frame carve
touches GC-visible `vm.stack`).

Open question to settle first: the lane swaps `lexical_env`/`body_context` to
the callee's environment. For a body-site-keyed record shared across closures,
that environment is per-closure; the machine lane must load it from the live
callee (the probe already can, `callee_environment`) rather than the record.

## Why member ops take the helper (the member lane)

Reads: `Op::MemberLoad` → `emit_member_read_chained` (`compiler.rs:1547`) →
`emit_member_cell_probe` (`compiler.rs:1586`, `~1739-1904`) → value cell →
map/shape cell (inline field) → chain cell → `GetMemberName`. Stores:
`Op::MemberStore` → `emit_member_store` (`opt_lower.rs:4210`) → shape store
probe → inline deferred update : `SetMemberSlot` (shape hit, not eligible) :
`SetMemberName` (shape miss).

The machinery is already deep and has been tuned: `MEMBER_CELLS` is documented
as the knee (256 measured -7.9% on construct_churn, 1024 "moved nothing
further", `ir.rs:3468`), so the 15.8M read misses are **not** value-cell
capacity: they are first reads of freshly constructed objects (each `Packet` is
new, the per-object value cell is empty) and the map/shape cell either not
covering the shape (dictionary mode / vector storage) or the receiver falling
off to the chain. A capacity bump is ruled out; do not re-try it.

**Stage M1 (member): instrument the miss causes before changing anything.** The
next session should add a census at the `emit_member_cell_probe` bail points
(no map / map cell not recorded / recorded but hole / chain / non-plain
receiver), and at `emit_member_store`'s `fast` vs `slow` split, run over
richards. Without that split we are guessing between "the shape cell is not
being populated for these fields" (a store-path bug: check that constructor
`this.x = ...` goes through a path that records `member_map_cells`) and
"the objects are in dictionary mode". The store path that populates the read
shape cell is `ir.rs:~8077`; confirm the richards constructors reach it.

**Stage M2 (member): if the split says "shape cell not recorded for
constructor stores", fix the store path so a `new Packet(...)` + `this.kind =`
sequence warms `member_map_cells`. If it says "dictionary mode", the fix is
shape/transition work on `JsObject`, a larger change.** Either way the target
is: a fresh instance of a known shape should read its own fields with no helper
(the shape cell serves every instance), which is already the design intent
(`compiler.rs:1762-1777`).

## Order

1. M1 first (instrumentation only, no behaviour change). It is cheap and it
   decides whether the member lever is a bounded store-path fix or a shape
   redesign.
2. C1 is the bigger, independent lever and the larger share (54%); start it in
   parallel once the environment-sourcing question above is answered.
3. Do not start either without the interleaved same-session A/B protocol
   (`slag-perf-measurement`): richards rows move as a whole, so a 10-17%
   cross-binary layout swing is the noise floor.

## Gates

- richards JIT and `--jitless`, same-session A/B, per-tier, min-of-5.
- The `calls/*` and `objects/*` corpus rows must not regress; return values
  identical in both tiers (the `--corpus` `$5` column).
- `cargo test --workspace` (jit 3324, runtime 1220+, crux 302), clippy clean.
- `--gc-stress` on the call and member rows (the call lane carves `vm.stack` and
  the store lane writes GC-visible fields).
- test262 `language`/`built-ins` samples unchanged (408/408, 507/507).
