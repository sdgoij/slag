---
name: structural-programs
description: Run a structural engine change as a program instead of a measured micro-cut. Load when a change cannot be priced as one cutoff (its early commits are slower), when a finding is architectural (a fast path over a naive core), or before proposing a "cut" whose cost share of the scored metric is under ~2%. Covers the pricing rule, the program template (target, phase table, budget, rollback, kill criterion), the phase-boundary gate, and the measurement protocol that survives release-layout swings.
---

# Structural programs

A **program** is one structural change landed over several commits under one
written target. It exists because the repo's normal unit of work — one measured
cut, gated per commit at "no row worse than 2%" — cannot express a change whose
first commits are slower by construction. The gates are not lowered; the *unit*
changes.

Use a program when:

- the change is architectural (the audit's P1/P2/P3 family), not a parameter;
- the first commits are expected to regress rows until a later phase pays;
- a proposal cannot show a ≥2% share of the scored metric yet.

## 1. Price the target before writing code

Every proposal states, in one sentence each:

1. the mechanism and the measured (or bounded) cost it removes;
2. that cost's **share of the scored metric** — canonical calls/row × cost per
   call, the row's profile share, or the corpus total's share;
3. the expected end-to-end delta with an error bar.

If (2) is under ~2%, it is not a cut. It is a **spike**: timeboxed (a day), the
output is a measurement, and the code is thrown away unless it doubles as a
phase of a program.

Worked example of the failure this prevents: a 5.95 ns/call check in the
interpreter tier is 0% of the scored jit rows (the compiled lane never calls
it), so it was a spike, not a cut — found only after it was built
(`.notes/superinstruction-scope.md` §4.1).

## 2. Write the program down

Create `.agents/notes/programs/<program>.md` before the first commit:

- **Target metric**: one number, one row family (e.g. "the corpus `regexp` row
  from 25x to 3x of node").
- **Phase table**: per phase — the change, the referee metric, the expected
  delta, the gate.
- **Budget**: commits and days.
- **Rollback point**: the commit/branch deleted if the kill criterion hits.
- **Kill criterion**: the measurement that ends it. Write it so a miss is
  unambiguous and cannot be rationalised.

The audit's programs (`P1` compact bytecode, `P2` atom-keyed properties +
resolved environments, `P3` regexp VM) each carry their referees and kill
criteria in `.notes/design-audit.md`; a program extends that entry.

## 3. Gates: never waived, only re-scoped in granularity

Never waived, at every commit:

- the corpus differential exact (`mismatches=0` across jit / register /
  jitless / node);
- the affected test262 areas at 0 fail;
- `cargo test --workspace`, `clippy -D warnings`, `fmt --check`;
- the docs (the `.agents/notes/` entry, the area doc) in the same commit.

Re-scoped: the **per-commit row gate**. For a program it moves to the phase
boundary:

- at the end of a phase, no scored row and no corpus row may be below its
  **phase-0 value**;
- intermediate commits may regress and must say which rows and why in the
  commit message;
- a phase that misses its referee by more than the agreed budget triggers the
  kill criterion, not a fourth attempt.

## 4. Measurement that survives release layout

Price a delta with the **same-binary seam**: one binary, one env seam, both
paths present, interleaved rounds.

For a new mechanism behind a fallback (an alternative engine, a new bytecode
path), the seam is the **engine selection**: keep the old path in the same
binary and A/B it. That is also the rollback: the fallback stays until the
program's last phase.

Confirm with an **amplified standalone row**: copy the workload with the
iteration count raised until the row dominates process startup (10-100x), time
it directly, min-of-N. Treat the two-binary corpus delta as a gate only after
the amplified row agrees with the seam — a 3 ns/call change moved the jitless
corpus between −5% and +1.5% across two builds of the same source, because the
interpreter's release layout shifted. A two-binary A/B cannot price anything
smaller than the layout.

Always keep a **control row** the change cannot touch. If it moves, the
measurement is confounded (layout, host load, a shared cache), not evidence.

## 5. The pattern the programs exist to kill

A certified/compiled special case with a 5–15x slower generic fallback is the
signature of a naive core. Before adding another special case, ask:

- **How often is the special case taken?** Run the census (how many corpus
  bodies fully lower, what fraction of calls hit the lane). That caps the win.
- **What does the fallback pay?** That is the ceiling a core fix has.

The audit's ten findings are all this shape: atom→string→atom per cold member
read, linear shape scans, name-scanning environments, a 184-byte bytecode, a
584-byte closure. Fix the core; delete the special case if it stops paying.

## 6. Anti-patterns

- One "big" commit that is really ten cuts: it cannot be measured, so it cannot
  be defended.
- A cut that wins on a tier the scored metric does not use (check which tier
  the number comes from).
- A pass that only reshuffles dispatch (measured ~0; Cut 35 slices 19/20).
- Lowering a gate to let a change through — the gates are the only reason the
  engine's conformance is knowable.
- Rationalising a missed kill criterion. The criterion exists because the
  builder is the worst judge of a structural bet.
