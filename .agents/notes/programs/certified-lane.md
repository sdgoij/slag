# The certified-lane call program: slim the per-call lane frame

- Date: 2026-12-28
- Status: **Closed 2026-12-28 — kill criterion hit.** Phase 1 landed (deltablue rt26 +4.6% median vs rt25, richards flat; the stats hooks vanish from the profile). Phase 2 (lane-minimal scratch) was implemented, measured and reverted: rows flat, scratch block -26% (< 30%), the mask/envelope work moved the saving into `certified_lane_inline` self.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `cdf0f755` (`main`); baseline binary `/root/slag-re-rt25fp` (frame-pointer release of HEAD).
- Supersedes: nothing. Extends the `core-runtime.md` Phase 5 lane work (its `frame_build` referee) with fresh profiles after the arguments/apply program.

## 0. The thesis

Every warm compiled call in a certified body — the steady state of deltablue,
richards, box2d — runs through `jit::certified_call` into
`certified_lane_inline<false>` (`crates/runtime/src/jit.rs`). That lane does a
whole call frame's setup and teardown in Rust on every call: it saves and resets
a 120-byte, 21-field `VmScratch` and restores it with six stack truncations;
rebuilds a nested `JitCallContext` literal field by field; fills the callee's
`frame_len + stack_usage + slack` segment of `vm.stack` with `Undefined` through
a vector loop; switches five `Vm` env fields and calls
`install_nested_frame`; and re-validates the callee record (`decode_lane_callee`,
`body_site`, `record_body_matches_site`, `entry`/`fill_ok`) that the compiled
site probe has just validated. Nothing in that list is per-instruction — the
lane's self time is entirely per-call frame plumbing.

The profile at `cdf0f755` puts the lane family at **~24% self on deltablue and
~31% self on richards** (the two highest-gap fast rows: deltablue 197.8x node,
richards 68.4x). It is the largest single non-JIT, non-compile cost on the
main thread; the compile cost (box2d 39-44%) is mostly background worker
threads and a separate program.

## 1. Target

- **Primary metric**: the Octane `deltablue` and `richards` rows on the VM
  (interleaved rounds against `/root/slag-re-rt25fp`). Phase 0: deltablue 819
  (2.05 s; node 161,969, 197.8x), richards 941 (2.05 s; node 64,363, 68.4x).
- **Program target**: deltablue **>= +15%**, richards **>= +20%**; the lane
  family's profile self share **halved** (deltablue 24% -> <= 12%, richards
  31% -> <= 15%).
- **Never worse**: no scored row below its phase-0 value at a phase boundary
  (deltablue, richards, box2d, raytrace, regexp as controls); JIT-less rows
  flat (the lane is a JIT-tier path); corpus `mismatches=0`; test262 language /
  built-ins / annexB / intl402 0 fail / 0 crash / 0 hang; gc-stress; cargo
  test/clippy/fmt/deny; docs in the same commit.
- **Not a target**: the Cranelift compile path, the member-cell lookup path
  (recorded below as the next candidate), the interpreter, or the construct
  fallback (`run_nested_construct` serves 38.8% inclusive of deltablue but
  mostly the constructor body's own JIT code; the construct lane serves only
  4.1% inclusive).

**Mechanism referees** (frame-pointer profile self share, 2026-12-28,
`/root/slag-re-rt25fp`, `perf record -F 299 --call-graph fp`, 25 s window;
`/tmp/delta25fp.perf` 7,726 samples, `/tmp/richards25fp.perf` 7,785):

| Symbol (self) | deltablue | richards | target |
|---|---:|---:|---:|
| `certified_lane_inline<false>` | 11.68% | 19.68% | <= 5% / <= 9% |
| `Vm::save_scratch_init` | 2.26% | 2.08% | 0 |
| `Vm::restore_scratch` | 1.49% | 2.54% | 0 |
| `jit::lane_stats::begin` | 1.02% | 1.37% | 0 |
| `jit::certified_call` | 1.45% | 2.69% | <= 0.7% |
| `jit::leaf_call_fill` + `jit::fill_leaf_frame` | 1.93% | 0.58% | <= 1% |
| `Vm::get_member_name` + `chain_cell_read` (next candidate, not this program) | 3.48% | 1.35% | unchanged |

## 2. Measured baseline (2026-12-28, HEAD `cdf0f755`, VM)

### 2.1 Row survey (default tier, one time-boxed rep)

| row | slag score | slag wall | node score | node wall | node/slag |
|---|---:|---:|---:|---:|---:|
| deltablue | 819 | 2.05 s | 161,969 | 2.03 s | 197.8x |
| earley-boyer | 690 | 14.06 s | 115,002 | 4.05 s | 166.7x |
| box2d | 1,858 | 2.49 s | 175,479 | 1.05 s | 94.4x |
| mandreel | 745 (lat 5209) | 13.38 s | 60,818 (lat 118,695) | 1.25 s | 81.6x |
| richards | 941 | 2.05 s | 64,363 | 2.03 s | 68.4x |
| splay | 1,007 (lat 3141) | 2.96 s | 46,491 (lat 59,271) | 2.15 s | 46.2x |
| pdfjs | 2,439 | 3.22 s | 77,497 (vm.runInThisContext) | 1.20 s | 31.8x |
| gbemu | 4,854 | 2.99 s | 138,498 | 1.05 s | 28.5x |

(raytrace after the arguments/apply program: rt25 1226-1307 vs node ~103,746,
~80-85x; regexp ~240 / 8.3 s.)

### 2.2 Structural breakdown (% of self samples)

| category | deltablue | box2d | richards |
|---|---:|---:|---:|
| generated JIT | 30.6 | 20.7 | 47.1 |
| JIT lane/call helpers (`certified_lane_inline`/`certified_call`/leaf fill/`lane_stats`/`call_slow`/`construct_args`/`run_jit_body`) | 19.2 | 3.4 | 26.1 |
| compile / Cranelift / regalloc2 (worker + main) | 14.5-15.3 | 38.9-44.0 | 8.5-9.2 |
| VM member/store/call helpers | 9.9 | 7.6 | 6.5 |
| interpreter step VM | 3.0 | 5.5 | 0.7 |
| crux object/map/string/value | 4.5 | 3.6 | 1.1 |
| libc alloc/mem | 0.8 | 0.9 | 0.3 |
| libc other | 2.8 | 4.1 | 1.3 |
| kernel | 4.2 | 6.5 | 4.8 |
| runtime helpers other | 10.5 | 8.9 | 3.7 |

### 2.3 Inside `certified_lane_inline<false>` (samples = 884 deltablue, 1466 richards)

Share of the function's self time by source region (address-range attribution;
the binary carries no line tables):

| region | deltablue | richards |
|---|---:|---:|
| prologue + `lane_stats::begin` + jit_depth/terminating/hook guards | 8.7% | 6.9% |
| cached-callee load/validation (inlined `resolve_cached_callee`: `leaf_records[slot]`, `body_site`/codegen checks, `Rc<CompiledBody>` refcount inc/dec) | 11.8% | 13.3% |
| derived fallback + `certified_callee_eligible` + this/entry setup | 7.1% | 8.9% |
| `save_scratch_init` call + env/VM field switch + stack region capacity/`Undefined` fill | 24.6% | 26.0% |
| - raw `for slot in 0..buf_len { write Undefined }` loop + `set_len` | 9.0% | 12.6% |
| frame fill (args copy, TDZ mask loop, this slot) + frame pointers + apply/call flags | 10.4% | 7.7% |
| intrinsic bits + `install_nested_frame` + `call_args` swap + globals/string/self-call flags | 13.9% | 14.8% |
| nested `JitCallContext` literal build + `jit_depth` + lane/body stats | 15.5% | 13.9% |
| post-entry restore (env, nested frame, `call_args`, `restore_scratch`, error check) | 7.9% | 8.8% |

Hot instructions confirm the shape: `movups` Undefined fill 4.42/7.36% +
`add $4` 1.81/1.78%; `mov %al,0x45b(%r13)` (`Vm::strict` write) 3.97/2.93%;
`je <ud2>` (Rc refcount overflow branch after `incq (%r9)`) 5.08/3.97%.

### 2.4 The other lane helpers

- `Vm::save_scratch_init` (2.26% / 2.08%) writes the 120-byte, 21-field
  `VmScratch` unconditionally (`vm.rs:545-589`) and resets nine `Vm` fields;
  `Vm::restore_scratch` (1.49% / 2.54%) copies them back and truncates six
  stacks. The field copies are the hot instructions of both functions.
- `jit::lane_stats::begin` (1.02% / 1.37%): `SLAG_LANE_STATS` is off; the
  function is not inlined (3-field tuple sret) and ~70% of its samples are
  prologue/epilogue; `body_stats::on()` is likewise called per lane.
- `jit::certified_call` (1.45% / 2.69%): per-call `decode_lane_callee`,
  `body_site()`, `record_slot_from_site`, `leaf_records[slot]`,
  `record_body_matches_site`, `entry`/`fill_ok` checks, optional
  `offer_spec_call`, `Result<Option<u64>>` sret wrapper — re-validation of the
  record the compiled site probe resolved.
- `jit::leaf_call_fill` (1.03% / 0.23%) + `jit::fill_leaf_frame` (0.90% /
  0.35%): record load (`imul $0xa8`), `record_body_matches`, `entry`/`fill_ok`
  checks, bounds check, per-slot fill loop.
- `Vm::get_member_name` (2.39% / 0.88%, 2.92% box2d): inlined two-level cell
  probes (`member_value_cells`, `member_chain_cells`, `member_cells`) with
  separate hashes and generation branches. Recorded as the next candidate; not
  part of this program.

## 3. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|-------|--------|---------|----------|-------------|
| 0 | Baseline | row, profile, region map (this doc) | rt25 binary | — | recorded; rt25fp stays as the referee binary |
| 1 | Inert hooks | `lane_stats::begin/lap/note_*` and `body_stats::on` become an inline state load with a cold init; no non-inlined call/sret when disabled | `lane_stats::begin` 0 in samples; rows | deltablue +1%, richards +1.5% | symbols still in profile -> stop and fix the inline shape |
| 2 | Lane-minimal scratch | replace the full `VmScratch` save/reset + restore + six truncations with a lane-minimal save/restore of only the fields a gated compiled body (and its helpers) can dirty; truncate only stacks the run can extend; reset only fields the callee reads | `save_scratch_init` + `restore_scratch` self; the lane's field-switch block (24-26% of lane self) | deltablue +3..6%, richards +4..7% | rows < +2% and scratch block shrinks < 30% -> stop |
| 3 | Context build | stop rebuilding the nested `JitCallContext` field by field: copy the caller's context once and patch the per-call fields (frame/stack pointers, env/function/strict/new.target/global, intrinsic bits, body flags), or a cached template on the Vm | nested-context region (13-15% of lane self) | deltablue +4..8%, richards +3..6% | rows < +2% -> stop |
| 4 | Frame fill | narrow the `Undefined` fill of `frame_len + stack_usage + slack`: precompute a per-body fill plan (or extend the TDZ mask) so only slots that can be read before being written are initialized, and leave the stack/headroom region unwritten until used | raw fill loop (9-13% of lane self) | deltablue +3..6%, richards +4..7% | if the sparse plan cannot beat the 4-wide loop, stop |
| 5 | Validation fusion | remove the duplicate callee validation between the compiled site probe (`certified_call`) and the lane's `resolve_cached_callee`; pass the resolved record / merge the wrappers; drop the sret tuple | `certified_call` self; lane cached-callee region (12-13%) | deltablue +2..5%, richards +2..4% | |
| 6 | Leaf fill fusion (optional) | same duplicate-validation trim for `leaf_call_fill`/`fill_leaf_frame` | 1.93% delta / 0.58% richards | +1..2% delta | only if phases 1-5 land green |

## 4. Slice briefs

1. **Inert hooks.** `lane_stats::on()`/`begin()` (`crates/runtime/src/jit.rs`
   ~2749) and `body_stats::on()` (~2923) are `#[inline]` but not inlined and
   their off-state returns a 3-field tuple through sret. Make the off-state an
   `#[inline(always)]` load of the state word with the env read and the
   `rdtsc`/tick block in `#[cold] #[inline(never)]` helpers; `lap` stays a
   no-op on `None`. Keep the `SLAG_LANE_STATS`/`SLAG_BODY_STATS` env contract
   and dumps byte-identical when set.

   **Landed 2026-12-28 (`perf.md` entry):** inline(always) state loads with cold
   `init_from`/`begin_sampled`; `lane_stats::begin` and `body_stats::on` are gone
   from the rt26fp profile; deltablue rt25 -> rt26 +4.6% median (2/3 pairs),
   richards flat; corpus `mismatches=0`.
2. **Lane-minimal scratch.** Audit which `Vm` fields a gated compiled body and
   the helpers it can call actually read (the lane gate excludes control stacks,
   mapped arguments, try without `callee_control`, suspension, tail); split
   `VmScratch` into the lane set and the interpreter set, or add
   `save_lane_scratch`/`restore_lane_scratch` that save/reset/restore only the
   lane set (env fields the lane already saves separately, `ip`/`acc`/completion/
   switch/chain/loop/array_index/var_ref/class/args/args_base/builder/
   reg_resume as the audit proves). Keep `control_free` (C3a) and
   `restore_scratch`'s watermark semantics for the stacks that can change.
3. **Context build.** The `nested: JitCallContext` literal rebuilds invariants
   (`agent`-derived fields, intrinsic bits, string prototype bits, gc/alloc
   counters) that are identical or trivially shifted from `ctx`; start from a
   block copy of `*ctx` and patch the differing fields (frame/stack pointers,
   lexical env/function/strict/new.target, global bits, call/construct flag,
   pending error state, resume fields, spec step). Must remain a `let` on the
   stack (its address is handed to `entry`); keep `pending`/`error` isolation.
4. **Frame fill.** `buf_len = frame_len + stack_usage + JIT_STACK_SLACK +
   JIT_INLINE_HEADROOM` is written `Undefined` in full, then a sparse pass
   overwrites args/TDZ/this when `lane_sparse_fill()` posts. Precompute at
   compile/probe time the slots that need `Undefined` (a second bitmask next to
   `tdz_mask` in `CertifiedInlineInfo` / the body record), fill only those plus
   TDZ slots, and leave the stack/headroom area unwritten until a step writes
   it (verify the body's first stack write is always a write, and the JIT's
   stack-bounds checks never read uninitialized slots).
5. **Validation fusion.** `certified_call` decodes the callee, computes the
   site and slot, checks the record and `entry`/`fill_ok`, then
   `certified_lane_inline` re-checks `fill_ok`/`body_site`/`cached_slot` identity
   and `resolve_cached_callee` re-runs `certified_body_for`. Hand the validated
   `(body, environment, global, entry, stack_usage, frame_len)` from the caller
   or fuse the two functions; remove the `Result<Option<u64>>` sret where the
   lane can return the entry result directly.

## 5. Measurement plan and acceptance

- Rows: `cd /root/zoo/bench && <bin> --test262-object --test262-agent deltablue.js`
  (and `richards.js`), 3+ interleaved rounds alternating candidate and
  `/root/slag-re-rt25fp`, report score + wall medians. Box2d, raytrace, regexp
  as control rows (must stay within noise; box2d may improve through the lane
  only marginally).
- Profile: frame-pointer build (`RUSTFLAGS="-C force-frame-pointers=yes"`),
  `perf record -F 299 --call-graph fp`; compare the §2.3 regions and the §1
  symbols as self and inclusive.
- JIT-less rows: run deltablue and richards with `--jitless` before/after
  (must be flat; the lane is not on that path).
- Gates per slice: fmt, clippy (workspace, fuzz, both quickjs skins), deny,
  `cargo test --locked --workspace`, `just gc-stress`, test262 language /
  built-ins / annexB / intl402, corpus 83 rows `mismatches=0`.

## 6. Budget, rollback, kill

- Budget: phases 1-5 in 5-7 commits, 2 days.
- Rollback: each phase is a standalone revert; the phase-0 binary
  `/root/slag-re-rt25fp` is the referee for the program.
- Kill criterion: after phases 1-3, if deltablue is below **+5%** or richards
  below **+7%** (interleaved medians), or the lane family self share is not
  down by at least a third, stop, record the negative result in `perf.md`, and
  do not open phase 4/5. A half-finished phase is reverted, not carried.

## 7. Program outcome (2026-12-28)

- **Phase 1 landed** (`perf.md` 2026-12-28, commit `3e3ef4cb`):
  `lane_stats::on/begin` and `body_stats::on` are one relaxed state load plus a
  branch with cold init/sampling helpers. deltablue rt25 -> rt26 +4.6% median
  (2/3 pairs), richards +0.6% (noise); `lane_stats::begin`/`body_stats::on`
  absent from the rt26fp profile.
- **Phase 2 killed and reverted** (`perf.md` 2026-12-28): the per-body
  `ScratchUse` mask reduced `save_lane_scratch` + `restore_lane_scratch` self
  from 2.98% to 2.21% of deltablue (-26%, below the 30% gate) and
  `certified_call` inclusive from 67.64% to 66.46%, but
  `certified_lane_inline` self rose 12.10% -> 13.78% (the mask checks and the
  always-saved envelope absorbed the saving) and the row deltas stayed inside
  noise (deltablue flat, richards +4.1% median with one outlier pair). Both
  phase-2 gate conditions held, so no code was kept.
- **Why the program missed its target**: the lane's per-call cost is not one
  block. The envelope (stack length, `acc`, `globals_unshadowed`, `reg_resume`,
  control/env/builder) plus the `IP|COMPLETION|ARGS|ARGS_BASE` bits that almost
  every hot body's call steps set leave most of the 21 scratch fields in every
  lane call; the remaining regions (frame fill 9-13% of lane self, context
  build 14-15%, callee validation 12-13%) are each ~1-2 pt of a row. Phases 3-5
  would each have to land near their upper bound to reach +5% deltablue / +7%
  richards; the kill criterion triggers first, so the program stops here.
- **Next candidates on the same profile** (not this program): the member-cell
  read path (`Vm::get_member_name` 2.53% + `chain_cell_read` 0.99% +
  `member_cell_get` 0.72% + `jit::get_member_name` 0.47% on deltablue; 2.92% +
  more on box2d) and the compile/Cranelift path on box2d (39-44% inclusive,
  mostly background workers).
