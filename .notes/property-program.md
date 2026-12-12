# Program P2: the property path

**Status: phase 0 (baseline) done, 2026-12-12.** Parent: `.notes/design-audit.md`
findings 2-4.

## Target

The property machinery on the member-heavy scored rows. The audit's phase order
(`Atom` first) is **wrong on measurement**: on `objects/many_objects_read`
(jitless) the atom↔string round trip is 0.08% — the map cell serves the read —
and on the scored `raytrace` row the property work is dominated by **defines**
(constructed objects), not by read-side intern.

## Phase 0 baseline (measured)

`raytrace` (jit, scored), `SLAG_SAMPLE=500`, top self-time:

| share | function |
|---|---|
| 28.6% | outside image (the JIT code itself; not attributable from this profile) |
| 3.66% | `create_mapped_arguments_object` |
| 3.46% | `JsObject::get_own_property_key` |
| 2.76% | `JsObject::ordinary_property_lookup` |
| 2.37% | `Intrinsics::get` |
| 2.36% | `JsObject::define_property_key` |
| 2.25% | `validate_and_apply` |
| 2.14% | `Vm::run_inner_inner` |
| 2.00% | `crux::string::intern` |
| 1.91% | `jit::certified_lane_inline` |
| 1.77% + 1.58% | `Heap::alloc`, minor GC |
| 1.56% | `JsString::from_utf8` |
| 1.50% | `Vm::assign_member` |
| 1.37% | `ScopeInfo::new_body_context` |
| 1.33% | `SmallProps::push` |
| 1.18% | `function::ordinary_construct` |
| 1.08% | `JsObject::has_own_property_key` |
| 0.83% | `Vm::get_member_name` |

Property machinery (`get_own_property_key` + `ordinary_property_lookup` +
`define_property_key` + `validate_and_apply` + `SmallProps::push` +
`has_own_property_key`) ≈ **13%**; interning (`intern` + `from_utf8`) ≈ **3.6%**.

`objects/many_objects_read` (jitless, a read row) for contrast: `run_inner_inner`
61%, `array_element_get` 12.6%, `get_member_computed` 11.6%,
`member_cell_get_map` 10.6% — and `crux::string::lookup` 0.08%. The read-side
cells work; the interpreter member cost is the *cell probe* (which re-warms the
value cell on every hit), not the interner.

## Why the audit's phase order changes

The audit assumed the atom→string→atom round trip was the hot cost. It is not:
the read cells front it, and on the interpret-only rows the interner is a
rounding error. What the scored row actually spends is the **define** path on
freshly constructed objects. Its shape is the Big-O the audit predicted, but on
the write side: a define checks for a duplicate by scanning the property vector
(`get_own_property_key` → `ordinary_property_lookup` → a scan, or `Map::find`,
which is `iter().position`), so building an n-property object is O(n²) key
comparisons, and every define pays the descriptor-validation table.

## Phases

| phase | change | referee | gate |
|---|---|---|---|
| **1** | fresh-object define fast path: every define currently resolves the duplicate by scanning (`ordinary_define_own_property` → `ordinary_get_own_property`), and even `create_data_property_key`'s fast path scans (`has_own_property_key`), so building an n-property object is O(n²). Answer "absent" in O(1) for the append case (not the last descriptor, not a transition of the shape) and fall back to the exact path on any doubt | `get_own_property_key` + `validate_and_apply` + `SmallProps::push` share; raytrace + `construct_churn` at the seam | sweep + corpus differential; no row below phase 0 |
| **2** | a descriptor index per shape (atom → offset) built at fork, so `Map::find` is O(1) and the descriptor-scan path disappears | `ordinary_property_lookup` / `get_own_property_key` share | same |
| **3** | kill the interner on the property path: key-based APIs at the remaining call sites (measured ceiling 3.6% on raytrace) | `intern` + `from_utf8` share | same |
| **4** | environment resolution: `AtomId → slot` per env, `(depth, slot)` for uncertified bodies (audit finding 4) | the `globals/*` and `construct_churn` rows | same |

**Budget:** phase 1 one session; phases 2-4 one commit each.

## Rollback

Each phase is a self-contained commit behind an env seam (`SLAG_DEFINE_FAST`,
`SLAG_SHAPE_INDEX`, `SLAG_ATOM_KEYS`) so the old path stays reachable and the
seam is the A/B.

## Kill criteria

- **Phase 1:** if the define-path share on raytrace does not fall by ≥ 30% at the
  seam, the scan is not the cost; stop and profile `validate_and_apply` itself.
- **Phase 2:** if `ordinary_property_lookup` does not fall by ≥ 25%, the shape
  scan is not what the samples say; stop.
- **Phase 3:** if `intern` does not fall by half, stop (3.6% ceiling is already
  small).

## Referee commands

```sh
SLAG_SAMPLE=500 ./target/prof/slag.exe javascript-zoo/bench/raytrace.js 2>f
python tools/profile.py f --obj target/prof/slag.exe --top 25
# seam A/B on the scored row and the define-heavy corpus row
python scratch/corpus_ab.py   # tools/corpus/workloads, both modes
target/release/sweep.exe built-ins --filter '*Object*' --timeout 15
```
