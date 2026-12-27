//! A Pike VM over a flat instruction program, for the backreference-free
//! subset of the grammar.
//!
//! The AST engine (`engine.rs`) is a backtracking walk with an explicit choice
//! stack; each choice snapshots the continuation with an `Rc` copy. This
//! module compiles the same `Node` tree to a [`Inst`] program once and runs a
//! simultaneous-thread (Pike) VM over it: a choice point becomes a `pc`, and
//! the whole match is linear in the input length times the program length.
//!
//! # Supported subset
//!
//! Literals, `.`, character classes without `\q{…}` string members,
//! concatenation, alternation, the greedy and lazy quantifiers, `^`/`$`
//! (with and without `m`), `\b`/`\B`, and capturing groups. Captures use
//! per-thread save slots; a repeated atom's captures are cleared at the start
//! of every iteration (spec RepeatMatcher).
//!
//! One repetition shape is declined even though it is otherwise supported: an
//! optional iteration whose body can match empty. The spec rejects an empty
//! iteration once the minimum is satisfied, which can force the body to find a
//! different, non-empty match (e.g. a lazy inner repeat expands). An unrolled
//! NFA cannot observe "this iteration consumed nothing", so it would report a
//! shorter match. A fully mandatory repeat over a nullable body is fine (its
//! empty iterations count toward the minimum) and is compiled.
//!
//! # Declined (the caller keeps the AST matcher)
//!
//! Backreferences, lookahead, lookbehind, and classes with `\q{…}` string
//! members: [`compile_program`] returns `None` and the entry points fall back
//! to `engine`. A pattern the VM cannot match exactly is never run here.
//!
//! # Semantics
//!
//! Threads are kept in backtracking priority order (first alternative first,
//! greedy repeats prefer another iteration, lazy repeats prefer the exit). At
//! each position the highest-priority thread that reaches `Match` wins; lower
//! priority threads are dropped, while higher-priority threads keep running
//! and may override it at a later position. This reproduces the AST engine's
//! leftmost-first result, including capture spans.

use crate::engine::{canonicalize, class_membership, find_prefix, ranges_contain, read_char_at};
use crate::small_stack::SmallStack;
use crate::{Node, Regex};

/// One instruction of the compiled program.
#[derive(Debug, Clone)]
pub(crate) enum Inst {
    /// Consume one input character equal to `cp` (canonicalized under `fold`).
    Char { cp: u32, fold: bool },
    /// Consume one input character that is not a line terminator unless
    /// `dot_all`.
    Any { dot_all: bool },
    /// Consume one input character accepted by the class.
    Class(crate::CharClass),
    /// `^` — a zero-width start anchor.
    Start { multiline: bool },
    /// `$` — a zero-width end anchor.
    End { multiline: bool },
    /// `\b` — a zero-width word boundary.
    WordBoundary { extra_folded: bool },
    /// `\B` — a zero-width non-boundary.
    NotWordBoundary { extra_folded: bool },
    /// Prefer `first`, fall back to `second` (both are pcs). The ordering is
    /// how backtracking priority is encoded.
    Split { first: usize, second: usize },
    /// Unconditional jump.
    Jmp(usize),
    /// Save the current position into a capture slot.
    Save(usize),
    /// Clear a capture slot to "did not participate".
    Clear(usize),
    /// The program accepted; the match ends at the current position.
    Match,
}

/// Target lower-casing; this cap keeps a bounded-repeat unroll from growing
/// without bound. A pattern above it falls back to the AST matcher.
const MAX_INSTS: usize = 100_000;

/// A simple linear repeat body longer than this keeps the general VM path:
/// the scan fast path tracks atom boundaries in a fixed stack array.
const MAX_SCAN_ATOMS: usize = 16;

/// Value stored in a capture slot that did not participate.
const NONE: u32 = u32::MAX;

/// Capture offsets are stored as `u32` with [`NONE`] reserved, so inputs at or
/// above this length stay on the AST engine.
pub(crate) const MAX_INPUT: usize = u32::MAX as usize;

/// Inline capture capacity (four capturing groups); patterns with more groups
/// fall back to a boxed slice.
const INLINE_SLOTS: usize = 8;

/// A compiled VM program: either a general instruction list or a whole-program
/// simple-repeat scan plan.
#[derive(Debug)]
pub(crate) struct Program {
    insts: Vec<Inst>,
    scan: Option<ScanPlan>,
}

/// Compile `node` to a [`Program`], or `None` when it uses a construct the VM
/// does not implement (backreference, lookaround, or a `\q{…}` string class)
/// or the unroll would exceed [`MAX_INSTS`].
pub(crate) fn compile_program(node: &Node) -> Option<Program> {
    if let Some(scan) = compile_scan_program(node) {
        return Some(Program {
            insts: Vec::new(),
            scan: Some(scan),
        });
    }
    let mut compiler = Compiler {
        insts: Vec::new(),
        declined: false,
    };
    compiler.compile(node)?;
    compiler.emit(Inst::Match)?;
    if compiler.declined {
        return None;
    }
    Some(Program {
        insts: compiler.insts,
        scan: None,
    })
}

/// Capture slots stored inline for the common group counts, with a boxed
/// fallback for patterns with many groups. A fresh buffer starts lazy
/// ([`Caps::Zero`]) so a thread that never executes a `Save` allocates
/// nothing, even for a pattern with more than [`INLINE_SLOTS`] slots.
#[derive(Debug, Clone)]
enum Caps {
    Empty,
    Zero(usize),
    Inline([u32; INLINE_SLOTS]),
    Heap(Box<[u32]>),
}

impl Caps {
    fn new(n_slots: usize) -> Self {
        if n_slots == 0 {
            Caps::Empty
        } else {
            Caps::Zero(n_slots)
        }
    }

    fn set(&mut self, slot: usize, value: u32) {
        match self {
            Caps::Empty => {}
            Caps::Zero(n_slots) => {
                let n_slots = *n_slots;
                if slot >= n_slots {
                    return;
                }
                let mut materialized = if n_slots <= INLINE_SLOTS {
                    Caps::Inline([NONE; INLINE_SLOTS])
                } else {
                    Caps::Heap(vec![NONE; n_slots].into_boxed_slice())
                };
                materialized.set(slot, value);
                *self = materialized;
            }
            Caps::Inline(slots) => {
                if let Some(entry) = slots.get_mut(slot) {
                    *entry = value;
                }
            }
            Caps::Heap(slots) => {
                if let Some(entry) = slots.get_mut(slot) {
                    *entry = value;
                }
            }
        }
    }

    fn clear(&mut self, slot: usize) {
        match self {
            // A lazy buffer already reads every in-range slot as `NONE`.
            Caps::Empty | Caps::Zero(_) => {}
            Caps::Inline(slots) => {
                if let Some(entry) = slots.get_mut(slot) {
                    *entry = NONE;
                }
            }
            Caps::Heap(slots) => {
                if let Some(entry) = slots.get_mut(slot) {
                    *entry = NONE;
                }
            }
        }
    }

    fn get(&self, slot: usize) -> Option<usize> {
        let value = match self {
            Caps::Empty | Caps::Zero(_) => NONE,
            Caps::Inline(slots) => slots.get(slot).copied().unwrap_or(NONE),
            Caps::Heap(slots) => slots.get(slot).copied().unwrap_or(NONE),
        };
        (value != NONE).then_some(value as usize)
    }

    /// Clone the slots for a thread continuation, or produce [`Caps::Empty`]
    /// on the boolean lane where slot values are never observed.
    fn clone_lane(&self, need_captures: bool) -> Self {
        if need_captures {
            self.clone()
        } else {
            Caps::Empty
        }
    }
}

/// A zero-width operation around the simple-repeat scan.
#[derive(Debug)]
enum EpsOp {
    Save(usize),
    Start { multiline: bool },
    End { multiline: bool },
    WordBoundary { extra_folded: bool },
    NotWordBoundary { extra_folded: bool },
}

impl EpsOp {
    fn apply(&self, caps: &mut Caps, pos: usize, input: &[u16], unicode: bool) -> bool {
        match self {
            EpsOp::Save(slot) => {
                caps.set(*slot, pos as u32);
                true
            }
            EpsOp::Start { multiline } => {
                pos == 0
                    || (*multiline && pos > 0 && is_line_terminator_at(input, unicode, pos - 1))
            }
            EpsOp::End { multiline } => {
                pos == input.len()
                    || (*multiline
                        && pos < input.len()
                        && is_line_terminator_at(input, unicode, pos))
            }
            EpsOp::WordBoundary { extra_folded } => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                before != after
            }
            EpsOp::NotWordBoundary { extra_folded } => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                before == after
            }
        }
    }
}

fn apply_ops(ops: &[EpsOp], caps: &mut Caps, pos: usize, input: &[u16], unicode: bool) -> bool {
    for op in ops {
        if !op.apply(caps, pos, input, unicode) {
            return false;
        }
    }
    true
}

/// One consuming atom in a simple linear repeat body.
#[derive(Debug)]
enum ScanAtom {
    Char { cp: u32, fold: bool },
    Any { dot_all: bool },
    Class(crate::CharClass),
}

impl ScanAtom {
    fn matches(&self, c: u32, unicode: bool) -> bool {
        match self {
            ScanAtom::Char { cp, fold } => {
                let c = if *fold { canonicalize(unicode, c) } else { c };
                c == *cp
            }
            ScanAtom::Any { dot_all } => *dot_all || !unicode::is_line_terminator(c),
            ScanAtom::Class(class) => class_membership(class, c, unicode),
        }
    }

    fn end_at(&self, input: &[u16], pos: usize, unicode: bool) -> Option<usize> {
        let (c, len) = read_char_at(input, pos, unicode)?;
        if self.matches(c, unicode) {
            Some(pos + len)
        } else {
            None
        }
    }
}

/// A capture group inside a simple linear repeat body, expressed as atom
/// boundary indices within one iteration.
#[derive(Debug)]
struct ScanCapture {
    index: usize,
    start_atom: usize,
    end_atom: usize,
}

/// A whole-program fast path: epsilon operations, one unbounded linear repeat,
/// epsilon operations, then `Match`.
#[derive(Debug)]
struct ScanPlan {
    prefix: Vec<EpsOp>,
    suffix: Vec<EpsOp>,
    atoms: Vec<ScanAtom>,
    captures: Vec<ScanCapture>,
    min: usize,
    greedy: bool,
}

impl ScanPlan {
    fn run(&self, input: &[u16], start: usize, unicode: bool, n_captures: usize) -> Option<Run> {
        let mut caps = Caps::new(2 * n_captures);
        if !apply_ops(&self.prefix, &mut caps, start, input, unicode) {
            return None;
        }
        if self.greedy {
            self.run_greedy(input, start, unicode, caps)
        } else {
            self.run_lazy(input, start, unicode, caps)
        }
    }

    fn match_iteration(
        &self,
        input: &[u16],
        pos: usize,
        unicode: bool,
        bounds: Option<&mut [usize]>,
    ) -> Option<usize> {
        let mut cur = pos;
        match bounds {
            Some(bounds) => {
                if let Some(first) = bounds.first_mut() {
                    *first = pos;
                }
                for (i, atom) in self.atoms.iter().enumerate() {
                    cur = atom.end_at(input, cur, unicode)?;
                    if let Some(slot) = bounds.get_mut(i + 1) {
                        *slot = cur;
                    }
                }
            }
            None => {
                for atom in &self.atoms {
                    cur = atom.end_at(input, cur, unicode)?;
                }
            }
        }
        Some(cur)
    }

    fn set_body_captures(&self, caps: &mut Caps, bounds: &[usize]) {
        for capture in &self.captures {
            let base = 2 * (capture.index - 1);
            if let (Some(&start), Some(&end)) =
                (bounds.get(capture.start_atom), bounds.get(capture.end_atom))
            {
                caps.set(base, start as u32);
                caps.set(base + 1, end as u32);
            }
        }
    }

    fn clear_body_captures(&self, caps: &mut Caps) {
        for capture in &self.captures {
            let base = 2 * (capture.index - 1);
            caps.clear(base);
            caps.clear(base + 1);
        }
    }

    fn body_captures(&self, caps: &Caps, bounds: Option<&[usize]>) -> Caps {
        let mut out = caps.clone();
        match bounds {
            Some(bounds) => self.set_body_captures(&mut out, bounds),
            None => self.clear_body_captures(&mut out),
        }
        out
    }

    fn run_greedy(&self, input: &[u16], start: usize, unicode: bool, caps: Caps) -> Option<Run> {
        let track = !self.captures.is_empty();
        let len = self.atoms.len() + 1;
        let mut bounds = [0usize; MAX_SCAN_ATOMS + 1];
        let mut last_bounds = [0usize; MAX_SCAN_ATOMS + 1];
        let mut cur = start;
        let mut count = 0usize;
        while let Some(end) =
            self.match_iteration(input, cur, unicode, track.then_some(&mut bounds))
        {
            if track {
                last_bounds[..len].copy_from_slice(&bounds[..len]);
            }
            cur = end;
            count += 1;
        }
        if count < self.min {
            return None;
        }
        let last = if count == 0 {
            None
        } else {
            Some(last_bounds.as_slice())
        };
        let mut candidate = self.body_captures(&caps, last);
        if apply_ops(&self.suffix, &mut candidate, cur, input, unicode) {
            return Some(Run {
                end: cur,
                caps: candidate,
            });
        }
        if count <= self.min {
            return None;
        }
        let mut starts: Vec<usize> = Vec::with_capacity(count);
        let mut p = start;
        for _ in 0..count {
            starts.push(p);
            p = self.match_iteration(input, p, unicode, None)?;
        }
        for j in (self.min..count).rev() {
            let (end, bounds) = if j == 0 {
                (start, None)
            } else {
                let istart = starts.get(j - 1).copied()?;
                let end = self.match_iteration(input, istart, unicode, Some(&mut bounds))?;
                (end, Some(bounds.as_slice()))
            };
            let mut candidate = self.body_captures(&caps, bounds);
            if apply_ops(&self.suffix, &mut candidate, end, input, unicode) {
                return Some(Run {
                    end,
                    caps: candidate,
                });
            }
        }
        None
    }

    fn run_lazy(&self, input: &[u16], start: usize, unicode: bool, caps: Caps) -> Option<Run> {
        let track = !self.captures.is_empty();
        let len = self.atoms.len() + 1;
        let mut bounds = [0usize; MAX_SCAN_ATOMS + 1];
        let mut last_bounds = [0usize; MAX_SCAN_ATOMS + 1];
        let mut cur = start;
        let mut count = 0usize;
        loop {
            if count >= self.min {
                let last = if count == 0 {
                    None
                } else {
                    Some(last_bounds.as_slice())
                };
                let mut candidate = self.body_captures(&caps, last);
                if apply_ops(&self.suffix, &mut candidate, cur, input, unicode) {
                    return Some(Run {
                        end: cur,
                        caps: candidate,
                    });
                }
            }
            let end = self.match_iteration(input, cur, unicode, track.then_some(&mut bounds))?;
            if track {
                last_bounds[..len].copy_from_slice(&bounds[..len]);
            }
            cur = end;
            count += 1;
        }
    }
}

struct PatternParts {
    prefix: Vec<EpsOp>,
    suffix: Vec<EpsOp>,
    repeat: Option<(Vec<ScanAtom>, Vec<ScanCapture>, u32, bool)>,
}

impl PatternParts {
    fn push_eps(&mut self, op: EpsOp) {
        if self.repeat.is_some() {
            self.suffix.push(op);
        } else {
            self.prefix.push(op);
        }
    }

    fn walk(&mut self, node: &Node) -> Option<()> {
        match node {
            Node::Empty => Some(()),
            Node::Start { multiline } => {
                self.push_eps(EpsOp::Start {
                    multiline: *multiline,
                });
                Some(())
            }
            Node::End { multiline } => {
                self.push_eps(EpsOp::End {
                    multiline: *multiline,
                });
                Some(())
            }
            Node::WordBoundary { extra_folded } => {
                self.push_eps(EpsOp::WordBoundary {
                    extra_folded: *extra_folded,
                });
                Some(())
            }
            Node::NotWordBoundary { extra_folded } => {
                self.push_eps(EpsOp::NotWordBoundary {
                    extra_folded: *extra_folded,
                });
                Some(())
            }
            Node::Sequence(nodes) => {
                for node in nodes {
                    self.walk(node)?;
                }
                Some(())
            }
            Node::Capture { index, node } => {
                let base = 2 * (index - 1);
                self.push_eps(EpsOp::Save(base));
                self.walk(node)?;
                self.push_eps(EpsOp::Save(base + 1));
                Some(())
            }
            Node::Repeat {
                node,
                min,
                max: None,
                greedy,
                owned_captures,
            } => {
                if self.repeat.is_some() {
                    return None;
                }
                let mut atoms = Vec::new();
                let mut captures = Vec::new();
                linearize_body(node, &mut atoms, &mut captures)?;
                if atoms.is_empty() || atoms.len() > MAX_SCAN_ATOMS {
                    return None;
                }
                let mut seen: Vec<usize> = captures.iter().map(|c| c.index).collect();
                seen.sort_unstable();
                let mut owned = owned_captures.clone();
                owned.sort_unstable();
                if seen != owned {
                    return None;
                }
                self.repeat = Some((atoms, captures, *min, *greedy));
                Some(())
            }
            _ => None,
        }
    }
}

fn linearize_body(
    node: &Node,
    atoms: &mut Vec<ScanAtom>,
    captures: &mut Vec<ScanCapture>,
) -> Option<()> {
    match node {
        Node::Empty => Some(()),
        Node::Char { cp, fold } => {
            atoms.push(ScanAtom::Char {
                cp: *cp,
                fold: *fold,
            });
            Some(())
        }
        Node::Any { dot_all } => {
            atoms.push(ScanAtom::Any { dot_all: *dot_all });
            Some(())
        }
        Node::Class(class) => {
            if !class.strings.is_empty() {
                return None;
            }
            atoms.push(ScanAtom::Class(class.clone()));
            Some(())
        }
        Node::Sequence(nodes) => {
            for node in nodes {
                linearize_body(node, atoms, captures)?;
            }
            Some(())
        }
        Node::Capture { index, node } => {
            let start_atom = atoms.len();
            linearize_body(node, atoms, captures)?;
            let end_atom = atoms.len();
            captures.push(ScanCapture {
                index: *index,
                start_atom,
                end_atom,
            });
            Some(())
        }
        _ => None,
    }
}

fn compile_scan_program(node: &Node) -> Option<ScanPlan> {
    let mut parts = PatternParts {
        prefix: Vec::new(),
        suffix: Vec::new(),
        repeat: None,
    };
    parts.walk(node)?;
    let (atoms, captures, min, greedy) = parts.repeat?;
    Some(ScanPlan {
        prefix: parts.prefix,
        suffix: parts.suffix,
        atoms,
        captures,
        min: min as usize,
        greedy,
    })
}

struct Compiler {
    insts: Vec<Inst>,
    declined: bool,
}

impl Compiler {
    fn emit(&mut self, inst: Inst) -> Option<usize> {
        if self.insts.len() >= MAX_INSTS {
            self.declined = true;
            return None;
        }
        let at = self.insts.len();
        self.insts.push(inst);
        Some(at)
    }

    fn patch_split(&mut self, at: usize, first: usize, second: usize) {
        if let Inst::Split {
            first: f,
            second: s,
        } = &mut self.insts[at]
        {
            *f = first;
            *s = second;
        }
    }

    fn patch_jmp(&mut self, at: usize, target: usize) {
        if let Inst::Jmp(t) = &mut self.insts[at] {
            *t = target;
        }
    }

    /// Append the instructions for `node`; execution falls through to the
    /// next appended instruction on success.
    fn compile(&mut self, node: &Node) -> Option<()> {
        if self.declined {
            return None;
        }
        match node {
            Node::Empty => Some(()),
            Node::Char { cp, fold } => {
                self.emit(Inst::Char {
                    cp: *cp,
                    fold: *fold,
                })?;
                Some(())
            }
            Node::Any { dot_all } => {
                self.emit(Inst::Any { dot_all: *dot_all })?;
                Some(())
            }
            Node::Class(class) => {
                if !class.strings.is_empty() {
                    // A `\q{…}` string atom matches several units and is a
                    // branch of its own; decline rather than mis-match.
                    self.declined = true;
                    return None;
                }
                self.emit(Inst::Class(class.clone()))?;
                Some(())
            }
            Node::Start { multiline } => {
                self.emit(Inst::Start {
                    multiline: *multiline,
                })?;
                Some(())
            }
            Node::End { multiline } => {
                self.emit(Inst::End {
                    multiline: *multiline,
                })?;
                Some(())
            }
            Node::WordBoundary { extra_folded } => {
                self.emit(Inst::WordBoundary {
                    extra_folded: *extra_folded,
                })?;
                Some(())
            }
            Node::NotWordBoundary { extra_folded } => {
                self.emit(Inst::NotWordBoundary {
                    extra_folded: *extra_folded,
                })?;
                Some(())
            }
            Node::Sequence(nodes) => {
                for node in nodes {
                    self.compile(node)?;
                }
                Some(())
            }
            Node::Alternate(alts) => self.compile_alternate(alts),
            Node::Repeat {
                node,
                min,
                max,
                greedy,
                owned_captures,
            } => self.compile_repeat(node, *min, *max, *greedy, owned_captures),
            Node::Capture { index, node } => {
                // Capture `index` is 1-based; its two slots are `2*(index-1)`
                // and `2*(index-1)+1`. Group 0 is handled by the caller.
                let base = 2 * (index - 1);
                self.emit(Inst::Save(base))?;
                self.compile(node)?;
                self.emit(Inst::Save(base + 1))?;
                Some(())
            }
            Node::Backref { .. } | Node::Lookahead { .. } | Node::Lookbehind { .. } => {
                self.declined = true;
                None
            }
        }
    }

    fn compile_alternate(&mut self, alts: &[Vec<Node>]) -> Option<()> {
        if alts.is_empty() {
            return Some(());
        }
        let mut jumps = Vec::new();
        for (i, alt) in alts.iter().enumerate() {
            if i + 1 < alts.len() {
                let split = self.emit(Inst::Split {
                    first: 0,
                    second: 0,
                })?;
                let first = self.insts.len();
                self.compile_sequence(alt)?;
                let jmp = self.emit(Inst::Jmp(0))?;
                jumps.push(jmp);
                let second = self.insts.len();
                self.patch_split(split, first, second);
            } else {
                self.compile_sequence(alt)?;
            }
        }
        let end = self.insts.len();
        for jmp in jumps {
            self.patch_jmp(jmp, end);
        }
        Some(())
    }

    fn compile_sequence(&mut self, nodes: &[Node]) -> Option<()> {
        for node in nodes {
            self.compile(node)?;
        }
        Some(())
    }

    /// Emit one iteration of a repeated body, clearing the captures the body
    /// owns at the start (spec RepeatMatcher).
    fn emit_body(&mut self, node: &Node, owned: &[usize]) -> Option<()> {
        for &index in owned {
            let base = 2 * (index - 1);
            self.emit(Inst::Clear(base))?;
            self.emit(Inst::Clear(base + 1))?;
        }
        self.compile(node)
    }

    fn compile_repeat(
        &mut self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        owned: &[usize],
    ) -> Option<()> {
        // A mandatory count this large can never fit the unroll budget, and a
        // body that compiles to no instructions would otherwise loop without
        // ever tripping it.
        if min as u64 > MAX_INSTS as u64 {
            self.declined = true;
            return None;
        }
        let has_optional = match max {
            None => true,
            Some(max) => max > min,
        };
        if has_optional && can_match_empty(node) {
            // Spec RepeatMatcher rejects an empty iteration once the minimum
            // is met. That rejection can force the body to search for a
            // different, non-empty match (a lazy inner repeat expands to make
            // progress), which an unrolled NFA cannot reproduce because it
            // cannot observe that an iteration consumed nothing. Decline
            // rather than report a shorter match. Fully mandatory iterations
            // count even when empty, so `max == min` is still compilable.
            self.declined = true;
            return None;
        }
        // Mandatory iterations.
        for _ in 0..min {
            self.emit_body(node, owned)?;
        }
        match max {
            None => self.compile_star(node, owned, greedy),
            Some(max) => {
                let extra = max.saturating_sub(min);
                // Each optional copy's exit jumps past the whole repeat, so
                // skipping copy `k` means exactly `k` optional copies taken.
                let mut splits = Vec::new();
                for _ in 0..extra {
                    let split = self.emit(Inst::Split {
                        first: 0,
                        second: 0,
                    })?;
                    let body_start = self.insts.len();
                    self.emit_body(node, owned)?;
                    splits.push((split, body_start));
                }
                let end = self.insts.len();
                for (split, body_start) in splits {
                    if greedy {
                        self.patch_split(split, body_start, end);
                    } else {
                        self.patch_split(split, end, body_start);
                    }
                }
                Some(())
            }
        }
    }

    /// Emit an unbounded `*` (greedy or lazy) over one body.
    fn compile_star(&mut self, node: &Node, owned: &[usize], greedy: bool) -> Option<()> {
        let loop_at = self.insts.len();
        let split = self.emit(Inst::Split {
            first: 0,
            second: 0,
        })?;
        let body_start = self.insts.len();
        self.emit_body(node, owned)?;
        self.emit(Inst::Jmp(loop_at))?;
        let exit = self.insts.len();
        if greedy {
            self.patch_split(split, body_start, exit);
        } else {
            self.patch_split(split, exit, body_start);
        }
        Some(())
    }
}

/// Whether `node` can match the empty string. Conservative: an unsupported
/// construct is treated as nullable so a repeat over it declines.
fn can_match_empty(node: &Node) -> bool {
    match node {
        Node::Empty
        | Node::Start { .. }
        | Node::End { .. }
        | Node::WordBoundary { .. }
        | Node::NotWordBoundary { .. }
        | Node::Lookahead { .. }
        | Node::Lookbehind { .. }
        | Node::Backref { .. } => true,
        Node::Char { .. } | Node::Any { .. } | Node::Class(_) => false,
        Node::Sequence(nodes) => nodes.iter().all(can_match_empty),
        Node::Alternate(alts) => alts.iter().any(|alt| alt.iter().all(can_match_empty)),
        Node::Repeat { node, min, .. } => *min == 0 || can_match_empty(node),
        Node::Capture { node, .. } => can_match_empty(node),
    }
}

/// A running thread: its program counter plus the capture slots it has seen.
#[derive(Debug, Clone)]
struct Thread {
    pc: usize,
    caps: Caps,
}

/// The result of one anchored VM attempt.
struct Run {
    end: usize,
    caps: Caps,
}

/// Scratch state reused across the anchored attempts of one search. Creating
/// it allocates nothing; the thread lists spill to the heap only when a
/// pattern's epsilon closure holds more than eight entries, and that spill is
/// then reused at every candidate position instead of reallocated.
struct VmScratch {
    visited_inline: [u32; 64],
    visited_heap: Vec<u32>,
    generation: u32,
    clist: SmallStack<Thread, 8>,
    nlist: SmallStack<Thread, 8>,
    closure: SmallStack<(usize, Caps), 8>,
}

impl VmScratch {
    fn new() -> Self {
        Self {
            visited_inline: [0; 64],
            visited_heap: Vec::new(),
            generation: 0,
            clist: SmallStack::new(),
            nlist: SmallStack::new(),
            closure: SmallStack::new(),
        }
    }
}

thread_local! {
    /// The scratch reused across VM entry points on this thread, so a call
    /// pays neither a fresh stack frame nor a re-zeroed visited buffer: a
    /// program above the inline visited window keeps its heap vector, and the
    /// inline lists keep their spills. Matching never re-enters the VM, so the
    /// borrow cannot nest.
    static VM_SCRATCH: std::cell::RefCell<VmScratch> =
        std::cell::RefCell::new(VmScratch::new());
}

/// Run the program anchored at `start`, returning the end position plus the
/// capture slots of the highest-priority accepting path. On the boolean lane
/// (`need_captures == false`) capture slots are never read, so `Save`/`Clear`
/// are skipped and the buffer stays [`Caps::Empty`]. The scan-plan path runs
/// directly without borrowing the shared scratch.
fn exec_run(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
    need_captures: bool,
) -> Option<Run> {
    let unicode = re.flags.has_unicode();
    match &program.scan {
        Some(scan) => {
            let n_captures = if need_captures {
                re.capturing_groups
            } else {
                0
            };
            scan.run(input, start, unicode, n_captures)
        }
        None => VM_SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            run_insts(
                &program.insts,
                input,
                start,
                unicode,
                re.capturing_groups,
                need_captures,
                &mut scratch,
            )
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_insts(
    insts: &[Inst],
    input: &[u16],
    start: usize,
    unicode: bool,
    n_captures: usize,
    need_captures: bool,
    scratch: &mut VmScratch,
) -> Option<Run> {
    if insts.is_empty() {
        return None;
    }
    // The lists are reused across attempts, so drop any `Caps` a previous
    // attempt left behind (a failing attempt breaks out with threads still in
    // the lists it was reading).
    scratch.clist.clear();
    scratch.nlist.clear();
    scratch.closure.clear();
    // Bump the generation so no mark from the previous attempt can match the
    // first level's writes; zero the visited storage only on wrap.
    scratch.generation = scratch.generation.wrapping_add(1);
    if scratch.generation == 0 {
        scratch.visited_inline.fill(0);
        scratch.visited_heap.fill(0);
        scratch.generation = 1;
    }
    let initial_caps = if need_captures {
        Caps::new(2 * n_captures)
    } else {
        Caps::Empty
    };
    const VISITED_INLINE: usize = 64;
    let VmScratch {
        visited_inline,
        visited_heap,
        generation,
        clist,
        nlist,
        closure,
    } = scratch;
    let mut level = *generation;
    let visited: &mut [u32] = if insts.len() <= VISITED_INLINE {
        &mut visited_inline[..insts.len()]
    } else {
        visited_heap.resize(insts.len(), 0);
        &mut visited_heap[..]
    };
    add_thread(
        clist,
        insts,
        visited,
        level,
        0,
        initial_caps,
        start,
        input,
        unicode,
        need_captures,
        closure,
    );

    let mut matched: Option<Run> = None;
    let mut pos = start;
    loop {
        if clist.len() == 0 {
            break;
        }
        level = level.wrapping_add(1);
        if level == 0 {
            visited.iter_mut().for_each(|v| *v = 0);
            level = 1;
        }
        nlist.clear();
        let next = read_char_at(input, pos, unicode);
        let mut consumed = false;
        for thread in clist.as_slice() {
            match insts.get(thread.pc) {
                Some(Inst::Match) => {
                    // This is the highest-priority accepting thread at this
                    // position. Threads below it are lower priority and can
                    // never improve the result, so stop here and keep only the
                    // higher-priority threads already added to `nlist`.
                    matched = Some(Run {
                        end: pos,
                        caps: thread.caps.clone_lane(need_captures),
                    });
                    break;
                }
                Some(inst) => {
                    if let Some((c, len)) = next
                        && inst_matches(inst, c, unicode)
                    {
                        consumed = true;
                        add_thread(
                            nlist,
                            insts,
                            visited,
                            level,
                            thread.pc + 1,
                            thread.caps.clone_lane(need_captures),
                            pos + len,
                            input,
                            unicode,
                            need_captures,
                            closure,
                        );
                    }
                }
                None => {}
            }
        }
        if !consumed {
            break;
        }
        debug_assert!(nlist.len() > 0 || next.is_some());
        // Every thread that consumed at `pos` advanced by the same number of
        // units (the length of the input character at `pos`).
        pos += next.map(|(_, len)| len).unwrap_or(1);
        if nlist.len() == 0 {
            break;
        }
        std::mem::swap(clist, nlist);
    }
    *generation = level;
    matched
}

/// Whether a consuming instruction accepts input character `c`.
fn inst_matches(inst: &Inst, c: u32, unicode: bool) -> bool {
    match inst {
        Inst::Char { cp, fold } => {
            let c = if *fold { canonicalize(unicode, c) } else { c };
            c == *cp
        }
        Inst::Any { dot_all } => *dot_all || !unicode::is_line_terminator(c),
        Inst::Class(class) => class_membership(class, c, unicode),
        _ => false,
    }
}

/// Add a thread and its epsilon closure to `list`, in priority order. A pc
/// already visited in this generation is dropped: the first (highest-priority)
/// thread to reach it dominates every later one.
#[allow(clippy::too_many_arguments)]
fn add_thread(
    list: &mut SmallStack<Thread, 8>,
    insts: &[Inst],
    visited: &mut [u32],
    generation: u32,
    start_pc: usize,
    caps: Caps,
    pos: usize,
    input: &[u16],
    unicode: bool,
    need_captures: bool,
    stack: &mut SmallStack<(usize, Caps), 8>,
) {
    stack.clear();
    stack.push((start_pc, caps));
    while let Some((pc, caps)) = stack.pop() {
        if visited.get(pc).copied() == Some(generation) {
            continue;
        }
        if let Some(entry) = visited.get_mut(pc) {
            *entry = generation;
        } else {
            continue;
        }
        match insts.get(pc) {
            Some(Inst::Jmp(target)) => stack.push((*target, caps)),
            Some(Inst::Split { first, second }) => {
                // Depth-first, first branch first, so the stack (LIFO) pushes
                // the second branch underneath.
                stack.push((*second, caps.clone_lane(need_captures)));
                stack.push((*first, caps));
            }
            Some(Inst::Save(slot)) => {
                if need_captures {
                    let mut next = caps;
                    next.set(*slot, pos as u32);
                    stack.push((pc + 1, next));
                } else {
                    stack.push((pc + 1, caps));
                }
            }
            Some(Inst::Clear(slot)) => {
                if need_captures {
                    let mut next = caps;
                    next.clear(*slot);
                    stack.push((pc + 1, next));
                } else {
                    stack.push((pc + 1, caps));
                }
            }
            Some(Inst::Start { multiline }) => {
                if pos == 0
                    || (*multiline && pos > 0 && is_line_terminator_at(input, unicode, pos - 1))
                {
                    stack.push((pc + 1, caps));
                }
            }
            Some(Inst::End { multiline }) => {
                if pos == input.len()
                    || (*multiline
                        && pos < input.len()
                        && is_line_terminator_at(input, unicode, pos))
                {
                    stack.push((pc + 1, caps));
                }
            }
            Some(Inst::WordBoundary { extra_folded }) => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                if before != after {
                    stack.push((pc + 1, caps));
                }
            }
            Some(Inst::NotWordBoundary { extra_folded }) => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                if before == after {
                    stack.push((pc + 1, caps));
                }
            }
            // Consuming instructions and Match are the thread-list leaves.
            Some(Inst::Char { .. } | Inst::Any { .. } | Inst::Class(_) | Inst::Match) => {
                list.push(Thread { pc, caps });
            }
            None => {}
        }
    }
}

fn is_line_terminator_at(input: &[u16], unicode: bool, pos: usize) -> bool {
    read_char_at(input, pos, unicode).is_some_and(|(c, _)| unicode::is_line_terminator(c))
}

fn is_word_char_at(input: &[u16], unicode: bool, pos: usize, extra_folded: bool) -> bool {
    match read_char_at(input, pos, unicode) {
        Some((c, _)) => {
            unicode::is_ascii_word_char(c)
                || (extra_folded && unicode::is_ascii_word_char(canonicalize(true, c)))
        }
        None => false,
    }
}

/// Convert a VM result into the public capture vector (`captures[0]` is the
/// whole match).
fn to_match(re: &Regex, run: &Run, start: usize) -> crate::Match {
    let groups = re.capturing_groups;
    let mut out = vec![None; groups + 1];
    out[0] = Some((start, run.end));
    for (index, slot) in out.iter_mut().enumerate().skip(1) {
        let base = 2 * (index - 1);
        let start_slot = run.caps.get(base);
        let end_slot = run.caps.get(base + 1);
        if let (Some(s), Some(e)) = (start_slot, end_slot) {
            *slot = Some((s.min(e), s.max(e)));
        }
    }
    out
}

/// The leftmost search shared by the VM entry points: advance `index` until an
/// anchored attempt matches, applying the pattern's leading-unit prefilter and
/// the spec's AdvanceStringIndex step. `attempt` runs the program at one
/// candidate position.
#[inline]
fn search_loop(
    re: &Regex,
    input: &[u16],
    start: usize,
    mut attempt: impl FnMut(usize) -> Option<Run>,
) -> Option<(usize, Run)> {
    let Some(prefix) = re.prefix.as_deref() else {
        return search_loop_prefilter(re, input, start, &mut attempt);
    };
    let mut index = start;
    while index <= input.len() {
        if index + prefix.len() <= input.len() {
            // Jump to the next occurrence of the mandatory literal prefix;
            // positions without it cannot match.
            index = find_prefix(input, index, prefix)?;
        } else if let Some(set) = &re.prefilter
            && index < input.len()
            && !ranges_contain(set, input[index] as u32)
        {
            index = re.advance_string_index(input, index);
            continue;
        }
        if let Some(run) = attempt(index) {
            return Some((index, run));
        }
        if index >= input.len() {
            break;
        }
        index = re.advance_string_index(input, index);
    }
    None
}

/// The search loop for a pattern without a multi-unit literal prefix: only
/// the leading-unit prefilter skips positions.
#[inline]
fn search_loop_prefilter(
    re: &Regex,
    input: &[u16],
    start: usize,
    attempt: &mut impl FnMut(usize) -> Option<Run>,
) -> Option<(usize, Run)> {
    let mut index = start;
    while index <= input.len() {
        if let Some(set) = &re.prefilter
            && index < input.len()
            && !ranges_contain(set, input[index] as u32)
        {
            index = re.advance_string_index(input, index);
            continue;
        }
        if let Some(run) = attempt(index) {
            return Some((index, run));
        }
        if index >= input.len() {
            break;
        }
        index = re.advance_string_index(input, index);
    }
    None
}

/// The unbounded search used by `search`/`search_end`. The scan plan runs the
/// shared loop without touching the thread-local scratch; only the general-VM
/// path borrows it.
fn search_run(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
    need_captures: bool,
) -> Option<(usize, Run)> {
    let unicode = re.flags.has_unicode();
    match &program.scan {
        Some(scan) => {
            let n_captures = if need_captures {
                re.capturing_groups
            } else {
                0
            };
            search_loop(re, input, start, |index| {
                scan.run(input, index, unicode, n_captures)
            })
        }
        None => VM_SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            search_loop(re, input, start, |index| {
                run_insts(
                    &program.insts,
                    input,
                    index,
                    unicode,
                    re.capturing_groups,
                    need_captures,
                    &mut scratch,
                )
            })
        }),
    }
}

pub(crate) fn exec(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
) -> Option<crate::Match> {
    let run = exec_run(re, program, input, start, true)?;
    Some(to_match(re, &run, start))
}

pub(crate) fn exec_end(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
) -> Option<usize> {
    exec_run(re, program, input, start, false).map(|run| run.end)
}

pub(crate) fn search(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
) -> Option<(usize, crate::Match)> {
    let (index, run) = search_run(re, program, input, start, true)?;
    Some((index, to_match(re, &run, index)))
}

pub(crate) fn search_end(
    re: &Regex,
    program: &Program,
    input: &[u16],
    start: usize,
) -> Option<(usize, usize)> {
    let (index, run) = search_run(re, program, input, start, false)?;
    Some((index, run.end))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Ast,
    Vm,
    Auto,
}

pub(crate) fn mode_from(value: Option<&str>) -> Mode {
    match value {
        Some("0") | Some("false") | Some("off") | Some("no") => Mode::Ast,
        Some("1") | Some("true") | Some("on") | Some("yes") => Mode::Vm,
        _ => Mode::Auto,
    }
}

/// The VM seam. `SLAG_REGEXP_VM=0` forces the AST engine, `=1` forces the VM
/// wherever a program compiles, and an unset seam uses the shape heuristic.
pub(crate) fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var("SLAG_REGEXP_VM").ok();
        mode_from(value.as_deref())
    })
}

/// Whether the default (unset seam) selects the VM for this pattern.
///
/// The table is keyed on parsed `Node` features; each rule was the measured
/// winner on this host (min of 5 samples per process, 3 interleaved AST/VM
/// process pairs, ns/iter unless noted):
///
/// * Whole-program simple-repeat scan plan — `/a+/` 0.26x, lazy `a+?` 0.34x,
///   `[a-zA-Z_0-9]+` 0.21-0.40x, `(a+)` 0.14-0.53x, `/a+/i` 0.28x,
///   `\p{L}+/u` 0.77x, `(ab)+` 0.40x.
/// * Nested repeat under a mandatory count (`min >= 2`) — `(a+){3,}b` 0.017x;
///   the AST failure memo is disabled under such an ancestor.
/// * Alternation under an iterating repeat (`max` unbounded or `>= 2`) —
///   `(a|aa)+$` 154 ms -> 62 us (0.0004x), `(a|b)+` 0.71x on short input /
///   0.44x on 50k, `(?:(a)|b)*c` 0.63-0.76x. Alternation outside a repeat
///   stays AST: `(foo|bar)baz` measured 1.42x slower on the VM, and a bare
///   `a|b` is linear on the AST already.
///
/// Every other shape measured equal or slower on the general VM and keeps the
/// AST matcher: literals (`abc` 1.67-1.82x slower on short input, 1.01x on
/// 100k where the shared P4 prefix scan dominates), folded literals (1.66x
/// short), boundaries (`\bab\b` 1.40x), dot/any (`.*foo` 1.49x), bounded
/// repeats (`\d{6}` 1.62x on a short hit, 0.90x on a long failing scan),
/// optional repeats (`a?b` 1.32x on a short miss, `(a)?b` 1.70x), sequential
/// repeats (`a*a*a*a*b` 1.00-1.35x, `a*b` 1.44x at length 200, `a+b` 1.53x,
/// `[a-z]+[0-9]+` 1.43x short / 11.3x on 50k, `(\d*)(\D*)` 2.22x short /
/// 13.0x on 1k), nested min-1 repeats (`(a+)+b` 1.12-1.20x), and mixed
/// repeat/capture shapes like `(?:(\w+):\/\/)([^\/:]*)(:(\d+))?` (0.64x
/// on many short words, but 3.07x on a short match and 11.8x on a long word,
/// so input-dependent). Declined constructs (backrefs, lookarounds, `\q{...}`)
/// select the AST path here and `compile_program` returns `None` for them.
pub(crate) fn auto_prefers_vm(program: &Node) -> bool {
    compile_scan_program(program).is_some()
        || has_nested_repeat_under_mandatory(program)
        || has_alternation_under_repeat(program)
}

/// An alternation inside a repeat that can iterate twice: the combination of a
/// split and an unbounded/iterated repeat is what makes the AST backtracking
/// exponential (`(a|aa)+$`), while the general VM stays linear. A `?` repeat
/// (`max == 1`) has no such blowup and measured slower on the VM, so it does
/// not qualify.
fn has_alternation_under_repeat(node: &Node) -> bool {
    match node {
        Node::Repeat {
            node: body, max, ..
        } => {
            let iterates_twice = max.is_none_or(|max| max >= 2);
            (iterates_twice && contains_alternate(body)) || has_alternation_under_repeat(body)
        }
        Node::Sequence(nodes) => nodes.iter().any(has_alternation_under_repeat),
        Node::Alternate(alts) => alts
            .iter()
            .any(|alt| alt.iter().any(has_alternation_under_repeat)),
        Node::Capture { node, .. }
        | Node::Lookahead { node, .. }
        | Node::Lookbehind { node, .. } => has_alternation_under_repeat(node),
        _ => false,
    }
}

fn contains_alternate(node: &Node) -> bool {
    match node {
        Node::Alternate(_) => true,
        Node::Sequence(nodes) => nodes.iter().any(contains_alternate),
        Node::Repeat { node, .. }
        | Node::Capture { node, .. }
        | Node::Lookahead { node, .. }
        | Node::Lookbehind { node, .. } => contains_alternate(node),
        _ => false,
    }
}

fn has_nested_repeat_under_mandatory(node: &Node) -> bool {
    if let Node::Repeat {
        node: body, min, ..
    } = node
    {
        if *min >= 2 && contains_repeat(body) {
            return true;
        }
        if has_nested_repeat_under_mandatory(body) {
            return true;
        }
    }
    match node {
        Node::Sequence(nodes) => nodes.iter().any(has_nested_repeat_under_mandatory),
        Node::Alternate(alts) => alts
            .iter()
            .any(|alt| alt.iter().any(has_nested_repeat_under_mandatory)),
        Node::Capture { node, .. }
        | Node::Lookahead { node, .. }
        | Node::Lookbehind { node, .. } => has_nested_repeat_under_mandatory(node),
        _ => false,
    }
}

fn contains_repeat(node: &Node) -> bool {
    match node {
        Node::Repeat { .. } => true,
        Node::Sequence(nodes) => nodes.iter().any(contains_repeat),
        Node::Alternate(alts) => alts.iter().any(|alt| alt.iter().any(contains_repeat)),
        Node::Capture { node, .. }
        | Node::Lookahead { node, .. }
        | Node::Lookbehind { node, .. } => contains_repeat(node),
        _ => false,
    }
}

/// Whether a mode selects the VM for this pattern before checking whether a
/// program compiles.
pub(crate) fn selects(mode: Mode, program: &Node) -> bool {
    match mode {
        Mode::Ast => false,
        Mode::Vm => true,
        Mode::Auto => auto_prefers_vm(program),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Flags, compile, engine};

    fn flags(text: &str) -> Flags {
        Flags::parse(&text.encode_utf16().collect::<Vec<u16>>()).unwrap()
    }

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    /// Patterns the VM should compile; each is checked with these flags.
    fn corpus() -> Vec<(&'static str, &'static str)> {
        vec![
            ("a", ""),
            ("abc", ""),
            ("a|b", ""),
            ("ab|a", ""),
            ("a|ab|c", ""),
            ("a*", ""),
            ("a+", ""),
            ("a?", ""),
            ("a*?", ""),
            ("a+?", ""),
            ("a??", ""),
            ("a{2}", ""),
            ("a{2,}", ""),
            ("a{2,4}", ""),
            ("a{2,4}?", ""),
            ("a{0,3}", ""),
            ("(a)", ""),
            ("(a|ab)", ""),
            ("(a)(b)", ""),
            ("(a)*", ""),
            ("(a)+", ""),
            ("(a)?", ""),
            ("(a)?b", ""),
            ("((a)|b)+", ""),
            ("(a*)*", ""),
            ("(a?)+", ""),
            ("(a){2,3}", ""),
            ("(a)+?", ""),
            ("(a)*?", ""),
            ("(a){2,}", ""),
            ("((a)+)", ""),
            ("((ab)+)", ""),
            ("(a(b))+", ""),
            ("((a)b)+", ""),
            ("((a)(b))+", ""),
            ("((a)(b)(c)(d)(e))+", ""),
            ("(a)(b)(c)(d)(e)(f)", ""),
            ("(a)(b)(c)(d)(e)|x", ""),
            ("(a(b))*", ""),
            ("(a)*$", ""),
            ("(a)+$", ""),
            ("(ab)+$", ""),
            ("((a)+)$", ""),
            ("(a(b))+$", ""),
            ("a+?$", ""),
            ("(a)+?$", ""),
            ("a{3,}", ""),
            ("a{3,}?", ""),
            ("(ab){2,}", ""),
            ("(a{2,})", ""),
            ("(a){2,}", ""),
            ("(ab)+", ""),
            ("(ab)+?", ""),
            ("(ab)*?", ""),
            ("a+?", ""),
            ("a*?", ""),
            ("a+?b", ""),
            ("a*$", ""),
            ("a+$", ""),
            ("^a+$", "m"),
            ("^a*$", "m"),
            ("^a+", "m"),
            ("a+\\b", ""),
            ("\\ba+", ""),
            ("[a-z]+?", ""),
            ("[^a]+", ""),
            (".+", ""),
            (".+?", ""),
            ("(?:ab)+", ""),
            ("(?:ab)*?", ""),
            ("\\u{1F600}+?", "u"),
            ("\\u{1F600}*", "u"),
            ("(?:a*)*", ""),
            ("(?:a?)+", ""),
            ("(a?){2}", ""),
            ("(a){0}", ""),
            ("(?:a*){0}", ""),
            ("(?:a*){2}", ""),
            ("[a-z]+", ""),
            ("[^a-z]+", ""),
            ("[a-c0-9]+", ""),
            (".", ""),
            (".", "s"),
            ("^a", ""),
            ("a$", ""),
            ("^a$", "m"),
            ("\\ba", ""),
            ("a\\b", ""),
            ("\\Ba", ""),
            ("\\w+", ""),
            ("\\d+", ""),
            ("\\s+", ""),
            ("\\p{L}+", "u"),
            ("a", "i"),
            ("[a-z]+", "i"),
            ("(a)+", "i"),
            ("a|b", "v"),
            ("[a-c]+", "v"),
            ("(a)+", "v"),
            ("\\p{L}+", "v"),
            ("\\u{1F600}+", "u"),
            ("[^a]*", ""),
            ("(a|)*", ""),
            ("(|a)*", ""),
            ("(a*)+", ""),
            ("((a)*)*", ""),
            ("(a|b)*abb", ""),
        ]
    }

    fn inputs() -> &'static [&'static str] {
        &[
            "",
            "a",
            "b",
            "ab",
            "aab",
            "abc",
            "aaab",
            "xabc",
            "aaaa",
            "AB",
            "a1b2",
            "a\nb",
            " a ",
            "\u{1F600}x",
            "\u{1F600}\u{1F600}",
            "abbabb",
            "xyz",
            "aa\naa",
            "a\r\nb",
            "abab",
            "ababb",
            "bbbb",
        ]
    }

    #[test]
    fn vm_agrees_with_the_ast_engine() {
        for (pattern, flag_text) in corpus() {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            let Some(program) = compile_program(&re.program) else {
                continue;
            };
            for input_text in inputs() {
                let input = units(input_text);
                for start in 0..=input.len() {
                    let ast_exec = engine::exec(&re, &input, start);
                    let vm_exec = exec(&re, &program, &input, start);
                    assert_eq!(
                        ast_exec, vm_exec,
                        "exec mismatch: /{pattern}/{flag_text} on {input_text:?} at {start}"
                    );

                    let ast_search = engine::search(&re, &input, start);
                    let vm_search = search(&re, &program, &input, start);
                    assert_eq!(
                        ast_search, vm_search,
                        "search mismatch: /{pattern}/{flag_text} on {input_text:?} at {start}"
                    );

                    let ast_end = engine::exec_end(&re, &input, start);
                    let vm_end = exec_end(&re, &program, &input, start);
                    assert_eq!(
                        ast_end, vm_end,
                        "exec_end mismatch: /{pattern}/{flag_text} on {input_text:?} at {start}"
                    );

                    let ast_search_end = engine::search_end(&re, &input, start);
                    let vm_search_end = search_end(&re, &program, &input, start);
                    assert_eq!(
                        ast_search_end, vm_search_end,
                        "search_end mismatch: /{pattern}/{flag_text} on {input_text:?} at {start}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_vm_declines_unsupported_constructs() {
        for (pattern, flag_text) in [
            ("(a)\\1", ""),
            ("(?=a)", ""),
            ("(?!a)", ""),
            ("(?<=a)", ""),
            ("(?<!a)", ""),
            ("[\\q{ab}]", "v"),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                compile_program(&re.program).is_none(),
                "/{pattern}/{flag_text} should decline"
            );
        }
    }

    #[test]
    fn nullable_optional_repeats_decline_but_mandatory_shapes_compile() {
        // The spec's empty-iteration rejection can force a non-empty body
        // match and change the span, so an optional iteration over a nullable
        // body declines.
        for pattern in [
            "(^)?",
            "(a*)*",
            "(a?)+",
            "(a|)*",
            "(|a)*",
            "((a)*)*",
            "(?:a*)*",
            "(?:a?)+",
            "(?:(?:a*)*)?",
        ] {
            let re = compile(&units(pattern), flags("m")).unwrap();
            assert!(
                compile_program(&re.program).is_none(),
                "/{pattern}/ should decline"
            );
        }
        // A fully mandatory repeat counts its empty iterations, so it
        // compiles.
        for pattern in ["(a?){2}", "(?:a*){2}", "(?:a?){2,2}"] {
            let re = compile(&units(pattern), flags("")).unwrap();
            assert!(
                compile_program(&re.program).is_some(),
                "/{pattern}/ should compile"
            );
        }
    }

    #[test]
    fn a_long_unroll_declines_rather_than_growing_unbounded() {
        let re = compile(&units("a{200000}"), flags("")).unwrap();
        assert!(compile_program(&re.program).is_none());
    }

    #[test]
    fn lazy_zero_caps_matches_materialized_semantics() {
        assert!(matches!(Caps::new(0), Caps::Empty));
        for n_slots in [4usize, 20] {
            let mut caps = Caps::new(n_slots);
            assert!(matches!(caps, Caps::Zero(n) if n == n_slots));

            // A fresh buffer reads every slot as did-not-participate.
            for slot in 0..n_slots + 2 {
                assert_eq!(caps.get(slot), None);
            }
            assert_eq!(caps.get(usize::MAX), None);

            // Clearing and out-of-range writing leave it lazy.
            caps.clear(0);
            caps.clear(n_slots + 3);
            caps.set(n_slots, 7);
            caps.set(n_slots + 5, 7);
            assert!(matches!(caps, Caps::Zero(_)));
            for slot in 0..n_slots {
                assert_eq!(caps.get(slot), None);
            }

            // A clone taken while lazy is independent and stays lazy.
            let mut clone = caps.clone();
            assert!(matches!(clone, Caps::Zero(_)));
            assert_eq!(clone.get(0), None);

            // An in-range write materializes the right storage shape.
            let last = n_slots - 1;
            caps.set(last, 123);
            if n_slots <= INLINE_SLOTS {
                assert!(matches!(caps, Caps::Inline(_)));
            } else {
                assert!(matches!(caps, Caps::Heap(_)));
            }
            assert_eq!(caps.get(last), Some(123));
            assert_eq!(caps.get(0), None);
            assert_eq!(clone.get(last), None, "clone must not observe the write");
            clone.set(last, 456);
            assert_eq!(caps.get(last), Some(123));
            assert_eq!(clone.get(last), Some(456));

            // Writes beyond the materialized storage are ignored (the inline
            // array has `INLINE_SLOTS` entries, the heap slice exactly
            // `n_slots`).
            let beyond = if n_slots <= INLINE_SLOTS {
                INLINE_SLOTS
            } else {
                n_slots
            };
            caps.set(beyond, 9);
            caps.set(beyond + 1, 9);
            assert_eq!(caps.get(beyond), None);
            assert_eq!(caps.get(beyond + 1), None);

            // In-place writes and clears on the materialized arms.
            caps.set(0, 1);
            caps.set(1, 2);
            assert_eq!(caps.get(0), Some(1));
            assert_eq!(caps.get(1), Some(2));
            caps.clear(0);
            assert_eq!(caps.get(0), None);
            assert_eq!(caps.get(1), Some(2));
            caps.clear(beyond + 1);
            assert_eq!(caps.get(1), Some(2));
        }
    }

    #[test]
    fn scratch_reuse_over_failing_positions_agrees_with_the_ast() {
        // > 64 instructions so the heap visited buffer is used, and the
        // alternation makes the search try many positions that fail.
        let pattern = "(ab|cd|ef|gh|ij|kl|mn|op|qr|st|uv|wx|yz){2,}";
        let re = compile(&units(pattern), flags("")).unwrap();
        let program = compile_program(&re.program).unwrap();
        assert!(program.scan.is_none());
        assert!(
            program.insts.len() > 64,
            "expected > 64 instructions, got {}",
            program.insts.len()
        );

        let mut failing = String::new();
        for _ in 0..100 {
            failing.push_str("az");
        }
        let mut matching = failing.clone();
        matching.push_str("yzab");

        for text in [failing.as_str(), matching.as_str()] {
            let input = units(text);
            for round in 0..2 {
                assert_eq!(
                    engine::search(&re, &input, 0),
                    search(&re, &program, &input, 0),
                    "search mismatch for {text:?} (round {round})"
                );
                assert_eq!(
                    engine::search_end(&re, &input, 0),
                    search_end(&re, &program, &input, 0),
                    "search_end mismatch for {text:?} (round {round})"
                );
            }
        }
    }

    #[test]
    fn boolean_lane_agrees_with_the_ast_for_large_capture_sets() {
        // Nine groups means eighteen slots, above the inline capacity, so the
        // capturing lane takes the heap arm of `Caps`; the boolean lane must
        // still produce the same end positions without materializing it.
        let pattern = "x(a)(b)(c)(d)(e)(f)(g)(h)(i)y";
        let re = compile(&units(pattern), flags("")).unwrap();
        let program = compile_program(&re.program).unwrap();
        assert!(program.scan.is_none());
        assert!(2 * re.capturing_groups > INLINE_SLOTS);
        for text in [
            "xabcdefghiy",
            "zzxabcdefghiyzz",
            "xabcdefghiz",
            "xabcdefghi",
            "abcdefghiy",
            "",
        ] {
            let input = units(text);
            for start in 0..=input.len() {
                assert_eq!(
                    engine::search_end(&re, &input, start),
                    search_end(&re, &program, &input, start),
                    "search_end mismatch for {text:?} at {start}"
                );
                assert_eq!(
                    engine::exec_end(&re, &input, start),
                    exec_end(&re, &program, &input, start),
                    "exec_end mismatch for {text:?} at {start}"
                );
                assert_eq!(
                    engine::search(&re, &input, start),
                    search(&re, &program, &input, start),
                    "search mismatch for {text:?} at {start}"
                );
            }
        }
    }

    #[test]
    fn the_scratch_stress_pattern_is_vm_selected_and_over_the_inline_window() {
        let pattern = "(abcdefghij(b+)klmnopqrstuvwxyzabcdefghij){2,}";
        let re = compile(&units(pattern), flags("")).unwrap();
        let program = compile_program(&re.program).unwrap();
        assert!(program.scan.is_none());
        assert!(auto_prefers_vm(&re.program));
        assert!(
            program.insts.len() > 64,
            "expected > 64 instructions, got {}",
            program.insts.len()
        );
        let input: Vec<u16> = "a!".repeat(50).encode_utf16().collect();
        assert_eq!(
            engine::search(&re, &input, 0),
            search(&re, &program, &input, 0)
        );
        assert!(search(&re, &program, &input, 0).is_none());
    }

    #[test]
    fn simple_repeat_shapes_use_the_scan_plan() {
        for (pattern, flag_text) in [
            ("a+", ""),
            ("a*", ""),
            ("a{2,}", ""),
            ("a+?", ""),
            ("[a-z]+", ""),
            ("[a-z]+?", ""),
            ("\\p{L}+", "u"),
            (".+", ""),
            ("(a+)", ""),
            ("((a)+)", ""),
            ("(ab)+", ""),
            ("((ab)+)", ""),
            ("(a(b))+", ""),
            ("(?:ab)+", ""),
            ("a*$", ""),
            ("^a+$", "m"),
            ("\\ba+", ""),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            let program = compile_program(&re.program).unwrap();
            assert!(
                program.scan.is_some(),
                "/{pattern}/{flag_text} should use the scan plan"
            );
        }
        for (pattern, flag_text) in [
            ("a|b", ""),
            ("(a|b)+", ""),
            ("a+b", ""),
            ("(a+)+", ""),
            ("(a+){3,}b", ""),
            ("a{2,4}", ""),
            ("a?", ""),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            if let Some(program) = compile_program(&re.program) {
                assert!(
                    program.scan.is_none(),
                    "/{pattern}/{flag_text} should use the general VM path"
                );
            }
        }
    }

    #[test]
    fn default_heuristic_picks_engine_by_shape() {
        for (pattern, flag_text) in [
            ("", ""),
            ("a", ""),
            (".", ""),
            ("[a-z]", ""),
            ("^", ""),
            ("$", ""),
            ("\\b", ""),
            ("\\B", ""),
            ("abc", ""),
            ("abc", "i"),
            ("a|b", ""),
            ("(foo|bar|baz|qux)", ""),
            ("(foo|bar)baz", ""),
            ("(a|b)?", ""),
            ("(a|b)?c", ""),
            ("a?b", ""),
            ("(a)?b", ""),
            ("a+b", ""),
            ("[a-z]+[0-9]+", ""),
            ("\\d{6}", ""),
            ("a*a*a*a*b", ""),
            ("a*a*b", ""),
            ("(a+)+b", ""),
            ("(\\d*)(\\D*)", "g"),
            ("\\bQBZPbageby_cynprubyqre\\b", ""),
            ("(?:(\\w+):\\/\\/)([^\\/:]*)(:(\\d+))?", ""),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                !selects(Mode::Auto, &re.program),
                "/{pattern}/{flag_text} should default to the AST engine"
            );
            assert!(!selects(Mode::Ast, &re.program));
            assert!(selects(Mode::Vm, &re.program));
        }
        for (pattern, flag_text) in [
            ("a+", ""),
            ("(ab)+", ""),
            ("a*$", ""),
            ("(a+)", ""),
            ("^a+$", "m"),
            ("\\s+", ""),
            ("\\p{L}+", "u"),
            ("(a+){3,}b", ""),
            ("(a+){2}b", ""),
            ("(a|aa)+$", ""),
            ("(a|b)+", ""),
            ("(?:(a)|b)*c", ""),
            ("(?:a|aa){2,}b", ""),
            ("(a|b){2}", ""),
            ("(a|b)+?", ""),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                selects(Mode::Auto, &re.program),
                "/{pattern}/{flag_text} should default to the VM"
            );
            assert!(selects(Mode::Vm, &re.program));
            assert!(!selects(Mode::Ast, &re.program));
        }
        assert_eq!(mode_from(None), Mode::Auto);
        assert_eq!(mode_from(Some("weird")), Mode::Auto);
        for forced_ast in ["0", "false", "off", "no"] {
            assert_eq!(mode_from(Some(forced_ast)), Mode::Ast);
        }
        for forced_vm in ["1", "true", "on", "yes"] {
            assert_eq!(mode_from(Some(forced_vm)), Mode::Vm);
        }
    }

    #[test]
    fn alternation_under_repeat_selects_the_general_vm() {
        for (pattern, flag_text) in [
            ("(a|aa)+$", ""),
            ("(a|b)+", ""),
            ("(?:(a)|b)*c", ""),
            ("(?:a|aa){2,}b", ""),
            ("(a|b){2}", ""),
            ("(?:(a)|b)+?", "i"),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                selects(Mode::Auto, &re.program),
                "/{pattern}/{flag_text} should default to the VM"
            );
            let program = compile_program(&re.program)
                .unwrap_or_else(|| panic!("/{pattern}/{flag_text} should compile for the VM"));
            assert!(
                program.scan.is_none(),
                "/{pattern}/{flag_text} expected general VM"
            );
        }
        for (pattern, flag_text) in [
            ("(a|b)?", ""),
            ("(a|b)?c", ""),
            ("(a|b)", ""),
            ("(foo|bar)baz", ""),
            ("(a+)+b", ""),
        ] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                !selects(Mode::Auto, &re.program),
                "/{pattern}/{flag_text} should stay on the AST engine"
            );
        }
    }

    #[test]
    fn declined_constructs_stay_on_the_ast_engine() {
        for (pattern, flag_text) in [("(a+)\\1", ""), ("(?=a)a", ""), ("(?<=a)b", "")] {
            let re = compile(&units(pattern), flags(flag_text)).unwrap();
            assert!(
                !selects(Mode::Auto, &re.program),
                "/{pattern}/{flag_text} should default to the AST engine"
            );
            assert!(
                compile_program(&re.program).is_none(),
                "/{pattern}/{flag_text} should be declined by the VM"
            );
        }
    }

    /// A deterministic pseudo-random generator over the VM's grammar. It keeps
    /// clear of the declined constructs so every generated pattern exercises
    /// the VM path and the differential actually compares two engines.
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed | 1)
        }

        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn generate_atom(rng: &mut Rng, depth: u32) -> String {
        let choices = if depth > 0 { 14 } else { 12 };
        match rng.below(choices) {
            0 => "a".to_string(),
            1 => "b".to_string(),
            2 => "c".to_string(),
            3 => ".".to_string(),
            4 => "[ab]".to_string(),
            5 => "[^a]".to_string(),
            6 => "[a-c]".to_string(),
            7 => "\\d".to_string(),
            8 => "\\w".to_string(),
            9 => "\\s".to_string(),
            10 => "[0-9]".to_string(),
            11 => "(?:a|b)".to_string(),
            12 => format!("({})", generate_expr(rng, depth - 1)),
            _ => format!("(?:{})", generate_expr(rng, depth - 1)),
        }
    }

    fn generate_term(rng: &mut Rng, depth: u32) -> String {
        // Assertions are emitted unquantified (an assertion quantifier is only
        // legal in legacy Annex B and would muddy the generator).
        if rng.below(6) == 0 {
            return match rng.below(4) {
                0 => "^".to_string(),
                1 => "$".to_string(),
                2 => "\\b".to_string(),
                _ => "\\B".to_string(),
            };
        }
        let mut term = generate_atom(rng, depth);
        term.push_str(match rng.below(9) {
            0 => "",
            1 => "*",
            2 => "+",
            3 => "?",
            4 => "*?",
            5 => "+?",
            6 => "??",
            7 => "{0,2}",
            _ => "{1,3}",
        });
        term
    }

    fn generate_expr(rng: &mut Rng, depth: u32) -> String {
        let terms = 1 + rng.below(3);
        (0..terms).map(|_| generate_term(rng, depth)).collect()
    }

    #[test]
    fn vm_agrees_with_the_ast_engine_on_random_patterns() {
        let mut rng = Rng::new(0x9E37_79B9_7F4A_7C15);
        let flag_choices = ["", "i", "m", "u", "iu", "mu"];
        let alphabet = ['a', 'b', 'c', '1', ' ', '\n', '\u{1F600}'];
        let mut compiled = 0usize;
        for case in 0..1200 {
            let pattern = generate_expr(&mut rng, 2);
            let flag_text = flag_choices[rng.below(flag_choices.len() as u64) as usize];
            let re = match compile(&units(&pattern), flags(flag_text)) {
                Ok(re) => re,
                // The generator should only produce valid patterns; skip a
                // surprise rather than fail on the generator itself.
                Err(_) => continue,
            };
            // A capture-bearing optional repeat over a nullable body is
            // deliberately declined; skip those generated cases.
            let Some(program) = compile_program(&re.program) else {
                continue;
            };
            compiled += 1;
            let input_len = rng.below(7) as usize;
            let input: Vec<u16> = (0..input_len)
                .flat_map(|_| {
                    let c = alphabet[rng.below(alphabet.len() as u64) as usize];
                    let mut buf = [0u16; 2];
                    let len = c.encode_utf16(&mut buf).len();
                    buf[..len].to_vec()
                })
                .collect();
            for start in 0..=input.len() {
                assert_eq!(
                    engine::exec(&re, &input, start),
                    exec(&re, &program, &input, start),
                    "exec mismatch (case {case}): /{pattern}/{flag_text} on {input:?} at {start}"
                );
                assert_eq!(
                    engine::search(&re, &input, start),
                    search(&re, &program, &input, start),
                    "search mismatch (case {case}): /{pattern}/{flag_text} on {input:?} at {start}"
                );
            }
        }
        assert!(
            compiled > 50,
            "only {compiled} random patterns exercised the VM"
        );
    }
}
