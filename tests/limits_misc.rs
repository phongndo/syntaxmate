//! Inputs whose cost or output must stay bounded: unknown names, file names
//! with many dots, and a trailing carriage return in ANSI output.

use std::time::{Duration, Instant};

use syntaxmate::{AnsiOptions, Catalog, Error, Highlighter, Theme, themes};

/// Far above the expected cost, which is milliseconds even in debug builds.
const GENEROUS: Duration = Duration::from_secs(1);

const MEGABYTE: usize = 1 << 20;

fn timed<T>(label: &str, run: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let value = run();
    let elapsed = start.elapsed();
    assert!(elapsed < GENEROUS, "{label} took {elapsed:?}");
    value
}

#[test]
fn huge_unknown_language_names_are_cheap_and_echoed_briefly() {
    let highlighter = Highlighter::bundled().unwrap();
    let short = highlighter.tokenize(&"z".repeat(65), "x").unwrap_err();
    for name in ["z".repeat(MEGABYTE), "é".repeat(MEGABYTE / 2)] {
        let error = timed("unknown language", || {
            highlighter.tokenize(&name, "x").unwrap_err()
        });
        let Error::UnknownLanguage(unknown) = &error else {
            panic!("expected an unknown language, got {error}");
        };
        assert_eq!(unknown.name(), name);
        assert_eq!(unknown.suggestion(), None);
        let message = error.to_string();
        assert!(message.len() <= short.to_string().len() * 2, "{message}");
        assert!(message.contains('…'), "{message}");
    }
}

#[test]
fn huge_unknown_theme_names_are_cheap_and_echoed_briefly() {
    let highlighter = Highlighter::bundled().unwrap();
    let short = Theme::bundled(&"z".repeat(65)).unwrap_err().to_string();
    let name = "z".repeat(MEGABYTE);
    let error = timed("unknown theme", || {
        highlighter.highlight("rust", "x", &name).unwrap_err()
    });
    let Error::UnknownTheme(unknown) = &error else {
        panic!("expected an unknown theme, got {error}");
    };
    assert_eq!(*unknown, name);
    assert_eq!(error.to_string(), short);
}

#[test]
fn near_misses_still_get_suggestions() {
    let highlighter = Highlighter::bundled().unwrap();
    let Err(Error::UnknownLanguage(language)) = highlighter.tokenize("  PYTHNO ", "x") else {
        panic!("expected an unknown language");
    };
    assert_eq!(language.suggestion(), Some("python"));
    let Err(Error::UnknownTheme(theme)) = Theme::bundled("GitHub-Dark-High-Contrsat") else {
        panic!("expected an unknown theme");
    };
    assert_eq!(theme.suggestion(), Some("github-dark-high-contrast"));
}

#[test]
fn file_names_with_many_dots_are_detected_in_linear_time() {
    let catalog = Catalog::bundled();
    let dots = ".".repeat(MEGABYTE / 2);
    assert_eq!(timed("dots", || catalog.detect_path(&dots)), None);
    let dotted = format!("{}rs", "a.".repeat(MEGABYTE / 4));
    assert_eq!(
        timed("dotted", || catalog.detect_path(&dotted)),
        Some("rust")
    );
    let wide = format!("{}.RS", "é.".repeat(MEGABYTE / 4));
    assert_eq!(timed("wide", || catalog.detect_path(&wide)), Some("rust"));
    let unknown = format!("{}.zzz", "a.".repeat(MEGABYTE / 4));
    assert_eq!(timed("unknown", || catalog.detect_path(&unknown)), None);
    let path = format!("{}/x.rs", "d.".repeat(MEGABYTE / 4));
    assert_eq!(
        timed("directories", || catalog.detect_path(&path)),
        Some("rust")
    );
}

#[test]
fn path_detection_keeps_the_longest_suffix_and_ignores_ascii_case() {
    let catalog = Catalog::bundled();
    for (path, language) in [
        ("view.blade.php", Some("blade")),
        ("VIEW.BLADE.PHP", Some("blade")),
        ("index.php", Some("php")),
        ("site.conf.erb", Some("nginx")),
        ("page.html.erb", Some("erb")),
        ("x.erb", Some("erb")),
        ("types.d.ts", Some("typescript")),
        ("dir/Main.RS", Some("rust")),
        ("é.rs", Some("rust")),
        ("ü.é.rs", Some("rust")),
        ("a.é", None),
        ("a.ŕs", None),
        ("CMakeLists.txt", Some("cmake")),
        ("rs", None),
        ("rs.", None),
    ] {
        assert_eq!(catalog.detect_path(path), language, "{path}");
    }
}

#[test]
fn sanitized_ansi_shows_a_trailing_carriage_return() {
    let highlighter = Highlighter::bundled().unwrap();
    let trusted = AnsiOptions {
        sanitize_control_characters: false,
        ..AnsiOptions::default()
    };
    for source in ["// x\r", "\r", "x\n\r"] {
        let sanitized = highlighter
            .highlight_ansi("rust", source, themes::GITHUB_DARK)
            .unwrap();
        assert!(!sanitized.as_str().contains('\r'), "{sanitized:?}");
        assert!(sanitized.as_str().ends_with('␍'), "{sanitized:?}");
        let document = highlighter
            .highlight("rust", source, themes::GITHUB_DARK)
            .unwrap();
        let rendered = syntaxmate::render_ansi(source, &document, &AnsiOptions::default()).unwrap();
        assert_eq!(rendered, sanitized);

        let raw = highlighter
            .highlight_ansi_with_options("rust", source, themes::GITHUB_DARK, &trusted)
            .unwrap();
        assert_eq!(
            raw.as_str().strip_suffix('\r'),
            sanitized.as_str().strip_suffix('␍'),
            "{raw:?}"
        );
    }
    for source in ["// x\r\n", "// x\n", "// x\r\ny\r\n"] {
        let sanitized = highlighter
            .highlight_ansi("rust", source, themes::GITHUB_DARK)
            .unwrap();
        assert!(sanitized.as_str().ends_with('\n'), "{sanitized:?}");
        assert_eq!(
            sanitized.as_str().matches("\r\n").count(),
            source.matches("\r\n").count(),
            "{sanitized:?}"
        );
        assert!(!sanitized.as_str().contains('␍'), "{sanitized:?}");
    }
}
