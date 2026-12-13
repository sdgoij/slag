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

use crate::engine::{canonicalize, class_membership, ranges_contain, read_char_at};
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

/// Compile `node` to an [`Inst`] program, or `None` when it uses a construct
/// the VM does not implement (backreference, lookaround, or a `\q{…}` string
/// class) or the unroll would exceed [`MAX_INSTS`].
pub(crate) fn compile_program(node: &Node) -> Option<Vec<Inst>> {
    let mut compiler = Compiler {
        insts: Vec::new(),
        declined: false,
    };
    compiler.compile(node)?;
    compiler.emit(Inst::Match)?;
    if compiler.declined {
        return None;
    }
    Some(compiler.insts)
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
    caps: Vec<Option<usize>>,
}

/// The result of one anchored VM attempt.
struct Run {
    end: usize,
    caps: Vec<Option<usize>>,
}

/// Run the program anchored at `start`, returning the end position plus the
/// capture slots of the highest-priority accepting path.
fn run(
    insts: &[Inst],
    input: &[u16],
    start: usize,
    unicode: bool,
    n_captures: usize,
) -> Option<Run> {
    if insts.is_empty() {
        return None;
    }
    let initial_caps = if n_captures == 0 {
        Vec::new()
    } else {
        vec![None; 2 * n_captures]
    };
    let mut visited = vec![0u32; insts.len()];
    let mut generation: u32 = 1;
    let mut clist: Vec<Thread> = Vec::new();
    let mut nlist: Vec<Thread> = Vec::new();
    // One scratch stack reused by every closure in this attempt: allocating it
    // per consumed character would dominate a long repeat.
    let mut closure: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
    add_thread(
        &mut clist,
        insts,
        &mut visited,
        generation,
        0,
        initial_caps,
        start,
        input,
        unicode,
        &mut closure,
    );

    let mut matched: Option<Run> = None;
    let mut pos = start;
    loop {
        if clist.is_empty() {
            break;
        }
        generation = generation.wrapping_add(1);
        if generation == 0 {
            visited.iter_mut().for_each(|v| *v = 0);
            generation = 1;
        }
        nlist.clear();
        let next = read_char_at(input, pos, unicode);
        let mut consumed = false;
        for thread in &clist {
            match &insts[thread.pc] {
                Inst::Match => {
                    // This is the highest-priority accepting thread at this
                    // position. Threads below it are lower priority and can
                    // never improve the result, so stop here and keep only the
                    // higher-priority threads already added to `nlist`.
                    matched = Some(Run {
                        end: pos,
                        caps: thread.caps.clone(),
                    });
                    break;
                }
                inst => {
                    if let Some((c, len)) = next
                        && inst_matches(inst, c, unicode)
                    {
                        consumed = true;
                        add_thread(
                            &mut nlist,
                            insts,
                            &mut visited,
                            generation,
                            thread.pc + 1,
                            thread.caps.clone(),
                            pos + len,
                            input,
                            unicode,
                            &mut closure,
                        );
                    }
                }
            }
        }
        if !consumed {
            break;
        }
        debug_assert!(nlist.is_empty() || next.is_some());
        // Every thread that consumed at `pos` advanced by the same number of
        // units (the length of the input character at `pos`).
        pos += next.map(|(_, len)| len).unwrap_or(1);
        if nlist.is_empty() {
            break;
        }
        std::mem::swap(&mut clist, &mut nlist);
    }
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
    list: &mut Vec<Thread>,
    insts: &[Inst],
    visited: &mut [u32],
    generation: u32,
    start_pc: usize,
    caps: Vec<Option<usize>>,
    pos: usize,
    input: &[u16],
    unicode: bool,
    stack: &mut Vec<(usize, Vec<Option<usize>>)>,
) {
    stack.clear();
    stack.push((start_pc, caps));
    while let Some((pc, caps)) = stack.pop() {
        if visited[pc] == generation {
            continue;
        }
        visited[pc] = generation;
        match &insts[pc] {
            Inst::Jmp(target) => stack.push((*target, caps)),
            Inst::Split { first, second } => {
                // Depth-first, first branch first, so the stack (LIFO) pushes
                // the second branch underneath.
                stack.push((*second, caps.clone()));
                stack.push((*first, caps));
            }
            Inst::Save(slot) => {
                let mut next = caps;
                next[*slot] = Some(pos);
                stack.push((pc + 1, next));
            }
            Inst::Clear(slot) => {
                let mut next = caps;
                next[*slot] = None;
                stack.push((pc + 1, next));
            }
            Inst::Start { multiline } => {
                if pos == 0
                    || (*multiline && pos > 0 && is_line_terminator_at(input, unicode, pos - 1))
                {
                    stack.push((pc + 1, caps));
                }
            }
            Inst::End { multiline } => {
                if pos == input.len()
                    || (*multiline
                        && pos < input.len()
                        && is_line_terminator_at(input, unicode, pos))
                {
                    stack.push((pc + 1, caps));
                }
            }
            Inst::WordBoundary { extra_folded } => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                if before != after {
                    stack.push((pc + 1, caps));
                }
            }
            Inst::NotWordBoundary { extra_folded } => {
                let before = pos > 0 && is_word_char_at(input, unicode, pos - 1, *extra_folded);
                let after =
                    pos < input.len() && is_word_char_at(input, unicode, pos, *extra_folded);
                if before == after {
                    stack.push((pc + 1, caps));
                }
            }
            // Consuming instructions and Match are the thread-list leaves.
            Inst::Char { .. } | Inst::Any { .. } | Inst::Class(_) | Inst::Match => {
                list.push(Thread { pc, caps });
            }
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
        let start_slot = run.caps.get(base).copied().flatten();
        let end_slot = run.caps.get(base + 1).copied().flatten();
        if let (Some(s), Some(e)) = (start_slot, end_slot) {
            *slot = Some((s.min(e), s.max(e)));
        }
    }
    out
}

/// The leftmost search shared by the VM entry points: advance `index` until an
/// anchored attempt matches, applying the pattern's leading-unit prefilter and
/// the spec's AdvanceStringIndex step.
fn search_run(re: &Regex, insts: &[Inst], input: &[u16], start: usize) -> Option<(usize, Run)> {
    let unicode = re.flags.has_unicode();
    let mut index = start;
    while index <= input.len() {
        if let Some(set) = &re.prefilter
            && index < input.len()
            && !ranges_contain(set, input[index] as u32)
        {
            index = re.advance_string_index(input, index);
            continue;
        }
        if let Some(run) = run(insts, input, index, unicode, re.capturing_groups) {
            return Some((index, run));
        }
        if index >= input.len() {
            break;
        }
        index = re.advance_string_index(input, index);
    }
    None
}

pub(crate) fn exec(
    re: &Regex,
    insts: &[Inst],
    input: &[u16],
    start: usize,
) -> Option<crate::Match> {
    let unicode = re.flags.has_unicode();
    let run = run(insts, input, start, unicode, re.capturing_groups)?;
    Some(to_match(re, &run, start))
}

pub(crate) fn exec_end(re: &Regex, insts: &[Inst], input: &[u16], start: usize) -> Option<usize> {
    let unicode = re.flags.has_unicode();
    run(insts, input, start, unicode, re.capturing_groups).map(|run| run.end)
}

pub(crate) fn search(
    re: &Regex,
    insts: &[Inst],
    input: &[u16],
    start: usize,
) -> Option<(usize, crate::Match)> {
    let (index, run) = search_run(re, insts, input, start)?;
    Some((index, to_match(re, &run, index)))
}

pub(crate) fn search_end(
    re: &Regex,
    insts: &[Inst],
    input: &[u16],
    start: usize,
) -> Option<(usize, usize)> {
    let (index, run) = search_run(re, insts, input, start)?;
    Some((index, run.end))
}

/// Whether the VM seam is on. `SLAG_REGEXP_VM` is read once (default off);
/// `SLAG_REGEXP_VM=1` opts in. Default off until the capture and simple-loop
/// paths are competitive; see `.agents/notes/regexp-vm.md`.
pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("SLAG_REGEXP_VM").as_deref(),
            Ok("1") | Ok("true") | Ok("on") | Ok("yes")
        )
    })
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
            ("(ab)+", ""),
            ("(?:ab)+", ""),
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
            "abbabb",
            "xyz",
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
