# Architecture Decision Records

Short records of decisions that are expensive to reverse. The full reasoning
lives in the cited note (often in the archived `../../../.notes/`); each ADR here
captures the decision, its context, and what it costs.

## Conventions

- Files are numbered sequentially: `NNN-kebab-title.md` (`001-...`, `002-...`).
- One decision per file. Do not edit an **Accepted** decision's meaning; write a
  new ADR that supersedes it and update the old one's status.
- Status is one of `Proposed`, `Accepted`, `Rejected`, or
  `Superseded by NNN`.
- Cite the archived note and the code paths the decision controls, so a reader
  can check that the code still matches the decision.

## Template

```md
# ADR NNN — <decision, as a sentence>

- Date: <YYYY-MM-DD>
- Status: Proposed | Accepted | Rejected | Superseded by NNN

## Context

The forces at play: the measurement, the constraint, or the gap that forced a
choice. Link the archived note.

## Decision

What was decided, stated so a reviewer can check the code against it.

## Consequences

Positive and negative. The cost that was accepted, and what it rules out.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| ...         | ...     |

## References

- `../../../.notes/<note>.md` — the original argument and measurements.
- `crates/<crate>/src/<file>.rs` — where the decision is implemented.
```

## Index

| ADR | Decision | Status |
|-----|----------|--------|
| [001](001-nan-boxed-values.md) | A JavaScript value is one NaN-boxed machine word | Accepted (the `Rc` handle was later replaced by `Gc<T>` in 004) |
| [002](002-shared-memory-model.md) | SharedArrayBuffer is an Rc block for one agent and SeqCst atomics for many | Accepted |
| [003](003-precise-roots.md) | Every live GC value is reachable from a precise root; the conservative scan is gone | Accepted |
| [004](004-arena-heap.md) | GC boxes live at rounded size classes in a free-list arena | Accepted |
| [005](005-nursery-collection.md) | The young generation is collected in place behind a per-box generation bit | Accepted |
| [006](006-weakness-and-ephemerons.md) | Weakness is a tracing property, not a storage shape | Accepted |
| [007](007-fat-step-bytecode.md) | One `Step` stream is the IR for the interpreter and the JIT; the register lane is an optional lowering | Accepted |
| [008](008-optimizing-tier.md) | Specialize on feedback, retire on contradiction, never deopt | Accepted (retire/recompile landed; the feedback half is staged) |
| [009](009-dense-arrays.md) | Arrays keep elements in a dense `ArraySlots` buffer behind validation gates | Accepted |
| [010](010-strings.md) | Strings are five-form nodes flattened once; a slice windows its parent | Accepted |
| [011](011-regexp-vm.md) | RegExp stays a backtracking `Node` walk; the scoped bytecode VM was never built | Accepted |
| [012](012-member-lookups.md) | Own properties are a shape descriptor vector plus inline fields and a property vector, served by member cells | Accepted (cells landed; a shape index and typed reads are open) |
| [013](013-single-threaded-interner.md) | An agent is confined to one thread; the global interner and global reload are recorded defects | Accepted (thread model landed; the interner fix is open) |
| [014](014-wasm-backend.md) | Wasm is a from-scratch decoder/validator/interpreter with a lazy, native-only Cranelift backend | Accepted |

The rest are being extracted from the archived `../../../.notes/` (see its
`README.md`). Add a row here as each one lands.

## Extraction candidates

These are the durable decisions the archive records, with their source notes.
They are **candidates**, not yet accepted: some will merge into one ADR, some may
be rejected once re-read. Extract in dependency order, so an ADR can cite the ones
before it.

| Candidate | Source notes |
|-----------|--------------|
| Drop-in JSC C API and the `v8` stand-in for Deno/celld | `.notes/chromium-facade.md`, `.notes/quickjs-facade.md`, `README.md` |
| The tier gate and the per-row performance gate | skills `structural-programs`, `slag-perf-measurement`, `.notes/octane-perf-plan.md` |
| Portability: std-only runtime with opt-in feature exceptions | `README.md`, `PLAN.md` §4.10 |
| Unicode property tables generated from the pinned fixtures | `README.md`, `crates/unicode/` |
