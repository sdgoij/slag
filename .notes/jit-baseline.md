# JIT baseline dashboard (S0)

The "before" snapshot the redesign in `.notes/jit-specialization.md` is judged
against. Produced by `tools/corpus/coverage.py`, which runs one row per process
with `SLAG_JIT_COVERAGE=1` (compiled-body coverage) and, in a separate run,
`JIT_HELPER_STATS=1` (the helper histogram), so the timing column is not
inflated by the helper counters.

Captured 2026-12-06, one Windows host, node 24.12, release build. This is a
snapshot, not an A/B: a redesign cut must still clear the same-session,
interleaved, min-of-N protocol before it is believed. What this table fixes is
the *metrics* and their baseline values.

```sh
cargo build --release -p cli
python tools/corpus/coverage.py                    # 83-row corpus
python tools/corpus/coverage.py --scripts javascript-zoo/bench \
    --files richards.js,deltablue.js,crypto.js,raytrace.js,earley-boyer.js,regexp.js,splay.js,navier-stokes.js
```

## Octane

| script | slag | node | gap | bodies | loop | never | cold | entries | helpers |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| richards.js | 700 | 59 809 | 85x | 36 | 7 | 2 | **22** | 535 025 | 26.1 M |
| deltablue.js | 560 | 156 343 | 279x | 66 | 14 | 1 | 2 | 1 261 771 | 24.7 M |
| crypto.js | 712 | 62 662 | 88x | 58 | 26 | 1 | 2 | 1 358 234 | **159.1 M** |
| raytrace.js | 380 | 113 144 | 298x | 43 | 6 | 1 | 1 | 2 473 373 | 24.9 M |
| earley-boyer.js | 472 | 114 315 | 242x | 82 | 41 | 1 | 1 | 19 342 017 | **127.7 M** |
| regexp.js | 37.7 | 15 319 | 406x | 21 | 17 | 2 | 3 | 43 604 | 11.9 M |
| splay.js | 3 539 | 72 226 | 20x | 23 | 12 | 5 | 6 | 346 505 | 14.8 M |
| navier-stokes.js | 7 625 | 65 296 | 8.6x | 21 | 11 | 2 | 13 | 2 037 | 0.54 M |

- **`never` / `cold`**: compiled bodies with 0 / ≤1 *dispatched* entries. The
  dispatch count under-counts a body reached only by a self/direct compiled
  call, so treat these as lower bounds. Even so: richards compiles 36 bodies and
  22 are entered at most once; navier-stokes 13 of 21; splay 6 of 23. That is
  the measured form of "code is compiled and never executed".
- **`helpers`**: the total helper calls in the run. crypto (159 M) and
  earley-boyer (128 M) are the extreme; navier-stokes (0.54 M) is the one row
  whose cost is the compiled loop itself. At ~12 ns a helper call, 159 M in a
  ~2 s process is a large share of the run before any JavaScript arithmetic.
- **`entries`** is a lower bound on compiled activations (see above); the
  per-row `helpers / entries` is only usable as an ordinal.

Profile shares from the `prof` build (`SLAG_SAMPLE`), same session, for the
rows where the sampler completes:

| row | JIT native | JIT helpers | interpreter | Cranelift | object | string/hash |
|---|---:|---:|---:|---:|---:|---:|
| DeltaBlue | 34.9% | 24.3% | 7.1% | ~10% | 3.8% | 2% |
| RayTrace | 27.9% | 3.9% | 14.0% | ~7% | 15.1% | 3.9% |
| EarleyBoyer | 13.4% | 8.1% | 14.6% | ~6% | 9.0% | ~20% |

Generated code is 13-35% of these runs. The rest is the runtime the JIT failed
to specialize.

## Corpus (83 rows, `tools/corpus/coverage.py`)

Totals: 125 compiled bodies, 1 never entered, 2 cold, 15 568 `bench()` calls,
247.5 M helper calls, **15 899 helpers per `bench()` call**.

| family | n | mean gap | helpers/call | bodies | never | cold |
|---|---:|---:|---:|---:|---:|---:|
| app | 1 | 2.92 | 18 908 | 16 | 1 | 2 |
| arrays | 6 | 7.35 | 44 307 | 6 | 0 | 0 |
| builtins | 7 | 6.41 | 334 380 | 10 | 0 | 0 |
| calls | 7 | 7.20 | **1 304 741** | 15 | 0 | 0 |
| control | 5 | 12.54 | 372 436 | 6 | 0 | 0 |
| globals | 4 | 2.17 | 855 | 5 | 0 | 0 |
| language | 3 | 4.93 | **2 307 374** | 12 | 0 | 0 |
| objects | 7 | 6.13 | 144 806 | 7 | 0 | 0 |
| opcost | 38 | 10.05 | 84 122 | 43 | 0 | 0 |
| strings | 5 | 9.04 | 476 469 | 5 | 0 | 0 |

The corpus rows are short loops, so each compiles one warm body and the cold
count is ~0; the corpus is a *helper-rate* baseline, not a coverage one. `calls`
(1.3 M/call) and the amplified `language` fixtures (2.3 M/call) are the
heaviest per-iteration helper traffic; `globals` (855/call) is the lightest,
consistent with the global-cell work.

## The numbers the redesign has to move

1. **helpers per `bench()` call, corpus-wide** — 15 899. Target: an order of
   magnitude down. The member/call ICs (S1/S3) are the cuts that move it.
2. **cold compiled bodies on the Octane rows** — richards 22/36, navier 13/21,
   splay 6/23. Target: compile only when expected future work repays the
   compile (S5); a body that is entered once should stay interpreted.
3. **the gap to node** — 8.6x (navier, compiled-loop-bound) to 406x (regexp,
   helper/engine-bound). Target: first close the 20-300x call/object rows, then
   the regexp engine.
4. **JIT native share** — 13-35% today. A specializing JIT should raise it
   because the operations move out of Rust helpers into generated code.

Anything that does not move one of these four is not S1-S5.
