# test/staging/sm triage

`test/staging/sm` is the only area that still fails. Everything else
(`test/language`, `test/built-ins`, `test/annexB`, `test/intl402`,
`test/harness`) is at 100%.

Measured with the release build and the LF test262 clone pinned at
`4a1e9623`:

```
slag: 53061/53167 tests passed (99.80%), 106 failed (OOM: 1, timeouts: 2)
```

Reproduce (WSL, from `javascript-zoo`):

```
python3 harness/test262.py ~/slag-zoo-target/release/slag -c slag \
  --test262-dir /home/t/test262-lf -j 16 -t 15 -o /tmp/staging.json test/staging
```

The run started at 153 failures; the commits listed below closed 47.
Every remaining failure is in `test/staging/sm`, so the non-staging run is
still 100%.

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

## Known runtime bug: per-iteration environments (JIT only)

The failure is **JIT-only**: `--jitless` runs the same program correctly, so
the interpreter is fine and the compiled path loses a closure's captured
bindings. `SLAG_OPT=0` still fails, so it is the baseline Cranelift path, not
the optimizing tier.

Shape that reproduces (with `sta.js` + `assert.js` + `detachArrayBuffer.js`
concatenated, run with `--test262-object`):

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

Inside the last `valueOf`, every captured binding reads `undefined` (`typeof`
reports `undefined`, a direct read throws `ReferenceError: "buffer" is not
defined` — *not* a TDZ error) while the loop body itself still resolves them
and the global `$DETACHBUFFER` still resolves. That means the closure's
`[[Environment]]` chain does not reach the per-iteration record at all.

Audit findings (all reproduced against `~/slag-zoo-target/release/slag`):

- **Deterministic, not GC-timing dependent.** `--gc-stress`,
  `--nursery-stress` and `--gc-verify` break the *same single* call as a
  plain run, so this is not a collected-and-recycled environment.
- **JIT-only and baseline-tier.** `--jitless` is correct; `SLAG_OPT=0` still
  fails, so it is the Cranelift path, not the optimizing tier. `SLAG_INLINE`
  and `SLAG_MEM2REG=0` make no difference.
- **The loop head must destructure.** `for (let o of mk())` with
  `o.ta`/`o.buf` inside the closure does *not* reproduce (16 iterations,
  same detach, same `check()` wrapper); `for (let { typedArray, buffer } of
  …)` does. So the per-iteration environment record (two copied names) is
  what goes missing, not a plain loop binding.
- **Two JS frames are required.** `assert.throws` or any local
  `check(f)` reproduces; an inline `try`/`catch` in the same body does not.
  The throw comes from the native `set` *after* `valueOf` returned, i.e. the
  unwind crosses native → arrow → `check`.
- **Only the last body iteration** loses it; earlier iterations log correct
  values, and each iteration creates a fresh closure.

Next step: instrument `per_iteration`/`enter_per_iteration`
(`crates/runtime/src/jit.rs:6817-6877`) and the closure-creation helper to
log the captured `EnvRef` per iteration, then compare it with the record
`per_iteration` installed. The suspicious pairing is `vm.env_stack` (which
`per_iteration` deliberately does *not* join) with `TryFrame.env_depth`
restore and `env_stack.reset(environment)` in the nested lane
(`jit.rs:2613`): a `for`-of head that destructures makes the per-iteration
record the only holder of the names, so a restore that truncates to the
wrong depth would turn those lookups into "not defined" — which matches the
observed error exactly.

## Remaining, by root cause

Ordered roughly by cost/benefit. Counts are test files (the harness runs a
sloppy and a strict variant of many, so the failing-run count is higher).

### 1. `flatMap` leftovers (0) — closed

The whole `Iterator.from` / wrapper cluster and the four `flatMap` close
cases now pass (`681eb11e`).

### 2. Class semantics (14)

- `super()`/`new.target` inside `eval` and arrows in a derived constructor
  (`class/derivedConstructorArrowEval*`, `class/superCallOrder`,
  `class/newTargetDefaults`).
- `class/superProp*` — ordering, delete, chain lookup, basic `new` parse.
- `class/fields-static-class-name-binding*` — the class name binding must be
  in TDZ inside a static field initializer.
- `class/superCallProperBase`, `class/stringConstructor`,
  `class/boundFunctionSubclassing`.

### 3. SpiderMonkey/shell-only (probably out of scope) (~10)

These probe `Function.prototype.caller`/`arguments` censoring or SM's
native-code `toString` shape, which an embeddable engine need not match:
`Function/10.2.1.1.6`, `function-caller-restrictions`,
`function-toString-builtin`, `function-toString-builtin-name`,
`function-bind`, `extensions/censor-strict-caller`,
`extensions/function-properties`, `extensions/function-caller-skips-eval-frames`,
`regress-584355`, `regress-586482-{1..4}`, `regress-577648-{1,2}`,
`Date/non-iso` (implementation-defined legacy date parsing).

### 4. NamedEvaluation leftovers (5)

- `Function/function-name-computed-01/02`, `function-name-property`,
  `function-name-method` — the class-field case needs V8/SM's class-body ASI
  behaviour: a field initializer ending in an arrow body is terminated at the
  line break (`a = () => {}` ⏎ `["b"] = 1` is two fields in V8; ours continues
  the member expression). The remaining cases are computed method/property
  keys with empty-description symbols.
- `Function/function-name-for` — a `for (var x = <anon fn> in obj)` head is
  NamedEvaluation (Annex B B.3.5).
- `Function/function-name-assignment` — parse error.

### 5. TypedArray (8) and Array (7) receivers

- `TypedArray/set-detached` (sloppy only — the per-iteration environment bug
  above), `iterator-next-with-detached`, `constructor-buffer-sequence`,
  `extensions/TypedArray-set-object-funky-length-detaches`,
  `Atomics/detached-buffers`, `extensions/ArrayBuffer-slice-arguments-detaching`
  — the remaining detached-buffer error types and the "Cannot read
  properties of null" paths.
- `TypedArray/set-{detached,toobject,detached-bigint}` now pass
  (`9e23497c`).
- `TypedArray/slice-species`, `TypedArray/iterator`, `TypedArray/at`,
  `Array/at`, `Array/toLocaleString`, `TypedArray/toLocaleString` — receiver
  and `this` handling.
- `Array/unscopables`, `Array/values` (`with` + `@@unscopables` lookup),
  `Array/from_constructor`, `Array/from_errors`, `Array/species`
  (observable operation order).

### 6. Annex B block-level functions + arguments (6)

`lexical-environment/block-scoped-functions-*` and `regress-602621`: sloppy
block-level function hoisting, the `var` copy out of the block, and the
`arguments`-shadowing rules (Annex B B.3.2/B.3.3).

### 7. Early errors the parser does not raise (~7)

`Function/invalid-parameter-list` (the parameter string must parse as
FormalParameters on its own, not by splicing it into a function source),
`expressions/destructuring-pattern-parenthesized`,
`statements/arrow-function-in-for-statement-head` (`for (x => 0 in 1;;)`),
`AsyncGenerators/for-await-bad-syntax` (`for await (;;);`),
`PrivateName/lexical-presence`, `misc/future-reserved-words`,
`destructuring/bug1396261`.

`syntax/keyword-unescaped-requirement` needs a lexer change: a keyword or
contextual keyword spelled with an escape (`st\u0061tic`, `o\u0066`,
`n\u0065w`) is not that keyword, so the identifier token has to carry a
"had an escape" bit. `syntax/let-as-label` and
`syntax/escaped-let-static-identifier` are fixed by `8ac2b409`.

### 8. `FinallyEnd without a pending control` (2)

`Function/return-finally`, `generators/return-finally` — a VM control-flow
bug: a `return` in `try` with `finally` (and a generator's `return`) reaches
`FinallyEnd` with no pending control.

### 9. RegExp leftovers (6)

- `RegExp/{match,replace}-local-tolength-recompilation` — `ToLength` on
  `lastIndex` must be re-read after the species/`exec` side effects.
- `RegExp/replace-trace` — observable operation order in `@@replace`.
- `RegExp/unicode-back-reference`, `unicode-ignoreCase` — canonicalization of
  lone surrogates and simple case folding (`ι`).
- `RegExp/prototype-different-global` — `SyntaxError: Environment stack
  underflow` (a VM bug, not a regexp one).

### 10. Stress/perf (3)

`TypedArray/sort_large_countingsort` (timeout),
`regress/regress-1507322-deep-weakmap` (timeout, 2^21 nested),
`regress/regress-610026` (OOM, a 4 MB 2^21-nested-braces script).

### 11. Singletons (rest)

`Error/AggregateError` (`errors` iterable order), `JSON/parse-with-source`
(`[4, null]`, the reviver's source text), `Proxy/revoke-as-side-effect`,
`DataView/get-set-index-range` (RangeError vs TypeError),
`object/extensibility-01` (defining own properties on a function),
`misc/function-definition-eval`, `statements/regress-642975`,
`strict/15.4.5.1`, `strict/15.5.5.1`, `strict/15.5.5.2`,
`extensions/arguments-property-access-in-function`,
`extensions/destructuring-for-inof-__proto__`,
`extensions/error-tostring-function`, `String/internalUsage`,
`String/unicode-braced` (string-literal `\u{…}`),
`expressions/{destructuring-array-done,optional-chain,short-circuit-compound-assignment-anon-fns}`,
`destructuring/order-super`, `generators/{iteration,runtime}`.

## Notes for the next rounds

- `Iterator.from` is the single biggest cluster: one wrapper implementation
  closes 15 files.
- The class-body ASI rule (arrow-ended field initializer) is a parser change
  shared by 4 NamedEvaluation tests and is also what makes
  `function-name-computed-01/02` pass in V8.
- Do not "fix" the shell-only cluster; `Date/non-iso` in particular is
  implementation-defined.
- The three stress tests are expected to stay: two timeouts at the 15 s
  deadline and one 4 GB OOM are by definition too slow.
