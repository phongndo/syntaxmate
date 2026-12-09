//! Untrusted grammars and sources stay within the tokenizer's work limits:
//! bounded work returns, and reports `HighlightStatus::Degraded` when a
//! limit changed the output, instead of aborting, hanging, or reporting
//! `Complete`.

use syntaxmate::{
    GrammarId, GrammarRegistry, HighlightStatus, PreparedLanguage, TokenizedDocument, Tokenizer,
    TokenizerOptions,
};

/// Runs `work` on a thread with a 2 MiB stack, the default for spawned
/// threads, and requires it to return.
fn on_small_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(work)
        .unwrap()
        .join()
        .expect("tokenizer work returns on a 2 MiB stack")
}

fn registry(grammars: &[&str]) -> (GrammarRegistry, GrammarId) {
    let mut registry = GrammarRegistry::new();
    let mut root = None;
    for grammar in grammars {
        let id = registry.add_json(grammar).unwrap();
        root.get_or_insert(id);
    }
    (registry, root.unwrap())
}

fn tokenizer(grammars: &[&str]) -> Tokenizer {
    let (registry, root) = registry(grammars);
    Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap()
}

fn innermost_scopes(document: &TokenizedDocument) -> Vec<Vec<String>> {
    document
        .lines()
        .iter()
        .map(|line| {
            line.tokens()
                .iter()
                .map(|token| token.scopes().last().unwrap_or_default().to_owned())
                .collect()
        })
        .collect()
}

/// `r0 -> r1 -> ... -> r{links}` through repository includes, each link
/// including the next `fanout` times; the last entry matches `x`. The chain
/// is reached from the top level and from inside a begin/end rule.
fn repository_chain(links: usize, fanout: usize) -> String {
    let mut repository = Vec::new();
    for index in 0..links {
        let include = format!(r##"{{"include":"#r{}"}}"##, index + 1);
        let includes = vec![include; fanout].join(",");
        repository.push(format!(r##""r{index}":{{"patterns":[{includes}]}}"##));
    }
    repository.push(format!(
        r##""r{links}":{{"match":"x","name":"keyword.k"}}"##
    ));
    format!(
        r##"{{"scopeName":"source.chain","patterns":[{{"include":"#r0"}},{{"begin":"<","end":">","name":"meta.block","patterns":[{{"include":"#r0"}}]}}],"repository":{{{}}}}}"##,
        repository.join(",")
    )
}

#[test]
fn repeated_and_cyclic_includes_do_not_multiply_work() {
    let cases: &[&[&str]] = &[
        &[
            r#"{"scopeName":"source.s","patterns":[{"include":"$self"},{"include":"$self"},{"match":"x","name":"k"}]}"#,
        ],
        &[r#"{"scopeName":"source.s","patterns":[{"include":"$self"},{"include":"$self"}]}"#],
        &[
            r#"{"scopeName":"source.s","patterns":[{"include":"$base"},{"include":"$base"},{"match":"x","name":"k"}]}"#,
        ],
        &[
            r##"{"scopeName":"source.s","patterns":[{"include":"#b"}],"repository":{"b":{"patterns":[{"include":"$self"},{"include":"#b"}]}}}"##,
        ],
        &[
            r#"{"scopeName":"source.a","patterns":[{"include":"source.b"},{"include":"source.b"},{"match":"x","name":"k"}]}"#,
            r#"{"scopeName":"source.b","patterns":[{"include":"source.a"},{"include":"source.a"},{"begin":"<","end":">","patterns":[{"include":"$base"},{"include":"$base"}]}]}"#,
        ],
    ];
    for grammars in cases {
        let grammars: Vec<String> = grammars
            .iter()
            .map(|grammar| (*grammar).to_owned())
            .collect();
        on_small_stack(move || {
            let grammars: Vec<&str> = grammars.iter().map(String::as_str).collect();
            let (registry, root) = registry(&grammars);
            let prepared = PreparedLanguage::new(&registry, root).unwrap();
            for mut tokenizer in [
                Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap(),
                Tokenizer::from_prepared(&prepared, TokenizerOptions::default()),
            ] {
                let document = tokenizer.tokenize("x y x\n<x <x>>");
                assert_eq!(document.lines().len(), 2);
            }
        });
    }
}

#[test]
fn repeated_includes_keep_their_first_reference() {
    let mut tokenizer = tokenizer(&[
        r#"{"scopeName":"source.s","patterns":[{"include":"$self"},{"include":"$self"},{"match":"x","name":"k"}]}"#,
    ]);
    let document = tokenizer.tokenize("x y x");
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert_eq!(innermost_scopes(&document), [["k", "source.s", "k"]]);
}

#[test]
fn a_long_repository_include_chain_keeps_its_rule() {
    // vscode-textmate has no include depth limit; a chain of 100 repository
    // includes reaches its rule there and here.
    let mut tokenizer = tokenizer(&[&repository_chain(100, 1)]);
    let document = tokenizer.tokenize("x\n<x>");
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert_eq!(
        innermost_scopes(&document),
        [
            vec!["keyword.k"],
            vec!["meta.block", "keyword.k", "meta.block"]
        ]
    );
}

#[test]
fn an_include_chain_past_the_depth_limit_reports_degraded() {
    let grammar = repository_chain(300, 1);
    let (registry, root) = registry(&[&grammar]);
    let prepared = PreparedLanguage::new(&registry, root).unwrap();
    // Every cache layer keeps the limit: per-tokenizer candidate sets, sets
    // shared through a prepared language, and cached lines.
    for mut tokenizer in [
        Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap(),
        Tokenizer::from_prepared(&prepared, TokenizerOptions::default()),
        Tokenizer::from_prepared(&prepared, TokenizerOptions::default()),
    ] {
        for _ in 0..2 {
            let document = tokenizer.tokenize("x\n<x>");
            assert_eq!(document.status(), HighlightStatus::Degraded);
            assert!(
                document
                    .lines()
                    .iter()
                    .all(|line| line.status() == HighlightStatus::Degraded)
            );
            let mut state = tokenizer.initial_state();
            for line in ["x", "<x>"] {
                let line = tokenizer.tokenize_line(line, &mut state).unwrap();
                assert_eq!(line.status(), HighlightStatus::Degraded);
            }
        }
    }
}

#[test]
fn a_doubled_include_chain_past_the_depth_limit_returns() {
    // Each link includes the next twice: 2^200 include paths.
    let grammar = repository_chain(200, 2);
    let document = on_small_stack(move || tokenizer(&[&grammar]).tokenize("x\n<x>"));
    assert_eq!(document.status(), HighlightStatus::Degraded);
}

#[test]
fn a_state_with_more_rules_than_the_candidate_limit_reports_degraded() {
    let rules = (0..8200)
        .map(|index| format!(r#"{{"match":"w{index}\\b","name":"w"}}"#))
        .chain([r#"{"match":"\\w+","name":"word"}"#.to_owned()])
        .collect::<Vec<_>>()
        .join(",");
    let grammar = format!(r#"{{"scopeName":"source.wide","patterns":[{rules}]}}"#);
    let document = tokenizer(&[&grammar]).tokenize("w1 w8199");
    assert_eq!(document.status(), HighlightStatus::Degraded);
}

#[test]
fn self_including_capture_patterns_report_degraded() {
    let grammars = [
        r#"{"scopeName":"source.c","patterns":[{"match":"(x+)","name":"m","captures":{"1":{"patterns":[{"include":"$self"}]}}}]}"#,
        r##"{"scopeName":"source.c","patterns":[{"begin":"(x+)","while":"x","contentName":"c","patterns":[{"include":"#m"}]}],"repository":{"m":{"match":"(x+)","captures":{"1":{"patterns":[{"include":"$self"}]}}}}}"##,
    ];
    for grammar in grammars {
        let document = on_small_stack(move || {
            let mut tokenizer = tokenizer(&[grammar]);
            let first = tokenizer.tokenize("xxx\ny xx");
            let second = tokenizer.tokenize("xxx\ny xx");
            assert_eq!(first, second);
            first
        });
        assert_eq!(document.status(), HighlightStatus::Degraded);
        assert_eq!(document.lines().len(), 2);
    }
}

/// `c0` matches `a` and retokenizes it with `c1`, and so on: the rule
/// `c{levels}` runs `levels` capture retokenizations deep.
fn capture_chain(levels: usize) -> String {
    let mut repository = Vec::new();
    for index in 0..levels {
        repository.push(format!(
            r##""c{index}":{{"match":"(a)","name":"l{index}","captures":{{"1":{{"patterns":[{{"include":"#c{}"}}]}}}}}}"##,
            index + 1
        ));
    }
    repository.push(format!(r##""c{levels}":{{"match":"a","name":"leaf"}}"##));
    format!(
        r##"{{"scopeName":"source.cap","patterns":[{{"include":"#c0"}}],"repository":{{{}}}}}"##,
        repository.join(",")
    )
}

#[test]
fn capture_retokenization_nests_to_a_bounded_depth() {
    let shallow = capture_chain(30);
    let document = on_small_stack(move || tokenizer(&[&shallow]).tokenize("a"));
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert_eq!(innermost_scopes(&document), [["leaf"]]);

    let deep = capture_chain(100);
    let document = on_small_stack(move || tokenizer(&[&deep]).tokenize("a"));
    assert_eq!(document.status(), HighlightStatus::Degraded);
    assert_eq!(document.lines()[0].tokens().len(), 1);
}

#[test]
fn the_deepest_captures_flatten_the_longest_include_chains() {
    // Capture retokenization 31 levels deep, whose innermost capture
    // flattens a 127-link repository chain ending in a begin/end rule whose
    // children, searched for availability, are another 127-link chain.
    let links = 127;
    let mut repository = Vec::new();
    for index in 0..31 {
        let next = if index == 30 {
            "r0".to_owned()
        } else {
            format!("c{}", index + 1)
        };
        repository.push(format!(
            r##""c{index}":{{"match":"(a)","captures":{{"1":{{"patterns":[{{"include":"#{next}"}}]}}}}}}"##
        ));
    }
    for chain in ["r", "s"] {
        for index in 0..links {
            repository.push(format!(
                r##""{chain}{index}":{{"patterns":[{{"include":"#{chain}{}"}}]}}"##,
                index + 1
            ));
        }
    }
    repository.push(format!(
        r##""r{links}":{{"begin":"a","end":"$","name":"meta.b","patterns":[{{"include":"#s0"}}]}}"##
    ));
    repository.push(format!(r##""s{links}":{{"match":"z","name":"z"}}"##));
    let grammar = format!(
        r##"{{"scopeName":"source.comb","patterns":[{{"include":"#c0"}}],"repository":{{{}}}}}"##,
        repository.join(",")
    );
    let document = on_small_stack(move || tokenizer(&[&grammar]).tokenize("a z"));
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert_eq!(innermost_scopes(&document), [["meta.b", "source.comb"]]);
}

#[test]
fn nested_capture_work_shares_the_line_step_limit() {
    // Each `a` costs one step at each of three levels: the top capture, the
    // capture of each `(a)`, and that capture's own.
    let grammar = r##"{"scopeName":"source.steps","patterns":[{"match":"(a+)","captures":{"1":{"patterns":[{"include":"#one"}]}}}],"repository":{"one":{"match":"(a)","captures":{"1":{"patterns":[{"include":"#two"}]}}},"two":{"match":"(a)","captures":{"1":{"patterns":[{"match":"a","name":"leaf"}]}}}}}"##;
    let mut tokenizer = tokenizer(&[grammar]);
    let document = tokenizer.tokenize(&"a".repeat(6_000));
    assert_eq!(document.status(), HighlightStatus::Complete);
    let document = tokenizer.tokenize(&"a".repeat(7_000));
    assert_eq!(document.status(), HighlightStatus::Degraded);
    assert_eq!(document, tokenizer.tokenize(&"a".repeat(7_000)));
}

fn injecting_grammar(selector: &str) -> String {
    format!(
        r#"{{"scopeName":"source.s","patterns":[{{"match":"y","name":"y"}}],"injections":{{"{selector}":{{"patterns":[{{"match":"x","name":"injected"}}]}}}}}}"#
    )
}

fn is_injected(grammar: String) -> bool {
    on_small_stack(move || {
        let document = tokenizer(&[&grammar]).tokenize("x");
        assert_eq!(document.status(), HighlightStatus::Complete);
        innermost_scopes(&document) == [["injected"]]
    })
}

#[test]
fn deeply_nested_injection_selectors_match_nothing() {
    assert!(is_injected(injecting_grammar("source.s")));
    assert!(is_injected(injecting_grammar("-(-(source.s))")));
    assert!(is_injected(injecting_grammar(&format!(
        "{}source.s{}",
        "(".repeat(20),
        ")".repeat(20)
    ))));
    let deep = 100_000;
    for selector in [
        format!("{}source.s", "-".repeat(deep)),
        format!("{}source.s{}", "(".repeat(deep), ")".repeat(deep)),
        format!("{}source.s{}", "-(".repeat(deep), ")".repeat(deep)),
        "(".repeat(deep),
    ] {
        assert!(!is_injected(injecting_grammar(&selector)));
    }
}

#[test]
fn deeply_nested_injection_selectors_of_injecting_grammars_match_nothing() {
    for (selector, injected) in [
        ("L:source.s".to_owned(), true),
        (format!("L:{}source.s", "-(".repeat(100_000)), false),
    ] {
        let injector = format!(
            r#"{{"scopeName":"source.inj","injectTo":["source.s"],"injectionSelector":"{selector}","patterns":[{{"match":"x","name":"injected"}}]}}"#
        );
        let document = on_small_stack(move || {
            tokenizer(&[r#"{"scopeName":"source.s","patterns":[]}"#, &injector]).tokenize("x")
        });
        assert_eq!(innermost_scopes(&document) == [["injected"]], injected);
    }
}

#[test]
fn while_conditions_share_the_line_regex_budget() {
    // Each condition backtracks through the line before its `^` branch
    // matches, so every open frame stays open at a cost of many regex steps:
    // about 33,700 on this line (`\1` has no begin capture to stand for, so
    // the condition reads no captures), and 1000 frames together need twice
    // the line's budget.
    let mut tokenizer = tokenizer(&[r#"{"scopeName":"source.w","patterns":[
        {"begin":">","while":"(a*)a*a*\\1b|^","name":"w","patterns":[{"include":"$self"}]}
    ]}"#]);
    let mut state = tokenizer.initial_state();
    let opened = tokenizer
        .tokenize_line(&">".repeat(1000), &mut state)
        .unwrap();
    assert_eq!(opened.status(), HighlightStatus::Complete);
    assert_eq!(state.depth(), 1000);
    let line = tokenizer
        .tokenize_line(&"a".repeat(180), &mut state)
        .unwrap();
    assert_eq!(line.status(), HighlightStatus::Degraded);
    // Frames past the budget stay open, unchecked.
    assert_eq!(state.depth(), 1000);
}

#[test]
fn scanning_many_patterns_shares_the_line_regex_budget() {
    // The `[a-y]+` threads of every pattern stay alive to the end of a line
    // of `a`s, so each token's search rescans the rest of the line before the
    // `.` rule takes one character: quadratic scanning work. It was charged
    // a step per 32 threads stepped, with epsilon edges free, so an 8 KB
    // line ran for seconds and reported `Complete`.
    let patterns: Vec<String> = (0..10)
        .map(|i| format!(r#"{{"match":"[a-y]+[0-8]{{0,{i}}}9","name":"k"}}"#))
        .chain([r#"{"match":".","name":"dot"}"#.to_owned()])
        .collect();
    let grammar = format!(
        r#"{{"scopeName":"source.s","patterns":[{}]}}"#,
        patterns.join(",")
    );
    let mut tokenizer = tokenizer(&[&grammar]);
    let mut state = tokenizer.initial_state();
    let line = tokenizer
        .tokenize_line(&"a".repeat(2000), &mut state)
        .unwrap();
    assert_eq!(line.status(), HighlightStatus::Degraded);
}

/// A grammar whose third line searches each candidate separately: a while
/// container that captured its line's end closes over an open child there,
/// which suppresses its begin rule for the line.
fn suppressing_grammar(patterns: &[String]) -> String {
    format!(
        r#"{{"scopeName":"source.s","patterns":[
            {{"begin":"^Q.*\\n","while":"^Q","patterns":[{{"begin":"C","end":"ZZZ"}}]}},
            {},
            {{"match":".","name":"dot"}}]}}"#,
        patterns.join(",")
    )
}

#[test]
fn searching_candidates_separately_shares_the_line_regex_budget() {
    // Each token's search runs every candidate from the token to the end of
    // the line: work quadratic in the line, times the candidates. Native
    // engines (`zq0x`) were not charged at all, and the VM (`zq0x+`) only
    // for its attempts, not for its prefilter's reading the line to find
    // none: a 4 KB line ran for half a second and reported `Complete`.
    for shape in ["zq{i}x", "zq{i}x+"] {
        let candidates: Vec<String> = (0..1000)
            .map(|i| {
                let pattern = shape.replace("{i}", &i.to_string());
                format!(r#"{{"match":"{pattern}","name":"k"}}"#)
            })
            .collect();
        let mut tokenizer = tokenizer(&[&suppressing_grammar(&candidates)]);
        let source = format!("Q\nQC\n{}", "a".repeat(4000));
        let document = tokenizer.tokenize(&source);
        let statuses: Vec<_> = document.lines().iter().map(|line| line.status()).collect();
        assert_eq!(
            statuses,
            [
                HighlightStatus::Complete,
                HighlightStatus::Complete,
                HighlightStatus::Degraded
            ],
            "{shape}"
        );
    }
}

#[test]
fn native_attempts_share_the_set_search_budget() {
    // Lookahead patterns outnumber the rest, so the set tries every entry
    // at each start in turn. Each URI attempt reads the rest of the line of
    // `a`s before failing at its colon, and attempts were not charged: one
    // 8 KB line ran for over a second and reported `Complete`.
    let uri = r#"([A-Za-z][-+.0-9A-Za-z]*:[!$-'*-:=?-Z_a-z~]+)"#;
    let patterns: Vec<String> = (0..200)
        .map(|i| format!(r#"{{"match":"(?=zz{i})zz","name":"o"}}"#))
        .chain((0..100).map(|_| format!(r#"{{"match":"{uri}","name":"k"}}"#)))
        .chain([r#"{"match":".","name":"dot"}"#.to_owned()])
        .collect();
    let grammar = format!(
        r#"{{"scopeName":"source.s","patterns":[{}]}}"#,
        patterns.join(",")
    );
    let mut tokenizer = tokenizer(&[&grammar]);
    let mut state = tokenizer.initial_state();
    let line = tokenizer
        .tokenize_line(&format!("{}: ", "a".repeat(8000)), &mut state)
        .unwrap();
    assert_eq!(line.status(), HighlightStatus::Degraded);
}

#[test]
fn checking_while_conditions_polls_the_interrupt() {
    let mut tokenizer = tokenizer(&[
        r#"{"scopeName":"source.w","patterns":[{"begin":"<","while":"(?=)","patterns":[{"include":"$self"}]}]}"#,
    ]);
    let mut state = tokenizer.initial_state();
    tokenizer
        .tokenize_line(&"<".repeat(300), &mut state)
        .unwrap();
    // Only the 300 while conditions run on this line: the interrupt must be
    // polled while checking them.
    let mut polls = 0;
    let interrupted = tokenizer.tokenize_line_with_interrupt(
        "x",
        &mut state,
        |_| {},
        || {
            polls += 1;
            true
        },
    );
    assert!(matches!(interrupted, Err(syntaxmate::Error::Interrupted)));
    assert!(polls >= 1);
    let line = tokenizer.tokenize_line("x", &mut state).unwrap();
    assert_eq!(line.status(), HighlightStatus::Complete);
}

/// A block comment whose end pattern backtracks heavily on runs of `a`, so
/// a document of such lines spends the per-call regex budget.
const BACKTRACKING_COMMENT: &str = r#"{"scopeName":"source.t","patterns":[{"begin":"/\\*","end":"(?<x>a|a)+\\k<x>b|\\*/","name":"comment.block.t"},{"match":"\\bkw\\b","name":"keyword.t"}]}"#;

/// A comment of `lines` backtracking lines, then `kw` lines. Returns the
/// source and the index of the first `kw` line.
fn budget_source(lines: usize) -> (String, usize) {
    let mut source = String::from("/*\n");
    for index in 0..lines {
        source.push_str(&format!("{} {index}\n", "a".repeat(11)));
    }
    source.push_str("*/\n");
    for _ in 0..12 {
        source.push_str("kw\n");
    }
    (source, lines + 2)
}

/// Tokenizes `source` line by line, where no per-call budget applies.
fn incremental_reference(
    tokenizer: &mut Tokenizer,
    source: &str,
) -> Vec<syntaxmate::TokenizedLine> {
    let mut state = tokenizer.initial_state();
    source
        .lines()
        .map(|line| tokenizer.tokenize_line(line, &mut state).unwrap())
        .collect()
}

#[test]
fn lines_cut_short_by_the_call_budget_are_not_replayed() {
    let (source, first_kw) = budget_source(1000);
    let fresh = tokenizer(&[BACKTRACKING_COMMENT]).tokenize(&source);
    // Each line fits the per-line limit; the document exhausts the call's.
    let reference = incremental_reference(&mut tokenizer(&[BACKTRACKING_COMMENT]), &source);
    assert!(
        reference
            .iter()
            .all(|line| line.status() == HighlightStatus::Complete)
    );
    assert_eq!(fresh.status(), HighlightStatus::Degraded);
    assert_eq!(fresh.lines()[first_kw].status(), HighlightStatus::Degraded);

    // Tokenizing again on one tokenizer gives the same document.
    let mut tokenizer_a = tokenizer(&[BACKTRACKING_COMMENT]);
    for _ in 0..3 {
        assert_eq!(tokenizer_a.tokenize(&source), fresh);
    }
    // So does one whose line cache already holds every line, computed
    // without a call budget.
    let mut tokenizer_b = tokenizer(&[BACKTRACKING_COMMENT]);
    incremental_reference(&mut tokenizer_b, &source);
    assert_eq!(tokenizer_b.tokenize(&source), fresh);
}

#[test]
fn viewports_past_the_call_budget_do_not_resume_from_unfinished_checkpoints() {
    let (source, first_kw) = budget_source(1000);
    let reference = incremental_reference(&mut tokenizer(&[BACKTRACKING_COMMENT]), &source);
    // The call budget runs out inside the comment, about 600 lines in. Line
    // 1008, a checkpoint boundary, follows the comment's end and precedes the
    // viewport: a checkpoint there taken from lines skipped for budget would
    // resume inside the comment.
    assert_eq!(first_kw, 1002);
    let visible = 1009..1012;

    // Calls with fresh checkpoint tables agree.
    let mut tokenizer = tokenizer(&[BACKTRACKING_COMMENT]);
    let mut table = tokenizer.checkpoints(8);
    let first = tokenizer
        .tokenize_viewport(&source, visible.clone(), &mut table)
        .unwrap();
    let mut fresh_table = tokenizer.checkpoints(8);
    let fresh = tokenizer
        .tokenize_viewport(&source, visible.clone(), &mut fresh_table)
        .unwrap();
    assert_eq!(first, fresh);
    assert_eq!(first.status(), HighlightStatus::Degraded);

    // A later call resumes from the checkpoints the first one recorded. It
    // may get further, but a line it reports Complete is the line a full
    // tokenization gives, and lines that differ report Degraded.
    for _ in 0..3 {
        let viewport = tokenizer
            .tokenize_viewport(&source, visible.clone(), &mut table)
            .unwrap();
        let mut matches_reference = true;
        for (line, expected) in viewport.lines().iter().zip(&reference[visible.clone()]) {
            if line != expected {
                matches_reference = false;
                assert_eq!(line.status(), HighlightStatus::Degraded);
            }
        }
        assert!(matches_reference || viewport.clone().require_complete().is_err());
    }
}
