# The RegExp Pike VM — first slice

- Date: 2026-12-13
- Status: first slice landed behind an opt-in seam; follow-up landed 2026-12-18
  (shape-based default, scan plan, inline captures — see `perf.md` and the
  follow-up section below)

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

## Follow-up (2026-12-18)

- `Caps`: capture slots are inline for up to four groups (8 `u32` slots) with a
  boxed fallback, `u32::MAX` as the non-participating sentinel, and a
  `MAX_INPUT` guard (`input.len() < u32::MAX`) that keeps very long inputs on
  the AST engine.
- `ScanPlan`: whole-program simple linear repeats (an unbounded repeat of up to
  16 char/any/class atoms framed by epsilon ops and `Match`) run a tight atom
  loop with atom-boundary capture bounds and suffix backtracking without
  re-scanning the body. Greedy and lazy repeats are both handled; any
  alternation, nested/bounded repeat, lookaround, boundary in the body, or
  non-owned capture declines to the general VM.
- Thread lists, the closure stack, and the `visited` array use
  `SmallStack`/inline storage instead of per-attempt `Vec`s.
- Dispatch: `SLAG_REGEXP_VM=0` forces the AST engine, `=1` forces the VM, and
  unset selects the VM by shape (`auto_prefers_vm`: scan-plan shapes and
  mandatory nested repeats with `min >= 2`).
- Measured: `/a+/` ~2.9x, `[a-z]+` ~4.7x, `[a-zA-Z_0-9]+` ~1.6x, `/a*$/`
  ~1.8x, `/(a+)/` ~1.6x, `/(ab)+/` ~1.7x, `(a+){3,}b` ~52x in the crate
  harness; `opcost/regexp_test` −45.3% jit / −51.2% jitless; Octane `regexp`
  parity. Details and the measurement record are in `perf.md`.

## Notes

- The VM is linear-time, so its entry points consume no step budget. A pattern
  that the AST matcher refuses with `BudgetExceeded` (a host `RangeError`) can
  therefore complete under the VM. `SLAG_REGEXP_VM=0` keeps the old behavior
  exactly.
- The differential tests in `vm.rs` compare every entry point against `engine`
  over a hand-written corpus and a deterministic random grammar.
