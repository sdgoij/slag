# String `Sliced` memory: a window must not copy its whole parent (2026-12-07)

## Finding

Octane `typescript` (compiling the TypeScript compiler) peaked at ~50 GB RSS and
ran ~65 s, sometimes OOMing. It was diagnosed from the outside in:

1. `--gc-trace` showed the arena (box bytes) never exceeded ~700 MB while the
   process held tens of GB, so the memory was out-of-arena (`Trace::heap_size`)
   payload the growth trigger does not pace on.
2. A `SLAG_MEM_STATS` breakdown at `--max-old-space` termination bucketed
   `payload_bytes` by box type (`Heap::payload_breakdown`) and then `JsString`
   by variant and size (`Heap::string_histogram`). At a peak snapshot it read:
   `JsString 29.8 GB across 115 881 boxes`, of which **11 991 `Sliced` strings
   each reported ~2.4 MB (max 2 487 182) and there was exactly ONE `Flat` parent
   >1 MB**. So ~12 000 windows over one ~2.4 MB rope each held a full parent
   copy — real bytes, not just an accounting artifact (RSS confirmed it).

## Root cause

`JsString::Sliced::as_slice` cached the materialized parent. For a `Flat`
parent it shared the parent's `Arc` (correct, O(1)); for **any other parent**
(the compiler slices a big rope) it did `Arc::from(other.as_slice())` — copying
the *whole parent* into each slice's cache. N windows over a size-S rope cost
N·S, i.e. O(n²).

## Fix

`crates/crux/src/string.rs`:

- `Sliced::as_slice` copies **only the window** for a non-Flat parent:
  `Arc::from(&other.as_slice()[offset..offset + len])`, returning `&arc[..]`; the
  Flat-parent case still shares the parent `Arc` and returns
  `&arc[offset..offset + len]`.
- `Sliced::heap_size` returns 0 for a Flat parent (the parent box already reports
  the shared buffer; charging it per slice over-reported `heap_bytes`) and the
  cache length for a window copy.
- `slice_view`'s doc and the `owned_of` seed comment updated for the two cases.

The returned content is byte-identical in both branches, so this is not a
semantic change; it only changes how much the cache duplicates.

## Result (same session, same machine)

| | before | after |
|---|---:|---:|
| typescript peak RSS | ~50 GB (OOM at times) | ~1.8 GB |
| typescript wall | ~65–72 s | ~45 s |
| typescript score | ~1 975–2 032 | ~2 852 |

Correctness: `cargo test --workspace` green (3 324 + 1 227 + 380 … suites, 0
failed); corpus 83/83 identical between the default tier and `SLAG_OPT=0`;
clippy `-D warnings` clean. Regression test
`slicing_a_large_rope_many_times_charges_the_window_not_the_parent` asserts the
per-window charge, not a clock.

## Still open (measured, not fixed)

- **Payload pacing.** The major byte trigger paces `allocated_bytes()` (arena box
  bytes) only. A workload of few boxes with large payloads (a synthetic 50 000 ×
  1 000-number-array probe: 425 MB RSS against an 18 MB arena) is not paced by
  memory. `Heap::heap_bytes()` (arena + payload) is now *accurate* after the
  `heap_size` fix, but pacing on it is O(live) per trigger; the direct attempt
  over-collected while `heap_size` over-counted slices. A future fix would need an
  O(1) payload account, not the O(live) walk.
- `typescript` is still ~50x node (2852 vs 146 222) on wall time; the memory blowup
  was the dominant *defect*, not the whole gap.
