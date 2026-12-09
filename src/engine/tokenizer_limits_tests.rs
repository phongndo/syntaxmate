//! Work limits inside the tokenizer engine: include flattening, include
//! availability, capture retokenization, the while-continuation pass,
//! injection selectors, and the per-call fallback budget.

use super::*;

fn root_candidates(grammar: &str) -> (TextMateTokenizer, FlattenedCandidates) {
    let tokenizer = TextMateTokenizer::from_grammar(grammar).unwrap();
    let candidates =
        tokenizer.candidates_for_state(&TokenizerState::default(), &InjectionOutcome::default());
    (tokenizer, candidates)
}

fn candidate_patterns(candidates: &FlattenedCandidates) -> Vec<&str> {
    candidates
        .candidates
        .iter()
        .map(|candidate| &*candidate.pattern)
        .collect()
}

/// `r0 -> r1 -> ... -> r{links}`, where the last entry matches `x`.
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
fn flattening_expands_repeated_and_cyclic_includes_once() {
    for grammar in [
        r#"{"scopeName":"source.s","patterns":[{"include":"$self"},{"include":"$self"},{"match":"x","name":"k"}]}"#,
        r#"{"scopeName":"source.s","patterns":[{"include":"$base"},{"include":"$base"},{"match":"x","name":"k"}]}"#,
        r##"{"scopeName":"source.s","patterns":[{"include":"#b"},{"match":"x","name":"k"}],"repository":{"b":{"patterns":[{"include":"$self"},{"include":"#b"},{"include":"#b"}]}}}"##,
        // A repository entry that is itself an include, aliasing in a cycle.
        r##"{"scopeName":"source.s","patterns":[{"include":"#a"},{"match":"x","name":"k"}],"repository":{"a":{"include":"#b"},"b":{"include":"#a"}}}"##,
    ] {
        let (_, candidates) = root_candidates(grammar);
        assert_eq!(candidate_patterns(&candidates), ["x"], "{grammar}");
        assert!(!candidates.limited, "{grammar}");
    }

    let (_, candidates) = root_candidates(
        r#"{"scopeName":"source.s","patterns":[{"include":"$self"},{"include":"$self"}]}"#,
    );
    assert!(candidates.candidates.is_empty());
    assert!(!candidates.limited);
}

#[test]
fn flattening_keeps_the_first_copy_in_reference_order() {
    // Shared entries reached from several includes keep the position of
    // their first reference, as the earliest copy wins every tie.
    let (_, candidates) = root_candidates(
        r##"{"scopeName":"source.s","patterns":[{"include":"#l"},{"include":"#r"}],"repository":{
            "l":{"patterns":[{"include":"#c"},{"match":"l"}]},
            "r":{"patterns":[{"include":"#c"},{"match":"r"},{"include":"#d"}]},
            "c":{"patterns":[{"match":"c"},{"include":"#d"}]},
            "d":{"patterns":[{"match":"d"},{"include":"#c"}]}
        }}"##,
    );
    assert_eq!(candidate_patterns(&candidates), ["c", "d", "l", "r"]);
    assert!(!candidates.limited);
}

#[test]
fn a_repository_include_chain_costs_one_level_per_link() {
    let deepest = MAX_INCLUDE_DEPTH - 1;
    let (_, candidates) = root_candidates(&repository_chain(deepest, 1));
    assert_eq!(candidate_patterns(&candidates), ["x", "<"]);
    assert!(!candidates.limited);

    let (_, candidates) = root_candidates(&repository_chain(deepest + 1, 1));
    // The begin/end rule is kept on an unfinished availability search.
    assert_eq!(candidate_patterns(&candidates), ["<"]);
    assert!(candidates.limited);
}

#[test]
fn a_doubled_include_chain_past_the_depth_limit_stays_linear() {
    // Each link includes the next twice: without sharing expanded targets
    // and memoized unfinished availability searches this is 2^200 visits.
    let (tokenizer, candidates) = root_candidates(&repository_chain(200, 2));
    assert_eq!(candidate_patterns(&candidates), ["<"]);
    assert!(candidates.limited);
    let cache = tokenizer.include_availability_cache.borrow();
    assert!(cache.len() < 1000, "{} availability entries", cache.len());
    assert!(
        cache
            .values()
            .any(|available| matches!(available, IncludeAvailability::Limited { .. }))
    );
}

#[test]
fn an_unfinished_availability_search_is_not_reused_by_a_shallower_one() {
    let tokenizer = TextMateTokenizer::from_grammar(&repository_chain(10, 1)).unwrap();
    let grammar_id = tokenizer.root;
    let refs = [RuleRef::Repository("r0".to_owned())];
    let deep = MAX_INCLUDE_DEPTH - 3;
    let available =
        tokenizer.refs_availability(grammar_id, grammar_id, &refs, &mut FastSet::default(), deep);
    assert_eq!(available, IncludeAvailability::limited(deep));
    // A deeper search reuses the unfinished one.
    let available = tokenizer.refs_availability(
        grammar_id,
        grammar_id,
        &refs,
        &mut FastSet::default(),
        deep + 1,
    );
    assert_eq!(available, IncludeAvailability::limited(deep + 1));
    let available =
        tokenizer.refs_availability(grammar_id, grammar_id, &refs, &mut FastSet::default(), 0);
    assert_eq!(available, IncludeAvailability::Available);
}

#[test]
fn a_candidate_set_holds_at_most_the_candidate_limit() {
    let rules = (0..MAX_CANDIDATES_PER_SET + 3)
        .map(|index| format!(r#"{{"match":"w{index}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let (_, candidates) = root_candidates(&format!(
        r#"{{"scopeName":"source.s","patterns":[{rules}]}}"#
    ));
    assert_eq!(candidates.candidates.len(), MAX_CANDIDATES_PER_SET);
    assert_eq!(candidates.candidates[0].pattern.as_ref(), "w0");
    assert!(candidates.limited);
}

#[test]
fn a_limited_candidate_set_degrades_every_line_that_searches_it() {
    let mut tokenizer =
        TextMateTokenizer::from_grammar(&repository_chain(MAX_INCLUDE_DEPTH + 10, 1)).unwrap();
    tokenizer.set_line_cache_capacity(16);
    for _ in 0..2 {
        let line = tokenizer.tokenize_line_compact_at_line("x\n", TokenizerState::default(), 0);
        assert!(line.degraded);
    }
}

/// A tokenizer and the state after `<` repeated `depth` times: that many
/// open begin/while frames whose condition consumes one `<`.
fn open_while_frames(depth: usize) -> (TextMateTokenizer, TokenizerState) {
    let mut tokenizer = TextMateTokenizer::from_grammar(
        r#"{"scopeName":"source.w","patterns":[{"begin":"<","while":"<","patterns":[{"include":"$self"}]}]}"#,
    )
    .unwrap();
    let line = format!("{}\n", "<".repeat(depth));
    let opened = tokenizer.tokenize_line_compact_at_line(&line, TokenizerState::default(), 0);
    assert_eq!(opened.state.depth(), depth);
    (tokenizer, opened.state)
}

#[test]
fn each_while_condition_is_one_step_of_the_line() {
    let (mut tokenizer, entry) = open_while_frames(50);
    let line = format!("{}\n", "<".repeat(50));
    let check = |tokenizer: &mut TextMateTokenizer, steps_before: usize| {
        let mut state = entry.clone();
        tokenizer.line_degraded = false;
        tokenizer.line_work = LineWork {
            steps: steps_before,
            ..LineWork::default()
        };
        let mut cursor = 0;
        tokenizer.apply_while_continuations(
            &line,
            &mut state,
            &mut Vec::new(),
            &mut cursor,
            &mut 0,
            &mut || false,
        );
        (state.depth(), cursor, tokenizer.line_work.steps)
    };

    assert_eq!(check(&mut tokenizer, 0), (50, 50, 50));
    assert!(!tokenizer.line_degraded);
    // Ten steps left: ten conditions are checked, the other frames stay
    // open unchecked, and the line reports Degraded.
    let limit = MAX_TOKENIZER_STEPS_PER_LINE;
    assert_eq!(check(&mut tokenizer, limit - 10), (50, 10, limit));
    assert!(tokenizer.line_degraded);
}

#[test]
fn a_failed_while_condition_closes_its_frame_and_those_inside() {
    let (mut tokenizer, entry) = open_while_frames(20);
    let line = tokenizer.tokenize_line_compact_at_line(&format!("{}x\n", "<".repeat(7)), entry, 1);
    assert_eq!(line.state.depth(), 7);
    assert!(!line.degraded);
}

#[test]
fn selectors_nested_past_the_limit_have_no_tokens() {
    let at_limit = format!(
        "{}source.s{}",
        "(".repeat(MAX_SELECTOR_NESTING),
        ")".repeat(MAX_SELECTOR_NESTING)
    );
    assert!(selector_matches(&at_limit, &["source.s".to_owned()]));
    let negations = format!("{}source.s", "-".repeat(MAX_SELECTOR_NESTING));
    assert!(selector_matches(&negations, &["source.s".to_owned()]));

    for selector in [
        format!("({at_limit})"),
        format!("-{negations}"),
        format!("{}source.s", "-(".repeat(MAX_SELECTOR_NESTING / 2 + 1)),
        "(".repeat(1_000_000),
        "-".repeat(1_000_000),
    ] {
        assert!(tokenize_selector(&selector).is_empty());
    }
}
