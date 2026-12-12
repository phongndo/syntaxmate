# syntaxmate for JavaScript

TextMate syntax highlighting to HTML, ANSI, or flat token arrays, compiled from
the Rust [Syntaxmate](https://github.com/phongndo/syntaxmate/blob/main/README.md) engine to WebAssembly. It runs in Node
and in browsers as an ES module.

Grammars are not compiled into the `.wasm`. The package ships the full catalog
as a separate `grammars.bundle` file, which you load at runtime. That keeps the
WebAssembly module small and lets you ship a smaller subset bundle instead.

## Install

```sh
npm install syntaxmate
```

## Node

Node 24 or later. Importing the package instantiates WebAssembly synchronously.

```js
import { createHighlighter } from 'syntaxmate'

const highlighter = await createHighlighter() // reads the bundled grammars.bundle
const html = highlighter.html('fn main() {}', { lang: 'rust', theme: 'github-dark' })
```

For fully synchronous setup, use `Highlighter.fromBundle(loadBundleSync())`.
Pass a path to `loadBundle`, `loadBundleSync`, or `createHighlighter({ bundle })`
to load a different bundle.

## Browsers and bundlers

The browser entry point must be initialized once. `createHighlighter()` fetches
the `.wasm` and `grammars.bundle` that sit beside the module, using
`new URL(..., import.meta.url)`, which Vite, webpack 5, and plain ES modules
understand.

```js
import { createHighlighter } from 'syntaxmate'

const highlighter = await createHighlighter()
```

To serve the files elsewhere, pass their locations or bytes:

```js
import { createHighlighter } from 'syntaxmate'

const highlighter = await createHighlighter({
  wasm: '/assets/syntaxmate.wasm',
  bundle: '/assets/grammars.bundle',
})
```

The files are exported as `syntaxmate/syntaxmate.wasm` and
`syntaxmate/grammars.bundle`. Lower-level `init(wasm)` and `loadBundle(url)`
are also exported. The full bundle is about 2.5 MB; ship a subset when you
need only a few languages.

### Bundling for Node

Unbundled, the Node entry loads `dist/syntaxmate_bg.wasm` and
`grammars.bundle` from the installed package. Rollup and esbuild do not copy
those files when they inline the module, so a bundled program must ship them
and say where they are. Import still succeeds without them; the first API call
throws until WebAssembly is initialized.

```js
import { createHighlighter } from 'syntaxmate'

const assets = new URL('./assets/', import.meta.url)
const highlighter = await createHighlighter({
  wasm: new URL('syntaxmate.wasm', assets),
  bundle: new URL('grammars.bundle', assets),
})
```

Copy `syntaxmate/syntaxmate.wasm` and `syntaxmate/grammars.bundle` into that
directory as part of the build. `init(wasm)` and `initSync(wasm)` accept a
path, URL, bytes, or `WebAssembly.Module`, and `loadBundle(path)` or
`Highlighter.fromBundle(bytes)` load the grammars separately.

Decoding the bundle dominates startup. On one Ryzen 9 9950X with Node 24
(2026-09-28), import plus the first `html()` call took about 45 ms with the full
bundle, of which about 29 ms was `fromBundle`, and about 22 ms with a 65 KB
bundle of `rust,typescript,javascript,json`.

## API

The TypeScript declarations in [lib/core.d.ts](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/lib/core.d.ts) are the reference.

- `Highlighter.fromBundle(bytes)`: decodes a grammar bundle.
  - `html(code, { lang, theme, includeWrapper, class, includeScopes, classPrefix, withStatus })`
  - `ansi(code, { lang, theme, colors, sanitizeControlCharacters, includeDefaultBackground, withStatus })`
  - `tokens(code, { lang, theme, includeScopes })` returns a `TokenBuffer`.
  - `session({ lang, theme, includeScopes })` returns a `Session`.
  - `languages()`, `themes()`, `canonicalLanguage(idOrAlias)`, and
    `detect({ path, source })`.
- `Theme.bundled(name)` and `Theme.fromJson(json)`, with `name`,
  `defaultStyle`, and `stylesheet(classPrefix)`. `json` is a string, a parsed
  object, or UTF-8 bytes (`Uint8Array`, `Buffer`, `ArrayBuffer`, or another
  `ArrayBufferView`); invalid UTF-8 throws a `SyntaxmateError` of kind
  `InvalidInput`. `theme` options accept a `Theme` or a bundled theme name;
  names are resolved once per highlighter.
- `Session.line(text)` highlights the next line, passed without its `\n`, and
  returns a one-line `TokenBuffer` with line-relative offsets. `reset()` returns
  to the start-of-document state.
- `version()` returns the engine version.

### Tokens

`tokens()` returns flat `Uint32Array`s rather than one object per token.
Offsets and lengths are UTF-16 code units, so they index JavaScript strings
directly, including strings with lone surrogates: those reach the engine, and
HTML or ANSI output, as U+FFFD, which is also one code unit. Lines split on
`\n` only. The arrays are views of one JavaScript-owned buffer copied out of
WebAssembly, so they stay valid after later calls.

```js
const t = highlighter.tokens(code, { lang: 'ts', theme: 'github-light' })
for (let line = 0; line < t.lineCount; line++) {
  for (let i = t.lineTokenRanges[line]; i < t.lineTokenRanges[line + 1]; i++) {
    const text = code.slice(t.tokenStarts[i], t.tokenStarts[i] + t.tokenLengths[i])
    const { foreground, modifiers } = t.styles[t.tokenStyles[i]]
  }
}
```

Styles are deduplicated in `styles`. Colors are `0xRRGGBB` integers, or `null`
when unset; `modifiers` is a bitset of `BOLD`, `ITALIC`, `UNDERLINE`, and
`STRIKETHROUGH`. Text not covered by a token uses `defaultStyle`. With
`includeScopes`, `tokenScopes[i]` indexes `scopeStacks`, which lists scopes
outermost first. Iterating a `TokenBuffer` yields token objects for convenience;
that allocates per token.

### Incomplete output

A resource limit can degrade output: a line of 8 KiB or more, for example, is
left unhighlighted, though its text is still there in the default style.
`tokens()` reports this in `TokenBuffer.complete`. `html()` and `ansi()` return
a plain string by default; pass `withStatus: true` to get a `Rendered`
`{ text, complete }` instead:

```js
const { text, complete } = highlighter.html(code, { lang: 'rust', theme: 'github-dark', withStatus: true })
if (!complete) console.warn('some lines were too long to highlight')
```

Python's `html()` and `ansi()` return a `str` subclass with the same
`complete` attribute, and C reports it through a `complete` out-parameter.

### Class-mode HTML

With `classPrefix`, HTML carries theme-independent scope classes instead of
inline styles. Switch themes by swapping CSS, without highlighting again:

```js
const html = highlighter.html(code, { lang: 'rust', theme: 'github-dark', classPrefix: 'sm' })
const css = Theme.bundled('github-light').stylesheet('sm')
```

### Errors

Engine failures throw `SyntaxmateError`, an `Error` with a stable `kind`
(`UnknownLanguage`, `UnknownTheme`, `InvalidGrammar`, `InvalidTheme`,
`InvalidBundle`, `InvalidInput`, `Render`, or `Internal`) and the matching
numeric `code` shared with the other bindings. Missing required options,
non-string text arguments, and non-boolean values for boolean options (such as
`includeWrapper: 'yes'`) throw `TypeError`; `null` or `undefined` selects an
option's default.

A Rust panic aborts the WebAssembly instance and surfaces as a
`WebAssembly.RuntimeError`; discard the module after one.

### Memory

`Highlighter`, `Theme`, and `Session` own WebAssembly memory. It is reclaimed
at garbage collection, but you can release it deterministically with `free()`
or a `using` declaration. `free()` is idempotent, and later use throws.
`TokenBuffer`s are plain JavaScript and need no freeing. Their arrays remain
valid after later calls, WebAssembly memory growth, and handle disposal.
Freeing handles makes their allocations reusable; WebAssembly's linear-memory
capacity does not shrink, so its byte length is not a measure of live allocations.

```js
{
  using session = highlighter.session({ lang: 'python', theme: 'github-dark' })
  for (const line of lines) render(session.line(line))
}
```

## Subset bundles

Build a smaller bundle with the `syntaxmate-bundle` tool described in
[asset docs](https://github.com/phongndo/syntaxmate/blob/main/docs/assets.md#custom-and-subset-bundles), using the same
Syntaxmate version, then pass its bytes, path, or URL as `bundle`.

## Build

The package builds with `wasm-bindgen-cli`, not `wasm-pack`, so the output
layout is explicit. It needs:

- Rust with the `wasm32-unknown-unknown` target
  (`rustup target add wasm32-unknown-unknown`);
- `wasm-bindgen-cli` at exactly the `wasm-bindgen` version pinned in
  [Cargo.toml](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/Cargo.toml)
  (`cargo install wasm-bindgen-cli --version <version> --locked`);
- Node 24 or later;
- optionally binaryen's `wasm-opt`.

```sh
cd bindings/wasm
npm run build
npm test
```

On the repository's Nix setup, the `wasm` shell provides all of these:
`nix develop .#wasm -c sh -c 'cd bindings/wasm && npm run build && npm test'`.

`npm run build` runs [scripts/build.mjs](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/scripts/build.mjs). It compiles with
the `wasm-release` profile, generates `dist/` with `wasm-bindgen --target web`,
optimizes with `wasm-opt -O3` when available (measured about 1% faster and
18% smaller than unoptimized; `-O4` and SIMD gave no clear gain), and copies `grammars.bundle` and
license files into the package. `npm pack` then produces the tarball.

`npm test` runs the API tests and the shared
[conformance cases](https://github.com/phongndo/syntaxmate/blob/main/bindings/conformance/README.md) with `node --test`.
`npm run typecheck` checks the declarations under `tsc --strict` with a
temporary TypeScript download.

## Benchmark

[bench/bench.mjs](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/bench/bench.mjs) compares HTML output against the pinned Shiki
in [benchmarks/competitors](https://github.com/phongndo/syntaxmate/blob/main/benchmarks/competitors/README.md), on the
same stress fixtures and theme:

```sh
npm ci --prefix ../../benchmarks/competitors --ignore-scripts
npm run bench -- --samples 7 --out ../target/wasm-bench.json
```

Each sample runs in a fresh process. `cold` covers import, setup, and the first
call. `steady` rotates through 16 copies of each fixture that differ only in
trailing spaces. These stress documents displace cached lines between copies,
but repeated lines within a document can still hit the cache; sufficiently
short custom inputs can replay entirely. `replay` repeats one document, which
that cache serves; Shiki has no equivalent. Results apply only to the machine
and revisions measured.

For a Syntaxmate-only comparison that separates token conversion, rendering,
sessions, startup, and replay, use [bench/profile-node.mjs](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/bench/profile-node.mjs):

```sh
node bench/profile-node.mjs --packages /path/to/baseline,/path/to/candidate \
  --file ../../tests/fixtures/textmate/rust/stress.rs --language rust --samples 7
```

Each package must contain its built `dist/`, `lib/`, and `grammars.bundle`.
The report includes individual samples and validates complete token output and
matching digests before comparing packages. Matching workloads append a unique
space/tab suffix to each line on every call, preventing line-result replay;
source generation and output checking are outside measured intervals. This
measures the public package, including conversion, rather than regex matching
alone. WASM memory sizes describe capacity, not live or cumulative allocation.

The `tokensConversion` and `scopesConversion` phases time the `TokenBuffer`
constructor alone. Each sample records `rawTokenFormat` and `conversionMeaning`:
current `packed` packages copy data from WASM before this interval, while older
`legacy-handle` packages copy it inside the constructor. These phases therefore
measure different work across formats; compare the public token phases for the
complete API cost.

`processColdMs` spans process launch through the first token result;
`processBeforeImportMs` includes runtime, driver, and input-file setup before
package import. `processTotalMs` covers the entire profiling child, including
all warm measurements and validation, and is not a startup measurement.

For real-browser measurements, serve the repository over HTTP and open
[bench/profile.html](https://github.com/phongndo/syntaxmate/blob/main/bindings/wasm/bench/profile.html). It uses the same phase profiler in
fresh workers, sequentially alternating package order. Browser import, streamed
WASM initialization, and bundle fetching are measured separately; HTTP and
compiled-code caches can persist across workers. The normal `npm test` browser
entry test runs under Node and does not substitute for this browser check.
`workerColdMs` includes worker creation through first tokens, while
`browserColdMs` begins at the worker's package import. Neither includes launching
the browser application itself. Fresh workers do not clear browser WebAssembly
code caches. For startup comparisons, control cache state with a fresh browser
process and profile per package/sample; worker-only startup results can reflect
different cache histories.

## License

MIT. The grammars and themes in `grammars.bundle` come from upstream projects
under their own licenses; the built package carries their source pins, license
records, and notices in `third-party/`, copied from the repository's
[third-party asset records](https://github.com/phongndo/syntaxmate/blob/main/THIRD_PARTY_LICENSES.md).
