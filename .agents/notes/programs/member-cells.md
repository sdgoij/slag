# The member-read cell program: one shape-keyed read cache

- Date: 2026-12-28
- Status: **Closed 2026-12-28 — kill criterion hit.** Phase 1 attempted/reverted (invariant fix kept: `623c3d54`); phase 1b landed (`2d1283c4`): deltablue +3.3% mean (4/4 pairs), box2d ~-1.5%; phase 2 (unified shape-keyed read cell) implemented, measured, and reverted: box2d -5.1%, deltablue -3.4%, losing all pairs.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `c74f2710` (`main`); baseline binary `/root/slag-re-rt26` (release) and `/root/slag-re-rt26fp` (frame-pointer).
- Supersedes: nothing. Follows the closed `certified-lane.md` program (whose outcome section names this path as the next candidate).

## 0. The thesis

A warm property read on the covered object kinds walks a cascade of
independent direct-mapped caches, each with its own hash formula, table and
validation branches (`crates/runtime/src/ir/vm.rs` `get_member_name`,
`member_chain_get`, `member_cell_get`, `member_cell_get_map`,
`resolve_member_cell`, `resolve_chain_cell`; tables on `AgentRoots` in
`crates/runtime/src/agent.rs`):

1. `member_value_cells` — own value cache keyed `(id, name, generation)`:
   `(id ^ name) & (MEMBER_VALUE_CELLS - 1)`.
2. `member_chain_get` — prototype-chain resolution: the identity chain cell
   `member_chain_cells[(id ^ name) & (MEMBER_CELLS - 1)]` (64-byte records,
   link validation plus a live value read), else the shape-keyed
   `member_chain_map_cells[map_id ^ name * MEMBER_MAP_HASH & (MEMBER_MAP_CELLS - 1)]`
   whose hit additionally runs `JsObject::has_own_property_atom` to prove the
   receiver owns no `name`, then re-warms the identity cell with a 64-byte
   store.
3. `member_cell_get` — `member_map_cells` (a second `(map_id, name)` hash),
   `member_cells` (slot cache), `member_proto_cells` (the proto-keyed
   fallback), then the generic `get_property_key` and the `resolve_*` stores.

A read that misses the value cell can pay two or three of these probes. The
profile at HEAD says the member-read family is ~5.6% self on deltablue
(`get_member_name` 2.53 + `chain_cell_read` 1.21 + `has_own_property_atom`
0.74 + `member_cell_get` 0.62 + `jit::get_member_name` 0.47) and ~5.5% self
on box2d (`get_member_name` 2.56 + `member_cell_get` 1.03 +
`member_cell_get_map` 0.31 + `chain_cell_read` 0.31 + `has_own_property_atom`
0.22 + `jit::get_member_name` 0.21 + `jit::get_member_map_slot` 0.19, with
`member_get_property_key`/`resolve` residue). Inside `get_member_name` the
inlined chain probe is 54% of self on deltablue and 36% on box2d; the own
value-cell probe is 17% / 32%; the generic slow fallback is only 4.5% / 0.7%.
The fix is one shape-keyed read cell that answers own and inherited reads in a
single probe, not another cache level.

## 1. Target

- **Primary metric**: the Octane `deltablue` and `box2d` rows on the VM
  (interleaved rounds against `/root/slag-re-rt26`). Phase 0: deltablue 798
  median (780/798/836; mean 804.7, wall 2.04 s), box2d 1905 median
  (1905/1838/1966; mean 1903, wall 2.36-2.53 s).
- **Program target**: deltablue **>= +3%**, box2d **>= +3%**; the member-read
  family's self share **halved**: deltablue 5.6% -> <= 2.8%, box2d 5.5% ->
  <= 2.8%.
- **Never worse**: no scored row below its phase-0 value at a phase boundary
  (controls: raytrace, richards, regexp, gbemu); JIT-less deltablue/box2d flat
  or better (the interpreter read path also goes through `get_member_name`);
  corpus `mismatches=0`; test262 language / built-ins / annexB / intl402 0
  fail / 0 crash / 0 hang; gc-stress; cargo test/clippy/fmt/deny; docs in the
  same commit.
- **Not a target**: the write-side cells (`warm_store_put` 0.25/0.57%, the
  `assign_member`/`set_member_slot`/`member_store_cell_probe` cluster on
  box2d ~1.3%), the compile path, or the JIT's own generated-code probe shape
  beyond what phase 3/4 allows.

**Mechanism referees** (frame-pointer profile self share, 2026-12-28,
`/root/slag-re-rt26fp`, `perf record -F 299 --call-graph fp`;
`/tmp/delta26fp.perf` 6,286 samples, `/tmp/box2d26fp.perf` 11,741):

| Symbol (self) | deltablue | box2d | target |
|---|---:|---:|---:|
| `Vm::get_member_name` | 2.53% (7.17 incl) | 2.56% (4.92 incl) | <= 1.4% |
| `Vm::chain_cell_read` | 1.21% | 0.31% | ~0 |
| `JsObject::has_own_property_atom` (from the chain path) | 0.74% | 0.22% | 0 |
| `Vm::member_cell_get` + `member_cell_get_map` | 0.69% | 1.34% | <= 0.5% |
| `jit::get_member_name` (+ `get_member_map_slot`) | 0.47% | 0.40% | <= 0.25% |

## 2. Measured baseline (2026-12-28, HEAD `c74f2710`, VM)

### 2.1 Rows

| row | slag scores | median | mean | wall | node (2026-12-28 survey) |
|---|---|---:|---:|---:|---:|
| deltablue | 780 / 798 / 836 | 798 | 804.7 | 2.04 s | 161,969 (197.8x) |
| box2d | 1905 / 1838 / 1966 | 1905 | 1903 | 2.36-2.53 s | 175,479 (94.4x) |

### 2.2 Inside `get_member_name` (address-range attribution; no DWARF lines)

| region | deltablue | box2d |
|---|---:|---:|
| entry guards: nullish, `length_atom` compare, string/typed-array/primitive kind checks | 18.9% | 27.1% |
| shared early-return epilogue | 4.5% | 1.4% |
| `cell_object`/kind decode + dense-Array length guard | 1.3% | 2.7% |
| own `member_value_cells` probe (`(id^name)&0x3ff`, 24-B cells, id/name/gen compares) | 16.9% | 32.2% |
| `chain_object` decode/index prep | 2.6% | 5.4% |
| identity chain cell: 64-B load/validate + `chain_cell_read` | 20.1% | 13.6% |
| chain-map-cell probe/hash (`map_id ^ name * MEMBER_MAP_HASH`) | 12.3% | 12.2% |
| map hit `has_own_property_atom` + cell fields + `chain_cell_read` | 7.1% | 2.0% |
| identity-cell 64-B re-warm stores after a map hit | 11.7% | 2.7% |
| slow fallback (primitive / `get_property_key` / `resolve_*` stores) | 4.5% | 0.7% |

Hot instructions: `a637bf cmp` 8.40% + `jne` 4.57% (own value-cell compare) on
deltablue; `a637c3 jne` 16.61% + `cmp` 3.37% on box2d (own probe dominates);
`a63a9c jne` 5.16% / 5.45% (map-cell compare).

### 2.3 Read origins

- deltablue: 78.6% of `get_member_name` samples arrive from compiled code via
  `jit::get_member_name` (~93% generated JIT/certified lane); 21.4% from the
  interpreter (`run_inner_inner` 29, closures/segment 4).
- box2d: 77.6% from `run_inner_inner` (interpreter), 22.4% from the JIT
  wrapper (70.8% generated JIT, 12.5% `leaf_call_env`, 8.3% certified lane,
  4.2% leaf ops).
- `has_own_property_atom` trace samples come exclusively from the inlined
  chain-map-cell path of `get_member_name` (45 deltablue, 25 box2d).
- `warm_store_put`/`assign_member`/`set_member_slot` are the write path and do
  not belong to this program.

## 3. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|-------|--------|---------|----------|-------------|
| 0 | Baseline | row, profile, region map (this doc) | rt26 binary | — | recorded |
| 1 | Map cell proves own-absence | the chain-map-cell hit stops calling `has_own_property_atom`: a map id pins the own shape, so for a non-index string atom `name` is absent from the receiver iff the map has no descriptor for it (record the proof/version in the cell at fill, or check `map.find(name).is_none()` which is the same descriptor lookup, not a full own-property scan; handle arrays/arguments/typed arrays by declining the cell for index-like names). | `has_own_property_atom` path; rows | deltablue +0.8..1.2%, box2d +0.3% | if the chain map path is not faster, skip |
| 2 | One shape-keyed read cell | replace the `get_member_name` cascade with one direct-mapped `(map_id, name)` read cell (one hash) whose record is either `OwnField { field/vector slot }` or `Proto { links }`; a hit validates the receiver's current map id (pins own shape/absence) and, for `Proto`, the recorded links' `(id, generation)`; own value read live from the field/slot (and the value cell still warmed for the JIT probe on a miss); retire the identity chain-cell re-warm and the `member_map_cells`/`member_proto_cells`/`member_cells` cascade from the hot path (keep or migrate remaining consumers). | `get_member_name` self; `chain_cell_read`; `member_cell_get*` | deltablue +1.5..2.5%, box2d +1.5..2.5% | after phase 2: deltablue < +1.5% or box2d < +1.5%, or family share not down >= 30% -> stop, record negative |
| 3 | Trim the warm stores and wrapper | drop the identity-cell re-warm stores on a map hit (11.7%/2.7% of `get_member_name` self); trim the `jit::get_member_name` wrapper (kind decode, `member_stats::on` guard); order the entry guards so the non-`length` atom path avoids the `length_atom` compare. | wrapper self; `length_atom` compare share | deltablue +0.6..1.0%, box2d +0.3..0.5% | |
| 4 | Compiled-site probe (optional) | extend the machine-code `GetMemberName` probe to the unified cell for the own-field and inherited-method shapes; only if phases 1-3 land green. | JIT-origin read share | deltablue +1..2%, box2d +0.3..0.6% | skip if phase 2 already collapses the miss rate |

## 4. Slice briefs

1. **Phase 1** (`crates/runtime/src/ir/vm.rs::member_chain_get`,
   `crates/crux/src/object.rs::has_own_property_atom`): the chain-map-cell hit
   currently re-runs `has_own_property_atom` because the receiver's own shape
   may own `name` after the cell was filled. For an ordinary/array receiver
   with a non-index string atom (`name` is a `PropertyKey::String`, not an
   index), the map descriptor list is authoritative for own-string presence
   (see `Map::find` and the deferred-property rules `arguments_fast_state`
   uses); check what `has_own_property_atom` does beyond the map scan (deferred
   props, index keys, exotics) and either record the own-absence proof in the
   cell keyed by the receiver's map id (same map => same own string names) or
   prove the map lookup equivalent for the admitted kinds. Keep a `None`
   decline for every shape where it is not exact.

   **Attempted and reverted 2026-12-28 (`perf.md` entry):** used
   `props_deferred`, an Array <=1-vector / canonical-index decline, and
   `named_version == 0`. Audit found and fixed a real invariant hole
   (`materialize_properties` now advances `named_version` for string keys) —
   kept. The proof itself was flat-to-worse: most receivers carry named
   properties (`named_version != 0`) and still scan, while the extra proof
   branches cost more than the scan (deltablue `get_member_name` self 2.53% ->
   2.92%, `has_own_property_atom` 0.74% -> 0.91%).

   **Phase 1b (replacing the reverted proof):** the map id already proves
   `name` is not a descriptor; the only hole is a vector-only own key (a
   non-default-attribute define, a misaligned append, an Array string define
   — the audit's list). Track that per object with one boolean (set only in
   those divergence paths, cleared when the vector is rebuilt from the map),
   and treat `map_id match && !diverged` as the own-absence proof for every
   admitted shape — this covers ordinary objects with named properties,
   which the `named_version == 0` version did not.

   **Landed 2026-12-28 (`perf.md` entry):** `FLAG_VECTOR_DIVERGES` in
   `JsObject::flags`; `Vm::chain_map_own_absent` proof; deltablue rt26 -> rt29
   +3.6% median / +3.3% mean (4/4 pairs), box2d ~-1.5% (per-define flag
   maintenance plus the dense-array canonical-index check; phase 2 should
   recover it through the unified read cell). `has_own_property_atom` gone from
   the deltablue rt29fp sample list.
2. **Phase 2** (`crates/runtime/src/ir/cells.rs` / `crates/runtime/src/agent.rs`
   `AgentRoots` / `vm.rs`): define a compact `#[repr(C)]` shape-keyed read
   cell, e.g. `MemberReadCell { map_id, name, kind, slot, link_count, links,
   value? }`; one hash `map_id ^ mix(name)`; the fill records whether the
   resolution is an own field/slot of the receiver's map or an inherited data
   property found at link `k` (with each walked link's `(id, generation)`, or
   the found holder's map and slot); a hit must be exact for all admitted
   kinds (Ordinary, Array — dense indices excluded, IntegerIndexed, function
   objects, host-caching contract) and must decline on any change (map id,
   link generation, accessor/non-writable, prototype swap, exotic index).
   Cells are scalar (no trace edges) unless they hold a Value, in which case
   trace them like `member_value_cells`; compiled lanes read
   `member_value_cells` at fixed offsets today, so keep that table and its
   layout untouched (phase 2 warms it on resolves for the compiled probe).
   Tests: own data read, inherited method read, fresh-receiver inherited read
   (map-keyed), prototype mutation invalidates, in-place value write observed
   (generation bump / live read), delete/redefine, array indices, typed array,
   arguments exotic, host cache, direct-mapped collision/eviction.
3. **Phase 3**: remove the 64-byte identity-cell re-warm block after a map
   hit once phase 2 owns the hot probe; streamline `jit::get_member_name`
   (`crates/runtime/src/jit.rs`) and its `member_stats::on` guard; reorder the
   `length` check in `get_member_name` so ordinary atom reads do one compare.

## 5. Measurement plan and acceptance

- Rows: `cd /root/zoo/bench && <bin> --test262-object --test262-agent box2d.js`
  (and `deltablue.js`), 3+ interleaved rounds alternating candidate and
  `/root/slag-re-rt26`, score + wall medians. Controls: richards, raytrace,
  regexp, gbemu.
- JIT-less: `--jitless` on deltablue and box2d before/after (interpreter path
  uses `get_member_name` too; it should improve or stay flat).
- Profile: frame-pointer build, `perf record -F 299 --call-graph fp`, the §1
  symbols as self and inclusive, plus the §2.2 region split.
- Gates per slice: fmt, clippy (workspace, fuzz, both quickjs skins), deny,
  `cargo test --locked --workspace`, `just gc-stress`, test262 language /
  built-ins / annexB / intl402, corpus 83 rows `mismatches=0`.

## 6. Budget, rollback, kill

- Budget: phases 1-3 in 3-5 commits, 1.5 days.
- Rollback: each phase is a standalone revert; `/root/slag-re-rt26` is the
  referee binary for the program.
- Kill criterion: after phases 1-2, if deltablue is below **+1.5%** or box2d
  below **+1.5%** (interleaved medians), or the member-read family self share
  is down by less than **30%**, stop, record the negative result in `perf.md`,
  and do not open phase 3/4. A half-finished phase is reverted, not carried.

## 7. Program outcome (2026-12-28)

- **Phase 1 attempted and reverted** (`perf.md` entry, commit `623c3d54`
  keeps only the audit's invariant fix): the `named_version == 0` proof was
  flat-to-worse; `materialize_properties` now advances `named_version` for
  materialized string keys (a real hole in the compiled probes' proof).
- **Phase 1b landed** (`perf.md` entry, commit `2d1283c4`): `FLAG_VECTOR_DIVERGES`
  in `JsObject::flags` plus `Vm::chain_map_own_absent`. deltablue rt26 -> rt29
  +3.6% median / +3.3% mean, all four pairs; `has_own_property_atom` gone from
  the rt29fp sample list. box2d ~-1.5% (per-define flag maintenance and the
  dense-array canonical-index check on the interpreter-heavy read path).
- **Phase 2 attempted and reverted** (`perf.md` entry): the additive unified
  `MemberReadCell` probe (64-byte cells, 1024 slots, one hash) regressed both
  rows — box2d -5.1% median / -5.1% mean, deltablue -3.4% / -3.8%, losing all
  four pairs in each — because it added a new 64-byte table lookup in front of
  the existing cascade without replacing it, and added cache footprint. All
  phase-2 code was reverted.
- **Why the program stopped**: the kill criterion (deltablue or box2d below
  +1.5%) is met on box2d. The member-read cost is split across the value cell,
  the two chain cells and the map/slot cells, and every existing cell is small
  and warm; a unified table only pays if it *replaces* those probes and the
  compiled probe contract (a rewrite of the probe layout, not an added level) —
  not a safe incremental slice.
- **Net kept from the program**: the `named_version` invariant fix and the
  `FLAG_VECTOR_DIVERGES` / `chain_map_own_absent` own-absence proof
  (deltablue +3.3% mean, 4/4 pairs; box2d ~-1.5%).
