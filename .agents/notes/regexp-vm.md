# The RegExp Pike VM — first slice

- Date: 2026-12-13
- Status: landed behind an opt-in seam (`SLAG_REGEXP_VM`, default off) — phase 1 of `.notes/regexp-vm-program.md`

ADR 011 recorded the pre-VM state (`Regex.program: Node`, AST backtracking with
an `Rc` continuation copy per choice point). This note records the first slice of
the `Inst`/Pike-VM program that ADR declined to build.

## What landed

`crates/regexp/src/vm.rs`:

- `Inst` — a flat program: `Char`, `Any`, `Class`, `Start`, `End`,
  `WordBoundary`, `NotWordBoundary`, `Split`, `Jmp`, `Save`, `Clear`, `Match`.
- `compile_program(&Node) -> Option<Vec<Inst>>` — one linear program, with
  bounded repeats unrolled and unbounded ones compiled as a `Split`/`Jmp` loop.
- A Pike VM (`run` + `add_thread`): priority-ordered thread lists, a
  generation-stamped `visited` array for the epsilon closure, and per-thread
  capture slots. At each position the highest-priority `Match` wins; lower
  priority threads are dropped while higher-priority threads keep running and
  may override it at a later position. This reproduces the AST engine's
  leftmost-first result.

`Regex` gains a lazily compiled `OnceLock<Option<Arc<Vec<Inst>>>>`; the seam is
`SLAG_REGEXP_VM` (default off; `=1` opts in). `exec_at`,
`search_at`, the two `*_end` forms, and all four `*_checked` forms dispatch to
the VM when a program exists and otherwise call `engine` unchanged.

## Supported subset

Literals, `.`, character classes without `\q{…}` strings, concatenation,
alternation, greedy and lazy quantifiers (`* + ? {m} {m,} {m,n}`), `^`/`$`
(with `m`), `\b`/`\B`, and capturing groups (with the spec's per-iteration
capture clearing inside a repeat).

## Declined (AST matcher fallback)

Backreferences, lookahead, lookbehind, and classes with `\q{…}` string members.
Also declined: an optional repeat over a body that can match empty (the spec
rejects an empty iteration once the minimum is met, which can force the body to
find a non-empty match; an unrolled NFA cannot observe that an iteration
consumed nothing), and a bounded-repeat unroll that would exceed the
100,000-instruction cap (so a pathological `a{200000}` keeps the AST engine
rather than allocating an enormous program). A fully mandatory repeat over a
nullable body still compiles: its empty iterations count toward the minimum.
Correctness beats coverage: a pattern the VM cannot match exactly is never run
by it.

## Measured (2026-12-13, crate harness)

Same binary, `SLAG_REGEXP_VM=1` vs `0`, the crate's `tests/perf.rs` matcher
harness (not the Octane row):

- Wins: `/abc/` no-match and match-at-end 1.38x, alternation 1.30x, `/\d{6}/`
  1.5x, `a*a*a*a*b` 2.36x, `(a+){3,}b` ~71x.
- Loses: `/a+/` on 200k 1.76x, `[a-zA-Z_0-9]+` 1.88x, `/a*$/` 2.8x, `/(a+)/`
  capture 13.7x and `/(ab)+/` 10x (per-thread capture-slot cloning).

The VM is a clear win where the AST backtracks badly and a loss on simple long
loops and capture repeats, so the seam defaults off. The follow-up is the
capture-slot and simple-repeat paths, then a dispatch heuristic that uses the VM
only on the shapes where it wins.

## Notes

- The VM is linear-time, so its entry points consume no step budget. A pattern
  that the AST matcher refuses with `BudgetExceeded` (a host `RangeError`) can
  therefore complete under the VM. `SLAG_REGEXP_VM=0` keeps the old behavior
  exactly.
- The differential tests in `vm.rs` compare every entry point against `engine`
  over a hand-written corpus and a deterministic random grammar.
