//! Manual performance harness for the RegExp engine. Not part of the normal
//! test run: `cargo test -p regexp --release --test perf -- --ignored --nocapture`.
//!
//! Criterion would need a network fetch, so this uses a plain wall-clock loop.

use regexp::{Flags, compile};
use std::time::Instant;

/// A counting global allocator, so a per-call allocation is visible as a number
/// instead of inferred from a time delta.
struct Counting;

static ALLOCS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Measure the allocations one engine call performs.
fn measure_allocs(mut f: impl FnMut()) -> f64 {
    const ITERS: usize = 1000;
    for _ in 0..10 {
        f();
    }
    let start = ALLOCS.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..ITERS {
        f();
    }
    let end = ALLOCS.load(std::sync::atomic::Ordering::Relaxed);
    (end - start) as f64 / ITERS as f64
}

/// Report the allocations one engine call performs.
fn count_allocs(label: &str, f: impl FnMut()) -> f64 {
    let per_call = measure_allocs(f);
    println!("{label:<32} {per_call:.2} allocs/call");
    per_call
}

fn bench(name: &str, iters: u32, mut f: impl FnMut()) {
    let warmup = (iters / 20).max(1);
    for _ in 0..warmup {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let total = start.elapsed();
    let per = total / iters;
    println!(
        "{name:<32} {iters:>8} iters  {total:>12.3?} total  {:>10.1} ns/iter",
        per.as_nanos() as f64 / 1.0,
    );
    println!();
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn re(pattern: &str, flags: &str) -> regexp::Regex {
    compile(&utf16(pattern), Flags::parse(&utf16(flags)).unwrap()).unwrap()
}

/// The runtime's search path (RegExpBuiltinExec): the engine's leftmost
/// search with its leading-char prefilter.
fn runtime_search(re: &regexp::Regex, input: &[u16]) -> Option<(usize, usize)> {
    match re.search_at(input, 0) {
        Some((index, m)) => Some((index, m[0]?.1)),
        None => None,
    }
}

#[test]
#[ignore]
fn perf() {
    let forced_ast = matches!(
        std::env::var("SLAG_REGEXP_VM").as_deref(),
        Ok("0") | Ok("false") | Ok("off") | Ok("no")
    );
    // The `test` shape the corpus measures: a tiny input, a tiny pattern, so
    // the number is per-call engine setup plus one match.
    {
        let r = re("a", "");
        let input = utf16("abcdefgh");
        count_allocs("allocs: test /a/ on 8 units", || {
            let _ = r.search_end_at(&input, 0);
        });
        let r3 = re("[a-z]+", "");
        count_allocs("allocs: test /[a-z]+/ on 8 units", || {
            let _ = r3.search_end_at(&input, 0);
        });
        let a10k: Vec<u16> = vec![b'a' as u16; 10_000];
        let cap = re("(a+)", "");
        let cap_boolean = count_allocs("allocs: /(a+)/ match_end_at", || {
            let _ = cap.match_end_at(&a10k, 0);
        });
        let cap_exec = count_allocs("allocs: /(a+)/ exec", || {
            let m = cap.exec(&a10k, 0).unwrap();
            assert_eq!(m[1], Some((0, a10k.len())));
        });
        if !forced_ast {
            assert_eq!(cap_boolean, 0.0, "capture repeat boolean lane allocates");
            assert_eq!(cap_exec, 1.0, "exec should only allocate the result vector");
        }
        let ab: Vec<u16> = "ab".repeat(5_000).encode_utf16().collect();
        let ab_cap = re("(ab)+", "");
        let ab_boolean = count_allocs("allocs: /(ab)+/ match_end_at", || {
            let _ = ab_cap.match_end_at(&ab, 0);
        });
        if !forced_ast {
            assert_eq!(ab_boolean, 0.0, "linear capture repeat allocates");
        }
        let empty0: Vec<u16> = Vec::new();
        count_allocs("allocs: test /a/ on empty", || {
            let _ = r.search_end_at(&empty0, 0);
        });
        bench("test /a/ on 8 units (search_end_at)", 1_000_000, || {
            let _ = r.search_end_at(&input, 0);
        });
        let r2 = re("[a-z]+", "");
        bench("test /[a-z]+/ on 8 units", 1_000_000, || {
            let _ = r2.search_end_at(&input, 0);
        });
        let empty: Vec<u16> = Vec::new();
        bench("test /a/ on empty (setup only)", 1_000_000, || {
            let _ = r.search_end_at(&empty, 0);
        });
    }
    // Search-loop cost over a long input.
    {
        let input: Vec<u16> = vec![b'x' as u16; 100_000];
        let re = re("abc", "");
        bench("literal /abc/ no match 100k", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // P1: the prefilter's first unit matches at every position, so the
        // matcher is attempted 100k times and fails after one character.
        let input: Vec<u16> = vec![b'a' as u16; 100_000];
        let re = re("ab", "");
        bench("literal /ab/ on 100k a (fail)", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // P4: a multi-unit literal prefix turns this into a single scan for
        // the prefix with no matcher attempts.
        let input: Vec<u16> = vec![b'a' as u16; 100_000];
        let re = re("abc", "");
        bench("literal /abc/ on 100k a (fail)", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // P4: the prefix occurs only at the end of the text.
        let mut input: Vec<u16> = vec![b'a' as u16; 100_000];
        input.extend(utf16("abc"));
        let re = re("abc", "");
        bench("literal /abc/ on 100k random-ish (late hit)", 20, || {
            assert!(runtime_search(&re, &input).is_some());
        });
    }
    {
        // P4: mandatory literal `ab` from the `a` plus `b+` (min 1).
        let input: Vec<u16> = vec![b'a' as u16; 100_000];
        let re = re("ab+c", "");
        bench("literal /ab+c/ on 100k a (fail)", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // P1: more capture slots than the inline cap; each candidate fails
        // after matching all nine groups.
        let input: Vec<u16> = "xabcdefghi!".repeat(100).encode_utf16().collect();
        let re = re("x(a)(b)(c)(d)(e)(f)(g)(h)(i)y", "");
        bench("9-capture fail 1k", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // P5: the same shape through the boolean lane, which skips Save/Clear
        // and never materializes the eighteen-slot capture buffer.
        let input: Vec<u16> = "xabcdefghi!".repeat(100).encode_utf16().collect();
        let re = re("x(a)(b)(c)(d)(e)(f)(g)(h)(i)y", "");
        bench("9-capture boolean 1k", 20, || {
            assert!(re.search_end_at(&input, 0).is_none());
        });
    }
    {
        let mut input: Vec<u16> = vec![b'x' as u16; 100_000];
        input.extend(utf16("abc"));
        let re = re("abc", "");
        bench("literal /abc/ match at end", 20, || {
            assert!(runtime_search(&re, &input).is_some());
        });
    }
    {
        let input: Vec<u16> = vec![b'x' as u16; 100_000];
        let re = re("(foo|bar|baz|qux|quux|corge|grault|garply|waldo|fred)", "");
        bench("alternation no match 100k", 20, || {
            assert!(runtime_search(&re, &input).is_none());
        });
    }
    {
        // The pattern matches empty at every position: worst case for the
        // search loop's per-attempt overhead (N matcher attempts, O(N); the
        // engine reuses its capture buffer across attempts).
        let input: Vec<u16> = vec![b'x' as u16; 200_000];
        let re = re("a*", "");
        bench("empty-match /a*/ every pos 200k", 3, || {
            let mut index = 0;
            let mut count = 0u32;
            while let Some((i, m)) = re.search_at(&input, index) {
                let _ = m;
                count += 1;
                if i >= input.len() {
                    break;
                }
                index = re.advance_string_index(&input, i);
            }
            assert_eq!(count, input.len() as u32 + 1);
        });
    }

    // Atom-level matching cost.
    {
        let input: Vec<u16> = vec![b'a' as u16; 200_000];
        let re = re("a+", "");
        bench("greedy repeat /a+/ on 200k", 3, || {
            let m = re.exec(&input, 0).unwrap();
            assert_eq!(m[0], Some((0, input.len())));
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 10_000];
        let re = re("(a+)", "");
        bench("greedy capture /(a+)/ on 10k", 20, || {
            let m = re.exec(&input, 0).unwrap();
            assert_eq!(m[1], Some((0, input.len())));
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 100_000];
        let re = re("a*$", "");
        bench("greedy repeat /a*$/ on 100k", 3, || {
            assert!(re.exec(&input, 0).is_some());
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 50_000];
        let re = re("[a-zA-Z_0-9]+", "");
        bench("class repeat /[a-zA-Z_0-9]+/ 50k", 5, || {
            assert!(re.exec(&input, 0).is_some());
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 1_000_000];
        let re = re("\\w+", "");
        bench("word repeat /\\w+/ on 1M", 3, || {
            assert!(re.exec(&input, 0).is_some());
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 20_000];
        let re = re("[\\w]+", "");
        bench("word predicate /[\\w]+/ bool 20k", 200, || {
            assert!(re.search_end_at(&input, 0).is_some());
        });
    }

    // Feature-specific cost.
    {
        let mut input: Vec<u16> = vec![b'x' as u16; 50_000];
        input.extend(utf16("ABCDEFGHIJ"));
        let re = re("abcdefghij", "i");
        bench("ignore-case /abcdefghij/i match at end", 20, || {
            assert!(runtime_search(&re, &input).is_some());
        });
    }
    {
        let input: Vec<u16> = vec![b'a' as u16; 200_000];
        let re = re("a+", "i");
        bench("ignore-case repeat /a+/i on 200k", 3, || {
            let m = re.exec(&input, 0).unwrap();
            assert_eq!(m[0], Some((0, input.len())));
        });
    }
    {
        let input: Vec<u16> = vec![b'A' as u16; 20_000];
        let re = re("\\p{L}+", "u");
        bench("unicode /\\p{L}+/u on 20k", 3, || {
            assert!(re.exec(&input, 0).is_some());
        });
    }
    {
        let mut input: Vec<u16> = vec![b'a' as u16; 10_000];
        input.push(b'b' as u16);
        input.extend(utf16("aaaa"));
        let re = re("(a+)b\\1", "");
        bench("backref /(a+)b\\1/ on 10k", 10, || {
            assert!(re.exec(&input, 0).is_some());
        });
    }
    {
        // Pathological: exponential backtracking is inherent to the
        // backtracking design (V8/PCRE blow up here too). Documented for
        // reference; not expected to be fast.
        let mut input: Vec<u16> = vec![b'a' as u16; 20];
        input.push(b'c' as u16);
        let re = re("a*a*a*a*b", "");
        bench("pathological /a*a*a*a*b/ on 20", 3, || {
            let _ = re.exec(&input, 0);
        });
    }

    // Predicate-class prefilter (R3): `\d` now contributes its leading-char
    // set, so non-digit positions are skipped.
    {
        let mut input: Vec<u16> = vec![b'x' as u16; 100_000];
        input.extend(utf16("123456"));
        let re = re("\\d{6}", "");
        bench("digit /\\d{6}/ match at end", 20, || {
            assert!(runtime_search(&re, &input).is_some());
        });
    }

    // Linear-sequence capture repeat (R4).
    {
        let input: Vec<u16> = "ab".repeat(100_000).encode_utf16().collect();
        let re = re("(ab)+", "");
        bench("linear repeat /(ab)+/ on 200k", 3, || {
            let m = re.exec(&input, 0).unwrap();
            assert_eq!(m[1], Some((input.len() - 2, input.len())));
        });
    }

    // R5.2 failure memo: catastrophic nested repeats are polynomial now.
    {
        for n in [25, 50, 100] {
            let input: Vec<u16> = "a".repeat(n).encode_utf16().collect();
            let re = re("(a+)+b", "");
            bench("memoized /(a+)+b/ no match", 3, || {
                assert!(re.exec(&input, 0).is_none());
            });
        }
        let input: Vec<u16> = "a".repeat(100).encode_utf16().collect();
        let re2 = re("(?:a*)*b", "");
        bench("memoized /(?:a*)*b/ no match 100", 3, || {
            assert!(re2.exec(&input, 0).is_none());
        });
        // A `{2,}`-or-tighter ancestor disables the exhausted memo (the
        // continuation depends on its iteration count); correctness holds,
        // but the input here is small on purpose.
        let input: Vec<u16> = "a".repeat(12).encode_utf16().collect();
        let re3 = re("(a+){3,}b", "");
        bench("ungated /(a+){3,}b/ no match 12", 3, || {
            assert!(re3.exec(&input, 0).is_none());
        });
    }

    // Compile cost.
    {
        // P8: cold predicate compile. `\p{Script=Greek}` is not used anywhere
        // earlier in this process, so this first compile pays the predicate's
        // range resolution.
        let greek_pattern = utf16("\\p{Script=Greek}+");
        let greek_flags = Flags::parse(&utf16("u")).unwrap();
        let start = Instant::now();
        compile(&greek_pattern, greek_flags).unwrap();
        let cold_ns = start.elapsed().as_nanos() as f64;
        println!("compile script greek cold       1 compile    {cold_ns:>10.1} ns/iter");
        println!();
        bench("compile script greek warm 10k", 10_000, || {
            compile(&greek_pattern, greek_flags).unwrap();
        });

        // P8: a folded class with 63 members exercises first_char_analysis'
        // folded-class path (one fold_class lookup per member).
        let folded_pattern = utf16("[a-zA-Z0-9_]+");
        let folded_flags = Flags::parse(&utf16("i")).unwrap();
        bench("compile folded class 10k", 10_000, || {
            compile(&folded_pattern, folded_flags).unwrap();
        });

        let pattern = utf16("(?<year>\\d{4})-(?<month>\\d{2})-(?<day>\\d{2})");
        let flags = Flags::parse(&utf16("u")).unwrap();
        bench("compile date regex 10k", 10_000, || {
            compile(&pattern, flags).unwrap();
        });

        // P8b: `\w`/`\W` and `\d` under ignore-case used to run full
        // 1.1M-code-point predicate scans (and a full-space fold) per
        // compile; the primitive predicates now have exact base ranges and
        // the full-space fold is the identity.
        let word_wild = utf16("\\?[\\w\\W]*(selinux|apparmor|seccomp)=([^&#]*)");
        let word_wild_flags = Flags::parse(&utf16("i")).unwrap();
        bench("compile word class fold 10k", 10_000, || {
            compile(&word_wild, word_wild_flags).unwrap();
        });
        let digit_fold = utf16("\\d+");
        let digit_fold_flags = Flags::parse(&utf16("i")).unwrap();
        bench("compile digit class fold 10k", 10_000, || {
            compile(&digit_fold, digit_fold_flags).unwrap();
        });
    }

    // P1: a VM-selected pattern whose program exceeds the 64-instruction
    // inline visited window. Before the scratch was hoisted, every failed
    // candidate position allocated and re-zeroed a visited vector; now the
    // scratch (and its visited buffer/spill) is reused across calls.
    {
        let nested = re("(abcdefghij(b+)klmnopqrstuvwxyzabcdefghij){2,}", "");
        let failing: Vec<u16> = "a!".repeat(500).encode_utf16().collect();
        let nested_allocs = count_allocs("allocs: P1 >64-inst VM no match", || {
            assert!(nested.search_at(&failing, 0).is_none());
        });
        if !forced_ast {
            assert_eq!(nested_allocs, 0.0, "VM scratch reuse should not allocate");
        }
    }

    // P5: the boolean lane over a capture-bearing VM program (nine groups, so
    // the capturing lane takes `Caps`'s heap arm). `Save`/`Clear` are skipped
    // and the buffer stays empty, so the call allocates nothing.
    {
        let nine = re("x(a)(b)(c)(d)(e)(f)(g)(h)(i)y", "");
        let input: Vec<u16> = "xabcdefghi!".repeat(100).encode_utf16().collect();
        let nine_search = count_allocs("allocs: P5 9-capture search_end_at", || {
            assert!(nine.search_end_at(&input, 0).is_none());
        });
        let nine_match = count_allocs("allocs: P5 9-capture match_end_at", || {
            assert!(nine.match_end_at(&input, 0).is_none());
        });
        if !forced_ast {
            assert_eq!(
                nine_search, 0.0,
                "boolean search_end_at should not allocate"
            );
            assert_eq!(nine_match, 0.0, "boolean match_end_at should not allocate");
        }
    }

    // P6: an alternation under a repeat is VM-selected; the AST engine
    // snapshots a choice per iteration, while the boolean VM lane allocates
    // nothing.
    {
        let alt_rep = re("(a|b)+", "");
        let alt_input: Vec<u16> = "ab".repeat(50).encode_utf16().collect();
        let alt_allocs = count_allocs("allocs: P6 /(a|b)+/ boolean", || {
            assert!(alt_rep.search_end_at(&alt_input, 0).is_some());
        });
        if forced_ast {
            assert!(alt_allocs > 0.0, "AST alternation repeat should allocate");
        } else {
            assert_eq!(alt_allocs, 0.0, "VM alternation repeat should not allocate");
        }
    }

    // P7: pooled continuation slots. `(a+)+b` failing at n=30 stays on the AST
    // engine in every mode; it allocated one `Rc<[Task]>` per choice before
    // pooling (measured 711 allocs/call) and now allocates only the pooled
    // slot buffers and the per-invocation `consumed` snapshot (measured 166).
    {
        let nested = re("(a+)+b", "");
        let input: Vec<u16> = "a".repeat(30).encode_utf16().collect();
        let nested_allocs = count_allocs("allocs: P7 /(a+)+b/ fail n=30", || {
            assert!(nested.search_end_at(&input, 0).is_none());
        });
        assert!(
            nested_allocs < 400.0,
            "AST nested-repeat choices should reuse pooled continuations"
        );
    }

    // P7: a lookahead inside a repeat truncates its sub-match's choices on
    // every iteration. Before pooling, every truncated choice had allocated
    // its own continuation snapshot (measured 26,409 allocs/call for the
    // failing ab*20 input); releasing the slot for reuse brings it to 101.
    {
        let look = re("(?:(?=(?:a|b)+)[ab])+z", "");
        let input: Vec<u16> = "ab".repeat(20).encode_utf16().collect();
        let look_allocs = count_allocs("allocs: P7 lookahead-under-repeat", || {
            assert!(look.search_end_at(&input, 0).is_none());
        });
        assert!(
            look_allocs < 1_000.0,
            "truncated lookaround choices should return their slots to the pool"
        );
    }
}
