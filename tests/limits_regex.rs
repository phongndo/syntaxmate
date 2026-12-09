//! Regex resource limits seen through the public tokenizer API: work that
//! hits a limit must end promptly in a `Degraded` line, never a panic, an
//! abort, a hang, or a silent `Complete`.
//!
//! Heap bytes come from a per-thread counting allocator, so tests running in
//! parallel do not disturb each other's measurements.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::{Duration, Instant},
};

use syntaxmate::{GrammarRegistry, HighlightStatus, Tokenizer, TokenizerOptions};

/// Generous bound for work that used to take seconds to minutes; unoptimized
/// test builds on a busy machine stay far below it.
const PROMPT: Duration = Duration::from_secs(3);

struct PeakCountingAllocator;

thread_local! {
    static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
    static PEAK_BYTES: Cell<isize> = const { Cell::new(0) };
}

fn adjust_live_bytes(delta: isize) {
    // Allocations during thread teardown have no counter left to update.
    let _ = LIVE_BYTES.try_with(|live| {
        let now = live.get() + delta;
        live.set(now);
        let _ = PEAK_BYTES.try_with(|peak| peak.set(peak.get().max(now)));
    });
}

unsafe impl GlobalAlloc for PeakCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let allocation = unsafe { System.alloc(layout) };
        if !allocation.is_null() {
            adjust_live_bytes(layout.size() as isize);
        }
        allocation
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let allocation = unsafe { System.alloc_zeroed(layout) };
        if !allocation.is_null() {
            adjust_live_bytes(layout.size() as isize);
        }
        allocation
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        adjust_live_bytes(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        let allocation = unsafe { System.realloc(ptr, old, new_size) };
        if !allocation.is_null() {
            adjust_live_bytes(new_size as isize - old.size() as isize);
        }
        allocation
    }
}

#[global_allocator]
static ALLOCATOR: PeakCountingAllocator = PeakCountingAllocator;

const MIB: isize = 1024 * 1024;

/// Runs `f` and returns its result with the most heap the current thread
/// held at once meanwhile, beyond what it held when `f` started.
fn peak_bytes_during<T>(f: impl FnOnce() -> T) -> (T, isize) {
    let base = LIVE_BYTES.with(Cell::get);
    PEAK_BYTES.with(|peak| peak.set(base));
    let result = f();
    (result, PEAK_BYTES.with(Cell::get) - base)
}

fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("string serializes")
}

fn grammar(rules: &[&str]) -> String {
    format!(
        r#"{{"scopeName":"source.t","patterns":[{}]}}"#,
        rules.join(",")
    )
}

fn match_rule(pattern: &str, scope: &str) -> String {
    format!(r#"{{"match":{},"name":"{scope}"}}"#, json_string(pattern))
}

/// A rule that opens a frame at each `>`, kept while `condition` matches.
fn while_rule(condition: &str) -> String {
    format!(
        r#"{{"begin":">","while":{},"name":"w.t","patterns":[{{"include":"$self"}}]}}"#,
        json_string(condition)
    )
}

/// `count` empty groups: a capture slot each, which every state of the
/// pattern's evaluation carries, copies, and compares.
fn groups(count: usize) -> String {
    "()".repeat(count)
}

type Line = (HighlightStatus, Vec<(std::ops::Range<usize>, Vec<String>)>);

fn tokenize_with(grammar: &str, source: &str, diagnostics: bool) -> Vec<Line> {
    let mut registry = GrammarRegistry::new();
    let root = registry.add_json(grammar).expect("grammar");
    let mut tokenizer = Tokenizer::new(
        &registry,
        root,
        TokenizerOptions {
            max_line_bytes: 1 << 20,
            line_cache_entries: 0,
        },
    )
    .expect("tokenizer");
    #[cfg(feature = "diagnostics")]
    tokenizer.set_diagnostics_enabled(diagnostics);
    #[cfg(not(feature = "diagnostics"))]
    let _ = diagnostics;
    let document = tokenizer.tokenize(source);
    document
        .lines()
        .iter()
        .map(|line| {
            let tokens = line
                .tokens()
                .iter()
                .map(|token| {
                    let scopes = token.scopes().map(str::to_owned).collect();
                    (token.range(), scopes)
                })
                .collect();
            (line.status(), tokens)
        })
        .collect()
}

fn tokenize(grammar: &str, source: &str) -> Vec<Line> {
    tokenize_with(grammar, source, false)
}

/// Runs `f` on a 2 MiB thread, the smallest stack the depth limits are sized
/// for, so an overflow fails the test instead of aborting the process.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(f)
        .expect("thread starts")
        .join()
        .expect("thread returns")
}

fn scopes_of(line: &Line, range: std::ops::Range<usize>) -> &[String] {
    &line
        .1
        .iter()
        .find(|(token, _)| *token == range)
        .unwrap_or_else(|| panic!("no token {range:?} in {:?}", line.1))
        .1
}

/// Rules whose attempts each exhaust the per-attempt step budget at the
/// first position of a long run of `a`, and keep failing at every later one.
fn catastrophic_rules(count: usize) -> Vec<String> {
    let mut rules: Vec<String> = (0..count)
        .map(|index| match_rule(&format!("(?=x{index})|(a|aa)+(?<=b)c"), "bad.t"))
        .collect();
    rules.push(match_rule("zzz", "z.t"));
    rules
}

#[test]
fn set_search_shares_one_budget_across_rules_and_positions() {
    // Regression: every (rule, position) attempt of the combined search got
    // a fresh budget and none of it counted toward the line, so 16 such
    // rules on 8000 bytes ran for about 43 s in a release build.
    let rules = catastrophic_rules(16);
    let rules = rules.iter().map(String::as_str).collect::<Vec<_>>();
    let grammar = grammar(&rules);
    let line = "a".repeat(8000);
    let started = Instant::now();
    let lines = tokenize(&grammar, &line);
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(lines[0].0, HighlightStatus::Degraded);
}

#[cfg(feature = "diagnostics")]
#[test]
fn diagnostics_do_not_change_budgeted_results() {
    // Regression: enabling diagnostics switched candidate search to a
    // per-rule path with different budgets, so the same document tokenized
    // and degraded differently with counters on.
    let rules = catastrophic_rules(4);
    let rules = rules.iter().map(String::as_str).collect::<Vec<_>>();
    let one_line = grammar(&rules);
    let line = "a".repeat(2000);
    assert_eq!(
        tokenize_with(&one_line, &line, false),
        tokenize_with(&one_line, &line, true)
    );

    // Budget spent early in a document must run out on the same line.
    let block = grammar(&[
        r#"{"begin":"/\\*","end":"\\*/","name":"comment.block.t","patterns":[{"match":"(a|a)+\\1b","name":"x.t"}]}"#,
        &match_rule(r"\bkw\b", "keyword.t"),
    ]);
    let mut source = String::from("/*\n");
    for index in 0..150 {
        source.push_str(&format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa {index}\n"));
    }
    source.push_str("*/\n");
    for _ in 0..20 {
        source.push_str("kw\n");
    }
    let plain = tokenize_with(&block, &source, false);
    let counted = tokenize_with(&block, &source, true);
    assert!(plain.iter().any(|line| line.0 == HighlightStatus::Degraded));
    assert_eq!(plain, counted);
}

#[cfg(feature = "diagnostics")]
#[test]
fn set_search_reports_its_steps_and_kills() {
    let rules = catastrophic_rules(2);
    let rules = rules.iter().map(String::as_str).collect::<Vec<_>>();
    let mut registry = GrammarRegistry::new();
    let root = registry.add_json(&grammar(&rules)).expect("grammar");
    let mut tokenizer =
        Tokenizer::new(&registry, root, TokenizerOptions::default()).expect("tokenizer");
    tokenizer.set_diagnostics_enabled(true);
    let mut state = tokenizer.initial_state();
    let line = tokenizer
        .tokenize_line(&"a".repeat(500), &mut state)
        .expect("line");
    assert_eq!(line.status(), HighlightStatus::Degraded);
    let counters = tokenizer.take_diagnostics();
    assert!(counters.fallback_budget_kills > 0, "{counters:?}");
    assert!(counters.fallback_steps_total >= 100_000, "{counters:?}");
    assert!(counters.regex_fallback_attempts > 0, "{counters:?}");
}

#[test]
fn while_condition_out_of_budget_degrades_the_line() {
    // Regression: a while condition on the automata route swallowed its
    // budget kill, so the rule ended silently and the line read Complete.
    let grammar = grammar(&[
        r#"{"begin":"^>","while":"^(a|aa)+b","name":"quote.t","patterns":[{"match":"z","name":"z.t"}]}"#,
    ]);
    let source = format!("> z\n{}\nz", "a".repeat(60));
    let lines = tokenize(&grammar, &source);
    assert_eq!(lines[0].0, HighlightStatus::Complete);
    assert_eq!(lines[1].0, HighlightStatus::Degraded);
}

#[test]
fn long_lines_match_exactly_past_the_state_limit() {
    // Oniguruma matches 0..1. Past 2048 candidate states the evaluator used
    // to drop the one that matches and report a clean miss.
    let grammar = grammar(&[&match_rule(r"^\w*(?<=^a)", "k.t")]);
    for len in [2000, 3000, 8000] {
        let lines = tokenize(&grammar, &"a".repeat(len));
        assert_eq!(lines[0].0, HighlightStatus::Complete, "{len}");
        assert_eq!(scopes_of(&lines[0], 0..1), ["source.t", "k.t"], "{len}");
    }
}

#[test]
fn capture_reading_state_cut_degrades_instead_of_reporting_no_match() {
    // With a backreference, states at one position differ in their
    // captures, so their lists keep the state limit; a miss among the kept
    // states may hide a match.
    let grammar = grammar(&[&match_rule(r"^(\w*)\w*\1x", "k.t")]);
    let lines = tokenize(&grammar, &format!("{} x", "a".repeat(100)));
    assert_eq!(lines[0].0, HighlightStatus::Degraded);
}

#[test]
fn a_cut_state_list_degrades_even_when_a_later_alternative_matches() {
    // Oniguruma's first branch matches `xxab`, from the shortest of the
    // 3005 positions `\w*` offers. Cutting that list used to drop it and let
    // the empty second branch match instead, in a line reported Complete.
    let condition = format!(r"\w*ab{}|^", groups(200));
    let grammar = grammar(&[&format!(
        r#"{{"begin":">","while":{},"whileCaptures":{{"0":{{"name":"cond.t"}}}},"name":"w.t","patterns":[{{"match":"x","name":"x.t"}}]}}"#,
        json_string(&condition)
    )]);
    let lines = tokenize(&grammar, &format!(">\nxxab{}", "a".repeat(3000)));
    assert_eq!(lines[0].0, HighlightStatus::Complete);
    assert_eq!(lines[1].0, HighlightStatus::Degraded);
}

#[test]
fn a_cut_state_list_degrades_even_when_a_later_iteration_count_matches() {
    // As above, with the empty match an optional group's zero iterations
    // offer in place of the empty branch.
    let condition = format!(r"(?:\w*ab{})?", groups(200));
    let grammar = grammar(&[&format!(
        r#"{{"begin":">","while":{},"whileCaptures":{{"0":{{"name":"cond.t"}}}},"name":"w.t","patterns":[{{"match":"x","name":"x.t"}}]}}"#,
        json_string(&condition)
    )]);
    let lines = tokenize(&grammar, &format!(">\nxxab{}", "a".repeat(3000)));
    assert_eq!(lines[0].0, HighlightStatus::Complete);
    assert_eq!(lines[1].0, HighlightStatus::Degraded);
}

#[test]
fn a_match_ranked_above_a_cut_is_kept() {
    // MDX's code span: the backreference keeps at most 2048 of the lazy
    // `.+?`'s 3006 ends, and the span closes at the fourth. The match comes
    // from the kept states, which rank above every dropped one, so the line
    // used to end Degraded for nothing.
    let grammar = grammar(&[
        &format!(
            r#"{{"match":{},"name":"code.t"}}"#,
            json_string(r"(?<!`)(`+)(?!`)(.+?)(?<!`)(\1)(?!`)")
        ),
        &match_rule("x+", "x.t"),
    ]);
    let line = format!("`code` {}", "x".repeat(3000));
    let lines = tokenize(&grammar, &line);
    assert_eq!(lines[0].0, HighlightStatus::Complete);
    assert_eq!(scopes_of(&lines[0], 0..6), ["source.t", "code.t"]);
    assert_eq!(scopes_of(&lines[0], 7..line.len()), ["source.t", "x.t"]);
}

#[cfg(feature = "diagnostics")]
#[test]
fn capture_copies_are_charged_by_their_slots() {
    // Copying a state's captures cost one step however many slots they
    // had: with thousands of groups a step took microseconds, and one 8 KB
    // line through 1000 while conditions about 30 s in a release build.
    let steps = |count: usize| {
        let mut registry = GrammarRegistry::new();
        let grammar = grammar(&[&while_rule(&format!(r"\w*b{}|^", groups(count)))]);
        let root = registry.add_json(&grammar).expect("grammar");
        let mut tokenizer =
            Tokenizer::new(&registry, root, TokenizerOptions::default()).expect("tokenizer");
        let mut state = tokenizer.initial_state();
        tokenizer.tokenize_line(">", &mut state).expect("line");
        tokenizer.set_diagnostics_enabled(true);
        let line = tokenizer
            .tokenize_line(&"a".repeat(100), &mut state)
            .expect("line");
        assert_eq!(line.status(), HighlightStatus::Complete, "{count} groups");
        tokenizer.take_diagnostics().fallback_steps_total
    };
    let (light, heavy) = (steps(1), steps(1000));
    assert!(
        heavy > 10 * light,
        "{light} steps for 1 group, {heavy} for 1000"
    );
}

#[test]
fn capture_heavy_patterns_end_promptly() {
    // Each used to spend seconds to minutes on one line: see
    // `capture_copies_are_charged_by_their_slots`. `\X` keeps them on the
    // recursive evaluator, and the backreference makes every start of
    // selection carry all 20,001 slots. With no `a` on the line, no start
    // matches early on the last branch.
    let groups = groups(20_000);
    let backreference = json_string(&format!(r"\X?\w{{0,50}}b{groups}\k<n>(?<n>)|a"));
    let line = format!("{}b", "c".repeat(1999));
    let cases = [
        (
            format!(r#"{{"match":{backreference},"name":"k.t"}}"#),
            line.clone(),
        ),
        (
            format!(r#"{{"begin":"^","end":{backreference},"name":"e.t"}}"#),
            line.clone(),
        ),
        (
            while_rule(&format!(r"\w*b{groups}|^")),
            format!("{}\n{}", ">".repeat(1000), "a".repeat(2000)),
        ),
    ];
    for (rule, source) in cases {
        let grammar = grammar(&[&rule]);
        let started = Instant::now();
        let lines = tokenize(&grammar, &source);
        assert!(
            started.elapsed() < PROMPT,
            "{:?} {rule:.60}",
            started.elapsed()
        );
        let last = lines.last().expect("line");
        assert_eq!(last.0, HighlightStatus::Degraded, "{rule:.60}");
    }
}

#[test]
fn capture_heavy_state_lists_hold_bounded_memory() {
    // A list of states kept up to 2048 copies of the captures, 20,001
    // slots of 24 B each here: about 1 GB for one `\w*` over an 8 KB line,
    // through a while condition or a winning match's capture replay.
    let groups = groups(20_000);
    let cases = [
        (
            while_rule(&format!(r"\w*b{groups}|^")),
            format!(">\n{}", "a".repeat(8000)),
            HighlightStatus::Degraded,
        ),
        // The longest of the eight `\w*` ends kept is followed by the `b`.
        (
            format!(
                r#"{{"match":{},"captures":{{"1":{{"name":"c.t"}}}}}}"#,
                json_string(&format!(r"(\X)\w*b{groups}"))
            ),
            format!("{}b", "a".repeat(7999)),
            HighlightStatus::Complete,
        ),
    ];
    for (rule, source, status) in cases {
        let mut registry = GrammarRegistry::new();
        let root = registry.add_json(&grammar(&[&rule])).expect("grammar");
        let mut tokenizer =
            Tokenizer::new(&registry, root, TokenizerOptions::default()).expect("tokenizer");
        // Compiling the pattern is not part of the measure.
        let _ = tokenizer.tokenize(">\nab");
        let (document, peak) = peak_bytes_during(|| tokenizer.tokenize(&source));
        assert!(peak < 32 * MIB, "{peak} bytes for {rule:.60}");
        let last = document.lines().last().expect("line");
        assert_eq!(last.status(), status, "{rule:.60}");
    }
}

#[cfg(feature = "bundled-grammars")]
#[test]
fn dense_typescript_lines_complete_at_default_limits() {
    // Each `=` here runs TypeScript's `(?!\s*.*=>\s*$)` to the end of the
    // line, past 2048 lookahead states and 2M steps: the line used to end
    // Degraded, with 5,157 tokens where Oniguruma's highlighting has 6,270.
    let unit = "const a: Array<{b?: C<D>}> = f<E>(g as H);";
    let line = unit.repeat(190);
    for language in ["typescript", "tsx"] {
        let mut tokenizer = Tokenizer::for_bundled_language(language, TokenizerOptions::default())
            .expect("bundled language");
        let mut state = tokenizer.initial_state();
        let tokens = tokenizer.tokenize_line(&line, &mut state).expect("line");
        assert_eq!(tokens.status(), HighlightStatus::Complete, "{language}");
        assert_eq!(tokens.tokens().len(), 6270, "{language}");
        assert_eq!(
            tokens.tokens().last().map(|token| token.range().end),
            Some(line.len())
        );
    }
}

#[test]
fn scanner_pick_that_fails_replay_keeps_searching_the_line() {
    // The scanner folds U+212A KELVIN SIGN onto `k` and picks the keyword
    // rule; its exact replay disagrees. That used to end the search with no
    // match, leaving `zz` unhighlighted.
    let grammar = grammar(&[
        &match_rule(r"(?i)\b(?:key|kk|select|sum)\b", "kw.t"),
        &match_rule("zz", "zz.t"),
    ]);
    let text = "k\u{212A} zz";
    let lines = tokenize(&grammar, text);
    assert_eq!(lines[0].0, HighlightStatus::Complete);
    let zz = text.find("zz").expect("zz");
    assert_eq!(scopes_of(&lines[0], zz..zz + 2), ["source.t", "zz.t"]);
}

#[test]
fn over_deep_patterns_return_on_a_small_stack() {
    // Each of these used to overflow a 2 MiB stack in an unoptimized build,
    // while parsing, compiling, or matching.
    let nested_alternation = format!("(?<a>{}\\g<a>?x{})\\X", "(?:y|".repeat(30), ")".repeat(30));
    let cases = [
        (format!("a{}", "*".repeat(4000)), "aaa".to_owned()),
        (format!("a{}", "{2}".repeat(20_000)), "aaaa".to_owned()),
        (format!("a{}", r"\X{1}".repeat(2500)), "aaaa".to_owned()),
        (format!("a{}", "(?i)".repeat(20_000)), "abc".to_owned()),
        (
            format!(
                "{}a{}{})",
                "((?i)".repeat(60),
                "{1}".repeat(60),
                ")".repeat(59)
            ),
            "aaa".to_owned(),
        ),
        (
            format!("{}a{}", "(?:b|".repeat(100), ")*".repeat(100)),
            "aaa".to_owned(),
        ),
        (nested_alternation, format!("{}x", "y".repeat(300))),
        (
            r"(?<a>(?:y\g<a>?)*x)\X".to_owned(),
            format!("{}x", "y".repeat(300)),
        ),
    ];
    for (pattern, text) in cases {
        let grammar = grammar(&[&match_rule(&pattern, "k.t")]);
        let started = Instant::now();
        let lines = on_small_stack(move || tokenize(&grammar, &text));
        assert!(started.elapsed() < PROMPT, "{pattern:.40}");
        assert_eq!(lines.len(), 1);
    }
}

#[test]
fn deep_recursion_returns_on_a_small_stack_from_every_rule_kind() {
    // `\X?` keeps the bracket matcher on the recursive evaluator. At 100
    // levels it runs close to its stack limit; at 120 it must give up
    // cleanly. Captures, while conditions, end patterns, and nested
    // begin/end frames all reach it below more tokenizer frames than a
    // top-level match does.
    let brackets = r"(?<n>\((?:[^()]|\g<n>)*\))\X?";
    let deep = json_string(brackets);
    let anchored = json_string(&format!("^{brackets}"));
    let rules = [
        format!(
            r#"{{"match":"^(.*)$","captures":{{"1":{{"patterns":[{{"match":{deep},"name":"p.t"}}]}}}}}}"#
        ),
        format!(r#"{{"begin":"^>","while":{anchored},"name":"q.t"}}"#),
        format!(r#"{{"begin":"^>","end":{deep},"name":"q.t"}}"#),
        format!(
            r#"{{"begin":"\\[","end":"\\]","name":"b.t","patterns":[{{"include":"$self"}},{{"match":{deep},"name":"p.t"}}]}}"#
        ),
    ];
    for rule in rules {
        for levels in [100, 120] {
            let brackets = format!("{}{}", "(".repeat(levels), ")".repeat(levels));
            let source = format!(
                "> x\n{brackets}\n{}{brackets}{}",
                "[".repeat(200),
                "]".repeat(200)
            );
            let grammar = grammar(&[&rule]);
            let lines = on_small_stack(move || tokenize(&grammar, &source));
            assert_eq!(lines.len(), 3, "{rule}");
        }
    }
}

#[test]
fn diagnostics_for_every_scalar_parse_in_linear_time() {
    // Each diagnostic used to recount the pattern from its start: 1M stray
    // `)` took about 11 s.
    let pattern = "é)".repeat(500_000);
    let started = Instant::now();
    let lines = tokenize(&grammar(&[&match_rule(&pattern, "k.t")]), "abc");
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    assert_eq!(lines[0].0, HighlightStatus::Complete);
}
