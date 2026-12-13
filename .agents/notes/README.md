# Notes

The live design record for Slag. Everything here explains *why* the engine is
shaped the way it is; the code explains *what* it does, and
[`../../AGENTS.md`](../../AGENTS.md) explains how a change is gated.

## Layout

| Path | Purpose |
|------|---------|
| [`adr/`](adr/README.md) | Architecture Decision Records: decisions that are expensive to reverse. The source of truth once recorded. |
| `perf.md` | The live performance journal: dated measurements, the gates, and the measuring protocol. Created on the next measurement; the archived predecessor is `../../.notes/perf.md`. |
| `programs/` | Time-boxed structural programs (see the `structural-programs` skill): target, phase table, budget, rollback, kill criterion. |

A design write-up that is not a decision (an analysis, a scoping study, a
measurement record) lives directly under `notes/`. A procedure or a subsystem
trap is a skill, not a note; a decision is an ADR.

## Relationship to the archive

`../../.notes/` is the **archived** build-out record — forty-odd overlapping
plans, frozen on 2026-12-12. It is still cited by code comments and skills for
provenance, and it is the raw material for the ADR extraction. Do not add to it;
new text lands here. Do not read it in a session unless the user explicitly asks
you to dive into the archive: it is frozen history, not a plan of record, and a
match there does not make a decision or a number current.

## Conventions

- A note is written when the reasoning would otherwise be lost, not to mirror the
  code.
- A decision that is hard to reverse gets an ADR before or with the change that
  implements it; supersede an old ADR rather than editing its history.
- A performance number in a note carries its date and its referee row; a note is
  not a benchmark table copied from a run log.
