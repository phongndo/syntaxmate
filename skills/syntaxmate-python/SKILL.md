---
name: syntaxmate-python
description: Use when highlighting code from Python with the syntaxmate package (HTML, ANSI, flat token arrays, incremental sessions, custom themes).
---

# Highlighting with syntaxmate for Python

Install with `pip install syntaxmate` (CPython 3.11+, `abi3` wheels).

## Core calls

- Create one `syntaxmate.Highlighter()` and reuse it; it caches prepared grammars, releases the GIL while highlighting, and is safe to share across threads.
- `hl.html(code, language, theme)` and `hl.ansi(code, language)` return strings. The theme defaults to `github-dark`.
- `hl.tokens(code, language, include_scopes=True)` returns flat arrays (`starts`, `lengths`, `style_ids`, `styles`, `line_starts`, `line_token_ranges`) instead of one object per token.
- `hl.session(language, theme)` highlights line by line; `session.line(text)` takes one line without `\n`, and `session.reset()` returns to the start of the document.
- `hl.detect(path=...)` or `hl.detect(first_line)` picks a language; `hl.canonical_language("py")` normalizes aliases.
- `Theme.bundled(name)` or `Theme.from_json(str | bytes | dict)` for themes; class mode plus `theme.stylesheet(prefix)` switches themes without re-highlighting.

## Rules that prevent subtle bugs

- Token offsets index Python `str` values (code points) by default; pass `unit="utf8"` or `unit="utf16"` for bytes or UTF-16 code units.
- `tokens(...).complete` is false when a resource limit stopped complete highlighting. Check it when complete output matters.
- Keep `sanitize_control_characters` on (the default) for untrusted input in ANSI output.
- Catch `syntaxmate.SyntaxmateError` subclasses rather than parsing messages.

## References

- README: <https://github.com/phongndo/syntaxmate/blob/main/bindings/python/README.md>
- Rendering options: <https://github.com/phongndo/syntaxmate/blob/main/docs/rendering.md>
