# Proposal: replace the shared execution core

Status: accepted; M1 landed (2026-12-20), M2 landed (2026-12-21).
Date: 2026-12-20.
Audience: Slag maintainers.
Related: ADRs in `.agents/notes/adr/` (001 value, 003 roots, 004 arena heap, 005
nursery, 006 weakness, 007 bytecode, 008 optimizing tier, 009 dense arrays, 010
strings, 012 member lookups, 013 interner, 016 tier/perf gate); `README.md`;
`ENVIRONMENT.md`.

## Summary

Replace the object/property storage, the call frame and environment
representation, and the shared instruction stream with a small, fast,
tier-agnostic core. The parser/AST, NaN-boxed `Value`, GC, builtin surface, wasm
engine, C facades and conformance harnesses stay. The existing interpreter,
register/certified lane and Cranelift JIT stay as the correctness oracle during
the migration and are deleted once the new core reaches parity and the gates
hold.

## The problem

The engine's tiers are thin wrappers over a slow shared runtime:

- On the object-heavy Octane rows, compiled code is only 9-25% of samples;
  70-80% is shared Rust helpers (object/map/string operations, calls,
  allocation, GC). Deltablue spends ~43% of its execution in the call-lane
  `frame_build` path and ~19% in `runtime::jit`; box2d and gbemu spend ~30-33%
  of their run compiling.
- `JsObject` is a 296-byte payload with a separate 136-byte `Props` cell
  system; each spilled property is a 48-byte `(PropertyKey, Property)` entry
  that repeats information the shape already owns. `Function` is a 488-byte
  payload. Calls allocate a 1440-byte `Vm` per non-leaf invocation and pass
  through lane-specific frame builders and record lookups.
- `Step` is a 184-byte, 236-variant enum. The per-step tier lowers one CLIF
  block per step with stack loads/stores and helper calls; the optimizing tier
  expands guards and probes into large CLIF graphs that Cranelift's
  regalloc/egraph/isa passes spend most of compile time on. Pure interpreters
  beat the full JIT on gbemu and box2d, and the optimizing tier is flat or
  worse on most rows.
- Changes at the edges (a pass, a threshold, a helper cache) move single
  digits. The shared core remains the bottleneck for every tier.

The crux is not one slow function: every tier inherits the same heavyweight
object model, call convention and fat step IR.

## What the engine already has

- An 8-byte NaN-boxed `Value` (ADR 001).
- An arena GC with generations, precise roots, weak tables and write barriers
  (ADRs 003-006); `Gc::with_tail`, variable-size boxes and size classes in
  `crates/crux/src/heap.rs`.
- Dense arrays behind `ArraySlots` with cursor/mirror validation (ADR 009);
  five-form strings flattened once (ADR 010); shape/map transition caches;
  member/global read cells; a mapped-arguments fast path.
- A complete parser/AST and semantic layer, the `Step` compiler and interpreter,
  the certified/register lanes, the Cranelift JIT/opt pipeline, test262 and
  corpus harnesses, and GC-stress gates.
- Builtins mostly reach object state through `JsObject` methods rather than
  the raw layout, so a compatibility facade can keep them working during the
  port.

## Proposed core

### 1. Shape-owned property descriptors, value-only object slots

`Shape` is an immutable shared descriptor table keyed by `AtomId`, with a
transition cache and a dictionary mode for deletes and exotic attributes.
Descriptors carry attributes and a slot index; they never carry the value.

```rust
// crates/crux/src/shape.rs (sketch)
pub struct Shape {
    proto: Option<Handle<Map>>,
    descriptors: Box<[Descriptor]>, // key atom, attributes, slot ordinal
    flags: ShapeFlags,              // dictionary, extensible, special kinds
    // transition edges keyed by (property key) -> child Shape
}

pub struct JsObject {
    shape: Handle<Shape>,
    prototype: Option<Handle<JsObject>>,
    elements: Elements,             // existing ArraySlots/dense path
    slots: SlotStorage,             // small inline Value array + GC backing ValueArray
    flags: ObjectFlags,
}
```

- Objects store only property *values*, `shape`, `prototype`, `elements`, and
  flags. Keys and attributes come from the shape.
- Defining a fresh property walks a shape transition; a warm site finds the
  child shape in the transition cache and writes the slot directly.
- Dictionary mode holds its own key/attribute table for deletes and unusual
  descriptors; ordinary objects never touch it.
- The existing object API (`get`/`set`/`define`/`delete`/`has`/own keys) is the
  compatibility surface for builtins until call sites are ported.
- GC tracing walks the shape, prototype, elements and slot values; an old
  object receiving a young `ValueArray` takes the existing write barrier.

### 2. Flat frames and GC environments

```rust
// crates/runtime/src/frame.rs (sketch)
pub struct Frame {
    callee: Value,
    this: Value,
    arg_count: u32,
    base: u32,                      // index into the register stack
    code: CodeId,
    env: Option<Handle<Env>>,
}

pub struct Env {
    parent: Option<Handle<Env>>,
    slots: Handle<ValueArray>,      // GC-owned values
}
```

- A call is a frame over a reusable register/`Value` stack. Locals, operands
  and arguments are direct slots; there is no per-call `Vm` work area, lane
  `JitCallContext`, frame builder, or per-call record lookup on the fast path.
- `arguments`, mapped arguments, `apply`, `construct` and direct `eval` operate
  on the same frame. Async and generator suspension boxes the same frame layout
  on the GC heap.
- Closures capture an `Env` handle; no environment chain copy per call.

### 3. One compact bytecode

- Fixed-width instruction stream with a per-body constant/operand pool and
  side tables; registers index the frame's `Value` slots.
- A small primary opcode set plus operand tags and side-table variants; no
  236-variant fat `Step` enum.
- The new interpreter is the oracle and is written against the new object and
  frame cores only.

### 4. One Cranelift tier

- One Cranelift lowering of the new bytecode: registers become SSA values,
  calls use the flat frame convention, helpers are reserved for cold or runtime
  operations.
- Compile admission is based on work/lifetime cost, not a shape predicate.
- The per-step, certified-lane and optimizing tiers are retired once the new
  tier matches or beats them; `--jitless` is the interpreter.

## Crate boundaries

- `crux`: new `shape`, `ValueArray`/slot storage, rewritten object/property
  operations, GC tracing/barriers; existing `Value`, heap and dense-array code
  retained.
- `runtime`: frame/register stack, `Env`, new bytecode compiler and interpreter,
  builtin compatibility adapters; existing semantic helpers and builtins ported
  behind the object API.
- `jit`: new bytecode lowering; old `Step` lowering/opt passes/lanes removed at
  the end.
- Unchanged in this proposal: `syntax`, `lexer`, `parser`, `regexp`, `wasm`,
  `ffi`, `jsc`, `v8`, `quickjs`, `cli` surface.
- `test262`, corpus and wasm harnesses remain the conformance gates.

## Migration

The current engine is the correctness oracle. Each milestone leaves the tree
working and tested; no milestone lands a `todo!()` or a stub path.

- The new object and call cores are introduced behind the existing object/call
  APIs and the current bytecode can keep running against them.
- The new interpreter is brought up alongside the old VM only for the duration
  of the bytecode migration, with differential tests comparing results; once the
  default switch happens and parity holds, the old `Step` VM and lanes are
  deleted.
- No second JIT architecture survives the final milestone.

## Milestones

Each milestone lands working; a milestone is not a placeholder.

| # | Deliverable | Decides | Status |
|---|---|---|---|
| M1 | Shape-owned descriptors + value-slot objects in `crux`, ports of property ops, GC trace/barriers and JIT cells | Whether the object/member core is small and fast without semantic drift | done (2026-12-20) |
| M2 | Flat `Frame`/`Env` call core and port of calls, construct, apply, arguments, closures, eval, async/generator frames | Whether the call/call-lane cost disappears from deltablue/gbemu | done (2026-12-21; call-lane mechanism improved, corpus wall vs pre-M2 open) |
| M3 | Compact fixed-width bytecode, compiler and new interpreter | Whether the fat `Step` stream can be replaced without losing language coverage | interpreter port landed (2026-12-21; core stream under `SLAG_IR=core`, default-off pending M4) |
| M4 | Cranelift tier over the new bytecode with work/lifetime admission | Whether one compiler tier can replace the current JIT/lanes and its compile cost | in progress (M4-A/B1-B6/C/C2/D1 landed 2026-12-21; flag-off) |
| M5 | Delete old object storage, `Step` VM, lanes, opt pipeline and obsolete flags | Whether the core is one architecture | pending |
| M6 | String unit storage in the arena and owned-string cache/rooting audit | Whether the remaining string allocation/storage cost is moved off libc | pending |

M1-M2 are the core of the program; M3-M4 rebuild the tier on top of it; M6 is
independent storage work that may start after M1 if the object core is sound.

## Gates and measurements

Correctness gates apply at every milestone:
- targeted crate tests and the workspace suite;
- corpus differential `mismatches=0` across the active tiers and node;
- test262 sweeps (15 s deadline), GC-stress sweeps, clippy/fmt.

Performance is judged by mechanism, not by one benchmark row:
- profile self/inclusive shares for object/member/call/compile helpers before
  and after each milestone;
- deterministic `perf stat` instructions/cycles on corpus rows with the same
  binary profile and verified distinct hashes (not `--corpus` process totals:
  its adaptive rep batch is sized from a probe call, so totals move with the
  chosen reps; use a fixed-rep per-row measurement);
- after M4: compile self-time target <=5% on box2d/gbemu, `jit >= jitless` on
  box2d/gbemu/pdfjs, and no row below its pre-program baseline at a phase
  boundary;
- no shape-fitted admission predicate and no single-run wall reading as a gate.

## Tests to add

- Shape transitions, descriptor lookup, inline/backing slots, dictionary mode,
  property get/set/define/delete/own-keys, and GC-stress barriers for
  `ValueArray`/slot storage.
- Frame/env/call semantics: mapped arguments, `apply`, `construct`, closures,
  `eval`/`with`, classes/private/super, generators and async suspension.
- Bytecode differential: old VM vs new interpreter over test262/corpus
  subsets, opcode-level tests, error and stack-trace parity.
- JIT equivalence: compiled vs interpreter on the corpus; guard/deopt
  reconstruction tests.
- GC-stress and weak-table tests for every new GC-traced child box.

## Alternatives considered

| Alternative | Why not |
|---|---|
| Keep the current core and add more ICs/caches/passes | The fixed costs are in storage and call frames shared by every tier; prior edge work moved single digits |
| Add a second simple baseline emitter beside Cranelift | A third architecture to maintain; rejected by the earlier audit direction; one new-compiler path must replace the lanes |
| Rewrite parser, GC, wasm and builtins too | Enormous scope; semantics, GC and grammar layers are not the bottleneck; keep them |
| Change `Value` representation first (Smi/boxed numbers) | 8-byte NaN boxing is adequate; property storage and frames dominate first |
| Drop the JIT altogether | Interpreter-only would remove compile cost but leave the slow object/call core and lose numeric-loop wins; the plan rebuilds the tier instead |
| Use an external engine | The project is from-scratch and spec-faithful; not an option |
| Re-tune tier admission/gate knobs | Benchmark-shaped and leaves the shared core untouched |

## Open questions

1. Inline slot count and backing array shape: fixed inline slots + `ValueArray`
   box, or variable-size object boxes with trailing slots?
2. Dictionary mode: a dictionary `Shape` or an object-owned entry map; where
   accessors and exotic attributes live.
3. Bytecode form: register/accumulator mix or pure register; the exact primary
   opcode set and operand/side-table encoding.
4. Resumable frames: when to box async/generator frames, and whether suspended
   frames share the register stack or copy.
5. String storage (M6): whether flat units move to `Gc<Units>` boxes in M1's
   layout change or stay on `Arc<[u16]>` until the cache/rooting audit is done.
6. How much of the existing optimizing-pass work is reusable on the new
   bytecode versus re-derived for the new frame/object model.
7. GC changes: whether shapes/value arrays need a dedicated large-object path
   or fit the current class ladder.

## Decisions to ratify (ADR input)

1. Shape owns property keys, attributes and slot ordinals; objects store only
   property values, shape, prototype, elements and flags.
2. Calls use a flat register/`Value` frame and GC value-array environments;
   no lane-specific frame builder, per-call `Vm`, or per-call record lookup on
   the fast path.
3. One compact fixed-width bytecode is the shared IR; the fat `Step` stream is
   removed after M3/M5.
4. One Cranelift tier compiles the new bytecode and replaces the current
   per-step/certified/opt tiers; compile admission is work/lifetime based.
5. The old core is the differential oracle only until parity, then deleted; no
   parallel long-lived architecture remains.
6. Correctness gates apply to every milestone; performance decisions use
   mechanism measurements and corpus rows, not a single wall reading or a
   shape-fitted Octane gate.

## Costs and risks

- Multi-week program; M1-M2 are the bulk of the core work, M3-M4 the compiler
  and interpreter work.
- Main risks: builtin coupling to object internals, GC rooting/barriers for new
  value arrays, resumable async/generator frames, semantic coverage of the new
  bytecode, and measurement noise. Mitigations are the compatibility API, the
  old engine as differential oracle, GC-stress gates from M1, and mechanism
  metrics instead of one benchmark row.
- Rollback: each milestone is a green tree; if a milestone fails its
  mechanism gate, the migration stops at the last green milestone rather than
  carrying a permanent second architecture.

## Implementation status

M1 landed (2026-12-20). Shape-owned descriptors and value-only slots are the ordinary-object store: maps carry data and accessor descriptors (accessor slots are getter/setter pairs), `JsObject` carries inline slots below `INLINE_FIELDS` plus a GC value-slot box above it, accessors and descriptor defines stay on the shape when representable, enumeration reads descriptors directly, and materializing a shape converts the object to dictionary mode (map dropped). The dictionary property vector is lazy cold storage (`Box<Props>`), so shape-backed objects and clean dense arrays allocate no property vector; `JsObject` shrank from 304 to 192 bytes and `Function` from 488 to 368. Dense array `length` is synthesized from `ArraySlots.length` instead of a stored entry.

Correctness gates at M1: `cargo test --locked --workspace --lib` green; crux 397, runtime 1305, jit 484 lib tests; `cargo clippy --locked -p crux -p runtime -p jit --all-targets -- -D warnings` clean; test262 sweeps 23,726 language / 23,821 built-ins / 1,086 annexB / 3,365 intl402 all 0 fail (15 s deadline); gc-stress samples 33/33 and 25/25; corpus differential 83 workloads, 0 mismatches across jit/register/jitless/node modes.

M2 (flat frames and GC environments) landed (2026-12-21). C1 replaced the three-way stack-frame fields on `Vm` (`leaf_frame_base`/`leaf_frame_offset`/raw `nested_frame`) with an indexed `Frame` stack (`crates/runtime/src/frame.rs`) and single-pass frame carving; `Vm` is 1080 bytes at C1 (1088 after the R1 unboxing below). C2 records each frame's arguments as a contiguous range in `Vm::stack` (or a stack-resident fallback for the legacy activation path), removing `Vm::call_args` and the per-call argument Vec/fixed-buffer copies across call, construct, leaf, same-stack and JIT lanes; generator call arguments now live on the suspended VM's value stack (certified bodies create the Vm at call time and fill the frame from the stack block; env-path bodies defer Vm creation since their params are bound at call time). C3 (compact capture `Env`) was already landed before M1 (`caa98c7e`, `04997d83`): a certified body's capture context is one GC box with a trailing value run and a per-body shared `EnvNames` table, and closures capture the env handle. C4a caches the realm intrinsic snapshot and diagnostics on/off flags in `JitCallContext` at top-level activation entry and copies them into nested certified contexts, so the call lane no longer re-resolves the current realm or checks stats atomics per call. C5 records `new.target` and derived-`this` state on `Frame` (traced), ports certified construct frames to single-pass carving without argument buffers, reads `new.target` from the active frame, and reuses a traced agent scratch buffer for `Function.prototype.apply` lists instead of allocating a Vec per call. Two frame-stack bugs were fixed after the C1-C5 gate: the release-only frame-pop leak in debug_assert side effects, and uncertified tail calls inside nested activations (a legacy-marker frame keeps the frame stack balanced). `fc172b7d` also restored `calls/construct_churn.js` to 46ms from 131ms by keeping `property_slot` from materializing shape-backed receivers for absent keys; on the dedicated VM the current tree is +5-15% over pre-M1 on the measured Octane rows and neutral on the 83-workload corpus after that fix. C4 grouped the per-activation fields on `Vm` into an `Activation` struct shared by `VmScratch`; the register block is an inline `Activation` on `Vm` again after the boxing experiment regressed the interpreter (pointer indirection in the hot step/register loops), while `save_scratch`/`restore_scratch` copy the caller activation into the traced `saved_activations: Vec<Activation>` stack, reset the fresh inline activation's registers in place (preserving the env/identity fields), and copy the caller back on restore. The JIT reads and writes activation fields through `JitCallContext::activation` (a pointer to the live inline activation; the `Vm` does not move while a run is active, and `self_call_inline` repoints the shared ctx around a nested self-call), with activation-relative `ACT_*_OFFSET` constants, so machine code no longer assumes the activation is boxed. C7 boxes the suspended `Vm` in `GeneratorState` and `AsyncGeneratorState` (matching async functions), so generator and async-generator start/resume moves a pointer instead of copying the ~1KB `Vm` and the `Rc<RefCell<State>>` allocation is small. `Vm` owns the saved activations in its traced `saved_activations` stack, so a collection during a nested run keeps values reachable only through a saved activation alive (closing the precise-root hole; `VmScratch` is scalar-only). C7 fixes: certified generators build and install their capture context at call time so closures in the body capture the right environment and an env-stack unwind returns to it, and a normal async-generator resume drives a pending async-dispose continuation through `resume_pending_disposal`. Certified generator and async call paths now skip the legacy `FunctionEnv` and declaration instantiation (their scope covers `this`/`arguments`/`new.target`/`super`/Annex B, so the frame slots and capture context are all they read), finished generator and async-generator VMs return to the agent's pool through a shared release helper, and async rejection paths release resume handlers and VMs instead of leaking table entries. C7-5 landed: certified async-function and generator start now carve a flat `Frame` on `vm.stack` (parameters, `this`, TDZ markers, and the `arguments` inputs from the single-pass carve, with `Frame::args` recorded when the body observes `arguments`), suspend normalization keeps the frame segment and any recorded argument block at the bottom of `vm.stack` and compacts only the working region above `frame.base + frame.len`, and JIT resume derives `work_base` from the live frame instead of zero, so the suspended frame matches the active layout and `Frame::args`/`Frame::new_target`/`Frame::derived_this` survive suspend/resume while env-path bodies keep the legacy `SlotFrame` path. C6-1/C6-2 landed class constructors (base and derived) as certified flat-frame bodies: `this` rides the frame's this slot with the derived TDZ enforced by `Frame::derived_this`, a derived constructor always gets the slot and its completion reads it back, `PushSuperCtor`/`SuperCall` dispatch to a certified GetSuperConstructor reading the running constructor record's live `[[Prototype]]` (and `ConstructorKind::Derived`), default-derived constructors no longer build a `FunctionEnv`, and the parked-construct completion derives a frame-bound `this` from the parked Vm; instance fields/private methods/decorators keep the existing slow construct paths, constructors whose arrows capture `this` stay uncertified, and tail calls inside derived constructors fall back to normal calls so the frame-owned `this` survives. C6-3/C6-4 landed: arrows capturing lexical `arguments` and `new.target` certify (reserved capture markers are stored at entry after `CreateArguments` / from the frame's `new.target` and read through the context chain, with env-path arrows resolving them through the capture context), and classes and nested methods inside certified bodies no longer bail the enclosing body — the capture prepass walks heritage, computed keys, method/accessor bodies, field initializers and static blocks, nested non-arrow functions may use their own `super`/`new.target` (a closure reading private names keeps the enclosing body on the env path, because a certified context carries no private environment), class scopes are context-transparent for the static chain, and certified class declarations initialize their frame/context bindings directly. Remaining C6: class decorators, named class expressions shadowing an enclosing binding when heritage/computed keys evaluate, and arrow lexical `super`/private names (direct `eval` and `with` stay on the env path as M3 work); no C7 item remains (suspended certified frames are flat). Next: M3. Mechanism profiling of the object/member paths is deferred to the M1+M2 boundary because call-frame work sits in the same hot paths. The compiled member-store helper now serves deferred inline and slot-value fields through the validated shape cell (`deferred_field_write_at`) instead of falling back to a descriptor scan. C6-5 closed the captured catch-parameter, captured destructured for-of/for-in head, and captured Annex B block-function certification gaps (fresh per-evaluation/per-block capture environments plus capture-context slots); destructured catch parameters, captured lexical declarations inside loop bodies, and pattern-head destructuring in classic `for` heads remain on the env path for M3. M2 profile and gates (2026-12-21, binaries sha256 batch `78a33c6b` vs cur `e0565b0d`, dedicated 6-core VM): the call-lane mechanisms improved — `SLAG_LANE_STATS` per-call phase costs against the pre-M2 `f1211d8b` baseline: resize -40 to -60% on every row, restore -7 to -25% (deltablue -15%, raytrace -23%, box2d -25%, splay -21%, gbemu -10%), frame-build share of exec -10.7% richards, -12.8% deltablue, -27.8% raytrace, -18.7% gbemu, -15.7% splay (box2d's lane counter overflows and is ignored); lookup mixed (richards +16.7%, raytrace -19%, splay -14%), ctx ~flat, scratch mixed (richards +17.6%, deltablue -10.6%, splay -12.6%). End-to-end the 83-row corpus (3 interleaved best-of rounds, per-call min) is not a win against the pre-M2 baseline: jit 1599.0→1636.5 ms (+2.35%), register 1612.7→1639.3 ms (+1.65%), jitless 3402.2→3596.2 ms (+5.70%); a second 4-round run gave jit +3.11%, register -0.32%, jitless +4.05%. The recent C6/C7 commits are neutral vs the earlier M2 checkpoint (jit +0.34%, register -1.67%, jitless -0.64%); the regression accrued earlier in M2 (activation boxing and the store path are the candidates) and the jit delta is dominated by `language/statements/for-in/head-let-fresh-binding-per-iteration.js` (+21.4 ms of +50 ms); jitless regressions are broad (for-in +8%, method_call +12%, destructure +9%, nested_loops +10%, index_loop +17%, warm_store +13%, try_catch_loop +15%, closure_capture +13%). Corpus `perf stat -e instructions` totals are not a valid gate here: `--corpus` sizes each row's rep batch from a probe call, so totals move with the chosen reps (jit +0.47%, register +0.80%, jitless +5.21% in this run). Gates on HEAD `b42b7dd0`: workspace tests green (runtime 1378 lib, crux 380, jit 496, test262 3324), fmt/clippy/deny clean, test262 sweeps 0 fail (23,726 / 23,821 / 1,086 / 3,365), gc-stress 33/33 and 25/25, corpus differential 83 rows mismatches=0 across jit/register/jitless/node with mean gaps regGap 11.90, jitGap 11.85, jlGap 2.86.

R1 recovery (2026-12-21): unboxed `Vm::activation` back to an inline `Activation` on `Vm`, because the box's pointer indirection in the interpreter hot step/register loops caused the jitless corpus regression (the M2 profile's activation-boxing commit `9357f0c5`). `saved_activations` is now a traced `Vec<Activation>` held by value; the boxed spare pool and `VmScratch` activation copy are gone. `save_scratch` copies the caller activation into `saved_activations` and resets the inline activation's registers in place via `Activation::reset_for_nested` while preserving the env/identity fields; `restore_scratch` copies the saved activation back. `activation_ptr()` returns `&mut self.activation`, so the JIT's `JitCallContext::activation` contract and activation-relative `ACT_*_OFFSET` reads are unchanged (the `Vm` does not move while a run is active and `self_call_inline` repoints the shared ctx as before). The precise-root fix stays closed: `Vm::trace` walks `saved_activations` so a collection during a nested run keeps values reachable through the saved activation (`a_saved_activation_roots_its_values_across_a_collection` fails if that tracing is removed). `Vm` is 1088 bytes. Measurements on the dedicated VM against the pre-M2 baseline `f1211d8b` (`batch`) and the M2 checkpoint `b42b7dd0` (`m2e`): deterministic direct one-call instruction totals over all 83 corpus rows are jitless batch 75,552.5M / m2e 77,401.6M (+2.45%) / R1 75,438.5M (-0.15%), and register batch 37,068.5M / m2e 37,213.3M (+0.39%) / R1 37,150.3M (+0.22%); fixed 10-call per-row JIT instruction totals are m2e +0.42% and R1 +0.27% vs batch (R1 -0.15% vs m2e). Wall-clock 83-row corpus runs (3 interleaved best-of rounds, per-call min, adaptively-sized rep batches, mismatches=0) are noisy on the shared VM: run A gave R1 vs batch jit +1.35%, register +2.60%, jitless +0.53%, and run B jit -1.22%, register +1.38%, jitless +0.90% (m2e vs batch in those runs: jit -0.01%/+0.04%, register -0.17%/+0.41%, jitless +3.91%/+2.97%). `SLAG_LANE_STATS` (median of 3, richards/deltablue/raytrace/gbemu/splay): R1 keeps overall frame-build improvement vs batch (pre_cyc -1.4 to -8.3%, frame-build share -3.5 to -8.3%, scratch -1.1 to -14.7%, this -1.5 to -32.5%, restore -22.9 to -35.5%, ctx ~flat), but does not retain m2e's box-swap `phase_resize` sub-phase gain (R1 phase_resize ~= batch: raytrace R1 157.6 vs batch 157.7, m2e 73.7; the inline activation's save/restore copies the caller activation instead of swapping boxes). A boxed+`InlineCallFrame` alternative that kept the box stayed ~+7% on the 16-row jitless subset and was rejected. Gates for R1: `cargo fmt --all -- --check` and `cargo clippy --locked --workspace --all-targets -- -D warnings` clean; `cargo test --locked --workspace` green; test262 sweeps 23,726 language / 23,821 built-ins / 1,086 annexB / 3,365 intl402 all 0 fail (15 s deadline); gc-stress 33/33 and 25/25; corpus differential 83 workloads, 0 mismatches across jit/register/jitless/node modes.

M3 (compact fixed-width bytecode and interpreter) starts by porting `feature/core-isa` onto the M1/M2 cores. That branch already carries the shape the milestone needs: an 8-byte payload-free instruction (`isa.rs`), a per-body constant/operand pool and side tables (`core_body.rs`), a lowering from the current `Step` bodies (`lower.rs`), and an interpreter (`exec.rs`) behind a `SLAG_IR=core` seam that passed the four test262 areas and the corpus differential on the pre-M1 tree. The measured limit from the branch stays in scope: a compact encoding is a memory and compiler-input win, not a per-op interpreter win (13.77 ns/iteration against 11.35 on an arithmetic loop, 10.59 against 8.13 on an empty one, with the same fused loop body on both paths), so the M3 gate is language coverage, differential parity, and a clean lowering target for M4; the interpreter is then re-based on the flat `Frame`/activation core before M4 builds on it. The port keeps main's indexed `Map` (M1) instead of the branch's map change, drops the branch's `.agents/notes` edits (archived), and leaves `SLAG_IR=step` as the default until the core path passes the gates. The port is in the tree behind `SLAG_IR=core` (ENVIRONMENT.md); its super/derived-constructor ops were updated to main's M2 certified semantics (`vm_super_constructor`, `active_new_target`, `Frame::derived_this` bind-once and `mark_derived_this_bound`), and new `Step::ConstructFast` lowers to `Op::Construct` with the static count. Core mode currently marks bodies non-compilable because the existing JIT lowers `Step` indices; that limitation is removed when M4 lowers the core stream. Gates on the port: `cargo test --locked --workspace` green, fmt/clippy clean; test262 sweeps 23,726 language / 23,821 built-ins / 1,086 annexB / 3,365 intl402 all 0 fail in both `SLAG_IR=core` and default `step` mode; gc-stress 33/33 and 25/25 in core mode; corpus differential 83 workloads, 0 mismatches in core mode across jit/register/jitless/node.

M3 measurement slices (2026-12-21, dedicated VM, same binary via the `SLAG_IR` seam, 83 workloads, jitless): initial port (`/root/slag-m3` sha256 `b90e66c7`) direct one-call `perf stat -e instructions:u` step 77,310.6M vs core 109,908.3M (+42.16%) and corpus wall (best of 3 interleaved rounds, mismatches 0) step 3,554.8 ms vs core 5,791.2 ms (+62.9%); the core was already faster on exception paths (`control/try_catch_loop` -22.7% instructions / -18.3% wall, `language/statements/try/completion-values` -51.3% / -10.6%) and regressed on identifier/global reads and calls (`globals/nested_read` +320% instructions, `calls/recursive_fib` +309%, `builtins/math_intrinsics` +160%). First fix slice (porting the current interpreter fast paths into the core ops: `Op::LoadIdent` through `Vm::load_ident_value`, atom-based resolution, `do_construct_fast_stack`, `do_call_apply`, `update_global`, stack vector tail calls; `/root/slag-m3b` sha256 `33367884`) brought it to +29.25% instructions / +45.3% wall with globals down to +61.5%. Second slice (handler-only carrier in `run_core`, no per-activation `ScopeInfo`/`consts` clones; `/root/slag-m3c` sha256 `92cacd3e`) brought it to +17.38% instructions (77,322.9M vs 90,764.6M) and +22.7% wall (3,678.1 vs 4,512.5 ms), recursive_fib from +309% to +165.4% instructions (+205.2% wall). Remaining regressions: the three globals rows at +61.5% instructions, recursive_fib +165.4%, switch_dispatch +39.6%, template-literal evaluation-order +38.0%, generator_loop +37.5%, objects/own_read +21.3%. Third slice (whole-body `reg_ops` programs run on the shared register executor in core mode, numeric-root skips in the core unary/binary/compare/imm ops, `CoreBody` cached on `CompiledBody`, a cached handler-only carrier and a numeric fast path for switch tests; `/root/slag-m3d` sha256 `3d76246e`) brings the core to +5.33% instructions (77,413.3M vs 81,537.7M) and +9.5% wall (3,518.5 vs 3,853.7 ms, mismatches 0): recursive_fib is flat (+0.0% instructions, -0.8% wall), the three globals rows are +35.5%, the call-heavy rows left the list, and the remaining regressions are switch_dispatch +31.3% instructions / +37.6% wall, the globals rows +35.5%, objects/own_read +21.3%, generator_loop +13.1%, strings/concat_loop +13.2%, opcost/array_includes +13.4%; the core stays default-off until this gap closes. Fourth slice (`#[inline(always)]` on `backward_edge`; `/root/slag-m3e` sha256 `688ed114`): +4.83% instructions (77,410.2M vs 81,150.7M) and +7.6% wall (3,572.0 vs 3,841.7 ms, mismatches 0). Profiles after these slices put 62-85% of the remaining core rows' instructions in `run_core` itself (`switch_dispatch` 85%, `globals` 78%, `own_read` 62%): the residual is the compact instruction decode/dispatch cost, not a missing helper fast path (`own_read` +17.7%, the three globals rows +34.1%, `switch_dispatch` +30.8% instructions). Closing that needs fewer executed ops (core-ISA fusion/superinstructions) or the M4 compiled tier; the next milestone is M4 (one Cranelift lowering of the core stream), with the core staying default-off until then.

M4 (one Cranelift tier over the core stream) is scoped from the M3 code and the current `jit` crate. Reusable unchanged: the `(frame, stack, ctx) -> u64` entry ABI, `JitCallContext`/`JitHook`/`JitSlowPaths`/`JitHelpers` helper table, `ACT_*_OFFSET` activation layout, `ExecutableCode`, `cells`/`index_gate`, `emit_gc_probe` and the live spill slots in the traced working region, the `DISPATCH_DEOPT` runtime resume (mirrors live operands into `vm.stack`, writes `ip`, returns to the interpreter), `JitCache` eviction/retirement and `jit_info` marks. Replaced: the Step-indexed lift and feedback arrays, the per-step emitter, the shape admission predicate (`prefer_register_tier`/`OPT_MAX_STEPS`/`JIT_WORK_THRESHOLD` counting `body.steps.len()`), and `initial_jit_info()` which currently disables the JIT whenever `SLAG_IR=core`. The lowering target is `CoreBody` (`code`, `consts`, `side` tables, instruction-indexed `handlers` and handler carrier); the existing opt IR (`crates/jit/src/opt/ir.rs`) and its effect-based passes (fold, narrow, guard, mem2reg restricted to non-heap slots, cse, licm, dce, unbox, loop_counter, unroll, fuse_member_read) can be fed from a new `lift_core(&CoreBody)` instead of Step, while `scalar` and `inline` are the Step-coupled passes to re-derive or retire. Core instructions are de-fused (more ops than Step) and have no instruction-indexed feedback/report table yet, so work budgets, guard sites and deopt resume all key on core instruction indices; `CoreBody.handlers` already does. Three integration traps: whole-body `reg_ops`/`leaf_ops` bypass the core seam in `run_body_segment` and the leaf lanes (M4 must lower/compile LeafOp programs or absorb them into the core compiler); try/finally and suspension are declined by the current opt lift but supported by the per-step emitter (the single lowering must dispatch them through helpers or bail); `JitCache` pins and traces `Rc<CompiledBody>`, so core code must pin and trace its `CoreBody` pools the same way.

M4 slices, each behind `SLAG_CORE_JIT` (default off) with the default step path untouched and the gates: workspace tests, fmt/clippy, core and step test262 sweeps 0 fail, gc-stress samples, corpus differential mismatches=0 across active modes, deterministic instruction counts on the dedicated VM. M4-A (backend skeleton): `lift_core(&CoreBody)` for the straight-line/loop subset (Const/stack ops, local and context slots, numeric unary/binary/compare/update, jumps and fused compare tests, switch numeric test, completion/return) through the existing opt passes and `opt_lower`, reusing the runtime ABI, cache, cells/helpers and deopt runtime; unsupported bodies fall back per body to `run_core`; differential tests against the core interpreter cover the subset including NaN/-0/boundaries. M4-B (calls, guards, deopt, exceptions, suspension): call/construct/tail through the shared call funnel then the flat-frame protocol; add instruction-indexed feedback/report vectors on `CoreBody` and record them from the core interpreter; deopt writes the core instruction ip and resumes in the core interpreter; exceptions route through `CoreBody.handlers`/carrier; yield/await resume keyed on the core ip. M4-C (admission and cache): work/lifetime admission keyed on core instruction count, side-table size, loop depth and executed work/back edges, replacing the shape predicates; targets compile self-time <=5% on box2d/gbemu and jit >= jitless on box2d/gbemu/pdfjs; keep `SLAG_CORE_JIT`/old flags as A/B seams. M4-D/M5 (retire): delete the Step lift, per-step emitter, Step-indexed feedback/spec and dual Step/reg resume metadata, the register/certified lanes and finally the Step VM; keep the core interpreter as oracle, the semantic helpers, cells/helpers/cache/deopt runtime and the passes that still pay.

M4-A landed (2026-12-21) behind `SLAG_IR=core SLAG_CORE_JIT=1` (default off): `crates/jit/src/opt/lift/core.rs` lifts a `CoreBody` into the existing opt IR for a guard-free straight-line/loop subset (Const/stack ops, locals and contexts, scalar LoadGlobal/StoreGlobal, numeric binary/unary/compare/update, branches and fused compare tests, Switch numeric test, Completion/Return/ReturnUndefined/Nop/Typeof value) and reuses the Step-independent effect passes plus `opt_lower`; no guard or deopt site is emitted (a body that would need core-ip deopt resume is refused, and `compile_core` re-verifies guard-free before lowering). Refused bodies are remembered on `CoreBody::jit_info` and stay on `run_core`. `JitCache` holds core entries keyed by `Rc<CoreBody>` (first-entry compile, no eviction in M4-A; capacity refusal only), `CoreJitHook` shares the installed cache allocation and helper table with `JitHook`, and `run_core_jit_body` uses the same working-region/frame/GC-root discipline as `run_jit_body`. Corpus coverage is expectedly tiny for this slice: 282 core-body consultations gave 1 compiled and 281 refused because most bodies are `reg_ops`/`leaf_ops` register programs (still on the shared register path) or contain calls/members/classes/handlers outside the subset. Tests: three jit differential tests (M4-A subset, NaN/-0, unsupported fallback) plus `SLAG_CORE_JIT_STATS` diagnostics. Gates: workspace tests, fmt/clippy clean; test262 sweeps 0 fail in default step, `SLAG_IR=core`, and `SLAG_IR=core SLAG_CORE_JIT=1`; gc-stress 33/33 and 25/25 with core+jit; corpus differential mismatches=0 in all three modes. M4-B must absorb calls/constructs/members and the register-program bodies before M4-C admission has anything to measure.

M4-B1 landed (2026-12-21): core-JIT guard/deopt resume is core-instruction-ip addressed. The core lift records `Imm::CoreResume { ip, depth }` for guard sites (live operand-stack depth plus the core instruction to resume; `LoadContext`'s Number guard resumes at `at + 1` post-read, the probe `Check` at `at` pre-instruction), `opt_lower` validates the depth and writes the core ip to `Activation::ip`, and `run_core_jit_body` handles `DISPATCH_DEOPT` by restoring the live stack from `ctx.suspend_sp`, incrementing `CoreBody::deopt_retries`, clearing `jit_info`, and returning to `run_core_segment`, which falls through to `exec::run_core` at that ip (never into the Step interpreter). The cache retires the deopting entry and rebuilds guard-free. `guard` now runs in the core pass pipeline with `deopt_sites_are_core_resumable` replacing the guard-free refusal; no per-site feedback is needed for the current subset (member/call feedback tables deferred to M4-B2). Tests: a mid-loop context-read guard deopt with promoted frame slots and a live operand stack, and a forced probe deopt at a core ip, both matching the core interpreter. Gates: workspace tests (jit 501 lib), fmt/clippy clean; test262 sweeps 0 fail in default step, `SLAG_IR=core`, and `SLAG_IR=core SLAG_CORE_JIT=1`; gc-stress 33/33 and 25/25 core+jit; corpus differential mismatches=0 in all three modes; corpus core-JIT coverage is still 1 compiled / 281 refused.

M4-B2 landed (2026-12-21): calls, constructs, tail calls and register-body shapes enter the core lift. New opt IR ops `CallApply`/`CallEval`/`TailCall` lower through `Helper::CallApply`, `Helper::CallSlow` (direct_eval) and `Helper::TailCall` with `ctx.tail` handling. `lift_core` now handles `LoadIdent`, named/computed `GetMember`/`SetMember`, static-arity `Call` (plain, slot callee, apply/call, direct eval), `CallGlobal`, `CallSlot`, `CallIdent`, `CallIntrinsic`, `Construct` (static `a` -> `ConstructArgs`), `TailCall`/`TailCallGlobal`/`TailCallSlot`/`TailCallSelfCheck`, completion list forms 5/6 as no-ops, fused loop ops (`FastLoopBind`/`FastLoopStore`/`FastLoopHead`, `PushAcc`/`PopAcc`/`IncAcc`/`DecAcc`, `RunRegBody` through the shared leaf emitter with Step-indexed call/guard metadata suppressed), and models member/global hoist guards as always-miss jumps. `run_body_segment` attempts the core-JIT entry before the shared `reg_ops` path under `SLAG_IR=core SLAG_CORE_JIT=1`; `NoEntry` falls back to the existing register/leaf/core paths unchanged, `Deopt` resumes `run_core_interp`, and `TailReplaced` returns `VmOutcome::TailCall`. Corpus core-JIT coverage rises to 33 compiled / 255 refused across the 83 workloads (including the recursive-fib body and the 7,230-instruction interpreted-caller bench body); vector/spread calls, self-tail vector, closures, object/array literals, classes, super, destructuring, private/reference ops, try/handlers and suspension still refuse. Tests: differential calls/constructs/tail calls/fib, deopt-through-call, spread/vector fallback, fused-loop/register-body lift. Gates: workspace tests, fmt/clippy clean; sweeps 0 fail in all three modes; gc-stress 33/33 and 25/25 core+jit; corpus differential mismatches=0 in all three modes.

M4-B3 landed (2026-12-21): the core lift now covers the common remaining expression/statement families. Fixes and additions: `JumpIfTrue` stack delta, `JumpIfFalse` hoist guards as unconditional jumps, `Break`/`Continue` (refused when leaving a `for-in`/`for-of` span so cleanup stays in the interpreter), whole-pattern `Op::Destructure` via the shared `Op::CoreBindPattern` helper, `Op::NewRegExp` via `CoreRegExpLiteral`, register-body `LeafOp::BinRemConst`/`BuilderAppend`/`BuilderLength`/`LoadContext`, refusal of `for (using ...)` heads, and a `normalize_param_types` fixpoint for chained block-parameter types. Corpus core-JIT coverage rises to 289 compiled / 17 refused across the 83 workloads; the 17 refusals are 13 exception-handler bodies (`try`/`catch`/`finally`), 1 `Yield`, 1 `Await`, 1 template-substitution/tagged-template body and 1 `ArgsSpread` body. Gates: workspace tests, fmt/clippy clean; test262 sweeps 0 fail in all three modes; gc-stress 33/33 and 25/25 core+jit; corpus differential mismatches=0 in all three modes.

First core-JIT measurement (2026-12-21, `/root/slag-m4b3` sha256 `2b0e0206`, dedicated VM, 83 workloads, wall best of 3 interleaved rounds, mismatches 0): step_jit 1,640.5 ms, core interpreter (`SLAG_IR=core --jitless`) 3,845.3 ms (+134.4% vs step_jit), core_jit (`SLAG_IR=core SLAG_CORE_JIT=1`) 3,726.8 ms (+127.2% vs step_jit, -3.1% vs core interpreter). Loop and global rows improve sharply under core_jit (`arrays/typed_array` 29.4 -> 9.5 ms, `objects/many_objects_read` 22.7 -> 11.1 ms, `opcost/*` 0.3 -> 0.04 ms), but call-heavy rows regress badly (`calls/direct_leaf` 13.2 -> 60.5 core-interp -> 320.1 ms core_jit, `calls/method_call` 51.7 -> 368.3, `calls/closure_capture` 23.7 -> 173.4, `calls/recursive_fib` 53.2 -> 390.8, `calls/construct_churn` 45.4 -> 235.9). Profiles of `direct_leaf`/`recursive_fib` show core-mode calls paying the runtime `call_slow` -> `function::call_inner` -> `Vm::start`/`run_inner` -> `run_body_segment` trampoline per call (`carve_frame_activation`, `ContextStack::push`, `run_certified_call_nested_impl`, `core_body_for`, `Vec::resize`), not the step JIT's compiled-callee path; direct one-call instruction totals (-10.3% vs step_jit) are distorted by per-process compile cost. Call-path parity with the step JIT (entering core compiled bodies directly from the call helper/driver, leaf/certified lanes, no per-call trampoline or working-region churn) is the next slice's priority alongside the remaining handler/suspension/template/spread lifts before M4-C admission.

M4-B4 landed (2026-12-21): core-JIT call-path parity. The Step-JIT leaf/certified call lanes now resolve and fill their records from the core-JIT cache (`lookup_core_info_for`/`CoreBodyCache::jit_info`), `run_compiled_body_on` enters a compiled core body directly without the `Vm::start`/`run_inner`/`run_body_segment` trampoline, `globals_unshadowed_for` folds `env_constant` for core bodies, `record_certified`/self-call lanes are core-aware, and leaf deopt resumes in the core interpreter at the core ip via `Activation::core_deopt`. Semantic parity fixes surfaced by the sweeps: compiled-body helper error exits run the per-step cleanup ABI (`BuilderUnwind`/`DestructureCloseAll`/`ForOfCloseAll`) so a throwing setter inside compiled `for-of` closes iterators; legacy `.caller` reconstructs the active caller from the saved-activation chain; certified/leaf lanes refuse cross-realm callees; leaf bodies are exempt from speculative read guards so leaf-inline records can fill. Tests: compiled core caller uses the leaf/certified inline records, non-leaf calls match the interpreter, iterator-close-on-helper-error and legacy `.caller` semantics. Measurement on the dedicated VM (`/root/slag-m4b4` sha256 `4fa2d754`, 83 workloads, best of 3 interleaved rounds, mismatches 0): step_jit 1,616.4 ms, core interpreter 3,824.5 ms (+136.6% vs step_jit), core_jit 1,955.8 ms (+21.0% vs step_jit, -47.5% vs the previous slice). Call-heavy rows are now at or ahead of step_jit (direct_leaf 12.8 vs 17.9 ms, closure_capture 19.8 vs 29.5, method_call 61.1 vs 68.8, construct_churn 67.3 vs 88.1, recursive_fib 73.9 vs 70.2). Remaining regressions: `control/try_catch_loop` +408.5% (handler bodies still refused), `arrays/for_of_dense` +224.6%, `calls/apply_call` +174.5%, `objects/own_read` +172.2% and `opcost/obj_prop` +145.1% (member guards are modelled always-miss; no member/call feedback tables yet), `for-in/head-let-fresh-binding-per-iteration` +105.3%, `control/switch_dispatch` +65.4%, `template-literal/evaluation-order` +56.6% (TemplateSub still refused). Next: member/global feedback and cell guards plus the remaining handler/suspension/template/spread lifts before M4-C admission.

M4-B5 landed (2026-12-21): instruction-indexed feedback and member/global guards for core-JIT bodies. `CoreBody` gains a `feedback` store sized to `code.len()` (traced; call records hold callee Values) with the shared `runtime::feedback` helpers (`record_member_read_site`, `record_member_read_type_site`, `record_call_site`, `record_repeat_call_site`), and the core interpreter records at the Step site families (`Op::GetMember` map/type, `Op::Call`/`CallGlobal`/`CallSlot` callee observations). `lift_core` now models `JumpIfFalse` member/global hoist guards as real branches: member cell probe + hoist slot store + `HoistValueCheck`, or `GlobalsUnshadowed` + global cell probe + hoist check, all with `CoreResume` deopt metadata; for-of begin/bind-local latch through cached cursor side-table entries; switch disc/test lowered inline (numeric fast path with `+0/-0` equal, NaN unequal); global stores mirror the shared cell update; apply/call sites take the inline realm-intrinsic fast path with dense `ApplyArgsFill`; `fuse_member_read` runs in the core pass pipeline and the int-store/ToInt32 lowering was fixed for chained hoist-guard bodies (`opcost/obj_prop` now compiles). Tests: differential apply/switch/for-of/int-hoist loops (13 cases), core interpreter feedback recording, plus the existing core-JIT suite. Measurement on the dedicated VM (`/root/slag-m4b5` sha256 `b1c90fde`, 83 workloads, best of 3 interleaved, mismatches 0): step_jit 1,612.7 ms, core interpreter 3,878.4 ms (+140.5%), core_jit 1,831.1 ms (+13.5% vs step_jit; -6.4% vs the previous slice). `objects/own_read` improved from +172.2% to +108.2%, `obj_prop` from +145.1% to +147.7% (still a small row), and `for_of_dense`/`apply_call`/`switch_dispatch` left the top regressions. Remaining regressions: `try_catch_loop` +397.9% (handler bodies still refused), `obj_prop` +147.7%, `own_read` +108.2%, `for-in/head-let-fresh-binding-per-iteration` +105.6%, `template-literal/evaluation-order` +63.1% (TemplateSub refused), `frame_render` +39.2%, `concat_loop` +30.7%, `generator_loop` +10.1%. Next: remaining lifts (exception handlers, Yield/Await, TemplateSub/TaggedTemplate, ArgsSpread) then M4-C admission.

M4-B6 landed (2026-12-21): handler, suspension, template, spread and fallthrough lifts, reaching full corpus coverage (309 compiled / 0 refused). Exception handlers: `EnterTry`/`ExitTry`/`FinallyEnd`/`Throw` and handler-region abrupt control are lifted; compiled try bodies run natively, helper errors route through `dispatch_error` via the core instruction-indexed handlers/carrier, and catch/finally transfer to `run_core` at the target instruction. Suspension: `Yield`/`Await` lifted with `CoreSuspend` and core-ip resume; the generator/async resume driver uses a core-aware delegate check; `DISPATCH_RESUME`/`CoreJitRun::Resume`/`Suspended` added and `JitCallContext` carries the core carrier/control helpers. Templates/spread: `TemplateSub`/`TemplateJoin`/`TaggedTemplate` and `ArgsBase`/`ArgsPush`/`ArgsSpread`/vector `Call`/`TailCall`/`Construct` are lifted, and no-return fallthrough bodies compile. Sweep fixes: compiled-body helper errors dispatch to handlers; the certified/nested lane refuses core-JIT handler bodies and pushes a callee execution context (fixing closure directive-prologue resolution); the fused for-of array cursor is disabled for bodies that can transfer to the interpreter; `narrow`/`loop_counter` no longer fold `-0.0` constants to `Int(0)` (division/modulus/logical-and semantics). Still refused per body: `EnterWith`, `ForUsing`, named-function-expression `TailCallSelf`, some vector/apply forms. Known pre-existing core-interpreter discrepancy (not fixed): an outer `catch (e)` plus a same-named catch in a nested closure can raise a spurious TDZ ReferenceError under `SLAG_IR=core`; step mode is correct and the test262 sweeps do not hit it. Tests: differential try/catch/finally (helper errors, nested handlers, finally override, loop break/continue, for-of cursor, template error), generator next/return/throw/`yield*`, async/await, template substitution/tagged/`String.raw`, spread calls/constructors, fallthrough. Gates: workspace tests, fmt/clippy clean; test262 sweeps 0 fail in default step, `SLAG_IR=core`, and `SLAG_IR=core SLAG_CORE_JIT=1`; gc-stress 33/33 and 25/25 core+jit; corpus differential mismatches=0 in all three modes. Measurement (`/root/slag-m4b6` sha256 `bcd32421`, 83 workloads, best of 3 interleaved, mismatches 0): step_jit 1,618.8 ms, core interpreter 3,927.0 ms (+142.6%), core_jit 1,782.0 ms (+10.1% vs step_jit; -2.7% vs the previous slice). Remaining regressions: `opcost/obj_prop` +150.5%, `objects/own_read` +109.4%, `for-in/head-let-fresh-binding-per-iteration` +98.0%, `control/try_catch_loop` +81.7%, `app/frame_render` +54.2%, `template-literal/evaluation-order` +41.8%, `strings/concat_loop` +32.4%, `control/generator_loop` +7.7%, `calls/recursive_fib` +5.7%. Next: M4-C work/lifetime admission and cache policy.

M4-C landed (2026-12-21): work/lifetime admission and bounded cache for the core-JIT tier. `CoreBody` carries admission counters (`jit_work`, `jit_calls`, `jit_used`, `jit_evictions`, cached loop sites) fed by a `CoreWorkGuard` on core and register entries and backward jumps; the cached `Rc<CoreBody>` became a `OnceCell` with a non-cloning fast path and a deferred-state fast gate. Admission uses `units = instructions + 2*side_table_entries + 4*loop_sites`, `estimated_compile_ms = (0.5 + units * ms_per_unit) * 1.25` with an adaptively smoothed measured rate, and requires executed work >= `max(SLAG_CORE_JIT_WORK, estimated_compile_ms * SLAG_CORE_JIT_WORK_RATIO * SLAG_CORE_JIT_WORK_PER_MS)` (defaults 16384 / 2.0 / 100000). A process-wide budget (`SLAG_CORE_JIT_BUDGET_PCT=4`, with a 500 ms virtual elapsed head start so short workloads can compile their first hot bodies) admits compilations while measured compile time plus the estimate stays under the share; budget-declined bodies stay deferred and retry after more work, while lift/lower refusals remain sticky. The core cache now evicts least-used compiled entries when idle, retires in-flight code safely, clears `jit_info` on eviction, and rebuilds guard-free after a deopt. Knobs are documented in ENVIRONMENT.md; stats include `compiled`, `refused`, `deferred`, `budget_declined`, `evicted`, `compile_ms`. Dedicated-VM measurements: 83-row corpus wall (best of 3, mismatches 0) step_jit 1,633.8 ms, core interpreter 3,972.1 ms (+143.1%), core_jit 1,823.4 ms (+11.6% vs step_jit). Octane rows (interleaved best of 2, `--test262-object --test262-agent`, score in parentheses): box2d step 4,105 ms (1375), core jitless 4,201 ms (1208), core_jit 4,294 ms (1175, compiled=20, compile_ms=172.6 = 4.0% of wall); gbemu step 4,163 ms (3384), jitless 4,730 ms (2351), core_jit 4,718 ms (2352, compiled=27, 185.4 ms = 3.9%); pdfjs step 3,150 ms (2151), jitless 3,369 ms (1783), core_jit 3,367 ms (1815, compiled=17, 135.2 ms = 4.0%). The compile-share target (<=5% on box2d/gbemu) is met, and core_jit is at parity with core jitless on all three rows (box2d -2%, gbemu +0.3%, pdfjs +0.1%, within noise), but core_jit still trails step_jit on Octane scores (box2d 1175 vs 1375, gbemu 2352 vs 3384, pdfjs 1815 vs 2151) and the corpus (+11.6%) because the remaining codegen gaps (`own_read`/`obj_prop` member guards, for-in per-iteration bindings, template substitution, try/catch) are not admission-limited. Next: close those core-JIT codegen gaps to reach step-JIT parity before M4-D/M5 retirement.

M4-C2 (core-JIT codegen parity) landed (2026-12-21): fresh-object member reads now use the map-keyed shape-cell probe fallback in the compiled member guard (`objects/own_read` and `opcost/obj_prop` moved from top regressions to 0.59x/0.23x of step locally), deferred core-JIT callees are no longer poisoned into `call_slow` (a transient certified verdict re-probes once the callee compiles), `guard::run` flows liveness backwards through block params so guards only feeding calls are pruned, `IdentLoad` stays on the global-cell fast path for per-iteration-env bodies via `CompiledBody::has_direct_eval` (fixing the for-in fresh-binding row), string `+` uses `Helper::ConcatStrings`, and core runtime helpers borrow the cached `CoreBody` instead of cloning the `Rc` per call; the slice also adds typed frame loads, loop-slot promotion/inlining and native try/catch enter/exit lowering. Tests added for shape-probe member reads, deferred-callee re-probing, string concat loops, guard block-param flow and for-in fresh bindings. Corpus wall measurement (`/root/slag-m4c4`, 83 rows, best of 3 interleaved, mismatches 0): step_jit 1,678.4 ms, core interpreter 3,981.8 ms (+137.2%), core_jit 1,519.0 ms (-9.5% vs step_jit) — the first corpus measurement where core_jit beats step_jit. Octane interleaved best-of-2 (`--test262-object --test262-agent`, score in parentheses): box2d step 4,126 ms (1237), core jitless 4,476 ms (1134), core_jit 4,346 ms (1162) [compiled=20, compile_ms=181.7 = 4.2% of wall]; gbemu step 4,237 ms (3334), jitless 5,029 ms (2211), core_jit 4,585 ms (2432) [compiled=32, 174.7 ms = 3.8%]; pdfjs step 3,253 ms (2084), jitless 3,387 ms (1769), core_jit 3,489 ms (1719) [compiled=17, 144.5 ms = 4.1%]. Compile share stays under 5%; core_jit beats core jitless on box2d/gbemu and is ~3% behind on pdfjs; it still trails step_jit on Octane scores (box2d -6%, gbemu -27%, pdfjs -17%). Remaining corpus regressions: `app/frame_render` +24.4%, `builtins/promise_churn` +18.1%, `calls/interpreted_caller` +16.9%, `template-literal/evaluation-order` +12.3%, `builtins/async_churn` +4%, `control/generator_loop` +2.5%, `control/nested_loops` +2.4%. Next: remaining Octane/codegen gaps (call/ident/member preamble fusion, `frame_render` paint admission, promise/async helper paths) and pdfjs admission before M4-D/M5 retirement.

M4-D1 landed (2026-12-21): fused `LoadContext+UpdateValue+StoreContext` (and per-iteration form) into shared `ContextUpdate`/`PerIterUpdate` ops, `In`/`Instanceof` through the shared `BinarySlow` lowering, completion list subcases as no-ops, register-body computed member ops (`LeafOp::GetMemberComputed`/`StoreMemberComputed` -> `ElementLoad`/`ElementStore`, removing the gbemu `scanlineToRender` refusal), and a typed-array `length` inline fast path in `MemberGuard`/`MemberRead` (removing ~3.5M prototype-read helper misses in gbemu). Correctness fix: frame-slot promotion is skipped for core bodies containing try handlers so a helper-thrown error resumed in the core interpreter observes the frame slots at catch/finally. Admission was recalibrated (1.1 safety factor, small-body invocation ceiling `SLAG_CORE_JIT_INVOCATIONS=8192`, first-consult loop rule, `SLAG_CORE_JIT_BUDGET_PCT=2.4` with 4100 ms virtual credit, `SLAG_CORE_JIT_STATS=2` consult detail). Tests: fused context update/in/instanceof, computed member ops in register loops, typed-array/string length reads. Measurement (`/root/slag-m4d1`): corpus wall (83 rows, best of 3, mismatches 0) step_jit 1,659.8 ms, core interpreter 3,999.5 ms (+141.0%), core_jit 1,474.6 ms (-11.2% vs step_jit); `template-literal` and `frame_render` left the regression list, remaining rows are <= +8.9% except the tiny `interpreted_caller`. Octane interleaved best-of-2: box2d step 4,219 ms (1341), jitless 4,299 ms (1178), core_jit 3,873 ms (1164) [compile 182.9 ms = 4.7% of wall]; gbemu step 4,531 ms (3730), jitless 4,804 ms (2318), core_jit 4,641 ms (2404) [204.1 ms = 4.4%]; pdfjs step 3,183 ms (2111), jitless 3,387 ms (1754), core_jit 3,332 ms (1815) [167.8 ms = 5.0%]. Compile share stays at/under 5%; core_jit beats core jitless on gbemu/pdfjs and is about even on box2d, but the Octane scores still trail step_jit (box2d 1164 vs 1341, gbemu 2404 vs 3730, pdfjs 1815 vs 2111) because core-JIT compiles ~30-55 Octane bodies under the share cap vs step's ~140, so per-body compile cost and hot-body scheduling are the remaining lever. Also noted, pre-existing and unfixed: a core-interpreter handler-coverage off-by-one when the throwing core instruction is the last one in the try region (throws uncaught under `SLAG_IR=core`, step correct; sweeps do not hit it). Next: lower core-JIT compile cost / improve hot-body scheduling under the 5% share cap, then M4-D/M5 retirement.
