# ADR 010 — A string is a five-form node flattened once, so a slice windows its parent

- Date: 2026-12-12
- Status: Accepted

## Context

Strings are UTF-16 code-unit sequences (spec 6.1.4) and the engine's most
copied payload, so two flat policies were rejected by measurement.

A rope must flatten **once per box**, but `JsString::clone` of a rope is a
struct copy with a *fresh* cache, so the owned copy `to_string` handed each
builtin re-flattened per call: ~4x on per-unit reads (256-unit `charCodeAt`
~416 → ~105 ms) (`../../../.notes/archive/perf/perf.md` §"The rope
flatten-cache defect").

A window must not retain its parent's buffer: caching it for a non-`Flat`
parent made Octane `typescript` hold ~30 GB of duplicated buffers (~50 GB
RSS) — ~12 000 windows of ~2.4 MB each over one such rope
(`../../../.notes/string-slice-memory.md` §"Finding").

## Decision

`JsString` (`crates/crux/src/string.rs`) has five forms; every content read
goes through `as_slice`, which materializes at most once per node:

- **`Flat(Arc<[u16]>)`** / **`Small { len: u8, units: [u16; SMALL_STRING_CAP] }`**
  — the leaves: an `Arc` buffer, or ≤ `SMALL_STRING_CAP = 16` units inline in
  the box; `as_slice` is direct and `len` is O(1).
- **`ConsString { left, right, len, flat: OnceCell<Arc<[u16]>> }`** — a lean
  append node (two child handles, no buffer), written in place into the box.
- **`Rope { left, right: Option<Handle<JsString>>, len, flat }`** — a balanced
  tree over two operand handles for a large two-leaf concat.
- **`Sliced { parent, offset, len, flat }`** — an O(1) view of `parent` at
  `[offset, offset + len)`.

Shape by threshold (`concat`, `concat_units`, `concat_units_left`, `slice_view`):

- Total ≤ `CONCAT_FLAT_THRESHOLD = 16` (equal to `SMALL_STRING_CAP`)
  becomes `Small`; an empty operand reuses the other side.
- Two leaves at 17–128 units merge to `Flat`; past 128 they build a `Rope`;
  any other combination builds a `ConsString`.
- A window ≤ 16 units stays an eager `Small` copy; larger windows are `Sliced`.

The flatten cache is per node, and `owned_of` is how a handle becomes owned:

- `Clone` of a non-leaf copies its fields with a fresh `OnceCell::new()`:
  children shared, content identical, cache empty — the first read re-flattens.
- `JsString::owned_of(&handle)` leaves clone O(1); for a non-leaf it calls
  `as_slice()` to fill the box's cache once, clones, then seeds the copy's
  cache from the boxed buffer (`rope_cache` init) — exact, since strings are
  immutable. Sites: `crates/crux/src/convert.rs`, `crates/runtime/src/builtins/string.rs`,
  `crates/quickjs/src/c/atom.rs`, `crates/runtime/src/api/module.rs`.

A `Sliced`'s `as_slice` copies only its window:

- `Flat` parent: the cache is `units.clone()`, so the window is an *index*
  (`&arc[offset..offset + len]`) and costs no bytes.
- Any other parent: `Arc::from(&other.as_slice()[offset..offset + len])` — a
  copy of just the window — returned as `&arc[..]`.
- `Trace::heap_size` agrees (0 for a `Flat` parent, else the cache length), so
  `heap_bytes` never charges the parent per window; `Trace::trace` visits it.

The `slag-strings` skill is stale: it says `OnceLock` and a depth-folded chain,
but the code uses `std::cell::OnceCell` and has no `depth` field.

## Consequences

Positive:

- A window over a large rope costs the window: typescript peak RSS ~50 GB →
  ~1.8 GB, score ~1 975–2 032 → ~2 852 (`../../../.notes/string-slice-memory.md` §"Result").
- `Small` makes literals and tiny results one allocation, and short `s += 'x'`
  loops stay leaf for their first 128 units, so a short build never ropes.
- `len`, and equality of lengths, never materialize a parent
  (`slice_view_len_never_materializes_an_unflattened_parent`).

Negative:

- Five shapes mean five arms in `Clone`, `Trace::trace`, `Trace::heap_size`,
  `len`, `as_slice`, `owned_of`, `is_leaf`; a missed `trace` arm frees a child.
- A plain `JsString::clone` of a rope silently re-flattens per read — correct
  but a trap, held by the release-mode `owned_of_*` seeding tests (a
  `debug_assert!` seed would fail there).
- An owned rope holds raw child handles, sound only in a `Handle` box or
  transient on the stack; never store it in a non-GC Rust container.
- A flattened box keeps its buffer for life — intended V8-style behavior, but
  a large rope read once stays large.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Share the cache across clones (`Rc<OnceLock<Arc<[u16]>>>`) | Tried and reverted: the extra allocation per node cost ~2x on append loops (`concat_loop` jitless 8.4 → 16.1 ms) (`../../../.notes/archive/perf/perf.md` §"Failed experiments") |
| `Sliced` caches its whole parent | N windows over one rope cost N × parent size — the ~30 GB typescript blowup (`../../../.notes/string-slice-memory.md` §"Root cause") |
| Copy every window eagerly | `slice(...).length` and identity comparisons would copy unread content; views > 16 units serve `len` in O(1) |
| Always copy on concat | Every `+=` copies the accumulator; the node is one allocation with shared children, and `Small`/`Flat` cover the short cases |

## References

- `../../../.notes/string-slice-memory.md` — the parent-copy finding, the fix,
  and the typescript RSS/wall/score table.
- `../../../.notes/archive/perf/perf.md` — §"The rope flatten-cache defect"
  (`owned_of`) and §"Failed experiments" (the reverted shared cache).
- `../../../.agents/skills/slag-strings/SKILL.md` — the flatten-cache trap and
  the `Sliced` window rule (cache type and `depth` claim stale).
- `crates/crux/src/string.rs` — `JsString`, `CONCAT_FLAT_THRESHOLD`, `SMALL_STRING_CAP`,
  `concat`, `slice_view`, `as_slice`, `owned_of`, `rope_cache`.
- `crates/crux/src/convert.rs`, `crates/runtime/src/builtins/string.rs` — the
  `to_string` / `this_string_value` choke points that call `owned_of`.
