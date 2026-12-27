//! The backtracking engine: an explicit-stack matcher over the compiled AST
//! with an undo-log (trail) for captures. Choices are tried in spec order —
//! leftmost alternative first, greedy quantifiers consume as much as
//! possible, and lookarounds commit to their first success. A single loop
//! drives a task stack (the forward path) and a backtrack stack (the choice
//! points), so recursion depth tracks pattern structure, never input length.

use crate::small_stack::SmallStack;
use crate::{CharClass, Node, Predicate, Regex};

/// Canonicalize (spec 22.2.3.2.2): simple case folding under `u`/`v`,
/// toUppercase-based otherwise.
#[inline]
pub(crate) fn canonicalize(unicode: bool, cp: u32) -> u32 {
    if cp < 0x80 {
        let table = if unicode {
            &ASCII_FOLD_UNICODE
        } else {
            &ASCII_FOLD_LEGACY
        };
        return table[cp as usize];
    }
    if unicode {
        unicode::simple_case_fold(cp)
    } else {
        unicode::non_unicode_canonicalize(cp)
    }
}

/// The effective membership of a predicate when scanning a class: `\\w`
/// includes the unicode+ignore-case extras (chars whose fold is an ASCII
/// word char).
fn pred_effective(pred: &Predicate, fold: bool, unicode: bool, cp: u32) -> bool {
    match pred {
        Predicate::Word => {
            unicode::is_ascii_word_char(cp)
                || (fold && unicode && unicode::is_ascii_word_char(canonicalize(true, cp)))
        }
        _ => predicate_matches(pred, cp),
    }
}

/// The plain predicate membership used at match time (the input character is
/// canonicalized before this when the class folds).
pub(crate) fn predicate_matches(pred: &Predicate, cp: u32) -> bool {
    match pred {
        Predicate::Digits => (0x30..=0x39).contains(&cp),
        Predicate::Word => unicode::is_ascii_word_char(cp),
        Predicate::Space => unicode::is_white_space(cp) || unicode::is_line_terminator(cp),
        Predicate::GeneralCategory(abbr) => {
            let gc = unicode::general_category(cp);
            match *abbr {
                // LC / Cased_Letter: the union of the cased letters (spec
                // 22.2.3.13 Table 65).
                "LC" => matches!(gc, "Lu" | "Ll" | "Lt"),
                abbr if abbr.len() == 1 => gc.starts_with(abbr),
                _ => gc == *abbr,
            }
        }
        Predicate::Script(name) => unicode::script(cp) == Some(*name),
        Predicate::ScriptExtensions(name) => {
            unicode::script_extensions(cp).iter().any(|s| s == name)
        }
        Predicate::Binary(name) => unicode::binary_property(cp, name).unwrap_or(false),
    }
}

/// The match-time membership of the primitive `\d`/`\w`/`\s` predicates:
/// small inline checks, so a class whose predicate is one of them never calls
/// the out-of-line full [`predicate_matches`] or resolves a cached table.
/// `None` means the predicate is a property one (GeneralCategory, Script,
/// Script_Extensions, binary property).
#[inline]
fn predicate_matches_primitive(pred: &Predicate, cp: u32) -> Option<bool> {
    match pred {
        Predicate::Digits => Some((0x30..=0x39).contains(&cp)),
        Predicate::Word => Some(unicode::is_ascii_word_char(cp)),
        Predicate::Space => Some(unicode::is_white_space(cp) || unicode::is_line_terminator(cp)),
        _ => None,
    }
}

/// The ECMA-262 General_Category short abbreviation -> Unicode long name
/// (spec 22.2.3.13 Table 65), used to look up the derived range table.
fn general_category_long_name(abbr: &str) -> Option<&'static str> {
    Some(match abbr {
        "L" => "Letter",
        "LC" => "Cased_Letter",
        "Lu" => "Uppercase_Letter",
        "Ll" => "Lowercase_Letter",
        "Lt" => "Titlecase_Letter",
        "Lm" => "Modifier_Letter",
        "Lo" => "Other_Letter",
        "M" => "Mark",
        "Mn" => "Nonspacing_Mark",
        "Mc" => "Spacing_Mark",
        "Me" => "Enclosing_Mark",
        "N" => "Number",
        "Nd" => "Decimal_Number",
        "Nl" => "Letter_Number",
        "No" => "Other_Number",
        "P" => "Punctuation",
        "Pc" => "Connector_Punctuation",
        "Pd" => "Dash_Punctuation",
        "Ps" => "Open_Punctuation",
        "Pe" => "Close_Punctuation",
        "Pi" => "Initial_Punctuation",
        "Pf" => "Final_Punctuation",
        "Po" => "Other_Punctuation",
        "S" => "Symbol",
        "Sm" => "Math_Symbol",
        "Sc" => "Currency_Symbol",
        "Sk" => "Modifier_Symbol",
        "So" => "Other_Symbol",
        "Z" => "Separator",
        "Zs" => "Space_Separator",
        "Zl" => "Line_Separator",
        "Zp" => "Paragraph_Separator",
        "C" => "Other",
        "Cc" => "Control",
        "Cf" => "Format",
        "Cs" => "Surrogate",
        "Co" => "Private_Use",
        "Cn" => "Unassigned",
        _ => return None,
    })
}

/// The explicit member ranges of the primitive `\d`/`\w`/`\s` predicates,
/// exact per [`predicate_matches`] and `unicode::is_ascii_word_char` (spec
/// 22.2.3.3) / `WhiteSpace` + `LineTerminator` (spec 11.2, 11.3). `None` for
/// the property predicates.
fn predicate_base_ranges(pred: &Predicate) -> Option<&'static [(u32, u32)]> {
    Some(match pred {
        Predicate::Digits => &[(0x30, 0x39)],
        // WordCharacters (spec 22.2.3.3): ASCII `[A-Za-z0-9_]`.
        Predicate::Word => &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)],
        // WhiteSpace (spec 11.2) ∪ LineTerminator (spec 11.3), merged and
        // sorted.
        Predicate::Space => &[
            (0x09, 0x0D),
            (0x20, 0x20),
            (0xA0, 0xA0),
            (0x1680, 0x1680),
            (0x2000, 0x200A),
            (0x2028, 0x2029),
            (0x202F, 0x202F),
            (0x205F, 0x205F),
            (0x3000, 0x3000),
            (0xFEFF, 0xFEFF),
        ],
        _ => return None,
    })
}

/// The derived range table for a predicate, or `None` when no table covers
/// it (any unknown name), in which case the slow scan is the fallback.
fn predicate_table_ranges(pred: &Predicate) -> Option<&'static [(u32, u32)]> {
    match pred {
        Predicate::GeneralCategory(abbr) => {
            let long = general_category_long_name(abbr)?;
            unicode::property_ranges(&format!("General_Category_-_{long}"))
        }
        Predicate::Script(name) => unicode::property_ranges(&format!("Script_-_{name}")),
        Predicate::ScriptExtensions(name) => {
            unicode::property_ranges(&format!("Script_Extensions_-_{name}"))
        }
        Predicate::Binary(name) => unicode::property_ranges(name),
        Predicate::Digits | Predicate::Word | Predicate::Space => None,
    }
}

/// Enumerate a predicate into explicit ranges; with `fold` each member's
/// canonical form joins too (F = S ∪ canon(S)), except that `\w` under
/// unicode ignore-case also includes every code point whose canonical form is
/// an ASCII word char.
pub(crate) fn scan_predicate(pred: &Predicate, fold: bool, unicode: bool) -> Vec<(u32, u32)> {
    if let Some(base) = predicate_base_ranges(pred) {
        if !fold {
            return base.to_vec();
        }
        if unicode && matches!(pred, Predicate::Word) {
            // `\w` + `/iu`: pred_effective is `is_ascii_word_char(cp) ||
            // is_ascii_word_char(canonicalize(true, cp))`, so the member set
            // is the preimage of the base under simple case folding. Every
            // base code point folds within the base, so the union of the base
            // code points' fold classes is that preimage; a plain
            // `fold_ranges(base)` would miss e.g. U+212A (Kelvin sign, folds
            // to `k`).
            let mut classes: Vec<(u32, u32)> = Vec::new();
            for &(s, e) in base {
                for cp in s..=e {
                    classes.extend_from_slice(&fold_class(cp, true));
                }
            }
            return merge_ranges(classes);
        }
        // Digits/Space (any fold) and legacy Word: canonicalize maps the base
        // into itself or a bounded set, and the reference scan is exactly
        // S ∪ canon(S).
        return fold_ranges(base, unicode);
    }
    let Some(ranges) = predicate_table_ranges(pred) else {
        return scan_predicate_slow(pred, fold, unicode);
    };
    if fold {
        // For every non-`Word` predicate `pred_effective` ignores `fold`, so
        // the reference scan yields exactly S ∪ canonicalize(S).
        fold_ranges(ranges, unicode)
    } else {
        ranges.to_vec()
    }
}

/// The reference enumeration when no derived table covers `pred`: walk the
/// whole code point space.
fn scan_predicate_slow(pred: &Predicate, fold: bool, unicode: bool) -> Vec<(u32, u32)> {
    let mut members = Vec::new();
    for cp in 0u32..=0x10FFFF {
        if pred_effective(pred, fold, unicode, cp) {
            members.push(cp);
            if fold {
                members.push(canonicalize(unicode, cp));
            }
        }
    }
    ranges_of(&members)
}

/// Compile-time cache of predicate → explicit code-point ranges (the
/// non-folded membership set, which is unicode-mode independent). Enumerating
/// a predicate over the full code point space is ~1M membership tests, so
/// each unique predicate pays it once per process instead of once per
/// compile.
type PredicateRanges = std::sync::Arc<Vec<(u32, u32)>>;
static PREDICATE_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<Predicate, PredicateRanges>>,
> = std::sync::OnceLock::new();

/// Test-only count of `predicate_ranges` lookups, used to prove match-time
/// code never resolves a predicate through the cache. Only threads that opted
/// in with [`watch_predicate_ranges_lookups`] increment it, so tests running
/// in parallel cannot perturb each other's counts.
#[cfg(test)]
pub(crate) static PREDICATE_RANGES_LOOKUPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    static PREDICATE_LOOKUPS_WATCHED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn watch_predicate_ranges_lookups(enabled: bool) {
    PREDICATE_LOOKUPS_WATCHED.with(|watched| watched.set(enabled));
}

/// The number of `predicate_ranges` calls counted on this thread while
/// watching. Snapshot before/after a match to prove the cache is untouched.
#[cfg(test)]
pub(crate) fn predicate_ranges_lookups() -> usize {
    PREDICATE_RANGES_LOOKUPS.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn predicate_ranges(pred: &Predicate) -> PredicateRanges {
    let cache =
        PREDICATE_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    #[cfg(test)]
    PREDICATE_LOOKUPS_WATCHED.with(|watched| {
        if watched.get() {
            PREDICATE_RANGES_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    if let Some(ranges) = cache.lock().unwrap().get(pred) {
        return ranges.clone();
    }
    let ranges = std::sync::Arc::new(scan_predicate(pred, false, false));
    cache.lock().unwrap().insert(pred.clone(), ranges.clone());
    ranges
}

// Reverse fold index per mode: canonical code point -> the code-point ranges
// that fold to it. Generated by `build.rs` over the code point space once at
// compile time (only code points whose canonical form differs from themselves
// can be members), so the run-time lookup is a binary search.
include!(concat!(env!("OUT_DIR"), "/fold_classes.rs"));

/// Every code point `c` with `canonicalize(mode, c) == canonicalize(mode, cp)`
/// — the `i`-fold equivalence class of `cp`.
fn fold_class(cp: u32, unicode: bool) -> std::borrow::Cow<'static, [(u32, u32)]> {
    let table: FoldTable = if unicode {
        FOLD_CLASSES_UNICODE
    } else {
        FOLD_CLASSES_LEGACY
    };
    let canonical = canonicalize(unicode, cp);
    match table.binary_search_by_key(&canonical, |&(canonical, _)| canonical) {
        Ok(index) => std::borrow::Cow::Borrowed(table[index].1),
        // No other code point folds to this canonical form.
        Err(_) => std::borrow::Cow::Owned(vec![(canonical, canonical)]),
    }
}

/// Compress a member list into inclusive ranges.
pub(crate) fn ranges_of(members: &[u32]) -> Vec<(u32, u32)> {
    let mut sorted: Vec<u32> = members.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for cp in sorted {
        match out.last_mut() {
            Some((_, end)) if cp == *end + 1 => *end = cp,
            _ => out.push((cp, cp)),
        }
    }
    out
}

/// Sort and merge inclusive ranges, coalescing overlapping or adjacent ones.
fn merge_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        match merged.last_mut() {
            Some((_, end)) if s <= *end + 1 => *end = (*end).max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// The complement of a range list over the full code point space.
pub(crate) fn complement(ranges: &mut Vec<(u32, u32)>) {
    let mut next = 0u32;
    let mut out = Vec::new();
    for (s, e) in ranges.iter() {
        if next < *s {
            out.push((next, s - 1));
        }
        next = e.saturating_add(1);
    }
    if next <= 0x10FFFF {
        out.push((next, 0x10FFFF));
    }
    *ranges = out;
}

/// Whether the ranges' union covers the whole code point space.
fn ranges_cover_all(ranges: &[(u32, u32)]) -> bool {
    let mut sorted: Vec<(u32, u32)> = ranges.to_vec();
    sorted.sort_unstable();
    let mut next = 0u32;
    for (s, e) in sorted {
        if s > next {
            return false;
        }
        if e >= 0x10FFFF {
            return true;
        }
        next = next.max(e + 1);
    }
    false
}

/// Fold explicit ranges: F = S ∪ canon(S).
pub(crate) fn fold_ranges(ranges: &[(u32, u32)], unicode: bool) -> Vec<(u32, u32)> {
    // The full code point space is closed under canonicalize, so folding it
    // is the identity; skip the ~1.1M-code-point enumeration (`[\w\W]` under
    // `/i` folds exactly this set).
    if ranges_cover_all(ranges) {
        return vec![(0, 0x10FFFF)];
    }
    let mut members = Vec::new();
    for &(s, e) in ranges {
        for cp in s..=e {
            members.push(cp);
            members.push(canonicalize(unicode, cp));
        }
    }
    ranges_of(&members)
}

pub(crate) fn ranges_contain(ranges: &[(u32, u32)], cp: u32) -> bool {
    ranges
        .binary_search_by(|&(s, e)| {
            if cp < s {
                std::cmp::Ordering::Greater
            } else if cp > e {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

struct Ctx<'i> {
    input: &'i [u16],
    unicode: bool,
}

/// Capture buffer with an undo log so backtracking restores group values.
struct Caps {
    values: Vec<Option<(usize, usize)>>,
    trail: Vec<(usize, Option<(usize, usize)>)>,
}

impl Caps {
    fn new(groups: usize) -> Self {
        Caps {
            values: vec![None; groups + 1],
            trail: Vec::new(),
        }
    }

    /// A buffer-free store for a boolean match of a backref-free pattern:
    /// nothing in the matcher reads a capture, so recording one — and its
    /// undo entry — would only allocate. `set` becomes a no-op and the trail
    /// stays empty, which is what `mark`/`rollback` then walk.
    fn disabled() -> Self {
        Caps {
            values: Vec::new(),
            trail: Vec::new(),
        }
    }

    fn mark(&self) -> usize {
        self.trail.len()
    }

    fn rollback(&mut self, mark: usize) {
        while self.trail.len() > mark {
            let (index, old) = self.trail.pop().unwrap();
            self.values[index] = old;
        }
    }

    fn set(&mut self, index: usize, value: (usize, usize)) {
        if self.values.is_empty() {
            return;
        }
        self.trail.push((index, self.values[index]));
        self.values[index] = Some(value);
    }

    /// Clear the captures owned by a repeated atom, recording the previous
    /// values on the undo log so backtracking restores them. A disabled store
    /// has nothing to clear.
    fn clear_owned(&mut self, owned: &[usize]) {
        if self.values.is_empty() {
            return;
        }
        for &index in owned {
            if let Some(old) = self.values[index] {
                self.trail.push((index, Some(old)));
                self.values[index] = None;
            }
        }
    }

    /// Clear a capture without an undo entry (`set_fast_captures`'s
    /// wholly-unconsumed case: the enclosing choice restores the mark itself).
    fn reset(&mut self, index: usize) {
        if !self.values.is_empty() {
            self.values[index] = None;
        }
    }
}

/// The per-invocation state of a simple-repeat shrink chain: created by
/// `greedy_simple`, owned by one `FastShrink` task/choice at a time, and
/// handed to each re-arm. States are pooled on the matcher, so the
/// `FastShrink` task carries only a slot id and stays `Copy`; releasing a
/// slot keeps its `consumed` buffer capacity for the next chain.
struct FastShrinkState<'a> {
    atom: &'a Node,
    consumed: Vec<usize>,
    entry_pos: usize,
    owned: &'a [usize],
    min: u32,
    base_mark: usize,
}

/// Narrow a small index or count to `u32`, asserting in debug builds that it
/// fits.
#[inline]
fn as_u32(value: usize) -> u32 {
    debug_assert!(u32::try_from(value).is_ok(), "value exceeds u32::MAX");
    value as u32
}

/// What the matcher is currently working toward: the forward path. Popped
/// LIFO; an empty stack is a successful full match at the current position.
/// Repeat tasks carry a reference to the compiled `Node::Repeat` and read its
/// fields from it, so they stay small on the task stack.
#[derive(Clone, Copy)]
enum Task<'a> {
    /// Match nodes[i..] of a sequence (right-to-left when matching
    /// backward), then pop.
    SeqElem(&'a [Node], u32),
    /// Close a capture: record (start, pos) normalized, then pop.
    CaptureClose { index: u32, start: usize },
    /// Greedy repeat with `count` iterations done: try one more.
    GreedyRepeat { repeat: &'a Node, count: u32 },
    /// Lazy repeat with `count` iterations done: try the continuation first
    /// (when count >= min), else iterate.
    LazyRepeat { repeat: &'a Node, count: u32 },
    /// A repeat iteration just completed (it started at `iter_start`; `count`
    /// iterations preceded it): enforce the empty-iteration rule, then loop.
    RepeatIterDone {
        repeat: &'a Node,
        count: u32,
        iter_start: usize,
    },
    /// A lookaround sub-match succeeded: commit (positive) or fail (negated).
    AssertDone {
        negate: bool,
        start: usize,
        outer_dir: i32,
        mark: u32,
        cut: u32,
    },
    /// Resumed by a greedy repeat's iteration choice: the repeat is done with
    /// `count` iterations; check the minimum.
    RepeatDone { min: u32, count: u32 },
    /// Resumed by a lazy repeat's continuation-failure choice: try one
    /// iteration.
    LazyIterate { repeat: &'a Node, count: u32 },
    /// Resumed by a lookaround's guard choice: the sub-match failed (a
    /// negative assertion turns that into success).
    AssertFailed {
        negate: bool,
        start: usize,
        outer_dir: i32,
    },
    /// Resumed by a class's alternative choice: consume `len` input units
    /// (a `\q` string member or the single-char endpoint tried on
    /// backtrack).
    ClassAdvance { len: u32 },
    /// Resumed by the simple-atom repeat fast path when the continuation
    /// failed at `level` iterations: shrink to `level - 1`, record the
    /// iteration's captures, and re-arm the choice for the next shrink. The
    /// state lives in the matcher's `fast_shrink` pool at `state`.
    FastShrink { state: u32, level: u32 },
}

/// Destructure a compiled `Node::Repeat` carried by a repeat task.
#[inline]
fn repeat_fields(node: &Node) -> (&Node, &[usize], u32, Option<u32>, bool) {
    match node {
        Node::Repeat {
            node: inner,
            min,
            max,
            greedy,
            owned_captures,
        } => (&**inner, owned_captures.as_slice(), *min, *max, *greedy),
        _ => unreachable!("repeat task holds a Node::Repeat"),
    }
}

/// A choice point: the forward path to resume from if the current attempt
/// fails. The continuation below the choice and its resume task (appended on
/// top) are held in a pooled slot of the matcher's continuation arena (slot id
/// `cont`); reusing the buffer avoids an allocator round-trip on every choice.
/// A bare stack length is not enough: the forward path consumes continuation
/// frames below the choice before it is popped, so the exact stack content at
/// the choice point is needed.
#[derive(Clone, Copy)]
struct Choice {
    pos: usize,
    mark: u32,
    /// Id of the continuation buffer in the matcher's slot pool.
    cont: u32,
}

/// Inline task-stack capacity: a match that never nests deeper than this never
/// allocates (see `small_stack`). Eight covers literals, classes, small groups
/// and a repeat's own bookkeeping.
const TASK_STACK_INLINE: usize = 8;

/// Inline backtrack-point capacity (see `TASK_STACK_INLINE`).
const CHOICE_STACK_INLINE: usize = 4;

/// Inline continuation-slot capacity, matched to the inline choice stack so a
/// match whose choices never spill needs no heap slot buffers.
const CONT_SLOTS_INLINE: usize = CHOICE_STACK_INLINE;

/// Inline free-list capacity: same size as the inline choice stack, so freeing
/// the choices of a match that never spilled its choices does not spill the
/// free list either.
const CONT_FREE_INLINE: usize = CHOICE_STACK_INLINE;

/// Inline free-list capacity for pooled simple-repeat shrink states.
const FAST_SHRINK_FREE_INLINE: usize = 4;

#[cfg(test)]
thread_local! {
    /// Test-only count of `FastShrink` re-arms that reused a pending slot.
    static FAST_SHRINK_SLOT_REUSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The explicit-stack backtracking matcher.
struct Matcher<'a, 'i> {
    re: &'a Regex,
    ctx: Ctx<'i>,
    caps: Caps,
    /// The forward-path task stack: inline for a shallow match (a one-atom
    /// pattern must not allocate), spilling only for a deep one.
    tasks: SmallStack<Task<'a>, TASK_STACK_INLINE>,
    /// The backtrack points: inline up to [`CHOICE_STACK_INLINE`], so a short
    /// backtracking match does not grow a `Vec` from empty.
    choices: SmallStack<Choice, CHOICE_STACK_INLINE>,
    /// Pooled continuation buffers for live choices, indexed by the slot id
    /// stored in [`Choice::cont`]. The first [`CONT_SLOTS_INLINE`] slots live
    /// here inline; later slots spill to `cont_arena`. A slot's `Vec` keeps
    /// its capacity across uses, and the pool lives as long as the `Matcher`
    /// (shared across a search's position attempts), so backtracking reuses
    /// slots instead of allocating a snapshot per choice.
    cont_inline: [Vec<Task<'a>>; CONT_SLOTS_INLINE],
    cont_arena: Vec<Vec<Task<'a>>>,
    /// Number of slots ever created: `cont_inline` first, then `cont_arena`.
    cont_slots: usize,
    /// Slot ids currently unused (pushed when a choice is popped or dropped).
    cont_free: SmallStack<usize, CONT_FREE_INLINE>,
    /// Slot kept alive across a `FastShrink` re-arm: when backtrack restores a
    /// choice whose resume is `FastShrink`, the slot still holds exactly the
    /// restored continuation, so the shrink re-arm reuses it instead of
    /// freeing and re-copying. Consumed by the `FastShrink` dispatch, released
    /// on its early exit, or cleared when a new attempt starts.
    pending_cont_slot: Option<usize>,
    /// Pooled simple-repeat shrink states. A slot is live while referenced by
    /// one choice's continuation-buffer top or a `FastShrink` task on the task
    /// stack; a released slot's `consumed` buffer keeps its capacity for reuse.
    fast_shrink: Vec<FastShrinkState<'a>>,
    /// Free ids in `fast_shrink`.
    fast_shrink_free: SmallStack<u32, FAST_SHRINK_FREE_INLINE>,
    pos: usize,
    dir: i32,
    /// Whether the pattern contains no backreferences. When true, a
    /// repeat-atom failure memoization is sound: the acceptance of the
    /// continuation after a repeat is capture-independent (backrefs are the
    /// only capture reads), so "the repeat at (atom, pos) exhausts" holds
    /// for every re-entry at that position.
    backref_free: bool,
    /// The peeled atoms of repeats whose enclosing repeats all have `min <= 1`
    /// (computed once at compile time and stored on the `Regex`): such an
    /// enclosing repeat can stop at any iteration count (its stop choice always
    /// passes the minimum), so the continuation below the repeat is
    /// acceptance-equivalent at every re-entry; a `{2,}`-or-tighter ancestor
    /// makes the continuation depend on its own iteration count, which the
    /// (atom, position) memo key does not carry.
    memo_safe: &'a std::collections::HashSet<usize>,
    /// R5.2 failure memo: (atom address, position) -> the repeat exhausted
    /// every shrink level (or could not reach its minimum) there. Entries are
    /// recorded only when the conditions above make them sound, and the search
    /// loop reuses them across position attempts (the continuation is
    /// pattern-determined).
    memo: std::collections::HashMap<(usize, usize), ()>,
    /// Dispatch steps taken by the current `match_at` attempt.
    steps: u64,
    /// Set once a budget is exhausted; the search loop must stop rather than
    /// retry the next position (each retry would spend the budget again).
    exhausted: bool,
    /// Per-attempt dispatch budget. The exponential backtracking case
    /// (`/(a|aa)+$/`) otherwise runs for hours; a budget proportional to the
    /// input keeps normal linear scans working.
    step_limit: u64,
}

impl<'a, 'i> Matcher<'a, 'i> {
    fn new(re: &'a Regex, input: &'i [u16]) -> Self {
        Self::with_caps(re, input, Caps::new(re.capturing_groups))
    }

    /// A matcher for a caller that only asks whether a match exists. A
    /// pattern with no backreferences never reads a capture, so the buffer
    /// (and its undo trail) is elided; a backreference pattern keeps the real
    /// one, because reading an empty buffer would change the answer.
    fn new_boolean(re: &'a Regex, input: &'i [u16]) -> Self {
        let caps = if re.backref_free {
            Caps::disabled()
        } else {
            Caps::new(re.capturing_groups)
        };
        Self::with_caps(re, input, caps)
    }

    fn with_caps(re: &'a Regex, input: &'i [u16], caps: Caps) -> Self {
        Matcher {
            backref_free: re.backref_free,
            memo_safe: &re.memo_safe,
            memo: std::collections::HashMap::new(),
            re,
            ctx: Ctx {
                input,
                unicode: re.flags.has_unicode(),
            },
            caps,
            tasks: SmallStack::new(),
            choices: SmallStack::new(),
            cont_inline: std::array::from_fn(|_| Vec::new()),
            cont_arena: Vec::new(),
            cont_slots: 0,
            cont_free: SmallStack::new(),
            pending_cont_slot: None,
            fast_shrink: Vec::new(),
            fast_shrink_free: SmallStack::new(),
            pos: 0,
            dir: 1,
            steps: 0,
            step_limit: 5_000_000 + (input.len() as u64).saturating_mul(64),
            exhausted: false,
        }
    }

    /// Whether a budget (steps or choices) stopped the attempt.
    fn exhausted(&self) -> bool {
        self.exhausted
    }

    /// Test-only: every continuation slot is live in exactly one choice, on
    /// the free list, or pending for a `FastShrink` re-arm (no leak, no double
    /// release, no live/free alias).
    #[cfg(test)]
    fn assert_cont_slots_consistent(&self) {
        assert_eq!(
            self.cont_arena.len(),
            self.cont_slots.saturating_sub(CONT_SLOTS_INLINE)
        );
        let mut seen = vec![false; self.cont_slots];
        for choice in self.choices.as_slice() {
            let cont = choice.cont as usize;
            assert!(cont < self.cont_slots);
            assert!(!seen[cont], "slot {cont} used by two choices");
            seen[cont] = true;
        }
        for &slot in self.cont_free.as_slice() {
            assert!(slot < self.cont_slots);
            assert!(!seen[slot], "slot {slot} is both live and free");
            seen[slot] = true;
        }
        if let Some(slot) = self.pending_cont_slot {
            assert!(slot < self.cont_slots);
            assert!(
                !seen[slot],
                "pending slot {slot} is also live in a choice or on the free list"
            );
            seen[slot] = true;
        }
        assert!(seen.iter().all(|&accounted| accounted), "slot leaked");
    }

    /// Test-only: every fast-shrink slot is live in exactly one choice's
    /// continuation-buffer top or `FastShrink` task, or on the free list (no
    /// leak, no double release).
    #[cfg(test)]
    fn assert_fast_shrink_consistent(&self) {
        let mut seen = vec![false; self.fast_shrink.len()];
        for choice in self.choices.as_slice() {
            if let Some(Task::FastShrink { state, .. }) = self.cont_top_task(choice.cont as usize) {
                let slot = state as usize;
                assert!(slot < self.fast_shrink.len(), "choice has bad state slot");
                assert!(!seen[slot], "fast-shrink slot {slot} used twice");
                seen[slot] = true;
            }
        }
        for task in self.tasks.as_slice() {
            if let Task::FastShrink { state, .. } = *task {
                let slot = state as usize;
                assert!(slot < self.fast_shrink.len(), "task has bad state slot");
                assert!(!seen[slot], "fast-shrink slot {slot} used twice");
                seen[slot] = true;
            }
        }
        for &slot in self.fast_shrink_free.as_slice() {
            let slot = slot as usize;
            assert!(
                slot < self.fast_shrink.len(),
                "free list has bad state slot"
            );
            assert!(!seen[slot], "fast-shrink slot {slot} is both live and free");
            seen[slot] = true;
        }
        assert!(
            seen.iter().all(|&accounted| accounted),
            "fast-shrink slot leaked"
        );
    }

    /// Match the whole program from `start`, resetting all matcher state
    /// (the search loop reuses one `Matcher` across position attempts).
    fn match_at(&mut self, start: usize) -> Option<usize> {
        self.pos = start;
        self.dir = 1;
        self.steps = 1;
        self.tasks.clear();
        self.clear_choices();
        self.reset_fast_shrink_pool();
        // rollback(0) restores every capture to its initial None: the trail
        // entries chain back to the untouched state.
        self.caps.rollback(0);
        if self.steps > self.step_limit {
            self.exhausted = true;
            return None;
        }
        let re = self.re;
        if self.step_node(&re.program) {
            self.run()
        } else if self.exhausted || !self.backtrack() {
            None
        } else {
            self.run()
        }
    }

    fn run(&mut self) -> Option<usize> {
        loop {
            self.steps += 1;
            if self.steps > self.step_limit || self.choices.len() > (1 << 22) {
                // Refuse to spend unbounded time or memory on a pathological
                // pattern; treat the attempt as a non-match and stop the
                // enclosing search from retrying at every later position.
                self.exhausted = true;
                return None;
            }
            let task = match self.tasks.pop() {
                Some(task) => task,
                None => return Some(self.pos),
            };
            if !self.dispatch(task) {
                // A budget stop must not backtrack; it ends the attempt.
                if self.exhausted || !self.backtrack() {
                    return None;
                }
            }
        }
    }

    /// Record a choice point: snapshot the current forward path into a pooled
    /// continuation slot, with `resume` on top, and restore it on backtrack.
    fn push_choice(&mut self, resume: Task<'a>) {
        let pos = self.pos;
        let mark = self.caps.mark();
        self.push_choice_at(pos, mark, resume);
    }

    /// Record a choice point at an explicit position and capture mark (the
    /// simple-repeat fast path restores a mark taken before its capture
    /// writes, and a shrink re-arm restores the original position).
    fn push_choice_at(&mut self, pos: usize, mark: usize, resume: Task<'a>) {
        let cont = self.snapshot_cont(resume);
        self.choices.push(Choice {
            pos,
            mark: as_u32(mark),
            cont: as_u32(cont),
        });
    }

    /// Copy the current forward path into a pooled slot and append `resume`
    /// on top, returning the slot id. A free slot's buffer is reused with its
    /// capacity; a new slot is carved only when every slot is in use.
    fn snapshot_cont(&mut self, resume: Task<'a>) -> usize {
        debug_assert!(self.pending_cont_slot.is_none());
        let slot = match self.cont_free.pop() {
            Some(slot) => slot,
            None => {
                let slot = self.cont_slots;
                self.cont_slots += 1;
                if slot >= CONT_SLOTS_INLINE {
                    self.cont_arena.push(Vec::new());
                }
                slot
            }
        };
        let needed = self.tasks.len() + 1;
        let buffer = if slot < CONT_SLOTS_INLINE {
            &mut self.cont_inline[slot]
        } else {
            &mut self.cont_arena[slot - CONT_SLOTS_INLINE]
        };
        buffer.clear();
        // Include the resume task in the reservation so the push never grows
        // the buffer a second time.
        if buffer.capacity() < needed {
            buffer.reserve(needed);
        }
        buffer.extend_from_slice(self.tasks.as_slice());
        buffer.push(resume);
        slot
    }

    /// The continuation buffer for a live or free slot.
    fn cont_buffer(&self, slot: usize) -> &Vec<Task<'a>> {
        if slot < CONT_SLOTS_INLINE {
            &self.cont_inline[slot]
        } else {
            &self.cont_arena[slot - CONT_SLOTS_INLINE]
        }
    }

    /// Mutable access to a continuation slot's buffer.
    fn cont_buffer_mut(&mut self, slot: usize) -> &mut Vec<Task<'a>> {
        if slot < CONT_SLOTS_INLINE {
            &mut self.cont_inline[slot]
        } else {
            &mut self.cont_arena[slot - CONT_SLOTS_INLINE]
        }
    }

    /// The top task (the resume task) of a continuation slot's buffer.
    fn cont_top_task(&self, slot: usize) -> Option<Task<'a>> {
        self.cont_buffer(slot).last().copied()
    }

    /// Return the continuation slots of choices from `len` up to the free list,
    /// then drop those choices. Every path that discards choices without
    /// popping them goes through here so no slot leaks.
    fn truncate_choices(&mut self, len: usize) {
        if len >= self.choices.len() {
            return;
        }
        for index in len..self.choices.len() {
            let choice = self.choices.as_slice()[index];
            let cont = choice.cont as usize;
            self.cont_free.push(cont);
            if let Some(Task::FastShrink { state, .. }) = self.cont_top_task(cont) {
                self.release_fast_shrink(state as usize);
            }
        }
        self.choices.truncate(len);
    }

    /// Take a pooled shrink state for a new chain, reusing a released slot's
    /// `consumed` buffer when available. The caller owns the slot until it is
    /// released.
    fn alloc_fast_shrink(
        &mut self,
        atom: &'a Node,
        owned: &'a [usize],
        min: u32,
        entry_pos: usize,
    ) -> (usize, Vec<usize>) {
        let slot = match self.fast_shrink_free.pop() {
            Some(slot) => slot as usize,
            None => {
                let slot = self.fast_shrink.len();
                self.fast_shrink.push(FastShrinkState {
                    atom,
                    consumed: Vec::new(),
                    entry_pos,
                    owned,
                    min,
                    base_mark: 0,
                });
                slot
            }
        };
        let state = &mut self.fast_shrink[slot];
        let mut consumed = std::mem::take(&mut state.consumed);
        consumed.clear();
        state.atom = atom;
        state.entry_pos = entry_pos;
        state.owned = owned;
        state.min = min;
        (slot, consumed)
    }

    /// Return a shrink-state slot and its consumed buffer to the pool.
    fn release_fast_shrink_buf(&mut self, slot: usize, consumed: Vec<usize>) {
        self.fast_shrink[slot].consumed = consumed;
        self.release_fast_shrink(slot);
    }

    /// Return a shrink-state slot to the pool.
    fn release_fast_shrink(&mut self, slot: usize) {
        debug_assert!(
            !self.fast_shrink_free.as_slice().contains(&(slot as u32)),
            "fast-shrink slot {slot} released twice"
        );
        self.fast_shrink_free.push(slot as u32);
    }

    /// Mark every shrink-state slot free without dropping the retained
    /// consumed buffers; a new attempt has no live choices or tasks.
    fn reset_fast_shrink_pool(&mut self) {
        self.fast_shrink_free.clear();
        for slot in 0..self.fast_shrink.len() as u32 {
            self.fast_shrink_free.push(slot);
        }
    }

    /// Return a leftover pending continuation slot to the free list. Normally
    /// consumed by the `FastShrink` dispatch or its early exit; a budget stop
    /// between backtrack and dispatch can leave one set until the next attempt.
    fn release_pending_cont(&mut self) {
        if let Some(slot) = self.pending_cont_slot.take() {
            self.cont_free.push(slot);
        }
    }

    /// Drop every choice, returning its continuation slot (and any leftover
    /// pending slot) to the free list.
    fn clear_choices(&mut self) {
        self.release_pending_cont();
        self.truncate_choices(0);
    }

    /// Execute one task. Returns false only for an atomic failure or a
    /// structural dead end; the caller then backtracks.
    fn dispatch(&mut self, task: Task<'a>) -> bool {
        match task {
            Task::SeqElem(nodes, index) => self.run_sequence_from(nodes, index as usize),
            Task::CaptureClose { index, start } => {
                // Normalize the span: in a lookbehind the capture body runs
                // right-to-left, so the start is past the current position.
                self.caps
                    .set(index as usize, (start.min(self.pos), start.max(self.pos)));
                true
            }
            Task::GreedyRepeat { repeat, count } => {
                let (inner, owned, min, max, _) = repeat_fields(repeat);
                if max.is_some_and(|m| count >= m) {
                    // No more iterations allowed; the repeat is done with
                    // `count` iterations.
                    count >= min
                } else if let Some(simple) = simple_atom(inner) {
                    if self
                        .memo
                        .contains_key(&(simple as *const Node as usize, self.pos))
                    {
                        // An earlier attempt exhausted this repeat at this
                        // position (or showed it cannot reach its minimum);
                        // re-running it can only repeat the same failures.
                        false
                    } else {
                        // A simple (non-branching) atom consumes iteratively
                        // without a choice per iteration.
                        self.greedy_simple(simple, owned, min, max, count)
                    }
                } else {
                    let start = self.pos;
                    // The choice is recorded before clearing the owned
                    // captures so backtracking restores them.
                    self.push_choice(Task::RepeatDone { min, count });
                    self.caps.clear_owned(owned);
                    self.tasks.push(Task::RepeatIterDone {
                        repeat,
                        count,
                        iter_start: start,
                    });
                    self.step_node(inner)
                }
            }
            Task::LazyRepeat { repeat, count } => {
                let (inner, owned, min, max, _) = repeat_fields(repeat);
                if count >= min {
                    // Try the continuation below; on failure the choice
                    // resumes with one iteration.
                    self.push_choice(Task::LazyIterate { repeat, count });
                    true
                } else if max.is_some_and(|m| count >= m) {
                    false
                } else {
                    self.caps.clear_owned(owned);
                    let start = self.pos;
                    self.tasks.push(Task::RepeatIterDone {
                        repeat,
                        count,
                        iter_start: start,
                    });
                    self.step_node(inner)
                }
            }
            Task::RepeatIterDone {
                repeat,
                count,
                iter_start,
            } => {
                let (_, _, min, _, greedy) = repeat_fields(repeat);
                // An iteration that made no progress terminates the loop: a
                // greedy repeat must not spin on empty matches once the
                // minimum is satisfied (spec RepeatMatcher step 2.b).
                let empty = self.pos == iter_start;
                if empty && count >= min {
                    // Reject the empty iteration: the repeat is done with
                    // `count` iterations; backtracking shrinks it.
                    false
                } else if empty && count + 1 >= min {
                    // The empty iteration counts toward the minimum; the
                    // repeat stops here.
                    true
                } else {
                    // An empty iteration consumes nothing, so the remaining
                    // minimum can be satisfied without re-running the body
                    // up to `u32::MAX` times.
                    let next_count = if empty {
                        min.saturating_sub(1)
                    } else {
                        count + 1
                    };
                    let next = if greedy {
                        Task::GreedyRepeat {
                            repeat,
                            count: next_count,
                        }
                    } else {
                        Task::LazyRepeat {
                            repeat,
                            count: next_count,
                        }
                    };
                    self.tasks.push(next);
                    true
                }
            }
            Task::AssertDone {
                negate,
                start,
                outer_dir,
                mark,
                cut,
            } => {
                self.dir = outer_dir;
                if negate {
                    // The sub-match succeeded but the assertion is negated:
                    // fail, discarding the sub-match's choices and captures.
                    self.caps.rollback(mark as usize);
                    self.truncate_choices(cut as usize);
                    false
                } else {
                    // Positive assertion: commit to this sub-match path
                    // (captures persist), reset the position, and drop the
                    // sub-match's choice points.
                    self.pos = start;
                    self.truncate_choices(cut as usize);
                    true
                }
            }
            Task::RepeatDone { min, count } => count >= min,
            Task::LazyIterate { repeat, count } => {
                let (inner, owned, _, max, _) = repeat_fields(repeat);
                if max.is_some_and(|m| count >= m) {
                    false
                } else {
                    self.caps.clear_owned(owned);
                    let start = self.pos;
                    self.tasks.push(Task::RepeatIterDone {
                        repeat,
                        count,
                        iter_start: start,
                    });
                    self.step_node(inner)
                }
            }
            Task::AssertFailed {
                negate,
                start,
                outer_dir,
            } => {
                self.pos = start;
                self.dir = outer_dir;
                negate
            }
            Task::ClassAdvance { len } => {
                self.pos = advance(self.pos, self.dir, len as usize);
                true
            }
            Task::FastShrink { state, level } => {
                let slot = state as usize;
                let (min, atom, entry_pos, base_mark, owned) = {
                    let shrink = &self.fast_shrink[slot];
                    (
                        shrink.min,
                        shrink.atom,
                        shrink.entry_pos,
                        shrink.base_mark,
                        shrink.owned,
                    )
                };
                // The continuation at `level` iterations failed; shrink to
                // `level - 1` (no lower level below the minimum exists).
                if level <= min {
                    // This shrink chain is exhausted: the pending slot (if any)
                    // was not re-armed, so return it to the pool.
                    self.release_pending_cont();
                    self.release_fast_shrink(slot);
                    // Every shrink level is dead. Memoize the exhaustion only
                    // when it is sound for all re-entries: no backrefs (the
                    // continuation's acceptance is capture-independent) and no
                    // `{2,}`-or-tighter enclosing repeat (the continuation is
                    // acceptance-equivalent at every re-entry).
                    if self.backref_free && self.memo_safe.contains(&(atom as *const Node as usize))
                    {
                        self.memo
                            .insert((atom as *const Node as usize, entry_pos), ());
                    }
                    return false;
                }
                let level = level - 1;
                let (pos, span) = {
                    let consumed = &self.fast_shrink[slot].consumed;
                    let level_index = level as usize;
                    let pos = if level == 0 {
                        entry_pos
                    } else {
                        consumed[level_index]
                    };
                    let span = if level == 0 {
                        None
                    } else {
                        // The last iteration of the shrunk repeat spans
                        // (consumed[level-1], consumed[level]); normalize for
                        // right-to-left matching in a lookbehind.
                        Some((
                            consumed[level_index - 1].min(consumed[level_index]),
                            consumed[level_index - 1].max(consumed[level_index]),
                        ))
                    };
                    (pos, span)
                };
                self.pos = pos;
                if let Some(span) = span {
                    for &index in owned {
                        self.caps.set(index, span);
                    }
                }
                // Re-arm the shrink choice for the next failure. A backtrack
                // of this choice restores the chain with `pending_cont_slot`
                // set: the slot already holds exactly the continuation below
                // the repeat plus the old FastShrink task on top, so patch its
                // top task instead of freeing and re-copying it. Fall back to
                // snapshotting defensively if no pending slot exists.
                if let Some(slot) = self.pending_cont_slot.take() {
                    #[cfg(test)]
                    FAST_SHRINK_SLOT_REUSES.with(|count| count.set(count.get() + 1));
                    let buffer = self.cont_buffer_mut(slot);
                    debug_assert!(matches!(buffer.last(), Some(Task::FastShrink { .. })));
                    *buffer
                        .last_mut()
                        .expect("pending continuation slot has a resume task") =
                        Task::FastShrink { state, level };
                    self.choices.push(Choice {
                        pos,
                        mark: as_u32(base_mark),
                        cont: as_u32(slot),
                    });
                } else {
                    self.push_choice_at(pos, base_mark, Task::FastShrink { state, level });
                }
                true
            }
        }
    }

    /// Advance through a sequence from `index`: inline elements execute
    /// immediately; a structural element pushes the remaining continuation
    /// (unless it is the last element) and runs now.
    fn run_sequence_from(&mut self, nodes: &'a [Node], mut index: usize) -> bool {
        while index < nodes.len() {
            // In reverse direction the terms match right-to-left.
            let node_index = if self.dir > 0 {
                index
            } else {
                nodes.len() - 1 - index
            };
            let node = &nodes[node_index];
            if !is_inline_node(node) {
                // The continuation below resumes after this node; the
                // structural node itself runs now. A trailing structural
                // element needs no no-op continuation task.
                if index + 1 < nodes.len() {
                    self.tasks.push(Task::SeqElem(nodes, as_u32(index + 1)));
                }
                return self.step_node(node);
            }
            if !self.step_inline_node(node) {
                return false;
            }
            index += 1;
        }
        true
    }

    /// Execute one inline node with its share of the attempt budget.
    fn step_inline_node(&mut self, node: &'a Node) -> bool {
        self.steps += 1;
        if self.steps > self.step_limit {
            self.exhausted = true;
            return false;
        }
        self.step_node(node)
    }

    /// Whether an alternative can match at the current position and direction.
    /// Only a leading literal char or string-free class can prove an immediate
    /// failure; any other leading node is treated as viable (never skipped).
    fn alternative_viable(&self, alt: &[Node]) -> bool {
        let first = if self.dir > 0 {
            alt.first()
        } else {
            alt.last()
        };
        let Some(node) = first else {
            return true;
        };
        match node {
            Node::Char { cp, fold } => {
                let Some((c, _)) = read_char_dir(&self.ctx, self.pos, self.dir) else {
                    return false;
                };
                let c = if *fold {
                    canonicalize(self.ctx.unicode, c)
                } else {
                    c
                };
                c == *cp
            }
            Node::Class(class) if class.strings.is_empty() => {
                let Some((c, _)) = read_char_dir(&self.ctx, self.pos, self.dir) else {
                    return false;
                };
                class_matches(&self.ctx, class, self.pos, c, self.dir)
            }
            _ => true,
        }
    }

    /// Execute one node: structural nodes push follow-up tasks; atomic nodes
    /// consume input and report success or failure.
    fn step_node(&mut self, node: &'a Node) -> bool {
        match node {
            Node::Empty => true,
            Node::Char { cp, fold } => match read_char_dir(&self.ctx, self.pos, self.dir) {
                Some((c, len)) => {
                    let c = if *fold {
                        canonicalize(self.ctx.unicode, c)
                    } else {
                        c
                    };
                    if c == *cp {
                        self.pos = advance(self.pos, self.dir, len);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            },
            Node::Any { dot_all } => match read_char_dir(&self.ctx, self.pos, self.dir) {
                Some((c, len)) if *dot_all || !unicode::is_line_terminator(c) => {
                    self.pos = advance(self.pos, self.dir, len);
                    true
                }
                _ => false,
            },
            Node::Start { multiline } => {
                self.pos == 0
                    || (*multiline
                        && self.pos > 0
                        && is_line_terminator_at(&self.ctx, self.pos - 1))
            }
            Node::End { multiline } => {
                let len = self.ctx.input.len();
                self.pos == len
                    || (*multiline && self.pos < len && is_line_terminator_at(&self.ctx, self.pos))
            }
            Node::WordBoundary { extra_folded } => {
                let before =
                    self.pos > 0 && is_word_char_at(&self.ctx, self.pos - 1, *extra_folded);
                let after = self.pos < self.ctx.input.len()
                    && is_word_char_at(&self.ctx, self.pos, *extra_folded);
                before != after
            }
            Node::NotWordBoundary { extra_folded } => {
                let before =
                    self.pos > 0 && is_word_char_at(&self.ctx, self.pos - 1, *extra_folded);
                let after = self.pos < self.ctx.input.len()
                    && is_word_char_at(&self.ctx, self.pos, *extra_folded);
                before == after
            }
            Node::Class(class) => {
                // A string member (`\q{…}`, spec ClassStringDisjunction)
                // consumes its full code-unit length, not one character.
                // The first matching string commits, and each later one
                // becomes a backtracking alternative (a class can match
                // several strings at one position, e.g. `[\q{a|ab}]` at
                // "ab"); the single-char membership test is the final
                // alternative. Negated classes never consume strings (the
                // complement of a set containing a string has no string
                // members).
                if !class.negated {
                    let mut committed: Option<usize> = None;
                    for string in &class.strings {
                        if string_at_dir(&self.ctx, self.pos, string, self.dir) {
                            let len = string_units(&self.ctx, string);
                            match committed {
                                None => committed = Some(len),
                                Some(_) => {
                                    self.push_choice(Task::ClassAdvance { len: as_u32(len) })
                                }
                            }
                        }
                    }
                    if let Some(len) = committed {
                        self.pos = advance(self.pos, self.dir, len);
                        return true;
                    }
                }
                match read_char_dir(&self.ctx, self.pos, self.dir) {
                    Some((c, len)) if class_matches(&self.ctx, class, self.pos, c, self.dir) => {
                        self.pos = advance(self.pos, self.dir, len);
                        true
                    }
                    _ => false,
                }
            }
            Node::Sequence(nodes) => self.run_sequence_from(nodes, 0),
            Node::Alternate(alts) => {
                let Some(first) = alts.iter().position(|alt| self.alternative_viable(alt)) else {
                    return false;
                };
                for alt in alts[first + 1..].iter().rev() {
                    if self.alternative_viable(alt) {
                        self.push_choice(Task::SeqElem(alt, 0));
                    }
                }
                // The old path pushed the first alternative as a task so the
                // run-loop head counted its dispatch step; count it here to
                // keep the budget accounting comparable.
                self.steps += 1;
                if self.steps > self.step_limit {
                    self.exhausted = true;
                    return false;
                }
                self.run_sequence_from(&alts[first], 0)
            }
            Node::Repeat { .. } => {
                let (_, _, _, _, greedy) = repeat_fields(node);
                let task = if greedy {
                    Task::GreedyRepeat {
                        repeat: node,
                        count: 0,
                    }
                } else {
                    Task::LazyRepeat {
                        repeat: node,
                        count: 0,
                    }
                };
                self.tasks.push(task);
                true
            }
            Node::Capture { index, node } => {
                let start = self.pos;
                if is_inline_node(node) {
                    // Inline bodies never read captures and never push tasks or
                    // choices, so the span can be committed immediately;
                    // backtracking rolls captures back to the mark before it.
                    if !self.step_node(node) {
                        return false;
                    }
                    self.caps
                        .set(*index, (start.min(self.pos), start.max(self.pos)));
                    true
                } else {
                    // Record the capture as empty before the body runs so a
                    // backreference inside it sees the (pos, pos) span (spec
                    // CaptureMatcher).
                    self.caps.set(*index, (start, start));
                    self.tasks.push(Task::CaptureClose {
                        index: as_u32(*index),
                        start,
                    });
                    self.step_node(node)
                }
            }
            Node::Backref { indices, fold } => {
                // A duplicate name resolves to the last of its groups that
                // participated (spec: the match of the last matching group).
                let chosen = indices
                    .iter()
                    .rev()
                    .find(|&&i| self.caps.values[i].is_some())
                    .copied();
                match chosen.and_then(|i| self.caps.values[i]) {
                    Some((s, e)) => {
                        let len = e - s;
                        let (window_start, window_end) = if self.dir > 0 {
                            (self.pos, self.pos + len)
                        } else {
                            (self.pos - len, self.pos)
                        };
                        if window_end > self.ctx.input.len() || window_start > window_end {
                            return false;
                        }
                        let captured = &self.ctx.input[s..e];
                        let window = &self.ctx.input[window_start..window_end];
                        if units_eq(&self.ctx, captured, window, *fold)
                            && !(self.ctx.unicode
                                && boundary_splits_pair(
                                    self.ctx.input,
                                    window_start,
                                    window_end,
                                    self.dir,
                                ))
                        {
                            self.pos = advance(self.pos, self.dir, len);
                            true
                        } else {
                            false
                        }
                    }
                    // A backreference to a group that has not participated
                    // matches the empty string (spec BackreferenceMatcher,
                    // `captures[cp]` undefined).
                    None => true,
                }
            }
            Node::Lookahead { negate, node } => self.assert_start(*negate, node, 1),
            Node::Lookbehind { negate, node } => self.assert_start(*negate, node, -1),
        }
    }

    /// Begin a lookaround: run the sub-match at `sub_dir`, committing to its
    /// first success (positive) or failing on it (negated).
    fn assert_start(&mut self, negate: bool, node: &'a Node, sub_dir: i32) -> bool {
        let mark = self.caps.mark();
        let cut = self.choices.len();
        let start = self.pos;
        // A guard choice catches the sub-match's failure: the negative
        // assertion turns it into success, the positive one propagates it.
        self.push_choice(Task::AssertFailed {
            negate,
            start,
            outer_dir: self.dir,
        });
        self.tasks.push(Task::AssertDone {
            negate,
            start,
            outer_dir: self.dir,
            mark: as_u32(mark),
            cut: as_u32(cut),
        });
        self.dir = sub_dir;
        self.step_node(node)
    }

    /// Pop the top choice point and restore its forward path; returns false
    /// when the choice stack is exhausted (total failure).
    fn backtrack(&mut self) -> bool {
        let Some(choice) = self.choices.pop() else {
            return false;
        };
        self.pos = choice.pos;
        self.caps.rollback(choice.mark as usize);
        // Reuse the task buffer (the continuation is shallow, so this rarely
        // allocates after the first restore). Copy the slot out before it is
        // released or handed off to a shrink re-arm; its top task is the
        // restored resume.
        let cont = choice.cont as usize;
        let saved = if cont < CONT_SLOTS_INLINE {
            &self.cont_inline[cont]
        } else {
            &self.cont_arena[cont - CONT_SLOTS_INLINE]
        };
        self.tasks.clear();
        self.tasks.extend_from_slice(saved);
        if matches!(self.tasks.as_slice().last(), Some(Task::FastShrink { .. })) {
            // Keep the slot: the restored tasks are its contents and the next
            // dispatch is the FastShrink re-arm, which patches the slot's top
            // task instead of freeing and re-copying it.
            debug_assert!(self.pending_cont_slot.is_none());
            self.pending_cont_slot = Some(cont);
        } else {
            self.cont_free.push(cont);
        }
        true
    }

    /// The simple-atom repeat fast path: a greedy repeat of a literal, dot,
    /// character class (without `\q` string members), or a linear sequence
    /// of them — possibly wrapped in captures — consumes iteratively, then
    /// records one choice per shrink level, all restoring the same
    /// continuation snapshot (which is stable while the repeat runs). This
    /// avoids a choice (and its continuation copy) per consumed character,
    /// which dominates on multi-megabyte inputs (the generated
    /// property-escape fixtures build ~2M-unit match strings).
    fn greedy_simple(
        &mut self,
        atom: &'a Node,
        owned: &'a [usize],
        min: u32,
        max: Option<u32>,
        count: u32,
    ) -> bool {
        let entry_pos = self.pos;
        self.caps.clear_owned(owned);
        let (slot, mut consumed) = self.alloc_fast_shrink(atom, owned, min, entry_pos);
        // Consume iteratively, recording each iteration's start position.
        let mut cur = self.pos;
        let mut cnt = count;
        while max.is_none_or(|m| cnt < m) {
            match self.simple_end(atom, cur) {
                Some(end) => {
                    consumed.push(cur);
                    cur = end;
                    cnt += 1;
                }
                None => break,
            }
        }
        self.pos = cur;
        if cnt < min {
            // The atom cannot satisfy the minimum from here. The atom's
            // consumption is deterministic, so this failure is position-only:
            // skip the repeat on any re-entry at this position.
            self.memo
                .insert((atom as *const Node as usize, entry_pos), ());
            self.release_fast_shrink_buf(slot, consumed);
            return false;
        }
        if cnt > min {
            // A single choice per shrink level, re-armed by `FastShrink`;
            // the continuation below the repeat is stable while it runs, so
            // one snapshot serves every shrink. The mark is taken before the
            // capture write so backtracking restores it.
            let base_mark = self.caps.mark();
            self.set_fast_captures(owned, &consumed, cur);
            {
                let state = &mut self.fast_shrink[slot];
                state.consumed = consumed;
                state.base_mark = base_mark;
            }
            self.push_choice_at(
                cur,
                base_mark,
                Task::FastShrink {
                    state: as_u32(slot),
                    level: cnt,
                },
            );
        } else {
            self.set_fast_captures(owned, &consumed, cur);
            self.release_fast_shrink_buf(slot, consumed);
        }
        // Continue with the continuation (the tasks below the repeat).
        true
    }

    /// The capture values visible to the continuation after a simple repeat:
    /// the last iteration's span, or None when the repeat matched zero
    /// iterations (spec RepeatMatcher).
    fn set_fast_captures(&mut self, owned: &[usize], consumed: &[usize], cur: usize) {
        if owned.is_empty() {
            return;
        }
        match consumed.last() {
            Some(&start) => {
                let span = (start.min(cur), start.max(cur));
                for &index in owned {
                    self.caps.set(index, span);
                }
            }
            None => {
                for &index in owned {
                    self.caps.reset(index);
                }
            }
        }
    }

    /// The endpoint a simple atom matches at `pos`, or None. Only called
    /// with atoms admitted by `simple_atom` (deterministic, consuming).
    #[inline]
    fn simple_end(&mut self, atom: &Node, pos: usize) -> Option<usize> {
        match atom {
            Node::Char { cp, fold } => {
                let (c, len) = read_char_dir(&self.ctx, pos, self.dir)?;
                let c = if *fold {
                    canonicalize(self.ctx.unicode, c)
                } else {
                    c
                };
                (c == *cp).then(|| advance(pos, self.dir, len))
            }
            Node::Any { dot_all } => {
                let (c, len) = read_char_dir(&self.ctx, pos, self.dir)?;
                (*dot_all || !unicode::is_line_terminator(c)).then(|| advance(pos, self.dir, len))
            }
            Node::Class(class) => {
                let (c, len) = read_char_dir(&self.ctx, pos, self.dir)?;
                class_matches(&self.ctx, class, pos, c, self.dir)
                    .then(|| advance(pos, self.dir, len))
            }
            Node::Sequence(nodes) => {
                let mut p = pos;
                for n in nodes {
                    p = self.simple_end(n, p)?;
                }
                Some(p)
            }
            _ => unreachable!("simple_atom admits only Char/Any/Class/linear sequences"),
        }
    }
}

/// Whether the pattern contains no backreferences anywhere. Without them the
/// continuation after a repeat never reads captures, so the repeat's failure
/// at a position is independent of the capture state backtracking left behind
/// — the prerequisite for memoizing "exhausted" per (atom, position).
/// Computed once at compile time and stored on the `Regex`.
pub(crate) fn is_backref_free(node: &Node) -> bool {
    match node {
        Node::Empty
        | Node::Char { .. }
        | Node::Any { .. }
        | Node::Start { .. }
        | Node::End { .. }
        | Node::WordBoundary { .. }
        | Node::NotWordBoundary { .. }
        | Node::Class(_) => true,
        Node::Sequence(nodes) => nodes.iter().all(is_backref_free),
        Node::Alternate(alts) => alts.iter().flatten().all(is_backref_free),
        Node::Repeat { node, .. }
        | Node::Capture { node, .. }
        | Node::Lookahead { node, .. }
        | Node::Lookbehind { node, .. } => is_backref_free(node),
        Node::Backref { .. } => false,
    }
}

/// The peeled atoms of the repeats eligible for the exhausted memo: repeats
/// whose enclosing repeats all have `min <= 1` (see `Matcher::memo_safe`).
/// Computed once at compile time and stored on the `Regex`.
pub(crate) fn memo_safe_atoms(node: &Node) -> std::collections::HashSet<usize> {
    fn walk(node: &Node, encl_min_ok: bool, out: &mut std::collections::HashSet<usize>) {
        match node {
            Node::Repeat { node, min, .. } => {
                if encl_min_ok && let Some(atom) = simple_atom(node) {
                    out.insert(atom as *const Node as usize);
                }
                walk(node, encl_min_ok && *min <= 1, out);
            }
            Node::Sequence(nodes) => {
                for n in nodes {
                    walk(n, encl_min_ok, out);
                }
            }
            Node::Alternate(alts) => {
                for alt in alts {
                    for n in alt {
                        walk(n, encl_min_ok, out);
                    }
                }
            }
            Node::Capture { node, .. }
            | Node::Lookahead { node, .. }
            | Node::Lookbehind { node, .. } => walk(node, encl_min_ok, out),
            _ => {}
        }
    }
    let mut out = std::collections::HashSet::new();
    walk(node, true, &mut out);
    out
}

/// The atom a greedy repeat can consume iteratively: a literal, dot, or
/// character class without `\q` string members, unwrapped through captures
/// and one-element sequences, or a non-empty linear sequence of such atoms.
/// String classes can match several alternatives at one position and anything
/// branching needs the general path.
fn simple_atom(node: &Node) -> Option<&Node> {
    match node {
        Node::Char { .. } | Node::Any { .. } => Some(node),
        Node::Class(class) if class.strings.is_empty() => Some(node),
        Node::Capture { node: inner, .. } => simple_atom(inner),
        Node::Sequence(nodes) if nodes.len() == 1 => simple_atom(&nodes[0]),
        Node::Sequence(nodes) if !nodes.is_empty() && nodes.iter().all(is_linear_atom) => {
            Some(node)
        }
        _ => None,
    }
}

/// A single atom with at most one match endpoint per position.
fn is_linear_atom(node: &Node) -> bool {
    matches!(node, Node::Char { .. } | Node::Any { .. })
        || matches!(node, Node::Class(class) if class.strings.is_empty())
}

/// Whether `step_node` runs the node without pushing tasks or choices, so the
/// sequence runner and the inline capture path can execute it directly.
#[inline]
fn is_inline_node(node: &Node) -> bool {
    match node {
        Node::Empty
        | Node::Char { .. }
        | Node::Any { .. }
        | Node::Start { .. }
        | Node::End { .. }
        | Node::WordBoundary { .. }
        | Node::NotWordBoundary { .. } => true,
        Node::Class(class) => class.strings.is_empty(),
        Node::Sequence(_) | Node::Capture { .. } => is_inline_compound(node),
        _ => false,
    }
}

/// Recursive cases of [`is_inline_node`], kept out of line so the shallow
/// predicate inlines at its call sites.
fn is_inline_compound(node: &Node) -> bool {
    match node {
        Node::Capture { node, .. } => is_inline_node(node),
        Node::Sequence(nodes) => nodes.iter().all(is_inline_node),
        _ => unreachable!("is_inline_compound called for a non-compound node"),
    }
}

/// The public entry: match the program at `start`, returning capture spans in
/// code units. A budget exhaustion is reported separately from a non-match.
pub(crate) fn exec_checked(
    re: &Regex,
    input: &[u16],
    start: usize,
) -> Result<Option<crate::Match>, crate::BudgetExceeded> {
    let mut matcher = Matcher::new(re, input);
    let end = matcher.match_at(start);
    if matcher.exhausted() {
        return Err(crate::BudgetExceeded);
    }
    let Some(end) = end else {
        return Ok(None);
    };
    matcher.caps.values[0] = Some((start, end));
    Ok(Some(matcher.caps.values))
}

pub(crate) fn exec(re: &Regex, input: &[u16], start: usize) -> Option<crate::Match> {
    exec_checked(re, input, start).ok().flatten()
}

/// The boolean half of `exec`: the match end only, from a matcher that keeps
/// no capture buffer (see `Matcher::new_boolean`).
pub(crate) fn exec_end_checked(
    re: &Regex,
    input: &[u16],
    start: usize,
) -> Result<Option<usize>, crate::BudgetExceeded> {
    let mut matcher = Matcher::new_boolean(re, input);
    let end = matcher.match_at(start);
    if matcher.exhausted() {
        return Err(crate::BudgetExceeded);
    }
    Ok(end)
}

pub(crate) fn exec_end(re: &Regex, input: &[u16], start: usize) -> Option<usize> {
    exec_end_checked(re, input, start).ok().flatten()
}

/// The outcome of one candidate-position attempt in [`search_positions`].
pub(crate) enum Attempt<R> {
    /// The attempt matched, yielding its result.
    Match(R),
    /// The position did not match; continue to the next candidate.
    Fail,
    /// The attempt exhausted its step budget; stop searching immediately.
    Exhausted,
}

/// The shared leftmost-search driver (spec RegExpBuiltinExec's
/// AdvanceStringIndex walk with the mandatory prefix and leading-char
/// prefilter): calls `attempt` at each candidate position the spec's loop
/// visits until one matches, or stops when an attempt reports
/// [`Attempt::Exhausted`].
#[inline]
pub(crate) fn search_positions<R>(
    re: &Regex,
    input: &[u16],
    start: usize,
    attempt: impl FnMut(usize) -> Attempt<R>,
) -> Option<(usize, R)> {
    match re.prefix.as_deref() {
        Some(prefix) => search_positions_inner::<R, true>(re, input, start, prefix, attempt),
        None => search_positions_inner::<R, false>(re, input, start, &[], attempt),
    }
}

/// `PREFIXED` is a compile-time flag so the common no-prefix loop keeps the
/// prefilter-only shape (one branch per skipped position matters when
/// scanning long inputs); both instantiations run the same loop body.
#[inline]
fn search_positions_inner<R, const PREFIXED: bool>(
    re: &Regex,
    input: &[u16],
    start: usize,
    prefix: &[u16],
    mut attempt: impl FnMut(usize) -> Attempt<R>,
) -> Option<(usize, R)> {
    let mut index = start;
    while index <= input.len() {
        if PREFIXED && index + prefix.len() <= input.len() {
            // Jump to the next occurrence of the mandatory prefix. Positions
            // without it cannot match; the caller still verifies the rest of
            // the pattern at the candidate. The prefix is all ASCII, so under
            // `/u` an occurrence can never start inside a surrogate pair, and
            // every candidate is a position the spec's loop would visit.
            // A miss ends the search; the post-loop exhaustion check in
            // `search_checked` / `search_end_checked` still runs on this stop.
            index = find_prefix(input, index, prefix)?;
        } else if let Some(set) = &re.prefilter
            && index < input.len()
            && !ranges_contain(set, input[index] as u32)
        {
            // Skip in lockstep with AdvanceStringIndex: under `/u` a skipped
            // position may be the low half of a surrogate pair that the
            // spec's loop never visits (matching there would be a spurious
            // result, e.g. `\udf06/u` on a surrogate pair).
            index = re.advance_string_index(input, index);
            continue;
        }
        match attempt(index) {
            Attempt::Match(result) => return Some((index, result)),
            Attempt::Exhausted => return None,
            Attempt::Fail => {}
        }
        if index >= input.len() {
            break;
        }
        index = re.advance_string_index(input, index);
    }
    None
}

/// The AST engine's search: the match start and end of the first position
/// that matches, stopping early when the matcher exhausts its step budget.
#[inline]
fn search_loop(
    matcher: &mut Matcher<'_, '_>,
    re: &Regex,
    input: &[u16],
    start: usize,
) -> Option<(usize, usize)> {
    search_positions(re, input, start, |index| match matcher.match_at(index) {
        Some(end) => Attempt::Match(end),
        None if matcher.exhausted() => Attempt::Exhausted,
        None => Attempt::Fail,
    })
}

/// Leftmost search with a leading-char prefilter and a single capture buffer
/// reused across position attempts (spec RegExpBuiltinExec's loop). Returns
/// the match and the index it started at.
pub(crate) fn search_checked(
    re: &Regex,
    input: &[u16],
    start: usize,
) -> Result<Option<(usize, crate::Match)>, crate::BudgetExceeded> {
    let mut matcher = Matcher::new(re, input);
    let found = search_loop(&mut matcher, re, input, start);
    if matcher.exhausted() {
        return Err(crate::BudgetExceeded);
    }
    let Some((index, end)) = found else {
        return Ok(None);
    };
    matcher.caps.values[0] = Some((index, end));
    Ok(Some((index, matcher.caps.values)))
}

pub(crate) fn search(re: &Regex, input: &[u16], start: usize) -> Option<(usize, crate::Match)> {
    search_checked(re, input, start).ok().flatten()
}

/// The boolean half of `search`: the match start and end only, from a matcher
/// that keeps no capture buffer.
pub(crate) fn search_end_checked(
    re: &Regex,
    input: &[u16],
    start: usize,
) -> Result<Option<(usize, usize)>, crate::BudgetExceeded> {
    let mut matcher = Matcher::new_boolean(re, input);
    let found = search_loop(&mut matcher, re, input, start);
    if matcher.exhausted() {
        return Err(crate::BudgetExceeded);
    }
    Ok(found)
}

pub(crate) fn search_end(re: &Regex, input: &[u16], start: usize) -> Option<(usize, usize)> {
    search_end_checked(re, input, start).ok().flatten()
}

/// Find the first occurrence of `prefix` in `input[from..]`, returning its
/// starting index. `prefix` is a non-empty ASCII literal; a plain first-unit
/// scan with a tail compare keeps the search branch-predictable.
pub(crate) fn find_prefix(input: &[u16], from: usize, prefix: &[u16]) -> Option<usize> {
    let n = prefix.len();
    if n == 0 || from > input.len() || input.len() - from < n {
        return None;
    }
    let first = prefix[0];
    let last = input.len() - n;
    let mut i = from;
    while i <= last {
        if input[i] == first {
            let mut j = 1;
            while j < n && input[i + j] == prefix[j] {
                j += 1;
            }
            if j == n {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Maximum length (in UTF-16 units) of the mandatory literal prefix extracted
/// by `search_prefix`; keeps the prefix search short and compile cheap.
const MAX_PREFIX_LEN: usize = 16;

/// The mandatory leading literal prefix of `program`, computed at compile
/// time: a contiguous sequence of at least two ASCII UTF-16 units that every
/// match must begin with, or None. Because the prefix nodes are mandatory
/// consuming literals, a pattern with a prefix can never match empty.
///
/// The units are ASCII (`cp < 0x80`) and non-folded, so an occurrence can
/// never land on a surrogate half under `/u` and `/u` and legacy input agree
/// on unit width.
pub(crate) fn search_prefix(program: &Node, _unicode: bool) -> Option<Vec<u16>> {
    let mut out = Vec::new();
    literal_walk(program, &mut out, MAX_PREFIX_LEN);
    if out.len() >= 2 { Some(out) } else { None }
}

/// Append the mandatory leading ASCII non-folded literal units of `node` to
/// `out`, up to `cap`. Returns `true` when the node's entire consumed input is
/// exactly those literals (transparent wrappers ignored), so a following
/// sequence element can continue the run; `false` when the run stopped (at
/// something that may consume more input, a folded or non-ASCII char, or the
/// cap).
fn literal_walk(node: &Node, out: &mut Vec<u16>, cap: usize) -> bool {
    if out.len() >= cap {
        return false;
    }
    match node {
        Node::Char { cp, fold } => {
            if *fold || *cp >= 0x80 {
                return false;
            }
            out.push(*cp as u16);
            true
        }
        Node::Sequence(nodes) => {
            for n in nodes {
                if !literal_walk(n, out, cap) || out.len() >= cap {
                    return false;
                }
            }
            true
        }
        Node::Capture { node, .. } => literal_walk(node, out, cap),
        // Zero-width assertions consume nothing, so the literals after them
        // are still contiguous with the match start.
        Node::Empty
        | Node::Start { .. }
        | Node::End { .. }
        | Node::WordBoundary { .. }
        | Node::NotWordBoundary { .. }
        | Node::Lookahead { .. }
        | Node::Lookbehind { .. } => true,
        Node::Repeat {
            node: inner,
            min,
            max,
            ..
        } => {
            if *min == 0 {
                return false;
            }
            let mut unit = Vec::new();
            let pure = literal_walk(inner, &mut unit, cap);
            if unit.is_empty() {
                return false;
            }
            if pure {
                // Every iteration consumes exactly `unit`, so `min` copies
                // are mandatory and contiguous. Only an exact repeat (min ==
                // max) ends after them; otherwise the repeat may consume more.
                let copies = (*min as usize).min(cap);
                for _ in 0..copies {
                    for &u in &unit {
                        if out.len() >= cap {
                            return false;
                        }
                        out.push(u);
                    }
                }
                return max.is_some_and(|m| m == *min) && out.len() < cap;
            }
            // The atom may consume more than its leading literals, so only
            // the first iteration's leading run is contiguous with the prefix.
            for &u in &unit {
                if out.len() >= cap {
                    return false;
                }
                out.push(u);
            }
            false
        }
        // Any, Class, Alternate, Backref, ... — do not descend into
        // alternation or classes: no single literal is mandatory.
        _ => false,
    }
}

/// A sound prefilter for the search loop: the UTF-16 units that any match
/// starting at a position must begin with, or None when the pattern can match
/// empty or its first consumed character is unconstrained. Computed once at
/// compile time and stored on the `Regex`. Positions whose first unit is not
/// in the set are skipped; false positives are fine (the matcher re-verifies),
/// false negatives would be bugs.
pub(crate) fn search_prefilter(program: &Node, unicode: bool) -> Option<Vec<(u32, u32)>> {
    let (can_match_empty, first_cps) = first_char_analysis(program, unicode);
    if can_match_empty {
        return None;
    }
    let cps = first_cps?;
    let mut units: Vec<(u32, u32)> = Vec::new();
    for &(a, b) in &cps {
        if a <= 0xFFFF {
            units.push((a, b.min(0xFFFF)));
        }
        if b > 0xFFFF {
            if !unicode {
                // A legacy-mode range beyond the BMP would make the unit set
                // incomplete; refuse the prefilter rather than skip wrongly.
                return None;
            }
            // Non-BMP code points start with their high surrogate.
            let lo = 0xD800 + ((a.max(0x10000) - 0x10000) >> 10);
            let hi = 0xD800 + ((b - 0x10000) >> 10);
            units.push((lo, hi));
        }
    }
    Some(merge_ranges(units))
}

/// (can_match_empty, first_chars): whether `node` can match the empty string,
/// and the set of code points its first consumed character can be when it
/// consumes (None = unconstrained). Both must be sound over-approximations:
/// `first_chars` is the prefilter's skip set, so a missing member would drop
/// a real match.
fn first_char_analysis(node: &Node, unicode: bool) -> (bool, Option<Vec<(u32, u32)>>) {
    let mut acc: Vec<(u32, u32)> = Vec::new();
    match first_char_analysis_into(node, unicode, &mut acc) {
        Some(can_match_empty) => {
            if can_match_empty && acc.is_empty() {
                (true, None)
            } else {
                (can_match_empty, Some(merge_ranges(acc)))
            }
        }
        None => (false, None),
    }
}

/// Accumulate `node`'s possible first code points into `acc`, returning
/// `Some(can_match_empty)`, or `None` when the first consumed code point is
/// unconstrained (or the folded-class member cap is exceeded). The caller
/// sorts and merges `acc` once at the end.
fn first_char_analysis_into(node: &Node, unicode: bool, acc: &mut Vec<(u32, u32)>) -> Option<bool> {
    match node {
        Node::Sequence(nodes) => first_char_analysis_seq_into(nodes, unicode, acc),
        Node::Alternate(alts) => {
            let mut any_empty = false;
            for alt in alts {
                any_empty |= first_char_analysis_seq_into(alt, unicode, acc)?;
            }
            Some(any_empty)
        }
        Node::Empty => Some(true),
        Node::Char { cp, fold } => {
            if *fold {
                // The parser pre-canonicalizes the pattern char, so the
                // leading set is its full fold class (the preimage of its
                // canonical form, e.g. `k`/`K`/U+212A under `/iu`).
                let class = fold_class(*cp, unicode);
                acc.extend_from_slice(&class);
            } else {
                acc.push((*cp, *cp));
            }
            Some(false)
        }
        Node::Any { .. } => None,
        // Zero-width assertions constrain nothing about the consumed input.
        Node::Start { .. }
        | Node::End { .. }
        | Node::WordBoundary { .. }
        | Node::NotWordBoundary { .. } => Some(true),
        Node::Class(class) => {
            if class.negated || !class.strings.is_empty() {
                None
            } else if class.fold {
                match &class.predicate {
                    // A folded predicate's preimage needs the full code-point
                    // enumeration per compile; keep it bounded by refusing.
                    Some(_) => None,
                    None => {
                        // The stored ranges are already forward-folded; the
                        // leading set of a folded class is the preimage of
                        // those canonicals, so union each member's class.
                        let mut members = 0usize;
                        for &(s, e) in &class.ranges {
                            members += (e - s + 1) as usize;
                            // Bound the per-member lookups so a huge class
                            // (e.g. a folded complement) does not slow
                            // compile; refusing keeps the search correct.
                            if members > 4096 {
                                return None;
                            }
                            for cp in s..=e {
                                let class = fold_class(cp, unicode);
                                acc.extend_from_slice(&class);
                            }
                        }
                        Some(false)
                    }
                }
            } else {
                match &class.predicate {
                    Some(pred) => {
                        let ranges = predicate_ranges(pred);
                        // A predicate covering the whole space skips nothing;
                        // treat it as unconstrained.
                        if ranges.len() == 1 && ranges[0] == (0, 0x10FFFF) {
                            None
                        } else {
                            acc.extend_from_slice(&ranges);
                            Some(false)
                        }
                    }
                    None => {
                        acc.extend_from_slice(&class.ranges);
                        Some(false)
                    }
                }
            }
        }
        Node::Repeat { node, min, .. } => {
            let atom_empty = first_char_analysis_into(node, unicode, acc)?;
            // A zero-minimum repeat can always match empty; a positive one
            // matches empty exactly when its atom can.
            Some(if *min == 0 { true } else { atom_empty })
        }
        Node::Capture { node, .. } => first_char_analysis_into(node, unicode, acc),
        Node::Backref { .. } => None,
        Node::Lookahead { .. } | Node::Lookbehind { .. } => Some(true),
    }
}

/// The sequence half of `first_char_analysis`, shared by `Sequence` nodes and
/// the bare alternatives of `Alternate`.
fn first_char_analysis_seq_into(
    nodes: &[Node],
    unicode: bool,
    acc: &mut Vec<(u32, u32)>,
) -> Option<bool> {
    for n in nodes {
        // Zero-width, unconstrained terms are transparent to the first
        // consumed character.
        if matches!(
            n,
            Node::Empty
                | Node::Start { .. }
                | Node::End { .. }
                | Node::WordBoundary { .. }
                | Node::NotWordBoundary { .. }
                | Node::Lookahead { .. }
                | Node::Lookbehind { .. }
        ) {
            continue;
        }
        let can_empty = first_char_analysis_into(n, unicode, acc)?;
        if !can_empty {
            return Some(false);
        }
    }
    Some(true)
}

/// A position advanced by `len` input elements in the match direction.
fn advance(pos: usize, dir: i32, len: usize) -> usize {
    if dir > 0 { pos + len } else { pos - len }
}

/// Whether the class accepts code point `cp`, ignoring its `\q{…}` string
/// alternatives. This is the membership half of `class_matches`; the VM
/// declines classes that have string members, so it can share this rule and
/// stay in lockstep with the AST engine.
pub(crate) fn class_membership(class: &CharClass, cp: u32, unicode: bool) -> bool {
    let cc = if class.fold {
        canonicalize(unicode, cp)
    } else {
        cp
    };
    let in_set = match &class.predicate {
        Some(pred) => match predicate_matches_primitive(pred, cc) {
            Some(hit) => hit,
            None => ranges_contain(&predicate_ranges(pred), cc),
        },
        None => ranges_contain(&class.ranges, cc),
    };
    in_set != class.negated
}

/// Read one input character at `pos` in the given mode (a full code point
/// under `/u`, one code unit otherwise), for the VM's character steps.
pub(crate) fn read_char_at(input: &[u16], pos: usize, unicode: bool) -> Option<(u32, usize)> {
    read_char(&Ctx { input, unicode }, pos)
}

/// Whether the class matches the character at `pos` (given `c` = that char);
/// `pos` is the character's start (forward) or end (backward) offset.
fn class_matches(ctx: &Ctx<'_>, class: &CharClass, pos: usize, c: u32, dir: i32) -> bool {
    let cc = if class.fold {
        canonicalize(ctx.unicode, c)
    } else {
        c
    };
    let in_set = match &class.predicate {
        // Digits/Word/Space are cheap inline checks. The property predicates
        // (General_Category, Script, Script_Extensions, binary properties)
        // match against the process-cached per-predicate code-point ranges
        // (built once per predicate) instead of a per-character property
        // table lookup — the property-escape fixtures run \p{…} over
        // ~2.1M-char strings, so the name lookup per character dominates.
        Some(pred) => match predicate_matches_primitive(pred, cc) {
            Some(hit) => hit,
            None => ranges_contain(&predicate_ranges(pred), cc),
        },
        None => ranges_contain(&class.ranges, cc),
    } || class
        .strings
        .iter()
        .any(|s| string_at_dir(ctx, pos, s, dir));
    in_set != class.negated
}

/// A `\q{…}` string atom: the code points adjacent to `pos` equal the string,
/// in the match direction.
fn string_at_dir(ctx: &Ctx<'_>, pos: usize, string: &[u32], dir: i32) -> bool {
    if dir > 0 {
        string_at(ctx, pos, string)
    } else {
        string_at_back(ctx, pos, string)
    }
}

/// The code-unit length of a `\q{…}` string at match time: a non-BMP code
/// point is two UTF-16 units in unicode mode, one in legacy mode (strings
/// only arise under `/v`, which is unicode, but keep the legacy path total).
fn string_units(ctx: &Ctx<'_>, string: &[u32]) -> usize {
    if ctx.unicode {
        string
            .iter()
            .map(|&cp| if cp > 0xFFFF { 2 } else { 1 })
            .sum()
    } else {
        string.len()
    }
}

/// A `\q{…}` string atom matching leftward: the code points ending at `pos`.
fn string_at_back(ctx: &Ctx<'_>, pos: usize, string: &[u32]) -> bool {
    let mut index = pos;
    for &want in string.iter().rev() {
        match read_char_back(ctx, index) {
            Some((c, len)) if c == want => index -= len,
            _ => return false,
        }
    }
    true
}

/// A `\q{…}` string atom: the code points at `pos` equal the string.
fn string_at(ctx: &Ctx<'_>, pos: usize, string: &[u32]) -> bool {
    let mut index = pos;
    for &want in string {
        match read_char(ctx, index) {
            Some((c, len)) if c == want => index += len,
            _ => return false,
        }
    }
    true
}

/// Read one input character in the match direction: the character at `pos`
/// (forward) or the one ending at `pos` (backward).
fn read_char_dir(ctx: &Ctx<'_>, pos: usize, dir: i32) -> Option<(u32, usize)> {
    if dir > 0 {
        read_char(ctx, pos)
    } else {
        read_char_back(ctx, pos)
    }
}

/// Read one input character at `pos`: a code unit in legacy mode, a full code
/// point in unicode mode.
fn read_char(ctx: &Ctx<'_>, pos: usize) -> Option<(u32, usize)> {
    if ctx.unicode {
        let (cp, _, count) = crate::crux_code_point_at(ctx.input, pos);
        if count == 0 { None } else { Some((cp, count)) }
    } else {
        ctx.input.get(pos).map(|&u| (u as u32, 1))
    }
}

/// Read one input character ending at `pos` (the previous character, for
/// backward matching).
fn read_char_back(ctx: &Ctx<'_>, pos: usize) -> Option<(u32, usize)> {
    if pos == 0 {
        return None;
    }
    let u = ctx.input[pos - 1];
    if ctx.unicode
        && (0xDC00..=0xDFFF).contains(&u)
        && pos >= 2
        && (0xD800..=0xDBFF).contains(&ctx.input[pos - 2])
    {
        let hi = ctx.input[pos - 2] as u32;
        return Some((0x10000 + ((hi - 0xD800) << 10) + (u as u32 - 0xDC00), 2));
    }
    Some((u as u32, 1))
}

fn is_line_terminator_at(ctx: &Ctx<'_>, pos: usize) -> bool {
    match read_char(ctx, pos) {
        Some((c, _)) => unicode::is_line_terminator(c),
        None => false,
    }
}

/// IsWordChar (spec 22.2.3.3): WordCharacters membership of the raw char.
fn is_word_char_at(ctx: &Ctx<'_>, pos: usize, extra_folded: bool) -> bool {
    match read_char(ctx, pos) {
        Some((c, _)) => {
            unicode::is_ascii_word_char(c)
                || (extra_folded && unicode::is_ascii_word_char(canonicalize(true, c)))
        }
        None => false,
    }
}

fn is_lead_surrogate(u: u16) -> bool {
    (0xD800..=0xDBFF).contains(&u)
}

fn is_trail_surrogate(u: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&u)
}

/// In unicode mode a backreference must match whole code points: a match whose
/// boundary falls inside a surrogate pair is rejected (spec 22.2.2.7.2). A
/// forward match fails when its last unit is a lead surrogate followed by a
/// trail surrogate in the input; a backward match fails when its first unit is
/// a trail surrogate preceded by a lead surrogate.
fn boundary_splits_pair(input: &[u16], start: usize, end: usize, dir: i32) -> bool {
    if end <= start {
        // An empty backreference consumes no unit, so it cannot split a pair.
        return false;
    }
    if dir > 0 {
        end < input.len() && is_lead_surrogate(input[end - 1]) && is_trail_surrogate(input[end])
    } else {
        start > 0 && is_trail_surrogate(input[start]) && is_lead_surrogate(input[start - 1])
    }
}

/// Compare two equal-length unit windows, canonicalizing under ignore-case.
fn units_eq(ctx: &Ctx<'_>, a: &[u16], b: &[u16], fold: bool) -> bool {
    if !fold {
        return a == b;
    }
    for (x, y) in a.iter().zip(b.iter()) {
        if canonicalize(ctx.unicode, *x as u32) != canonicalize(ctx.unicode, *y as u32) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fold_tables_match_the_unicode_functions() {
        for cp in 0u32..128 {
            assert_eq!(
                ASCII_FOLD_UNICODE[cp as usize],
                unicode::simple_case_fold(cp),
                "unicode ASCII fold for {cp:#X}"
            );
            assert_eq!(
                ASCII_FOLD_LEGACY[cp as usize],
                unicode::non_unicode_canonicalize(cp),
                "legacy ASCII fold for {cp:#X}"
            );
        }
    }

    #[test]
    fn generated_fold_tables_match_a_runtime_scan() {
        // `build.rs` writes the tables by scanning the code point space; this
        // recomputes that scan and compares every entry, so a stale table (or
        // a divergent copy of the range compression) cannot ship. A stale or
        // missing member would let the prefilter skip a real match.
        for unicode in [false, true] {
            let mut preimage: std::collections::HashMap<u32, Vec<u32>> =
                std::collections::HashMap::new();
            for cp in 0u32..=0x10FFFF {
                let canonical = canonicalize(unicode, cp);
                if canonical != cp {
                    preimage.entry(canonical).or_default().push(cp);
                }
            }
            for (canonical, mut members) in preimage {
                members.push(canonical);
                assert_eq!(
                    fold_class(canonical, unicode).into_owned(),
                    ranges_of(&members),
                    "mode unicode={unicode}, canonical={canonical:#X}"
                );
            }
            // A code point no other code point folds to is its own singleton.
            assert_eq!(
                fold_class(0x1F600, unicode).into_owned(),
                vec![(0x1F600, 0x1F600)]
            );
        }
    }

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn flags(text: &str) -> crate::Flags {
        crate::Flags::parse(&units(text)).unwrap()
    }

    /// Whether any class still carries a property predicate (one that would
    /// resolve through the global cache at match time).
    fn has_unresolved_property_predicate(node: &Node) -> bool {
        match node {
            Node::Class(class) => matches!(
                class.predicate.as_ref(),
                Some(
                    Predicate::GeneralCategory(_)
                        | Predicate::Script(_)
                        | Predicate::ScriptExtensions(_)
                        | Predicate::Binary(_)
                )
            ),
            Node::Sequence(nodes) => nodes.iter().any(has_unresolved_property_predicate),
            Node::Alternate(alts) => alts.iter().flatten().any(has_unresolved_property_predicate),
            Node::Repeat { node, .. }
            | Node::Capture { node, .. }
            | Node::Lookahead { node, .. }
            | Node::Lookbehind { node, .. } => has_unresolved_property_predicate(node),
            _ => false,
        }
    }

    #[test]
    fn property_predicates_never_hit_the_cache_at_match_time() {
        type Case<'a> = (&'a str, &'a str, &'a [(&'a str, Option<(usize, usize)>)]);
        let cases: &[Case] = &[
            (
                "\\p{L}+",
                "u",
                &[
                    ("abc", Some((0, 3))),
                    ("123", None),
                    ("a1", Some((0, 1))),
                    ("", None),
                ],
            ),
            (
                "\\P{N}",
                "u",
                &[("a", Some((0, 1))), ("5", None), ("!5a", Some((0, 1)))],
            ),
            (
                "[\\p{L}\\p{N}]+",
                "u",
                &[("a1", Some((0, 2))), ("!!", None), ("x", Some((0, 1)))],
            ),
        ];
        watch_predicate_ranges_lookups(true);
        for (pattern, flag_text, inputs) in cases {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                !has_unresolved_property_predicate(&re.program),
                "/{pattern}/{flag_text} kept a property predicate after compile"
            );
            let vm_program = crate::vm::compile_program(&re.program)
                .unwrap_or_else(|| panic!("/{pattern}/{flag_text} declined by the VM"));
            let lookups_before = predicate_ranges_lookups();
            for (input_text, expected) in *inputs {
                let input = units(input_text);
                assert_eq!(
                    search_end(&re, &input, 0),
                    *expected,
                    "AST search_end /{pattern}/{flag_text} on {input_text:?}"
                );
                assert_eq!(
                    crate::vm::search_end(&re, &vm_program, &input, 0),
                    *expected,
                    "VM search_end /{pattern}/{flag_text} on {input_text:?}"
                );
                assert_eq!(
                    re.search_end_at(&input, 0),
                    *expected,
                    "dispatch search_end_at /{pattern}/{flag_text} on {input_text:?}"
                );
                assert_eq!(
                    exec(&re, &input, 0).and_then(|m| m[0]),
                    *expected,
                    "AST exec /{pattern}/{flag_text} on {input_text:?}"
                );
                assert_eq!(
                    crate::vm::exec(&re, &vm_program, &input, 0).and_then(|m| m[0]),
                    *expected,
                    "VM exec /{pattern}/{flag_text} on {input_text:?}"
                );
                assert_eq!(
                    re.exec_at(&input, 0).and_then(|m| m[0]),
                    *expected,
                    "dispatch exec_at /{pattern}/{flag_text} on {input_text:?}"
                );
            }
            assert_eq!(
                predicate_ranges_lookups(),
                lookups_before,
                "matching /{pattern}/{flag_text} touched the predicate cache"
            );
        }
        watch_predicate_ranges_lookups(false);
    }

    #[test]
    fn search_prefix_extracts_mandatory_ascii_literals() {
        let prefix = |pattern: &str, flag_text: &str| -> Option<String> {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            re.prefix.map(|p| String::from_utf16(&p).unwrap())
        };
        assert_eq!(prefix("abc", "").as_deref(), Some("abc"));
        assert_eq!(prefix("abc...", "").as_deref(), Some("abc"));
        assert_eq!(prefix("abc.*", "").as_deref(), Some("abc"));
        // Zero-width assertions are transparent; `b+` contributes one `b`.
        assert_eq!(prefix("^ab+c", "").as_deref(), Some("ab"));
        assert_eq!(prefix("\\bab", "").as_deref(), Some("ab"));
        assert_eq!(prefix("(?=ab)ab", "").as_deref(), Some("ab"));
        // Captures are transparent to the literal run.
        assert_eq!(prefix("(ab)cd", "").as_deref(), Some("abcd"));
        assert_eq!(prefix("x(?=y)yz", "").as_deref(), Some("xyz"));
        // An exact repeat contributes every copy and the run continues; an
        // inexact one stops after its mandatory copies.
        assert_eq!(prefix("a{3}b", "").as_deref(), Some("aaab"));
        assert_eq!(prefix("ab{2,5}cd", "").as_deref(), Some("abb"));
        assert_eq!(prefix("(?:ab){3}x", "").as_deref(), Some("abababx"));
        // The cap bounds the extracted prefix.
        assert_eq!(
            prefix("abcdefghijklmnopqrstuvwxyz", "").as_deref(),
            Some("abcdefghijklmnop")
        );
        // A non-ASCII or folded char stops the run.
        assert_eq!(prefix("ab\u{e9}cd", "").as_deref(), Some("ab"));
        assert_eq!(prefix("\u{e9}ab", ""), None);
        assert_eq!(prefix("ab", "i"), None);
        assert_eq!(prefix("(?i:a)bc", ""), None);

        // Refusals: too short, optional, alternation, class, unconstrained.
        for pattern in [
            "a",
            "a?bc",
            "a*bc",
            "(abc|xyz)",
            "\\dab",
            ".ab",
            "[a]bc",
            "(a)\\1b",
            "a",
        ] {
            assert_eq!(
                prefix(pattern, ""),
                None,
                "/{pattern}/ should have no prefix"
            );
        }
        assert_eq!(prefix("xyab{0}cd", "").as_deref(), Some("xya"));
        assert_eq!(prefix("x(?:a.)+b", "").as_deref(), Some("xa"));
    }

    #[test]
    fn find_prefix_scans_from_offset() {
        let input = units("xxabcab");
        assert_eq!(find_prefix(&input, 0, &units("abc")), Some(2));
        assert_eq!(find_prefix(&input, 3, &units("abc")), None);
        assert_eq!(find_prefix(&input, 2, &units("ab")), Some(2));
        assert_eq!(find_prefix(&input, 5, &units("ab")), Some(5));
        assert_eq!(find_prefix(&input, 6, &units("ab")), None);
        assert_eq!(find_prefix(&input, 7, &units("ab")), None);
        assert_eq!(find_prefix(&input, 0, &units("zz")), None);
        assert_eq!(find_prefix(&[], 0, &units("ab")), None);
    }

    #[test]
    fn search_positions_drives_the_shared_search_loop() {
        // Prefix present: the loop jumps straight to each occurrence.
        let re = crate::compile(&units("abc"), flags("")).unwrap();
        assert_eq!(re.prefix.as_deref(), Some(&units("abc")[..]));
        let input = units("xxabcxx");
        let mut attempts = Vec::new();
        assert_eq!(
            search_positions(&re, &input, 0, |index| {
                attempts.push(index);
                Attempt::Match(index + 3)
            }),
            Some((2, 5))
        );
        assert_eq!(attempts, vec![2]);

        // Prefix miss ends the search without any attempt.
        let input = units("xxxx");
        attempts.clear();
        let result: Option<(usize, usize)> = search_positions(&re, &input, 0, |index| {
            attempts.push(index);
            Attempt::Match(index)
        });
        assert_eq!(result, None);
        assert!(attempts.is_empty());

        // Prefix occurring late still jumps straight to it.
        let input = units("xxabc");
        attempts.clear();
        assert_eq!(
            search_positions(&re, &input, 0, |index| {
                attempts.push(index);
                Attempt::Match(index + 3)
            }),
            Some((2, 5))
        );
        assert_eq!(attempts, vec![2]);

        // Input shorter than the prefix falls back to the leading-unit
        // prefilter; the loop still visits the spec positions and ends.
        let input = units("ab");
        attempts.clear();
        let result: Option<(usize, usize)> = search_positions(&re, &input, 0, |index| {
            attempts.push(index);
            Attempt::Fail
        });
        assert_eq!(result, None);
        assert_eq!(attempts, vec![0, 2]);

        // No prefix: under `/u` the prefilter skip advances by whole code
        // points, so the low half of a surrogate pair is never attempted.
        let re = crate::compile(&units("\\udf06"), flags("u")).unwrap();
        assert!(re.prefix.is_none());
        assert!(re.prefilter.is_some());
        let input: Vec<u16> = vec![0xD834, 0xDF06];
        attempts.clear();
        let result: Option<(usize, ())> = search_positions(&re, &input, 0, |index| {
            attempts.push(index);
            Attempt::Fail
        });
        assert_eq!(result, None);
        assert_eq!(attempts, vec![2]);

        // Every position failing reaches the end-of-input attempt and breaks.
        let re = crate::compile(&units("a"), flags("")).unwrap();
        let input = units("aaaa");
        attempts.clear();
        let result: Option<(usize, ())> = search_positions(&re, &input, 0, |index| {
            attempts.push(index);
            Attempt::Fail
        });
        assert_eq!(result, None);
        assert_eq!(attempts, vec![0, 1, 2, 3, 4]);

        // `Attempt::Exhausted` stops immediately, before any later candidate.
        let re = crate::compile(&units("a"), flags("")).unwrap();
        let input = units("aaaa");
        attempts.clear();
        let result: Option<(usize, ())> = search_positions(&re, &input, 0, |index| {
            attempts.push(index);
            Attempt::Exhausted
        });
        assert_eq!(result, None);
        assert_eq!(attempts, vec![0]);

        // `start` past the end never attempts anything.
        let re = crate::compile(&units("a"), flags("")).unwrap();
        let input = units("abc");
        let result: Option<(usize, ())> =
            search_positions(&re, &input, 5, |_| panic!("attempt past the end of input"));
        assert_eq!(result, None);
    }

    #[test]
    fn prefix_search_agrees_with_ast_and_vm_around_surrogates() {
        // Pattern, flags, input, expected (start, end).
        type Case<'a> = (&'a str, &'a str, &'a str, Option<(usize, usize)>);
        let cases: &[Case] = &[
            ("ab", "u", "\u{1F600}\u{1F600}ab", Some((4, 6))),
            ("ab", "u", "\u{1F600}a\u{1F600}ab", Some((5, 7))),
            ("ab", "", "\u{1F600}\u{1F600}ab", Some((4, 6))),
            ("abc", "u", "ab\u{1F600}abc", Some((4, 7))),
            ("abc", "u", "\u{1F600}ab\u{1F600}", None),
            ("^ab", "mu", "x\n\u{1F600}\nab", Some((5, 7))),
            ("^ab", "m", "x\nab\nab", Some((2, 4))),
            ("\\bab", "m", "xab ab", Some((4, 6))),
            ("abc", "u", "\u{1F600}\u{1F600}", None),
        ];
        for &(pattern, flag_text, input_text, expected) in cases {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            let input = units(input_text);
            let program = crate::vm::compile_program(&re.program)
                .unwrap_or_else(|| panic!("/{pattern}/{flag_text} declined by the VM"));
            assert_eq!(
                crate::engine::search_end(&re, &input, 0),
                expected,
                "AST search_end /{pattern}/{flag_text} on {input_text:?}"
            );
            assert_eq!(
                crate::vm::search_end(&re, &program, &input, 0),
                expected,
                "VM search_end /{pattern}/{flag_text} on {input_text:?}"
            );
            assert_eq!(
                re.search_end_at(&input, 0),
                expected,
                "dispatch search_end_at /{pattern}/{flag_text} on {input_text:?}"
            );
            let expected_match = expected.map(|(i, _)| i);
            assert_eq!(
                crate::engine::search(&re, &input, 0).map(|(i, _)| i),
                expected_match,
                "AST search /{pattern}/{flag_text} on {input_text:?}"
            );
            assert_eq!(
                crate::vm::search(&re, &program, &input, 0).map(|(i, _)| i),
                expected_match,
                "VM search /{pattern}/{flag_text} on {input_text:?}"
            );
            assert_eq!(
                re.search_at(&input, 0).map(|(i, _)| i),
                expected_match,
                "dispatch search_at /{pattern}/{flag_text} on {input_text:?}"
            );
        }
    }

    #[test]
    fn predicate_table_ranges_match_slow_scan() {
        let predicates = [
            Predicate::GeneralCategory("Lu"),
            Predicate::GeneralCategory("LC"),
            Predicate::GeneralCategory("L"),
            Predicate::GeneralCategory("Nd"),
            Predicate::GeneralCategory("C"),
            Predicate::GeneralCategory("Cn"),
            Predicate::Script("Canadian_Aboriginal"),
            Predicate::ScriptExtensions("Greek"),
            Predicate::Binary("Alphabetic"),
            Predicate::Binary("White_Space"),
            Predicate::Binary("ASCII"),
        ];
        for pred in &predicates {
            let table = predicate_table_ranges(pred)
                .unwrap_or_else(|| panic!("{pred:?} has no derived table"));
            assert_eq!(scan_predicate(pred, false, false), table.to_vec());
            let check = |cp: u32| {
                assert_eq!(
                    ranges_contain(table, cp),
                    pred_effective(pred, false, false, cp),
                    "{pred:?} membership mismatch at {cp:#X}"
                );
            };
            if cfg!(debug_assertions) {
                // Debug: every table range boundary ±1, a sample of every gap,
                // ASCII, and a fixed-stride sample keep the test fast; the
                // release branch below checks every code point.
                let mut next = 0u32;
                for &(s, e) in table {
                    for cp in [s.saturating_sub(1), s, e, e.saturating_add(1)] {
                        check(cp.min(0x10FFFF));
                    }
                    if next < s {
                        for cp in [next, next + (s - 1 - next) / 2, s - 1] {
                            check(cp);
                        }
                    }
                    next = e.saturating_add(1);
                }
                if next <= 0x10FFFF {
                    check(next);
                    check(0x10FFFF);
                }
                for cp in 0u32..0x80 {
                    check(cp);
                }
                for cp in [0xD7FF, 0xD800, 0xDFFF, 0xE000, 0xFFFF, 0x10000] {
                    check(cp);
                }
                let mut cp = 0u32;
                while cp <= 0x10FFFF {
                    check(cp);
                    cp += 4099;
                }
            } else {
                for cp in 0u32..=0x10FFFF {
                    check(cp);
                }
            }
        }
    }

    #[test]
    fn folded_predicate_tables_match_the_slow_scan() {
        let predicates = [
            Predicate::GeneralCategory("Lu"),
            Predicate::GeneralCategory("LC"),
            Predicate::Digits,
            Predicate::Word,
            Predicate::ScriptExtensions("Greek"),
            Predicate::Binary("Alphabetic"),
        ];
        for pred in &predicates {
            for unicode in [false, true] {
                assert_eq!(
                    scan_predicate(pred, true, unicode),
                    scan_predicate_slow(pred, true, unicode),
                    "{pred:?} fold unicode={unicode}"
                );
            }
        }
    }

    #[test]
    fn primitive_predicate_ranges_match_the_slow_scan() {
        let predicates = [Predicate::Digits, Predicate::Word, Predicate::Space];
        for pred in &predicates {
            for fold in [false, true] {
                for unicode in [false, true] {
                    let fast = scan_predicate(pred, fold, unicode);
                    let slow = scan_predicate_slow(pred, fold, unicode);
                    assert_eq!(
                        fast, slow,
                        "{pred:?} fold={fold} unicode={unicode} range mismatch"
                    );
                    if cfg!(debug_assertions) {
                        // Debug: the range lists agree, so check a stride
                        // sample of the membership view without a 1.1M-cp
                        // per-mode loop; the release branch below is
                        // exhaustive.
                        let mut cp = 0u32;
                        while cp <= 0x10FFFF {
                            assert_eq!(
                                ranges_contain(&fast, cp),
                                ranges_contain(&slow, cp),
                                "{pred:?} fold={fold} unicode={unicode} at {cp:#X}"
                            );
                            cp += 4099;
                        }
                    } else {
                        for cp in 0u32..=0x10FFFF {
                            assert_eq!(
                                ranges_contain(&fast, cp),
                                ranges_contain(&slow, cp),
                                "{pred:?} fold={fold} unicode={unicode} at {cp:#X}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn word_fold_unicode_includes_the_fold_preimage() {
        let fast = scan_predicate(&Predicate::Word, true, true);
        // `\w` + `/iu` is the preimage of the ASCII word characters under
        // simple case folding: U+212A (Kelvin sign) folds to `k` and U+017F
        // (long s) folds to `s`, so both join the class even though a plain
        // base ∪ canonicalize(base) fold would miss them.
        assert_eq!(canonicalize(true, 0x212A), 0x006B);
        assert_eq!(canonicalize(true, 0x017F), 0x0073);
        assert!(ranges_contain(&fast, 0x212A));
        assert!(ranges_contain(&fast, 0x017F));
        for cp in [
            0x212A, 0x017F, 0x0130, 0x00B5, 0x0178, 0x004B, 0x006B, 0x005F, 0x0030, 0x212B, 0x1E9E,
            0xFF21,
        ] {
            assert_eq!(
                ranges_contain(&fast, cp),
                pred_effective(&Predicate::Word, true, true, cp),
                "Word /iu membership at U+{cp:04X}"
            );
        }
    }

    #[test]
    fn choice_continuation_slots_are_pooled_and_released() {
        type Case<'a> = (&'a str, &'a str, &'a str, Option<(usize, usize)>);
        let cases: &[Case] = &[
            ("(a+)+b", "", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", None),
            ("a*a*a*a*b", "", "aaaaaaaaaaaaaaaa!", None),
            // A positive lookahead inside a repeat truncates its sub-match's
            // choice points (and releases their slots) on every iteration,
            // including sub-matches with alternation or greedy-simple shrink
            // choices.
            ("(?:(?=(?:a|b)+)[ab])+z", "", "abababz", Some((0, 7))),
            ("(?:(?=(?:a|b)+)[ab])+z", "", "abababab", None),
            ("(?:(?=a+)a)+b", "", "aaaaab", Some((0, 6))),
            ("(?:(?=a+)a)+b", "", "aaaaac", None),
            // The truncation must release only the lookahead's choices and
            // keep the enclosing `a*` choice below `cut` alive.
            ("a*(?=(?:b|c)+)b+c", "", "aabbbc", Some((0, 6))),
            // Greedy-simple shrink chains: the re-arm reuses the pending
            // slot, and the early `min` exit releases it.
            ("a*b", "", "aaa", None),
            ("a{2,}b", "", "aaa", None),
            ("a*a", "", "aaa", Some((0, 3))),
            (".*foo", "", "xxxxxxxxxxxxxxxxxxxx", None),
        ];
        for &(pattern, flag_text, input_text, expected) in cases {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            let input = units(input_text);
            let ctx = format!("/{pattern}/{flag_text} on {input_text:?}");
            assert_eq!(
                exec(&re, &input, 0).and_then(|m| m[0]),
                expected,
                "AST exec {ctx}"
            );
            assert_eq!(
                exec_end(&re, &input, 0),
                expected.map(|(_, end)| end),
                "AST exec_end {ctx}"
            );
            assert_eq!(search_end(&re, &input, 0), expected, "AST search_end {ctx}");
            assert_eq!(
                re.search_end_at(&input, 0),
                expected,
                "dispatch search_end_at {ctx}"
            );
            assert_eq!(
                re.exec_at(&input, 0).and_then(|m| m[0]),
                expected,
                "dispatch exec_at {ctx}"
            );
            if let Some(program) = crate::vm::compile_program(&re.program) {
                assert_eq!(
                    crate::vm::exec(&re, &program, &input, 0).and_then(|m| m[0]),
                    expected,
                    "VM exec {ctx}"
                );
                assert_eq!(
                    crate::vm::search_end(&re, &program, &input, 0),
                    expected,
                    "VM search_end {ctx}"
                );
            }
            // Stress one reused Matcher across repeated attempts: every slot
            // must be live or free exactly once after each attempt, and the
            // pool must not grow once its high-water mark is reached.
            let mut matcher = Matcher::new(&re, &input);
            let mut slot_count = None;
            for round in 0..64 {
                assert_eq!(
                    matcher.match_at(0),
                    expected.map(|(_, end)| end),
                    "reused matcher round {round} {ctx}"
                );
                matcher.assert_cont_slots_consistent();
                let len = matcher.cont_slots;
                if let Some(expected_len) = slot_count {
                    assert_eq!(len, expected_len, "slot pool grew on retry {ctx}");
                } else {
                    slot_count = Some(len);
                }
            }
            assert!(
                matcher.cont_slots > 0,
                "case should exercise continuation slots: {ctx}"
            );
        }

        // Prove the shrink chains actually take the pending-slot reuse path
        // (rather than the defensive snapshot fallback) and that both exits
        // leave the invariant intact.
        FAST_SHRINK_SLOT_REUSES.with(|count| count.set(0));
        for &(pattern, input_text, expected_end) in &[
            ("a*b", "aaa", None),
            ("a{2,}b", "aaa", None),
            ("a*a", "aaa", Some(3)),
            (".*foo", "xxxxxxxxxxxxxxxxxxxx", None),
        ] {
            let re = crate::compile(&units(pattern), flags("")).unwrap();
            let input = units(input_text);
            let mut matcher = Matcher::new(&re, &input);
            assert_eq!(matcher.match_at(0), expected_end, "shrink /{pattern}/");
            matcher.assert_cont_slots_consistent();
            matcher.assert_fast_shrink_consistent();
        }
        assert!(
            FAST_SHRINK_SLOT_REUSES.with(|count| count.get()) > 0,
            "shrink chain never reused a pending continuation slot"
        );

        // A budget stop between the backtrack and the FastShrink dispatch can
        // leave a pending slot set. Sweeping small step limits finds such a
        // stop; the invariant must accept the pending slot and the next
        // attempt must release it before replaying.
        let re = crate::compile(&units("a*b"), flags("")).unwrap();
        let input = units("aaaa");
        let mut saw_pending_on_exit = false;
        for limit in 1..=200u64 {
            let mut matcher = Matcher::new(&re, &input);
            matcher.step_limit = limit;
            assert_eq!(matcher.match_at(0), None);
            matcher.assert_cont_slots_consistent();
            matcher.assert_fast_shrink_consistent();
            saw_pending_on_exit |= matcher.pending_cont_slot.is_some();
            matcher.step_limit = 5_000_000;
            assert_eq!(matcher.match_at(0), None);
            matcher.assert_cont_slots_consistent();
            matcher.assert_fast_shrink_consistent();
            assert!(matcher.pending_cont_slot.is_none());
            assert_eq!(
                matcher.fast_shrink.len(),
                1,
                "fast-shrink pool grew on retry at limit {limit}"
            );
        }
        assert!(
            saw_pending_on_exit,
            "budget sweep never stopped between backtrack and FastShrink"
        );
    }

    #[test]
    fn sequence_runner_matches_literals_mixed_nodes_and_lookbehind() {
        type Case<'a> = (
            &'a str,
            &'a str,
            &'a str,
            usize,
            Option<Vec<Option<(usize, usize)>>>,
        );
        let cases: &[Case] = &[
            // Literal-heavy sequence: every element is inline.
            ("abcdefgh", "", "abcdefgh", 0, Some(vec![Some((0, 8))])),
            ("abcdefgh", "", "abcxefgh", 0, None),
            // Mixed inline and structural elements: captures, repeats,
            // classes, and nested sequences.
            (
                "(a+)(b[c-e]*)d",
                "",
                "aaabcccd",
                0,
                Some(vec![Some((0, 8)), Some((0, 3)), Some((3, 7))]),
            ),
            (
                "(?:ab(?:cd)?)+e",
                "",
                "abcdabe",
                0,
                Some(vec![Some((0, 7))]),
            ),
            // Ignore-case and Unicode modes.
            ("(ab)+c", "i", "xx", 0, None),
            (
                "(ab)+c",
                "i",
                "ABabc",
                0,
                Some(vec![Some((0, 5)), Some((2, 4))]),
            ),
            (
                "a\u{1F600}b",
                "u",
                "a\u{1F600}b",
                0,
                Some(vec![Some((0, 4))]),
            ),
            // Reverse direction: the lookbehind body runs right-to-left.
            ("(?<=abc)d", "", "abcd", 3, Some(vec![Some((3, 4))])),
            ("(?<!abc)d", "", "abcd", 3, None),
        ];
        for &(pattern, flag_text, input_text, start, ref expected) in cases {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            let input = units(input_text);
            assert_eq!(
                exec(&re, &input, start),
                *expected,
                "/{pattern}/{flag_text} on {input_text:?} at {start}"
            );
        }
    }

    #[test]
    fn sequence_runner_runs_inline_nodes_without_tasks_and_stops_on_budget() {
        let re = crate::compile(&units("abc"), flags("")).unwrap();
        let input = units("abc");
        let Node::Sequence(nodes) = &re.program else {
            panic!("abc should compile to a sequence");
        };
        let mut matcher = Matcher::new(&re, &input);
        matcher.tasks.clear();
        assert!(matcher.dispatch(Task::SeqElem(nodes, 0)));
        assert_eq!(matcher.pos, 3);
        assert_eq!(matcher.tasks.len(), 0, "inline elements pushed tasks");
        assert!(matcher.choices.as_slice().is_empty());

        // A budget stop inside the inline loop ends the attempt immediately
        // and reports exhaustion.
        let mut matcher = Matcher::new(&re, &input);
        matcher.step_limit = 2;
        assert_eq!(matcher.match_at(0), None);
        assert!(matcher.exhausted());
    }

    #[test]
    fn sequence_runner_skips_trailing_continuation_tasks() {
        // A trailing structural element leaves no SeqElem continuation: only
        // the structural node's own follow-up task remains.
        let re = crate::compile(&units("ba*"), flags("")).unwrap();
        let input = units("baaa");
        let Node::Sequence(nodes) = &re.program else {
            panic!("ba* should compile to a sequence");
        };
        let mut matcher = Matcher::new(&re, &input);
        matcher.tasks.clear();
        assert!(matcher.dispatch(Task::SeqElem(nodes, 0)));
        assert_eq!(matcher.pos, 1);
        let tasks = matcher.tasks.as_slice();
        assert_eq!(tasks.len(), 1, "trailing structural element left a task");
        assert!(matches!(tasks[0], Task::GreedyRepeat { .. }));

        // A top-level Sequence([Char, structural Capture]) enters through
        // step_node without pushing a SeqElem(0) or trailing SeqElem.
        let re = crate::compile(&units("x(a+)"), flags("")).unwrap();
        let input = units("xaa");
        let mut matcher = Matcher::new(&re, &input);
        matcher.tasks.clear();
        assert!(matcher.step_node(&re.program));
        assert_eq!(matcher.pos, 1);
        let tasks = matcher.tasks.as_slice();
        assert_eq!(tasks.len(), 2);
        assert!(matches!(
            tasks[0],
            Task::CaptureClose { index: 1, start: 1 }
        ));
        assert!(matches!(tasks[1], Task::GreedyRepeat { .. }));
    }

    #[test]
    fn alternation_filters_nonviable_leading_atoms() {
        type Case<'a> = (
            &'a str,
            &'a str,
            &'a str,
            Option<Vec<Option<(usize, usize)>>>,
        );
        let cases: &[Case] = &[
            (
                "(ab|bc|cd)",
                "",
                "ab",
                Some(vec![Some((0, 2)), Some((0, 2))]),
            ),
            (
                "(ab|bc|cd)",
                "",
                "cd",
                Some(vec![Some((0, 2)), Some((0, 2))]),
            ),
            (
                "([a-c]x|dx|y)",
                "",
                "ax",
                Some(vec![Some((0, 2)), Some((0, 2))]),
            ),
            (
                "([a-c]x|dx|y)",
                "",
                "dx",
                Some(vec![Some((0, 2)), Some((0, 2))]),
            ),
            (
                "([a-c]x|dx|y)",
                "",
                "y",
                Some(vec![Some((0, 1)), Some((0, 1))]),
            ),
            ("([a-c]x|dx|y)", "", "zx", None),
            ("([a-c]x|dx|y)", "", "d", None),
            ("(ab|CD)", "i", "cd", Some(vec![Some((0, 2)), Some((0, 2))])),
            ("(k|x)", "i", "K", Some(vec![Some((0, 1)), Some((0, 1))])),
            ("(k|x)", "i", "x", Some(vec![Some((0, 1)), Some((0, 1))])),
            ("(^a|b)", "", "b", Some(vec![Some((0, 1)), Some((0, 1))])),
            ("(a?|b)", "", "", Some(vec![Some((0, 0)), Some((0, 0))])),
            ("(a?|b)", "", "c", Some(vec![Some((0, 0)), Some((0, 0))])),
            (
                "((a)|b)",
                "",
                "b",
                Some(vec![Some((0, 1)), Some((0, 1)), None]),
            ),
            ("(\\ba|b)", "", "b", Some(vec![Some((0, 1)), Some((0, 1))])),
            ("(|a)", "", "a", Some(vec![Some((0, 0)), Some((0, 0))])),
            (
                "(\u{1F600}|a)",
                "u",
                "\u{1F600}",
                Some(vec![Some((0, 2)), Some((0, 2))]),
            ),
        ];
        for &(pattern, flag_text, input_text, ref expected) in cases {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            let input = units(input_text);
            assert_eq!(
                exec(&re, &input, 0),
                *expected,
                "/{pattern}/{flag_text} on {input_text:?}"
            );
        }

        // Search skips nonviable alternatives at a later starting position.
        let re = crate::compile(&units("(ab|bc|cd)"), flags("")).unwrap();
        assert_eq!(search_end(&re, &units("xcd"), 0), Some((1, 3)));

        // The filter drops choices for nonviable leading atoms and runs the
        // first viable alternative directly.
        let re = crate::compile(&units("ab|bc|cd"), flags("")).unwrap();
        let input = units("cd");
        let mut matcher = Matcher::new(&re, &input);
        matcher.tasks.clear();
        assert!(matcher.step_node(&re.program));
        assert_eq!(matcher.pos, 2);
        assert_eq!(matcher.tasks.len(), 0);
        assert!(
            matcher.choices.as_slice().is_empty(),
            "nonviable alternatives pushed choices"
        );

        // Reverse direction: the leading (first-executed) node is alt.last().
        let re = crate::compile(&units("(?<=(ab|cd))$"), flags("")).unwrap();
        assert_eq!(
            exec(&re, &units("cd"), 2),
            Some(vec![Some((2, 2)), Some((0, 2))])
        );
        assert_eq!(
            exec(&re, &units("ab"), 2),
            Some(vec![Some((2, 2)), Some((0, 2))])
        );
        assert_eq!(exec(&re, &units("xb"), 2), None);
        let re = crate::compile(&units("(?<=(\u{1F600}|a))$"), flags("u")).unwrap();
        assert_eq!(
            exec(&re, &units("\u{1F600}"), 2),
            Some(vec![Some((2, 2)), Some((0, 2))])
        );
    }

    #[test]
    fn inline_capture_bodies_run_without_tasks() {
        fn dispatch_seq(
            pattern: &str,
            input_text: &str,
            expected_pos: usize,
            groups: &[(usize, Option<(usize, usize)>)],
        ) {
            let re = crate::compile(&units(pattern), flags("")).unwrap();
            let input = units(input_text);
            let Node::Sequence(nodes) = &re.program else {
                panic!("{pattern} should compile to a sequence");
            };
            let mut matcher = Matcher::new(&re, &input);
            matcher.tasks.clear();
            assert!(matcher.dispatch(Task::SeqElem(nodes, 0)), "{pattern}");
            assert_eq!(matcher.pos, expected_pos, "{pattern}");
            assert_eq!(
                matcher.tasks.len(),
                0,
                "inline capture pushed tasks: {pattern}"
            );
            assert!(
                matcher.choices.as_slice().is_empty(),
                "inline capture pushed choices: {pattern}"
            );
            for &(index, span) in groups {
                assert_eq!(matcher.caps.values[index], span, "{pattern}");
            }
        }
        dispatch_seq("(ab)c", "abc", 3, &[(1, Some((0, 2)))]);
        dispatch_seq("((a))b", "ab", 2, &[(1, Some((0, 1))), (2, Some((0, 1)))]);

        type Case<'a> = (&'a str, &'a str, Option<Vec<Option<(usize, usize)>>>);
        let cases: &[Case] = &[
            ("(ab)c", "abc", Some(vec![Some((0, 3)), Some((0, 2))])),
            (
                "((a))b",
                "ab",
                Some(vec![Some((0, 2)), Some((0, 1)), Some((0, 1))]),
            ),
            // Reverse direction: the lookbehind body runs right-to-left.
            ("(?<=(ab))c", "abc", Some(vec![Some((2, 3)), Some((0, 2))])),
            ("(ab)c", "abx", None),
        ];
        for &(pattern, input_text, ref expected) in cases {
            let re = crate::compile(&units(pattern), flags("")).unwrap();
            let input = units(input_text);
            let start = if pattern.starts_with("(?<=") { 2 } else { 0 };
            assert_eq!(
                exec(&re, &input, start),
                *expected,
                "/{pattern}/ on {input_text:?} at {start}"
            );
        }
        let re = crate::compile(&units("(ab)c"), flags("")).unwrap();
        let input = units("abc");
        let mut matcher = Matcher::new(&re, &input);
        assert_eq!(matcher.match_at(0), Some(3));
        assert_eq!(matcher.caps.values[1], Some((0, 2)));
        assert_eq!(matcher.tasks.len(), 0);
        assert!(matcher.choices.as_slice().is_empty());
    }

    #[test]
    fn structural_capture_bodies_backtrack_and_preserve_spans() {
        type Case<'a> = (&'a str, &'a str, Option<Vec<Option<(usize, usize)>>>);
        let cases: &[Case] = &[
            ("(a+)b", "aaab", Some(vec![Some((0, 4)), Some((0, 3))])),
            (
                "(a+)(a+)b",
                "aaab",
                Some(vec![Some((0, 4)), Some((0, 2)), Some((2, 3))]),
            ),
            ("(a|bc)d", "bcd", Some(vec![Some((0, 3)), Some((0, 2))])),
            ("(a|ab)c", "abc", Some(vec![Some((0, 3)), Some((0, 2))])),
            (
                "((a+))b",
                "aaab",
                Some(vec![Some((0, 4)), Some((0, 3)), Some((0, 3))]),
            ),
            ("(a+)b", "aaac", None),
            // A backreference inside a structural capture body sees the
            // pre-set empty capture (spec CaptureMatcher).
            ("(a\\1)", "a", Some(vec![Some((0, 1)), Some((0, 1))])),
            ("(\\1a)", "a", Some(vec![Some((0, 1)), Some((0, 1))])),
        ];
        for &(pattern, input_text, ref expected) in cases {
            let re = crate::compile(&units(pattern), flags("")).unwrap();
            let input = units(input_text);
            assert_eq!(
                exec(&re, &input, 0),
                *expected,
                "/{pattern}/ on {input_text:?}"
            );
        }
    }

    #[test]
    fn first_char_analysis_matches_the_reference_sets() {
        fn first(pattern: &str, flag_text: &str) -> (bool, Option<Vec<(u32, u32)>>) {
            let re = crate::compile(&units(pattern), flags(flag_text)).unwrap();
            first_char_analysis(&re.program, flags(flag_text).has_unicode())
        }
        // Optional: `a?b` -> {a, b}, adjacent so merged into one range.
        assert_eq!(first("a?b", ""), (false, Some(vec![(0x61, 0x62)])));
        // Alternation: `(ab|cd)` -> {a, c}.
        assert_eq!(
            first("(ab|cd)", ""),
            (false, Some(vec![(0x61, 0x61), (0x63, 0x63)]))
        );
        // Folded class with many members: `[a-z0-9_]+` under `/i` keeps every
        // fold preimage and merges into four ranges.
        assert_eq!(
            first("[a-z0-9_]+", "i"),
            (
                false,
                Some(vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A),])
            )
        );
        // A folded Unicode property class exceeds the 4096-member cap and
        // must refuse the prefilter rather than truncate it.
        assert_eq!(first("\\p{L}+", "iu"), (false, None));
        // The compiled prefilter carries the same sets.
        assert_eq!(
            crate::compile(&units("a?b"), flags("")).unwrap().prefilter,
            Some(vec![(0x61, 0x62)])
        );
        assert_eq!(
            crate::compile(&units("[a-z0-9_]+"), flags("i"))
                .unwrap()
                .prefilter,
            Some(vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)])
        );
        assert_eq!(
            crate::compile(&units("\\p{L}+"), flags("iu"))
                .unwrap()
                .prefilter,
            None
        );
    }

    #[test]
    fn task_and_choice_layout_is_pinned() {
        // The task stack is pushed/popped on every AST node step; keep the
        // per-entry frame from silently growing back after the repeat-task and
        // FastShrink-state shrink.
        fn assert_copy<T: Copy>() {}
        assert_copy::<Task<'static>>();
        assert_copy::<Choice>();
        assert!(std::mem::size_of::<Task<'static>>() <= 24);
        assert!(std::mem::size_of::<Option<Task<'static>>>() <= 24);
        assert!(std::mem::size_of::<Choice>() <= 16);
        assert!(std::mem::size_of::<SmallStack<Task<'static>, TASK_STACK_INLINE>>() <= 224);
        // Task is 24 bytes / Choice is 16 bytes: 8*24 + len + spill vec, and
        // 4*16 + len + spill vec respectively.
        assert!(std::mem::size_of::<SmallStack<Choice, CHOICE_STACK_INLINE>>() <= 96);
    }

    #[test]
    fn fast_shrink_state_is_shared_across_rearms() {
        let re = crate::compile(&units("a*b"), flags("")).unwrap();
        let Node::Sequence(parts) = &re.program else {
            panic!("a*b should compile to a sequence");
        };
        let repeat = &parts[0];
        let (inner, owned, min, max, _) = repeat_fields(repeat);
        let simple = simple_atom(inner).unwrap();
        let input = units("aaa");
        let mut matcher = Matcher::new(&re, &input);
        assert!(matcher.greedy_simple(simple, owned, min, max, 0));
        assert_eq!(matcher.pos, 3);
        let choice = matcher.choices.as_slice().last().expect("shrink choice");
        assert_eq!(choice.pos, 3);
        let cont_slot = choice.cont;
        let Some(Task::FastShrink { state, level }) = matcher.cont_top_task(cont_slot as usize)
        else {
            panic!("greedy_simple did not arm a FastShrink task");
        };
        assert_eq!(level, 3);
        assert_eq!(matcher.fast_shrink.len(), 1);
        let shrink = &matcher.fast_shrink[state as usize];
        assert_eq!(shrink.consumed, [0, 1, 2]);
        assert_eq!(shrink.entry_pos, 0);
        assert_eq!(shrink.min, 0);
        assert_eq!(shrink.base_mark, 0);
        assert!(std::ptr::eq(shrink.atom, simple));

        // Backtracking restores the FastShrink task at the top of the task
        // stack; dispatching it shrinks to level 2 and re-arms a choice whose
        // continuation buffer carries the patched top task in the same slot.
        assert!(matcher.backtrack());
        matcher.assert_fast_shrink_consistent();
        assert!(matches!(
            matcher.tasks.as_slice().last(),
            Some(Task::FastShrink { .. })
        ));
        let task = matcher.tasks.pop().expect("restored FastShrink task");
        assert!(matcher.dispatch(task));
        assert_eq!(matcher.pos, 2);
        let choice = matcher.choices.as_slice().last().expect("shrink re-arm");
        assert_eq!(choice.pos, 2);
        assert_eq!(choice.cont, cont_slot);
        let Some(Task::FastShrink {
            state: next_state,
            level: next_level,
        }) = matcher.cont_top_task(choice.cont as usize)
        else {
            panic!("re-arm did not produce a FastShrink task");
        };
        assert_eq!(next_state, state);
        assert_eq!(next_level, 2);
        let next_shrink = &matcher.fast_shrink[next_state as usize];
        assert_eq!(next_shrink.consumed, [0, 1, 2]);
        assert_eq!(next_shrink.entry_pos, 0);
        assert_eq!(next_shrink.min, 0);
        assert_eq!(next_shrink.base_mark, 0);
        assert!(std::ptr::eq(next_shrink.atom, simple));
        matcher.assert_cont_slots_consistent();
        matcher.assert_fast_shrink_consistent();
    }

    #[test]
    fn fast_shrink_slots_are_reused_across_matches() {
        let re = crate::compile(&units("a*"), flags("")).unwrap();
        let input = units("aaa");
        let mut matcher = Matcher::new(&re, &input);
        for round in 0..16 {
            assert_eq!(matcher.match_at(0), Some(3), "round {round}");
            matcher.assert_cont_slots_consistent();
            matcher.assert_fast_shrink_consistent();
            assert_eq!(
                matcher.fast_shrink.len(),
                1,
                "fast-shrink pool grew on round {round}"
            );
        }
    }

    #[test]
    fn truncating_choices_releases_fast_shrink_slots() {
        let re = crate::compile(&units("(?:(?=a+)a)+"), flags("")).unwrap();
        let input = units("aaaa");
        let mut matcher = Matcher::new(&re, &input);
        assert_eq!(matcher.match_at(0), Some(4));
        matcher.assert_cont_slots_consistent();
        matcher.assert_fast_shrink_consistent();
        assert_eq!(
            matcher.fast_shrink.len(),
            1,
            "lookahead truncation leaked shrink states"
        );
    }

    #[test]
    fn choice_resume_tasks_restore_from_continuation_buffers() {
        // The alternation's second alternative is a SeqElem resume stored at
        // the top of the continuation slot; backtracking from `a` restores it
        // and matches `ab`.
        let re = crate::compile(&units("(a|ab)c"), flags("")).unwrap();
        let input = units("abc");
        let mut matcher = Matcher::new(&re, &input);
        assert_eq!(matcher.match_at(0), Some(3));
        assert_eq!(matcher.caps.values[1], Some((0, 2)));
        matcher.assert_cont_slots_consistent();
        matcher.assert_fast_shrink_consistent();
    }
}
