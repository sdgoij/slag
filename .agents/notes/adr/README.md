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
| [015](015-jsc-v8-facades.md) | Drop-in JSC, `v8`, and QuickJS facades ride on a shared `ffi` layer and build on request | Accepted |
| [016](016-tier-and-perf-gate.md) | A body compiles past a work gate and within a step cap; a perf change is judged per row against a referee | Accepted (gate and router landed; lifetime admission is open) |
| [017](017-portability.md) | The engine is std plus audited leaf crates; heavier dependencies are opt-in, gated by `deny.toml` | Accepted |
| [018](018-unicode-tables.md) | The RegExp property tables are generated from `test262` and checked in, not built at compile time | Accepted |
| [019](019-module-hot-replacement.md) | Development-only module hot replacement stages a batch, validates stable exports, evaluates synchronously and retargets importer bindings at commit | Accepted |

The initial extraction from the archived `../../../.notes/` is complete. A new
decision that is expensive to reverse takes the next number; a decision that
changes an accepted one is superseded by a new record, never edited in place.

## Adding a record

Use the template above, the next free number, and `Status: Proposed` until the
change that implements the decision lands with it. A record that turns out to be
wrong is superseded, not rewritten; the index is the map of what the engine
currently promises.
