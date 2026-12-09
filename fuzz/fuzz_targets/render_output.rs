#![no_main]

//! Renders fuzzed grammars and source to HTML and ANSI and checks that the
//! output contains the source only as escaped text: HTML text round-trips and
//! its tags stay well formed, and sanitized ANSI output has no raw control
//! characters other than SGR sequences, tabs, and line terminators.

use libfuzzer_sys::fuzz_target;
use syntaxmate::{
    AnsiOptions, GrammarRegistry, HtmlOptions, Theme, Tokenizer, TokenizerOptions, render_ansi,
    render_html, style_document,
};

const THEME: &str = r##"{"tokenColors":[
  {"settings":{"foreground":"#c9d1d9","background":"#0d1117"}},
  {"scope":"comment","settings":{"foreground":"#8b949e","fontStyle":"italic"}},
  {"scope":["keyword","storage"],"settings":{"foreground":"#ff7b72","fontStyle":"bold"}},
  {"scope":"string","settings":{"foreground":"#a5d6ff","fontStyle":"underline"}},
  {"scope":"source a","settings":{"background":"#112233"}}
]}"##;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, data)) = data.split_last() else {
        return;
    };
    let Some(split) = data.iter().position(|byte| *byte == 0) else {
        return;
    };
    let (Ok(grammar), Ok(source)) = (
        std::str::from_utf8(&data[..split]),
        std::str::from_utf8(&data[split + 1..]),
    ) else {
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
    let theme = Theme::from_json(THEME).expect("the fixed theme parses");
    let document = style_document(tokenizer.tokenize(source), &theme);

    let html = HtmlOptions {
        include_wrapper: selector & 1 != 0,
        include_scopes: selector & 2 != 0,
        class_prefix: (selector & 4 != 0).then(|| "sm".to_owned()),
        ..HtmlOptions::default()
    };
    let rendered = render_html(source, &document, &html).expect("HTML renders its own document");
    check_html(rendered.as_str(), source);

    let ansi = AnsiOptions {
        colors: selector & 8 != 0,
        include_default_background: selector & 16 != 0,
        ..AnsiOptions::default()
    };
    let rendered = render_ansi(source, &document, &ansi).expect("ANSI renders its own document");
    check_ansi(rendered.as_str());
});

/// Checks that tags are well formed and that the text between them, unescaped,
/// is the source.
fn check_html(html: &str, source: &str) {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(['<', '>']) {
        assert!(rest[start..].starts_with('<'), "raw `>` in text: {html:?}");
        unescape(&rest[..start], &mut text, html);
        let end = start + rest[start..].find('>').expect("closed tag");
        check_tag(&rest[start + 1..end], html);
        rest = &rest[end + 1..];
    }
    unescape(rest, &mut text, html);
    assert_eq!(text, source, "HTML text differs from the source: {html:?}");
}

/// A tag is `/name` or `name attribute="value" …`; values hold no raw quotes
/// or angle brackets, and names only ASCII letters, digits, and `-`.
fn check_tag(tag: &str, html: &str) {
    assert!(!tag.contains('<'), "`<` inside a tag: {html:?}");
    let mut quoted = false;
    for character in tag.strip_prefix('/').unwrap_or(tag).chars() {
        if character == '"' {
            quoted = !quoted;
        } else if !quoted {
            assert!(
                character.is_ascii_alphanumeric() || matches!(character, ' ' | '-' | '='),
                "unexpected {character:?} in tag {tag:?}: {html:?}"
            );
        }
    }
    assert!(!quoted, "unterminated attribute in tag {tag:?}: {html:?}");
}

fn unescape(text: &str, output: &mut String, html: &str) {
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        rest = &rest[index..];
        let (entity, character) = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&#39;", '\''),
        ]
        .into_iter()
        .find(|(entity, _)| rest.starts_with(entity))
        .unwrap_or_else(|| panic!("unescaped `&` in text: {html:?}"));
        output.push(character);
        rest = &rest[entity.len()..];
    }
    output.push_str(rest);
}

/// With sanitizing on, the only control characters are SGR escape sequences,
/// tabs, line feeds, and a carriage return that ends a CRLF terminator.
fn check_ansi(ansi: &str) {
    let mut characters = ansi.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\x1b' => {
                assert_eq!(characters.next(), Some('['), "escape without CSI: {ansi:?}");
                loop {
                    match characters.next() {
                        Some('m') => break,
                        Some(digit) if digit.is_ascii_digit() || digit == ';' => {}
                        other => panic!("not an SGR sequence ({other:?}): {ansi:?}"),
                    }
                }
            }
            '\r' => assert_eq!(
                characters.peek(),
                Some(&'\n'),
                "bare carriage return: {ansi:?}"
            ),
            '\n' | '\t' => {}
            other => assert!(!other.is_control(), "raw control {other:?}: {ansi:?}"),
        }
    }
}
