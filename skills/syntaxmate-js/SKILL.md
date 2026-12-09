---
name: syntaxmate-js
description: Use when highlighting code from JavaScript or TypeScript with the syntaxmate npm package (WebAssembly; Node or browsers; HTML, ANSI, token arrays, incremental sessions).
---

# Highlighting with syntaxmate for JavaScript

Install with `npm install syntaxmate`. Node 24+ or a browser with ES modules.

## Core calls

- `const highlighter = await createHighlighter()` loads the WebAssembly module and the grammar bundle. In browsers it fetches `syntaxmate.wasm` and `grammars.bundle` beside the module; pass `{ wasm, bundle }` to serve them elsewhere or to use a subset bundle.
- `highlighter.html(code, { lang, theme })` and `highlighter.ansi(code, { lang, theme })` return strings; `theme` is a bundled theme name or a `Theme`.
- `highlighter.tokens(code, { lang, theme, includeScopes })` returns a `TokenBuffer` of flat `Uint32Array`s.
- `highlighter.session({ lang, theme })` returns a `Session`; `session.line(text)` takes one line without `\n` and returns line-relative offsets; `reset()` starts over.

## Rules that prevent subtle bugs

- Offsets and lengths are UTF-16 code units, so they index JavaScript strings directly.
- `Highlighter`, `Theme`, and `Session` own WebAssembly memory. Free them with `using` (or `free()`) when you create many; garbage collection reclaims them eventually otherwise.
- Bundlers that inline the Node entry do not copy `syntaxmate_bg.wasm` or `grammars.bundle`; ship them and pass their paths.
- Errors are `SyntaxmateError` instances with `kind` and `code`; branch on those, not on messages.
- Token buffers report `complete`; check it when complete output matters.

## References

- README: <https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/README.md>
- Types: `bindings/wasm/lib/core.d.ts`
