use crate::{
    Catalog, Error, GrammarRegistry, HighlightStatus, Highlighter, HtmlOptions, PreparedLanguage,
    Theme, Tokenizer, TokenizerOptions, render_html, style_document,
};

#[cfg(feature = "diagnostics")]
#[test]
fn zero_line_cache_entries_disables_replay() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{"scopeName":"source.cache","patterns":[{"match":"word","name":"word.cache"}]}"#,
        )
        .unwrap();
    let mut cached = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut uncached = Tokenizer::new(
        &registry,
        root,
        TokenizerOptions {
            line_cache_entries: 0,
            ..TokenizerOptions::default()
        },
    )
    .unwrap();
    cached.set_diagnostics_enabled(true);
    uncached.set_diagnostics_enabled(true);
    let source = "word\nword\nword\nword";
    for _ in 0..2 {
        assert_eq!(cached.tokenize(source), uncached.tokenize(source));
    }
    assert!(cached.take_diagnostics().line_cache_hits > 0);
    let counters = uncached.take_diagnostics();
    assert_eq!(counters.line_cache_hits, 0, "{counters:#?}");
    assert_eq!(counters.line_cache_evictions, 0, "{counters:#?}");
}

#[test]
fn cached_budget_exhaustion_remains_degraded() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(r#"{"scopeName":"source.budget","patterns":[{"match":"(a|aa)+(?=$)","name":"invalid.budget"},{"match":"!","name":"punctuation.safe"}]}"#)
        .unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let source = format!("{}!", "a".repeat(24));
    let first = tokenizer.tokenize(&source);
    assert_eq!(first.status(), HighlightStatus::Degraded);
    let warm = tokenizer.tokenize(&source);
    assert_eq!(warm.status(), HighlightStatus::Degraded);
    assert_eq!(first, warm);

    let mut state = tokenizer.initial_state();
    let line = tokenizer.tokenize_line(&source, &mut state).unwrap();
    assert_eq!(line.status(), HighlightStatus::Degraded);
    let mut state = tokenizer.initial_state();
    let mut buffer = Vec::new();
    assert_eq!(
        tokenizer
            .tokenize_line_into(&source, &mut state, &mut buffer)
            .unwrap(),
        line.status()
    );
    assert_eq!(line.tokens(), buffer);
    let mut state = tokenizer.initial_state();
    let mut delivered = Vec::new();
    assert_eq!(
        tokenizer
            .tokenize_line_with(&source, &mut state, |token| delivered.push(token))
            .unwrap(),
        line.status()
    );
    assert_eq!(line.tokens(), delivered);

    let mut checkpoints = tokenizer.checkpoints(1);
    let viewport = tokenizer
        .tokenize_viewport(&source, 0..1, &mut checkpoints)
        .unwrap();
    assert_eq!(viewport, first);
    checkpoints.invalidate_from(0);
    let safe = tokenizer
        .tokenize_viewport("!", 0..1, &mut checkpoints)
        .unwrap();
    assert!(
        safe.status().is_complete(),
        "degradation must not leak into later calls"
    );
    let prepared = PreparedLanguage::new(&registry, root).unwrap();
    assert!(
        prepared
            .tokenizer(TokenizerOptions::default())
            .tokenize("!")
            .status()
            .is_complete()
    );

    let theme = Theme::from_json(r#"{"name":"plain","tokenColors":[]}"#).unwrap();
    let styled = style_document(warm, &theme);
    assert_eq!(styled.status(), HighlightStatus::Degraded);
    #[cfg(feature = "html")]
    assert_eq!(
        render_html(&source, &styled, &HtmlOptions::default())
            .unwrap()
            .status(),
        HighlightStatus::Degraded
    );
    #[cfg(feature = "ansi")]
    assert_eq!(
        crate::render_ansi(&source, &styled, &crate::AnsiOptions::default())
            .unwrap()
            .status(),
        HighlightStatus::Degraded
    );
}

#[test]
fn dynamic_delimiter_limit_reports_degradation_across_replay_and_sessions() {
    for kind in ["end", "while"] {
        let grammar = serde_json::json!({
            "scopeName": "source.delimiter-limit",
            "patterns": [{"begin": "^<<(.+)$", kind: "(?x)^\\1$", "name": "meta.block"}]
        });
        let mut registry = GrammarRegistry::new();
        let root = registry.add_json(&grammar.to_string()).unwrap();
        let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();

        // Escaping doubles spaces in the dynamic pattern. Both begin lines
        // fit the default line budget; only the latter exceeds substitution's
        // existing 4096-byte bound.
        for (length, expected) in [
            (2000, HighlightStatus::Complete),
            (2050, HighlightStatus::Degraded),
        ] {
            let delimiter = " ".repeat(length);
            let begin = format!("<<{delimiter}");
            let source = format!("{begin}\n{delimiter}\nafter\n");
            let first = tokenizer.tokenize(&source);
            assert_eq!(first.status(), expected, "{kind}, {length}");
            assert_eq!(first.lines()[0].status(), expected);
            let cached = tokenizer.tokenize(&source);
            assert_eq!(cached, first, "cached {kind}, {length}");

            let mut state = tokenizer.initial_state();
            let owned = tokenizer.tokenize_line(&begin, &mut state).unwrap();
            assert_eq!(owned.status(), expected, "line {kind}, {length}");
            let mut state = tokenizer.initial_state();
            let mut buffer = Vec::new();
            assert_eq!(
                tokenizer
                    .tokenize_line_into(&begin, &mut state, &mut buffer)
                    .unwrap(),
                expected
            );
            assert_eq!(buffer, owned.tokens());
            let mut state = tokenizer.initial_state();
            let mut delivered = Vec::new();
            assert_eq!(
                tokenizer
                    .tokenize_line_with(&begin, &mut state, |token| delivered.push(token))
                    .unwrap(),
                expected
            );
            assert_eq!(delivered, owned.tokens());

            let mut checkpoints = tokenizer.checkpoints(1);
            for _ in 0..2 {
                assert_eq!(
                    tokenizer
                        .tokenize_viewport(&source, 0..1, &mut checkpoints)
                        .unwrap()
                        .status(),
                    expected
                );
            }
            assert!(tokenizer.tokenize("plain").status().is_complete());
            let mut fresh = tokenizer.initial_state();
            assert!(
                tokenizer
                    .tokenize_line("plain", &mut fresh)
                    .unwrap()
                    .status()
                    .is_complete()
            );
        }
    }
}

#[test]
fn capture_retokenization_budget_exhaustion_is_reported() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{
        "scopeName":"source.budget",
        "patterns":[{"match":"(.+)","captures":{"1":{"patterns":[
            {"match":"(a|aa)+(?=$)","name":"invalid.budget"},
            {"match":"!","name":"punctuation.safe"}
        ]}}}]
    }"#,
        )
        .unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    assert_eq!(
        tokenizer.tokenize(&format!("{}!", "a".repeat(24))).status(),
        HighlightStatus::Degraded
    );
}

#[test]
fn while_budget_exhaustion_is_reported() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{
        "scopeName":"source.budget",
        "patterns":[{"begin":"^>","while":"(a|aa)+(?=$)","name":"meta.block"}]
    }"#,
        )
        .unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut state = tokenizer.initial_state();
    assert!(
        tokenizer
            .tokenize_line(">", &mut state)
            .unwrap()
            .status()
            .is_complete()
    );
    assert_eq!(
        tokenizer
            .tokenize_line(&format!("{}!", "a".repeat(24)), &mut state)
            .unwrap()
            .status(),
        HighlightStatus::Degraded
    );
}

#[test]
fn public_runtime_types_are_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Highlighter>();
    assert_send::<PreparedLanguage>();
    assert_send::<Tokenizer>();
    assert_send::<crate::TokenizerState>();
    assert_send::<Theme>();
    fn assert_sync<T: Sync>() {}
    assert_sync::<Highlighter>();
    assert_sync::<Theme>();
}

#[test]
fn prepared_language_is_an_explicit_shared_immutable_boundary() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PreparedLanguage>();

    let prepared = PreparedLanguage::for_bundled_language("rust").unwrap();
    let initial = prepared.stats();
    assert!(initial.grammar_count() >= 1);
    assert!(initial.compiled_pattern_count() <= initial.static_pattern_capacity());
    assert!(initial.static_pattern_retained_bytes() <= initial.static_pattern_byte_capacity());
    assert!(initial.static_candidate_count() <= initial.static_candidate_capacity());
    assert!(initial.static_candidate_retained_bytes() <= initial.static_candidate_byte_capacity());

    let mut first = prepared.tokenizer(TokenizerOptions::default());
    let mut second = Tokenizer::from_prepared(&prepared, TokenizerOptions::default());
    assert_eq!(
        first.tokenize("fn first() {}"),
        second.tokenize("fn first() {}")
    );
}

#[test]
fn every_bundled_language_fits_the_preparation_bounds() {
    for language in Catalog::bundled().languages() {
        let prepared = PreparedLanguage::for_bundled_language(language)
            .unwrap_or_else(|error| panic!("failed to prepare {language}: {error}"));
        let stats = prepared.stats();
        assert!(stats.compiled_pattern_count() <= stats.static_pattern_capacity());
        assert!(stats.static_pattern_retained_bytes() <= stats.static_pattern_byte_capacity());
        assert!(stats.static_candidate_count() <= stats.static_candidate_capacity());
        assert!(stats.static_candidate_retained_bytes() <= stats.static_candidate_byte_capacity());
    }
}

#[test]
fn batteries_included_api_detects_tokenizes_and_styles() {
    let catalog = Catalog::bundled();
    assert_eq!(catalog.detect_path("src/main.rs"), Some("rust"));
    assert!(catalog.languages().len() >= 264);
    assert_eq!(
        catalog.themes(),
        vec![
            "github-dark",
            "github-dark-high-contrast",
            "github-light",
            "github-light-high-contrast",
        ]
    );

    let highlighter = Highlighter::bundled().unwrap();
    let document = highlighter
        .highlight("rust", "fn main() {}", "github-dark")
        .unwrap();
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert_eq!(document.lines().len(), 1);
    assert!(!document.lines()[0].tokens().is_empty());
}

#[test]
fn custom_grammar_and_theme_work_without_product_types() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{
                "scopeName": "source.demo",
                "patterns": [{"match": "\\b(todo|done)\\b", "name": "keyword.demo"}]
            }"#,
        )
        .unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let document = tokenizer.tokenize("todo then done");
    assert_eq!(document.status(), HighlightStatus::Complete);
    assert!(
        document.lines()[0]
            .tokens()
            .iter()
            .any(|span| { span.scopes().any(|scope| scope == "keyword.demo") })
    );

    let theme = Theme::from_json(
        r##"{
            "name": "Demo",
            "tokenColors": [{
                "scope": "keyword",
                "settings": {"foreground": "#ff0000", "fontStyle": "bold"}
            }]
        }"##,
    )
    .unwrap();
    assert_eq!(theme.name(), "Demo");

    let highlighted = style_document(document, &theme);
    assert!(highlighted.lines()[0].tokens().iter().any(|span| {
        span.style()
            .foreground
            .is_some_and(|color| color.red == 255 && color.green == 0 && color.blue == 0)
    }));
    let html = render_html("todo then done", &highlighted, &HtmlOptions::default()).unwrap();
    assert!(html.as_str().contains("color:#ff0000"));
}

#[test]
fn incremental_output_matches_complete_document_scopes() {
    let source = "fn main() {\n    let value = \"text\";\n}";
    let highlighter = Highlighter::bundled().unwrap();
    let complete = highlighter.tokenize("rust", source).unwrap();
    let mut session = highlighter.session("rust", "github-dark").unwrap();

    for (line_index, text) in source.lines().enumerate() {
        let incremental = session.highlight_line(text).unwrap();
        assert_eq!(incremental.status(), HighlightStatus::Complete);
        let incremental_scopes = incremental
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.range(),
                    span.scopes().map(str::to_owned).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        let complete_scopes = complete.lines()[line_index]
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.range(),
                    span.scopes().map(str::to_owned).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(incremental_scopes, complete_scopes);
    }
}

#[test]
fn incremental_highlight_sinks_match_owned_output() {
    let highlighter = Highlighter::bundled().unwrap();
    let mut owned = highlighter.session("rust", "github-dark").unwrap();
    let mut reusable = highlighter.session("rust", "github-dark").unwrap();
    let mut callback = highlighter.session("rust", "github-dark").unwrap();
    let mut buffer = Vec::new();

    for line in ["fn main() {", "    let value = \"λ\";", "}"] {
        let expected = owned.highlight_line(line).unwrap();
        let status = reusable.highlight_line_into(line, &mut buffer).unwrap();
        let mut emitted = Vec::new();
        let callback_status = callback
            .highlight_line_with(line, |span| emitted.push(span))
            .unwrap();

        assert_eq!(status, expected.status());
        assert_eq!(callback_status, expected.status());
        assert_eq!(buffer, expected.tokens());
        assert_eq!(emitted, expected.tokens());
    }

    let snapshot = buffer.clone();
    assert_eq!(
        reusable
            .highlight_line_into("invalid\nline", &mut buffer)
            .unwrap_err(),
        Error::InvalidLine
    );
    assert_eq!(buffer, snapshot);
}

#[test]
fn incremental_session_reset_replays_from_document_start() {
    let highlighter = Highlighter::bundled().unwrap();
    let mut session = highlighter.session("rust", "github-dark").unwrap();
    let lines = ["fn replay() {", "    let text = r#\"open", "continued"];
    let first = lines
        .iter()
        .map(|line| session.highlight_line(line).unwrap())
        .collect::<Vec<_>>();
    assert!(!session.state().is_initial());

    session.reset();
    assert!(session.state().is_initial());
    let replayed = lines
        .iter()
        .map(|line| session.highlight_line(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(replayed, first);
}

#[test]
fn incremental_session_state_detects_convergence() {
    let highlighter = Highlighter::bundled().unwrap();
    let mut session = highlighter.session("rust", "github-dark").unwrap();
    let other = highlighter.session("rust", "github-dark").unwrap();
    assert_ne!(session.state(), other.state());
    session.highlight_line("/* open").unwrap();
    session.highlight_line("body").unwrap();
    let inside = session.state().clone();
    session.highlight_line("*/").unwrap();
    let closed = session.state().clone();
    let suffix = session.highlight_line("let value = 1;").unwrap();
    let end = session.state().clone();

    session.reset();
    session.highlight_line("/* open").unwrap();
    session.highlight_line("body */").unwrap();
    assert_ne!(session.state(), &inside);
    session.highlight_line("*/").unwrap();
    assert_eq!(session.state(), &closed);
    assert_eq!(session.highlight_line("let value = 1;").unwrap(), suffix);
    assert_eq!(session.state(), &end);
}

#[test]
fn incremental_session_accepts_a_custom_theme() {
    let theme = Theme::from_json(
        r##"{
            "name": "Custom",
            "tokenColors": [{
                "scope": "keyword",
                "settings": {"foreground": "#112233"}
            }]
        }"##,
    )
    .unwrap();
    let highlighter = Highlighter::bundled().unwrap();
    let mut session = highlighter.session_with_theme("rust", &theme).unwrap();
    let line = session.highlight_line("fn main() {}").unwrap();
    assert_eq!(line.status(), HighlightStatus::Complete);
    assert!(line.tokens().iter().any(|span| {
        span.style().foreground
            == Some(crate::RgbColor {
                red: 0x11,
                green: 0x22,
                blue: 0x33,
            })
    }));
}

#[test]
fn viewport_output_matches_complete_document_slice() {
    let source = "fn first() {}\nfn second() {\n    let value = 2;\n}\n";
    let mut full_tokenizer =
        Tokenizer::for_bundled_language("rust", TokenizerOptions::default()).unwrap();
    let full = full_tokenizer.tokenize(source);

    let mut viewport_tokenizer =
        Tokenizer::for_bundled_language("rust", TokenizerOptions::default()).unwrap();
    let mut checkpoints = viewport_tokenizer.checkpoints(2);
    let viewport = viewport_tokenizer
        .tokenize_viewport(source, 1..4, &mut checkpoints)
        .unwrap();
    assert_eq!(viewport.lines().len(), 3);

    for (actual, expected) in viewport.lines().iter().zip(&full.lines()[1..4]) {
        let actual_scopes = actual
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.range(),
                    span.scopes().map(str::to_owned).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        let expected_scopes = expected
            .tokens()
            .iter()
            .map(|span| {
                (
                    span.range(),
                    span.scopes().map(str::to_owned).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual_scopes, expected_scopes);
    }
}

#[test]
fn tokenizer_state_cannot_cross_tokenizer_instances() {
    let grammar = r#"{"scopeName":"source.demo","patterns":[]}"#;
    let mut registry = GrammarRegistry::new();
    let root = registry.add_json(grammar).unwrap();
    let first = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut second = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let mut state = first.initial_state();

    assert_eq!(
        second.tokenize_line("text", &mut state).unwrap_err(),
        Error::StateMismatch
    );
}

#[test]
fn unified_tokens_own_scopes_and_match_incremental_output() {
    use crate::{HighlightedLine, HighlightedToken, ScopeStackId, Scopes, Token, TokenizedLine};
    fn assert_key<T: Copy + Eq + std::hash::Hash>() {}
    assert_key::<ScopeStackId>();
    fn names(scopes: Scopes<'_>) -> Vec<&str> {
        scopes.collect()
    }

    let source = "let café = true;";
    let highlighter = Highlighter::bundled().unwrap();
    let document = highlighter
        .tokenize("rust", &format!("{source}\n"))
        .unwrap();
    let line: &TokenizedLine = &document.lines()[0];
    let tokens: Vec<Token> = line.tokens().to_vec();
    assert!(tokens.iter().all(|token| token.scope_stack().is_some()));
    let theme = Theme::bundled("github-dark").unwrap();
    let highlighted = style_document(document, &theme);
    let styled_line: &HighlightedLine = &highlighted.lines()[0];
    let styled: Vec<HighlightedToken> = styled_line.tokens().to_vec();
    let mut session = highlighter.session_with_theme("rust", &theme).unwrap();
    let incremental: HighlightedLine = session.highlight_line(source).unwrap();
    assert_eq!(incremental, *styled_line);
    drop(highlighted);
    drop(highlighter);
    drop(session);
    assert_eq!(incremental.tokens(), styled);

    for (token, styled) in tokens.iter().zip(&styled) {
        let mut scopes = token.scopes();
        let count = scopes.len();
        assert!(count > 0);
        assert_eq!(scopes.next(), Some("source.rust"));
        assert_eq!(scopes.len(), count - 1);
        let remaining = scopes.clone().collect::<Vec<_>>();
        assert_eq!(
            theme.resolve(scopes.clone()),
            theme.resolve_scope_names(&remaining)
        );
        while scopes.next().is_some() {}
        assert_eq!(scopes.len(), 0);
        assert_eq!(scopes.next(), None);
        assert_eq!(names(token.scopes()), names(styled.scopes()));
        assert_eq!(theme.resolve(token.scopes()), styled.style());
        assert!(source.get(token.range()).is_some());
    }
}

#[test]
fn unified_lines_report_individual_degradation_on_replay_and_viewports() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(r#"{"scopeName":"source.test","patterns":[]}"#)
        .unwrap();
    let mut tokenizer = Tokenizer::new(
        &registry,
        root,
        crate::TokenizerOptions {
            max_line_bytes: 8,
            ..Default::default()
        },
    )
    .unwrap();
    let source = "ok\ntoo long for limit\nok\n";
    let expected = [
        HighlightStatus::Complete,
        HighlightStatus::Degraded,
        HighlightStatus::Complete,
        HighlightStatus::Complete,
    ];
    for _ in 0..2 {
        let document = tokenizer.tokenize(source);
        assert_eq!(document.status(), HighlightStatus::Degraded);
        assert_eq!(
            document
                .lines()
                .iter()
                .map(|line| line.status())
                .collect::<Vec<_>>(),
            expected
        );
        let theme = Theme::from_rules(&[]).unwrap();
        let styled = style_document(document, &theme);
        assert_eq!(
            styled
                .lines()
                .iter()
                .map(|line| line.status())
                .collect::<Vec<_>>(),
            expected
        );
    }
    let mut checkpoints = tokenizer.checkpoints(1);
    let viewport = tokenizer
        .tokenize_viewport(source, 0..3, &mut checkpoints)
        .unwrap();
    assert_eq!(
        viewport
            .lines()
            .iter()
            .map(|line| line.status())
            .collect::<Vec<_>>(),
        expected[..3]
    );
}

#[test]
fn theme_facade_exposes_defaults_colors_and_validates_rules() {
    use crate::{FontModifiers, RgbColor, ThemeRule};
    let theme = Theme::from_json(
        r##"{"name":"custom","colors":{
        "editor.foreground":"#112233","editor.background":"#445566"},
        "tokenColors":[{"scope":"keyword","settings":{"fontStyle":"bold"}}]}"##,
    )
    .unwrap();
    assert_eq!(theme.name(), "custom");
    assert_eq!(
        theme.default_style().foreground,
        Some(RgbColor {
            red: 17,
            green: 34,
            blue: 51
        })
    );
    assert_eq!(
        theme.color("editor.background"),
        theme.default_style().background
    );
    assert_eq!(theme.color("unknown"), None);
    assert!(
        theme
            .resolve_scope_names(&["keyword"])
            .modifiers
            .contains(FontModifiers::BOLD)
    );
    let rules = [ThemeRule {
        scope: "keyword".into(),
        foreground: Some("#abcdef".into()),
        font_style: Some("italic".into()),
        ..Default::default()
    }];
    let theme = Theme::from_rules(&rules).unwrap();
    assert_eq!(
        theme.resolve_scope_names(&["keyword.rust"]).foreground,
        Some(RgbColor {
            red: 171,
            green: 205,
            blue: 239
        })
    );
    for json in ["{", "null"] {
        assert!(matches!(Theme::from_json(json), Err(Error::Theme(_))));
        assert!(matches!(Theme::validate_json(json), Err(Error::Theme(_))));
    }
    // An unusable color is ignored when loading and reported by validation.
    let json = r##"{"colors":{"editor.foreground":"#fff;}</style><script>"}}"##;
    assert_eq!(
        Theme::from_json(json).unwrap().default_style().foreground,
        None
    );
    assert!(matches!(Theme::validate_json(json), Err(Error::Theme(_))));
    for rule in [
        ThemeRule::default(),
        ThemeRule {
            scope: "keyword".into(),
            foreground: Some("#fff;}</style><script>".into()),
            ..Default::default()
        },
        ThemeRule {
            scope: "keyword".into(),
            font_style: Some("bold;display:none".into()),
            ..Default::default()
        },
    ] {
        assert!(matches!(Theme::from_rules(&[rule]), Err(Error::Theme(_))));
    }
}

#[cfg(feature = "diagnostics")]
#[test]
fn theme_diagnostics_accept_the_same_scope_view() {
    let highlighter = Highlighter::bundled().unwrap();
    let document = highlighter.tokenize("rust", "let x = true;\n").unwrap();
    let theme = Theme::bundled("github-dark").unwrap();
    for token in document.lines()[0].tokens() {
        let matched: crate::ThemeMatch<'_> = theme.resolve_with_match(token.scopes());
        let resolved: crate::ResolvedThemeStyle = theme.resolve_style(token.scopes());
        assert_eq!(matched.style, theme.resolve(token.scopes()));
        assert_eq!(matched.style, resolved.style);
        assert_eq!(matched.foreground_matched, resolved.foreground_matched);
        if let Some(score) = matched.score {
            let _: crate::ThemeSelectorScore = score;
            assert!(matched.selector.is_some());
        }
    }
}

#[test]
fn deeply_nested_styles_resume_exactly() {
    // Unclosed JSX elements nest one level per line; bracket runs nest on one
    // line with a punctuation leaf, so no bare prefix is emitted. Both resume
    // resolution from earlier stacks instead of rescanning every level.
    let jsx = "<a b=\"c\">{ x: [1, 'y'] }\n".repeat(250);
    let brackets = format!("{}{}\n", "([{".repeat(250), "}])".repeat(250));
    let highlighter = Highlighter::bundled().unwrap();
    for (language, source) in [("jsx", jsx.as_str()), ("smalltalk", brackets.as_str())] {
        let document = highlighter.tokenize(language, source).unwrap();
        let depth = document
            .lines()
            .iter()
            .flat_map(|line| line.tokens())
            .map(|token| token.scopes().count())
            .max()
            .unwrap();
        assert!(depth > 250, "{language} nests {depth} scopes");
        for name in ["github-light", "github-dark"] {
            let theme = Theme::bundled(name).unwrap();
            for token in document.lines().iter().flat_map(|line| line.tokens()) {
                let names = token.scopes().collect::<Vec<_>>();
                assert_eq!(
                    theme.resolve(token.scopes()),
                    theme.resolve_scope_names(&names),
                    "{language} {name} {:?}",
                    token.range()
                );
            }
        }
    }
}

#[test]
fn require_complete_turns_degraded_output_into_an_error() {
    let source = "fn long_line() {}";
    let complete = Highlighter::bundled().unwrap();
    let html = complete
        .highlight_html("rust", source, "github-dark")
        .unwrap()
        .require_complete()
        .unwrap();
    assert!(html.as_str().contains("<pre"));
    let tight = Highlighter::with_options(TokenizerOptions {
        max_line_bytes: 4,
        ..TokenizerOptions::default()
    })
    .unwrap();
    let degraded = [
        tight
            .highlight_html("rust", source, "github-dark")
            .unwrap()
            .require_complete()
            .map(drop),
        tight
            .highlight("rust", source, "github-dark")
            .unwrap()
            .require_complete()
            .map(drop),
        tight
            .tokenize("rust", source)
            .unwrap()
            .require_complete()
            .map(drop),
        tight
            .session("rust", "github-dark")
            .unwrap()
            .highlight_line(source)
            .unwrap()
            .require_complete()
            .map(drop),
    ];
    for result in degraded {
        assert_eq!(result, Err(Error::Incomplete));
    }
    let mut tokenizer = Tokenizer::for_bundled_language(
        "rust",
        TokenizerOptions {
            max_line_bytes: 4,
            ..TokenizerOptions::default()
        },
    )
    .unwrap();
    let mut state = tokenizer.initial_state();
    let line = tokenizer.tokenize_line(source, &mut state).unwrap();
    assert_eq!(line.require_complete().map(drop), Err(Error::Incomplete));
}

#[test]
fn a_trailing_carriage_return_is_part_of_the_terminator_everywhere() {
    let highlighter = Highlighter::bundled().unwrap();
    let names = |line: &crate::HighlightedLine| {
        line.tokens()
            .iter()
            .map(|token| {
                (
                    token.range(),
                    token.scopes().map(str::to_owned).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    for source in ["let a = 1;\r\nlet b = 2;\r", "x\r\n\r\n// c\r"] {
        let document = highlighter
            .highlight("rust", source, "github-dark")
            .unwrap();
        let lf = highlighter
            .highlight("rust", &source.replace('\r', ""), "github-dark")
            .unwrap();
        let mut session = highlighter.session("rust", "github-dark").unwrap();
        for ((line, plain), text) in document
            .lines()
            .iter()
            .zip(lf.lines())
            .zip(source.split('\n'))
        {
            assert_eq!(names(line), names(plain), "{source:?}");
            assert_eq!(
                names(&session.highlight_line(text).unwrap()),
                names(line),
                "{text:?}"
            );
        }
        let ansi = highlighter
            .highlight_ansi_with_options(
                "rust",
                source,
                "github-dark",
                &crate::AnsiOptions {
                    colors: false,
                    sanitize_control_characters: false,
                    ..crate::AnsiOptions::default()
                },
            )
            .unwrap();
        assert_eq!(ansi.as_str(), source);
    }
}

#[test]
fn theme_constants_match_the_bundled_catalog() {
    assert_eq!(crate::themes::ALL, Catalog::bundled().themes().as_slice());
    for name in crate::themes::ALL {
        Theme::bundled(name).unwrap();
    }
}

#[test]
fn an_interrupted_line_keeps_its_state() {
    let mut registry = GrammarRegistry::new();
    let root = registry
        .add_json(
            r#"{"scopeName":"source.interrupt","patterns":[
                {"begin":"\\(","end":"\\)","name":"meta.parens.interrupt","patterns":[{"include":"$self"}]},
                {"match":"a","name":"keyword.a.interrupt"}]}"#,
        )
        .unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let line = format!("({}", "a ".repeat(64));
    let collect = |tokenizer: &mut Tokenizer, state: &mut crate::TokenizerState| {
        let mut tokens = Vec::new();
        let status = tokenizer.tokenize_line_with_interrupt(
            &line,
            state,
            |token| {
                tokens.push((
                    token.range(),
                    token.scopes().map(str::to_owned).collect::<Vec<_>>(),
                ))
            },
            || false,
        );
        (status, tokens)
    };

    let mut state = tokenizer.initial_state();
    let (mut polls, mut sent) = (0, 0);
    let result = tokenizer.tokenize_line_with_interrupt(
        &line,
        &mut state,
        |_| sent += 1,
        || {
            polls += 1;
            true
        },
    );
    assert_eq!(result, Err(Error::Interrupted));
    assert_eq!((polls, sent), (1, 0));

    // The interrupted state tokenizes the line as a fresh one does.
    let mut fresh = tokenizer.initial_state();
    let expected = collect(&mut tokenizer, &mut fresh);
    assert_eq!(expected.0, Ok(HighlightStatus::Complete));
    assert!(expected.1.len() > 1);
    assert_eq!(collect(&mut tokenizer, &mut state), expected);
}
