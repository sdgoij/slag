# Octane baseline dashboard + where the gap actually is

Captured this session with `scratch/baseline_octane.py --rounds 3` (slag, min of
3) and `node -e "globalThis.print=…; require('./<row>.js')"` (node v24, min of
3). Higher score = faster. Re-run both in the same session before comparing —
the stale-table trap applies here as much as anywhere.

## The dashboard

| row | slag | node | node/slag | jit | jitless | jit/jitless |
|---|---|---|---|---|---|---|
| richards | 676 | 54 718 | 81x | 689 | 243 | **2.84** |
| deltablue | 632 | 147 212 | 233x | 646 | 282 | **2.29** |
| crypto | 2167 | 60 795 | 28x | 2203 | 336 | **6.56** |
| splay | 3346 | 68 096 | 20x | 3222 | 3149 | **1.02** |
| raytrace | 395 | 111 590 | 282x | 401 | 344 | **1.17** |
| earley-boyer | 555 | 112 130 | 202x | 553 | 434 | **1.27** |
| regexp | 41 | 14 078 | 343x | 41 | 32 | **1.28** |
| navier-stokes | 7095 | 62 648 | 8.8x | 6439 | 98 | **66.0** |
| geomean | 816 | ~66 000 | ~81x | | | |

`jit/jitless` is the score ratio of `slag.exe <row>` vs `slag.exe --jitless
<row>`: how much the JIT actually buys. A row at ~1.0 is a row where the JIT is
compiled but delivers nothing.

## The finding that redirects the work

**Four of eight rows are JIT-dead** (`jit/jitless` 1.0-1.3): splay, raytrace,
earley-boyer, regexp. Those four are also the worst node ratios (20x, 282x,
202x, 343x). The JIT is not the bottleneck on them — it is barely helping at
all.

`JIT_HELPER_STATS` says why. The hot work is **object/array construction,
argument building, and property writes**, all through helpers the compiled code
cannot speed up (the same Rust the interpreter runs, so jit ~= jitless by
construction):

- **splay**: `ObjectFast` 2.0M, `SetMemberSlot` 1.8M, `ArrayFast` 1.0M,
  `ArgsPush` 334k, `Construct` 167k — allocation + property writes per op.
- **raytrace**: `ArgsPush` 6.1M, `Construct` 2.5M — `new Vector(...)` per ray.
- **earley-boyer**: `Construct` 9.4M — object creation dominates.

The call lane is real but secondary: richards (2.84x jit/jitless) and deltablue
(2.29x) do benefit from the JIT, and they are call/object-heavy. But the four
rows that the JIT cannot touch are the ones dragging the geomean, and they are
allocation/construct/args-bound, **not** call-bound.

regexp is its own thing: the time is in the Rust regex engine, identical under
`--jitless`, so the 343x is a regex-engine gap, not a JIT one.

## What was tried and came back negative

The first proposed lever was the fixed-arity construct/args path (fuse
`ArgsBase; ArgsPush*; Construct` so the argument vector disappears). It is
already implemented: the opt tier lifts that run to `Op::ConstructArgs` (no
vector). Forcing raytrace onto the opt tier (`SLAG_TIER_GATE=0`) does engage it
and drops the helper traffic hard:

| helper | per-step | opt tier |
|---|---|---|
| `ArgsPush` (58) | 6.1M | 2.3k |
| `ConstructArgs` (154) | 0 | 2.46M |
| `AssignMemberName` (35) | 7.5M | 29 |
| `GetMemberName` (13) | 2.9M | (inlined) |

~18M helper calls/run vanish — and the interleaved score does not move:
`raytrace` per-step 362/394/396 vs opt 372/392/397. So **helper-call elimination
is net-neutral on this row.** The overhead of a helper call is small (the
context-read seam measured ~1.5 ns), and ~18M of them is a few percent; what
dominates is the *work inside* each operation — young-gen allocation and the
property-shape machinery a `this.x = v` or `new Vector(...)` runs — which the opt
tier still executes (the member-write inline is a shape-checked store, not a
free bump write).

This is the same lesson as the context-read cut: **count the helper's cost, not
its count.** Cutting the wrong helper bill reaches nothing.

## Two more hypotheses, measured and falsified

- **GC pauses.** `--gc-trace` looked alarming on raytrace (323 minors at
  ~1.5 ms each). But the minor+major pause total is ~480 ms against a ~7.7 s
  wall time — **~6%**, not the cost. Always divide the pause total by the wall
  time before acting on a `--gc-trace` that looks bad.
- **Helper-call elimination.** See the fused-construct A/B above: removing ~18M
  helper calls left the score unchanged.

What is left is the plain work of the loop body — object/arithmetic execution —
and that gap (~277x on raytrace) is not localised by helper counts, GC pause, or
score ratios. The next step is a **sampling profile of the hot compiled code**
(e.g. `perf`/ETW or a manual sampling build), not more census runs. Until a
profile names a concrete site, do not start another helper or tier cut — both
have now been measured neutral.

## Revised lever order (supersedes both earlier plans)

1. **Profile raytrace/earley with a sampler** to find where the ~7 s actually
   goes. Do this before any further JIT or GC work; two high-confidence
   hypotheses already failed on measurement.
2. **Call lane** — still real for richards/deltablue (jit/jitless 2.8x/2.3x);
   diagnosis in `.notes/call-lane-diagnosis.md`.
3. **regexp engine** — separate Rust subsystem, mode-independent.

Do **not** judge a change on the geomean alone: navier-stokes is 66x jit/jitless
and will swamp a row that did not move. Look at the jit/jitless column to see
whether a change reached the JIT-dead rows at all, and at helper *cost* not count.
