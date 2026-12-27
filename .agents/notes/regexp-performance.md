# RegExp engine performance: analysis and improvement proposal

- Date: 2026-12-26
- Status: proposal (design only, no code changed)
- Verified 2026-12-26 against the tree: the code references, the 52-test
  `cargo test -p regexp` count, the `tests/perf.rs` case names and the stale
  ADR 011 claim all check out. One reference corrected: `MAX_CACHED_REGEXPS` is
  at `agent.rs:5423` (not `:5403`).
- Evidence: the engine in `crates/regexp` as of this commit; measurements quoted
  from `.agents/notes/perf.md` and `.agents/notes/regexp-vm.md` are historical
  pointers, not re-measured numbers. Re-measure before acting on them.

## 1. Where the engine is

`crates/regexp` is two matchers behind one `Regex` facade:

1. **The AST backtracker** — `engine.rs`. `Matcher` walks `Node`
   (`lib.rs:237`) with an explicit `tasks` stack, an explicit `choices` stack
   (each choice snapshots the continuation with
   `Rc::from(self.tasks.as_slice())` at `engine.rs:498`), and a capture
   undo-log `Caps` (`engine.rs:196`). It supports the whole grammar: backrefs,
   lookahead, lookbehind, `\v` class-set strings.
2. **The Pike VM** — `vm.rs`. A flat `Inst` program (`vm.rs:47`) compiled from
   the same `Node`, plus a whole-program `ScanPlan` fast path (`vm.rs:272`) for
   one unbounded linear repeat framed by epsilon ops.

Dispatch is `Regex::vm_program` (`lib.rs:354`): `SLAG_REGEXP_VM=0/1` forces
AST/VM; unset (`Mode::Auto`) uses `auto_prefers_vm` (`vm.rs:1213`), which
selects the VM only for scan-plan shapes and mandatory nested repeats
(`min >= 2`). The VM is compiled lazily into `Regex.vm: OnceLock<Option<Arc<Program>>>`
(`lib.rs:324`).

The runtime entry points (`crates/runtime/src/builtins/regexp.rs:608`, `:850`)
drive the `lastIndex` protocol and call `search_at_checked`/`search_end_at_checked`
/`exec_at_checked`/`match_end_at_checked`. Input is always `&[u16]`.

## 2. Observations that matter for performance

Each is tied to the code that produces it.

### A. Per-call setup cost in the VM

- `search_run` (`vm.rs:1120`) calls `run` per candidate position; `run`
  constructs a fresh `Caps` (`run_insts` at `vm.rs:896`, `Caps::new`), fresh
  `SmallStack`s for `clist`/`nlist`/`closure` and a fresh `visited` array.
  `run` is called once per candidate start, so a pattern that fails at many
  positions pays the setup per position. The AST engine, by contrast, reuses
  one `Matcher` across positions (`search_loop`, `engine.rs:1271`).
- `run_insts` allocates `visited_heap` when `insts.len() > 64`
  (`vm.rs:897-905`), and its thread lists hold `Thread { pc, caps: Caps }` by
  value (`vm.rs:860`); on a `Split` every branch clones `Caps`
  (`vm.rs:1032`). With `Caps::Inline([u32; 8])` that clone is 40 bytes; with
  `Caps::Heap` it is a heap allocation per branch point.
- `Caps::set`/`get` branch over the enum on every save (`vm.rs:148`), and
  `to_match` (`vm.rs:1102`) allocates a fresh `Vec` for the result (expected,
  the public return type).

### B. The VM is only selected for a narrow shape

`auto_prefers_vm` (`vm.rs:1213`) keeps the VM on scan-plan shapes and
`min >= 2` nested repeats; everything else measured slower on the VM in the
first slices (`regexp-vm.md`: `/a+/` 1.76x slower, `[a-zA-Z_0-9]+` 1.88x,
`/(a+)/` 13.7x). So the VM's linear-time guarantee (no `BudgetExceeded`) does
not protect the common backtracking shapes — a pattern like `(a|aa)+$` still
runs on the AST engine and can hit `step_limit` (`engine.rs:447`,
`5_000_000 + 64*len`).

### C. Choice-point allocation in the AST engine

`push_choice` (`engine.rs:494`) allocates `Rc::from(self.tasks.as_slice())` per
choice. On a repeat, `greedy_simple` (`engine.rs:1022`) amortizes this by
snapshotting once and re-arming `FastShrink`; on a branching atom every
iteration pays an `Rc` allocation. The ADR (`011-regexp-vm.md`) names this as
the 4.5% `Rc::from_iter_exact<Task>` part of the control-machinery share.

### D. Per-character character handling

- `read_char_at` (`engine.rs:1540`) calls `crux_code_point_at` (`lib.rs:506`)
  per character under `/u`; in legacy mode it is one bounds-checked read.
- `class_membership` (`engine.rs:1522`) / `class_matches` (`engine.rs:1546`)
  binary-search `ranges_contain` (`engine.rs:176`) for every class member.
  For property predicates it goes through `predicate_ranges` (`engine.rs:84`),
  which takes a **global `Mutex`** (`PREDICATE_CACHE`, `engine.rs:80`) on every
  character test to look up the cached ranges, then binary-searches them.
- `canonicalize` (`engine.rs:13`) under `/iu` calls `unicode::simple_case_fold`
  (`crates/unicode/src/lib.rs:136`), which on the fallback path does
  `char::to_lowercase()` iterator work per character; under legacy `/i` it calls
  `non_unicode_canonicalize` with `char::to_uppercase()`.
- Class ranges are searched with `binary_search_by` over `(u32,u32)` pairs;
  for the very common small classes (a single range, or ASCII bitmaps) the
  binary search setup is more work than a direct test.

### E. Search prefilter granularity

`search_prefilter` (`engine.rs:1353`) produces a set of possible **first
UTF-16 units**, so `/abc/` skips positions not starting with `a` but still
attempts the matcher at every `a`. There is no multi-unit literal prefix
compilation (a memchr-style scan for `abc`), no BMH. `first_char_analysis`
(`engine.rs:1384`) folds `Char` with `fold`, unions alternatives, and gives up
(`None`) on `Any`, negated classes, and predicates in folded classes. On a
long input of `a`s searching for `abc`, every position is a candidate.

### F. Predicate enumeration and compile cost

- `predicate_ranges` (`engine.rs:84`) enumerates the full code point space
  (`scan_predicate`, `engine.rs:61`, ~1.1M `pred_effective` calls) once per
  unique predicate per process and caches it. The first compile touching a
  predicate pays a full scan under a mutex.
- `first_char_analysis` for a folded class unions `fold_class` per member up to
  4096 members (`engine.rs:1430-1444`), and `ranges_union` (`engine.rs:134`)
  re-sorts and re-merges from scratch each time, making it O(members^2 log).
- Compile path: `parse_and_validate` (`parse.rs:81`) always runs
  `scan_pattern` + full parse. `validate` exists to skip program analyses for
  regexp literals (`parse.rs:69`).
- `Regex` is cached in the runtime by (source, flags) (`agent.rs:5423`,
  `MAX_CACHED_REGEXPS = 64`).

### G. VM `Search` and AST `search` duplication

`search_run` (`vm.rs:1120`) and `search_loop` (`engine.rs:1271`) implement the
same prefilter loop (and the same `advance_string_index` logic) twice. Both
call `re.advance_string_index` (`lib.rs:492`) per skipped position, which under
`/u` calls `crux_code_point_at` again.

### H. Unnecessary capture work on the boolean lanes

The AST engine has a boolean lane (`Matcher::new_boolean`, `engine.rs:422`)
that elides the capture buffer for backref-free patterns. The VM does not:
`search_end`/`exec_end` (`vm.rs:1153`, `:1173`) still allocate and update
`Caps` for capture groups, and `run_insts` executes `Save`/`Clear`
instructions regardless. `ScanPlan` already tracks captures only when
`!self.captures.is_empty()` (`vm.rs:353`), but the general VM path does not
have this gate.

## 3. Proposed improvements

Ordered by expected value / risk. Each item names its touch points and a
correctness argument.

### P1. Reuse VM scratch state across search positions

**Problem:** A, above.

**Design:** Hoist `clist`, `nlist`, `closure`, `visited` and `generation` into a
`VmScratch` struct created once per `search_run`/`exec`, and pass `&mut
VmScratch` into `run_insts`. `Caps` for the root thread can be reset in place
instead of reallocating. The `visited` generation counter already exists
(`vm.rs:906`) and just needs to persist.

**Correctness:** purely an allocation/lifetime change; the per-position semantics
are unchanged because `run_insts` already initializes everything at entry.

**Expected effect:** removes per-position `Vec`/boxed-slice allocations on
non-matching positions; a big win on long inputs with a common prefilter
character and a failing match.

**Measurement:** `tests/perf.rs` "literal /abc/ no match", "alternation no
match", and a new case with a prefilter that matches often but the full pattern
fails at every position (e.g. `/ab/` on `"a".repeat(100_000)`).

**Landed 2026-12-26:** `VmScratch` (inline 64-entry visited buffer plus a heap
spill, persistent `generation`, and the `clist`/`nlist`/`closure` small stacks)
lives in a thread-local (`VM_SCRATCH`), so the scratch is reused across calls as
well as across candidate positions; allocation-free `new()`. `run_insts` takes
`&mut VmScratch`, clears the three lists at entry, bumps the persistent
generation (zeroing only on `u32` wrap) and writes the final level back.
`Caps` gains a lazy `Zero(n)` arm so a slot buffer that never sees a `Save`
allocates nothing (`set` materializes `Inline`/`Heap`, `clear` is a no-op, `get`
is `None`, `Clone` is free). `exec_run` (`exec`/`exec_end`) and `search_run`
(`search`/`search_end`) dispatch `program.scan` directly without touching the
TLS and only borrow the scratch for the general-VM path; `search_loop` is the
single prefilter/`advance_string_index` loop the four entry points share, with
the scan-path check hoisted out of the loop. Tests:
`lazy_zero_caps_matches_materialized_semantics`,
`scratch_reuse_over_failing_positions_agrees_with_the_ast`,
`the_scratch_stress_pattern_is_vm_selected_and_over_the_inline_window`; harness
row `allocs: P1 >64-inst VM no match` 501 -> 0 allocs/call. Scratch A/B (P3
`59f747a2` vs this, 5-sample min, interleaved, forced VM): `caps9_1000`
16.1k -> 12.5k ns/iter (-23%), `wide_1000` 108.6k -> 86.2k (-21%),
`ab_on_a_100k` 7.54M -> 7.36M (-2.4%); auto mode flat within layout noise (the
rows there are scan-plan or AST).

### P2. Replace the per-character predicate mutex with a resolved class at compile time

**Problem:** D, above. `predicate_ranges` locks a global `Mutex` per character
and binary-searches a cloned `Arc`.

**Design:** resolve predicates to ranges (or a small enum of fast predicates)
**at compile time** and store them directly in the `CharClass`. Add a `FastClass`
representation to `CharClass`/`Inst::Class`:
- `Ascii(digits/word/space + negation)` — a lookup table of 128 bits;
- `Ranges(Arc<[(u32,u32)]>)` — explicit sorted ranges (what `predicate_ranges`
  produces today, but resolved once at compile rather than looked up in a global
  map per character);
- `Span(u32,u32)` — a single range (the common `[a-z]`, `\d`, `\w` shape);
- `Predicate` fallback for anything not resolved.

The `PREDICATE_CACHE` then moves behind the compile-time `resolve` call only;
match time never locks.

**Correctness:** identical membership decision, just hoisted; the existing
`class_membership` vs `class_matches` split and the `fold`/`negated`
combination must be preserved (one shared function, as the comment at
`engine.rs:1518` requires).

**Expected effect:** large on `/\p{...}+/`, `\w+`, `[a-z]+` over long inputs
and in the VM, where the per-character mutex + binary search is on the hottest
loop.

**Measurement:** `/\p{L}+/u` on 20k, `[a-zA-Z_0-9]+` on 50k, `/\w+/` on 1M;
count lock acquisitions via a debug counter to prove zero at match time.

**Landed 2026-12-26:** `compile_pattern` runs `resolve_class_predicates` on the
parsed `Node` after `coalesce_repeats` and before `search_prefilter`; a class
whose predicate is not `Digits`/`Word`/`Space` becomes explicit `class.ranges`
with `predicate = None` (exact: both match-time arms test `ranges_contain` on
`predicate_ranges(pred)`, and `negated`/`fold`/`strings` stay). `validate_pattern`
stays parse-only. The test-only `predicate_ranges_lookups` counter proves zero
lookups at match time in both engines (`property_predicates_never_hit_the_cache_at_match_time`).
Harness (auto mode): `unicode /\p{L}+/u on 20k` 729,900 -> 245,000 ns/iter
(-66%); `class repeat /[a-zA-Z_0-9]+/ 50k` flat; new `word repeat /\w+/ on 1M`
row 4.46 ms/iter.

### P3. ASCII fast paths for character reads and case folding

**Problem:** D, above.

**Design:**
- Precompute an ASCII folding table (`[u16; 128]`) for both modes and use it
  whenever `c < 128` before calling into `unicode::simple_case_fold` /
  `non_unicode_canonicalize`. In the common case the whole pattern and input
  are ASCII and the table is a single indexed load.
- Under `/u`, avoid `crux_code_point_at` per character when the next unit is
  not a lead surrogate: a single `input[pos] < 0xD800 || input[pos] > 0xDBFF`
  check before falling back to the surrogate path.
- Add a `literal_ascii` flag on `Regex` (set at compile time when the pattern
  has no fold, no `u`, and all ASCII, or in `u` mode all ASCII literals): the
  matcher can then compare `u16` directly without `u32` widening.

**Correctness:** the tables are generated from the same `unicode` functions
(`build.rs` already generates fold tables; extend it), and an ASCII table
agrees with them for `< 128` by construction (add a test that asserts table ==
function for all 128 entries, mirroring
`generated_fold_tables_match_a_runtime_scan`, `engine.rs:1719`).

**Expected effect:** removes function-call and iterator overhead from the
per-character hot path for ASCII inputs, which is the dominant benchmark and
JavaScript corpus shape.

**Measurement:** `tests/perf.rs` `/a+/`, `[a-z]+`, `/abcdefghij/i`, `/\p{L}+/u`;
plus a microbenchmark that measures ns/char.

**Landed 2026-12-26:** `build.rs` emits `ASCII_FOLD_UNICODE` / `ASCII_FOLD_LEGACY`
`[u32; 128]` tables from the same `unicode` functions; `canonicalize` is
`#[inline]` with a `cp < 0x80` table lookup before the unicode fallback;
`crux_code_point_at` is `#[inline]` with the non-surrogate case first
(`!(0xD800..=0xDFFF)` returns `(hi as u32, false, 1)`). `read_char`,
`read_char_at` and `advance_string_index` are left non-inline: marking them
`#[inline]` regressed the non-fold rows in measurement. `literal_ascii` deferred:
legacy reads already widen a single unit and the surrogate fast path covers `/u`
without a per-`Regex` flag. Tests: `ascii_fold_tables_match_the_unicode_functions`,
`code_point_at_handles_surrogates_and_non_surrogates`. Scratch A/B (P2 vs this,
5-sample min, interleaved): `/a+/i` on 200k 1,516k -> 478k ns/iter (-68%);
`/a+/` on 200k 510k -> 473k (layout); `[a-zA-Z_0-9]+` 50k +3.5%, `/\w+/` 1M +6%,
`/\p{L}+/u` +2-3% (layout-scale); `/abcdefghij/i` at end of 100k flat
(prefilter-dominated).

### P4. Multi-unit literal prefix search (memmem/BMH-style prefilter)

**Problem:** E, above.

**Design:** add a `fast_prefix: Option<Vec<u16>>` computed at compile time when
the pattern begins with a mandatory literal sequence (sequence of `Char` nodes,
non-folded, or folded with ASCII-only fold expanded into a small set). In
`search_run`/`search_loop`, when a prefix of length >= 2 is available, scan with
a simple two-way or Boyer-Moore-Horspool loop over the input units instead of
testing one unit at a time. Because the input is `&[u16]`, a simple
`memchr`-like loop on the last character of the prefix, then verify, is
portable and fast.

**Correctness:** the prefix set is a subset of the current first-character set,
so any position skipped by the multi-unit scan would also be skipped by the
one-character filter; the matcher still verifies the whole pattern. Under `/u` a
multi-unit prefix must not start at the low half of a surrogate pair; the scan
advances with `advance_string_index` (or the prefix is only enabled when it is
all BMP/non-surrogate).

**Expected effect:** turns `/abc/` on `aaaa...` from O(n) matcher attempts into
O(n) unit compares with no matcher entries.

**Measurement:** new `tests/perf.rs` cases: `/abc/` on 100k `a`s (fails at
every position), `/abc/` on random text, `/ab+c/`.

**Landed 2026-12-26:** `Regex` gains `prefix: Option<Vec<u16>>` computed by
`engine::search_prefix` (called from `compile_pattern` beside `search_prefilter`).
`literal_walk` extracts a mandatory leading run of ASCII non-folded literal
tokens (>= 2 units, capped at 16): `Sequence` in order, `Capture` and zero-width
assertions transparent, `Repeat { min >= 1 }` contributes `min` copies of a
pure-literal body (or one copy of a non-pure body's leading run) and only an
exact `min == max` repeat lets the run continue. Both search loops (the AST one
in `engine.rs` and the shared VM one in `vm.rs`) jump with `find_prefix` (first
unit scan + tail compare) between occurrences of the prefix whenever it fits in
the remaining input, and stop early when no occurrence remains; the one-unit
`prefilter` path is kept in a separate `#[inline]` `search_loop_prefilter` so
prefix-less patterns pay no extra branch. The prefix is ASCII, so under `/u` an
occurrence can never start inside a surrogate pair. Tests:
`search_prefix_extracts_mandatory_ascii_literals`, `find_prefix_scans_from_offset`,
`prefix_search_agrees_with_ast_and_vm_around_surrogates`; harness rows
`literal /abc/ on 100k a (fail)`, `literal /abc/ on 100k random-ish (late hit)`,
`literal /ab+c/ on 100k a (fail)`. Scratch A/B (P5 vs this, 5-sample min,
interleaved, auto): `/abc/` on 100k `a`s 5.48M -> 59.9k ns/iter (-98.9%),
`/ab+c/` on 100k `a`s 13.8M -> 59.6k (-99.6%), `/abc/` no match 100k
98.7k -> 29.7k (-70%), `caps9_1000` 10.4k -> 399 (-96%, its literal prefix is
the whole pattern); `alt_nomatch_100k`, `wide_1000`, `capture_10k` flat
(+-2%, layout).

### P5. Boolean lane for the general VM

**Problem:** H, above.

**Design:** add a `need_captures: bool` to `run_insts`; when false, skip `Save`
and `Clear` (treat them as no-ops, or compile a capture-free program variant),
and make `Caps` a zero-size unit. `search_end`/`exec_end` pass false when the
pattern has no backreferences (which is always true for a VM-compiled program,
since backrefs are declined at `vm.rs:702`). Then the VM can return only the
accepted end and the priority logic does not need to clone capture slots on
`Split`.

**Correctness:** the VM never compiles backreferences (`vm.rs:702`), and the
result of the boolean lanes only exposes the match end, so capture values are
never observed. The differential tests (`vm.rs:1417`) compare every entry point
against the AST engine.

**Expected effect:** removes `Caps` cloning from the per-thread hot path for all
`test`/`search_end`/`match_end_at` calls, which is the `RegExp.prototype.test`
row.

**Measurement:** `opcost/regexp_test` row; `tests/perf.rs` alloc counts (already
asserted 0 for boolean lanes on scan plan — extend to the general VM).

**Landed 2026-12-26:** `need_captures: bool` threaded through `exec_run`,
`run_insts`, `search_run` and `add_thread`. On the boolean lane the initial
buffer is `Caps::Empty` (never materialized), `Save`/`Clear` push `(pc + 1, caps)`
without touching the slots, and `Split`/`Match`/consuming propagation use
`Caps::clone_lane` (copies on the capturing lane, `Empty` elsewhere); visited
marks and priority order are unchanged. `exec_end`/`search_end` pass false,
`exec`/`search` pass true. The scan-plan path receives `n_captures = 0` on the
boolean lane (its `Save` always succeeds and the end does not depend on slot
values). Test `boolean_lane_agrees_with_the_ast_for_large_capture_sets`;
harness rows `allocs: P5 9-capture search_end_at` / `match_end_at` 0 allocs/call
and `9-capture boolean 1k` 61.2 us for 20 iters. Scratch A/B (P1 vs this,
5-sample min, interleaved, forced VM): `caps9_end_1000` 13.5k -> 9.15k ns/iter
(-32%), `caps9_end_1000_hit` 2.03k -> 1.61k (-21%), `caps9_match_end_hit`
1.17k -> 0.78k (-33%); capturing `caps9_1000` flat.

### P6. Broaden VM selection using a measured dispatch table

**Problem:** B, above.

**Design:** once P1-P5 land, re-measure the shape split and replace the
`auto_prefers_vm` heuristic with a table keyed on pattern features (program
length, has-captures, has-splits, scan-plan) derived from the crate harness.
Where the VM is within noise on simple shapes and strictly linear-time, prefer
the VM so `BudgetExceeded` is reserved for genuinely declined shapes
(backrefs/lookarounds).

**Correctness:** unchanged; the differential tests guard every shape.

**Expected effect:** protects common backtracking shapes from `BudgetExceeded`
and from exponential blowup.

**Measurement:** full `tests/perf.rs` in both seam modes; Octane `regexp` row
(reference: 45.8 score / 36.25 s wall on 2026-12-18).

**Landed 2026-12-26:** re-measured the shape split after P1-P5 (3 interleaved
AST/VM process pairs, min of 5 samples per process, ns/iter). The VM is still
slower on most simple shapes, so those stay AST: literals 1.53-1.82x
(`abc` short), folded literals 1.66x, boundaries 1.40x, `.*foo` 1.49x,
bounded repeats 1.62x short, optional repeats 1.32-1.70x, sequential repeats
(`a*a*a*a*b` 1.00-1.35x, `[a-z]+[0-9]+` 11.3x at 50k, `(\d*)(\D*)` 13.0x),
nested min-1 repeats 1.12-1.20x, and the mixed URL shape flips 0.64x (many
short words) to 11.8x (long word). The new rule is **alternation under an
iterating repeat** (`max` unbounded or `>= 2`): `(a|aa)+$` 154.6 ms -> 61.6 us
(0.0004x), `(a|b)+` 0.71x short / 0.44x at 50k, `(?:(a)|b)*c` 0.63-0.76x;
`?` repeats and alternation outside a repeat stay AST (`(foo|bar)baz` 1.42x
slower on VM, bare `a|b` parity). `auto_prefers_vm` = scan plan OR nested
repeat under `min >= 2` OR alternation under an iterating repeat;
`has_alternation_under_repeat`/`contains_alternate` walk the parsed `Node`.
`compile_program` returning `None` still falls back to AST for backrefs,
lookarounds and `\q{...}` classes. Tests: `default_heuristic_picks_engine_by_shape`
expanded, `alternation_under_repeat_selects_the_general_vm`,
`declined_constructs_stay_on_the_ast_engine`; harness row `allocs: P6
/(a|b)+/ boolean` 0.00 on VM/auto and 208.00 on forced AST. No existing harness
timing row changed selection.

### P7. Reduce AST choice allocations

**Problem:** C, above.

**Design (lower priority):** replace `Rc<[Task]>` snapshots with a persistent
linked continuation or a shared task arena whose nodes are immutable; or,
simpler, pool `Rc<[Task]>` allocations with a small bump arena per `Matcher`
(freed on `match_at` failure/retry). Because the ADR notes a cursor cannot
replace the copy (the forward path consumes entries), the arena approach keeps
the copy semantics but removes the allocator round-trip.

**Correctness:** identical task values; only allocation strategy changes.

**Expected effect:** reduces the `Rc::from_iter_exact` share on
backtracking-heavy shapes.

**Measurement:** `tests/perf.rs` pathological `a*a*a*a*b`, `(a+)+b` with memo,
and the AST-forced runs.

**Landed 2026-12-26:** `Choice.cont` is a slot id into a per-`Matcher`
continuation-slot pool (`cont_inline: [Vec<Task>; 4]`, `cont_arena`, `cont_free`)
instead of an `Rc<[Task]>` allocated per choice; `push_choice_at` copies the
forward stack into a free slot (reusing its capacity). `backtrack` copies the
slot out before freeing it; `truncate_choices`/`clear_choices` release the
slots of dropped choices (lookaround `AssertDone` and `match_at` reset).
`Task::FastShrink` drops its `cont` field: a backtrack whose resume is
`FastShrink` hands the choice's slot over in `pending_cont_slot` (released on
the `level <= min` early return and on attempt reset), and the shrink re-arm
reuses that slot without a copy. Tests: `choice_continuation_slots_are_pooled_and_released`
(with a test-only slot invariant, shrink-chain reuse counter, and a
step-limit sweep covering the pending-slot release) plus harness rows
`allocs: P7 /(a+)+b/ fail n=30` 711 -> 166 allocs/call and
`allocs: P7 lookahead-under-repeat` 26,409 -> 101. Scratch A/B (P6/HEAD vs this,
5-sample min, interleaved, forced AST): lookahead-under-repeat fail ab20
3.81 ms -> 1.83 ms (-52%), `(a+)+b` n=50 326 us -> 271 us (-17%), `(?:(a)|b)*c`
fail n=40 248 us -> 172 us (-31%), `(a|b)+c` 242 us -> 157 us (-35%), `.*foo`
1k fail 25.2 ms -> 23.6 ms (-6%), `a*a*a*a*b` n=20 16.5 us -> 15.5 us (-6%);
`cap1_10k_exec` measured bimodal on this host (base 39-76 us, new steady 38-40 us).

### P8. Compile-time class resolution and cheaper fold/prefilter

**Problem:** F, above.

**Design:**
- Store resolved predicate ranges in `CharClass` at compile time (same as P2),
  so `first_char_analysis` and matching share one resolved form.
- Replace the repeated `ranges_union` re-sort in `first_char_analysis` with a
  single accumulate-then-merge (push all ranges, sort once at the end).
- Add a fast reject in `scan_predicate` for known ASCII-only predicates and a
  precomputed range table for `GeneralCategory` / `Script` / `Binary` built
  from `crates/unicode` tables at compile time if a full scan per predicate
  shows up in compile benchmarks.

**Correctness:** `first_char_analysis` must remain a sound over-approximation
(`engine.rs:1379`); the final union is the same set.

**Expected effect:** faster compile for pattern-heavy programs; removes mutex
contention at compile time.

**Measurement:** `tests/perf.rs` "compile date regex 10k"; add a
`\p{Script=Greek}` compile test.

**Landed 2026-12-26:** `unicode::property_ranges(name)` exposes the derived
range tables (binary properties, `"General_Category_-_<Long_Name>"`,
`"Script_-_<Name>"`, `"Script_Extensions_-_<Name>"`). `scan_predicate`
looks the predicate up (`predicate_table_ranges`: the 38 Table-65
abbreviations map to their long names; Script/ScriptExtensions names match the
table keys exactly) and returns the table ranges (or `fold_ranges(S)` for
`fold`, `S ∪ canon(S)`), falling back to `scan_predicate_slow` for the
primitive `Digits`/`Word`/`Space` predicates and any unknown name. An
exhaustive release check over all 441 table-backed predicates and
`0..=0x10FFFF` (plus fold-mode checks in both unicode modes) found 0
mismatches against the slow enumeration, so no per-predicate exclusions are
needed. `ranges_union` is replaced by `merge_ranges(Vec)` (one sort+merge);
`first_char_analysis`/`first_char_analysis_seq` accumulate into one `Vec` via
`first_char_analysis_into` and merge once at the end (folded-class 4096-member
cap, `None` propagation and soundness unchanged). Tests:
`predicate_table_ranges_match_slow_scan`, `folded_predicate_tables_match_the_slow_scan`,
`first_char_analysis_matches_the_reference_sets`; harness rows `compile script
greek cold` 19,300 ns (was 17.4 ms), `compile script greek warm 10k` 1,056 ns,
`compile folded class 10k` 3,782 ns, `compile date regex 10k` 2,583 ns.
Scratch A/B (P6 vs this, 5-sample min, interleaved): cold `\p{Script=Greek}`
compile 17.40 ms -> 63.4 us (-99.6%), `[a-zA-Z0-9_]` `/i` compile 8.83 us ->
3.77 us (-57%), date-regex compile 2.82 us -> 2.54 us (-10%).

**Landed 2026-12-26 (follow-up, from an Octane `regexp` profile):** the
profile of the release binary on the Octane `regexp` row (36 s wall) put
`predicate_matches` at 18.3% and `scan_predicate` at 12.4% self. Cause:
`parse::predicate_class`/`escape_class` call `scan_predicate` directly on
every compile, and `Digits`/`Word`/`Space` had no table so every `[\w\W]`
under `/i` enumerated 1.1M code points (36 ms per compile); match-time
`class_membership`/`class_matches` called an out-of-line `predicate_matches`
per character. `predicate_base_ranges` gives exact base ranges for
`Digits`/`Word`/`Space`; `scan_predicate` returns them (`fold_ranges(base)`
for fold, and for `Word` + `/iu` the union of `fold_class(cp, true)` over the
63 base code points — the true preimage, including U+212A/U+017F);
`fold_ranges` short-circuits a full-space input (`[\w\W]/i`);
`predicate_matches_primitive` is `#[inline]` and used by both class
membership functions, `unicode::{is_ascii_word_char,is_white_space,is_line_terminator}`
are `#[inline]`. Exhaustive equivalence test
`primitive_predicate_ranges_match_the_slow_scan` (12 full-space modes, 0
mismatches) and `word_fold_unicode_includes_the_fold_preimage`. Scratch A/B:
compile `[\w\W]+` `/i` 36.1 ms -> 2.43 us per compile, `\w` boolean match on
20k 84.6 us -> 66.1 us (-22%). **End-to-end Octane `regexp` row on the VM
(interleaved, 2 rounds): score 45.7/45.8 before the whole regexp plan
(`slag-perop2`) and 44.8/44.9 after P1-P9 (`slag-re-p9`) -> 67.0/67.2 with
this fix; wall 36.5 s -> 24.6 s.** The next profile hot spots are
`SmallStack<Task, 8>::push` (17.3%), GC trace (5.1%), `Agent::regexp_state`
(4.7%), `JsString::from_utf8` (4.6%), malloc (4.2%).

**Landed 2026-12-26 (follow-up, AST task-stack cost):** `Task` was 72 bytes,
`Choice` 96 and `SmallStack<Task, 8>` 608 bytes, and
`SmallStack::push`/`pop`/`as_slice` were out of line across CGUs. Changes:
`#[inline]` on the `SmallStack` small methods with `push` split into an inline
fast path and an `#[inline(never)] push_slow` spill helper; `Task`'s repeat
variants (`GreedyRepeat`, `LazyRepeat`, `RepeatIterDone`, `LazyIterate`) now
carry `repeat: &'a Node` (the compiled `Node::Repeat`) and read
inner/owned/min/max/greedy through `repeat_fields`; `FastShrink` carries
`Rc<FastShrinkState>` (atom, consumed `Vec`, entry_pos, owned, min, base_mark)
plus the changing `level`, created once per `greedy_simple` invocation (same
single allocation the old `consumed: Rc<[usize]>` made). Sizes: `Task` 72 ->
32, `Choice` 96 -> 56, `SmallStack<Task, 8>` 608 -> 288, pinned by
`task_and_choice_layout_is_pinned`. Tests `fast_shrink_state_is_shared_across_rearms`
and the P7 alloc rows unchanged (166 / 101). Scratch A/B (forced AST, 5 rounds,
min): `real_url_2k` 114.1 us -> 72.2 us (-37%), `path_a4star_b_20`
15.5 us -> 9.7 us (-37%), `nested_plus_30` 106 us -> 62 us (-41%),
`nested_alt_40_fail` 173 us -> 92 us (-47%), `caps_two_short_cap` -24%,
`alt_rep_short_cap` -27%, `look_head_repeat_fail_ab20` 1.82 ms -> 1.04 ms
(-43%), `anchor_50k` -25%, `lit_abc_short_cap` -33%. **Octane `regexp` row on
the VM (interleaved, 2 rounds): score 68.2/68.8 -> 70.6/70.6, wall 24.0 s ->
23.4 s.**

**Landed 2026-12-26 (follow-up, runtime regexp builtins):** the next profile
put `Agent::regexp_state` at 4.9% (full `RegExpState` clone incl. the heap
`flags_text` String, once per exec and once per flag getter) plus
`JsString::from_utf8` 4.2%, `crux::string::lookup` 1.5%, and generic property
lookups. Changes in `crates/runtime/src/builtins/regexp.rs` and `agent.rs`:
`Agent::regexp_flags` / `regexp_source` (Copy / source-only accessors),
`get_flag` instance fast path before the `%RegExp.prototype%` check,
`regexp_builtin_exec` uses `regexp_match_parts` (`Rc<Regex>` + `Flags`) instead
of the state clone, `read_last_index` uses `get_property_key` directly (no
`lookup` + re-intern round trip), cached interned keys (`flags`, `exec`,
`length`, `exec`/`source`/`constructor`/`prototype`, and the 8-entry
spec-order flag table), key-based property reads/writes and
`create_data_property_key`/`create_data_property_index` for capture indices,
`regexp_exec` calls `regexp_builtin_exec` directly when `Get(R, "exec")` is
exactly the realm's `%RegExp.prototype.exec%` intrinsic. All spec-ordered
observable Gets remain. JS microbench (`/tmp/rxbench.js`, 200k iters, min of
4): exec -17%, replace -26%, global exec -20%, split -21%, flags -47%, named
groups -11%. **Octane `regexp` row on the VM (interleaved, 2 rounds): score
69.2/69.8 -> 92.5/93.5, wall 23.6 s -> 18.6 s.** Next slices: lazy Annex B
legacy statics (still 14 `Handle::new` + trace per successful match), match
result array construction.

**Landed 2026-12-26 (follow-up, lazy Annex B legacy statics):**
`update_legacy_statics` boxed ~14 `JsString` handles + a `RootScope` +
`write_barrier_box` on every successful exec (`Gc<JsString>::new` 3.8%, GC
trace 5.4%, malloc 3.3%). `RegExpLegacy` (`realm.rs`) now stores only
`input: Option<Value>`, `source: Option<Value>` (the last match's input
string, traced), `spans: LegacySpans` (whole span, `$1`..`$9`, `last_paren`)
and `capturing_groups`; the update allocates nothing. `legacy_static_getter`
materializes only the requested slot (substring of `source` from the span) on
read; `input` stays the setter's slot and the derived slots keep indexing the
old source after `RegExp.input = x`. `regexp_builtin_exec` builds
`Value::String(Handle::new(string.clone()))` once and shares it between the
legacy `input`/`source` and the result array's `input` property (one boxed
input per successful exec instead of three). Tests:
`legacy_regexp_statics_materialize_from_the_last_match`,
`legacy_regexp_statics_ignore_failed_matches_and_input_writes`,
`legacy_regexp_statics_track_successive_matches`. JS microbench (R1 vs this,
min of 4): exec -12%, replace -16%, global exec -25%, split -35%, named -28%,
split_cap -31%, legacy-row -19%. **Octane `regexp` row on the VM (interleaved,
2 rounds): score 91.7/92.2 -> 118/118, wall 18.9 s -> 14.9 s.**

**Landed 2026-12-26 (follow-up, dense match-result arrays):** `regexp_match_array`,
the `d`-flag `indices` array and `pair_array` now create an empty array and
append each element with `JsObject::dense_append_fresh` (fresh-dense check,
write barrier + push + authoritative length; no allocation, so the array roots
the element), falling back to `create_data_property_index` if the shape ever
degrades, then `publish_dense_length()` once (length mirror + generation).
String keys (`index`, `input`, `groups`, `indices`) are defined after the fill;
own-property order is unchanged (integer indices ascending, then string keys
in insertion order). Test `exec_result_array_shape_attributes_and_order`;
`/tmp/rxshape.js` output identical to the baseline binary (also under
`--gc-stress`/`--nursery-stress`). Host microbench is flat within noise; Octane
`regexp` row on the VM (interleaved, 3 rounds): wall 15.04/15.46/14.99 ->
14.95/14.98/14.77, score 118/114/117 -> 119/118/120.

**Landed 2026-12-26 (follow-up, spans fast path for the protocol loops):**
`@@replace`, global `@@match` and `@@split` called `regexp_exec` per match, which
on the intrinsic-exec path built the complete match result array (array, boxed
capture strings, `index`/`input`/`groups` properties) and then read it back
through generic `get_property_key` + `to_string`. The match core is split into
`regexp_match_spans` (brand check, `read_last_index`, user_code re-fetch,
`regexp_builtin_match`); `regexp_builtin_exec` builds the array as before, and
`regexp_builtin_exec_spans` returns `ExecSpans { spans, compiled }` while still
updating the Annex B legacy statics with one input handle. `regexp_exec_outcome`
always performs `Get(R, "exec")`, returns `Spans` when it resolves to the
realm's `%RegExp.prototype.exec%` (or when `exec` is not callable, the spec
fallback) and `Custom(Option<Value>)` for a user-supplied `exec` (still called
and validated identically). The three protocol loops derive matched strings,
position, captures and named groups (shared `named_groups_object`) from the
spans on the intrinsic path and keep the generic Get reads for `Custom` results;
the `d`-flag indices array is not built. Tests:
`protocol_spans_path_handles_named_groups_and_unmatched_captures`,
`protocol_custom_exec_stays_on_the_generic_path`,
`protocol_matches_update_legacy_statics`, `non_global_match_returns_the_result_array`.
JS microbench (R3 vs this, min of 4): replace -29%, split -48%,
named_replace -44%, named_split -55%, legacy-row -14%; unaffected rows within
noise. **Octane `regexp` row on the VM (interleaved, 2 rounds): score
113/116 -> 126/126, wall 15.2-15.9 s -> 14.05 s.**

**Landed 2026-12-26 (follow-up, IdMap hashing):** the next profile put
`regexp_match_parts` (inlined `IdMap<RegExpState>` lookup) at 7.35% self.
`IdentityHasher` returned the raw sequential u64 id, so hashbrown's top-7-bit
SIMD fingerprint was always 0 and every occupied slot in a probe group was
key-compared across the ~100-byte `RegExpState` stride. `IdentityHasher` now
applies splitmix64's finalizer (shared `mix64`/`fold_bytes` with `MixHasher`).
Test `identity_hasher_spreads_sequential_ids`. **Octane `regexp` row on the VM
(interleaved, 2 rounds): score 126/126 -> 134/134, wall 13.93/13.94 s ->
13.49 s.** Discovered along the way: `regexp_data` never removes entries of
dead RegExp objects (every `split` creates a splitter RegExp), so the table
grows without bound and lookups walk large maps; reaping dead entries like
`generators`/`array_iter_data` do is the next slice.

**Landed 2026-12-27 (follow-up, dead RegExp state reaping):** `RegExpState` gains
`object_addr: usize` (recorded in `regexp_initialize` and the snapshot builder
via `object.as_any().addr()`, `0` = never pruned). `AgentRoots::reap_dead_regexps`
retains entries whose address is absent from the collection's swept-address
list and is wired into the sweep block under `has_regexps` (which also triggers
the `swept_addrs` sort), mirroring `reap_dead_generators`. Tests
`dead_regexps_are_reaped_while_a_live_one_keeps_its_state` (incl. `split`'s
per-call splitter states and `compile`'s in-place state) and
`a_regexp_held_by_a_root_scope_is_not_reaped`. Reported JS microbench rows
(200k iters, min of 4): new_regexp -52%, named_replace -51%, legacy -49%,
named_split -46%, named -34%, split_cap -28%, split -13%, flags -11%; memory
~12x lower on a loop building 200k unique RegExps. **Octane `regexp` row on the
VM (interleaved, 3 rounds): score 129/131/131 -> 144/144/150 (median 131 ->
144, +9.9%), wall median 13.89 s -> 12.20 s (-12.2%).** Caveat inherited from
iterator/generator reaping: an incremental collection returns only the slices
swept in that call, so a state whose object was swept in an earlier slice is
dropped on the next full collection.

**Landed 2026-12-27 (follow-up, AST sequence runner without per-element tasks):**
instruction-level annotation of the `match_at` profile (`perf annotate`, no
DWARF) put ~66% of `match_at` self samples on the 32-byte `Task` push into the
inline task stack, with the `Task::SeqElem` handler alone at ~42%: every
sequence element pushed `SeqElem(nodes, i+1)` and `Node(&nodes[i])` and popped
again. `Task::SeqElem` now loops over the sequence: inline nodes (`Empty`,
`Char`, `Any`, `Start`, `End`, boundaries, `Class` without string members) run
directly via `step_node` with one counted step each and no task pushes, and a
structural node pushes the remaining `SeqElem` then calls `step_node`
immediately instead of pushing `Task::Node`; `run` returns `None` right away
when a dispatch result is `exhausted`, so a budget stop never backtracks.
Tests `sequence_runner_matches_literals_mixed_nodes_and_lookbehind`,
`sequence_runner_runs_inline_nodes_without_tasks_and_stops_on_budget`. **Octane
`regexp` row on the VM (interleaved, 3 rounds): score 129/148/147 -> 166/167/174
(median 147 -> 167, +13.6%); wall median 12.03 s -> 10.78 s (-10.4%).**

**Landed 2026-12-27 (follow-up, no Task::Node and inline capture bodies):** the
rt7 profile (`perf annotate` of `step_node`, 11.36% self) showed ~8.2% of the
whole profile in the `Node::Capture` arm pushing `Task::CaptureClose` (5.08%)
and `Task::Node(inner)` (3.16%), and ~3.94% in `match_at`'s per-attempt root
`Task::Node` push. Removed `Task::Node`; `GreedyRepeat` non-simple,
`LazyRepeat`, `LazyIterate`, `assert_start` and `Capture` now call `step_node`
directly, and `match_at` runs the root program directly (counted step, budget
check, then `backtrack`/`run` on failure). `is_inline_node` recurses through
`Capture` and all-inline `Sequence`; a capture with an inline body matches it
and commits the normalized span once (no pre-set, no `CaptureClose`, sound
because inline nodes read no captures and push no tasks/choices), `Sequence`
runs `run_inline_sequence` when every element is inline, and `step_inline_node`
counts each element's budget step. Tests `inline_capture_bodies_run_without_tasks`,
`structural_capture_bodies_backtrack_and_preserve_spans`. **Octane `regexp` row
on the VM (interleaved, 3 rounds): score 172/169/167 -> 183/182/173 (median 169
-> 182, +7.7%); wall median 10.39 s -> 10.13 s (-2.5%), min 10.29 s -> 9.66 s.**

**Landed 2026-12-27 (follow-up, inline `is_inline_node` leaf check):** the rt8
profile put `is_inline_node` at 3.18% self: recursive, so never inlined, with a
call per sequence element even for leaf nodes. `is_inline_node` is now a shallow
`#[inline]` predicate (leaf variants and `Class`), delegating `Capture`/`Sequence`
to an out-of-line `is_inline_compound`. Behavior-neutral; **Octane `regexp` row on
the VM (interleaved, 3 rounds): rt8 174/188/189 vs rt9 178/178/188, wall medians
10.43 s vs 10.42 s — no measurable row change (noise); kept for the removed
per-element call.**

**Landed 2026-12-27 (follow-up, pooled FastShrinkState / Copy Task):** the rt8
profile put `Matcher::backtrack` at 8.88% self, ~3.15% in the continuation task
restore loop, because `Task` was non-`Copy` (its `FastShrink` variant held an
`Rc<FastShrinkState>`): `SmallStack::extend_from_slice` cloned tasks with a
per-task tag dispatch, and `greedy_simple` allocated an `Rc` plus a fresh
`consumed` `Vec` per invocation. `FastShrinkState` is now pooled on the
`Matcher` (`fast_shrink: Vec<FastShrinkState>`, `fast_shrink_free`), the
`FastShrink` task carries a `u32` slot id (released on chain exhaustion, on
the no-chain exits of `greedy_simple`, on dropped choices in `truncate_choices`;
kept live across backtrack and re-arm; the per-attempt reset rebuilds the free
list while keeping the `consumed` capacities), and `Task`/`Choice` are `Copy`.
`SmallStack::extend_from_slice` now takes `T: Copy` with a direct inline copy
path and bulk slow path; `truncate`/`clear`/drop consult `needs_drop::<T>()` so
the VM's non-`Copy` instantiations are unchanged. Tests `assert_fast_shrink_consistent`,
`fast_shrink_slots_are_reused_across_matches`, `truncating_choices_releases_fast_shrink_slots`,
`copy_extend_and_truncate_keep_the_spill_consistent`, updated
`fast_shrink_state_is_shared_across_rearms`; the harness `allocs: P7 /(a+)+b/`
row drops 166 -> 26 per call (lookahead-under-repeat unchanged at 101).
**Octane `regexp` row on the VM (interleaved, 3 rounds): score 186/183/182 ->
192/196/192 (median 183 -> 192, +4.9%); wall median 10.78 s -> 10.20 s (-5.4%),
min 10.13 -> 10.12 s; candidate wins all three pairs on score.**

**Landed 2026-12-27 (follow-up, unified sequence runner, skip trailing
continuations):** `step_node(Node::Sequence)` pushed `SeqElem(nodes, 0)` only
for `run` to pop it next iteration, and the `SeqElem` loop pushed
`SeqElem(nodes, index + 1)` even when `index + 1 == len` (a no-op task popped
once per entry; with parser-wrapped capture bodies/single-element sequences
that was two wasted pushes). Factored the loop into `run_sequence_from(nodes,
index)`: `dispatch(SeqElem)` delegates to it, `step_node(Sequence)` calls it at
0 (all-inline prescan and `run_inline_sequence` removed), and a structural
element pushes the continuation only when `index + 1 < nodes.len()`. Test
`sequence_runner_skips_trailing_continuation_tasks`. **Octane `regexp` row on
the VM (interleaved, 3 rounds): score 188/187/183 -> 197/198/198 (median 187 ->
198, +5.9%); wall median 10.49 s -> 10.39 s.**

**Landed 2026-12-27 (follow-up, Choice.resume in the continuation snapshot):**
the rt11 profile put `Matcher::backtrack` at 7.33% self, ~6.7% global in
rebuilding/copying `choice.resume: Option<Task>` and pushing it onto the task
stack, plus `push_choice_at` at 2.81% (mostly the 56-byte `Choice` store).
Every choice's resume is fixed at push time, so `snapshot_cont(resume)` now
appends the resume on top of the copied forward path and `Choice` shrinks to
`{ pos, mark, cont }` (24 bytes, no lifetime). `backtrack` restores the whole
slot buffer (continuation + resume) and, when the restored top task is
`FastShrink`, keeps the slot pending; the `FastShrink` re-arm patches the slot
buffer's top task to the new level instead of pushing a resume. `truncate_choices`
releases a shrink state when a dropped choice's buffer top is `FastShrink`;
`assert_fast_shrink_consistent` counts states from tasks and choice slot tops.
Tests updated (`fast_shrink_state_is_shared_across_rearms`, layout pins:
`Choice <= 24`, `SmallStack<Choice, 4> <= 128`) and
`choice_resume_tasks_restore_from_continuation_buffers` added. **Octane `regexp`
row on the VM (interleaved, 3 rounds): score 206/198/203 -> 217/213/206 (median
203 -> 213, +4.9%); wall 9.90/10.35/10.12 s -> 9.43/9.58/9.93 s (median 10.12 ->
9.58 s, -5.3%).**

**Landed 2026-12-27 (follow-up, packed Task/Choice):** the rt13 profile put
`run_sequence_from` 8.05% (`Task::SeqElem` push copy), `step_node` 7.29%
(`CaptureClose`/Alternate/Repeat pushes), `run` 6.26%, `push_choice_at` 5.13%
(Choice store). Packed the small non-position indices/counts to `u32` (guarded
by a debug-asserting `as_u32`; positions stay `usize`): `Task` 32 -> 24 bytes
(`SeqElem` index, `CaptureClose.index`, `AssertDone.mark/cut`, `ClassAdvance.len`,
`FastShrink.level`) and `Choice` 24 -> 16 bytes (`mark`, `cont`). Layout pins
updated (`Task <= 24`, `Option<Task> <= 24`, `Choice <= 16`, `SmallStack<Task,8>
<= 224`, `SmallStack<Choice,4> <= 96`); 82 tests in all three seam modes; alloc
rows unchanged (26 / 101). **Octane `regexp` row on the VM (interleaved, 3
rounds): score 214/197/211 -> 218/221/221 (median 211 -> 221, +4.7%); wall
9.62/10.23/9.66 s -> 9.32/9.30/9.32 s (median 9.66 -> 9.32 s, -3.5%).**

**Landed 2026-12-27 (follow-up, compiled-regexp cache budget):** a frame-pointer
call graph of the row showed the Agent's compiled-regexp cache capped at 64
entries while the row evaluates 127 distinct regex literals: overflow patterns
recompiled on every evaluation and their `Node` trees were freed by
`reap_dead_regexps`/GC. `MAX_CACHED_REGEXPS` is now 512 with a
`MAX_CACHED_PATTERN_UNITS = 32_768` total source budget tracked in
`compiled_regexp_units` (distinct keys only; flags variants still append at
either bound). Tests `more_than_64_small_regexp_patterns_are_cached`,
`regexp_cache_units_budget_bounds_many_long_patterns`. **Octane `regexp` row on
the VM (interleaved, 3 rounds): score 211/201/212 -> 237/231/237 (median 211 ->
237, +12.3%); wall median 9.73 s -> 8.73 s (-10.3%).**

**Landed 2026-12-27 (follow-up, plain @@replace fast path):** in
`symbol_replace`'s second phase each hit built the matched `JsString`, a
captures `Vec<Value>`, the named-groups object and the `get_substitution_public`
result, then `substring` every gap and the tail — even for a non-functional
literal replacement with no `$`, where GetSubstitution is just that text. A
`plain_replacement` path on intrinsic `Spans` hits extracts only the matched
span and position, skips those materials, appends gaps/replacement directly from
the source slice, and pre-reserves the output for an empty plain replacement
(output bounded by input). Custom `exec` results keep the generic-Get path and
`$` templates keep `get_substitution_public`; the general path also appends
gaps/tail directly from the source slice. Tests
`replace_plain_literal_skips_match_materialization`,
`replace_plain_literal_still_uses_the_generic_custom_exec_path`. Octane `regexp`
row on the VM (3 interleaved rounds): rt18 mean 226.7 / 9.05 s vs rt19 mean
227.3 / 9.08 s — flat within noise (rt19 won 2 of 3 pairs).

**Landed 2026-12-27 (follow-up, alternation viability filtering):** the
frame-pointer call graph showed 87% of `push_choice_at` samples from
`step_node`'s `Node::Alternate` arm, which snapshotted a choice for every
alternative beyond the first even when that alternative's leading literal or
class could not match the current character. `step_node`'s Alternate arm now
filters alternatives by their first-executed atom (forward `alt.first()`, reverse
`alt.last()`; only `Char` and string-free `Class` are decided, all other kinds
conservative), pushes choices only for viable alternatives beyond the first in
reverse order, and runs the first viable alternative directly via
`run_sequence_from` (counting its dispatch step). Test
`alternation_filters_nonviable_leading_atoms`; alloc row
`P7 lookahead-under-repeat` 101 -> 59 per call. Octane `regexp` row (3
interleaved rounds): rt19 246/239/250 vs rt20 243/243/243 — flat on the row
(within noise); kept for the removed choices/attempts.

### P9. One shared search loop

**Problem:** G, above.

**Design:** move the prefilter walk into one function parameterized by a
closure or an enum `MatcherKind`, so the VM and AST share the loop, the
`advance_string_index` step, and the multi-unit prefix scan from P4.

**Correctness:** the two loops are currently line-for-line equivalent; a
differential test already exists (`vm_agrees_with_the_ast_engine`).

**Expected effect:** less maintenance risk; enables P4 for both engines in one
place.

**Landed 2026-12-26:** `engine::search_positions(re, input, start, attempt)`
with `enum Attempt<R> { Match(R), Fail, Exhausted }` is now the single leftmost
search driver. It dispatches to `search_positions_inner<R, const PREFIXED: bool>`
so the common no-prefix instantiation keeps the prefilter-only shape (a plain
`if let Some(prefix)` inside the unified loop regressed prefilter-heavy rows by
9-25% in measurement); the body holds the P4 prefix jump (`find_prefix`; a miss
ends the search and the callers' post-loop `matcher.exhausted()` check still
runs), the one-unit `prefilter` skip with the `/u` AdvanceStringIndex rule, the
`Exhausted` early stop, and the end-of-input break. The AST `search_loop` is a
thin `#[inline]` adapter mapping `match_at` (`None` + exhausted → `Exhausted`);
the VM's two loops (and the duplicate prefilter-only copies) are deleted, and
`vm::search_run` calls `search_positions` for the scan-plan and general-VM
lanes. Test `search_positions_drives_the_shared_search_loop` covers prefix
hit/miss/late hit/short input, the `/u` surrogate prefilter skip, `Exhausted`,
`start` past the end, and all-`Fail`. Interleaved A/B (P7 vs this, 5 rounds,
auto/VM/AST) flat on the search rows: `/abc/` 100k -0.4%..+0.6%,
alternation 100k -0.5%..+0.4%, `\p{L}+/u` -0.6%..+0.3%, `a+` 200k -0.1%..+0.4%,
`wordrep_1m` -1.1%..-2.6%; the auto rows that changed were layout/bimodal
noise on this host.

## 4. Measurement plan and acceptance

- Harness: `cargo test -p regexp --release --test perf -- --ignored --nocapture`
  (`tests/perf.rs`).
- For every phase record ns/iter before/after in the same session, both
  `SLAG_REGEXP_VM=0` and `SLAG_REGEXP_VM=1` (and unset), as the existing
  journal does.
- Correctness gates per phase: `cargo test -p regexp` (all 52 tests, in all
  three seam modes), plus the VM differential test
  (`vm_agrees_with_the_ast_engine` and `..._on_random_patterns`,
  `vm.rs:1417`, `:1695`).
- Runtime gates: `cargo test -p runtime --lib` and the `built-ins/RegExp`
  sweep (`just sweep built-ins`), which must stay 0 fail / 0 crash / 0 hang.
- Every phase adds a `tests/perf.rs` case that would have moved, and an
  assertion (alloc count or result) proving the fast path is taken.
- Suggested order: P2 -> P3 -> P1 -> P5 -> P4 -> P6 -> P8 -> P7 -> P9.

## 5. Risks and non-goals

- **Semantics**: the engine is leftmost-first with captures; every optimization
  must preserve capture spans. The VM differential tests and the test262 RegExp
  sweep are the safety nets.
- **Non-goals**: rewriting the engine as a lazy DFA; JIT-compiling regexps;
  translating the engine to byte-oriented (UTF-8) matching. The engine operates
  on UTF-16 code units by design (the JS string representation), and changing
  that is out of scope.
- **Stale docs**: ADR 011 records that the `Inst` VM was never built, but
  `vm.rs` now exists and is the default for scan-plan shapes. A follow-up
  should supersede ADR 011 rather than editing its history.
