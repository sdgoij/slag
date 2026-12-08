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

## Revised lever order (supersedes the call-lane-first plan)

1. **Object construction + argument + property-write path** — `Construct`,
   `ArgsBase`/`ArgsPush`, `ObjectFast`, `ArrayFast`, `SetMemberSlot`. This is the
   common cause of splay/raytrace/earley (3 of the 4 JIT-dead rows) and also
   deltablue. The fused-construct-argument run already exists (see the
   `slag-jit` skill's "no deopt inside a fused construct run"); the question is
   whether the fused run can skip the `ArgsBase`/`ArgsPush` vector entirely for a
   fixed-arity `new Foo(a, b)` and whether `ObjectFast`/`ArrayFast` can inline
   young-gen bump allocation.
2. **Call lane** (richards, deltablue) — still worth it, but it moves fewer rows
   than the allocation path. The diagnosis stands (`.notes/call-lane-diagnosis.md`):
   feedback-driven inliner sees 0 call records for a statically-known local call;
   the fix is static callee resolution + specialization, gated on richards.
3. **regexp engine** — isolated, worst ratio, but a separate subsystem (Rust
   regex matching), not the JIT.

Do **not** judge a change on the geomean alone: navier-stokes is 66x jit/jitless
and will swamp a row that did not move. Look at the jit/jitless column to see
whether a change reached the JIT-dead rows at all.
