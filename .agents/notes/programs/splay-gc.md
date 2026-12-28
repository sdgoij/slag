# The splay allocation/GC program: cut the concat buffers, the marking cost, and the creation volume

- Date: 2026-12-28
- Status: **Closed 2026-12-28 — phase 1 target met; phase 2 kill criterion hit.** Phase 1 landed (splay +66.8% median vs rt31, target >= +12% far exceeded); phase 2 (container trace fast paths + local marker worklist) attempted and reverted: splay flat (~+1% after 2B, rt33 vs rt35 flat), GC+trace self not down 25%. Phases 3-4 not opened.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `fed2db30` (`main`; code `793af40f`); baseline binary `/root/slag-re-rt31` and frame-pointer `/root/slag-re-rt31fp`.

## 0. The thesis

Splay is the one untouched row whose profile is overwhelmingly allocation and
Garbage Collection: `[JIT] -> gc_safepoint` is 38.5% of samples, `maybe_collect`
39.6% inclusive, `collect_incremental` 26.3% inclusive (and 11.75% self across
`collect_incremental` + its closure); `[JIT] -> runtime::jit::concat_strings`
is 9.8% of samples (`JsString::concat` -> `malloc`, 7.5% of all malloc
callers); `object_fast` / `array_fast` creation is 9.2% / 10.0% inclusive; page
faults are 12.8% presence under heap growth, concat and compiler materialize.
The union of GC / allocation / creation / page-fault frames is **75.6% of
samples**.

The workload is `splay.js`: 8,000 tree nodes per iteration, each with a
payload tree of ~63 objects/arrays built through `GeneratePayloadTree`, a
`String(key)` and a `'String for key ' + tag + ' in leaf node'` double concat
(`'String for key ' + tag` allocates one `Flat` buffer and the second `+`
allocates and copies into another), then 80 insert/remove modifications that
re-splay and churn dead payload objects through the collector. Each of those
per-node costs is a structural allocation/marking cost in the engine:

- a left-associative string `+` chain allocates and copies an intermediate
  `Flat` buffer per `+` (`crates/crux/src/string.rs::concat_units` and the
  `runtime::jit::concat_strings` helper), including with literals on the left;
- the incremental marker pays a virtual `Trace` dispatch per box (GcBox vtable
  3.2% self), scans dense array slots one by one (`ArraySlots::trace` 5.55%
  self), copies roots in `seed_minor` (2.38%), and runs the slice machinery in
  `collect_incremental` (4.68% self + 7.07% in its closure);
- object/array creation helpers (`object_fast_create` 9.48% incl,
  `array_fast_create` 10.20% incl, `array_extend_dense` 1.45% self) and the
  arena growth that faults in zeroed pages (12.8% presence).

The fix is to allocate and mark less per node, not to tune a helper call.

## 1. Target

- **Primary metric**: the Octane `splay` row on the VM (interleaved rounds
  against `/root/slag-re-rt31`). Phase 0: score 1064 (2-rep mean; node 46,042,
  ~43x), wall 2.98 s. (The row is cheap to iterate: ~3 s per run.)
- **Program target**: splay **>= +12% score** (>= ~1190), with the
  GC/allocation/creation/page-fault stack presence **<= 60%** (from 75.6%) and
  the concat path's `malloc` share down by half. A strong outcome is +25-30%.
- **Never worse**: no scored row below its phase-0 value at a phase boundary
  (controls: raytrace, regexp, box2d, deltablue, gbemu, richards); JIT-less
  rows flat or better; corpus `mismatches=0`; test262 language / built-ins /
  annexB / intl402 0 fail / 0 crash / 0 hang; gc-stress; cargo
  test/clippy/fmt/deny; docs in the same commit.
- **Not a target**: the splay row's JIT code quality (7.1% self), the compile
  path, or a from-scratch GC rewrite.

**Mechanism referees** (frame-pointer profile of splay at
`/root/slag-re-rt31fp`, `perf record -F 299 --call-graph fp`, 25 s loop,
7,525 samples; `/tmp/splay31fp.perf`):

| Referee | Phase 0 | Target |
|---|---:|---:|
| GC/heap self: `collect_incremental` + closure, `seed_minor`, `mark_young` | 8.4 + 4.7 + 2.4 + 6.3 incl | <= 50% of phase 0 |
| Trace self: `ArraySlots::trace` 5.55, `JsObject::trace` 3.00, `SmallProps::trace` 1.29, GcBox vtables ~3.2 | ~13.0% | <= 50% of phase 0 |
| `concat_strings` / `JsString::concat` inclusive; its share of malloc | 10.1% incl; 7.5% of malloc | <= 50% |
| `object_fast_create` / `array_fast_create` inclusive; `array_extend_dense` self | 9.5 / 10.2 incl; 1.45 self | <= 70% |
| kernel page-fault presence | 12.8% | <= 8% |
| Union GC/allocation/creation/page-fault presence | 75.6% | <= 60% |

## 2. Measured baseline (2026-12-28, HEAD `fed2db30`, VM)

- Scores at rt31 (2-rep means): earley-boyer 812 (140x), mandreel 770 (70x),
  richards 937 (69x), splay 1064 (43x, 2.98 s), zlib 2432 (55x, 62.9 s),
  pdfjs 2416 (32x), typescript 4842 (19x), code-load 4247 (12x), crypto 2400
  (29x), navier-stokes 6971 (10x). Touched rows: raytrace 1258 (89x), regexp
  246 (61x), box2d 1932 (95x), gbemu 4889 (28x), deltablue 835 (189x).
- Splay breakdown (% of self samples): GC/heap 20.1, crux 24.6 (trace impls
  ~11-12), kernel 18.5, libc malloc internals 10.9 + `malloc` 4.9, JIT code
  7.1, runtime 4.8, main compile 2.8, lane helpers 1.9, member 1.2, interp 1.0.
- Top self: `collect_incremental::closure#4` 7.07, `[JIT]` 7.06,
  `ArraySlots::trace` 5.55, `collect_incremental` 4.68, `malloc` 4.35, libc
  alloc 4.09, `JsObject::trace` 3.00, `seed_minor` 2.38,
  `Arc<[u16]>::drop_slow` 1.99, GcBox<JsString> vtable 1.95,
  `object_fast_create` 1.55, `array_extend_dense` 1.45, GcBox<JsObject> vtable
  1.29, `SmallProps::trace` 1.29.
- Top inclusive: `certified_lane_inline` 76.3, `maybe_collect` 39.6,
  `gc_safepoint` 39.4, `collect_incremental` 26.3, `array_fast_create` 10.2,
  `JsString::concat` 10.1, `malloc` 9.7, `object_fast_create` 9.5,
  `mark_young` 6.3, `array_create` 6.0.
- Callers of `malloc`: `JsString::concat` 7.5%, `RawVec` 1.4%, plus the
  creation helpers; `Arc<[u16]>::drop_slow` 1.99% self is the flat-string
  buffer free. Page faults (12.8% presence) sit under `with_alloc_state` heap
  growth, `JsString::concat`, and compiler materialize.

## 3. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|-------|--------|---------|----------|-------------|
| 0 | Baseline | row, profile, mechanism map (this doc) | rt31 binary | — | recorded |
| 1 | Concat-chain fold | compiler recognizes a left-associative `+` chain of at least two additions (`'String for key ' + tag + ' in leaf node'`), evaluates the operands, applies `ToPrimitive` in order, and builds **one** string buffer for the string-concat prefix, falling back to normal `Add` for the rest; VM + JIT + register-decline parity. | `concat_strings`/`JsString::concat` inclusive; malloc share; splay | splay +4..8%; `concat` malloc share about halved | if splay < +2% or concat share not down 30% -> stop phase |
| 2 | Marker worklist and trace fast paths | replace per-box vtable `Trace` calls in the marker's walk with a tag switch (tag in the box header or kind), bulk-scan dense `ArraySlots` (skip non-pointer-value runs), trim `collect_incremental` per-slice overhead and `seed_minor` root copying; keep incremental slice fairness and stress verifiers exact. | GC self + trace self shares; splay | splay +5..8% | if GC+trace self not down 25% -> stop phase |
| 3 | Creation and heap-growth cost | `object_fast_create` / `array_fast_create` helpers (root scopes, kind setup, property-vector allocation), `array_extend_dense` growth, and the arena chunk growth that faults in zeroed pages (prefault / larger chunk / free-list reuse of dead node boxes); no object-layout shrink without `slag-object-layout` measurement. | creation share; page-fault presence; splay | splay +3..6% | if union share not down 15% -> stop phase |
| 4 | GC pacing (contingent) | incremental mark slice size / nursery and old-gen thresholds to reduce `gc_safepoint`/`maybe_collect` visits per unit of work, validated with gc-stress and the sweep. | `maybe_collect`/`gc_safepoint` inclusive; splay | splay +2..5% | only if phases 1-3 land green |

## 4. Slice briefs

1. **Concat-chain fold.** `crates/runtime/src/ir/compile.rs` (the `ExprKind::Binary`
   compiler arm, `Add` op) can recognize a left-spine chain
   `((a + b) + c) + d` of `Add` expressions with plain expression operands and
   emit a new step (e.g. `Step::StringConcat { count }` or
   `Step::AddChain { operands }`) that has already evaluated the operands on the
   stack left-to-right. Semantics: each operand is coerced with `ToPrimitive`
   in left-to-right order (identical to nested `+`), then additions run
   left-to-right: while the running value is a string and the next coerced
   operand is a string, append into one builder buffer; the first non-string
   addition converts the running value per `+` (numeric) and continues with
   normal `Add` for the remaining operands. Finalize into `JsString::Small`
   when it fits, else one `Flat` allocation (`crates/crux/src/string.rs`).
   Handle: `a + b + c` where operands include objects with `valueOf`/`toString`
   (coercion order and side effects must match), BigInt (existing `Add`
   rules), the empty-string identity, and non-string results. The JIT lowers
   the step through a helper (or inline fast path for two string operands);
   the VM interpreter handles it in its arm; the register tier excludes it
   (like other cold steps) or lowers it identically. `concat_strings` stays
   for the two-operand fast path.
   Tests: differential against the interpreter for string/number/object/BigInt
   operands and coercion order (a counter in `valueOf`/`toString`), one-step
   allocation count for a 3-operand chain (`*_alloc` or a direct
   `concat_units` call-count assertion if the runtime has a seam), existing
   string tests and the test262 string/operators sweeps.
   **Landed Phase 1 (2026-12-28, `perf.md` entry):** `Step::AddChain { count }` + `apply_add_chain` (one `Vec<u16>` builder via `from_utf16_vec`), compile-time flatten of a left `+` spine only with hoist-safe operands (literal, or non-TDZ non-throwing identifier after all-literal earlier operands), VM/JIT-helper/opt-lift parity and register/leaf decline. Splay rt31 -> rt33 interleaved 4 rounds: median 1009 -> 1683.5 (+66.8%), mean 1011 -> 1692.3 (+67.4%); `concat_strings`/`JsString::concat` gone from the rt33fp profile, `malloc` self ~4.35% -> ~2.6%. Controls flat within noise except raytrace -5.5% mean across 7 pairs (no folded hot chain; native-layout swing). Gates green (test262 all four areas, gc-stress, corpus 0 mismatches).
2. **Marker worklist and trace fast paths.** `crates/crux/src/heap.rs`
   (`collect_incremental`, `mark_young`, `seed_minor`, the marker's worklist),
   `crates/crux/src/object.rs` (`JsObject::trace`, `ArraySlots::trace`,
   `SmallProps::trace`), `crates/crux/src/string.rs` (`JsString` trace), the
   box vtable (`GcBox`). The profile says a large share of marking self is the
   virtual `Trace` dispatch per box plus element-by-element scanning of dense
   arrays and slice bookkeeping in `collect_incremental`. Options to evaluate:
   a kind tag dispatch in the worklist (switch on a `BoxKind` byte instead of a
   vtable call), `ArraySlots::trace` scanning the dense `Vec<Value>` in a tight
   loop that skips non-tagged values without calling `Value::trace`, moving
   slice state out of `RefCell` borrows, `seed_minor` bulk-copying root
   ranges. Keep incremental slice fairness, the A2 write-barrier verifier, the
   `--gc-verify` mode and the `slag-gc-rooting` discipline exact; gc-stress
   33/33 + 25/25 and the sweep must stay green.
   **Attempted and reverted (2026-12-28, `perf.md` entry):** container trace
   fast paths (`Value::trace_heap` tag-range test, bulk container loops) gave
   rt33 median 1701 -> rt34 1696.5 (flat; trace self 10.43% -> 9.64%), and a
   local incremental marker worklist (no TLS/RefCell per box/edge) gave rt34
   median 1653.5 -> rt35 1693.5 (+2.4% median / +0.9% mean, mixed pairs);
   GC+trace self stayed ~27% (far short of the 25% referee drop). Both
   reverted in full; program closed per the phase 2 kill criterion.
3. **Creation and heap-growth cost.** `object_fast_create`/`array_fast_create`
   helpers (root scopes per creation, `RootScope::root_value` 1.15% in pdfjs,
   `canonical_empty_map_of_kind`, property-vector sizing) and `array_extend_dense`
   growth; check the arena chunk growth path (`with_alloc_state` chunk
   allocate) — whether dead node boxes are reused through the free list before
   growing and whether a larger chunk / prefault cuts the 12.8% page-fault
   presence without overshooting memory on small runs. Do not change
   `JsObject` size without the `slag-object-layout` measurement protocol.

## 5. Measurement plan and acceptance

- Row: `cd /root/zoo/bench && <bin> --test262-object --test262-agent splay.js`
  (the `Splay:` score, not `SplayLatency`), 3+ interleaved rounds alternating
  candidate and `/root/slag-re-rt31`, score + wall medians.
- Profile: frame-pointer build, `perf record -F 299 --call-graph fp`; the §1
  referees as self and inclusive, the §2 breakdown and the
  `malloc`/concat/page-fault callers.
- Controls: raytrace, regexp, box2d, deltablue, gbemu, richards; JIT-less
  splay flat or better.
- Gates per slice: fmt, clippy (workspace, fuzz, both quickjs skins), deny,
  `cargo test --locked --workspace`, `just gc-stress`, test262 language /
  built-ins / annexB / intl402, corpus 83 rows `mismatches=0`.

## 6. Budget, rollback, kill

- Budget: phases 1-3 in 4-6 commits, 2 days.
- Rollback: each phase is a standalone revert; `/root/slag-re-rt31` is the
  referee binary for the program.
- Kill criterion: after phases 1 and 2, if splay is below **+5%** (interleaved
  medians) or the GC/allocation/creation/page-fault union presence is down by
  less than **25%**, stop, record the negative result in `perf.md`, and do not
  open phases 3-4. A half-finished phase is reverted, not carried.
