# ADR 007 — One `Step` bytecode stream is the IR for both the interpreter and the JIT, with a register lane as an optional lowering

- Date: 2026-12-12
- Status: Accepted

## Context

The IR began as the resumable-function instruction set — a linear `Vec<Step>`
plus an instruction pointer, so `yield`/`await` suspend and resume as ordinary
bytecode (`crates/runtime/src/ir.rs` doc) — then became the IR for *every* body
(`compile_body`, `compile_statements`). The same stream is dispatched by the
interpreter, lowered by the Cranelift JIT, indexed by the handler table, and
printed by `--print-bytecode`; there is no second source of truth.

Two forces shaped it. Identifier ops walked the environment chain per read,
while V8 resolves a binding to a register or context slot once at compile time
(`bytecode-plan.md` §1), so bindings moved to frame slots and then to an
accumulator with fused loop ops (§7). An activation is also expensive — a
1440-byte `Vm` per non-leaf call plus the leaf lanes that avoid it
(`design-audit.md` #7) — so a certified body needed a cheaper shape than one
dispatch per `Step`.

The stream is deliberately fat. At the audit's commit (`1624b5d6`), `Step`
measured 184 bytes and 236 variants against V8 Ignition's 1-8 bytes per op,
because closure/literal variants carry `JsString` and `Vec` payloads inline and
there is no constant pool (`design-audit.md` #1). `PushStr(text)` runs
`Handle::new(text.clone())` on each evaluation: 175 ms vs 164 ms per 2M
iterations, +5.5 ns/literal.

## Decision

**The interpreter and the JIT consume the same `Step` stream; a certified body
may additionally lower to a register program, and that lowering is an
optimisation, never a second IR.**

- **One IR.** `Step` (`ir.rs:217`); `CompiledBody.steps: Vec<Step>`
  (`ir.rs:2157`). The interpreter dispatches it in `run_inner_inner`; the JIT
  lowers `body.steps` in `emit_step` (`crates/jit/src/compiler.rs`). The same
  steps back `--print-bytecode` and the `Handler` table (`reg_ops` doc).
- **Frame model.** `compile_body` (`ir.rs:28845`) calls `analyze_scope`; a
  certified body gets `ScopeInfo { frame_size, arity, slots, tdz_store, … }`
  (`ir.rs:1971`), params at slots `0..arity` and `var`s after. `Vm.frame` is
  `Frame::Inline` or `Frame::Heap`, read through `frame_get`/`frame_get_mut`;
  bindings compile to `LoadLocal`/`StoreLocal`/`InitLocal`/`UpdateLocal`
  (`ir.rs:269`, `313`), temporaries stay on `Vm.stack`.
- **Accumulator.** `Vm.acc` is a single `Value` (`ir.rs:5247`); the canonical
  loop fuses into `Inc`/`Dec` (`ir.rs:320`) and the `JumpIfLtImm`/`Le`/`Gt`/`Ge`
  family (`ir.rs:1070`) (`bytecode-plan.md` §7).
- **Register lane.** `LeafOp` (`ir.rs:1617`); `lower_leaf_ops`
  (`ir.rs:28556`) lowers a fully-mappable body into `CompiledBody::leaf_ops` or
  whole-body `reg_ops` (`ir.rs:2204-2215`). `run_leaf_ops` (`ir.rs:12651`) runs
  it on `acc`, the frame segment and the env fields only — no push/pop, no `ip`;
  `run_body_segment` (`ir.rs:9632`) prefers `reg_ops` and otherwise dispatches
  steps. The JIT register tier consumes the same `LeafOp`/`RegOperand`
  (`crates/jit/src/compiler.rs:39-44`).
- **Not part of this decision.** Compaction — a per-body constant pool
  (`PushConst(u32)`), indexed side tables, ≤ 24 bytes/step — is proposed in
  `design-audit.md` #1 (P1) and open as `bytecode-plan.md` §11 Cut 5, and it has
  not landed: the code emits `Step::PushStr(JsString)` (`ir.rs:868`) and
  `Step::Push(Value)` (`ir.rs:230`) with no constant pool.

## Consequences

Positive:

- Frame slots remove the per-read env walk; the fused ops plus the relational
  fast path cut the fast-function empty loop 0.109 s → 0.079 s (~28%) and the
  arithmetic loop 0.166 s → 0.125 s (~25%) (`bytecode-plan.md` §7).
- The accumulator loop path with a raw-f64 counter and caller-slot argument
  aliasing is one of the two levers the audit says measurably paid, 5-9 ns/iter
  (`design-audit.md`, "What is well designed").
- The register lane is a strict subset: a right-leaning temp, `Dup`/`Pop`, any
  jump, a depth ≥ 1 context read or a fall-off body declines to the step path
  (`slag-bytecode-vm` §8), so it cannot change semantics it does not cover.

Negative:

- The fat `Step` is the compiler's input: a 300-step body is 55 KB of
  `Vec<Step>`, and lift → SSA → regalloc is proportional. Every evaluated
  string literal also pays a fresh GC box (+5.5 ns) until a constant pool exists
  (`design-audit.md` #1).
- 236 variants are matched in `lower_step`, the interpreter dispatch, the JIT
  `emit_step` (371 `Step::` references in `crates/jit/src/compiler.rs`; 1403 in
  `runtime/src/ir.rs`), `trace`, `step_targets`, the stack-depth walk and
  `--print-bytecode` — the "four-file mirror" is a manual lockstep edit per op.
- Adding *any* `LeafOp` requires the full mirror set, including the JIT's
  `load_const` reg-operand table in another crate — a missing arm is a runtime
  `unreachable!`, not a compile error (`slag-bytecode-vm` §8). Lowering
  fragments too: 29 of 83 audited workloads lower every body; the other 54 stop
  on a call-, control-, or literal-shaped step (`design-audit.md`).

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| A separate compact bytecode for the JIT only | Two definitions of every op would drift; the interpreter and JIT must agree on semantics, and the audit already pays the four-file mirror once |
| Constant pool / ≤ 24-byte `Step` now | Not rejected on merit — a proposed programme (audit P1, `bytecode-plan.md` Cut 5) the code has not done |
| Step dispatch only, no register lane | Leaves the per-step dispatch and the `Vm`-per-call ladder; the lane is the measured win for certified bodies (audit #7) |

## References

- `../../../.notes/bytecode-plan.md` — §3-§4 (steps/frame), §7 (fused ops and
  measurements), §11-§12; `../../../.notes/design-audit.md` — #1, #7.
- `../../../.agents/skills/slag-bytecode-vm/SKILL.md` — §8 (register leaf bodies,
  mirror set), §9-§10.
- `crates/runtime/src/ir.rs` — `Step`, `CompiledBody`, `ScopeInfo`, `LeafOp`,
  `Vm`, `compile_body`, `analyze_scope`, `lower_leaf_ops`, `run_leaf_ops`,
  `run_body_segment`, `run_inner_inner`; `crates/jit/src/compiler.rs` —
  `emit_step`/`lower`, the JIT's consumer of the same stream.
