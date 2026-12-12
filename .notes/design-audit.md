# Design audit: a naive core with fast paths bolted on

**Status: audit, 2026-12-12, against `d1ed5ef5`.** This is not a cut list. It is the answer to "why do the measured micro-cuts keep coming back to zero", and the argument for changing what we build next.

Method: read the hot structures and their fallbacks, measured the layout with a throwaway `size_of` test (reverted), traced the cold paths end to end, and ran micro-probes on the two that looked measurable. Every claim below is either measured here or cites the file it comes from.

---

## The verdict

The engine is not slow because of a missing optimisation. It is slow because **every fast mechanism is a special case over a naive core**, and the special cases decline often. A certified body gets frame slots, an accumulator, register runs, leaf inlining and a compiled body; everything the certifier declines falls to a string-keyed, allocation-per-evaluation, linear-scan interpreter. The 64.5x Octane gap is the *fallback* being 10-100x off, not the fast path being 20% short.

The corpus census already says how often the fast path is taken: 29 of 83 workloads lower every body they compile; the other 54 stop on a call-, control-, or literal-shaped step. A `proto_method_call` loop dispatches ~10 steps per iteration against the canonical loop's 2.

That is why the last two sessions ended in zeroes: they improved the fast path (dispatch, the intrinsic check) in a tier the scored rows do not use, or improved a mechanism whose *share* of the row was under 2%. The rules did not block bigger work — the *unit of work* (one micro-cut, one 2% row gate) excluded it.

---

## The measured footprint

`size_of` on the hot structures (temporary test, reverted):

| type | bytes | what it is | reference |
|---|---|---|---|
| `Value` | **8** | NaN-boxed value | good |
| `Step` | **184** | one bytecode instruction | V8 Ignition: 1-8 B/op |
| `LeafOp` | 48 | one register-lane op | |
| `CompiledBody` | 752 | one compiled body (Rc'd) | |
| `ScopeInfo` | 464 | frame/slot layout | |
| `Handler` | 64 | one try handler | |
| `Vm` | **1440** | one activation's machine | |
| `ExecutionContext` | 128 | one call's context record | |
| `DeclarativeEnv` | 80 | one environment record | |
| `JsObject` | **416** | one object (16 inline fields) | V8: 3 words + in-object |
| `Function` | **584** | one closure | V8: tens of bytes |
| `Map` | 136 | one shape | |
| `JsString` | 48 | one string box | |
| `Property` | 40 | one property descriptor copy | |
| `JsError` | 56 | the error type in every `Result` | |
| `Result<Option<Property>, JsError>` | 56 | every property read's return | |

---

## Findings

Ordered by (ceiling × reversibility). Each one names the fast path that hides it, so the size of the fallback gap is visible.

### 1. The bytecode is a fat AST with no constant pool — `Step` is 184 bytes, 236 variants

The `Step` enum (`ir.rs:217`) has **236 variants** and every one is 184 bytes because a handful of closure/literal variants carry big payloads inline: `CreateArrow` carries `Option<JsString>` (48 B, the name) plus a `Vec<BindingElement>`, `ArrowBody`, two chain descriptors and a site cell; `CreateFunction` carries another 48 B name; `RegExpLiteral` carries two `JsString`s (96 B); `PushStr(JsString)` carries 48 B.

Two consequences, one measured:

- **No constant pool.** `Step::PushStr(text)` executes `Handle::new(text.clone())` — a fresh GC box per evaluation (`ir/cold.rs:2348`). Measured on a loop body that fragments (so the step path runs): string literal **175 ms** vs number literal **164 ms** per 2M iterations, i.e. **+5.5 ns per evaluated string literal**. The register-lane lowering turns the same step into `LoadConst(pre-boxed Value)` and disappears — which is exactly the fast-path-over-naive-core pattern.
- **The compiler eats 184 bytes per op.** A 300-step body is 55 KB of `Vec<Step>`; the Cranelift pipeline's input (lift → SSA → regalloc) is proportional to it. This is the §1.2 "shrink the IR" lever in the Octane plan, and it is a format problem, not a pass problem.

Maintenance is the third consequence: 236 variants are matched in **`lower_step`**, the **interpreter dispatch**, the **JIT `emit_step`** (371 `Step::` references in `crates/jit/src/compiler.rs`; 1403 in `runtime/src/ir.rs`), the **lifter**, `trace`, `step_targets`, the stack-depth walk and `--print-bytecode`. The "four-file mirror" trap in the skill is a symptom: every new op is a manual keep-in-lockstep edit.

**Fix.** (a) A per-body constant pool: `Step::PushConst(u32)` over a traced `Vec<Value>`, which also kills the per-push boxing. (b) Indices, not payloads, for the rare data: site cells, chains, names, regexp sources in a per-body side table. (c) Target ≤ 24 bytes/step (16 is reachable); that is a 7-11x shrink of the compiler's input and of every body's IR.

**Cost/risk.** Wide but mechanical; the interpreter and the JIT change together (they must anyway). Validation is the existing sweep corpus — no semantics change if the pool is traced and the indices are per-body.

### 2. Property access crosses the atom/string boundary twice per cold read

`get_member_name`'s cold path (`ir.rs:11496`) does:

```text
crux::lookup(atom)            // atom -> JsString: reverse scan of a <=64-entry
                              // thread memo, else the PROCESS-GLOBAL Mutex interner
  -> context::get_property(&JsString)
  -> PropertyKey::from_js_string
  -> crux::intern(units)      // string -> atom again: recent list + 256-slot table,
                              // else the same global Mutex
```

So one cold member read converts an atom to a string and back, and can take a global lock twice, to look up a property that was keyed by an atom in the bytecode all along. `JsString` is 48 bytes, so the round trip is also 96 bytes of copying.

**Fix.** Make `AtomId` the property key end to end (`PropertyKey::Atom(AtomId)` — a symbol is already a handle); materialize a `JsString` only for `Object.keys`, `for-in`, diagnostics and `toString`. The interner then disappears from every property path.

**Cost/risk.** Medium: it touches `crux`'s key type and every key-construction site, but the JIT's field offsets are unchanged. The interner stays for the parse path.

### 3. Shapes are linear scans

`Map::find` is `self.descriptors.iter().position(|(k, _, _)| k == key)` (`crux/map.rs:211`) and `field_offset` is another scan. The Option-3 vector-free state routes **every own-property lookup** through it (`object.rs:3130`, `props_deferred`), so an n-property object's reads are O(n) shape walks, and building it is O(n²) descriptor comparisons. The JIT's value cells and map cells front this on hot shapes — another fast path over a linear core.

**Fix.** A descriptor index per shape (atom → slot) built once at fork, or a hash on the shape's descriptor vector for n over a threshold (the object property vector already does exactly this at 16, `object.rs:3148`).

**Cost.** Low-medium, contained in `crux/map.rs`; the shape is immutable once forked, so the index is built once.

### 4. Environments are name-scanning vectors

`DeclarativeEnv.bindings` is `Vec<(JsString, Binding)>` and both `has_binding` and `get_binding_value` are `iter().any(...)` with `JsString` **content** equality (`env.rs:859`, `env.rs:1150`). `resolve_binding` walks the chain calling `has_binding` per level, then reads the value with a second scan — so an access at depth d is up to 2·d·N string comparisons. The `shared`/`slots` run path is faster but still resolves the *name* by a scan before the indexed load.

This is the ~5x gap the construct-churn note recorded between the certified frame-slot body and the env path, and it is what a body pays whenever certification declines.

**Fix.** A per-env `AtomId → slot` index (interned compare, small hash above a threshold), and have the compiler emit `(depth, slot)` for the uncertified path too, leaving name resolution to genuine dynamic cases (`with`, direct eval, sloppy `delete`).

### 5. The object header is a cache zoo — `JsObject` is 416 bytes

`JsObject` (`object.rs:1241`) carries, besides `id`, `kind`, `prototype`, `map`, 16 inline `Value`s (128 B), `extensible`, and the property vector: mirrors for the JIT (`array_dense`, `typed_array`), two version counters (`generation`, `named_version`), a chain-clean epoch (`store_chain_clean`), a prototype flag (`is_prototype`), a deferred-vector flag, and a lazy `property_index`. Up to three representations of the same property set exist at once (map descriptors, inline fields, vector), with a documented invariant between them.

The arena's 16-byte granularity means field-shrinking alone is instruction-neutral (the `slag-object-layout` skill measured this); the cost is **allocation volume and GC scan** — 416 B per object against V8's three words plus in-object slots.

**Fix.** Move the caches to the shape or a side table keyed by object id; keep one authoritative property store; target ~120-160 B. The win is on allocation-heavy rows (gbemu, `construct_churn`), not on a tight arithmetic loop.

### 6. Closures are 584-byte allocations

`Function` is 584 bytes, so every closure allocates ~1 KB including its object part, and the site machinery (`shared_params`, `shared_body`, `SiteCell`, the shared `Rc<CompiledBody>`) exists to amortize it. The measured floor is ~1.4 µs/closure. V8's closure is tens of bytes because everything stable lives in the shared function info.

**Fix.** Split the immutable record (code, source, params, shape) from the per-closure cells (environment, name, prototype): allocate the shared record once per site, the closure as a small object. This is the single largest per-allocation win available and the corpus already has rows that price it.

### 7. The call ladder: a `Vm` per call and five lanes

Every non-leaf call takes a 1440-byte `Vm` from a pool, resets it (mandatory: `vm.stack[..len]` is traced), pushes a 128-byte `ExecutionContext`, and returns it. The leaf lanes (leaf-inline, register leaf, step leaf, compiled leaf) exist purely to avoid this, and each lane has save/restore contracts that the skill documents as a page of traps (accumulator, loop counter, `leaf_frame_offset`, context stacks, completion).

**Fix (long term).** One activation stack for args/locals/context ids, with the leaf lanes becoming the only path. This is the "interpreter redesign" item: highest risk, and it deletes a large part of the trap surface rather than adding to it.

### 8. The regexp engine is a backtracking AST walker

`regexp/engine.rs` runs an explicit task stack. Each choice point does `Rc::from(self.tasks.as_slice())` (`engine.rs:498`) — it **copies the whole remaining continuation** — and keeps a `HashMap<(usize, usize), ()>` memo, with a 5M-step budget as the safety valve against exponential patterns. The corpus row is 25x node and the Octane row is 218x.

**Fix.** Compile to a small instruction program (`Inst` vec + pc) and run a pike VM for the no-backreference case (linear time, no continuation copies), backtracking only where captures or backreferences require it. This is the highest return per unit of risk in the engine; it is a contained crate (`crates/regexp`, ~5.6k lines) with a conformance sweep already in place.

### 9. O(#globals) per call in the certified script lane

`ScriptGlobalFlush`/`Reload` iterate **every declared global** around **every call** in a top-level loop (`ir/cold.rs:2761`, `:2791`); the value-equality fast path skips the store, not the scan. A script with G globals and a call in a hot loop pays 2G cell probes per call.

**Fix.** A per-callee "may observe globals" summary (the certified-function analysis already computes exactly this), or flush only the names the callee can reach.

### 10. The interner is a process-global `Mutex` in a single-threaded engine

`static INTERNER: OnceLock<Mutex<Interner>>` (`string.rs:700`); every miss takes a process-wide lock. The hot paths work around it with a per-thread 64-entry reverse-scan memo and a 256-slot fingerprint table, which is why `lookup` and `intern` appear in the profiles at all.

**Fix.** A per-agent (or thread-local) interner. Cross-agent identity is the only reason for a global one, and the facade can key by text at the boundary.

### Smaller, already-known

- `own_property_keys` allocates a `Vec` per enumeration; `for-in` keeps a cached list but the general path does not.
- Weak-table compaction and the per-level ephemeron fixpoint are documented in the scaling-defects skill.
- TypedArray `sort` is already a stable merge sort (the insertion sort was fixed).
- `Map`/`Set` have a hash index; `find_index` is only the collided fallback.

---

## What is well designed (do not touch)

- `Value` is 8 bytes and NaN-boxed — a clean win over `enum { Number(f64), ... }`.
- The arena allocator, 16 inline fields and dense arrays with a hole sentinel.
- The rope/small-string split: a ≤16-unit string lives in its box, and appends are rope nodes.
- The accumulator loop path with a raw-f64 counter and caller-slot argument aliasing — the two structural levers that measurably paid (5-9 ns/iter).
- Leaf inlining, when it fires, is a real ~82 ns/call saving.
- The measurement discipline: same-binary seams, amplified probes, the corpus differential, per-row gates. This audit is itself only possible because the engine is measurable.

---

## Programs, not cuts

The findings are architectural, so the response should be programs with phase gates, budgets and kill criteria (see the proposal in the previous discussion). Ordered by ceiling/risk:

### P1 — Compact bytecode (weeks)

Phases: constant pool + `PushConst` (kills the 5.5 ns/literal and the boxing) → index the rare payloads (site/chain/name/regexp) → shrink `Step` to ≤ 24 B → collapse the duplicated arm sets where the JIT and the interpreter can share one op definition.

**Referees.** IR bytes per body (`--print-bytecode` + `size_of`), `SLAG_JIT_COMPILE_MS`, compiled-code quality on the mixed rows, the interpreter's ns/step on the canonical loops, and the 43%-fragmented corpus rows.
**Kill criterion.** If `Step` is ≤ 32 B and the codegen ms/body has not fallen by ≥ 20% on the compile-heavy rows, stop.

### P2 — Atom-keyed properties + resolved environments (weeks)

Phases: `PropertyKey::Atom` end to end (no interner on the property path) → a descriptor index per shape → `(depth, slot)` resolution for uncertified bodies → a per-agent interner.

**Referees.** `store_slot`/member-read ns on gbemu/splay/regexp (the census numbers), the env-path rows (`globals/*`, `construct_churn`), and the opt-hurts six.
**Kill criterion.** If the member store on gbemu and the env rows move < 10% after the key change, stop before the shape index.

### P3 — Regexp VM (1-2 weeks)

Phases: compile to `Inst` → pike VM for backref-free patterns → backtracking only for captures/backrefs.

**Referees.** The regexp corpus row (25x) and the Octane regexp row (218x), plus the built-ins regexp sweep.
**Kill criterion.** If the corpus regexp row does not improve ≥ 2x, stop.

The three are independent and each is measured by a metric that no micro-cut can move. P3 is the cheapest and most certain; P1 has the widest blast radius (it helps every row through the compiler's input); P2 is the biggest ceiling (it is the fallback gap).

---

## What this means for the rules

The gates are not the problem, and lowering them would be a mistake. The problem is that a *commit* is the unit of work and a per-commit 2% row gate cannot express a structural change. The amendments worth making:

1. **Programs are first-class.** A structural change is a written program (target metric, phase table, budget, rollback point, kill criterion). Per-commit row gates apply to optimization cuts; a program gates at phase boundaries on "no row below its phase-0 value".
2. **Price the target before building.** Every proposal states the cost it removes, that cost's share of the scored metric, and the expected end-to-end delta. If the share is under ~2%, it is a spike, not a cut.
3. **A two-binary A/B cannot price a change smaller than the release layout** (measured this session: a 3 ns/call win moved the jitless corpus -5% to +1.5% depending on build). Price with the same-binary seam, confirm with an amplified standalone row, and only then treat the corpus delta as a gate.

These belong in a skill (`structural-programs`), not the `.rules` body; `.rules` keeps the one-line pointer.
