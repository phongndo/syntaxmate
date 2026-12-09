//! Retained memory and status under adversarial nesting and long-lived reuse.
//!
//! Byte counts come from a per-thread counting allocator, so tests running in
//! parallel do not disturb each other's measurements.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use syntaxmate::{
    Error, GrammarRegistry, HighlightStatus, Highlighter, Theme, TokenizedLine, Tokenizer,
    TokenizerOptions,
};

struct ThreadCountingAllocator;

thread_local! {
    static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

fn adjust_live_bytes(delta: isize) {
    // Allocations during thread teardown have no counter left to update.
    let _ = LIVE_BYTES.try_with(|live| live.set(live.get() + delta));
}

unsafe impl GlobalAlloc for ThreadCountingAllocator {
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
static ALLOCATOR: ThreadCountingAllocator = ThreadCountingAllocator;

/// Bytes allocated and not yet freed by the current thread.
fn live_bytes() -> isize {
    LIVE_BYTES.with(Cell::get)
}

const MIB: isize = 1024 * 1024;

#[test]
fn deeply_nested_documents_hold_scope_tables_linear_in_depth() {
    let highlighter = Highlighter::bundled().unwrap();
    let _ = highlighter.tokenize("json", "[]").unwrap();
    let document_bytes = |depth: usize| {
        let source = "[\n".repeat(depth);
        let document = highlighter.tokenize("json", &source).unwrap();
        let held = live_bytes();
        assert!(document.status().is_complete());
        let deepest = document.lines()[depth - 1].tokens()[0].scopes().len();
        assert_eq!(deepest, depth + 2);
        drop(document);
        // Growth of the pooled tokenizer stays out of the document's share.
        held - live_bytes()
    };
    let small = document_bytes(2_000);
    let large = document_bytes(8_000);
    // A table holding every stack's full scope list would cost 16x the
    // memory for 4x the depth.
    assert!(
        large < small * 6,
        "{small} bytes at 2,000 levels, {large} at 8,000"
    );
    assert!(large < 8 * MIB, "{large} bytes for 16 KB of input");
}

#[test]
fn deep_document_scopes_match_incremental_scopes_and_theme_styles() {
    let depth = 300;
    let mut arrays = "[\n".repeat(depth);
    arrays.push_str("1\n");
    arrays.push_str(&"]\n".repeat(depth));
    // Several scopes per level, closed back out.
    let mut mixed = "{\"k\": [\n".repeat(depth / 2);
    mixed.push_str("1, \"s\", true\n");
    mixed.push_str(&"]}\n".repeat(depth / 2));
    // Repeated climbs and partial descents across run boundaries.
    let mut sawtooth = String::new();
    let mut open = 0;
    for (climb, descent) in [(150, 40), (90, 130), (170, 25), (60, 200)] {
        for level in 0..climb {
            sawtooth.push_str(if level % 3 == 0 {
                "{\"key\": \n"
            } else {
                "[\n"
            });
        }
        sawtooth.push_str("\"leaf\", 2\n");
        open += climb;
        for _ in 0..descent.min(open) {
            sawtooth.push_str("],\n");
        }
        open -= descent.min(open);
    }
    let highlighter = Highlighter::bundled().unwrap();
    let theme = Theme::bundled("github-dark").unwrap();
    for source in [arrays, mixed, sawtooth] {
        assert_document_matches_incremental(&highlighter, &theme, &source, depth);
    }
}

fn assert_document_matches_incremental(
    highlighter: &Highlighter,
    theme: &Theme,
    source: &str,
    depth: usize,
) {
    let document = highlighter.tokenize("json", source).unwrap();
    let mut tokenizer =
        Tokenizer::for_bundled_language("json", TokenizerOptions::default()).unwrap();
    let mut state = tokenizer.initial_state();
    let mut deepest = 0;
    for (line, text) in document.lines().iter().zip(source.lines()) {
        let incremental = tokenizer.tokenize_line(text, &mut state).unwrap();
        assert_eq!(line.tokens().len(), incremental.tokens().len());
        for (token, expected) in line.tokens().iter().zip(incremental.tokens()) {
            let names = token.scopes().collect::<Vec<_>>();
            assert_eq!(names, expected.scopes().collect::<Vec<_>>());
            assert_eq!(token.scopes().len(), names.len());
            // A partially consumed view still reports and yields the rest.
            for skip in [names.len() / 2, 63, 64, 65] {
                let skip = skip.min(names.len());
                let mut rest = token.scopes();
                rest.by_ref().take(skip).for_each(drop);
                assert_eq!(rest.len(), names.len() - skip);
                assert!(rest.eq(names[skip..].iter().copied()));
            }
            assert_eq!(
                theme.resolve(token.scopes()),
                theme.resolve_scope_names(&names)
            );
            deepest = deepest.max(names.len());
        }
    }
    assert!(deepest > depth);
    let html = highlighter
        .highlight_html("json", source, "github-dark")
        .unwrap();
    let styled = highlighter
        .highlight_with_theme("json", source, theme)
        .unwrap();
    assert!(html.as_str().contains("<span"));
    assert_eq!(styled.lines().len(), document.lines().len());
}

/// A JSON document whose nested containers follow the bits of `seed`, so
/// every seed brings states and scope stacks no other seed has.
fn distinct_nested_json(seed: u32) -> String {
    let mut source = String::new();
    for group in 0..4 {
        for level in 0..24 {
            let bit = seed.rotate_left(group * 8) >> level & 1;
            source.push_str(if bit == 0 { "[\n" } else { "{\"k\":\n" });
        }
        source.push_str("1\n");
    }
    source
}

#[test]
fn a_shared_highlighter_stays_bounded_over_distinct_documents() {
    let highlighter = Highlighter::bundled().unwrap();
    let _ = highlighter.tokenize("json", "{}").unwrap();
    let before = live_bytes();
    let mut peak = 0;
    for seed in 0..2_000 {
        let document = highlighter
            .tokenize("json", &distinct_nested_json(seed))
            .unwrap();
        assert!(document.status().is_complete());
        drop(document);
        peak = peak.max(live_bytes() - before);
    }
    // A pooled tokenizer keeps every interned state, so it is dropped once
    // its estimated identity data passes 16 MiB.
    assert!(peak < 40 * MIB, "{peak} bytes at peak");
}

#[test]
fn incremental_deep_nesting_retains_bounded_scope_caches() {
    let mut tokenizer =
        Tokenizer::for_bundled_language("json", TokenizerOptions::default()).unwrap();
    let mut state = tokenizer.initial_state();
    let before = live_bytes();
    let mut deepest = 0;
    for _ in 0..3_000 {
        tokenizer
            .tokenize_line_with("[", &mut state, |token| {
                deepest = deepest.max(token.scopes().len());
            })
            .unwrap();
    }
    let retained = live_bytes() - before;
    assert_eq!(deepest, 3_002);
    // Resolved stacks are cached under a byte bound, not just an entry count.
    assert!(retained < 16 * MIB, "{retained} bytes retained");
}

#[test]
fn an_interrupted_line_does_not_degrade_the_next_line() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{
                "scopeName": "source.interrupt",
                "patterns": [
                    {"begin": "/\\*", "end": "(?<x>a|a)+\\k<x>b|\\*/", "name": "comment.block"},
                    {"match": "\\bkw\\b", "name": "keyword.kw"}
                ]
            }"#,
        )
        .unwrap();
    let line = format!("{}/* {}", "kw ".repeat(20), "a".repeat(30));
    let mut reference = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut reference_state = reference.initial_state();
    // The line exhausts the matching budget when it is not interrupted.
    assert_eq!(
        reference
            .tokenize_line(&line, &mut reference_state)
            .unwrap()
            .status(),
        HighlightStatus::Degraded
    );

    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut state = tokenizer.initial_state();
    let delivered = Cell::new(0);
    let result = tokenizer.tokenize_line_with_interrupt(
        &line,
        &mut state,
        |_| delivered.set(delivered.get() + 1),
        || delivered.get() > 0,
    );
    assert!(matches!(result, Err(Error::Interrupted)));
    assert_eq!(state, tokenizer.initial_state());
    assert_eq!(
        tokenizer.tokenize_line("kw", &mut state).unwrap().status(),
        HighlightStatus::Complete
    );
}

/// Tokenizes `lines` copies of `text` incrementally and keeps every line,
/// returning them with the bytes they and the tokenizer retain.
fn retained_incremental_lines(
    tokenizer: &mut Tokenizer,
    text: &str,
    lines: usize,
) -> (Vec<TokenizedLine>, isize) {
    let mut state = tokenizer.initial_state();
    let before = live_bytes();
    let kept = (0..lines)
        .map(|_| tokenizer.tokenize_line(text, &mut state).unwrap())
        .collect::<Vec<_>>();
    let retained = live_bytes() - before;
    (kept, retained)
}

/// Bytes that copying every level of every token's stack would take.
fn copied_stack_bytes(lines: &[TokenizedLine]) -> usize {
    lines
        .iter()
        .flat_map(TokenizedLine::tokens)
        .map(|token| token.scopes().len() * std::mem::size_of::<usize>() * 2)
        .sum()
}

#[test]
fn incremental_lines_opening_many_frames_retain_one_run_per_token() {
    let opens = 1_000;
    let text = "[".repeat(opens);
    let mut tokenizer =
        Tokenizer::for_bundled_language("json", TokenizerOptions::default()).unwrap();
    let (lines, retained) = retained_incremental_lines(&mut tokenizer, &text, 3);
    assert!(
        lines
            .iter()
            .all(|line| line.status() == HighlightStatus::Complete)
    );
    let deepest = lines[2].tokens().last().unwrap().scopes().len();
    assert!(deepest > 3 * opens, "{deepest} levels");
    // Earlier levels are shared between tokens, so the retained size grows
    // with the input rather than with every token's depth.
    let copied = copied_stack_bytes(&lines);
    assert!(retained < 8 * MIB, "{retained} bytes retained");
    assert!(
        (retained as usize) * 8 < copied,
        "{retained} of {copied} bytes"
    );

    // The same text tokenized as a document yields the same scopes.
    let source = [text.as_str(); 3].join("\n");
    let document = Highlighter::bundled()
        .unwrap()
        .tokenize("json", &source)
        .unwrap();
    for (expected, line) in document.lines().iter().zip(&lines) {
        assert_eq!(expected.tokens().len(), line.tokens().len());
        for (expected, token) in expected.tokens().iter().zip(line.tokens()) {
            assert_eq!(expected.scopes().len(), token.scopes().len());
            assert!(expected.scopes().eq(token.scopes()));
        }
    }
}

#[test]
fn incremental_custom_nesting_retains_one_run_per_token() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{
                "scopeName": "source.nest",
                "patterns": [{
                    "begin": ">", "end": "\\z", "name": "meta.nest",
                    "patterns": [{"include": "$self"}]
                }]
            }"#,
        )
        .unwrap();
    let opens = 1_000;
    let text = ">".repeat(opens);
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let (lines, retained) = retained_incremental_lines(&mut tokenizer, &text, 3);
    let mut deepest = 0;
    for line in &lines {
        assert_eq!(line.status(), HighlightStatus::Complete);
        for token in line.tokens() {
            let mut scopes = token.scopes();
            let len = scopes.len();
            assert_eq!(scopes.next(), Some("source.nest"));
            assert!(scopes.all(|scope| scope == "meta.nest"));
            deepest = deepest.max(len);
        }
    }
    assert!(deepest > opens, "{deepest} levels");
    let copied = copied_stack_bytes(&lines);
    assert!(retained < 8 * MIB, "{retained} bytes retained");
    assert!(
        (retained as usize) * 8 < copied,
        "{retained} of {copied} bytes"
    );
}

#[test]
fn styles_of_lines_opening_many_frames_match_resolution_by_name() {
    // Nest across several chunk boundaries, oscillate around the current
    // depth, then close back out, so styles resume from varied prefixes.
    let lines = [
        "{\"k\": [".repeat(60),
        "[[[[[[[[[[[[]]]]]]]]]]]] ".repeat(12),
        "\"s\", 1, [".repeat(40),
        format!("{}{}", "]".repeat(40), "]}".repeat(60)),
    ];
    let highlighter = Highlighter::bundled().unwrap();
    let theme = Theme::bundled("github-dark").unwrap();
    let mut session = highlighter.session_with_theme("json", &theme).unwrap();
    let mut deepest = 0;
    for text in &lines {
        let line = session.highlight_line(text).unwrap();
        for token in line.tokens() {
            let names = token.scopes().collect::<Vec<_>>();
            assert_eq!(token.style(), theme.resolve_scope_names(&names));
            deepest = deepest.max(names.len());
        }
    }
    assert!(deepest > 2 * 64, "{deepest} levels");
    let styled = highlighter
        .highlight_with_theme("json", &lines.join("\n"), &theme)
        .unwrap();
    for line in styled.lines() {
        for token in line.tokens() {
            let names = token.scopes().collect::<Vec<_>>();
            assert_eq!(token.style(), theme.resolve_scope_names(&names));
        }
    }
}
