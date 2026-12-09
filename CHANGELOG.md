# Changelog

## Unreleased

Theme loading and resolution now follow vscode-textmate 9.3.2 (`theme.ts`).
Of the 65 themes Shiki bundles, 56 loaded before, and 279 of 23,683 sampled
scope stacks resolved differently from vscode-textmate. Now all 65 load, and
10 of 29,556 stacks differ, all in the two themes without `editor.foreground`
(aurora-x and synthwave-84): vscode-textmate falls back to black there, while
syntaxmate leaves the foreground unset as before. The bundled GitHub themes
resolve as before.

- Style each scope from its single most specific matching rule, as
  vscode-textmate's theme trie does. Properties that rule leaves unset come
  from the enclosing scope, not from less specific rules for the same scope.
  For example, given `markup.heading entity` (red) and `entity.name` (bold),
  `entity.name.x` inside a heading is now bold in the default color. It was
  previously red and bold.
- Follow vscode-textmate's selector edge cases:
  - Equally specific rules prefer the lower-sorting parent scopes.
  - `>` counts toward the parent count.
  - Selectors split on single spaces only.
  - A `scope` array entry containing a comma is one selector.
  - `""` and `","` set the theme defaults.
  - `"scope": []` adds no rule.
- Behavior change: `Theme::from_json` loads themes leniently, as
  vscode-textmate does. It now fails only for malformed JSON or a top level
  that is not an object.
  - Rules without settings are skipped.
  - Invalid colors (`"inherit"`, `"red"`) are ignored, including an invalid
    or translucent `editor.background` and an invalid `editor.foreground`.
  - Unknown `fontStyle` words are ignored. Words are case-sensitive, so
    `"Bold"` clears inherited styles as `"normal"` does.
  - Unusual selectors (a leading `.`, `@`, `|`) are kept.
  - Duplicate keys keep the last value.
  - A tmTheme-style top-level `settings` array is read when `tokenColors` is
    absent.
- Add `Theme::validate_json`, an opt-in strict check that reports the first
  thing `from_json` skipped or ignored, as `validate_regexes()` does for
  grammars.
- Reject colors with signed hex pairs such as `#+f+f+f`, which were read as
  `#0f0f0f`.
- Rank `html_stylesheet` rules as vscode-textmate does, and declare `inherit`
  for a property the winning rule leaves unset. Class-mode output now matches
  inline output except for skipped selectors.
- Resolving an uncached scope stack is about twice as fast on large themes
  (everforest-dark: 424 ns to 189 ns over 61,762 fixture stacks). Loading
  builds the selector trie up front, so it takes about 1.2–1.6× as long
  (everforest-dark: 0.20 ms to 0.31 ms).

## 0.3.1 - 2026-12-09

Security release: see advisory GHSA-wvgj-p5hr-6ccr. Untrusted input could make
highlighting use excessive memory or CPU time, overflow the stack and abort the
process, or report partial output as complete. Upgrade if you highlight
untrusted source, or load untrusted grammars, bundles, or themes. The public API
is unchanged, and highlighting output is unchanged for every golden case and
every file of the generated benchmark corpora. Other output changes only where
a line now stops at a budget and reports `Degraded`, and on some long lines
that now match vscode-textmate.

Untrusted source with bundled grammars:

- Memory and time for deeply nested input are now linear in nesting depth, at
  under 1 KB per open level, for whole documents, `Tokenizer::tokenize_line`,
  and `HighlightSession` alike. 40 KB of `[` in JSON took 7.7 s and 4.5 GB
  line by line and 782 MB as a document; both now take about 40 ms and 35 MB.
  Matching injection selectors and resolving theme styles no longer rescan the
  whole scope stack for every token.
- A shared `Highlighter` no longer keeps every pooled tokenizer's interned data
  forever: a tokenizer whose interned data passes 16 MiB is dropped instead of
  pooled. Memory over 100,000 distinct documents stays flat instead of growing
  by hundreds of megabytes.
- One step budget now covers each multi-pattern regex search, so lines that
  previously ran for seconds without being charged stop at the per-line budget
  and report `Degraded`. Counting diagnostics no longer changes results. A
  line may spend the larger of 16 million regex steps and 2,048 per byte, but
  no more than a call of that line alone; a call may spend the larger of 32
  million and 512 per byte of input. A dense line of a bundled grammar that
  reaches the limit has spent 50 to 190 ms, and the costliest hostile shapes
  measured about 0.3 s. In a sweep of dense 1–8 KB lines through every bundled
  language, all but one of the lines 0.3.0 finished within 75 ms still
  complete, and 29 of the 35 lines that took 0.3.0 longer, up to 0.8 s, now
  stop at the budget. A document shares its call's budget, lines served from
  cache included: 48 of 10,032 synthetic documents of 40 dense lines now
  degrade partway, where 0.3.0 completed them in 5 to 90 ms, mostly from
  cache; with each line distinct, 0.3.0 took 0.1 to 1.8 s on them.
- Regex searches keep one candidate state per position where captures cannot
  change the result, instead of stopping at 2,048 states. A search that does
  cut a list of states returns a match only when no dropped state could rank
  above it, and otherwise reports the budget. Dense long lines that reached the
  cap, such as 8 KB of TypeScript, are highlighted completely, and some long
  lines now match vscode-textmate where 0.3.0 did not.
- Unknown language and theme names cost time linear in their length, and error
  messages show at most 64 characters of the name with control and
  bidirectional formatting characters escaped.
- `Catalog::detect_path` no longer takes quadratic time on file names with
  many dots.
- With control-character sanitization on (the default), ANSI output shows a
  bare `\r` at the very end of input as `␍` instead of writing it raw.
- A line interrupted with `Error::Interrupted` no longer makes the next line
  report `Degraded`.

Untrusted grammars:

- Repeated and cyclic `include`s are expanded once per candidate set, and sets
  are capped at 8,192 candidates. Two `$self` includes previously aborted on a
  5 GB allocation.
- Capture retokenization nests at most 32 levels and shares the line's step
  limits; injection selectors nest at most 64 levels; chained quantifiers and
  repeated `(?i)`-style option changes count toward the regex nesting limit; the
  recursive regex evaluator is bounded by stack use. Each of these previously
  overflowed the stack. A pattern past the nesting limit is treated like any
  other unsupported pattern: it never matches, does not mark lines `Degraded`,
  and `GrammarRegistry::validate_regexes` reports it. Highlighting untrusted
  grammars still needs a thread with at least 2 MiB of stack, the default for
  threads spawned by Rust's standard library.
- The multi-pattern scanner and the native regex engines (literals, word and
  symbol sets, delimited fields, Nix URIs) charge the step budget for all
  their work, as does the reading the VM's prefilters do between attempts, and
  the scanner stops when the budget runs out instead of finishing first and
  charging a fraction of its work. A grammar could make them search from every
  token start almost uncharged: ten crafted patterns took 9 s on one 8 KB
  line, 300 took over a second, and 1,000 literals took 1.5 s, all reporting
  `Complete`. They now stop within about 0.3 s and report `Degraded`. The Nix
  URI search no longer rescans a run of letters from each of its starts.
- Begin/while conditions are checked in one pass that counts toward the line's
  steps and regex budget and polls the interrupt.
- A begin rule's default `captures` are compiled once and shared, instead of
  cloned per use (exponential in nesting).
- Copying capture vectors counts toward the regex step budget, and a list of
  capture-carrying states holds at most 3 MiB of captures. A pattern with
  20,000 capture groups could take minutes and nearly 1 GB per line; it now
  stops within about 0.2 s, and one regex search holds at most about 150 MB
  of capture state.

Untrusted bundles (`Catalog::from_bytes`, `Catalog::from_static`):

- Record counts, payload ranges, uncompressed lengths, metadata strings, and
  decoded grammar data are checked against the documented limits before
  allocation. Bundles that previously peaked at 1–4 GB are rejected in
  milliseconds. Bundles built by `syntaxmate-bundle` load as before.

Honest status:

- Lines cut short by the per-call budget are no longer cached and replayed, so
  tokenizing the same input twice gives the same result.
- Viewports stop recording checkpoints once the call budget is spent, so a
  viewport that reports `Complete` has the same tokens as those lines of a full
  pass.
  As in a full pass, a status covers only its own lines: a line over
  `max_line_bytes` earlier in the file still shapes the state of later lines
  that report `Complete`.
- New `Degraded` cases (previously `Complete` with silently missing rules, or a
  crash): include chains of 128 or more links, more than 8,192 candidates in
  one state, captures nested past 32 levels, a regex search that exhausts its
  state cap, and while conditions or regex searches that exhaust the line's
  budget.
- `diagnostics::match_regex` can report up to 8 times the requested step
  budget, because copying capture vectors now counts toward it.
- The `fallback_steps_total` and `fallback_steps_max` diagnostics count every
  step charged to the budgets, including multi-pattern searches, scanning, and
  the bytes native engines and prefilters read, so they read higher than in
  0.3.0.

Dependencies: serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650,
RUSTSEC-2026-0659) and serde 1.0.230 in the lockfiles used to build the Python
and JavaScript packages.

## 0.3.0 - 2026-11-01

Breaking: `Error::UnknownLanguage` and `Error::UnknownTheme` now carry an
`UnknownName` instead of a `String`. It dereferences to the requested name and
compares equal to `&str` and `String`, so most matches compile unchanged; use
`UnknownName::name()` where a `&str` binding is required and `.into()` to
construct one from a string.

Scope-output fixes found by comparing 850 real-world files across 187
languages, and the 264-language catalog-repeated corpus, against the pinned
vscode-textmate oracle. Mismatched lines dropped from 87 to 0 and from 7,389
to 0 respectively.

- Read reversed regex intervals (`{n,m}` with n > m) as Oniguruma does: a
  possessive `{m,n}`. They previously never matched, which lost C++ `///` doc
  comments and left YAML front matter unclosed in Handlebars and MDC. Correct
  front matter makes those two catalog fixtures about 3× and 1.6× slower,
  because the rest of each file is now tokenized as HTML or Markdown instead of
  being swallowed by YAML.
- Keep case-insensitive `(?i:...)` keyword inventories case-insensitive on the
  separator-bounded symbol-set fast path (Batch commands such as `SHIFT`).
- Keep group captures inside word-bounded keyword alternatives (Fortran
  `format`) and respect nested case scopes in word sets.
- Stop lookbehind possessive repeats such as `(?<=^-{3,}\s*+)` from consuming
  past the lookbehind position.
- Allow `\G` in begin/while conditions only at vscode-textmate's anchor
  position, closing Berry f-string continuations. While conditions now search
  from the line position instead of requiring a match there, as in MDX block
  quotes.
- Start capture retokenization without a `\G` anchor, so Swift operators such
  as `=` get vscode-textmate's `keyword.operator.custom.infix` scope.
- Treat an empty `match` or `while` string as absent, as vscode-textmate does,
  fixing Haxe single-quoted strings (and HXML macros).
- Keep a zero-width rule re-entered after an earlier pop at the same position,
  matching vscode-textmate's loop guard (Stylus declarations after `;`).
- Give `\G` no anchor after an end match pops a frame entered on an earlier
  line: vscode-textmate resets anchors at each line. A YAML block scalar
  (`end: ^(?=\S)|(?!\G)`) stayed open past its content, so the next key read
  as `string.unquoted.block.yaml`.
- Add `Tokenizer::tokenize_line_with_interrupt` and `Error::Interrupted`, so a
  caller with a deadline can abandon a pathological line. The per-line step
  budgets bound work but not time: a 20,000-byte line of nested brackets took
  1-8 s.
- Suggest the closest language or theme in unknown-name errors
  (``unknown TextMate language `rsut`; did you mean `rust`?``), using the
  aliases of the catalog that was searched; unknown-theme errors also list the
  bundled themes. `UnknownName::suggestion()` exposes the match.
- Add `require_complete()` to `RenderedOutput`, `HighlightedDocument`,
  `HighlightedLine`, `TokenizedDocument`, and `TokenizedLine`. It returns the
  value, or the new `Error::Incomplete` when a resource limit degraded output,
  so `highlighter.highlight_html(..)?.require_complete()?` replaces a manual
  status check.
- Mark `RenderedOutput`, `HighlightedDocument`, and `TokenizedDocument`
  `#[must_use]`.
- Add `syntaxmate::themes` constants (`GITHUB_DARK`, …, `ALL`) for
  compile-time checked theme names, and
  `Highlighter::highlight_html_themes` for one-call light/dark HTML with
  bundled themes.
- Move profiling and diagnostic programs from `examples/` to
  `tools/profiling/`; `examples/` now holds only user-facing examples. Their
  `cargo run --example` names are unchanged. The README gains a "Choosing an
  API" guide.
- Add `render_html_themes`, which renders several themes in one pass. The
  first theme uses ordinary inline styles; each other theme adds inherited
  `--sm-{name}` custom properties, so CSS alone (for example
  `prefers-color-scheme`) switches themes without re-rendering, and every
  theme resolves exactly. For GitHub light and dark on the Rust, TSX,
  Markdown, and C++ stress fixtures, the output is 29–32% smaller than two
  single-theme renders and 2.7–4.5× smaller than class-mode HTML plus two
  stylesheets. Invalid theme names or `class_prefix` return the new
  `RenderErrorKind::InvalidOptions`.
- Treat `\r\n` as a line terminator in document APIs. CRLF sources now
  tokenize exactly like LF sources: line text and token ranges exclude the
  `\r`, and patterns such as `$` no longer see it. HTML and ANSI renderers
  write each line's original terminator, so rendered text still matches the
  source. Incremental calls and the bindings' sessions also treat one trailing
  `\r` as part of the terminator; a `\r` elsewhere remains line content. The
  oracle now splits lines the same way, and the edge-input goldens were
  regenerated.
- Parse an unterminated final line with TextMate's synthetic newline, as
  vscode-textmate and `Tokenizer::tokenize_line` already do. Documents without
  a trailing newline previously could highlight their last line differently
  (for example in Desktop Entry and Fortran fixtures); `tokenize` and
  `tokenize_line` now agree, and the fuzz target checks that parity on every
  line.
- Add an invariant suite (`tests/invariants.rs`) that runs every bundled
  fixture through nine properties: tokens tile each line, renderers preserve
  the source text, the single-call and document HTML paths agree, sessions
  and checkpointed viewports match whole documents, CRLF matches LF, a final
  newline is optional, cached theme styles match full resolution, and
  earlier inputs cannot change later output.
- Resolve theme styles for deeply nested scopes in linear rather than
  quadratic time. A style-cache miss now resumes from the nearest resolved
  ancestor stack, or from the previous miss's per-level states when they
  share a prefix, instead of rescanning every level. Styling 2,000 unclosed
  JSX lines dropped from 3.2 s to 17 ms, and a 4,000-deep bracket line in
  Smalltalk from 829 to 4 ms. Across every bundled language on four
  adversarial inputs, total highlighting time dropped from 35.9 to 4.1 s
  (worst case 3.8 → 0.5 s). Steady-state HTML on the nine benchmark corpora
  is 7% faster with byte-identical output, and a new invariant checks
  cached resolution against full resolution for every fixture token.
- Reduce process-cold startup. Embedded grammar blobs are borrowed instead of
  copied (about 2.4 MB at catalog initialization), the static string table is
  validated once, path-detection indexes are built on first use, and bundled
  themes parse without an intermediate JSON value map. Bundled catalog
  initialization dropped from about 500 to 190 µs. Together with faster
  theme resolution, the geometric-mean process-cold HTML latency across the
  nine end-to-end corpora dropped from 4.32 to 3.86 ms (−11%) and steady-state
  latency from 0.871 to 0.797 ms (−8.5%), with byte-identical output (41
  interleaved samples per binary on a Ryzen 9 9950X).

## 0.2.1 - 2026-09-30

- Escape captured dynamic end/while delimiters like TextMate, including spaces,
  `#`, and hyphens. This fixes extended-mode delimiters being interpreted as
  regex syntax and captured hyphens becoming character-class ranges.
- Preserve vertical tabs and non-ASCII whitespace as literals in extended-mode
  regexes, matching Oniguruma's separator rules.
- Report degraded highlighting when a captured dynamic delimiter exceeds the
  existing substitution limit, including cached and incremental results.
- Release the source style table after C token-buffer conversion, reducing
  memory retained by C and C++ results.
- Add oracle-backed Unicode, mixed-line-ending, and truncated-input recovery
  checks for every B/C promotion-group language, covering bundled, cached, and
  uncached incremental tokenization.
- Match TextMate's literal injection-selector semantics for asterisks, fixing
  missing invalid-angle-bracket scopes in Angular HTML attributes.
- Include dependencies reached through rule-local repositories in generated
  bundles, restoring embedded Python highlighting in Wikitext syntaxhighlight
  blocks and retaining those dependencies in subset bundles. Loading the
  previously omitted grammars increases bundled Wikitext construction plus
  tokenization from 2.62 to 4.82 ms on the catalog fixture (median of five
  alternating runs, 30 iterations each).
- Reject incomplete tokenization in the cold-throughput benchmark.
- Reduce cached-line overhead by avoiding unused source-text/state clones and
  regex scratch initialization on cache hits. Across the 160 B/C languages,
  five alternating process-cold sweeps of 30 iterations using source-asset
  closures measured 36.27 → 36.85 MB/s aggregate (+1.6%), with unchanged
  benchmark scope digests.
- Reduce uncached regex work by reusing captures already computed during
  candidate selection, skipping duplicate candidate guards, and compiling
  optional groups as ordered choices instead of counted loops. Preserve
  capture rollback, lazy and possessive matching, and Unicode scope ranges.
  Seven alternating steady-state samples on a Ryzen 9 9950X measured 1.5–2.9%
  higher HTML throughput on the Markdown, TypeScript, C++, Rust, and C stress
  fixtures, with line caching disabled and unchanged scope/HTML digests.

## 0.2.0 - 2026-09-27

- Replace string-only grammar, theme, bundle, render, and diagnostic errors with
  structured payloads and matchable kinds. Preserve JSON and writer source
  chains, and retain `Clone`, `PartialEq`, and `Eq`. Add opt-in
  `GrammarRegistry::validate_regexes()` for pattern/position diagnostics without
  changing permissive loading or tokenization.
- Add validated custom/subset catalogs, borrowed language metadata, and bounded
  filename/first-line detection. `syntaxmate-bundle --languages` emits selected
  public languages, their dependency closures, and included licenses.
- Make `Highlighter` cheaply cloneable and `Send + Sync`, with `&self` operations,
  shared prepared languages, and configurable bounded idle-tokenizer retention.
  Sessions reuse preparation; custom catalogs work without default features.
- Expose incremental scope-stack IDs, comparable across calls and resets on the
  same tokenizer/session (separate from document-local IDs).

- Prepare the breaking 0.2 API: unify document and incremental token/line types,
  expose allocation-free `Scopes` views, and consolidate theme construction and
  resolution on `Theme`. Document output now reports completion per line.
- Hide scope storage and cache instrumentation, remove redundant aliases and
  catalog free functions, and require rustdoc for every public item.

- Implement `PartialEq`, `Eq`, and `Hash` for `TokenizerState`, allowing editors
  to stop incremental re-highlighting when continuation states converge. Keep
  embedded base-grammar context distinct when reusing static frame identities.
- Borrow uncompressed bundle string and scope tables to reduce cold-start latency
  and retained heap, trading a larger bundle for no metadata decompression.
  The bundle decoder (including `miniz_oxide`) is available without bundled assets.
- Reduce HTML output by inheriting default colors from the wrapper and merging
  equal adjacent runs. Keep full colors when rendering without a wrapper.
  ANSI output now omits the theme default background unless
  `AnsiOptions::include_default_background` is set.
- Add theme-independent scope classes through `HtmlOptions::class_prefix` and
  `html_stylesheet`: render HTML once and switch themes by replacing CSS.
  Nested scopes preserve parent selectors; unsupported selectors are skipped.
  Add `render_html_to` and `render_ansi_to` for `fmt::Write` sinks. Option struct
  literals should use `..Default::default()` or supply the new fields.
- Restore allocation guardrails for prepared tokenizers and bundled construction
  by dropping construction-only rule templates and borrowing embedded repository
  skeleton bytes.
- Reduce first-use tokenization costs for complex and embedded grammars through
  lower-allocation regex parsing, deferred matcher construction, and reuse within
  each tokenizer. Refresh the [catalog reference measurements](benchmarks/textmate/catalog-performance.json).
- Honor `TokenizerOptions::line_cache_entries = 0` by disabling line-result
  caching completely.
- Keep the verified MSRV at Rust 1.88 while using a newer development toolchain.
- Slim the published crate by omitting raw grammar sources and checkout-only
  development targets; retain bundled assets and all license notices.
- Document only user-facing features on docs.rs, with feature availability labels.
- Refresh bundled grammars from `@shikijs/langs` 3.23.0 to 4.4.3. Highlighting
  changes for 52 upstream-updated grammars, including a rewritten C++ grammar
  whose declarations, calls, and attributes scope differently, and `coq` now
  uses the upstream `source.rocq` root scope. Seven new Shiki grammars (`ahk`,
  `ahk2`, `chapel`, `nsis`, `org`, `rbs`, `smithy`) are vendored as private
  assets pending promotion; the public catalog is unchanged at 264 languages.
- Update the reference oracle to `vscode-textmate` 9.3.2, matching current
  VS Code; `vscode-oniguruma` stays at 1.7.0 because VS Code still ships it.
- Support Oniguruma `\p{XIDS}`/`\p{XIDC}` (XID_Start/XID_Continue, with loose
  property-name matching), used by the updated Typst grammar.
- Fix fallback regex search skipping matches of nullable patterns whose empty
  branch is guarded by a lookbehind, such as `x|(?<=T)`. Patterns whose every
  branch starts with `^`, `\A`, or `\G` (for example `(^|\G)`) are now tried
  only at those anchors, and each search reuses one matcher scratch.
- Match vscode-textmate for captures outside a match: skip empty captures, stop
  at the first capture that starts after the match, and resume scanning at the
  match end instead of after lookahead captures. Captures past the match end
  now nest like captures inside it, including after an empty match such as
  `(?=((a)b))`.
- Pop the enclosing rule after a match rule that does not advance, as
  vscode-textmate does. The bundled GraphQL grammar no longer stays inside a
  type block for the rest of the document.
- Stop re-entering a begin rule that matched without advancing at the same
  position, and drop or format deeply nested tokenizer states without
  recursion. A self-including zero-width `begin` no longer overflows the
  stack.
- Fold case for bracketed classes as Oniguruma does: under `(?i)` a character
  matches when one of its case variants is in the class, with intersections,
  nested classes, and properties evaluated first. `(?i)[^a-{]` now matches
  `` ` ``, `(?i)[A-Z&&a-z]` no longer matches `a`, and `(?i)[\p{Lu}]` matches
  `a`, while `(?i)\p{Lu}` outside brackets still does not.
- Fix several Oniguruma incompatibilities in the fallback matcher:
  - `\k<name>` and `(?(<name>)…)` consider every group sharing the name;
  - `a{1,2}+` repeats the interval instead of being possessive;
  - recursive subroutine calls keep their caller's loop counts;
  - subroutine capture replay no longer panics after backtracking into a
    returned call, and recursion that never consumes input, such as
    `(\g<1>)?`, fails instead of overflowing the stack;
  - Unicode case-insensitive keyword sets containing characters such as `θ`,
    `ϑ`, and `ϴ` no longer miss matches.

### Migrating from 0.1

This is a clean break for 0.2; removed names have no deprecated aliases.
Both document and incremental lines expose `tokens()`, and each token exposes
`range()` and `scopes()`. Styled tokens also expose `style()`. Scope iteration
borrows the token and allocates nothing; cloned tokens keep their scopes alive.
Line `status()` describes that line, while document `status()` covers the whole
operation (including any checkpoint replay).

| Old API | 0.2 replacement |
| --- | --- |
| `Error::Grammar(String)` | `GrammarError`: `scope_name()` and `kind()`; include targets, regex positions, registry limit values, and foreign IDs are matchable |
| `Error::Theme(String)` | `ThemeError::kind()` distinguishes JSON, color values, and rule failures |
| `Error::Render(String)` | `RenderError::kind()` distinguishes `SourceMismatch` and `Writer`; writer failures chain to `fmt::Error` |
| `Error::Bundle(String)`, bundled decode errors under `Grammar` | `BundleError::kind()` and `language()` |
| `Error::Diagnostic(String)` | `DiagnosticError` exposes kind, pattern, invalid byte offset, and executed steps |
| Parsing error display text for JSON locations | `JsonError::line()` / `column()`; follow `std::error::Error::source()` to the original `serde_json::Error` |
| `DocumentLine` | `TokenizedLine` |
| `TokenSpan`, `ScopedToken` | `Token` |
| `HighlightedSpan`, `IncrementalHighlightedSpan` | `HighlightedToken` |
| `IncrementalHighlightedLine` | `HighlightedLine` |
| `ResolvedSyntaxStyle` | `Style` |
| `SyntaxModifiers` | `FontModifiers` |
| `ScopeStackRef` | `ScopeStackId` |
| `ScopeTable`, `HighlightScopeTable`, `ScopeAtomId` | Private storage; use `token.scopes()` |
| `line.spans()` | `line.tokens()` |
| `line.scope_names(token.scope_stack())`, `line.scope_table()` | `token.scopes()` |
| `token.scope_stack() -> ScopeStackRef` | `Option<ScopeStackId>`; always `Some`; compare within one document or across incremental calls on one tokenizer/session, never between those namespaces |
| `TextMateTheme` | `Theme`; `from_json`, `from_rules`, and `bundled` return crate `Result` / `Error` |
| `Theme::resolve(table, stack)` | `Theme::resolve(token.scopes())`; standalone names use `resolve_scope_names(&[&str])` |
| `TextMateTheme::resolve_style`, `resolve_with_match` | `Theme::resolve_style(scopes)`, `resolve_with_match(scopes)`, requiring `diagnostics` |
| `ResolvedThemeStyle`, `ThemeMatch`, `ThemeSelectorScore` | Same names, available only with `diagnostics` |
| `style_cache_stats`, `memory_bytes` | Private instrumentation; no public replacement |
| `DEFAULT_LINE_CACHE_ENTRIES`, `DEFAULT_MAX_LINE_BYTES` | `TokenizerOptions::default()`; defaults are documented there |
| `canonical_language(language)` | `Catalog::bundled().canonical_language(language)` |
| `detect_language_from_path(path)` | `Catalog::bundled().detect_path(path)` |
| `available_languages()` | `Catalog::bundled().languages()` |
| `Catalog` unit value, `Copy`, `Default` | `Catalog::bundled()` (requires `bundled-grammars`), `from_static`, or `from_bytes`; use cheap `clone()` |
| Catalog language queries returning `String` / `Vec<String>` | Borrowed `&str` / `Vec<&str>` tied to `&Catalog`; retain the handle or call `to_owned()` |
| `Catalog::bundle_version() -> &'static str` | `&str` tied to the catalog |
| `Highlighter` methods taking `&mut self` | `&self`; clone or share one highlighter across threads |
| Unbounded highlighter language cache / default tokenizer limits | `HighlighterOptions` controls preparation and idle-tokenizer retention; see rustdoc for defaults |

`Theme` also exposes `default_style()` and `color(name)`. Theme selector
inspection is diagnostic output and remains outside the stable API contract.

## 0.1.3 - 2026-09-19

- Reduce temporary bytecode-compilation allocations by borrowing subroutine AST
  definitions and exact literal inventories, without retaining AST references.
- Preserve degraded status on line-cache replay and report regex-budget
  exhaustion inside capture retokenization and `while` conditions.
- Fix case-insensitive lookbehind across different UTF-8 character widths in
  both bytecode and recursive matchers.
- Preserve literal scope punctuation and space-separated empty scope atoms;
  strip leading dots only from interpolated capture text, matching TextMate.
- Add generated custom-grammar oracle regressions and a `profile-alloc
  --no-line-cache` mode that separates warm execution from cached-token replay.
- Public APIs and the Rust 1.88 MSRV are unchanged. Output changes correct
  previously non-oracle scope/capture behavior; cached budget failures now
  consistently report `Degraded` instead of incorrectly reporting `Complete`.
- Cold-start gains are strongest for C++; this is not a general steady-state
  speedup. Correct Unicode lookbehind costs approximately 6% on the measured
  SDBL workload. See the [measurements and known limitations](https://github.com/phongndo/syntaxmate/blob/v0.1.3/docs/correctness-performance-pass.md).

## 0.1.2 - 2026-08-23

- Add reproducible engine and end-to-end competitive benchmarks against current
  pinned vscode-textmate, Shiki, and Syntect releases.
- Reduce tokenizer capture and scope-output allocations with deferred group-zero
  synthesis, direct compact-capture output, bounded buffer reuse, and compact
  candidate indexes; speed up HTML and ANSI color serialization.

## 0.1.1 - 2026-08-04

- Fix participating capture ranges in the optimized Nix expression-end
  lookahead so they match `vscode-oniguruma`.
- Expand scanner-execution parity from four fixtures to a balanced sample over
  all 31 core regression assets.
- Speed up tokenizer construction with dense O(1) rule lookup, shared immutable
  repository walks, and copy-on-write grammar registry clones.
- Reduce cold and incremental allocation pressure by directly decoding grammar
  unions, sharing interned scopes and capture specs, and compacting regex tries.
- Store deterministic versioned compiled-grammar IR in the bundled asset,
  removing runtime JSON parsing and rule compilation for bundled languages.
- Add caller-owned `PreparedLanguage` snapshots for constructing independent
  tokenizers while reusing count- and byte-bounded immutable grammar and regex
  preparation.
- Add reusable incremental token/span buffers, callback sinks, and direct
  compact-token HTML/ANSI rendering paths while retaining the owned APIs.
- Cache incremental theme resolution by private tokenizer scope-stack identity
  with a fixed 8,192-slot per-session bound.
- Add resettable warm incremental profiling, peak live-byte and output-digest
  reporting, plus reviewed allocation and retention ceilings in CI.

## 0.1.0 - 2026-08-01

- Extract the Rust-native TextMate grammar, tokenizer, regex, catalog, and theme
  engines from Mark.
- Add batteries-included whole-document and incremental highlighting APIs.
- Bundle the validated 264-language catalog and four GitHub dark/light themes,
  including high-contrast variants; custom themes remain supported.
- Add escaped HTML and terminal-safe 24-bit ANSI renderers.
- Add feature-powerset, coverage, scheduled and differential fuzzing, static
  analysis, comparative benchmarks, secure OIDC release automation, dependency
  updates, and community templates.
