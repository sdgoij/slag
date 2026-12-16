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
| P1 | Fix VM2 class/construct/method overhead | `plain-class`, `decorators`, `fields`, `plain-field`: default/VM2 ≥ 1.00 | **blocker**; `plain-class` already 2.65x slower with no decorators/fields |
| P2 | Recover steady `string` and `call` layout drift | `string` back toward the 2026-12-14 47 ns/op record; `call` < 0.9 | next |
| P3 | Remaining fallback families: async/generators (`yield`/`await`/`for await`), base constructors with fields/private/decorators, direct eval inside functions, default-derived constructors | each admitted only with a referee row ≥ 1.00 or an explicit neutral note | pending |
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
