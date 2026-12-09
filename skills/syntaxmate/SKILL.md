---
name: syntaxmate
description: Use when adding syntax highlighting to a Rust program with the syntaxmate crate (TextMate grammars, HTML/ANSI output, editor-style incremental highlighting, custom grammars or themes).
---

# Highlighting with the syntaxmate crate

Add `syntaxmate` to `Cargo.toml`. Default features embed every bundled grammar and the GitHub themes and enable HTML and ANSI output.

## Pick the entry point

- **A string to HTML, ANSI or styled tokens:** create one `Highlighter::bundled()?` and reuse it. It is cheap to clone and safe to share across threads, and it caches prepared languages. Call `highlight_html`, `highlight_ansi`, or `highlight`.
- **Language from a file name or shebang:** `Highlighter::highlight_path`, or `Catalog::detect`.
- **An editor buffer, line by line:** `Highlighter::session(language, theme)` returns a `HighlightSession`. Feed lines in order, without their `\n`.
- **Scopes without a theme, or your own grammars:** `GrammarRegistry` plus `Tokenizer`.
- **Your own theme:** `Theme::from_json`, then `highlight_with_theme` or `session_with_theme`.
- **Fewer languages in the binary:** `default-features = false` with a subset bundle and `Catalog::from_static`; see `docs/assets.md`.

## Rules that prevent subtle bugs

- Results carry a status. Limits on regex and per-line work make output `Degraded` instead of returning an error. When complete output matters, check `status()` or call `require_complete()`.
- Ranges are UTF-8 byte offsets relative to their line. One `\r` before `\n` belongs to the line terminator, so CRLF input tokenizes like LF.
- `TokenizerState` and `CheckpointTable` belong to the tokenizer that produced them; don't move them to another tokenizer.
- HTML output is escaped and ANSI output sanitizes control characters by default. Keep `AnsiOptions::sanitize_control_characters` on for untrusted input.
- Match on `Error` variants and their accessors; display text is for people.

## References

- API: <https://docs.rs/syntaxmate>
- Choosing an API: the table in `README.md`
- Rendering options: `docs/rendering.md`
- Line semantics, limits, and boundaries: `docs/compatibility.md`
- Runnable examples: `examples/`
