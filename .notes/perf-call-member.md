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

Reads: `Op::MemberLoad` → `emit_member_chain_read` (`compiler.rs:1547`, opt
mirror `opt_lower.rs:5023`) → value cell → map/shape cell (inline field) →
**prototype chain cell** (`emit_chain_cell_probe`, `compiler.rs:1920`) →
`GetMemberName`. Stores: `Op::MemberStore` → `emit_member_store`
(`opt_lower.rs:4210`) → shape store probe → inline deferred update :
`SetMemberSlot` : `SetMemberName`.

`MEMBER_CELLS` is documented as the knee (256 measured -7.9% on construct_churn,
1024 "moved nothing further", `ir.rs:3468`), so the read misses are not
value-cell capacity.

### M1 result (instrumented 2026-12-05, `SLAG_MEMBER_STATS`)

A runtime-side census in the member helper wrappers (`crates/runtime/src/jit.rs`,
`member_stats`), classifying each miss by the same state the compiled probes
test. richards, 200 iterations, 15.78M read misses:

| bucket | count | share |
|---|---|---|
| read_proto | 14,808,100 | 93.84% |
| read_own_unrecorded | 972,440 | 6.16% |
| read_dict / read_hole / read_own_present / read_non_plain | 0 | 0% |

So the member-read cost is **prototype reads**, full stop: dictionary mode and
holes are zero, and own-property recording is minor. The proto misses split:

| proto sub-bucket | count | share of proto |
|---|---|---|
| proto_noident_vector | 12,865,305 | 81.5% |
| proto_noident_deferred | 1,484,065 | 9.4% |
| proto_ident_other | 458,730 | 2.9% |
| proto_gen_stale | 0 | 0% |

`proto_noident_vector` = no identity chain cell for `(receiver id, name)` AND
the receiver has a materialized property vector (`props_deferred == false`). The
generation guard is **not** the cause (`proto_gen_stale` is 0: the identity cell
is usually absent, not stale). The dominant case is the map-keyed chain arm
(`compiler.rs:2093-2120`) refusing a vector receiver: its `own_free` gate only
admits `props_deferred` or a short dense array, so a `TaskControlBlock` with a
property vector never takes the shared `(map id, name)` chain cell even when it
was recorded.

Stores: 0 dictionary; 12.56M shape hits (`SetMemberSlot` — the shape cell hit
but the inline deferred update declined) and 5.20M `SetMemberName` shape misses
(map present, cell not recorded). Store cost is secondary to the read finding.

### M1 follow-up: the chain-cell guard fix is a measured negative (2026-12-05)

The obvious fix — record the receiver's `named_version` in `MemberChainCell`
(appended, so offsets stay stable), OR it into the identity guard with the
generation in both compiled probes, and drop the `named_version == 0` gate so
the map-arm warm (`ir.rs:~7085`) records an identity cell for a vector
receiver — was implemented and measured. It cut the member-read helper calls
hard: `GetMemberName` 15.78M -> 4.55M (-71%), `read_proto` 14.8M -> 3.66M,
`proto_noident_vector` 12.87M -> 1.40M. **And richards did not get faster.**
Same-session interleaved A/B (min of 5), baseline = this commit's binary:

| tier | baseline | chain-fix | delta |
|---|---|---|---|
| JIT | 1034 ms | 1048 ms | +1.4% (noise) |
| jitless | 2658 ms | 2701 ms | +1.6% (noise) |

The change was reverted (a neutral result that adds a 64-byte field, a bigger
256-entry table, and an unconditional warm store is not worth it).

**What it proves:** `GetMemberName`'s miss path was already cheap — the wrapper
calls `get_member_name`, which tries `member_chain_get` FIRST and its map-keyed
arm *hits* (`ir.rs:7037`, a per-hit `has_own_property_atom` scan, not a full
prototype walk), so the "miss" was ~3-4 ns of scan, not a 12 ns [[Get]]. The
~12.7 ns/helper figure that framed this note was dominated by `CertifiedCall`,
not the member helpers. Eliminating 71% of the member-read helper calls moved
nothing, which means **the member lane is not a lever**; the only real lever on
richards is the 54% call share.

### Consequence for the plan

Do not re-try the chain-cell guard / warm work (recorded here so it is not
re-derived). The member helpers are cheap enough that no bounded change to them
will move richards; a member change would only pay off if it removed the
per-hit `has_own_property_atom` scan in the remaining hits, which is itself a
small slice. Focus entirely on C1.

## Order

1. **C1 (direct certified-callee machine-call lane) is the only richards lever.**
   The 49.9M `CertifiedCall` round-trips are the cost: each one does
   `ecma_function(id)`, `save_scratch`, an env swap, `vm.stack.resize`, a
   `frame_len` fill loop in Rust, then the callee's `call entry`. Move that frame
   build into emitted CLIF behind the record-identity gates the machine probe
   already checks. Settle the environment-sourcing question first: the record is
   body-site-keyed but `lexical_env`/`body_context` are per-closure, so the lane
   must load the environment from the live callee (`callee_environment`), not the
   cached record.
2. Do not start without the interleaved same-session A/B protocol
   (`slag-perf-measurement`): richards rows move as a whole, so a 10-17%
   cross-binary layout swing is the noise floor.

### C1 first step: the per-call `ecma_function` lookup (analysis 2026-12-05)

`certified_lane_inline` (`crates/runtime/src/jit.rs:2646`) calls
`agent.ecma_function(function.id())` on every one of the 49.9M calls to obtain
`(body, environment, strict, realm)` (`:2681`). That lookup is a `RefCell`
borrow of `agent.roots.ecma_functions` plus a two-level slab index
(`FunctionTable`: `chunks[id >> 8]`, `Function::ENVIRONMENT_OFFSET`…), and it
clones the body `Rc`. `CertifiedInlineInfo` already caches the other body-static
facts (`entry`, `stack_usage`, `frame_size`, `arity`, `this_slot`, `strict`,
`tdz_mask`, `fill_ok`, `globals_unshadowed`, `has_call_apply/intrinsic`,
`self_ok`, `callee_id`, `body_site`), so what the lookup is still needed for is
narrow:

- **environment** — per-closure; load from the live callee instead
  (`Function::ENVIRONMENT_OFFSET`, the same load `crates/jit/src/cells.rs::
  callee_environment` emits for the env lane; §26 of the `slag-jit` skill).
- **strict** — already cached (`cached.strict`); the tuple re-reads it.
- **realm / `global_object`** — body-static, but a `Handle`: caching it in the
  record is a GC-rooting decision (the record is not traced). Same-realm calls
  could use the caller's global, but the callee compiled under its own realm's
  `globals_unshadowed`, so a cross-realm call must use the callee's.
- **body** — needed for `handlers.is_empty()` (control isolation), `scope.
  arguments_slot` (arguments), `is_generator`/`is_async`, `is_class_constructor`;
  all body-static and cachable as flags, but `body_site` identity is already
  cached and re-checked.

So the step is: cache `has_handlers`/`has_arguments`/`is_generator`/`is_async`/
`is_class_constructor` as flags in `CertifiedInlineInfo`, load the environment
from the callee box, and source `global_object` without a per-call realm borrow
(cache its bits with a documented rooting argument, or keep the ecma borrow for
cross-realm only and take the caller's global otherwise). This removes the
lookup but touches (a) the `CertifiedInlineInfo` ABI mirror in the two codegen
probes, (b) GC rooting if `global_object` is cached, and (c) the §21 lane trap
list (scratch save/reset, `nested_frame`, control-state, arguments cross-realm
refusal). None of that is a one-shot patch; it is the C1 first stage and must
land with `cargo test --workspace` plus the `installed_jit_*` behavioral suite
and the §21 regression nets (`Iterator/zipKeyed`, `splay`, `head-let`).

### The load-bearing reason the lookup cannot be dropped cheaply: `ctx.body`

Reading the whole lane (2026-12-05) found the hard constraint. The lookup is not
only for `environment`/`realm` — it is what yields the live `Rc<CompiledBody>`
that the nested `JitCallContext` installs as `body: Rc::as_ptr(&body)`
(`jit.rs:3144`), and dozens of runtime helpers dereference it as
`unsafe { &*ctx.body }` (`:2706`, `:4624`, `:5154`, `:5502`, `:5525`, `:5551`,
`:5583`, …). The callee's `Value` is passed to the lane as a bare `u64` and is
**not** a GC root across the call, so the only thing keeping that `CompiledBody`
alive while the callee runs (and allocates, which can collect) is the cloned
`Rc`. Dropping the lookup therefore requires the record itself to own the body —
i.e. `LeafCallRecord` goes from `Copy` (it is today, `LeafCallRecord::empty()` is
`const`, the table is cleared with `.fill(empty())`) to a `Drop` type holding an
`Option<Rc<CompiledBody>>`, with a non-trivial clear/evict path — or the callee
must be rooted (pushed into a scanned `vm.stack` slot) so its `data.ir` `Rc`
stays alive and the record can cache a bare pointer validated by `body_site`.
Both are structural changes under the §21 trap list, not a field addition.

So the honest C1 first stage is the ownership/rooting change above, and it wants
a working steady-state profiler to justify it (see the measurement below). It
was not attempted as a blind patch: the failure mode of getting it wrong is a
use-after-free of `ctx.body` inside a callee that allocates, which the debug
suite can miss and which is worse than the status quo.

### C1 measured: the frame build is ~29% of richards execution

The Windows watchdog sampler is unusable for this (5 richards iterations profile
fine at ~26 ms but are dominated by Cranelift compile; 200 iterations with
`SLAG_SAMPLE` set never finish). So `certified_lane_inline` carries a gated,
sampled `rdtsc` timer instead (`SLAG_LANE_STATS`, `lane_stats` in
`crates/runtime/src/jit.rs`): it times one call in 1024 from the function entry
to just before `entry(...)` (the ecma-function lookup + eligibility + this bind
+ `save_scratch` + `vm.stack` resize + the frame-fill loop + the nested-context
construction) and records the whole-execution window in the same TSC base, so
the share is `sum(frame-build ticks) / elapsed ticks` and is independent of how
many warmup/timed passes the harness runs. richards, stable over three runs:

| metric | value |
|---|---|
| calls | 53.86M |
| frame build per call | ~183-188 TSC ticks |
| whole call incl. nested (not a denominator) | ~3270 ticks |
| **frame build / execution** | **29.2-29.4%** |

That is the number the earlier pessimistic read got wrong (it divided by the
whole-call average, which includes the callee's nested calls and so is not a
denominator). **The certified-lane frame build is ~29% of richards execution** —
so C1 is the right lever.

### Per-phase breakdown (2026-12-05)

The timer also laps six phases (each lap is one `rdtsc`, so the per-call total
rises from ~185 to ~310 ticks with the instrument on; subtract ~20-25 ticks per
phase for the clock read to read the net cost). richards, stable over three
runs, raw ticks per call:

| phase | what it covers | ticks |
|---|---|---|
| **resize** | `vm.stack.resize(buf_base + buf_len, Undefined)` + `reserve` | **~62-66** |
| ctx build | the ~40-field nested `JitCallContext` construction | ~56-61 |
| lookup | `ecma_function` + eligibility + scope + cached descriptor | ~50-54 |
| scratch | `save_scratch` + the env/body/function swap | ~39 |
| fill | the `frame_len` frame-fill loop + the `this` slot write | ~34 |
| this | `OrdinaryCallBindThis` | ~33 |

No single phase dominates; the cost is spread. The two largest are **`resize`**
and the **nested-context construction**, both ~30-35 net ticks.

**`resize` is not optimizable — the `Undefined` fill is GC-mandatory.** `impl
Trace for Vm` (`ir.rs:5106`) calls `self.stack.trace(visit)` unconditionally, so
every slot in `vm.stack[..len]` is scanned by the collector. `resize(buf_base +
buf_len, Undefined)` exposes `buf_len = frame_len + stack_usage +
JIT_STACK_SLACK + JIT_INLINE_HEADROOM` new slots and must initialize them to a
scan-safe value: `set_len` over uninitialized memory would let the GC trace
garbage bits as fake objects (crash), and re-exposing the previous callee's
stale working-stack values would retain dead objects (a leak in the 16 slack
slots that are never overwritten). So the `Undefined` fill stays. This
contradicts the earlier guess in this note that a safe resize change existed.

That bounds C1's removable share: `resize` (~44 net) is mandatory, `ctx build`
(~37 net) is ~40 field stores the callee needs (CLIF saves little), and
`fill`/`this` (~23 net) are real work. The only removable piece is `lookup`
(~30 net) plus the helper-call transition itself, i.e. **C1's realistic ceiling
is ~5-8% of richards**, and it needs the `ctx.body` ownership change (the one
structural, GC-risky piece). So **C1 is not worth that risk** — the 29% frame
build is mostly necessary work, and richards' real cost is the compiled callee
bodies (the opt-tier work that runs inside `entry`), not the lane overhead.

Next: stop chasing the call lane. Profile the compiled body execution.

### Per-body self-time profile (`SLAG_BODY_STATS`, 2026-12-05)

The watchdog sampler cannot see this (a sample in JIT code lands "outside" the
exe and resolves to no function), so `body_stats` keeps a nesting stack across
`certified_lane_inline` and attributes each compiled body's **self** cycles —
its `entry` time minus the nested lane calls it made — to its `body_site`. It
tracks every call (nesting must be complete) so the run is slow (richards ~1.4 s
→ the profiled run); `body_site` is opaque, so frame size and call count are the
identity. richards, top sites by self time:

| site | frame | calls | self % | self cyc/call |
|---|---|---|---|---|
| 37 | 1 | 1,393 | 28.9 | 9,024,288 |
| 41 | 6 | 3.25M | 18.4 | 2,460 |
| 48 | 2 | 9.20M | 18.0 | 851 |
| 57 | 4 | 3.26M | 9.1 | 1,211 |
| 53 | 3 | 3.89M | 5.7 | 633 |
| 40 | 1 | 3.25M | 4.4 | 583 |
| 45 | 1 | 14.94M | 4.2 | 122 |
| 38/39/51 | | ~1.3M each | ~2.5 each | 750-835 |

site 37 (few calls, ~9M self/call) is the outer/setup body — its self is the
work and GC it triggers that is not a nested lane call (constructor setup,
allocation collections), not steady-state; read it as "setup + GC", not a hot
method. The steady-state hot bodies are **41, 48, 57, 53, 40, 45**: the compiled
scheduler methods, at 122-2460 self cycles each and 3-15M calls. node runs the
same 200x richards in 17.8 ms, so its equivalent methods are on the order of
tens of cycles — slag's compiled bodies are ~10-60x that. **This is the
remaining richards cost: opt-tier codegen quality of these few bodies, not the
call lane and not the members.** The `name` column is mostly empty: the hot
methods are anonymous `X.prototype.y = function () {…}` assignments and the
engine does not infer a name from the prototype store (only `runRichards` is
named), so identity is `site` + frame size + call count. The next investigation
is to read those bodies' generated CLIF / lifted op stream for redundant work
(`DUP`/`I64` churn, missing inlining of element reads, per-op helper calls the
opt lane did not lift). To make that usable, `CompiledBody` now carries its
`body_site`, and the CLIF dump honours a filter: `JIT_DUMP_CLIF=1
JIT_DUMP_SITE=41` dumps only body 41 (each dump labelled `--- site N ---`,
otherwise it dumps every body a run compiles), so a hot body's IR + disasm can
be read in isolation.

### Site 41 dissection (2026-12-05): tag-guard fragmentation and spills

The hottest compiled body (site 41, frame 6, 3.25M calls, 2460 self cyc/call)
resolves to `jit_opt_body` — the optimizing tier did lift it. Its disasm
(~3500 machine instructions) is dominated by the per-operand NaN-box guard, not
by constant or helper bloat (`movabsq` only 75 — the egraph CSE'd the constants
and the RIP-relative pool holds the tag/mask literals). The instruction mix is
`movq` 1122, `jmp` 319, `movl` 263, `sete` 247, `cmpq` 209, `testb` 182,
`jnz` 174, `andq`/`andl` 241, `movabsq` 75, `call` 30. Two things stand out:

- **535 of the 1122 `movq` are `%rsp` spill traffic** (48%). The body is
  register-pressure bound.
- **The final layout is hundreds of tiny blocks** (2-26 instructions each): the
  tag check for every operand is its own `brif`, so a straight-line method
  becomes a chain of small blocks. Example (`site41.txt:4740`): a 4-way guard
  compiles to `cmp/sete`×4 + `andl`×3 + `testb` + `jnz` (~11 instructions and a
  byte of intermediate) for what are four compares. The member-value-cell probe
  (`:4758`) is inline (`andq mask; shlq 4; load id; load gen@0x1b0; xor atom;
  and 0xff; imul 0x18; 4 loads; 3 cmp/sete`) — no helper, but ~15 instructions
  per read, and it repeats per member read in the loop.

So the cost is the *shape* of the code, not a missing optimization pass: the
opt tier keeps a block boundary per tag guard, and regalloc pays (535 spills) for
the live values crossing those boundaries. (The second pass below overturns half
of this: the block boundaries are emitted by `opt_lower`, not carried by the IR,
and removing them does not move the benchmark.)

Concrete candidate fixes, cheapest first (all need the `slag-jit` opt-tier skill
and a same-session A/B — `register-tier-plan.md` already refused the loop-hoisted
`HoistGuard` as 1.36-3.62x SLOWER, so do not resubmit that shape):

1. **Lower multi-condition guards as short-circuit branches, not `setcc`+`and`.
   When several validity checks all jump to the same miss block (`ok = c1 && c2
   && c3 && c4` -> `brif !ok, miss`), emit `brif !c1, miss; brif !c2, miss; ...`
   so operands stay in registers and the `sete`/`andl` byte-materialization (247
   `sete` here) and its live range disappear. This is a local emit choice at each
   guard site (member-cell validity, number-op guard), not a hoist.**
2. **Coalesce adjacent single-successor blocks in the opt IR** so short
   tag-check blocks merge into the surrounding straight-line region and fewer
   live values cross a boundary (targets the 535 spills).
3. **CSE the tag decode of a repeated operand** within a block (the `band mask /
   ushr 44 / cmp` triple) — the egraph CSEs `icmp`/`band` but the per-op guard
   re-reads `andq (%rip)`/`shrq` in the disasm on operands already decoded.

Start with (1): it is the smallest change, it removes the boolean materialization
that both the instruction count and the live-range pressure come from, and it is
measurable on richards' hot sites (41/48/57) with the A/B protocol.

**Result of (1) (2026-12-05): tried and reverted — neutral.** Implemented the
short-circuit guard for `Op::MemberGuard` (added
`cells::member_value_cell_checks`, branched the four checks into the `slow`
block in `opt_lower`). It compiled and passed jit 419/419, but it is not a win:
`sete` fell (494 -> 446 across both dumps) while `jmp` rose (636 -> 672) and the
body grew (+140 lines) — the short-circuit trades the `setcc` byte for extra
branches and blocks. `SLAG_BODY_STATS` site-41 self cycles were 2418-2724 (old)
vs 2378-2661 (new), a 2-4% apparent gain inside a ~13% run-to-run spread, i.e.
unmeasurable on this host, and the whole-run A/B was within noise. Reverted
(recorded so it is not re-derived). This is the same lesson as the member chain
cell: the fragmentation is not fixed by moving a conjunction around — the blocks
and the 535 spills come from the loop's live set across the per-op guard
boundaries, which needs (2) block coalescing or (3) decode CSE, or a real
type-narrowing that keeps the guard off the hot path (and the hoisted
`HoistGuard` shape is already refused).

### Second pass (2026-12-05): the opt IR is already tiny — the bloat is `opt_lower`

The candidate list above assumed the 990-block / ~3500-instruction body 41 came
from a large SSA IR that a pass could compact. It does not. Dumping the IR
itself settles it (`JIT_DUMP_IR=1 JIT_DUMP_SITE=41`, now labelled with the site;
the IR dump used to print every body):

| site | opt IR blocks | IR ops | emitted CLIF | emitted blocks |
|---|---|---|---|---|
| 41 | **3** | ~25 | 4628 lines | **990** |
| 48 | **7** | | | |
| 57 | **13** (1 loop) | | | |
| 37 | **7** (1 loop) | | | |

So (2) **block coalescing is inapplicable**: there is nothing to coalesce in a
3-block IR. The hundreds of tiny blocks are *emitted* by `opt_lower`, one
`brif` per tag check / probe gate / helper prologue. Site 41's whole body is
six frame loads, four member reads, one element read, two member stores and one
`Call`; the `Call` alone expands to ~650 blocks and 23 `call_indirect` sites
(`emit_leaf_call` emits the record gate, the probe/restamp split, the in-frame
fill, the env lane, the certified lane and `call_slow` for *every* call).

And (3) **decode CSE has nothing to win**: a `ushr $44` tag decode appears ~11
times in the 1122-`movq` disassembly; the instruction mass is register-move
and block-boundary traffic, not repeated decodes. The 571-of-1138 `%rsp`
moves reproduce the earlier spill count, but with a 3-block IR the cause cannot
be IR-level fragmentation.

**Direct test of the emitted-shape hypothesis (2026-12-05, reverted):** added
`SLAG_CALL_SHAPE=outline`, replacing `emit_leaf_call` at an `Op::Call` with one
`CertifiedCall` helper call plus the `CallSlow` fallback (semantically the
`cert` lane, minus the inlined gate/probe/fill/env lanes). Same-binary,
interleaved, 5 pairs on richards: the body shrank 990 -> 338 blocks and 4628 ->
4242 CLIF lines (30 `call_indirect` -> 1), yet wall time was **neutral to ~3%
slower** (1700/1733/1734/1677/1668 vs 1971/1571/1684/1705/1602 ms). Removing
the cold call-lane blocks does not move richards: the unexecuted 90% of the
body costs i-cache and compile time, not the hot path. Reverted.

**Trial inlining is inert by default and a regression when forced.**
`sites_from_feedback` reports `"N steps, no store"` for every richards body:
`CompiledBody.feedback` is allocated lazily *only* when `SLAG_FEEDBACK` is set
(`runtime/src/ir.rs`, the field's own doc), so with a default build the inliner
never sees a monomorphic site — `SLAG_INLINE=1` alone is a no-op, and
`SLAG_FEEDBACK=1 SLAG_INLINE=1` measures **~18% slower**
(1799/1876/1876 vs 1576/1610/1560 ms). `SLAG_TRACE=inline` shows the sites
splicing once feedback exists; the splice duplicates each callee's own
`emit_leaf_call` expansion, so code size explodes faster than calls disappear.
Do not revive it as a richards lever.

**What the cost actually is.** With ~250k certified calls per `runRichards`
(49.9M / 200) and ~6.6 ms per iteration on a ~3.4 GHz core, the budget is ~90
cycles per call *including the callee*. Node fits the same work in ~4 cycles
per call only by inlining and specializing types. Per-call bookkeeping
(`certified_lane_inline`: stack fill, `ecma_function` lookup, ctx build, scratch
save) is measured at 26-29% of the run; the rest is the callee bodies' own
inlined probes and helper calls. There is no remaining single pass-shaped
lever here.

Two concrete leads remain, both blocked by an invariant rather than by code
shape:

- **The per-call `vm.stack` fill.** `certified_lane_inline` does
  `vm.stack.resize(base + buf_len, Undefined)` and `restore_scratch` truncates
  it every call, so ~`frame + stack_usage + JIT_STACK_SLACK(16) +
  JIT_INLINE_HEADROOM(4)` slots are re-written per call; `lane_stats` puts it
  at the largest frame-build phase after ctx-build. Measured 2026-12-05: an
  "initialized high-water" watermark (remember the depth each allocation has
  filled, re-expose it with `set_len` instead of re-filling) is **4% faster on
  richards** (1234/1288/1229/1266/1234 vs 1286/1298/1281/1329/1292 ms, same
  binary via `SLAG_STACK_WM=0`), neutral on the corpus rows, gc-stress and
  nursery-stress clean — **and unsound, so reverted**. The fill is a write
  barrier for the untraced tail: `restore_scratch` is a bare
  `Vec::truncate`, so the slots just above `len` keep the heap `Value`s the
  previous run wrote, an untraced young box there is swept, and re-exposing the
  slot without rewriting it resurrects a recycled box. The tests pass because
  the hazard needs a sweep between two lane calls at the same depth. See
  `slag-gc-rooting`'s value-stack section. Shrinking `buf_len` for a body that
  never carves an inline callee frame is the only sound remnant (~1%),
  and it is not worth it.
- **The per-call `ecma_function` lookup.** A `RefCell` borrow plus a
  `FunctionTable` hash per call. Caching the `EcmaFunction` contents (or a
  pointer to it) in the call record is **unsound**: `reap_dead_functions`
  removes records and `purge_compiled_bodies` documents box-address reuse, so
  a recycled box at the same `body_site` passes every existing identity gate
  while naming a *different* closure's environment. Caching the environment
  bits would silently bind the wrong variables. The lookup stays unless the
  record gains a generation that box reclamation bumps.

### Inherited-read probe order (2026-12-05): measured, reverted

The reading of a prototype method is ~24 cycles while an own read is ~1.7
(`objects_proto_read` 28.5 ms for 8M reads vs `objects_own_read` 3.9 ms for 8M).
The slow path of `Op::MemberGuard` probed the per-shape map cell first and the
chain cell last, and an inherited read has no own map descriptor, so that shape
probe is a guaranteed miss on the way to the chain hit — which looked like ~12
wasted instructions per inherited read (`emit_chain_probe`'s hit already proves
the receiver owns no `name`, so the probes are value-equivalent). Reordering it
(chain cell first, `SLAG_CHAIN_FIRST=0` for the A/B) measures **~2.7% slower on
richards** (1269 -> 1303 ms median of 6 interleaved pairs): the opt tier's reads
are own-heavy enough that the added chain probe on the shape-hit path costs more
than the shape miss costs on the inherited path. Reverted.

And the `objects_proto_read` row is not in the opt tier at all: its body carries
a `HoistMemberGuard` step, which the lift refuses (`opt-refuse: HoistMemberGuard
-> Step("HoistGuard")`, one body compiled by the per-step/register tier). So its
24 cycles are the register tier's, and no `opt_lower` change can move that row.
This is the register-tier `HoistGuard` shape the `.notes/register-tier-plan.md`
already measured as 1.36-3.62x slower — a hot loop whose guard cannot be hoisted
because its cell misses, exactly the inherited-read case.

## Gates

- richards JIT and `--jitless`, same-session A/B, per-tier, min-of-5.
- The `calls/*` and `objects/*` corpus rows must not regress; return values
  identical in both tiers (the `--corpus` `$5` column).
- `cargo test --workspace` (jit 3324, runtime 1220+, crux 302), clippy clean.
- `--gc-stress` on the call and member rows (the call lane carves `vm.stack` and
  the store lane writes GC-visible fields).
- test262 `language`/`built-ins` samples unchanged (408/408, 507/507).

### Deltablue confirmation (2026-12-07): same shape, same non-lever

`SLAG_MEMBER_STATS=1` on deltablue (a single-file run now dumps the census too —
see `dump_jit_diagnostics`). 8.65M classified reads:

| bucket | count | share |
|---|---|---|
| read_proto | 7.84M | 90.7% |
| read_non_plain | 0.76M | 8.8% |
| read_own_unrecorded | 0.05M | 0.5% |
| read_dict / read_hole / read_own_present | 0 | 0% |

and of the proto misses, `proto_noident_vector` is 7.39M (85%) — the same
"receiver has a property vector, so the map-keyed chain arm declines" case the
richards M1 census found. So deltablue is *more* member-heavy than richards
(CertifiedCall 3.8M vs GetMemberName 3.9M), but the ceiling is the same: the
helper miss path is the cheap `member_chain_get` scan (~3-4 ns), and 3.9M of them
over a ~10 ms run is ~1.4% even if every one disappeared. Combined with the
measured richards negative above, the map-keyed-chain-arm / vector-receiver
extension is not worth re-attempting. Deltablue's real gap to node is the same
C1 call lane plus its own arithmetic, not the member probe.

### C1 re-confirmed (2026-12-07): still not worth the ownership risk

Re-measured on the current tree (tier-by-nesting + the compound-computed lift
have landed since the C1 analysis above). `SLAG_LANE_STATS=1` on the Octane rows
(single-file runs now dump it via `dump_jit_diagnostics`):

| row | lane calls | frame build / exec | lookup | this | scratch | resize | fill | ctx |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| richards | 14.3M | 46% | 51 | 37 | 56 | 44 | 34 | 36 |
| deltablue | 8.96M | 32% | 52 | 41 | 61 | 44 | 37 | 54 |
| splay | 425K | 1.5% | 85 | 45 | 60 | 69 | 52 | 66 |

(side-table hit 100%, miss 0 — S3-A is doing its job.) The per-call phase ticks
match the 2026-12-05 table within noise (each `lap` is an `rdtsc`, so subtract
~20-25 ticks per phase). Nothing changed the conclusion: `resize` is
GC-mandatory, `ctx build` is ~40 needed field stores, `fill`/`this` are real
work, and only `lookup` (~30 net ticks) plus the helper transition are
removable — a ~5-8% ceiling on richards that needs the `ctx.body` ownership
change (root the callee, or prove no mid-run eviction and cache a raw body
pointer). Not worth the use-after-free risk in a callee that allocates.

`SLAG_BODY_STATS` on the current binary confirms where the time actually is —
the compiled bodies, not the lane. Top steady-state sites (frame / calls /
cycles-per-call): site 50 (2 / 2.3M / 566), 59 (4 / 824K / 977), 43 (6 / 822K /
750), 55 (3 / 983K / 578), 51 (5 / 822K / 565), 47 (1 / 3.76M / 116); site 39 is
the one-shot setup+GC body (347 calls, 8.3M self/call). So the remaining cost
is opt-tier code quality inside those bodies, and the next step is a per-op
census *inside* one of them, not more lane work.

Harness for that work: `scratch/ab_calls_richards.py CONTROL.exe VARIANT.exe`.

### Identifying a body by what it reads (2026-12-07)

`body_site` is opaque and `Function::name` is empty for richards' methods, so
`body_stats` now prints `props` — the distinct member/ident names the body
touches, rendered from their atoms. Each hot body names itself:

| site | frame | calls | cyc/call | props | function |
|---|---:|---:|---:|---|---|
| 50 | 2 | 2.16M | 610 | state,STATE_SUSPENDED_RUNNABLE,queue,link,STATE_RUNNING,STATE_RUNABLE | `TaskControlBlock.prototype.run` |
| 59 | 4 | 770K | 1000 | kind,KIND_WORK,addTo,v1,v2,a1,DATA_SIZE,link | `WorkerTask`/`HandlerTask.prototype.run` |
| 43 | 6 | 769K | 793 | blocks,id,queueCount,link,currentId,checkPriorityAdd,currentTcb | `Scheduler.prototype.run` |
| 47 | 1 | 3.5M | 117 | state,STATE_HELD,STATE_SUSPENDED | a `TaskControlBlock.markAs*` helper |

`TaskControlBlock.prototype.run` (`richards.js:727`) is a few member ops
(`this.state`/`this.queue`/`packet.link`) plus **one call**, `this.task.run()`.
Its ~610 self cycles contain that call's certified-lane frame build: the build
runs inside `certified_lane_inline` *before* the callee's `body_stats::enter`, so
it lands in the caller's self time. `JIT_HELPER_STATS` confirms the call is the
lane, not the funnel (`CertifiedCall` 14.2M vs `CallSlow` 149). So the hot-body
cost is the same C1 frame build from the other side — and, as above, only its
`lookup` slice (~5-8%, gated on the ownership change) is removable.
