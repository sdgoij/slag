# Slag performance redesign — the real plan (replaces the earlier micro plan)

This supersedes the previous `.notes/v8-parity-plan.md` content. The earlier
plan chased JIT passes; that was wrong. The losses are in the **object property
model** and the **builtins**, not in the JIT's emitting of them. Read §0 first.

Owner: next agent. Do not add more speculative notes — update this file.

---

## 0. The one-paragraph diagnosis

Slag is slower than *interpreters* because its per-operation cost is high in two
core places, and the JIT faithfully reproduces both:

1. **Every property access is a global hash-probe, not a per-site cache.**
   `o.x` lowers (opt tier `Op::MemberRead`, per-step `emit_member_cell_probe`) to:
   load `obj.map` → load `map.id` → hash `(map_id ^ name) & mask` → load the
   cell's `map_id`/`name`/`slot` → compare two/three fields → branch → load.
   ~8–12 instructions. V8's inline cache is `cmp [obj.map], EXPECTED; jne miss;
   mov v, [obj+offset]` — 2–3 instructions, because the expected map and offset
   are cached **at the call site**, not in a global table. This is the object
   rows (`compound_assign` 10.3×, `warm_store` 8.4×, `many_objects_read` 8.8×,
   `proto_read` 2.5×, and Octane raytrace/deltablue/earley 200–280×).
2. **The builtins are generic Rust, 6–10× slower than V8's C++**:
   `map_churn` 8.7×, `set_churn` 8.0×, `hof_methods` 8.2×, `split_join` 6.3×,
   `slice_concat` 7.6×, `search_slice` 7.5×, `char_ops` 7.6×, `object_keys` 5.0×,
   `promise_churn` 11.3×, `async_churn` 8.5×, `typed_array` 9.6×, `destructure` 4.4×.
   These are **mode-independent** (same Rust under `--jitless`), which is exactly
   why an interpreter can beat Slag.

The core VM arithmetic/dispatch is fine: `arrays/index_loop` 1.7× jitless,
`for_of_dense` 0.8× (Slag faster), `concat_loop` 0.9×. **Do not touch the JIT
passes until §4.1 and §4.2 are done** — they are downstream of the real cost.

Falsified earlier, do not re-chase: deopt/refusal storms (0 deopts, 0 refusals),
helper-call elimination (18M/run removed = net-neutral), GC (6% of raytrace wall),
context-read helpers (~1.5 ns). Detail in `.notes/octane-dashboard.md`.

---

## 1. Guardrails (unchanged, non-negotiable)

Correctness first: a miss is a **fallback to the slow helper**, never a wrong
value. Before every commit: `cargo test --workspace`,
`cargo clippy --workspace --all-targets -- -D warnings`, and all 83 corpus rows
result-identical across out/jit/jitless/register. Every perf claim is a
same-session measurement (seam for <5%, interleaved min-of-N otherwise). Never
sweep test262 with timeout >15 s. Docs ship in the commit.

---

## 2. Measurement harness (reuse)

- Build `cargo run -q -p xtask -- build -p cli`.
- Corpus: `./target/release/slag.exe --corpus tools/corpus/workloads/<family>`;
  node `node tools/corpus/run_node.js tools/corpus/workloads/<family>`.
- Octane: `python scratch/baseline_octane.py --rounds N`;
  node `cd javascript-zoo/bench && node -e "globalThis.print=(...a)=>console.log(...a); require('./<row>.js')"`.
- Interleaved A/B `python scratch/timework.py <exe> <workload.js> "SEAM=1,SEAM=0" <N>`.
- `SLAG_JIT_STATS=1`, `JIT_HELPER_STATS=1` (sort by **count = field 3**),
  `JIT_DUMP_IR=1`, `JIT_DUMP_CLIF=1`, `SLAG_TRACE=inline`, `--gc-trace`,
  `SLAG_OPT=0`, `SLAG_TIER_GATE=0`.

---

## 3. Architecture pointers (verified this session)

- Per-step named read: `crates/jit/src/compiler.rs::emit_member_cell_probe`
  (~line 2045): loads `obj.map`, `map.id` (`crux::map::MAP_ID_OFFSET`), hashes
  `(map_id ^ name) & (MEMBER_CELLS-1)` into `ctx.member_map_cells`, compares
  `map_id`/`name`, reads `slot`, inline `in_fields[slot]` below `INLINE_FIELDS`
  (`crux::object::INLINE_FIELDS=8`) else `Helper::GetMemberMapSlot`.
- Opt-tier named read: `Op::MemberRead` (`crates/jit/src/opt/ir.rs`) lowered in
  `crates/jit/src/opt_lower.rs::lower_inst` (~line 1040) as a **value-cell**
  probe (`member_value_cells`, keyed `obj.id() ^ name`, compares
  id/name/generation). Fused by `opt/pass/fuse_member_read.rs`.
- Object model: `crates/crux/src/object.rs` — `JsObject { map: Cell<Option<Handle<Map>>>,
  in_fields: [Cell<Value>; 8], ... }`, `map_field(slot)`, `map_set(key, value)`.
  Map cells: `crates/runtime/src/ir.rs` `MemberMapCell { map_id, name, slot }`,
  `MemberValueCell { id, name, generation, value }`, `MEMBER_CELLS`.
- The map-slot helper: `crates/runtime/src/jit.rs::get_member_map_slot` — reads
  `obj.map_field(slot)` after the compiled shape probe validated the map.

---

## 4. Work plan (ordered by measured impact)

### 4.1 Per-site monomorphic property IC (the biggest single lever)

**Goal:** turn `o.x` from a global hash-probe (~10 instrs) into a per-site cache:
`cmp [obj.map_ptr], SITE_MAP; jne miss; mov v, [obj + SITE_SLOT_OFF]` (~2–3),
plus a `jne` to the existing slow path. Applies to reads and writes, both tiers.

**Design (V8 inline-cache, Go-style):**
- Give each member-access site a small mutable data word in the compiled body
  (a `MemberReadCell { map_id: u32, slot: u32, valid }`; one per site, in the
  same side table as `LeafCallRecord`/`MemberValueCell` — see how `cells.rs`
  exposes fixed-offset arrays to the JIT). The site's code reads
  `[site_cell].map_id`, compares to `obj.map.id`, and on match loads
  `in_fields[slot]`.
- On a miss (different map, first run, or `slot >= INLINE_FIELDS`), fall to a
  fill helper that resolves `(obj.map, name) -> slot` (reuse `map_field` /
  `get_member_map_slot`), writes the site cell, and returns the value; the site
  keeps working (no deopt). Only `slot < INLINE_FIELDS` gets the inline fast
  path; vector-stored slots stay on the helper.
- Guards required on the fast path: receiver is an Object (tag), `obj.map` is
  non-null, `map.id == site_cell.map_id`, `in_fields[slot]` not uninitialized
  (a hole → slow, the prototype chain must be consulted).
- **Stores** (`o.x = v`, `o.x += v`): same site cache (map_id, slot); fast path
  is a write-barrier + `in_fields[slot] = v` when the map matches and the
  descriptor is a writable data property. On any mismatch/writability doubt →
  existing `set_member_name` / `AssignMemberName` helper. Read
  `slag-property-writes` skill first: the two in-place store disciplines
  (bump-on-mutate vs no-bump + refresh the read cell) and the deferred
  function-property barrier are load-bearing.
- Keep the existing map/value cells as the fill source; do not delete them until
  the site IC subsumes them.

**Why it's sound:** a map id pins the descriptor layout (the transition
discipline), so a matching map id means `slot` is correct for that object. The
uninitialized check covers boilerplate holes. Everything else falls back.

**Correctness tests to add:** polymorphic site (two maps alternating) still
returns right values and does not thrash (bounded miss rate); a hole/prototype
property; a getter (must not be read as a data field — the map descriptor must be
a data property, not accessor, or fall back); an accessor that throws; a frozen/
non-writable property store.

**Measure/gate:** `objects/compound_assign` (10.3×), `objects/warm_store` (8.4×),
`objects/many_objects_read` (8.8×), `objects/proto_read`; and Octane `raytrace`,
`deltablue`, `earley`. Expect large drops. Gate on the whole `objects` family
result-identical + test suite; the fast path must be a `<5%`-measurable win on the
`own_read` row via a seam (`SLAG_PROP_IC=0` restores the hash probe).

**Risk:** this is the highest-value and highest-risk change. Build it behind a
`OnceLock` seam, land the read path first (measure), then the write path.

### 4.2 Rewrite the hot builtins (the "interpreter beats us" rows)

Each is a separate, bounded slice — do the biggest first. For each, the fix is
almost always a **dense/flat fast path that avoids per-element generic machinery
and extra allocation**:

- **Map / Set** (`map_churn` 8.7×, `set_churn` 8.0×, `map_get`/`map_set`):
  `crates/runtime/src/builtins/` + `crates/crux` Map. A hash map with per-op
  allocation/hashing of boxed keys is the suspect. Fast path: canonical
  (Smi/String) keys hashed without boxing; no allocation on get; reserve on set.
- **Array HOFs** (`hof_methods` 8.2×): `forEach`/`map`/`filter`/`reduce`
  (`builtins/array.rs`). Fast path: dense-array loop reading `elements()` directly
  (the `slag-dense-arrays` skill), calling the callback without rebuilding an
  args vector per element.
- **String split/join/slice/search/char** (`split_join` 6.3×, `slice_concat` 7.6×,
  `search_slice` 7.5×, `char_ops` 7.6×): `builtins/string.rs` +
  `crux::string`. Fast path: flat-string byte scanning (`JsString::as_slice` on a
  Flat), preallocated result arrays, no per-char `JsString` allocation. Read
  `slag-strings` first (Sliced-window trap, flatten-once cache, rope thresholds).
- **Object.keys / values / entries** (`object_keys` 5.0×): dense map-descriptor
  enumeration without materializing a Vec per call where the shape is stable.
- **Array slice/concat** (`slice_concat` 7.6×): dense `memcpy` of `ArraySlots`
  elements; concat a fast dense×dense path.
- **Promise / async** (`promise_churn` 11.3×, `async_churn` 8.5×): the job/microtask
  machinery and per-then closure allocation (`builtins/promise.rs`,
  `builtins/async*`). Profile the per-promise allocation count first.
- **Typed arrays** (`typed_array` 9.6×): ensure element access is a direct
  load/store with the canonical-index gate, no `_seq` float↔int software sequences
  (grep the CLIF for `_seq`), no per-access bounds re-derivation.
- **Destructuring** (`destructure` 4.4×): the `Destructure*` steps' per-key work.

**Method per builtin:** `JIT_HELPER_STATS`/`JIT_DUMP_IR` won't help (builtins are
Rust); instead instrument allocation count (`SLAG_MEM_STATS=1` / `--gc-trace`)
and compare the per-op cost (row ms / iteration count from the workload). Add a
fast path, gate on that row + the family result-identical + tests.

### 4.3 Type feedback → unboxed arithmetic (compounds with 4.1)

Once a property read is a cheap IC, its **value type** still arrives boxed and
`Unknown`, so `v.x * v.x` stays guards+box. Record the read cell's observed value
type; when it is consistently `Number`, type the read `Type::Number` and let
`pass/unbox` emit raw `f64` arithmetic. **Prerequisite:** confirm a value-cell
type change (number→string) bumps the generation the guard checks — read
`crates/crux/src/object.rs` `MemberValueCell` and the write path; if not, add the
bump first. Gate: raytrace/deltablue plus richards.

**Measured verdict (C0 probe, `SLAG_MEMBER_TYPE_FEEDBACK`): not worth building as
scoped.** The prerequisite is absent (a value *type* change at a fixed slot does
not bump the generation — it is the no-bump+refresh discipline in
`deferred_field_write_at`/`write_data_property_slot`), so a typed read would have
to carry a value-tag guard and deopt. More decisively, the only cheap place to
record the read's result type is the interpreter's `Step::GetMemberName`, and that
step does **not** run for the reads 4.3 targets: the hot loops are compiled (JIT)
or lowered to the register/leaf tier (`RunRegBody`, whose named read is a separate
`LeafOp`), so the recorder is blind to exactly the hot compiled reads a typed read
would optimize. Measured coverage of hot reads is ~0 on the default build; even the
fully-interpreted ceiling (all reads at "consistently Number" sites) is only ~31%
(raytrace), ~29% (deltablue), ~1.7% (earley-boyer) of reads, and >2/3 of reads
sit at sites that latch non-Number. Recording itself is cheap on the compiled rows
(~noise, <2%), but the coverage is the blocker. Reaching the hot tier would mean
recording on the compiled inline read — a per-read cost, which is the cost 4.3 was
meant to avoid. Detail: `.notes/member-type-feedback.md`.

### 4.4 Inlining (calls) — after 4.1–4.3

Static callee resolution (certify an unassigned function-declaration binding) +
splice with parameter specialization. Existing splice measured richards −38% on
the call-free shape — must beat that; gate on `direct_leaf` + `richards`.
Detail in `.notes/call-lane-diagnosis.md`.

### 4.5 The interpreter's own property path

The interpreter (jitless) uses the same hash-probe core. 4.1's per-site IC should
be shared with the interpreter's `get_member_name` where the bytecode has a site
(the interpreter has per-site inline-cache slots in most designs). This is what
makes the *interpreter* competitive, which matters for warm-up and non-compiled
code.

---

## 5. Sequencing

1. **4.2 Map/Set + Array HOF + String slice/split** — fastest to land, each
   bounded, each a measured multi-x on a family. Good early wins.
2. **4.1 read-IC then write-IC** — the big object-model lever; behind `SLAG_PROP_IC`.
3. **4.3** type feedback on the IC; **4.2 remainder** (promise/typed arrays);
   **4.4** inlining.
Re-run the dashboard after each; record it in `.notes/octane-dashboard.md`.

---

## 6. Note hygiene (addresses the sprawl)

This replaces the earlier `v8-parity-plan.md`. The micro-session notes
(`call-lane-diagnosis.md`, `context-read-inline-walk.md`, the falsified-hypothesis
sections of `octane-dashboard.md`) are reference/archaeology — keep
`octane-dashboard.md` (the numbers) and this file; the rest can be folded into
this file's §0 when this plan is picked up.
