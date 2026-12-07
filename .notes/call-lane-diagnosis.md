# Call-lane diagnosis: the gap is inlining + specialization

This note records where `calls/*` actually spends its time, so the next pass
starts from the mechanism instead of re-deriving it. It follows
`context-read-inline-walk.md`, which established that the capture-context read
is *not* the closure cost.

## The sharp probe

`calls/direct_leaf`: `for (i < 2e6) s += leaf(i)` with `function leaf(x){return
x+1}` — a trivial certified leaf, no closure, no captures.

| | slag | node |
|---|---|---|
| `direct_leaf` (2M calls) | ~13.1 ms | ~1.17 ms |

~6.6 ns/call vs V8 ~0.58 ns. `JIT_HELPER_STATS` shows **no per-iteration
helpers** (CallSlow 4, LeafCallProbe 5, CreateFunctionDecl 1): the call is on the
fast leaf lane, a `call_indirect` to the leaf's own compiled entry. So the 6.6 ns
is the call + the callee body + per-call prologue, not a helper round trip.

## What the callee body is

`JIT_DUMP_CLIF=1` shows the leaf compiled as a **`%jit_body` (per-step tier)**,
and its `x + 1` is lowered with the full generic guarded binary: NaN-box
normalize (`band`/`icmp`/`select`), then a slow-path tag re-check
(`v33..v54`), ~30 instructions for one add. There is also a per-call prologue
(save ctx / load args / store result). The caller (bench, `%jit_opt_body`)
cannot specialize it because the leaf is a separate body compiled without
knowing `x` is a number — even though every caller passes the loop counter.

So the row is an **inlining + specialization** gap, not a call-convention
micro-optimization: the only way to reach node's 0.58 ns is to splice `x+1` into
the caller where `x = i` is a proven number, giving one tag-free `fadd`.

## The inliner already exists and is deliberately off

`crates/jit/src/opt/pass/inline.rs` has a trial-splice driven by interpreter
call-site feedback (`sites_from_feedback`), gated by `SLAG_INLINE` (default on in
`feedback::inliner_wanted`, but the splice also needs a resolvable callee and a
`spliceable` verdict). A **call-free** callee (exactly `leaf`) needs
`SLAG_INLINE_LEAF=1` *and* `SLAG_INLINE` to splice — and even then it did not
engage on `direct_leaf` (measured: no change, no helper/IR change), so the
feedback record or `spliceable` is refusing it, not just the flag.

The reason it is off is a measured regression: splicing a call-free callee
competes with the leaf lane's own fused sequence, and one such splice measured
richards' `run` loop **38% slower**. That heuristic ("never splice call-free")
is too broad — for `direct_leaf` the lane is clearly worse than a splice — but
changing it needs the Octane regression rows in the same gate, which the corpus
does not contain. This is why it was left for a dedicated pass rather than a
quick flip.

## Next steps, in evidence order

1. Find why the splice refuses `direct_leaf` (dump the `icensus` refusal
   verdict; check `resolve_callee`/`spliceable`/feedback presence).
2. Make the callee-free splice specialization-aware: splice only a tiny body
   whose arguments the caller can type as numbers, and keep the leaf lane for
   the rest. Gate on `direct_leaf` **and** richards (Octane) in the same session
   before shipping.
3. `closure_capture` (16x) additionally needs the callee's environment resolved
   inside a spliced region (see `.notes/jit-specialization.md`, S3-C) — a bigger
   cut than the leaf case.
