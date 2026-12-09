#![no_main]

use libfuzzer_sys::fuzz_target;
use std::ops::Range;
use syntaxmate::{
    GrammarRegistry, HighlightStatus, Token, TokenizedLine, Tokenizer, TokenizerOptions,
};

/// One line's status and its tokens' ranges and scope names.
type Snapshot = (HighlightStatus, Vec<(Range<usize>, Vec<String>)>);

fn tokens(tokens: &[Token]) -> Vec<(Range<usize>, Vec<String>)> {
    tokens
        .iter()
        .map(|token| (token.range(), token.scopes().map(str::to_owned).collect()))
        .collect()
}

fn snapshot(line: &TokenizedLine) -> Snapshot {
    (line.status(), tokens(line.tokens()))
}

/// Results that hit a resource limit may differ between calls, because limits
/// are charged per call; complete results must agree.
fn assert_agree(left: &Snapshot, right: &Snapshot, what: &str) {
    if left.0.is_complete() && right.0.is_complete() {
        assert_eq!(left.1, right.1, "{what}");
    }
}

fuzz_target!(|data: &[u8]| {
    let Some(split) = data.iter().position(|byte| *byte == 0) else {
        return;
    };
    let Ok(grammar) = std::str::from_utf8(&data[..split]) else {
        return;
    };
    let Ok(source) = std::str::from_utf8(&data[split + 1..]) else {
        return;
    };
    let mut registry = GrammarRegistry::new();
    let Ok(root) = registry.add_json(grammar) else {
        return;
    };
    let options = TokenizerOptions {
        max_line_bytes: 16 * 1024,
        line_cache_entries: 64,
    };
    let Ok(mut tokenizer) = Tokenizer::new(&registry, root, options) else {
        return;
    };
    let document = tokenizer.tokenize(source);
    // `tokenize_line` takes raw lines and drops one trailing `\r` itself.
    let raw_lines = source.split('\n').collect::<Vec<_>>();
    // Logical lines: one `\r` at the end of a line is part of the terminator.
    let source_lines = raw_lines
        .iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>();
    assert_eq!(document.lines().len(), source_lines.len());
    for (line, text) in document.lines().iter().zip(&source_lines) {
        for span in line.tokens() {
            let range = span.range();
            assert!(range.start <= range.end);
            assert!(range.end <= text.len());
            assert!(text.is_char_boundary(range.start));
            assert!(text.is_char_boundary(range.end));
            for _ in span.scopes() {}
        }
    }
    let reference = document.lines().iter().map(snapshot).collect::<Vec<_>>();

    // A fresh tokenizer gives the same result, statuses included, and counting
    // diagnostics does not change what is tokenized.
    let mut fresh = Tokenizer::new(&registry, root, options).unwrap();
    fresh.set_diagnostics_enabled(true);
    let again = fresh.tokenize(source);
    assert_eq!(
        again.lines().iter().map(snapshot).collect::<Vec<_>>(),
        reference,
        "a fresh tokenizer with diagnostics on disagrees"
    );
    assert_eq!(again.status(), document.status());

    let mut state = tokenizer.initial_state();
    let mut replay_state = tokenizer.initial_state();
    for (line_index, text) in raw_lines.iter().enumerate() {
        let incremental = tokenizer.tokenize_line(text, &mut state).unwrap();
        let replay = tokenizer.tokenize_line(text, &mut replay_state).unwrap();
        // Cache hits must preserve completion status as well as tokens:
        // replaying cached partial output does not make it complete.
        assert_eq!(incremental.status(), replay.status());
        assert_eq!(incremental.tokens(), replay.tokens());
        assert_eq!(state.depth(), replay_state.depth());
        let incremental = (incremental.status(), tokens(incremental.tokens()));
        assert_agree(&reference[line_index], &incremental, "incremental");
    }

    // The whole document again, now with a warm line cache.
    let warm = tokenizer.tokenize(source);
    for (line, expected) in warm.lines().iter().zip(&reference) {
        assert_agree(expected, &snapshot(line), "warm document");
    }

    if source_lines.len() > 1 {
        let selector = data.last().copied().unwrap_or(0) as usize;
        let start = selector % source_lines.len();
        let end = (start + 1 + selector / source_lines.len()).min(source_lines.len());
        let mut checkpoints = tokenizer.checkpoints(1 + selector % 8);
        for _ in 0..2 {
            let viewport = tokenizer
                .tokenize_viewport(source, start..end, &mut checkpoints)
                .unwrap();
            assert_eq!(viewport.lines().len(), end - start);
            for (actual, expected) in viewport.lines().iter().zip(&reference[start..end]) {
                assert_agree(expected, &snapshot(actual), "viewport");
            }
        }
    }
});
