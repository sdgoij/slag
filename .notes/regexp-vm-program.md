# Program P3: the regexp matcher

**Status: phase 0 (baseline) done, 2026-12-12.** Parent: `.notes/design-audit.md` finding 8.

## Target

The `regexp` row family: the corpus `opcost/regexp_test` row (25x node) and Octane
`regexp` (218x). The target is **the matcher's share of the row**, not the row's
total: the profile below shows the row is ~31% matcher and ~24% property/builtin
glue, so a matcher-only program can move the row by at most ~30%. The row's full
25x also needs the glue work (`design-audit.md` finding 2 / P2).

Concretely: **the matcher's control machinery must stop dominating it.** In the
scored (jit) mode, continuation copies, stack pushes and capture-trail work are
27% of the row, while actual character matching is ~2.5%. The referee is the
matcher's sample share in `tools/profile.py` on the row, plus the row's time.

## Phase 0 baseline (measured, `SLAG_SAMPLE=500` + `tools/profile.py`)

`opcost/regexp_test` in **jit** mode (the scored tier), top self-time:

| share | function |
|---|---|
| 11.2% | `Matcher::match_at` (the task loop) |
| 5.6% | `SmallStack::push<Task>` |
| 4.5% | `Rc::from_iter_exact<Task>` — the continuation copy per choice point |
| 4.5% | `regexp_match_parts` (builtin glue) |
| 4.5% | `hashbrown::get<PropertyKey>` (the `re.test` member read) |
| 3.4% | `SmallStack<Choice>` drop glue |
| 3.4% | `find_ecma_accessor` |
| 3.4% | `call_slow` |
| 2.25% + 2.25% + 2.25% | `Caps::clear_owned`, `SmallStack::push<Choice>`, `read_char_dir` |
| 5.6% + 2.25% | `ordinary_property_lookup`, `ordinary_get_own_property` |
| 24.7% | outside image (allocator/CRT; the `Rc`/`Vec` traffic) |

Matcher total ≈ **31%**, of which the control machinery ≈ **27%** and the
character work (`read_char_dir`, `class_matches`) ≈ **3%**.

Jitless adds the interpreter (`run_inner_inner` 17%) and `simple_end` 6.7% on
top; the matcher share is similar.

Correctness baseline: `built-ins --filter '*RegExp*'` is **1899/1899**, 0 fail
(`--timeout 15`). The crate has no unit tests of its own; the sweep is the
safety net, so every phase's gate is that number plus the corpus differential.

## Why not a pike VM first

A pike VM is the right end state for the backref-free subset, but it is not the
first lever: the engine's problem is that its **continuation is copied per
choice point** (`Rc::from(self.tasks.as_slice())`) and its task stack is walked
per character. A flat instruction program makes the continuation a `pc`, so a
choice point becomes `(pc, pos, cap_mark)` — 24 bytes, no allocation — and the
task walk becomes a loop over `&[Inst]`. That is the change the profile prices.

**Scoped and rejected: the cursor shortcut.** The obvious smaller fix — make
the task stack append-only and have a choice store a cursor instead of a
copy — is not sound. The forward path *consumes* the continuation: the tasks
below a choice are popped as they execute, and a pop is only recoverable from
the choice's copy. A cursor would resurrect entries that were consumed and
overwritten. Removing the copy therefore requires the continuation to stop
being a stack at all, which is the flat program: `pc` is the continuation, and
nothing is consumed. Do not retry the cursor.

## Phases

| phase | change | referee | gate |
|---|---|---|---|
| **1** | flat `Inst` program compiled from `Node`; a backtracking VM over `(pc, pos)` with an explicit choice stack and a capture trail. Old engine stays as the fallback for patterns the VM declines (backrefs, lookaround). Seam: `SLAG_REGEXP_VM=0/1`, default off until phase 2. | matcher sample share; row time at the seam | same results as the old engine on the whole RegExp sweep and the crate tests |
| **2** | enable by default when the VM compiles the pattern; keep the old engine for the declined subset | row time, corpus differential | no row below its phase-0 value |
| **3** (optional) | pike VM (simultaneous threads) for the backref-free subset, removing backtracking entirely | matcher share on the pathological patterns | 2x on the row |

**Budget:** phase 1 is one session; phase 2 one commit; phase 3 a follow-on.

## Rollback

The old engine stays compiled and reachable behind `SLAG_REGEXP_VM=0`, so the
rollback is flipping the seam to off (or deleting `vm.rs` and its dispatch).

## Kill criteria

- **Phase 1:** if the VM's matcher share is not at least 30% below the old
  engine's on the row (seam A/B + amplified probe), delete it — the control
  machinery was not the cost.
- **Phase 2:** if the row is not ≥ 10% faster at the phase-0 binary, keep the
  seam off and close the program.
- **Phase 3:** if the pike VM does not reach 2x the phase-2 matcher on the
  pathological rows, stop at phase 2.

## Referee commands

```sh
# same-binary seam, both engines in one binary
SLAG_REGEXP_VM=0 ./target/release/slag.exe --corpus tools/corpus/workloads --jitless
SLAG_REGEXP_VM=1 ./target/release/slag.exe --corpus tools/corpus/workloads --jitless
# profile
cargo build --profile prof -p cli && SLAG_SAMPLE=500 ./target/prof/slag.exe <row> 2>f
python tools/profile.py f --obj target/prof/slag.exe --top 25
# correctness
target/release/sweep.exe built-ins --filter '*RegExp*' --timeout 15
```
