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

The inliner already exists and is deliberately off

The decisive evidence (this pass):

    $ SLAG_INLINE=1 SLAG_INLINE_LEAF=1 SLAG_TRACE=inline \
        slag.exe tools/corpus/workloads/calls/direct_leaf.js
    inline: site 1: 16 steps, 0 call records, 0 with a callee id
    inline: 16 call sites, 0 monomorphic, 3 blocks
    inline: b1 spliced=false ... why=call site not monomorphic

So `sites_from_feedback(body)` finds **0 call records** for the `leaf(i)` site:
the splice is driven by the interpreter's call-site probe (`body.feedback`), and
`bench` is compiled eagerly (a script body) without ever running interpreted
enough to record one. A statically-known local call (`leaf` is a hoisted
function declaration) never gets a callee id this way. Enabling the splice with
`SLAG_INLINE`/`SLAG_INLINE_LEAF` therefore changes nothing — the pass has no
site to splice and emits no `icensus`.

`crates/jit/src/opt/pass/inline.rs` also carries the reason it is off: splicing
a call-free callee competes with the leaf lane's own fused sequence, and one
such splice measured richards' `run` loop **38% slower**. `SLAG_INLINE_CENSUS=1`
prices a run by call traffic stuck in refused sites; `SLAG_INLINE_SITE` restricts
the splice to named body sites for a same-binary A/B.

## Next steps, in evidence order

1. The real fix is **static callee resolution**: a direct call to a hoisted
   function declaration whose binding is never reassigned has a compile-time
   callee. Certify that (no assignment to `leaf` in scope), lift the callee's
   body, specialize its parameters from the call's argument types, and splice
   it. This does not depend on the runtime feedback the inliner currently needs.
2. Keep the leaf lane for everything else. Gate any change on `direct_leaf` **and**
   a richards (Octane) row in the same session — the corpus does not contain the
   shape that regressed.
3. `closure_capture` (16x) additionally needs the callee's environment resolved
   inside a spliced region (see `.notes/jit-specialization.md`, S3-C) — a bigger
   cut than the leaf case.

`SLAG_TIER_GATE=0` (force loop bodies onto the opt tier) moved `direct_leaf`
~7% and `closure_capture` ~7% in one noisy pass, but it is a global knob, the
opt tier still guards a parameter it cannot type, and it cannot reach node's
0.58 ns. Not a landable win on its own; it is a hint that the leaf's per-step
lowering is looser than the opt tier's, worth re-measuring interleaved if
picked up.
