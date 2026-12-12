# ADR 011 — The RegExp matcher stays a backtracking walk of the compiled `Node` AST with explicit task and choice stacks, and the scoped bytecode VM was never built

- Date: 2026-12-12
- Status: Accepted

## Context

`crates/regexp` is a self-contained matcher: `parse.rs` builds a `Node` tree
(`crates/regexp/src/lib.rs:236`) and `Regex.program` is that tree (`lib.rs:298`),
not an instruction stream. `engine.rs` walks it with two explicit stacks —
`Matcher.tasks` (`Task`, `engine.rs:266`) and `Matcher.choices` (`Choice`,
`engine.rs:354`) — with captures in an undo-log `Caps` (`engine.rs:196`).

The design audit read this as finding 8, "The regexp engine is a backtracking AST
walker": each choice snapshot-copies the continuation with
`Rc::from(self.tasks.as_slice())` in `push_choice` (`engine.rs:498` in the
audit's build), the corpus row is 25x node / Octane 218x, and the fix was an
`Inst` program plus a pike VM for the backref-free subset (`design-audit.md` #8,
P3).

`regexp-vm-program.md` made that a time-boxed program, status "phase 0 (baseline)
done": the matcher is ~31% of the row and control machinery ~27%, so a
matcher-only change moves the row by at most ~30%. Phase 1 was a `vm.rs` behind
`SLAG_REGEXP_VM=0/1`, phase 2 to default it on, phase 3 an optional pike VM.

The program stopped at that baseline: the crate has no `vm.rs`, no `Inst` type,
and `SLAG_REGEXP_VM` appears nowhere outside the note. Independently, `regexp.md`
records R0-R5.2 landing *inside* the AST engine: the prefilter (§2.1),
allocation-free repeats (§2.2), the explicit stacks replacing the CPS recursion
(§5A), the failure memo (§5B), the i-fold prefilter (§5C).

One note is stale: `regexp.md` §1 calls the engine a recursive CPS matcher over
`match_node`, but the code is the post-R2 loop over `Matcher.tasks`/
`Matcher.choices` (§5A), and §6 lists the R5.3 step budget as remaining although
`step_limit`/`BudgetExceeded` exist; this ADR follows the code.

## Decision

**The RegExp matcher remains a backtracking walk of the compiled `Node` AST,
driven by one loop over an explicit task stack and an explicit choice stack; the
`Inst`/pike-VM program is not part of the engine.**

- **IR.** `Regex.program: Node` (`lib.rs:298`); `compile_pattern` (`parse.rs:48`)
  rewrites `coalesce_repeats` and computes `prefilter`/`backref_free`/`memo_safe`.
- **Matcher.** `Matcher` (`engine.rs:370`) owns `SmallStack<Task>`,
  `SmallStack<Choice>`, `Caps`, `memo: HashMap<(usize, usize), ()>`, `steps`,
  `step_limit`, `exhausted`; `match_at` seeds `Task::Node(&self.re.program)` and
  `run` dispatches one task per iteration, popping a `Choice` on failure
  (`engine.rs:457`, `473`).
- **Entry points.** `Regex::exec_at`/`search_at`/`search_end_at`/`match_end_at`
  and the `*_checked` forms (`lib.rs:344-407`) call `engine::{exec, search,
  exec_end, search_end}`; a spent budget surfaces as `BudgetExceeded`
  (`lib.rs:135`), mapped to a host `RangeError` in `regexp_budget_error`
  (`crates/runtime/src/builtins/regexp.rs`).
- **Not part of this decision.** The audit's `Inst` program and pike VM
  (`design-audit.md` #8, P3; `regexp-vm-program.md` phases 1-3) were proposed and
  never built; nothing in the tree implements them.

## Consequences

Positive:

- Zero recursion: repeats, alternations, and lookarounds iterate on the two
  stacks, so depth tracks pattern structure, not input length (`regexp.md` §5A).
- R2 made repeats ~1.8x faster than round 1: `/a+/` on 200k 2.4 → 1.35 ms,
  `/(a+)/` on 10k 98 → 37 µs, `/(ab)+/` on 200k 2.3 → 1.2 ms (§5A).
- One IR, one dispatch site: a new `Node` variant is handled in
  `Matcher::step_node` alone — no four-file mirror (ADR 007) to keep in lockstep.
- `Regex.prefilter` (`engine::search_prefilter`) skips positions that cannot
  start a match; a capture-free `test` runs the boolean lane with no capture
  buffer (`lib.rs:361`).

Negative:

- The continuation copy the audit priced is still the design: `push_choice`
  allocates `Rc::from(self.tasks.as_slice())` per choice point — the 4.5%
  `Rc::from_iter_exact<Task>` plus part of the 27% control-machinery share.
- Backtracking stays exponential on `{2,}`-nested catastrophic patterns; the
  guard is `step_limit = 5_000_000 + 64*len` plus a `1 << 22` choice cap
  (`engine.rs:411`), and exceeding it refuses the match (host `RangeError`).
- The failure memo is partial: recorded only when the pattern is `backref_free`
  and the atom `memo_safe` (no enclosing repeat with `min >= 2`), so uncovered
  patterns keep their cost (`regexp.md` §5B, §6).
- Every AST transition pushes a `Task` carrying `&Node` and often an `Rc`
  snapshot: no instruction locality, no early release of the tree.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| `Inst` VM + pike VM for backref-free patterns (audit #8, P3) | Proposed, never built: no `vm.rs`, no `Inst`, no seam in the tree, so its phase-1 kill criterion was never measured. Unpriced, so not adopted. |
| A cursor in place of the continuation copy | Rejected as unsound in `regexp-vm-program.md`: the forward path consumes the continuation, and only the choice's copy can restore it; a cursor would resurrect overwritten entries. |
| Recursive CPS matcher (`match_node`, …) | The pre-R2 design; it recursed per consumed character and overflowed the stack on multi-megabyte repeats (§5A replaced it). |
| V8-style step interrupt (R5.3) | Already implemented as `Matcher.step_limit` + `BudgetExceeded`; `regexp.md` §6 listing it as remaining is stale. |
| Sharing the main `Step` IR (ADR 007) | The two IRs optimise different things (dispatch width versus continuation); the notes never proposed unifying them. |

## References

- `../../../.notes/regexp.md` — §1, §2-§5C (landed rounds), §5A-§5B, §6;
  `../../../.notes/regexp-vm-program.md` — phase 0 baseline, phases 1-3, rollback;
  `../../../.notes/design-audit.md` — #8 (the finding and its `Inst` fix), P3.
- `crates/regexp/src/engine.rs` — `Matcher`, `Task`, `Choice`, `Caps`,
  `match_at`, `run`, `push_choice`, `search_loop`, `search_prefilter`;
  `crates/regexp/src/lib.rs` — `Node`, `Regex` (`program: Node`),
  `BudgetExceeded`, the `exec_at`/`*_checked` entry points.
- `crates/regexp/src/parse.rs` — `compile_pattern`, `coalesce_repeats`;
  `crates/regexp/src/small_stack.rs`; `crates/runtime/src/builtins/regexp.rs` —
  `regexp_exec_protocol`, `regexp_budget_error`.
- [ADR 007](007-fat-step-bytecode.md) — the main engine's `Step` stream, the IR
  this decision deliberately does not reuse.
