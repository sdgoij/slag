# A new VM: research and design

- Status: proposal partially implemented on `feature/vm2` behind `SLAG_VM=2`. Phase 0 (steady suite) and the Phase 1 interpreter exist: register bytecode, superinstructions, script slots with sync, int32 regions (dense-array reads, hoisted member reads and invariant expressions), per-site caches and a numeric leaf call lane. All four test262 areas are green under `SLAG_VM=2` (2026-12-15: language 23726, built-ins 23821, annexB 1086, intl402 3365, zero failures). The live progress tracker, current baseline, and blockers are in [`programs/vm2.md`](programs/vm2.md): as of 2026-12-16 VM2 is slower than default on class-shaped rows (plain-class 2.65x) and the steady `string` row regressed 1.88x against the 2026-12-14 record, while eval rows are 1.64–70.8x faster than the old default fallback. The object split has landed slices 1-2 (lazy `ObjectExtras` + `INLINE_PROPS = 1`, 272 B payload / 288-byte arena class); the template tier is not started.
- Scope: replaces the bytecode, the dispatch loop, the call and activation model, the value and object layout, and the tier plan. It reuses the parser and AST, the GC arena (retuned, not rewritten), strings, RegExp, and the builtins. If "from scratch" is meant to include the parser too, that is a different and larger program.
- Evidence: the measurements below are from this repository's journal and from the experiments recorded there. Prior art is from general knowledge of V8, Lua, SpiderMonkey, Hermes and CPython, not fetched in this session.

## Part I. What this engine has already measured

These are constraints, not opinions. Each one has a number or a recorded experiment behind it.

| # | Fact | Number | Source |
|---|---|---|---|
| 1 | The fat `Step` carries operands inline and is fast per op | 11.35 ns/iteration on a 10M arithmetic loop, jitless | `perf.md` 2026-12-14 |
| 2 | A fixed-width 8-byte encoding with side tables is slower per op | 13.77 ns/iteration, +21%, same loop, same binary | `perf.md` 2026-12-14 |
| 3 | The reason for 2 is decode and indirection | a dispatch pays a field decode and, for several ops, a side-table lookup; the fat form pays neither | `perf.md` 2026-12-14 |
| 4 | The fast path was always the fused register body | core path was 60 ns/iteration before it ran the same fused body as the Step path, 13.77 after | `perf.md` 2026-12-14 |
| 5 | Interpreter speed is layout-fragile | 74-77 ms (month-old) against 90-96 ms (HEAD) on the same loop, with no single semantic commit responsible | this session, bisect invalid at a JIT-only commit |
| 6 | Objects are heavy | `JsObject` 272 bytes after slices 1-2 (was 416), `INLINE_FIELDS = 8`, 16-byte arena granularity, 288-byte class | ADR 004, guard test |
| 7 | Activations are heavy | 1440-byte `Vm` per non-leaf call, 128-byte `ExecutionContext`, five leaf lanes to avoid the first | ADR 007, program phase 6 |
| 8 | Shapes are scanned, then indexed above a crossover | linear descriptor scan plus a lazy `FxHash` index above 16, property index above 16 | ADR 012, `map.rs` |
| 9 | The JIT is mixed | wins 3-11x on hot numeric loops and the navier row, loses on compile-heavy and short rows, and its respecialization storms are recorded | ADR 008, `perf.md` |
| 10 | The measurement method is blind where it matters | row-level min-of-N, no steady-state loop, no per-op counters, no layout budget | `perf.md`, this session |

Reading these together gives the design constraints:

- Per-op cost is dominated by dispatch plus operand access, not by encoding width. Compactness is a memory and compile-input lever and must not be sold as a speed lever.
- The only form that measured fast in this engine is a register-mapped, fused body with typed operands. That is currently a special case (the register lane) bolted onto a stack-and-accumulator interpreter.
- A large `match` over a wide enum makes speed a function of the entire language surface. Layout must be measured and budgeted like any other resource.
- The object and activation sizes are the remaining structural bloat, and they are outside the dispatch loop.

## Part II. What other engines chose

- V8 Ignition: a compact register-file bytecode (1-8 bytes per op) with an accumulator, a computed-goto style dispatch, and inline feedback slots in the bytecode. Sparkplug compiles the same bytecode with a template JIT, and TurboFan optimizes from feedback. The lesson: one bytecode, feedback inside it, and a cheap template tier.
- Lua 5.4: 32-bit fixed instructions, register based, roughly 80 opcodes, a single tight dispatch loop. The lesson: register operands remove push and pop traffic and make superinstructions unnecessary for most code.
- SpiderMonkey: bytecode with inline caches, a Baseline template tier, and an optimizing tier.
- Hermes: register-based compact bytecode, optimized for size and startup.
- CPython 3.11: adaptive specialization, where the generic instruction is rewritten in place from feedback rather than each case becoming a distinct authored opcode. The lesson: specialization belongs in feedback and the instruction site, not in the opcode set.
- Copy-and-patch (Xu and Kjolstad): a template JIT built from stencils over bytecode, with compile costs far below an optimizing compiler.

The common shape is: a register bytecode, one small hot dispatch loop, feedback cells at sites, and a cheap template tier over the same bytecode. None of the fast interpreters is built from a wide, payload-carrying opcode enum.

## Part III. The design

Working name: VM2.

### D1. Register bytecode, 32-bit instructions

- One to four 32-bit words per instruction. The first word is `op:8 | a:8 | b:8 | c:8`; when an instruction needs a 32-bit immediate, a constant-pool index, or a branch offset, one more word follows.
- Registers are frame slots. Locals are assigned at compile time; temporaries use a small stack area above them. No push and pop instructions for operands.
- Rationale: the register lane is the only measured fast path (Part I, #4). D1 makes it the general form rather than a special case.
- The encoding is not compact for its own sake. Width is chosen so that an instruction is one word and its operands are inline, which is what #1 to #3 say wins.

### D2. One hot loop, cold ops by class

- About 60 hot ops in one `match` in one function. Cold families (class definition, destructuring, generators, async, module machinery) dispatch through a second table and live in separate functions.
- The hot loop has a code-size ceiling checked in CI. This is the direct answer to #5: unrelated changes may not perturb the hot function silently.
- Rationale: the wide enum made the whole language surface part of the interpreter's code shape. Splitting by temperature bounds it.

### D3. Superinstructions from a table, not by hand

- The compiler fuses adjacent instruction patterns (load, binary op, store; load, compare, branch; call sequences) using a declarative pattern list, producing composite instructions with register operands.
- The pattern list is data; adding a superinstruction does not add a semantic case, a JIT mirror entry, or a variant to a wide enum.
- Rationale: this generalizes the register lane's win and removes the accretion mechanism, where each fusion became a new authored opcode mirrored in four files.

### D4. Feedback cells and inline caches at sites

- Call, property load and store, and binary fast paths carry a per-site cell: an opcode kind, a shape or callee identity, and an entry.
- A generic op plus a site id replaces a specialized opcode per case. Respecialization rewrites the cell, not the body, so the deoptimize and rebuild storm recorded in #9 disappears.
- Rationale: CPython's adaptive specialization and every inline-cache design use this shape.

### D5. Values: NaN boxing plus typed registers

- Keep the NaN-boxed word (ADR 001).
- Registers may be typed `int32` or `f64` where the compiler proves it, with guards at the boundary of typed regions. This is the register lane's proven-int idea generalized into the bytecode.
- Rationale: #4 says typed operands plus register mapping are what made the loop fast.

### D6. Objects: shape plus slots, 128 bytes

- A shape owns the descriptor array and an `atom -> slot` index built once at fork; an object is a shape pointer plus a small inline slot array with an overflow vector.
- Per-object caches move to a side table keyed by object id, or into the shape.
- Target: about 128 bytes, from 272 (#6; 416 before slices 1-2).
- Rationale: allocation volume and GC scan are proportional to object bytes; the 16-byte arena granularity means only whole-representation moves count.

### D7. Calls: one activation stack

- A contiguous activation array. A call pushes a fixed header plus a register window; the return value goes to `r0`.
- No heap `Vm` per call and no leaf lanes (#7). An inline cache at the call site serves callee resolution.
- Rationale: the call ladder and its lanes are the largest source of special cases in the current engine.

### D8. GC: keep the arena, retune the classes

- Keep the precise roots, the free-list arena, the per-box generation bit and the in-place nursery (ADRs 003 to 006). They are correct and tested.
- Retune size classes around the smaller object and add a card or slot-remembered set only if #6's shrink does not move the pause time.
- Rationale: rewriting the collector is a separate program with its own risks; the object shrink is the lever here.

### D9. Tiers: interpreter first, template tier second

- The interpreter is the product. A template (copy-and-patch style) tier over the same bytecode comes after the interpreter is fast and stable.
- Cranelift is retired from the default path, or kept behind a seam for numeric kernels, decided by the same gates. No second IR, and no separate optimizer for the interpreter's input.
- Rationale: #9 and ADR 008 show the optimizing tier's value is narrow and its cost is wide.

### D10. The gates that made this failure possible to miss are fixed first

- A steady-state suite in the gate: arithmetic loop, property read and write loop, call loop, array loop, string loop. About 100 ms each, per-op counts printed.
- Per-op counters on every run: dispatches, IC hits and misses, allocations.
- A text-size ceiling for the hot function and the binary.
- Paired A/B for any comparison or bisect: both binaries, interleaved, relative numbers, no absolute millisecond thresholds.
- A layout canary: build twice, run the steady-state suite, and treat a move above 2% without a semantic reason as a signal.

## Part IV. Invariants and non-goals

- Semantics: all four test262 areas at zero fail and the corpus differential exact, at every phase boundary.
- No wide opcode enum. No payload-carrying variants. No second IR. No per-site authored opcode.
- Non-goals: the parser and AST, Intl, WebAssembly, and RegExp internals. Strings and the collector are tuned, not rewritten.

## Part V. Migration

- Phase 0, the gates above. Without them no later phase can be judged, and the current 20% drift would repeat.
- Phase 1, bytecode and interpreter: compile the existing AST to VM2 behind `SLAG_VM=2`, run Tier-1 semantics only.
- Phase 2, activations: the single activation stack and call ICs.
- Phase 3, objects: the shape and slot split, at 128 bytes.
- Phase 4, feedback: ICs for members, calls and binary ops.
- Phase 5, template tier, if measurement says it pays.

Each phase is a stacked change with its own gate. Rollback is the seam: v1 stays until the phase is green on conformance and no worse on any steady-state row.

## Part VI. Risks

- A register VM may still not beat the current register lane on the hot loop. Phase 0 prices that in a day rather than a quarter.
- Typed registers plus guards add complexity, and mis-guarded typed regions are a correctness risk; the conformance suites are the net.
- The object split touches the JIT, the collector and every call site. It is the largest phase and should follow the interpreter being demonstrably faster.
- The design's central bet is that a small hot core plus feedback beats a wide fused enum. The evidence for it is indirect: every fast interpreter cited in Part II has that shape, and this engine's fast path was a hand-built version of it.
