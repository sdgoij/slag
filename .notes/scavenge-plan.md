# Semi-space scavenge: scoping and decision

Status: **closed 2026-11-30** — the copy is not implementable on the current
`Trace` shape (178 impls; §2), and the non-moving variants cannot reach the row
that matters. Kept as the design record for a future attempt. Earlier state: scoped,
measured and de-risked; the JIT-side gate is closed *conditionally* on the spill
net (§5 risk 3). Supersedes the deferral
note in `.notes/engine-redesign.md` §2; the design there (A1-A4) is still the
reference for the mechanism, but the landed allocator has diverged from it
(see §5).

## 1. Why this is on the table again

`engine-redesign.md` A-D1 took the non-moving route and said the semi-space is
"only worth revisiting if collections re-grow as a cost". They have.

The root-set and policy directions are now closed by measurement. On `splay`
the young survivors are the live tree (not a stale root), and re-arming majors
inside the run loses to the deferred teardown major because the RMS metric
squares whatever sample a major lands in. So the minor's own cost is the last
lever, and it is a large one:

| row | minors | young/minor | die | minor avg | minor total |
|---|---|---|---|---|---|
| splay | 334 | 33 270 | 19% | 1 441 us | 481 ms |
| raytrace | 305 | 33 196 | 99.9% | 1 915 us | 584 ms |
| earley-boyer | 348 | 32 710 | 69% | 2 311 us | 804 ms |
| deltablue | 10 | 41 069 | 97% | 2 604 us | 26 ms |
| navier-stokes | 60 | 32 768 | ~100% | 414 us | 25 ms |
| richards | 0 | — | — | — | — |

Measured 2026-11-30 on the native Windows binary with `--gc-trace`; "die" is
`swept/young` from the minor records. `splay`'s 481 ms is 14% of its 3.55 s
process wall; `raytrace`'s 584 ms is 9% of the 6.42 s wall recorded after the
pacing fix.

## 2. Measured: a minor is a linear scan over the cohort's bytes

Two rows did the same nominal work with a 4.6x difference (`raytrace` 1 915 us,
`navier-stokes` 414 us; same cohort size, same nil mark work, same death rate).
Two explanations fit — mean box size, or how far the cohort's addresses are
spread. A per-minor probe settles it (mean box from the header's footprint, the
distinct 1 MB chunks the `young` list spans):

| row | cohort | mean box | cohort bytes | chunks | minor avg | GB/s |
|---|---|---|---|---|---|---|
| raytrace | 33 196 | 352 | 11.7 MB | 17 | 1 915 us | 6.1 |
| earley-boyer | 32 792 | 448 | 14.7 MB | 54-64 | 2 311 us | 6.4 |
| splay | 33 270 | 270 | 9.0 MB | 71-74 | 1 441 us | 6.2 |
| navier-stokes | 32 768 | 64 | 2.1 MB | 3 | 414 us | 5.1 |

The byte volume predicts the pause across a 7x range to within ~12%, and the
chunk count does not: `splay` spreads 9 MB over 74 chunks at 6.2 GB/s while
`raytrace` spreads 11.7 MB over 17 chunks at 6.1. The cohort is already
compact in every row. **Allocation placement is not a lever.**

6 GB/s is below a pure streaming scan because a box is not only read: its flags
are rewritten, a live box's fields are traced through the vtable, and a dead one
is pushed onto `swept` and the free list. The cost is nevertheless linear in the
cohort, and the per-box constant is set by the box's size.

### The decision rule

A mark-sweep touches every young box: `n*s / 6 GB/s`. A scavenge touches only
the survivors, once read and once written: `2(1-d)*n*s / 6 GB/s` for death rate
`d`. So the scavenge wins iff

    d > 50%

Measured death clears the bar on four of the five allocating rows: raytrace
99.9%, navier-stokes ~100%, deltablue 97%, earley-boyer 69%. `splay` at 19% is
the exception and loses by roughly 1.6x.

The win is bounded by what the dead set still owes: a scavenge can skip a dead
box only when its payload owns no Rust-heap storage (see §5 risk 2, now
measured). On the two big rows that is 75-89% of the dead set, so `raytrace`
584 -> ~150 ms, `earley-boyer` 804 -> ~90 ms, `deltablue` 26 -> ~7 ms and
`navier-stokes` unchanged at 25 ms (its dead are almost all strings). Still
~1.1 s across the suite, but it lands on `earley-boyer` and `raytrace` rather
than on the row with the largest pause.

### Where the win actually comes from (settled 2026-11-30)

A minor's cost is **one visit per dead box**: `raytrace`'s 1 915 us over 33 171
dead is ~58 ns each, and the visit is the destructor, the free-list push, the
flag writes and the header load. Nothing short of *not visiting* removes it, and
every non-moving scheme found so far only moves it:

- **Dropping a chunk** requires the chunk to hold no owning payload. `raytrace`'s
owning type (`ArgumentsSlots`) is spread evenly — ~8 500 per minor across ~17
chunks — so every chunk holds owning boxes and every chunk must still be
visited. Segregating allocations by `DROP_MAY_RELEASE` into separate chunks
fixes that (*non-owning* chunks become droppable), but it is only sound for a
chunk whose boxes are **all** dead.
- **A teardown list** shrinks the destructor work to the owning share but leaves
the free-list push, which is a visit per dead box. It removes none of the cost
on its own.
- **Sweeping at chunk-reuse time** moves the visit off the pause; the CPU is the
same, so throughput does not move.

So the cheap path exists, but only for a cohort that dies completely:

| design | raytrace (~0% survive) | earley-boyer (31%) | splay (81%) | cost |
|---|---|---|---|---|
| chunk reset, fully-dead chunks | ~75% of the sweep | none | none | per-chunk free lists + live counters + chunk-tagged young entries + `may_release` segregation + allocator rewrite |
| teardown list alone | none | none | none | allocation hook + the property-spill hook |
| copying scavenge | ~75% (the teardown set) | ~90% | ~-9% | the above, plus a relocation surface for `Trace` |

**A 31%-survival cohort cannot be helped without moving it.** Earley-boyer — the
largest minor total at 804 ms — has survivors in every chunk, so no chunk-level
scheme applies and every dead box must be visited; only copying the survivors
out removes the visit. And the chunk-reset design already costs most of the
copying design's infrastructure, for one row instead of two.

### The last datum: the copy is not implementable here (2026-11-30)

A scavenger must write a new box address back into the field that holds the old
one. `Trace`'s visitor is `&mut dyn FnMut(GcAny)` — it is handed the child by
value, never the address of the slot — so relocation needs either a second,
mutable trace surface or a different visitor signature. There are **178
`impl Trace for` across 32 files**, so that is not an API to add: it is a rework
of the trace abstraction itself, on the crate's most correctness-critical path,
with `--gc-stress` and `--gc-verify` as the only net. The one alternative that
avoids the 178 impls is a conservative rewrite of payload bytes on the heap,
which can corrupt an integer or a double that happens to decode as a box
address — unacceptable in an engine whose rooting model is explicitly precise.

Decision: **the scavenge is closed.** It is not that the win is too small
(§1-2); it is that the mechanism the win requires cannot be built on this
trace shape at a cost this project should pay. What would reopen it is a change
of trace design — a slot-passing visitor (`&mut` per edge) adopted for reasons
of its own — after which the analysis above (survival rates, the byte model,
the teardown share, the flush cadence, the spill net) is the ready-made
design. Nothing else in this document is invalidated by that; §§5-6 are the
tasks a future attempt starts from.

### What is *not* closed

`splay`'s promotion diagnosis (`.notes/perf.md`) stands on its own: the young
survivors are the live tree, the old-gen dead weight is the removed nodes, and
the latch that suppresses the reclaim is a deliberate trade on a latency-scored
row. The nursery knee at 32 k, the allocation-paced compiled safepoint and the
32 k default all landed and are independent of this plan.

## 3. `splay` is the row this does not help

`splay` is where the investigation started, and 81% of its cohort survives
(it is the live tree, see `.notes/perf.md`). Copying 27 k x 270 B is ~7.3 MB
read plus ~7.3 MB written back, i.e. ~2.4 ms against the 1.44 ms it costs
today: a ~0.3 s regression on a 3.55 s process, and a ~9% worse
`SplayLatency`.

Do not let that veto the design and do not use `splay` to justify it. The
metric is the suite gmean and the rule in §2 is what decides. `splay` should be
the *regression guard*: the design is acceptable only if `splay` stays within a
few percent, which the pinning cut in §6 Phase 2 is what protects.

## 4. What has diverged from `engine-redesign.md` §2

The plan of record assumes a plain bump arena. What landed since:

- **Size-classed free lists.** `Heap::free: [Vec<usize>; FREE_CLASSES]` (256
  classes, rounded 16 B) is consulted by `Gc::new` *before* the bump, so a young
  box usually lands in a slot recycled from an old dead box. A scavenge needs
  young allocation to ignore that list — and then the list has no consumer left,
  because every allocation is young. So from-space recycling *is* the free list,
  which is why suspending reuse without the scavenge is unbounded growth (§6,
  Phase 1's tombstone).
- **`FLAG_YOUNG` is authoritative**, not derived from an address range
  (`heap.rs`, the flag's comment says an address range cannot stand in for it
  because promotion is in place). Under copying, young is "in from-space or
  to-space", which is an address range again — the flag can stay, but
  `is_young` and the write barrier's young test must agree with the range, and
  the debug young drain must not disagree with either.
- **Chunks are 1 MB and are never freed** (`ARENA_CHUNK_SIZE`), and
  `arena_low/arena_high` only widen. Two semi-spaces of ~16 MB are 32 extra
  chunks; the range checks and `push_chunk` ordering need them registered.
- **The conservative stack scan is an open-addressed `young_table`** over the
  cohort's addresses (`scan_stack_young`, built per minor). A forwarding pointer
  has to be readable for every address the scan finds.
- **Weak handling runs a scan-free mark** (`resolve_precise_ephemerons`) over the
  young cohort and then compacts the entries. Under copying, a weak entry's key
  slot must be forwarded or pinned before compaction reads it.
- **The sweep runs payload destructors** (`vtable.drop`) and feeds the dead-id
  queues (`Function`, wrappers) that `reap_dead_functions` drains. A scavenge
  that drops a whole semi-space skips both, so it must either walk the dead set
  or keep a teardown list of its own. §5 risk 2 measures how large that list is
  and gives the design; it is the constraint that decides how much of §2's win
  survives.

## 5. Risks

1. **A conservative stack word is rewritten, corrupting a non-pointer.** Today
   a word that happens to equal a cohort address only marks a box; under copying
   it would be overwritten with a forwarding address, turning a number into a
   pointer. This is the correctness reason Phase 2 pins instead of forwarding
   stack-named boxes. The cost of pinning is a small in-place sweep of the
   pinned set, which is a handful of boxes in every measured row.
2. **Payload destructors and dead-id queues — measured, resolvable.** A dropped
   semi-space must still run `drop_in_place` on every dead payload that owns
   Rust-heap storage, and enqueue the dead function ids. A tally of the minor's
   dead set by box type (`vtable.name`, 2026-11-30) shows the mass is a type
   that already opts out of the drop:

   | row | dead (run) | dominant type | still needs the drop | share |
   |---|---|---|---|---|
   | raytrace | 10.37 M | JsObject 7.77 M (75%) | ArgumentsSlots 2.59 M | 25% |
   | earley-boyer | 7.90 M | JsObject 6.68 M (85%) | EnvRecord 498 k, ArgumentsSlots 397 k, Function 222 k | 11% |
   | navier-stokes | 1.96 M | JsString 1.96 M (99.9%) | JsString's owning variants | ~100% |

   `JsObject` is `DROP_MAY_RELEASE = false` and `drop_releases_heap()` answers
   false for an ordinary object with no spilled storage, so the 75-85% mass is
   already dropped by *skipping* `drop_in_place` — dropping the region reclaims
   its slot and leaks nothing. The rest needs a visit, and the design that works
   is the one the existing predicate already implies, split in two: append to a
   per-region teardown list at allocation when `T::DROP_MAY_RELEASE` (a
   compile-time constant, so free), and append on the event that acquires
   storage for the types that opt out (`JsObject`'s spill of `properties`,
   `private_elements`, the key index, or a non-ordinary `kind`). The scavenge
   drains that list and drops the region; the visit count is the "share" column.

   The cost is the audit — a missed registration site leaks, so each needs a
   test (`drop_releases_heap_tracks_owned_storage` is the model). Separately,
   `JsString` keeps the default `DROP_MAY_RELEASE = true`, and opting it out is
   **a measured null**: the predicate is the same enum match the derived drop
   already performs, so it swaps one trivial call for another. `navier-stokes`'
   minor pause did not move (464/486 us before against 414/507 after,
   overlapping). The constant only pays where the drop glue does real per-box
   work — `JsObject` won because its drop is a chain of empty checks, not a
   match on five variants. Do not repeat this one expecting the same result.
3. **Address stability — resolved: the JIT is already move-compatible.** The
   worry was that compiled frames keep box addresses where a scavenge can
   neither update nor find them. The value model
   (`.notes/register-tier-plan.md` §2) says otherwise:

   - The compiled operand stack **is** `Vm::stack` (`run_jit_leaf` resizes it and
     bakes the segment base into the frame), and `frame_get` serves slots from
     either that segment (`leaf_frame_base`, `nested_frame`) or the `Vm`'s own
     inline `frame` array — all of it traced, so the collector both sees those
     `Value`s and can rewrite them.
   - The optimizing tier refuses to promote a heap-typed frame slot to an SSA
     value (`non_heap_slots` in `opt/pass/mem2reg.rs`); every use reloads from
     the slot. So no heap reference is held in a register across a safepoint.
   - Everything else that names a box — Rust locals, `JitCallContext` fields,
     helpers' buffers, and register spills — is visible only to the conservative
     stack scan. That is why pinning (risk 1) is the enabling rule rather than a
     workaround: a pinned box keeps the address the stale copy holds.
   - The only address-keyed cache is `LeafCallRecord::callee_payload` ("the box
     address >> 4"), already cleared by `gc_safepoint` when
     `take_swept_since_check() > 0`. A scavenge must add its *moved* count to
     that counter; it costs nothing new, because a minor that frees anything
     already flushes at the same cadence.
   - Of the side tables, only `stack_traces` is keyed by address
     (`HashMap<usize, Vec<StackFrame>>`). It needs forwarding or an id key. The
     weak tables, `dataview_data`, `array_iter_data` and the IC value cells are
     id-keyed and/or traced, so the scavenge rewrites the `Value`s they hold.

   **The verification was run (2026-11-30), and it changes the conclusion.**
   `SLAG_TRACE=live` shows the refusal policy does *not* remove heap-typed
   values from the across-call set: `raytrace`'s main body carries 44-47 of them
   at every call (they are `Type::Unknown` frame loads). They are in traced
   slots — that is why `--gc-stress` is exact — but the *SSA copy* spans the
   call, and the register allocator may keep it in a callee-saved register,
   which the conservative scan cannot see and therefore cannot pin. A moved box
   could still leave a stale copy.

   The net already exists: `SLAG_STACKMAPS=1` spills the whole root set into
   ordinary stack slots at every safepoint (`opt_lower::lower`, slices 1-3),
   and a stack slot *is* visible to the conservative scan — so with pinning as
   the consumer, the `rsp` problem that blocks slice 4 (a *precise* walk needs
   the SP base) never arises. Cost of leaving it on, alternating: `raytrace`
   423/423 -> 407/408 (-3.7%), `earley-boyer` 430/439 -> 438/437 (noise),
   `deltablue` too noisy at two samples to read.

   Phase 2 therefore runs with the spill net on. Narrowing the set (stop
   reporting `Unknown` for a frame load, which is a typer cut) is how the few
   percent are bought back, and it is separate work.
4. **Pinned-set bookkeeping.** From-space cannot be dropped while any box in it
   is pinned; the scavenge becomes copy-mostly plus a partial sweep, and the
   bookkeeping must be exact or the pinned boxes are freed on the next swap.

## 6. Phases

**Phase 0 — done.** §2. Bytes, not spread; the rule is `d > 50%`.

**Phase 1 — removed; folded into Phase 2.** The original step allocated young
boxes from a reserved region with the collector unchanged, and it cannot work
alone. `Heap::alloc` has a single bump cursor (`chunks.last()`), so young
allocations already land in the newest chunks — the only scatter is free-list
reuse. Suspending that reuse for young boxes is unbounded growth (~10 MB of new
chunks per minor, ~3 GB on `raytrace`) until something reclaims from-space; with
reuse left on, a "reserved region" promotes its own survivors in place and so
*becomes* the arena, leaving nothing to reserve it from. §2 had already said
placement is not the lever; this is why the region cannot be introduced ahead of
the evacuation. The two are one cut.

**Phase 2 — the scavenge: closed.** Its first commit would be the relocation
surface, and §2's last datum is that the surface is 178 `impl Trace` blocks. Kept
below as the specification a future attempt starts from, not as work to schedule:

a scavenger must write a new address back into the field that holds a box, and
`Trace`'s visitor is `&mut dyn FnMut(GcAny)` — it receives the child by value and
never the address of the slot. Then:

1. The teardown list (§5 risk 2), which bounds the destructor work to the owning
   share — the thing that lets the new collector skip the dead.
2. The copy-out: survivors forwarded to to-space; a box named by a conservative
   stack word pinned and handled by a small in-place sweep; from-space dropped.
3. `stack_traces` forwarded, and the moved count added to
   `take_swept_since_check` so `gc_safepoint` clears the leaf records.
4. The spill net on (`SLAG_STACKMAPS`) until the live set is narrowed (risk 3).

Weak structures force the mark-sweep minor for that collection until Phase 3.
Exit: every row green under `--gc-stress` and `--gc-verify`, `splay` within a few
percent of today, and `raytrace`/`earley-boyer` minor totals down by three
quarters or more. `navier-stokes` is expected *not* to move — its dead set is the
teardown set.

**Phase 3 — weak and finalization under scavenge**, so the fallback in Phase 2
can go.

**Phase 4 — tenuring policy and sizing.** Age-based promotion, nursery sizing
against the 32 k knee, and the free-list policy for old allocations.

## 7. What would make us stop

- The spill net cannot stay on: if its few percent cannot be bought back by
  narrowing the live set, the scavenge pays for move-safety on every row it
  helps. (The live values are `Unknown` frame loads, so narrowing is a typer
  cut, not a collector one.)
- The teardown share turns out higher than §5 risk 2's table on the rows that
  matter: the estimate assumes a visited box costs what any other box does, and
  if the teardown list's boxes are the large ones the saving largely evaporates.
- Phase 2 moves the pause but something else (the JIT cache flush, the weak
  fallback) adds it back on the same rows.
- Any row regresses under `--gc-stress` or `--gc-verify` in a way that needs a
  per-row fallback: a collector with a per-row fallback is two collectors to
  maintain and should be reconsidered as a whole.
