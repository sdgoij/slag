# Arguments forwarding: the 2.59 M-box allocation in `raytrace`

Found 2026-11-30 while closing the scavenge thread. Not started.

## The measurement

The dead-set census (`.notes/scavenge-plan.md` §5 risk 2) showed `raytrace`
allocating **2 594 635 `ArgumentsSlots` boxes** over one run — 25% of its dead
cohort, and the single largest non-`JsObject` type. Each also costs a `JsObject`
for the arguments object itself, a `length` property and one property per actual
argument.

## The mechanism

`raytrace.js` defines its classes through Prototype.js's `Class.create`:

```js
var Class = { create: function() {
  return function() { this.initialize.apply(this, arguments); }
}};
```

So every constructor call — `new Vector(...)`, `new Ray(...)`, `new Color(...)`,
millions of them — enters a body that observes `arguments` and does nothing with
it but hand it to `.apply`. `analyze_scope` sets `arguments_slot` whenever the
body observes `arguments`, and `compile_body` then emits `Step::CreateArguments`
once at body entry, which builds the mapped arguments object, defines `length`
and one index property per argument, and (for the sloppy form) the parameter
map. `Step::CallApply` immediately reads that object's length and elements back
and forwards them to `initialize`.

Every engine that matters special-cases exactly this: the arguments object is
never created when its only use is `Function.prototype.apply`/`call`.

## The lever

Recognize, in the scope analysis, the case where the body's **only** observation
of `arguments` is the second operand of a `f.apply(thisArg, arguments)` /
`f.call(thisArg, ...)` member call, and lower that site to a form from which the
arguments object is never materialized: the `CallApply` handler already guards
on the resolved function being the realm's `apply`/`call` intrinsic, so on that
path it can read the activation's own argument slice (`vm.call_args`, which the
certified frame and the leaf lanes already fill for an `arguments`-slot body)
instead of an object it just had to build.

**The constraint that shapes it: `f.arguments`.** `ExecutionContext` carries
`arguments_object` and its doc says it "serves it while this activation runs, so
a body that never names `arguments` still exposes the object to
`f.arguments`" — `Function.prototype.arguments` is read back by matching the
context's `function` (`Agent::activation_arguments` -> `running_arguments`). So
materialization is not skippable, only *deferrable*: the activation must record
enough to build the object later (its argument slice and, for the mapped form,
the function environment), and `running_arguments` must build it on first read
exactly as `create_mapped_arguments_object` would. That is the first piece of
work, and it must come before the compiler change, or `f.arguments` silently
returns `undefined`.

Expected: the 2.59 M allocations, their `length`/index property definitions and
the parameter map all disappear from `raytrace`, plus one fewer `CallApply`
argument copy per call. That is the young-cohort quarter the GC work could not
touch, and it is an engine-level win independent of the collector.

## Where it lands

- `analyze_scope` (`crates/runtime/src/ir.rs`): a second, narrower scan —
  `observes_arguments` stays, plus `arguments_forwarded_only`, true when every
  reference is `arguments` as the last argument of a `.apply`/`.call` member
  call on the same expression.
- `compile_body`: skip `Step::CreateArguments` for that shape, and mark the
  `CallApply` site so its handler reads `vm.call_args` when the intrinsic guard
  passes (the callee's frame must still not see a materialized object, so the
  `arguments` binding stays `undefined` exactly as the interpreter's
  `body_observes_arguments` path already does for the unobserved case).
- The JIT: `CreateArguments` is already leaf-excluded and `CallApply` is
  excluded too, so both stay on the general path; the new field on `CallApply`
  needs the four-file helper mirror only if it becomes a separate helper.
- Tests: `(function (a, b) { return function () { return h.apply(this, arguments); }; })`
  must not allocate (assert on `Heap::live_count` deltas around the call), a
  shadowed `apply` must still receive a real arguments object, and the mapped
  semantics (`arguments[0] = 9` writing a parameter) must be unchanged wherever
  the object *is* materialized.

## Why it was not started here

It is a compiler/analysis change plus an interpreter handler change plus a
`sweep`-validated JIT interaction, and the collection work it came out of is
being closed in the same session. It is also the highest-value item this thread
uncovered, so it is written down rather than lost.
