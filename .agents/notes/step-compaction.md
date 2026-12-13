# Step compaction (P1): inventory, target layout, and sub-tasks

- Date: 2026-12-13
- Measured at: `98c3f4a551422781b7907e7c1c5361fb1e2485cb` (`98c3f4a5`, branch `main`)
- Scope: phase 3 of `.agents/notes/programs/core-structural.md` ("P1: compact
  bytecode"). This note is an inventory and a design; it changes no behavior.
- Companion decisions: `.agents/notes/adr/007-fat-step-bytecode.md` (one `Step`
  stream is the IR for both tiers; the register lane is a lowering, never a
  second IR).

## 1. Measured at HEAD

I measured `size_of::<Step>()` with a temporary `#[cfg(test)]` probe in
`crates/runtime/src/ir/bytecode.rs` and removed it afterwards. The tree was
clean apart from the two untracked working directories that were already
there.

| Type | Bytes |
|------|------:|
| `Step` | **184** |
| `Value` | 8 |
| `crux::AtomId` | 4 |
| `crux::Span` | 8 |
| `crux::string::JsString` | 48 |
| `Option<JsString>` | 48 |
| `crux::property::PropertyKey` | 16 |
| `Vec<T>` (`T = AtomId`, `usize`, `Stmt`, …) | 24 |
| `Box<[T]>` | 16 |
| `Box<T>` | 8 |
| `syntax::ast::TemplateLiteral` | 56 |
| `syntax::ast::Function` | 80 |
| `syntax::ast::ArrowBody` | 32 |
| `syntax::ast::BindingPattern` | 32 |
| `syntax::ast::BindingElement` | 136 |
| `Option<BindingElement>` | 136 |
| `syntax::ast::Block` | 32 |
| `syntax::ast::ForBinding` | 128 |
| `crate::function::SiteCell` | 8 |
| `crate::function::OuterChain` | 16 |
| `crate::function::PerIterationChain` | 16 |
| `ir::RelLimit` | 16 |
| `ir::FastLoopVar` | 16 |
| `ir::CompoundRhs` | 16 (inferred: same shape as `RelLimit`) |
| `BinaryOp` / `AssignOp` / `UpdateOp` / `UnaryOp` / `Intrinsic` / `ApplyKind` / `ImportPhase` | 1 |

The enum has 237 variants (the ADR records 236 at `1624b5d6`, so one was added
since); `step_stats::VARIANT_COUNT` agrees. Of those, 162 carry a payload: 119
keep it inline and 43 move the dominant part to a side table. The other 75 have
no payload.

The largest variant sets the 184. `ObjectAccessorComputed { get: bool, param:
Option<BindingElement> (136), body: Block (32), span: Span (8) }` has 177 bytes
of payload, which rounds to 184 with the tag. `ObjectAccessorName` adds an
`AtomId` and comes out the same size. Next are `CreateArrow` (~160) and the
by-value `ForBinding` variants (128). This is inferred from the field sizes, not
measured per variant, but it agrees with the ADR's 184 at `1624b5d6`.

The first slice already landed: `CompiledBody::consts: Vec<Value>` and
`Step::PushConst(u32)` behind `SLAG_CONST_POOL` (`compile.rs::intern_const`,
`const_pool_enabled`). `Step::PushStr(JsString)` remains the seam-off fallback.

## 2. Variant inventory

Classification used below:

- **Hot**: dispatched in certified-body inner loops. The `cold.rs` split leaves
  about 40 variants in the hot core.
- **Warm**: normal function, class and iteration bodies.
- **Cold**: the handlers in `cold.rs` (class, destructuring, generator,
  iteration, literal, scope, try).

Destination values:

- **inline**: the field lives in `Step`.
- **`consts`**: an entry in `CompiledBody::consts` (a `Value`, addressed by u32).
- **table**: a per-body side table addressed by u32; the table is named.

Every `usize` field (slot, depth, index, step target, count) becomes a `u32`.
`Option<usize>` and `Option<AtomId>` become a sentinel: `u32::MAX`, or a
reserved 0 where 0 is never valid. The field stays 4 bytes.

### 2.1 Trivial variants (no payload): 75

These keep the tag only:

`Pop`, `Dup`, `Dup2`, `GetMemberComputed`, `GetMemberComputedKeep`,
`GetSuperComputedKeep`, `GetSuperComputed`, `ThisValue`, `GetSuperBase`,
`SuperThisCheck`, `GetSuperKeyComputed`, `DestructureBegin`,
`DestructureNext`, `DestructureRest`, `DestructureObjCoercible`,
`DestructureObjKeyComputed`, `DestructureObjKeyStore`, `DestructureObjKeyGet`,
`DestructureClose`, `DestructureObjEnd`, `ResolveMemberRefComputed`,
`GetVarReference`, `GetVarReferenceThis`, `PutVarReference`,
`PopVarReference`, `ResolveSuperRefComputed`, `SetChainShort`,
`ClearChainShort`, `DeleteMemberComputed`, `DeleteSuper`, `TypeofTop`,
`TailCallSelfVector`, `TailCallSelfCheckVector`, `PushSuperCtor`, `SuperCall`,
`NewTarget`, `ArrayBegin`, `ArrayElement`, `ArraySpread`, `ArrayHole`,
`ArrayEnd`, `ClassHeritage`, `ClassKeyToPropertyKey`, `ObjectBegin`,
`ObjectKeyToPropertyKey`, `ObjectSpread`, `TemplateSub`, `ArgsBase`,
`ArgsPush`, `ArgsSpread`, `ResetCompletion`, `NormalizeCompletion`,
`ListBegin`, `ListEnd`, `LeaveBlock`, `FinallyEnd`, `EnterWith`,
`LeaveIterTdzEnv`, `ForInRestore`, `ForOfRestore`, `ForOfClose`,
`AsyncForOfNext`, `AsyncForOfRestore`, `AsyncForOfClose`, `SwitchDisc`,
`SetCompletion`, `PushAcc`, `PopAcc`, `IncAcc`, `DecAcc`,
`InvalidAssignmentTarget`, `Return`, `YieldStarBegin`, `AsyncYieldStarBegin`,
`ImportMeta`.

### 2.2 Inline payload variants: 119

The payload stays in `Step`. Sizes are payload bytes, now and after the change,
tag excluded.

| Variants | Payload | Now → after | Hot? |
|----------|---------|------------:|------|
| `Push(Value)` | `Value` | 8 → 8 | hot |
| `BinaryImm { op, imm }` | `BinaryOp, f64` | 9 → 9 | hot |
| `Unary(UnaryOp)`, `Binary(BinaryOp)` | 1-byte op | 1 → 1 | hot |
| `LoadLocal{slot}`, `StoreLocal{slot}`, `FusedStoreLocal{slot}`, `InitLocal{slot}`, `Inc{slot}`, `Dec{slot}` | `usize` | 8 → 4 | hot |
| `UpdateLocal { slot, op, prefix }` | `usize, UpdateOp, bool` | 10 → 6 | hot |
| `GetMemberName{name}`, `GetSuperName{name}`, `FusedStoreGlobal{name}`, `LoadIdent{name}`, `ResolveVarIdent{name}`, `ResolveMemberRefName{name}`, `ResolveSuperRefName{name}`, `SetFunctionName{name}`, `DeleteIdent{name}`, `DeleteMemberName{name}`, `TypeofIdent{name}`, `LoadGlobal{name}`, `StoreGlobal{name}`, `ResolveIdentStore{name}`, `StoreIdent{name}`, `IncGlobal{name}`, `DecGlobal{name}`, `ForOfBindGlobal{name}` | `AtomId` | 4 → 4 | hot/warm |
| `GetPrivate{atom}`, `ResolvePrivateRef{atom}`, `PrivateIn{atom}` | `AtomId` | 4 → 4 | warm/cold |
| `AssignIdent { name, op, set_name }` | `AtomId, AssignOp, bool` | 6 → 6 | warm |
| `AssignMemberName { name, op }`, `AssignSuperName { name, op }`, `AssignPrivate { atom, op }` | `AtomId, AssignOp` | 5 → 5 | warm |
| `AssignMemberComputed{op}`, `AssignSuperComputed{op}`, `PutVarReferenceOp{op}` | `AssignOp` | 1 → 1 | warm |
| `UpdateIdent { name, op, prefix }`, `UpdateMemberName { … }`, `UpdateSuperName { … }`, `UpdatePrivate { atom, op, prefix }`, `UpdateGlobal { name, op, prefix }` | `AtomId, UpdateOp, bool` | 6 → 6 | warm |
| `UpdateMemberComputed{op,prefix}`, `UpdateSuperComputed{op,prefix}` | `UpdateOp, bool` | 2 → 2 | warm |
| `ObjectInitComputed{set_name}` | `bool` | 1 → 1 | warm |
| `ObjectInitName { name, set_name, shorthand }` | `AtomId, bool, bool` | 6 → 6 | warm |
| `ArrayFast{count}` | `u32` | 4 → 4 | warm |
| `DebugCheck{span}`, `Construct{span}`, `Throw{span}`, `Await{span}` | `Span` | 8 → 8 | cold |
| `Call { direct_eval, span }` | `bool, Span` | 9 → 9 | warm |
| `CallFast { argc, direct_eval, span }` | `u8, bool, Span` | 10 → 10 | hot |
| `CallIntrinsic { kind, argc, span }`, `CallApply { argc, kind, span }` | `u8, u8, Span` | 10 → 10 | warm |
| `CallFastSlot { slot, argc, span }`, `CallFastIdent { name, argc, span }` | `usize/AtomId, u8, Span` | 13 → 13 | hot/warm |
| `CallFastGlobal { name, argc, direct_eval, span }` | `AtomId, u8, bool, Span` | 14 → 14 | hot |
| `TailCallFast { argc, direct_eval }`, `TailCall { direct_eval }`, `TailCallSelf { argc }`, `TailCallSelfCheck { argc }` | `u8/bool` | 1–2 → 1–2 | warm |
| `TailCallFastGlobal { name, argc }`, `TailCallFastSlot { slot, argc }` | `AtomId/usize, u8` | 5 → 5 | warm |
| `SaveCompletion{handler}`, `RestoreCompletion{handler}`, `EnterTry{handler}`, `Exit{after}`, `DestructureUndef{use_default}`, `SwitchTest{case}`, `Break{target}`, `Continue{target}`, `TypedArrayLengthHoist{target}` | `usize` | 8 → 4 | cold |
| `Jump(t)`, `JumpIfFalse(t)`, `JumpIfTrue(t)`, `JumpIfFalseKeep(t)`, `JumpIfTrueKeep(t)`, `JumpIfNullishKeep(t)`, `JumpIfNotNullishKeep(t)`, `JumpIfChainShort(t)` | `usize` | 8 → 4 | hot |
| `JumpIfLtImm`, `JumpIfLeImm`, `JumpIfGtImm`, `JumpIfGeImm`, `JumpIfEqImm`, `JumpIfNeqImm` | `usize, f64, usize` | 17 → 16 | hot |
| `JumpIfLtGlobalImm`, `JumpIfLeGlobalImm`, `JumpIfGtGlobalImm`, `JumpIfGeGlobalImm` | `AtomId, f64, usize` | 17 → 16 | hot |
| `ForInBegin{top,end}`, `ForInNext{done,back}`, `AsyncForOfBegin{top,end}`, `ForOfNext{done,back}`, `AsyncForOfTest{done}` | `usize` ×1–2 | 8–16 → 4–8 | warm |
| `ForOfBegin { top, end, cursor }` | `usize, usize, (usize,usize)` | 16 → 16 | warm |
| `ForOfNextBindLocal { slot, done, back, cursor }` | `usize×3, (usize,usize)` | 20 → 20 | warm |
| `ForOfBindLocal{slot}` | `usize` | 8 → 4 | warm |
| `LoadContextSlot{depth,index}`, `StoreContextSlot{depth,index}`, `LoadPerIteration{depth,index}`, `StorePerIteration{depth,index}` | `usize, usize` | 16 → 8 | warm/cold |
| `InitContextSlot{index}` | `usize` | 8 → 4 | cold |
| `UpdateContextSlot{depth,index,op,prefix}`, `UpdatePerIteration{depth,index,op,prefix}` | `usize, usize, UpdateOp, bool` | 18 → 10 | warm/cold |
| `BuilderBind{slot:Option<usize>}`, `BuilderStore{slot:Option<usize>}` | `Option<usize>` | 16 → 4 (sentinel) | cold |
| `YieldStarNext{done}`, `AsyncYieldStarNext{done}`, `AsyncYieldStarInspect{done}` | `usize` | 8 → 4 | cold |
| `YieldStarResume{loop_top,done,yield_at}`, `AsyncYieldStarResume{loop_top,done,inspect}` | `usize` ×3 | 24 → 12 | cold |
| `Yield{delegate}` | `bool` | 1 → 1 | cold |
| `ImportCall{has_options,phase}` | `bool, ImportPhase` | 2 → 2 | cold |

### 2.3 Variants that move their payload: 43

A u32 index replaces the payload. Where a field stays inline, the table says so.

| Variant | Current payload | Destination |
|---------|-----------------|-------------|
| `PushStr(JsString)` | 48 | `consts` (fold into `PushConst`, or keep `PushStr(u32)`) |
| `RegExpLiteral { pattern, flags }` | 2 × 48 | `regexps` |
| `TemplateJoin { quasis }` | `Box<[JsString]>` 16 (+48/quasi) | `templates` |
| `TaggedTemplate(TemplateLiteral)`, `TailTaggedTemplate(TemplateLiteral)` | 56 | `template_literals` |
| `CreateFunction { … }` | ~104 | `closures` |
| `CreateArrow { … }` | ~160 | `closures` |
| `FunctionDeclInit { … }` | ~64 | `closures` |
| `ObjectMethodName { name, function }`, `ObjectMethodComputed { function }` | 84 / 80 | `closures` (name stays inline) |
| `ObjectAccessorName { … }`, `ObjectAccessorComputed { … }` | ~184 | `closures` (name stays inline) |
| `FunctionDecl { stmt }` | 8 | `declarations` |
| `EnterBlock { decls }` | `Vec<Stmt>` 24 | `declarations` |
| `CatchBind { param, decls }` | ~56 | `declarations` |
| `EnterLoopEnv { kind, decls }` | ~32 | `declarations` (kind stays inline) |
| `ClassBegin { class, key_count }`, `ClassFinish { class, binding, key_count }` | 16 / ~20 | `declarations` |
| `Destructure { pattern }`, `DeclInit { pattern }` | 32 | `patterns` |
| `UsingInit { pattern, is_await }` | 32 | `patterns` (`is_await` stays inline) |
| `ForInBind { left }`, `ForOfBind { left }`, `AsyncForOfBind { left }` | 128 | `for_bindings` |
| `PerIteration { names }`, `EnterIterTdzEnv { names }`, `EnterPerIteration { names }` | `Vec<JsString>` 24 | `name_lists` |
| `ObjectFast { names }` | `Box<[AtomId]>` 16 | `name_slices` |
| `CreateArguments { slot, mapped }` | `Option<Vec<AtomId>>` 24 | `name_slices` (`slot` stays inline) |
| `DestructureObjRest { excluded }` | `Vec<PropertyKey>` 24 | `excluded_keys` |
| `DestructureObjKey { key }` | `PropertyKey` 16 | `property_keys` |
| `ScriptGlobalFlush { pairs }`, `ScriptGlobalReload { pairs }` | `Box<[(usize, AtomId)]>` 16 | `global_pairs` |
| `HoistMemberGuard { … }` | ~88 | `member_guards` |
| `HoistGlobalGuard { … }` | ~40 | `global_guards` |
| `RunRegBody { ops }` | `Box<[LeafOp]>` 16 | `reg_bodies` |
| `CallFastSlotStore { …, arg_slots, … }` | `Vec<usize>` 24 | `arg_slot_lists` (slots/span stay inline) |
| `CallFastGlobalStore { …, arg_slots, … }` | `Vec<usize>` 24 | `arg_slot_lists` (name/slot/span stay inline) |
| `FusedCompoundLocal { slot, op, rhs }` | `CompoundRhs` 16 | `compound_rhs` (slot/op stay inline) |
| `JumpIfRelLimit { op, slot, limit, target }` | `RelLimit` 16 | `rel_limits` (op/slot/target stay inline) |
| `FastLoopHead { … }` | ~56 | `loop_heads` |
| `FastLoopBind { var, num }`, `FastLoopStore { var, num }` | 24 | `loop_vars` (`num` stays inline as sentinel u32) |

### 2.4 Side tables (contents)

Each table is a `Vec<T>` on `CompiledBody` (or in a `SideTables` bundle). The
`Step` carries the u32 index.

| Table | Element type | Holds |
|-------|--------------|-------|
| `consts` (exists) | `Value` | pooled string literals |
| `regexps` | `(JsString, JsString)` | RegExp `pattern`, `flags` |
| `templates` | `Box<[JsString]>` | template `quasis` |
| `template_literals` | `TemplateLiteral` | tagged-template ASTs |
| `closures` | `ClosureSite` (enum: function expr, arrow, decl-init, method, accessor) | the `Function`/`BindingElement`/`Block` AST, `strict`, `named`, `OuterChain`, `PerIterationChain`, `SiteCell` |
| `declarations` | `DeclSite` (enum: function decl, block, catch, loop-env, class-begin, class-finish) | block/class AST and decl lists |
| `patterns` | `BindingPattern` | destructuring/decl/using patterns |
| `for_bindings` | `ForBinding` | for-in/of head bindings |
| `name_lists` | `Box<[JsString]>` | per-iteration / iter-TDZ names |
| `name_slices` | `Box<[AtomId]>` | `ObjectFast` keys, mapped `arguments` names |
| `excluded_keys` | `Box<[PropertyKey]>` | object-rest exclusion keys |
| `property_keys` | `PropertyKey` | object-pattern constant key |
| `global_pairs` | `Box<[(u32, AtomId)]>` | script flush/reload `(slot, name)` pairs |
| `member_guards` | `MemberGuardSite { reads, prim_slots, numbers, int_slots, target }` | LICM member guard |
| `global_guards` | `GlobalGuardSite { reads, env, target }` | LICM global guard |
| `reg_bodies` | `Box<[LeafOp]>` | register-lowered loop body |
| `arg_slot_lists` | `Box<[u32]>` | fused call-store argument slots |
| `compound_rhs` | `CompoundRhs` | fused compound RHS |
| `rel_limits` | `RelLimit` | fused relational limit |
| `loop_heads` | `LoopHeadSite { var, op, limit, inc, body_start, after }` | fused loop head |
| `loop_vars` | `FastLoopVar` | fast-loop counter binding |

### 2.5 Constant pool

The existing `consts: Vec<Value>` takes `PushStr` and any literal whose `Value`
would otherwise be duplicated in every body. `RegExpLiteral` keeps its two
`JsString`s in `regexps`, since they are not `Value`s. Any table holding a
`Value`, `JsString`, `PropertyKey` or `LeafOp` (`RegOperand::Const`) is a GC
edge and must be traced by `Trace for CompiledBody`; see `slag-gc-rooting`. The
existing pool is traced already and is the model to follow.

## 3. Target layout and byte budget

Goal: `size_of::<Step>() <= 32` (program target 24; 16 reachable).

```
Step (align 8)
  tag      : u8       1 byte   (237, or 236 after folding PushStr, < 256)
  payload  :         20 bytes   (the largest variant after moves)
  padding  :          3 bytes  (tag + 3 pad bytes fill 24)
  ------------------------------------------------
  stride   :         24 bytes
```

Largest surviving payloads:

- `ForOfNextBindLocal { slot: u32, done: u32, back: u32, cursor: (u32,u32) }`
  = 4 + 4 + 4 + 8 = **20**.
- `CallFastSlotStore { callee_slot: u32, arg_slots: u32, store_slot: u32,
  span: Span }` = 4 + 4 + 4 + 8 = **20**.
- `JumpIf*Imm { slot: u32, imm: f64, target: u32 }` and
  `JumpIf*GlobalImm { name: AtomId, imm: f64, target: u32 }` = 16.
- `YieldStarResume`/`AsyncYieldStarResume` = 12.

**Stays inline:** `Value` (8), `Span` (8), `f64` (8), `AtomId` (4), all
slots/depths/targets/counts (`u32`, 4), small enums and bools (1), the for-of
cursor (`(u32,u32)`, 8).

**Moves out:** every `JsString`, `PropertyKey`, `BindingPattern`, `ForBinding`,
`Function`, `BindingElement`, `Block`, `TemplateLiteral`, `Vec<T>`, `Box<[T]>`,
and the composite `RelLimit` / `FastLoopVar` / `CompoundRhs` (all 16+), per
§2.3/§2.4.

**Budget check.** With 237 variants (under 256) the tag fits in one byte. The
largest payload is 20 bytes, so the stride rounds to 24: 20 of payload, 1 of tag,
3 of padding. That clears the 32-byte gate with 8 bytes to spare. If a move is
missed and some payload is 24 bytes, `Step` lands at 32 and still passes; 25 or
more fails. Getting to 16 means moving `Span` and the `f64` immediates
(`BinaryImm`, `JumpIf*Imm`, `JumpIf*GlobalImm`) to tables as well, which this
slice does not attempt.

## 4. Ordered implementation sub-tasks

Interpreter, compiler and JIT all consume the same enum, so this is one stacked
change and only the final state is gate-green. T1 settles the interface; after
that, T2 to T6 touch disjoint files and separate agents can work in parallel.

**T1: IR types and side tables.**
Files: `crates/runtime/src/ir/bytecode.rs` only.
Define `SideTables` and the element structs, change every `Step` field type
(`usize`→`u32`, payload→index), update `Trace for Step`, add
`CompiledBody::side` and `Trace for CompiledBody`. Add `side.push_*` helpers so
the compiler never touches the `Vec` layout.

**T2: Compiler emission, fixups, stack depth.**
Files: `crates/runtime/src/ir/compile.rs` only.
Emit a table entry at each moved-payload site; patch `Fixup`s into u32 targets;
`max_stack_usage` gains the side tables (it reads `TemplateJoin.quasis.len()`,
`CallFast*.arg_slots.len()`, `ObjectFast.names.len()`); `step_targets` reads u32;
update the three `CompiledBody { … }` constructors.

**T3: Interpreter.**
Files: `crates/runtime/src/ir/vm.rs`, `crates/runtime/src/ir/cold.rs`.
Resolve payloads through `body.side.<table>[idx]` in `run_inner_inner` and the
`cold_*` handlers; the handlers that take `_body` now use it. `cold_literal`,
`cold_class`, `cold_destructure`, `cold_generator`, `cold_scope` are the bulk.

**T4: JIT lowering.**
Files: `crates/jit/src/compiler.rs`, `crates/jit/src/opt/lift/mod.rs`,
`crates/jit/src/helpers.rs`.
Thread `&SideTables` through `Lowerer` and the SSA `emit_step` signature; resolve
indices at lower time. `step_targets` (compiler.rs) and `stack_delta`
(opt/lift/mod.rs) read u32. Helper ABI is unchanged: the runtime helper still
receives a step index.

**T5: JIT helper mirror and test bodies.**
Files: `crates/runtime/src/jit.rs`, `crates/jit/src/lib.rs`.
The `JitSlowPaths`/`JitCallContext` functions that read `steps[step]` resolve
the payload from `body.side`; update the `make_body` constructors and any test
that builds a moved-payload step.

**T6: Debug dump, census, unit tests.**
Files: `crates/runtime/src/ir/debug.rs`, `crates/runtime/src/step_stats.rs`,
`crates/runtime/src/ir/tests.rs`, `crates/runtime/src/eval.rs` (tests only).
`debug.rs` resolves indices so `--print-bytecode` stays readable; `step_stats`
updates `VARIANT_COUNT`/`VARIANT_NAMES`/`variant_index` if `PushStr` is folded;
`ir/tests.rs` and the `eval.rs` test helpers that destructure `RunRegBody { ops }`
and `FastLoopHead { var }` resolve the table.

Dependencies: T1 comes before T2 to T6. T4 needs T1's `SideTables` shape. T5
needs T4's helper ABI, which does not change, so T5 can start once T1 lands.

## 5. Code sites that change (at `98c3f4a5`)

- **IR definition:** `crates/runtime/src/ir/bytecode.rs`: `Step` (L175–1435),
  `Trace for Step` (L1437), `CompiledBody` (L2120), `Trace for CompiledBody`
  (L2726).
- **Compile/emit:** `crates/runtime/src/ir/compile.rs`: `Fixup` (L8),
  `Compiler` (L149), `intern_const` (L1239), `emit` (L1245), `resolve` (L1505),
  `compile_literal` (L5309), `compile_template` (L7448),
  `emit_script_global_flush/reload` (L6794/L6823), `max_stack_usage` (L7794),
  `step_targets` (L8086), `compile_body` (L10899), `compile_statements`
  (L11002), `compile_eval_in_frame` (L11070).
- **Interpreter:** `crates/runtime/src/ir/vm.rs`: `run_inner_inner` (L6138;
  `ObjectFast` arm L6384, `ForOfNextBindLocal` L6464, cold dispatch L6763).
  Then `crates/runtime/src/ir/cold.rs`: `cold_async_` L38, `cold_call` L127,
  `cold_class` L364, `cold_destructure` L754, `cold_generator` L958,
  `cold_iteration` L1477, `cold_literal` L1569, `cold_misc` L1907,
  `cold_scope` L2754, `cold_tryctl` L3209.
- **JIT lowering:** `crates/jit/src/compiler.rs`: `step_name` L945,
  `step_targets` L1012, `Lowerer` fields L1073, `new` L1452, `emit_step` L7698.
  Then `crates/jit/src/opt/lift/mod.rs`: `lift_impl` call sites L358/L404,
  `stack_delta` L741, `emit_step` L1161, test `body` L3415. And
  `crates/jit/src/helpers.rs`: `Helper`/`JitHelpers` (ABI unchanged).
- **JIT helper mirror:** `crates/runtime/src/jit.rs`: `JitCallContext` (L744),
  `JitSlowPaths` (L1161+), the helper functions reading `steps[step]`. Then
  `crates/jit/src/lib.rs`: `make_body` (L893).
- **Debug/disassembly:** `crates/runtime/src/ir/debug.rs`:
  `debug_print_body` (L7), `debug_body_to_string` (L59) (the `{step:?}`
  fallback at L51/L112 prints indices unless resolved).
- **Census:** `crates/runtime/src/step_stats.rs`: `tag` (L135),
  `VARIANT_COUNT` (L289), `VARIANT_NAMES` (L293), `variant_index` (L536),
  `count_step` (L808).
- **Tests:** `crates/runtime/src/ir/tests.rs` (L546 `CallApply`, L961
  `PushConst`/`PushStr`), `crates/runtime/src/eval.rs` tests
  (`RunRegBody` L4465+, `FastLoopHead` L5495), the `make_body` tests in
  `crates/jit/src/lib.rs`, `crates/jit/src/opt/lift/mod.rs`, and
  `crates/runtime/src/jit.rs`.

## 6. Gates

Run these in CI order. None may be waived, and the phase is green only when all
of them pass.

- **Corpus differential (exact):** `just corpus` must report `mismatches=0`
  across jit / register / jitless / node on every scored row.
- **test262 (affected areas, 0 fail / 0 crash / 0 hang):** `just sweep language`,
  `just sweep built-ins`, `just sweep annexB`, `just sweep intl402`. The
  closure, class, object-literal, template, destructuring and regexp fixtures
  are the affected sets.
- **GC:** `just gc-stress` (new tables are GC edges; the traced pool is the
  precedent).
- **Workspace:** `cargo test --workspace` (`just test`).
- **Lints:** `cargo clippy --workspace --all-targets -- -D warnings`
  (`just clippy` adds fuzz and both quickjs skins).
- **Format:** `cargo fmt --all -- --check` (`just fmt-check` adds the fuzz
  manifest).
- **Sanity:** `just bench` (`--jit-bench`, 16/16 `result-ok`) is a probe, not a
  gate.

## 7. Kill criterion and how to measure it

The program's criterion: if `Step` reaches 32 bytes or less but codegen ms/body
has not fallen by at least 20% on the compile-heavy rows, stop the phase.

Measure at the phase boundary, on the VM, per program §5:

1. **`size_of::<Step>()`**: assert with a `#[test]` (`<= 32`; record the exact
   value). Record variant count.
2. **IR bytes/body**: `steps.len() * size_of::<Step>()`, summed and averaged
   over the compile-heavy rows; compare to the 184-byte baseline (7–11x expected
   shrink).
3. **Codegen ms/body**: `SLAG_JIT_COMPILE_MS=1` (`crates/jit/src/lib.rs`,
   `JitCache::lookup`), per-body compile milliseconds on the compile-heavy rows
   (gbemu, mandreel, the opt-hurts six, pdfjs).
4. **Protocol**: same-binary seam, interleaved `A B A B`, min-of-each, rotate
   the arm order on odd rounds, a control row the change cannot touch, VM idle
   before each run. Record in `.agents/notes/perf.md` with commit, node version,
   and machine.
5. **Never-worse check**: no scored or corpus row below its phase-0 value;
   `jit/reg >= 0.95` on every scored row.

If the 20% codegen gate fails, roll the phase back at its rollback commit. The
old `Step` stays behind the seam until the gate passes. Do not tune the compile
model against a compact IR that did not pay.

## 8. Outcome (2026-12-13): attempted, measured, rolled back

T1 to T6 were implemented. All correctness gates passed: workspace tests,
clippy with `-D warnings`, fmt, the corpus differential (`mismatches=0` over 83
rows), test262 language/built-ins/annexB/intl402 at 0 fail, GC stress, and
16/16 jit-bench. `Step` measured 24 bytes and the step array across gbemu,
mandreel, typescript, zlib, box2d and pdfjs fell from 40.46 MiB to 5.28 MiB
(7.66x).

The codegen criterion failed. Compile milliseconds on those rows moved by
−1.6%, +3.3%, −0.8%, −2.7%, −2.0% and −2.0% respectively, where the phase
required −20%. Four of the six rows carry 4 to 17% round-to-round noise, so the
honest reading is flat. Wall time was flat too, except pdfjs at 5.65 to 4.54 s.

Cranelift's cost is per step and per CFG edge, not per input byte, so a smaller
step array does not buy compile time. The change was reverted; the measurement
is in `.agents/notes/perf.md` and the patch is saved at `scratch/t1t6.patch`.
A retry needs fewer executed steps or a cheaper lift.
