# The VM2 program: fallback coverage, then speed

- Date: 2026-12-16
- Status: Active
- Branch: `feature/vm2`
- Goal: make VM2 the faster interpreter on every measured row before it
  becomes the default. Admitting a fallback family to VM2 is a correctness
  milestone, not a performance win until a referee row says so.

## Referee protocol

- Same binary, same session, interleaved `default` vs `SLAG_VM=2`, `--jitless`,
  min of 3 alternating runs; compare checksums on every run.
- Rows: the six steady rows (`--suite steady`) plus the feature rows for the
  VM2 fallback families (`--suite features`): `plain-class`, `decorators`,
  `fields`, `plain-field`, `eval-hot`, `eval-direct`. All are run from one
  tracked command:
  `node tools/steady/run.js --bin target/release/slag.exe --suite all --compare-env SLAG_VM=2 --rounds 3 --mode jitless`.
- A slice that lands without a referee number must record "no perf delta
  measured" here; do not infer a win from conformance.

## Baseline, 2026-12-16

Steady rows, `target/release/slag.exe --jitless` (min of 3 interleaved):

| row | default ns/op | VM2 ns/op | VM2/default |
|---|---:|---:|---:|
| arith | 12.934 | 8.381 | 0.65 |
| prop_read | 2.724 | 1.915 | 0.70 |
| prop_write | 16.035 | 10.729 | 0.67 |
| call | 45.084 | 44.421 | 0.99 |
| array | 37.723 | 30.699 | 0.81 |
| string | 121.687 | 88.975 | 0.73 |

vs the 2026-12-14 record, arith/prop_read/prop_write improved slightly, array
and call are similar, and **string regressed from 47.31 to 88.975 ns/op on VM2**
(default stayed ~122 ns/op): a 1.88x VM2 regression against that record.

Feature rows (same binary, interleaved min of 3, `--jitless`):

| row | default ms | VM2 ms | default/VM2 | verdict |
|---|---:|---:|---:|---|
| `plain-class` (3M `new C().m(i)`) | 1173.0 | 3108.0 | 0.38x | VM2 2.65x slower |
| `decorators` (3M method loop, decorated class) | 1149.8 | 3013.5 | 0.38x | VM2 2.62x slower |
| `fields` (500k derived ctor with fields) | 2011.6 | 2304.3 | 0.87x | VM2 1.15x slower |
| `plain-field` (500k base ctor with a field) | 998.0 | 1569.5 | 0.64x | VM2 1.57x slower |
| `eval-hot` (10M loop + `var keep = eval`) | 138.4 | 84.4 | 1.64x | VM2 faster |
| `eval-direct` (10M loop + one top-level `eval`) | 7787.3 | 110.1 | 70.76x | VM2 faster (default is uncertified generic) |

The referee files live in `tools/steady/features/`; `run.js --compare-env`
measures A with `SLAG_VM` unset and B with `SLAG_VM=2` on the same binary,
interleaved, with checksums checked per row.

### P1 result, 2026-12-16

Same binary, `--suite features --compare-env SLAG_VM=2 --rounds 3 --mode
jitless`:

| row | default ns/op | VM2 ns/op | default/VM2 | prior |
|---|---:|---:|---:|---:|
| plain-class | 374.774 | 369.130 | 1.015 | 0.38x |
| decorators | 375.057 | 367.103 | 1.022 | 0.38x |
| fields | 4369.517 | 4110.684 | 1.063 | 0.87x |
| plain-field | 1940.590 | 1338.453 | 1.450 | 0.64x |
| eval-hot | 14.810 | 8.693 | 1.704 | 1.64x |
| eval-direct | 727.962 | 13.349 | 54.534 | 70.76x (noise) |

Steady rows (`--suite steady`, same flags): arith 8.568 ns/op (1.58x over
default), prop_read 2.111 (1.35x), prop_write 11.211 (1.48x), call 45.493
(1.04x), array 31.424 (1.28x), string 94.905 (1.32x). The `string` row was
still ~2x worse than the 2026-12-14 record, which became P2.

What fixed it: VM2 had disabled `GlobalCells` for any body chunk containing
a class (`chunk.classes.is_empty()`), so top-level scripts with classes lost
the global-value cell fast path outside the class scope; default retains
its script-global path. `GlobalCells` now records the frame entry environment
and only serves a cell/binding path while the current environment is
pointer-equal to it (class environments disable cells while active).
Base constructors with fields/private methods/decorator initializers now
use the VM2 construct fast path and run `InitializeInstanceElements` in
`new_op` before the constructor frame; derived constructors still initialize
through `SUPER_CALL`.

## P2 result, 2026-12-16

Root cause: the 2026-12-15 intrinsic-member-call rework changed `CALL_INTRINSIC`
from carrying its script flush table in the immediate to explicit
`SCRIPT_FLUSH`/`SCRIPT_RELOAD` ops around every call. That is correct but made
the steady `string` loop flush `s` and reload all three script slots on every
iteration, even when the call resolved to the matched `charCodeAt` intrinsic
and ran no user code. The executor still supports the imm-embedded table:
matched intrinsic calls stay sync-free, and a mismatch falls back to
`call_intrinsic_slow` which flushes and reloads synchronously. Restored the
compiler encoding (`intrinsic | site << 8 | (table + 1) << 16`), keeping the
explicit-op fallback when the flush table would exceed the 16-bit field.

Same binary, `--suite steady --compare-env SLAG_VM=2 --rounds 5 --mode
jitless` (host was noisy; spreads printed by the runner):

| row | default ns/op | VM2 ns/op | default/VM2 | VM2 prior |
|---|---:|---:|---:|---:|
| arith | 14.418 | 8.953 | 1.610 | 8.568 |
| prop_read | 3.095 | 2.258 | 1.371 | 2.111 |
| prop_write | 17.164 | 11.549 | 1.486 | 11.211 |
| call | 47.973 | 46.613 | 1.029 | 45.493 |
| array | 41.764 | 33.557 | 1.245 | 31.424 |
| string | 127.522 | 58.476 | 2.181 | 94.905 |

`string` improved 94.9 → 58.5 ns/op (1.62x) against the same-binary default.
The residual against the 2026-12-14 47.31 ns/op record is shared with `array`
and `call` (VM2-only drift of 15-24% while default stayed flat), i.e. hot-loop
layout growth from the fallback-family opcodes, not script sync; it stays
listed under the measurement gaps below.

Gates: runtime lib suite 1494 passed (new compile test pins the embedded flush
table); corpus differential 83 workloads, 0 mismatches; test262 under
`SLAG_VM=2`: full language 23726/23726, annexB 1086/1086; clippy -D warnings and
cargo fmt clean.

## P3 slice: default-derived constructors, 2026-12-16

`construct_fast_path` declined a synthesized default derived constructor
(`class D extends B {}`) because it has no VM2 template, so `new_op` used the
legacy construct path and ran the synthesized body there. `new_op` now runs
the spec synthesis directly: read the live super constructor from the
constructor's `[[Prototype]]`, `Construct` it with `new.target = D`, then run
`InitializeInstanceElements` for `D`. Instance field initializer closures were
a second cost: `initialize_instance_elements` calls them through
`vm2::call_with_vm2` -> `try_call_function`, which built a full VM2 stack,
frame and root guard for a constant body (~1 us per field). `try_call_function`
now takes the leaf lane (`try_leaf_call`) for `leaf_eligible` chunks, falling
through to the full setup on a miss.

New feature row `tools/steady/features/default-derived.js` (500k `new
Derived(i)` with one field). Same binary, `--suite features --compare-env
SLAG_VM=2 --rounds 3 --mode jitless`:

| row | default ns/op | VM2 ns/op | default/VM2 | prior |
|---|---:|---:|---:|---:|
| plain-class | 366.364 | 345.438 | 1.061 | 1.015 |
| decorators | 363.766 | 343.122 | 1.060 | 1.022 |
| fields | 3926.722 | 3450.148 | 1.138 | 1.063 |
| plain-field | 1870.019 | 1009.174 | 1.853 | 1.450 |
| default-derived | 1015.975 | 829.205 | 1.225 | new row |
| eval-hot | 13.889 | 8.572 | 1.620 | 1.704 |
| eval-direct | 768.447 | 11.866 | 64.762 | 54.534 (noise) |

Gates: runtime lib suite 1495 passed; corpus differential 83 workloads, 0
mismatches; test262 under `SLAG_VM=2`: language 23726/23726, built-ins
23821/23821, annexB 1086/1086; clippy -D warnings and cargo fmt clean.

## P3 slice: default base constructors, 2026-12-16

A class with no explicit constructor had its synthesized base constructor
compiled to a VM2 template and still pushed a full VM2 frame for every `new`.
`EcmaFunctionData.default_base` now marks it, and `new_op` synthesizes the
construct directly: create `this` with `new.target = C`, run
`InitializeInstanceElements` for `C`, return the object with no frame push.
Synthesized constructors also no longer re-create the empty body per default
class (`instantiate_default_base_constructor`).

Same binary, `--suite features --compare-env SLAG_VM=2 --rounds 3 --mode
jitless`:

| row | default ns/op | VM2 ns/op | default/VM2 | prior |
|---|---:|---:|---:|---:|
| plain-class | 359.909 | 280.674 | 1.282 | 1.061 |
| decorators | 357.959 | 278.899 | 1.283 | 1.060 |
| fields | 4060.673 | 3409.582 | 1.191 | 1.138 |
| plain-field | 1832.398 | 968.200 | 1.893 | 1.853 |
| default-derived | 1004.654 | 799.658 | 1.256 | 1.225 |
| eval-hot | 13.337 | 8.556 | 1.559 | 1.620 |
| eval-direct | 736.452 | 12.453 | 59.137 | 64.762 (noise) |

Gates: runtime lib suite 1496 passed; corpus differential 83 workloads, 0
mismatches; test262 under `SLAG_VM=2`: language 23726/23726, built-ins
23821/23821, annexB 1086/1086; clippy -D warnings and cargo fmt clean.

## Completed fallback slices (correctness first)

| slice | commit | conformance | perf referee |
|---|---|---|---|
| `super` property/method | `725af548` | green | not measured at landing |
| derived `super()` + construct | `df6d0365` | green | not measured at landing |
| Annex B functions | `fb53d2dd` | green | not measured at landing |
| `using` | `08bbbb92` | green | not measured at landing |
| `with` | `0d514092` | green | not measured at landing |
| decorators | `fed9d9b2` | green | current row is 2.62x slower than default |
| field/static initializer bodies | `b36d17fb` | green | current rows 1.15–1.57x slower than default |
| eval (script top-level + per-function fallback) | `abb6a79b` | green | current eval rows 1.64–70.8x faster than default fallback |

## Phase table

| # | Phase | Referee / kill | Status |
|---|---|---|---|
| P0 | Promote feature referee rows into tracked tooling; enforce a perf line on every VM2 slice | rows runnable from clean checkout; checksums stable | **done** (`tools/steady/features/`, `run.js --suite/--compare-env`) |
| P1 | Fix VM2 class/construct/method overhead | `plain-class`, `decorators`, `fields`, `plain-field`: default/VM2 ≥ 1.00 | **done** — all six feature rows ≥ 1.015; see P1 result below |
| P2 | Recover steady `string` and `call` layout drift | `string` back toward the 2026-12-14 47 ns/op record; `call` ≥ 1.00 | **done** — string 94.9 → 58.5 ns/op (2.18x default), call 1.03x; residual VM2-only layout drift vs the 47.3 record remains |
| P3 | Remaining fallback families: async/generators (`yield`/`await`/`for await`), base constructors with fields/private/decorators, direct eval inside functions, default-derived and default-base constructors | each admitted only with a referee row ≥ 1.00 or an explicit neutral note | **in progress** — default-derived 1.26x and default-base 1.28x/1.19x admitted; remaining: async/generators, direct eval inside functions |
| P4 | Structural design phases from `vm-design.md`: D6 object split to ~128 B, D7 single activation stack, D4 feedback cells, D9 template tier | phase-boundary same-session control; no row below phase-0 value | pending |

## Why P1 comes before more fallback admission

`plain-class` isolates the shape: VM2 spends ~1036 ns per `new C().m(i)`
against ~391 ns default, before any decorator or field initializer is
involved. Landing more fallback families on top of that converts scripts that
used to run the faster default path into slower VM2 runs. Until P1 clears,
new fallback admission is correctness work only and is called out as such.

## Open tracing / measurement gaps

- The feature rows are in the steady runner, not the 83-row corpus
  differential; keep them out of corpus parity unless a numeric corpus
  workload adds coverage.
- CPU pinning is not enforced by the runner; each row still prints per-mode
  spread, and a spread above the 2% layout canary should trigger a rerun
  before a conclusion is recorded.
