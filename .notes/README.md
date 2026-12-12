# Notes (archived 2026-12-12)

This directory is **archived**. Everything under it is a frozen journal, plan,
or measurement from the engine's build-out — not a current source of truth.

It is kept for provenance: the failed-experiment register, the measurement behind
a decision that is still load-bearing, and the reasoning a future ADR cites. The
files are unmaintained. Current numbers drift 15-25% between measurement windows
for both Slag and node, so **do not take a result from here** — re-measure it.

Why it was archived: forty-odd plans accumulated in parallel and later ones
supersede earlier ones without a marker, so the directory is too messy to read as
a design record.

## Where the live documents are

| Document | Purpose |
|----------|---------|
| [`../AGENTS.md`](../AGENTS.md) | the working agreement: gates, workflow, invariants |
| [`../.agents/notes/adr/`](../.agents/notes/adr/README.md) | accepted architecture decisions (ADRs) |
| [`../.agents/notes/`](../.agents/notes/README.md) | design notes and the live performance journal |
| [`../.agents/skills/`](../.agents/skills/) | procedures and subsystem traps, loaded on demand |
| [`../README.md`](../README.md) | what the engine is and its user-facing surface |
| [`../PLAN.md`](../PLAN.md) | the implementation plan, phase status, and spec coverage |
| [`../ENVIRONMENT.md`](../ENVIRONMENT.md) | every environment variable and diagnostic switch |

## Reading the archive

- `archive/perf/README.md` indexes the closed performance history (the record
  before the live journal), including its failed experiments and landed tiers.
- The rest of this directory is the per-area record: `conformance.md`,
  `gc-plan.md`, `bytecode-plan.md`, `register-tier-plan.md`, `wasm-plan.md`, the
  program notes (`property-program.md`, `regexp-vm-program.md`), and the
  `design-audit.md` that named the current structural gaps.
- Code comments and skills cite these files by path; the citations stay valid
  because the files are frozen.

## Reorganization

An ADR extraction is underway: each durable decision in this directory becomes a
numbered record under `.agents/notes/adr/`, with a link back here for the original
argument and measurements. The candidate list is in that directory's `README.md`.
Do not add new text here — add it to `.agents/notes/`.
