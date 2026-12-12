---
name: slag-strings
description: "Load when working on Slag's string and rope machinery — crates/crux/src/string.rs (the JsString enum, concat/owned_of/as_slice, the flatten cache, Small/Flat/ConsString/Rope/Sliced forms, thresholds) or the string builtins that convert `this` (crates/runtime/src/builtins/string.rs, crux convert::to_string). Documents the flatten-once cache trap — an owned JsString::clone of a rope gets a FRESH cache and re-flattens on every content access, so handle-to-owned conversions must go through JsString::owned_of — the Sliced memory trap (a window over a non-Flat parent must copy only the window, never the whole parent), plus the leaf/rope thresholds that decide what concat produces and the arena-pointer lifetime rules."
---

# Slag string/rope machinery traps

The string representation lives in `crates/crux/src/string.rs`; the
builtins that consume it are in `crates/runtime/src/builtins/string.rs`.
Most engine code reads strings through `Value::String(Handle)` (a GC box)
and never sees an owned `JsString`; the owned copies that DO flow are
created by the primitive-to-string conversions (`to_string`,
`this_string_value`) that every string builtin calls on `this`. Those
conversions are where the flatten-cache trap lives.

## 1. What `concat` produces (don't mispredict the shape)

- `Small` holds ≤ `CONCAT_FLAT_THRESHOLD` (16) units inline in the box;
  `Flat(Arc<[u16]>)` is a larger contiguous buffer. Both are leaves:
  `as_slice` is direct, `len` O(1).
- Results ≤ 16 units are `Small`. Two leaves merging to ≤ 128 units make a
  `Flat`. Past 128: single-unit/small right operands build a lean
  `ConsString` append node (`s += 'x'` loops); two large leaves build a
  balanced `Rope`. The first ~128 units of a `+=` loop stay leaf, so short
  build loops never rope — a probe/test that needs a real `ConsString`
  must accumulate well past 128 units.
- Deep append chains are tamed by *iterative* flattening, not folding: the
  node has no `depth` field and nothing is collapsed. `ConsString` is
  left-leaning (`left + right`), and `flatten_into` materializes the tree with
  an explicit stack (`Vec<FlattenLeaf>`), pushing `right` before `left` so
  leaves emit in order. Because the walk is a loop, not recursion, a chain
  hundreds of thousands of appends deep flattens in O(total) without a stack
  overflow (`deep_append_chain_drops_and_flattens_iteratively` runs a 200k-deep
  chain both left- and right-leaning).

## 2. The flatten-cache trap: owned clones re-flatten per access

- The materialized buffer cache is a `std::cell::OnceCell<Arc<[u16]>>` (a
  `OnceCell`, not a `OnceLock`) held INLINE in each non-leaf
  `ConsString`/`Rope`/`Sliced` node. `as_slice` on a boxed rope (deref'd
  `Handle`) flattens once and caches for that box's lifetime.
- `JsString::clone` of a rope returns an owned STRUCT COPY with a FRESH
  empty cache (children shared, content identical). Any content read on
  that copy — `as_slice`, `code_unit`, `PartialEq`, `Hash` — re-flattens
  the whole rope: an O(n) Vec + Arc + node walk per read.
- This bites exactly at the builtin `this` conversion: `to_string` handed
  string builtins an owned clone, so `charCodeAt`/`indexOf`/`slice` on a
  rope re-flattened per call (measured ~4x on the per-unit-read corpus
  rows, 2026-09-06; a 256-unit `charCodeAt` loop ~416ms -> ~105ms once
  fixed).
- **Rule: never produce an owned copy of a rope by
  `s.as_ref().clone()` (or `(*handle).clone()`) when the copy's content
  will be read — use `JsString::owned_of(&handle)`.** `owned_of` leaves
  clone O(1), but for a rope it materializes the box once and seeds the
  copy's fresh cache with the same `Arc` (strings are immutable, so the
  seed is exact; per-call conversions read at leaf cost from the second
  call on). The conversion choke points that MUST use `owned_of`: crux
  `convert::to_string`'s String arm and runtime `this_string_value`
  (String primitive + String-wrapper object). A plain `JsString::clone`
  of box data still gets a fresh cache and is fine only off the per-call
  paths.
- A box flattened through `owned_of` keeps its buffer for life (flatten on
  first use, retain) — the intended V8-style behavior, not a leak.
- **A consumer that only READS the content should skip the conversion**
  rather than take an `owned_of` copy at all. `Array.prototype.join` appends a
  String element's units straight from `value.as_string().as_slice()`; a
  `to_string` round trip here would clone the JsString (a fresh flatten cache
  on a rope) just to read it, and measured ~35% on the join half of
  `strings/split_join` (16.9 -> 10.9 ms). A nullish/hole element still
  contributes the empty string with its separator, and a non-String element
  still goes through `ToString`.
- Do NOT re-propose sharing the cache across clones (an `Rc`-wrapped
  per-node cache): it was tried and reverted — the extra
  allocation per `ConsString` node cost ~2x on append loops
  (`.notes/archive/perf/perf.md`, Failed experiments).

## 3. Handles are arena pointers — lifetime rules for owned values

- `Handle<JsString>` is `Gc<T>`, a COPY mark/sweep arena pointer (not a
  refcounted `Rc`). Cloning a handle/box data shares children at zero
  cost (pointer copies); boxes never move; the arena scan roots handles
  and conservatively scans the stack.
- An OWNED `ConsString`/`Rope` value holds child arena pointers. Only
  leaves (`Flat`/`Small`) are self-contained. Keep owned rope values
  inside `Handle` boxes or transient on the stack (conservatively
  scanned); do not store an owned rope in a non-GC Rust container where
  its children could be collected from under it. Leaf copies are safe to
  store anywhere.

## 4. A primitive's members come from the `%String.prototype%` *intrinsic*

- `ToObject` of a string uses the realm's `%String.prototype%` intrinsic, NOT
  the reassignable `String.prototype` property. `String.prototype = {}` does
  not change what `"abc".foo` sees (node agrees: the intrinsic is used), so a
  per-run snapshot of the intrinsic is a sound key and never goes stale.
- The JIT's string member lane (`cells::string_proto_cell`) serves
  `s.<method>` from `Agent::member_value_cells` keyed by that prototype's id,
  validated by its live `generation`. The helper path populates the cell in
  `primitive_proto_data_get`; a mutation of the prototype bumps the generation
  and invalidates it. Do not key on the receiver — a string primitive has no
  object id.
- `s.length` is an own *virtual* property of the string (never a prototype
  one). It must not go through the prototype cell: the probe would always miss
  and only add work before the helper's shortcut (measured +2.2 ns/iteration).

## 5. A `Sliced` window over a non-Flat parent copies ONLY the window

- `slice_view` builds a `JsString::Sliced { parent, offset, len, flat }`
  (V8's SlicedString) for windows larger than `SMALL_STRING_CAP` (16). `len`
  is O(1) from the node; content is materialized on first `as_slice`.
- The `flat` cache stores either the WHOLE parent buffer (when the parent is
  `Flat`: `units.clone()` shares its `Arc`, so the window is an *index* and
  costs no bytes) or a COPY OF JUST THE WINDOW (any other parent).
  `as_slice` then returns `&arc[offset..offset+len]` for the Flat case and
  `&arc[..]` for the window-copy case.
- **Never cache the whole parent for a non-Flat parent.** Doing so made N
  windows over one large rope cost N x parent size: Octane `typescript`
  sliced a ~2.4 MB rope ~12 000 times and held ~30 GB of duplicated buffers
  (real RSS ~50 GB, `heap_bytes` ~30 GB). Copying only the window dropped
  peak RSS to ~1.8 GB and the row from ~2000 to ~2850. Guarded by
  `slicing_a_large_rope_many_times_charges_the_window_not_the_parent`.
- `heap_size` for a `Sliced` must match: 0 for a Flat parent (the parent box
  reports the shared buffer; counting it again over-reports per slice), and
  the cache length for a window copy. `heap_bytes` (and thus any
  `--max-old-space` accounting) relies on this.

## 6. The optimizing tier's string `+` and `.length` go through helpers

- A string-heavy body with one loop runs the optimizing tier, whose `Op::Add`
  reaches `call_numeric_binary` and, for a non-proven-numeric pair, calls
  `binary_slow`. The per-step tier (`emit_binary_known`) has a narrower
  `concat_strings` branch; the optimizing tier does not.
- **Adding that branch is measured ~neutral — do not re-propose it as a win.**
  Emitting the runtime both-strings test and routing to `concat_strings`
  measured ~+2% on `strings/concat_loop` (min-of-40, same-binary seam) but
  ~-1% on `strings/coercion_concat` (its `+` also has a `String`-typed constant
  operand, but the other side is a Number, so the test misses and the tag-check
  is pure cost) — nets ~0. A helper-count drop is not a row win.
- **The string builder now handles append + `.length` loops.** Slag already had
a per-Vm `Builder` (`BuilderBind`/`BuilderStore`/`BuilderAppend`, `RunRegBody`
leaf ops) but `plan_builder` admitted only a body that is *exactly*
`[<pure load>, BinStoreReg]`. It now also admits a loop that reads the
accumulator's `.length` (rewritten to `LeafOp::BuilderLength`, served from the
builder cursor) and carries slot-independent work, so
`for (...) { s += x; n += s.length; }` appends into a native `Vec<u16>`
(inlined 1-unit append) and materializes once at `BuilderStore` — no per-append
box. Seam `SLAG_BUILDER_LENGTH`; `strings/concat_loop` measured **~48% faster**.
- **Unwind safety is load-bearing:** the old plan's body could not throw, so an
exception could not strand the unmaterialized accumulator. The generalized body
can (a `BigInt + Number` add, a throwing getter in a sibling op), so both tiers
flush the builder on the error path — the interpreter in the `run_leaf_ops`
wrapper, the compiled tiers by a `builder_unwind` helper in every `call_slow`
error block. Do not remove these: without them a `catch` sees `s` at its seed.
A `BuilderLength` on a non-owned slot falls back to the exact `get_member_name`.
- **Beware self-authored decomposition probes here**: `s += "x"` in a loop
  whose result is only `s.length` is folded by the JIT (the append is dead), and
  a `.length` read on a loop-invariant string is hoisted — both read as
  sub-ns/iter and say nothing. Split cost with a seam on the *real* row
  (`concat_loop`), not with a hand-written probe.
- **`s.length` now lowers to a narrow `string_length` helper in BOTH tiers**
  (guarded by an `is_string` tag test, seam `SLAG_STRING_LENGTH`). It replaces
  the general `get_member_name`, whose dispatch was most of a per-read cost of
  ~10.5 ns/iter (vs a ~2.5-6.5 ns `+=`). Measured same-binary seam, min-of-N: a
  2M-iteration pure `.length` probe **-20%** in both tiers, `strings/concat_loop`
  **-2.6%** (opt) / **-4.6%** (register), `coercion_concat` **-2.1%**; controls
  (`recursive_fib`, `char_ops`) flat. A `length` on a non-string receiver still
  takes the general path, so an Array/object `length` is unaffected. The string
  length is read from the box in the helper (variant-dependent storage, no
  uniform field offset to inline), so a helper call remains; this removes the
  *dispatch*, not the call.
