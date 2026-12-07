---
name: slag-scaling-defects
description: Load when a conformance or stress fixture times out, OOMs, or grows memory without bound — `staging/sm` stress fixtures, a `sweep` hang, a heap that only a `$262.gc()` shrinks, or a per-item cost (KB/block, ms/op) that does not scale linearly. Covers the measure-the-slope procedure, the census of defects already found (dead steps per empty block, insertion-sort TypedArray sort, linear-scan weak tables, pass-per-level ephemeron fixpoint, unbounded source-keyed caches), the registrations trap that breaks a linearized ephemeron fixpoint silently, telling GC pacing from retention, and the pristine-binary bisect that isolates which change broke it.
---

# Slag scaling defects

A fixture that fails on a deadline or a memory cap is not "too slow" — it is a
missing bound somewhere, and it is usually a data structure chosen for one
operation's convenience. Two `staging/sm` fixtures and one OOM were all of
this shape, and all three fell to the same procedure.

Do not raise the deadline. The `.rules` hard rule is 15 s, and a `hang` under
it is the real result.

## Measure the slope before reading any code

A per-item cost tells you which of the three shapes a defect is:

- **Flat per item** as the item count doubles (KB/block, ms/op) — linear, so
  the cost is in the item itself, not in an interaction between items.
- **×2 per doubling** — the algorithm is fine and the constant is large.
- **×4 per doubling** — quadratic; there is a linear scan, a pass per level, or
  a per-item full re-scan behind it.

Fork the engine and take `ru_maxrss` from `os.wait4` for peak RSS, and print
`Date.now()` deltas from the script to split the phases (build / collect /
read). `--test262-object` gives the script `$262.gc()` so a phase boundary can
be forced. Probe scripts live in `scratch/` (gitignored) and are not part of
the tree.

Real numbers from this procedure: 1.22 KB resident per *empty block* of a
2^21-block program; 33 s to sort one 262 144-element `Int16Array`; 25.9 s to
build a 100 000-entry `WeakMap`, 84 s for one collection, 12.4 s to walk it.

## Off-arena payload is invisible to the arena byte counter

`Heap::allocated_bytes` counts boxes in the arena. A dense array's element
buffer (`ArraySlots`' `Vec<Value>`) and a string's `Arc<[u16]>` live on the Rust
heap, so a loop that allocates and discards them keeps its box count and arena
bytes low and **no collection trigger fires**. The tell is `--gc-trace` showing
an arena of tens of MB beside GBs of RSS, and a `SLAG_MEM_STATS` breakdown
(`Heap::payload_breakdown`, `Heap::string_histogram`, printed at
`--max-old-space` termination) naming the box type.

Three instances, three fixes, each a bound on a quantity one trigger now reads:

- **`Sliced` strings copied their whole parent** (`typescript`, ~30 GB). Fixed in
  `slag-strings` (copy only the window).
- **Dead dense-array buffers accumulated** (a 2 000 x 100 000-element loop:
  1.6 GB dead). Fixed by an O(1) `ArraySlots` payload account that a **minor** is
  paced on (net growth since the last collection, `NURSERY_BYTES * minor_growth`,
  seam `SLAG_PAYLOAD_PACING`). See `.notes/payload-pacing.md`.
- The account is per-thread and adjusted from `Drop` on purpose: a payload's
  `Drop` runs during a sweep with `&mut Heap` borrowed, so it must not touch the
  heap state (`with_state` asserts that).

## Retention is not pacing

Before concluding "leak", force a major collection periodically from the
script (`$262.gc()` every few thousand iterations) and re-measure. If the peak
collapses, the memory is collectible and the peak was garbage accumulating
between collections — `new Function` at 200 000 distinct sources went from
537 MB to 159 MB when the real retention was fixed, and to 35 MB with a major
every 5 000 iterations. Only the first number is a bug.

The converse test: memory that survives a major and keeps growing with the
item count is retained. Then find the owner, and check whether the owner is a
cache keyed by something unbounded (source text, an `Rc` address, a node
address).

### The major level is a growth factor, never a boolean latch

`note_collection(swept)` used to set `MAJOR_DISABLED` when a major swept
nothing, and only a script or job boundary cleared it. A major that ran while
the heap was still young latched the level off for the whole script, and
everything promoted afterwards accumulated until the teardown major. Octane
`splay` climbed to 3.3 GB that way, but the fatal case is a suite that runs in
**one script**: `v8-v7` reached its first major on an 8.7k-box heap, swept
nothing, and then ran **1 major against 689 minors** while `live` passed
3.1 M boxes and RSS passed 4 GB. The tell is `--gc-trace`'s `majors=1` with
`swept=0` beside hundreds of minors — not a growing `live` on its own.

A boolean is the bug. The level is now a bounded **growth factor**: `2x` the
post-major live count normally, `4x` after a sweep that freed nothing. It
still skips the pointless mark on a genuinely growing live set, but the heap
cannot exceed the multiple. Measured on the same session: `v8-v7` 343 -> 366
score, 4.4 -> 2.4 GB, 179 -> 149 s; `earley-boyer` 429 -> 498 and
1.7 GB -> 123 MB. The cost is a latency-scored row whose 1 s samples now
contain full-heap marks that the latch deferred to teardown (standalone
`splay` 2 600 -> 1 100 score, though wall time and peak both improve). That
trade is real; an unbounded heap on a long run is not.

If you re-tune the factor, measure the reported score *and* the peak. A tighter
factor buys memory with in-window pauses; a looser one buys score with memory
until the machine swaps.

**The minor level is the same defect.** `MINOR_DISABLED` was a boolean latch set
by a minor that swept nothing (a cohort that was entirely live). One such minor
turned the level off for the rest of the script, so the cohort grew until a
major happened to drain it. The safe-point pacing probes caught it: 2 minors
over 100k allocations, then a *different* probe failed its count once the budget
was byte-based. It is now `MINOR_GROWTH`, a cohort multiple that doubles after
an empty minor up to 8 and resets on one that reclaimed. The tell is the same:
`swept=0` on a minor followed by very few later minors.

## Isolate with a pristine binary

When several changes are in flight, `git stash push -- <paths>` and rebuild, or
revert one file (`git checkout HEAD -- crates/crux/src/heap.rs`) and rebuild.
Both are ~1 minute for `-p cli` with the shared target dir, and either
answers "was it me?" exactly. This is what turned a chain-truncation into "the
ephemeron worklist", after the chain probe disagreed with a pristine run.

## The census

Each of these was a missing bound, each is fixed, and each has a guard:

- **Dead steps per empty block.** `StmtKind::Block` used to emit
  `ListBegin; EnterBlock; LeaveBlock; ListEnd` for `{}`. None of the four is
  observable for an empty block (`ListEnd` restores the pair `ListBegin`
  saved, and nothing inside can read the scope or `return` past it).
  `compile_statement` emits nothing now.
- **`TypedArray.prototype.sort` was an insertion sort.** O(n²), 33 s for
  262 144 elements. A comparator that throws does *not* require insertion
  sort: `stable_sort_by` (the array built-ins' merge sort, in
  `builtins/array.rs`) returns on the first failing comparison, so no later
  comparison runs, which is the whole of the spec's requirement. It is
  `pub(crate)` for exactly this reuse.
- **A `WeakMap` was a `Vec` scanned linearly.** See `slag-weak-tables`.
- **The ephemeron fixpoint was a pass per level.** See below.
- **`EVAL_PARSE_CACHE` and `AgentRoots::script_bodies` were unbounded and
  keyed by the exact source text.** An eval loop that builds a new string each
  iteration gains nothing from them (every lookup misses) yet pins an AST and
  a compiled body per iteration. Bounded by `script::CACHED_SOURCES` (64
  entries) and `script::MAX_CACHED_SOURCE` (1 MiB of source);
  `script::cache_source_entry` is the insert that enforces both.
- **`FUNCTION_BODY_CACHE` and `PARAMS_CACHE` pinned a one-shot body.** A
  `new Function` AST is built per call and dropped, so those site caches can
  never answer for it — but an entry pins the body, the param slice and the
  assembled source, and the pinned body keeps its `compiled_bodies` entry
  alive. `instantiate_function_from_source` (CreateDynamicFunction and the
  snapshot restore) now builds the `Rc`s directly instead of going through the
  caches. Both caches assume a body is *never* dropped — that is what makes
  its address a sound key — so do not "fix" them by bounding them.

## Making the ephemeron fixpoint linear

`WeakMap`/`WeakSet` values are reachable only while their key is: the entries
are registered as ephemeron edges (`note_ephemeron` → `EPHEMERONS`, a
thread-local `Vec<(GcAny, GcAny)>` in `crates/crux/src/heap.rs`), and a
fixpoint promotes value → mark → its children → more keys. The original
implementation made one pass per level, so a `WeakMap` used as a linked list
cost O(edges × depth): 84 s for a 100 000-deep chain.

A worklist makes it O(edges + boxes promoted): group the edges by key address,
promote the values of every marked key, and re-examine only the keys that the
promotion marked. `resolve_ephemerons` (mark bits),
`resolve_precise_ephemerons` (the GC-4 `AddrSet`), and the minor's
`mark_young` (whose reachability rule is `is_marked() || !is_young()`) all have
this shape.

**The trap: a fixpoint must copy the registrations, never take them.** One
major collection runs *two* fixpoints. The GC-4 precise pass resolves the edges
against its own mark set, then the conservative pass resolves the same edges
against the mark bits. A `std::mem::take` in the first one leaves the second
with no edges, so nothing is promoted, the chain is never marked past the
first level, and the weak compaction then keeps entries whose values were
swept. The symptom is a chain that stops partway (`has()` false for a key a
linear scan still finds — the tell is a *dangling* `Value` whose slot was
reused, so `key_word` reads the new object's id) while **every existing
fixture still passes**, because the fixture that would catch it is excluded by
its own timeout. `ephemeron_edges()` copies for that reason; only the caller
clears the list, after the last fixpoint.

The minor keeps its own registrations until its sweep, and the retained-box
re-run needs them again, so "clear when you are done" means "after the last
fixpoint that can read them", never "when you finish consuming".

## Guards

A scaling fix gets a test that fails on the *shape*, not on a clock:

- `a_weak_map_chain_survives_a_collection` — a 5 000-link `WeakMap` chain,
  two collections, then a walk that must still see all 5 001 objects. It is
  the chain shape (not the speed) that pins the registrations rule.
- `evaluating_distinct_sources_keeps_the_caches_bounded`,
  `dynamic_functions_do_not_pin_their_bodies`,
  `the_compiled_body_table_reclaims_bodies_that_are_gone`.

Prefer asserting a count or an invariant over elapsed time. A timing assertion
is a flake; a count (entries, links, live bodies) is not.

## A compiled loop paced its collections on iterations, not allocations (fixed 2026-11-30)

A safe point that exists is not a safe point that runs. Both tiers emitted
their poll at every loop header, but the poll's *gate* was a per-run iteration
countdown (`JitCallContext::gc_ticks`, reseeded at every body entry), while the
interpreter reads the heap's global allocation counter at every back edge. A
compiled body therefore only asked the heap after 1024 iterations of one call.

The tell is the fixture shape, not the collection count: a loop entered many
times with **fewer than the interval's iterations per entry** never asks.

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

Run any suspect fixture under `--gc-trace` in the three modes (default,
`SLAG_OPT=0`, `--jitless`) and compare `collections=` and the per-minor `young`.
Before the fix this script gave 40 minors averaging 3.8 ms at 100 k young for
both compiled tiers and 787 minors averaging 93 µs at 5 120 young interpreted;
after it every mode agrees. `--nursery-threshold` will not move a divergence —
the quantity that is wrong is *how often the heap is asked*, not the size it is
asked at.

Two traps in the diagnosis, both hit once:

- **A `collections=2` fixture may allocate nothing.** `for (var i = 0; i < 20000; i++) { var o = { a: i + k }; n += o.a; }` reported
  2 collections under the optimizing tier and looked like a missing poll. That
  tier scalar-replaces the object; its CLIF carried the probe the whole time.
  Confirm an allocation actually happens (an escape: `keep.push`, a return, a
  global store) before reading the count as a signal.
- **A compiled and an interpreted lane can diverge because their loop shapes
  differ**, not because one lane lacks an emitter.

Distinguish it from a retention defect: here the boxes *are* garbage, and the
heap holds them because no collection ran, not because a root kept them.

A related pacing trap found in the same session: **`--nursery-threshold` is
inert above ~11 k** (fixed 2026-11-30). `young_dominated`'s baseline is
`2 x last_collected_live`, which only a *major* re-derives, and a major whose
sweep freed nothing is disabled until the next script boundary — so a frozen
early baseline pinned the minor cadence regardless of the flag. The trigger is
now floored at the configured threshold. If it ever regresses, diagnose it by
setting the flag absurdly high (524 288) and reading `young=` from the
`--gc-trace` records: a cohort that still fires at ~11 k means the trigger is
not the threshold. Do not conclude "the threshold is wrong" from a collection
count alone.

## Related

`slag-weak-tables` for the weak-collection storage and tracing rules;
`slag-perf-measurement` for A/B-ing a change's wall clock;
`slag-gc-rooting` for values held in Rust locals across a collection.
