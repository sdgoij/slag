# test/staging/sm triage

`test/staging/sm` is the only area that still fails. Everything else
(`test/language`, `test/built-ins`, `test/annexB`, `test/intl402`,
`test/harness`) is at 100%.

Measured with the release build and the LF test262 clone pinned at
`4a1e9623`:

```
slag: 53159/53167 tests passed (99.98%), 8 failed
```

Reproduce (WSL, from `javascript-zoo`):

```
python3 harness/test262.py ~/slag-zoo-target/release/slag -c slag \
  --test262-dir /home/t/test262-lf -j 16 -t 15 -v > /home/t/full.log 2>&1
```

Use `-v` and parse its `path: <verdict> <ms>` lines; `-o` hangs after
printing the summary (the harness never reaches `reporter.write`), so an
output file is only written when the run is left to finish on its own.

The run started at 153 failures; the commits listed below closed 119.
Every remaining failure is in `test/staging/sm`, so the non-staging areas
are still at 100%. The counts below are failing test *files*.

## Closed this round

| Area | Fix | Commit |
| --- | --- | --- |
| `Number.prototype.toFixed` | sign only when `x < 0`, so `(-0)` prints `"0"` | `f3f389fc` |
| `Date.prototype.toISOString` | extended year pads to six digits (`"-000001"`) | `f3f389fc` |
| `Math.atanh` | split at \|x\| = 0.5 (the `log1p` form lost ~400 ULP near ±1) | `f3f389fc` |
| String exotic `"-0"` index | `new String(s)["-0"]` is undefined (spec 10.4.3.1 step 5) | `f3f389fc` |
| `Reflect.construct/get/set` | an explicit `undefined` newTarget/receiver is present, not absent | `f3f389fc` |
| `RegExp.prototype.toString` | object receiver only, `ToString(source)` before `Get(flags)` | `f3f389fc` |
| Proxy `get`/`set` | the trap is looked up once (the runtime's accessor pre-walk duplicated it) | `f3f389fc` |
| ES2025 Set methods | walk the live `[[SetData]]`; `union`/`symmetricDifference` take the keys iterator before copying | `f3f389fc` |
| `%TypedArray%.prototype.slice` | same-type copy is byte-wise, per element (NaN payloads, same-buffer views) | `f3f389fc`, `a6813058` |
| Array literals > 1024 elements | incremental lowering (the fused create needs one slot per element) | `f3f389fc` |
| `DateString`/`TimeString` | `"-"` + 4 digits (only the Date Time String Format uses ±6) | `a6813058` |
| RegExp unicode escapes | lone lead/trail surrogate escapes are valid; legacy `{` that is not a quantifier is literal | `f85bd747` |
| `RegExp.prototype.test` | follows `RegExpExec` (an own `exec` is honoured) | `65bd410f` |
| `EscapeRegExpPattern` | escape `/` only outside a class; escaped line terminators render canonically | `65bd410f` |
| Class field initializers | NamedEvaluation gives an instance field's anonymous function the field name (`#name` for private) | `7de66b9d` |
| `Iterator.from` | `OrdinaryHasInstance(%Iterator%)` decides wrapping; the wrapper's `next`/`return` drop their argument and return the raw result; `flatMap` closes the outer iterator on an inner failure | `681eb11e` |
| `%TypedArray%.prototype.set` | RequireInternalSlot, then the offset, then the buffer validity, then `ToObject`/`LengthOfArrayLike` | `9e23497c` |
| `let` as a label | only strict mode forbids it, so sloppy `let: 42` parses | `8ac2b409` |
| Object-literal method captures | the JIT helper read the (unsynced) agent context, not `vm.lexical_env` | `c8c7287f` |
| Compiled `try` inside a register-lowered loop body | `apply_register_runs` re-based labels/fixups but not the handler table | `c8c7287f` |
| Arrow concise body in a for-head | the body inherited `[+In]` instead of the head's `[~In]`, so `for (x => 0 in 1;;)` parsed | `9a45c265` |
| `for await` with a classic head | only the for-in form was rejected; `for await (;;)` parsed | `9a45c265` |
| `Function` parameter string | the spliced source let the body close a comment the parameters opened | `9a45c265` |
| Class-scope binding | only a BindingIdentifier declares one; NamedEvaluation only names the constructor | `9a45c265` |
| Derived-constructor `this` | the frame slot carries the TDZ marker until `super()` writes it | `9a45c265` |
| SuperProperty order | this check → key → `GetSuperBase` → `ToPropertyKey`; `super()` fetches the superclass before its arguments | `9a45c265` |
| Bound function prototype | the target's `[[Prototype]]`, not `%Function.prototype%` | `9a45c265` |
| `new super.m()` / param-default `new.target` | parser gaps | `9a45c265` |
| `Array.prototype.at` / `%TypedArray%.at` | a negative index that stays negative is out of range, not clamped to 0 | this commit |
| `Array.prototype.toLocaleString` / `%TypedArray%` | the `toLocaleString` lookup is a GetV: the accessor sees the primitive element | this commit |
| TypedArray iteration | the iterator's length is `[[ArrayLength]]`, not the shadowable `length` property | this commit |
| `$262.createRealm` | the new realm gets its own `$262`, and the returned object is that host object | this commit |
| `new %TypedArray%(buffer, …)` | `ToIndex(byteOffset)` → alignment → `ToIndex(length)` → detached check → bounds | this commit |
| SpeciesConstructor | `constructor` need only be an Object; only `@@species` must be constructible | this commit |
| `Array.from` / `of` / `fromAsync`, species ctors | IsConstructor is the runtime slot check, not crux's "every ECMAScript function" | this commit |
| `@@unscopables` | exactly the spec's 16 names (so `with` still sees `indexOf`, `map`, …) | this commit |
| `Array.prototype.filter` | no trailing `Set(length)`; the species object already carries the length | this commit |
| TypedArray non-index [[Set]] | the `throw` flag was hard-coded false, so `ta.length = n` never threw | `f216cd4b` |
| A `finally` interrupted by a contained transfer | the pending control the finally was draining is snapshotted per handler and restored when the body completes normally | `67e2c215` |
| `ToIndex` upper bound | 2^53-1 is a valid index (the bound is inclusive), so a detached `getInt8(2^53-1)` is the TypeError, not a RangeError | this commit |
| `\u{…}` with long leading zeros | CodePoint is `HexDigits`, not a fixed width — saturate instead of capping at 6 digits (two lexer copies) | this commit |
| `delete` on a primitive base | DeletePropertyOrThrow wraps with ToObject, so `delete "foo".length` is false / throws in strict | this commit |
| `Error.prototype.toString` | a function receiver is an Object (SM's extension-land tests) | this commit |
| AggregateError / SuppressedError props | `errors`, `error`, `suppressed` are non-enumerable (CreateNonEnumerableDataPropertyOrThrow) | this commit |
| `JSON.parse` reviver source | a repeated member name replaces its ParseRecord, so the last value's source is the one reported | this commit |
| Register-run member stores | an expression-position `o.x = v` (`var d = o.x = v`) had no register form for its result and left the run's value stack one short | `a9e37462` |
| RegExp exec `lastIndex` order | ToLength(Get(lastIndex)) runs before the pattern/flags are read, so a `valueOf` that calls `compile()` is honored by this exec | this commit |
| Duplicate block functions | B.3.3.4 instantiates every declaration and the last wins (env path and certified flat slots); generator/async duplicates are still early errors | this commit |
| Annex B block entry | a sloppy block *creates* the var binding only when absent (initialized to `undefined`) and leaves an existing one untouched; the declaration statement copies the block closure in when evaluated (B.3.3.3) | this commit |
| Labelled function declarations | `l: function f(){}` parses as a normal (block-level) declaration in sloppy code, is a SyntaxError in strict code and for generator/async forms, and labels are dropped | this commit |
| Certified block-function shadow | a `let` (with or without an initializer) that shadows a live Annex B var writes its scratch shadow slot, and the var slot is not retired while the var binding is live | this commit |
| Fast script block function | a nested block-level function/class shadowing a declared top-level name bails the script's fast path | this commit |
| Computed-key naming | `SetFunctionName` uses the ToPropertyKey'd computed key for object methods, class methods/fields; an empty-description symbol key is `"[]"`, a description-less symbol is `""` | this commit |
| Arrow as a member base | an unparenthesized arrow is an AssignmentExpression, not a LeftHandSideExpression, so no `[`/`.`/`(` may follow it — `()=>{}` then `[x] = 1` is two ASI-separated units, not a member assignment | this commit |
| `async function` primary | `async function(){}` parses as a PrimaryExpression, so `true && async function(){}` is valid (V8 accepts it) | this commit |
| Logical-assignment naming | `a ??= / ||= / &&= function(){}` names the function after `a` on the executed path (a parenthesized `(a)` does not) | this commit |
| for-in head naming | the Annex B `for (var a = <anon fn/class> in obj)` initializer takes `a` as its name (B.3.5 NamedEvaluation) | this commit |
| Destructuring exhaustion | an exhausted pattern element does not step `next()` again; it receives `undefined` (spec 13.15.5.5), in the compiled/cold path, the JIT helper, and both tree-walker array patterns | this commit |
| Super destructuring target | `[super.x] = …` / `({k: super.x} = …)` write through a super reference (receiver `this`), not a plain member reference on the prototype | this commit |
| Destructuring target grammar | a parenthesized Array/Object literal or assignment in an element target is not an AssignmentElement, a member/call suffix on an Array/Object literal base is an early error (`{a=0}.x`), and `eval`/`arguments` parse as valid IdentifierReferences in strict | this commit |
| `for (pattern in …)` head | an Array/Object-literal head lowers through destructuring assignment instead of `eval_reference` (`for ({__proto__: x} in …)`) | this commit |
| Escaped statement keyword | an escaped spelling is an IdentifierName, never the keyword, so the statement dispatcher falls through to the label/expression arms (`\u0064o { } while (0)` no longer parses as a do-while) | this commit |
| Retroactive strict params | a body `"use strict"` re-validates the parsed parameter names against the future-reserved words, not only `eval`/`arguments` and duplicates | this commit |
| `Function` private names | the dynamic-`Function` body runs the private-name lexical walk with an empty enclosing-class env, so `this.#x` with no declaration is a SyntaxError | this commit |
| Simple case folding | `simple_case_fold` gained the compatibility simple folds the `to_lowercase` approximation missed (Greek symbol variants ϐϑϕϖϰϱϴϵ, prosgegrammeni ι, long-s-with-dot ẛ, the Cyrillic 1C80–1C88 additions) | this commit |
| Unicode backreference boundary | a `/u` backreference no longer matches only the lead half of a surrogate pair in the input (and an empty backreference no longer probes out of bounds) | this commit |
| `@@replace` read order | the accumulation loop reads `LengthOfArrayLike` (`length`) before `0`/`index`/captures/`groups`, matching the spec's observable order | this commit |
| `(eval)(...)` directness | parentheses are transparent to a reference, so `(eval)(...)` is a direct eval: the compiler, the tree-walker, and the two frame-slot certification predicates all look through `Paren` (a certified body would keep `var` in a frame slot the direct eval cannot see) | this commit |
| Proxy descriptor value invariant | a non-configurable, non-writable data property must keep its value when a `getOwnPropertyDescriptor`/`defineProperty` trap reports it with `writable: false`; the value check was gated on `writable` being omitted | this commit |
| `Atomics` detach re-check | index/value conversions run before the IsDetachedBuffer check, so the buffer is re-validated after them and before every memory access | this commit |
| `ArrayBuffer.prototype.slice` | the detached check also runs *after* the species `Construct` (node runs the constructor first, spec order) | this commit |
| Field initializers `[~Await]`/`[~Yield]` | `await`/`yield` are plain identifiers in a field initializer (computed keys still inherit the enclosing `[+Await]`/`[+Yield]`) — closes `fields/await-identifier-script` and `-module-3` | this commit |
| `%Generator.prototype%[@@iterator]` | removed its own `@@iterator`; it inherits `%Iterator.prototype%`'s | this commit |
| `CanDeclareGlobalFunction` | a configurable property (data *or* accessor) is redeclarable, not only a writable+enumerable one | this commit |
| `Object.preventExtensions` on a function | materializes the function's deferred boilerplate own properties before freezing extensibility | this commit |
| `delete` over an optional chain | a nullish `?.` base or an upstream short-circuit makes the operand a value, so the delete is `true` and no key runs (`delete a?.b.c`); the delete node also owns the chain-flag clear because it bypasses `compile_expr_inner` | this commit |
| `RegExp` legacy statics | `input`/`lastMatch`/`lastParen`/`leftContext`/`rightContext`/`$1`-`$9` track each successful RegExpBuiltinExec (V8 semantics: an unmatched group reads `""`, `lastParen` is the last group's value, a failed match leaves the state) | this commit |
| `Object.setPrototypeOf` | no "same prototype" short-circuit: spec 20.1.2.22 calls `[[SetPrototypeOf]]` unconditionally, so a trap that revokes the proxy stays observable | this commit |
| Sloppy `Function` `caller`/`arguments` | a sloppy ordinary function's own pair became accessors: `arguments` is the live activation's object (recorded on its execution context), `caller` is the calling function (censored to null from a strict/native caller); `%Function.prototype%` keeps the `%ThrowTypeError%` pair | this commit |
| `.arguments` observation | a member read named `arguments` makes the body materialize its arguments object in both scans, so `f.arguments` works in a body that never names the identifier | this commit |

## Closed: the per-iteration environment bug

The two failures that motivated the audit (`staging/sm/TypedArray/set-detached`
sloppy and `staging/sm/RegExp/prototype-different-global`) had two independent
causes, both now fixed.

1. **Object-literal methods/accessors captured a stale environment.**
   `object_method`/`object_accessor` read
   `agent.running_context()?.lexical_environment`, which the interpreter keeps
   synced with `Vm::lexical_env` but the JIT does not. A method created inside
   a JIT-compiled body therefore captured the context env from before the
   block/catch/per-iteration env was pushed, so its own body could not reach
   the per-iteration bindings (a direct read: `ReferenceError: "buffer" is not
   defined`; `typeof`: `undefined`). The recursive literal in
   `assert.throws(err, () => ta.set(src, { valueOf() { … buffer … } }))` made
   the method's body the place the missing bindings were read. Both helpers
   now take the authoritative env — `self.lexical_env` from the interpreter,
   `vm.lexical_env` from the JIT.

2. **A `try` inside a register-lowered loop body had a stale handler table.**
   `Compiler::apply_register_runs` collapses straight-line runs of steps into
   one `RunRegBody` and re-bases the labels and the body's fixups, but not
   `self.handlers`. A handler registered by a `try` in the collapsed body kept
   its pre-collapse indices, so `throw_machinery` jumped to `CatchBind + 1`:
   the catch body ran without binding its parameter, its three `LeaveBlock`s
   popped the function environment, and the next step underflowed the
   environment stack (`SyntaxError: Environment stack underflow`, then
   "Cannot read properties of null" once the resolution chain was gone). The
   handler table is now re-based too, and a run that would cover a handler
   boundary step keeps the body on the step path.

Shape that reproduced the first cause (with `sta.js` + `assert.js` +
`detachArrayBuffer.js` concatenated, run with `--test262-object`):

```js
function* createTypedArrays() {
  for (let n of [0, 1, 4, 4096]) {
    let buffer = new ArrayBuffer(n * 4);
    yield { typedArray: new Int32Array(buffer), buffer };
  }
}
for (let [offset, error] of [[0, TypeError], [1000000, TypeError], [-1, RangeError]])
  for (let source of [[], [0], new Int32Array(0), new Int32Array(1)])
    for (let { typedArray, buffer } of createTypedArrays())
      assert.throws(error, () => typedArray.set(source, {
        valueOf() { $DETACHBUFFER(buffer); return offset; },
      }));
```

Inside `valueOf`, every captured binding read `undefined` (`typeof` reported
`undefined`, a direct read threw `ReferenceError: "buffer" is not defined` —
*not* a TDZ error) while the loop body itself still resolved them and the
global `$DETACHBUFFER` still resolved: the method's `[[Environment]]` chain
did not reach the per-iteration record.

What the audit established, and what it cost to learn:

- **`typeof` was the tell.** A read that gives `ReferenceError: name is not
  defined` for one spelling and `undefined` for `typeof` is an *unresolvable
  identifier*, not a stale slot read — so the compiled body was resolving
  `buffer` dynamically, and the only question was which env it walked from.
  `LoadPerIteration` would have said "Cannot access a binding before
  initialization" instead.
- **JIT-only and baseline-tier.** `--jitless` was correct and `SLAG_OPT=0`
  still failed, so it was the Cranelift path, not the optimizing tier.
  `SLAG_INLINE` and `SLAG_MEM2REG=0` made no difference.
- **Deterministic, not GC timing.** `--gc-stress`, `--nursery-stress` and
  `--gc-verify` broke the same call as a plain run.
- **The loop head had to destructure and two JS frames were required**
  (`assert.throws` or any local `check(f)`). Both were red herrings for the
  *cause* — they only made the read land in a nested function body — but the
  destructured head is what makes the per-iteration env the only holder of
  the names.
- **The trace that settled it** was per-env pointer logging in
  `create_function`/`create_arrow` and `DeclarativeEnv` walks, which showed
  the method created in a compiled frame capturing the root env instead of
  the loop's per-iteration env.

## Remaining, by root cause

Ordered roughly by cost/benefit. Counts are test files (the harness runs a
sloppy and a strict variant of many, so the failing-run count is higher).
58 files remain.

### 1. `flatMap` leftovers (0) — closed

The whole `Iterator.from` / wrapper cluster and the four `flatMap` close
cases now pass (`681eb11e`).

### 2. Class semantics — closed

All 14 files pass. `test/staging/sm/class` is 94/94. The fixes, in one place:

- **NamedEvaluation never declares a class-scope binding.** Only a
  BindingIdentifier does (`class.name`); an anonymous class assigned to `C`
  only names the constructor, so `chain = class extends chain {}` reads the
  OUTER `chain` (in TDZ when it is a `let` initializer) instead of a
  shadowing inner binding (`superPropChains`).
- **A derived constructor's `this` slot carries the TDZ marker** until
  `super()` binds it, and `SuperCall` writes the constructed object back
  into the frame slot; a certified body reads `this` from that slot, so a
  read before `super()` is a ReferenceError again
  (`derivedConstructorTDZExplicitThis`).
- **`GetSuperConstructor` runs before the arguments.** A new
  `Step::PushSuperCtor` fetches it before `compile_arguments`, so an
  argument that changes the running constructor's [[Prototype]] does not
  change what `super()` calls (`superCallOrder`), and the default derived
  constructor reads the live prototype too (`superCallProperBase`).
- **SuperProperty evaluation order** (spec 13.3.7.1): the this-binding check
  (`Step::SuperThisCheck`) runs before a computed key evaluates, then the
  key, then `GetSuperBase`, and only then `ToPropertyKey` — so
  `super[super()]` throws without calling `super()` and a key whose
  `toString` mutates the prototype still reads the original base
  (`superPropOrdering`, `prop-expr-*`). `delete super[k]` evaluates the key
  after the this check and then throws (`superPropDelete`).
- **`new super.constructor()` parses** (a SuperProperty is a
  MemberExpression), and `new super()` is rejected.
- **A string-literal `constructor` key is the constructor** (spec 15.7.1
  PropName), not just the identifier spelling (`stringConstructor`).
- **A bound function's [[Prototype]] is the target's**, not
  `%Function.prototype%` (spec 10.4.1.3 step 1) — `instanceof` and a
  subclassed constructor's `bind` then work, and a null prototype is
  carried (`boundFunctionSubclassing`).
- **`new.target` in a parameter default** parses: a function's
  FormalParameters are its own `new.target` context, set before the body
  parses (`newTargetDefaults`).
- **A direct eval in a derived constructor may call `super()`.**
  `EvalContext` carries `in_derived_constructor`, gated on
  `field_initializer_depth == 0` so an initializer's eval still rejects it
  (PerformEval's Additional Early Error Rules).

Also closed: `fields/bug1587574` and `class/fields-static-class-name-binding*`
(the class-scope binding fix covers the static-field TDZ).

### 3. SpiderMonkey/shell-only (out of scope) (5)

The legacy `Function.prototype.caller`/`arguments` cluster is CLOSED (see
below) — its own-`arguments` magic, `caller` censoring, and eval-frame
skipping now match node. What stays is SM's native-code `toString` shape
and implementation-defined legacy date parsing:
`Function/10.2.1.1.6`, `Function/function-bind`,
`Function/function-toString-builtin`, `Function/function-toString-builtin-name`,
`Date/non-iso`.

### The legacy `Function.prototype.caller`/`arguments` cluster — closed

Fourteen fixtures (`function-caller-restrictions`, `function-properties`,
`censor-strict-caller`, `function-caller-skips-eval-frames`,
`regress-577648-{1,2}`, `regress-586482-{1..4}`, `regress-584355`,
`arguments-property-access-in-function`) were one mechanism. The shape that
satisfies both the built-ins `prop-desc`/`accessor-properties` fixtures and
the web-legacy readers:

- `%Function.prototype%` keeps its `caller`/`arguments` accessors as
  `%ThrowTypeError%` (get === set, enumerable false, configurable true); the
  built-ins fixtures assert those identities.
- A sloppy ordinary function (`this_mode == Sloppy`, not a method, async or
  generator) gets its own `caller`/`arguments` **accessors**, materialized
  with the rest of its deferred boilerplate (`ensure_function_properties`).
  V8 uses non-writable data properties there; accessors read the same and let
  the engine answer `f.arguments` without a per-call property write.
- `f.arguments` is the activation's arguments object, recorded on its
  `ExecutionContext` when materialized. `f.caller` is the function of the
  nearest enclosing function context, censored to null when that caller is
  strict/arrow/async/generator/method/native (so the ES5 `15.3.5.4_2-*gs`
  fixtures' `caller || caller.throwTypeError` still throws, and SM's censor
  fixtures see null).

Three traps:

1. **`.arguments` is an observation route.** The "bind undefined instead of
   building the object" optimization assumed only the identifier `arguments`
   could observe it. A body reading `obj.f.arguments` can, so both scans
   (`analyze_scope`'s and `script::body_observes_arguments`) now treat a
   member read named `arguments` as observing; only a body that mentions the
   name pays for the object (the tiny Sputnik helpers keep the fast
   binding).
2. **Every lane must fill the context's `function`.** The certified
   construct and `tail_prepare_ordinary` lanes skipped it unless the body had
   an arguments slot; without it `f.caller`/`f.arguments` cannot find the
   activation and silently report null. Both now store it unconditionally
   (one `Value` store, matching the certified-call lane that always did).
3. **An inlined activation has no context.** A certified leaf runs on its
   caller's Vm, so the caller is the nearest enclosing function context, and
   only while the innermost active run's `current_function` is that
   activation (`ir::is_running_activation`). A tail call replaces the frame,
   so its "caller" is the grandcaller (SM's behavior).

### 4. NamedEvaluation leftovers (6)

- `Function/function-name-computed-01/02`, `function-name-property`,
  `function-name-method` — the class-field case needs V8/SM's class-body ASI
  behaviour: a field initializer ending in an arrow body is terminated at the
  line break (`a = () => {}` ⏎ `["b"] = 1` is two fields in V8; ours continues
  the member expression). The remaining cases are computed method/property
  keys with empty-description symbols.
- `Function/function-name-for` — a `for (var x = <anon fn> in obj)` head is
  NamedEvaluation (Annex B B.3.5).
- `Function/function-name-assignment` — parse error.

### 5. TypedArray and Array receivers — nearly closed

Closed this round: `TypedArray/{at,toLocaleString,iterator,
iterator-next-with-detached,constructor-buffer-sequence,slice-species,
set-wrapped}`, `Array/{at,toLocaleString,from_constructor,from_errors,
species,unscopables,values}`. Two of the fixes were receiver-wide:

- **IsConstructor must be the runtime slot check.** `crux::value::is_constructor`
  reports *every* ECMAScript function as constructible, so
  `Array.from.call(() => ({}), xs)` constructed the arrow and threw
  "not a constructor". `crate::function::is_constructor(agent, v)` narrows
  through the `EcmaFunction` slots (arrows, methods, async/generators are not
  constructors); every runtime site that gates behaviour on constructibility
  (Array `from`/`of`/`fromAsync`, the Array `@@species` ctor, the
  TypedArray/Promise/RegExp/ArrayBuffer `SpeciesConstructor`s,
  `%TypedArray%.from`/`of`, NewPromiseCapability) now uses it.
- **The `@@unscopables` object had extras.** A `with (array)` resolved
  `indexOf`/`map`/`join`/… as unscopable, so they fell through to the outer
  scope (`ReferenceError`) instead of the with-object's chain. The list is
  now exactly the spec's 16 names.

Still failing, both bound-up with detached buffers:
`Atomics/detached-buffers` and `extensions/ArrayBuffer-slice-arguments-detaching`
(`DataView/get-set-index-range` closed with the inclusive `ToIndex` bound).

### 6. Annex B block-level functions + arguments — arguments conflict remains (2)

Five of the six `lexical-environment/block-scoped-functions-*` fixtures are
closed (`-eval`, `-label`, `-notapplicable`, `deprecated-redecl`, `strict`) and
`regress-602621` now passes every check except its `arguments` assertion.

The two that still fail (`block-scoped-functions-annex-b-arguments` and
`regress-602621`) both require a block function named `arguments` to overwrite
the function's `arguments` object. That is SpiderMonkey's non-spec behaviour.
FunctionDeclarationInstantiation step 22.f appends `"arguments"` to
`parameterNames`, and B.3.3.1 skips the hoist for any `parameterNames` entry,
so the arguments object must survive — which is exactly what the normative
test262 fixture `annexB/language/function-code/block-decl-func-skip-arguments.js`
asserts (node fails that fixture too). The two expectations are mutually
exclusive; we follow the normative test and leave these two staging fixtures
failing. Do not "fix" them by relaxing `param_bindings.contains` in the Annex B
hoist.

### 7. Early errors the parser does not raise — closed

`PrivateName/lexical-presence`, `misc/future-reserved-words`, and
`syntax/keyword-unescaped-requirement` are closed. A `"use strict"` directive
in a body now re-validates the already-parsed parameter names against the
future-reserved words (not just `eval`/`arguments` and duplicates); an escaped
spelling of a statement keyword (`\u0064o { } while (0)`) is no longer taken as
the keyword at statement position; and the `Function` constructor's body runs
the private-name lexical walk with no enclosing class, so `this.#x` with no
declaration is a SyntaxError. (The lexer already carried the `escaped` bit and
`at_keyword` already honored it; the gap was the statement dispatcher, which
matched `from_identifier` without checking the bit.)

`expressions/destructuring-pattern-parenthesized` and
`destructuring/bug1396261` were closed earlier: a parenthesized Array/Object
literal or assignment in an element target is not an AssignmentElement, a
member/call suffix on an Array/Object literal base is an early error, and
`eval`/`arguments` parse as valid IdentifierReferences in strict.

The three before those are also closed: `Function/invalid-parameter-list` now
validates the parameter text as `FormalParameters` on its own
(`parse_dynamic_parameters`), `statements/arrow-function-in-for-statement-head`
threads the for-head's `[~In]` into the arrow's concise body, and
`AsyncGenerators/for-await-bad-syntax` rejects the classic `for await` head.
`syntax/let-as-label` and `syntax/escaped-let-static-identifier` are fixed by
`8ac2b409`.

### 8. `FinallyEnd without a pending control` — closed

`Function/return-finally` and `generators/return-finally` were one VM
control-flow bug: the pending control a `finally` is draining was *discarded*
when a transfer inside the finally overrode it, so a finally whose own abrupt
completion was then contained again (a `break`/`continue` of a loop that lives
inside the finally) reached `FinallyEnd` with nothing to apply.

Example:

```js
try { return 42 } finally { do try { return 43 } finally { break } while (0) }
```

The inner `return 43` pops the outer `Return 42` (correct: it overrides), the
`break` pops `Return 43`, the do-while swallows the break, and the finally
completes *normally*, so B (return 42) must still be applied.

`SaveCompletion` now snapshots the record the finally is draining (stack
length + the top record, keyed by the try statement's handler so a nested
finally's skipped restore cannot shadow an enclosing one), and
`RestoreCompletion` puts it back when the body completes normally. The steps
carry the handler index for that reason; the per-step JIT gets
`save_completion`/`restore_completion` helpers (the optimizing tier already
refuses `EnterTry`, so it needs nothing).

Trap found while measuring: a compiled **self**-tail-call back edge re-enters
the body without resetting the Vm's control stacks, so a body that enters a
`finally` and then tail-calls itself leaves one `pending` record per
iteration. That leak is pre-existing (harmless while nothing read the stack),
but snapshotting the whole `pending` vec turned it into an O(n²) walk
(14 s for the 100 000-iteration `tco-finally` fixture). The per-handler
snapshot is O(1), which keeps `tco-finally` at ~6 ms; the leak itself is still
there and should be fixed by resetting the control state on that back edge.

### 9. RegExp leftovers — closed

`RegExp/replace-trace`, `unicode-back-reference`, and `unicode-ignoreCase`
are closed. The fold table was missing the compatibility simple mappings
(the Greek symbol variants, `ι`, `ẛ`, and the Cyrillic `1C80`–`1C88`
additions) that `to_lowercase` does not produce; a `/u` backreference now
rejects a match whose boundary falls inside a surrogate pair; and the
`@@replace` accumulation loop reads `length` before `0`/`index`/captures/
`groups`. The built-ins `named-groups/unicode-references` crash the boundary
check first exposed (an empty backreference at position 0 indexed `end - 1`)
is fixed too.

The two `*-local-tolength-recompilation` files closed earlier with the
exec-order fix: RegExpBuiltinExec reads `lastIndex` (ToLength) *before* the
pattern/flags, so a `valueOf` calling `compile()` is honored by that same
exec.

### 10. Stress/perf (0)

Both `test/staging/sm` stress fixtures are closed; the measurements are in
`.notes/javascript-zoo-plan.md`.

`TypedArray/sort_large_countingsort` timed out because
`TypedArray.prototype.sort` was an insertion sort — 33 s for a 262 144-element
`Int16Array`. It uses the array built-ins' stable merge sort now: 76 ms.

`regress/regress-1507322-deep-weakmap` timed out because a `WeakMap` was a
`Vec` with a linear scan (25.9 s to build 100 000 entries, 12.4 s to walk
them) and because the GC's ephemeron fixpoint was a pass per chain level
(O(edges × depth): 84 s for one collection). The table is a `MapCollection`
now (hash index) and the fixpoint is a worklist: build 40 ms, collection
44 ms, walk 41 ms, and the whole fixture 0.17 s.

### 11. Singletons (rest)

`Proxy/revoke-as-side-effect`, `statements/regress-642975`,
`extensions/arguments-property-access-in-function` — closed (see the table).

`String/internalUsage` is the only singleton left, and its premise does not
hold: the `String.prototype[@@split]` override is already isolated (the
formatted output is invariant under it). The fixture fails because it asserts
a German date pattern (`2.1.1970`), and the Intl date formatter deliberately
implements an en-US/en surface only (`de` currently formats as `M/d/y`).
Closing it means adding CLDR date patterns (+ padding/order per locale), a
locale-data feature, not a split-isolation bug.

The `object/extensibility-01`, `misc/function-definition-eval`,
`expressions/optional-chain`, `generators/runtime`, `Atomics/detached-buffers`,
`extensions/ArrayBuffer-slice-arguments-detaching`, and
`fields/await-identifier-*` singletons are closed (see the table above).
The `delete`-over-a-chain case has its own compiler trap (the delete node
bypasses `compile_expr_inner`, so it must both guard the short-circuit and
own the chain-flag clear) — recorded in the `slag-bytecode-vm` skill.

The function `name`-inference cluster is closed (`function-name-*`,
`short-circuit-compound-assignment-anon-fns`): computed keys resolve through
`ToPropertyKey`, an empty-description symbol key is `"[]"` while a
description-less one is `""`, logical assignment and the Annex B for-in head
apply NamedEvaluation, and the parser no longer lets an unparenthesized arrow
take a member suffix (which had merged newline-separated class fields).

The `strict/15.4.5.1` heisenbug is closed: an expression-position member
store had no register form for its result, so the collapsed `RunRegBody`
left the value stack one short and the following `StoreLocal` popped a
stale value (the "use strict" directive string). Adding a `console.log`
to the function changed the run segmentation and hid it. The
register lowering now refuses `AssignMemberName`/`AssignMemberComputed`
unless the next step is the (skipped) `SetCompletion` — the same statement-
boundary gate `UpdateMemberName` already used. Keep that gate when adding a
result-producing member store: the register model has no operand for the
assignment expression's value.

### The destructuring flakes — closed

`expressions/destructuring-array-default-simple` and
`...-class` were nondeterministic: roughly 4% (`-simple`) and, through the
harness's `--test262-object --test262-agent` flags, ~60% (`-class`) of runs
failed, with `TypeError: Cannot convert undefined or null to object` and
`ReferenceError: Cannot access 'this' before initialization` respectively.
Both are now fixed: 150/150 (`-simple`) and 40/40 (`-class`, harness flags)
pass, and the full sweep no longer flips them.

Root cause: the implicit default constructor was built with a fresh
`Rc::new(Block { stmts: [] })` body. `Agent::roots.compiled_bodies` and
`PARAMS_CACHE` are keyed by the body `Rc` address, and the synthetic body was
dropped after its compiled (empty) body was cached, so a later *real*
function/constructor body allocated at the reused address served the stale
empty compiled body. A real derived constructor then ran the empty body,
never called `super()`, and `this` was still uninitialized at completion — the
`-class` failure. The `-simple` failure is the same collision on a
generator/function body. The layout-dependence (0/140 with ASLR off, 0/60 at
`--nursery-threshold 16`, ~8% at `1e8`, and no change under `--jitless` or
`--gc-stress`) fits an address-keyed cache; valgrind flagged only the
conservative stack scan reading uninitialized stack words, which is
retain-only.

Fix: `function::default_constructor_body(derived)` returns a canonical empty
body pinned in a thread-local (separate base/derived), so its address is
stable and never reused and its cached compiled body is always the correct
empty one. Never hand `compiled_bodies`/`PARAMS_CACHE` a transient body —
every body that reaches `register_function` must be pinned by one of the
unbounded body caches.

## Notes for the next rounds

- Do not "fix" the shell-only cluster; `Date/non-iso` in particular is
  implementation-defined.
- `String/internalUsage` is a closed boundary, not an open bug: the Intl date
  formatter is an en-US/en surface by design, and the fixture asserts a German
  (`d.M.y`) pattern. Only revisit it together with a CLDR locale date-pattern
  table (default + `dateStyle`, per-locale order/padding); the
  `String.prototype[@@split]` override is already fully isolated.
- No stress/perf fixture is left; the remaining 8 are the documented
  out-of-scope set above.
- Follow-up in the JIT: the compiled self-tail-call back edge re-enters the
  body without resetting the Vm's control stacks (`try_stack`, `pending`,
  `pending_saves`), so a tail call made inside a `finally` leaves one pending
  record per iteration. Correct today only because nothing later reads that
  stack in the same activation; resetting it on the back edge (or refusing
  the fast path when the body has try machinery) would close it.
