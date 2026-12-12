import assert from 'node:assert/strict'
import { test } from 'node:test'
import { initSync } from '../dist/syntaxmate.js'
import {
  BOLD,
  createHighlighter,
  Highlighter,
  loadBundle,
  SyntaxmateError,
  Theme,
  version,
} from '../lib/node.js'

const highlighter = await createHighlighter()

function throwsKind(fn, kind, code) {
  assert.throws(fn, (error) => {
    assert.ok(error instanceof SyntaxmateError)
    assert.ok(error instanceof Error)
    assert.equal(error.kind, kind)
    assert.equal(error.code, code)
    assert.ok(error.message.length > 0)
    return true
  })
}

test('catalog queries', () => {
  assert.match(version(), /^\d+\.\d+\.\d+/)
  assert.ok(highlighter.languages().includes('rust'))
  assert.ok(highlighter.themes().includes('github-dark'))
  assert.equal(highlighter.canonicalLanguage('py'), 'python')
  assert.equal(highlighter.canonicalLanguage('no-such-language'), null)
  assert.equal(highlighter.detect({ path: 'src/main.rs' }), 'rust')
  assert.equal(highlighter.detect({ source: '#!/usr/bin/env python3\n' }), 'python')
  assert.equal(highlighter.detect({ path: 'unknown.zzz' }), null)
})

test('errors carry stable kinds and codes', () => {
  throwsKind(() => highlighter.html('x', { lang: 'nope', theme: 'github-dark' }), 'UnknownLanguage', 1)
  throwsKind(() => highlighter.html('x', { lang: 'rust', theme: 'nope' }), 'UnknownTheme', 2)
  throwsKind(() => Theme.bundled('nope'), 'UnknownTheme', 2)
  throwsKind(() => Theme.fromJson('{'), 'InvalidTheme', 4)
  throwsKind(() => Highlighter.fromBundle(new Uint8Array([1, 2, 3])), 'InvalidBundle', 5)
  const session = highlighter.session({ lang: 'rust', theme: 'github-dark' })
  throwsKind(() => session.line('a\nb'), 'InvalidInput', 6)
  session.free()
  assert.throws(() => highlighter.html('x', { theme: 'github-dark' }), TypeError)
})

test('tokens index JavaScript strings in UTF-16 code units', () => {
  const source = 'let s = "😀"; // é\nfn main() {}'
  const tokens = highlighter.tokens(source, { lang: 'rust', theme: 'github-dark', includeScopes: true })
  assert.equal(tokens.lineCount, 2)
  assert.equal(tokens.lineStarts[1], source.indexOf('\n') + 1)
  const texts = [...tokens].map((t) => source.slice(t.start, t.start + t.length))
  assert.ok(texts.includes('"'))
  assert.ok(texts.some((t) => t.includes('😀')))
  assert.ok(texts.includes('fn'))
  const fn = [...tokens].find((t) => source.slice(t.start, t.start + t.length) === 'fn')
  assert.equal(fn.line, 1)
  assert.ok(fn.scopes.includes('source.rust'))
  assert.equal(tokens.tokenCount, tokens.lineTokenRanges[tokens.lineCount])
})

test('themes', () => {
  const theme = Theme.fromJson({
    name: 'Mine',
    colors: { 'editor.foreground': '#010203', 'editor.background': '#ffffff' },
    tokenColors: [{ scope: 'keyword', settings: { foreground: '#ff0000', fontStyle: 'bold' } }],
  })
  assert.equal(theme.name, 'Mine')
  assert.deepEqual(theme.defaultStyle, { foreground: 0x010203, background: 0xffffff, modifiers: 0 })
  const tokens = highlighter.tokens('fn f() {}', { lang: 'rust', theme })
  assert.ok(tokens.styles.some((s) => s.foreground === 0xff0000 && s.modifiers & BOLD))
  const css = Theme.bundled('github-dark').stylesheet('sm')
  assert.match(css, /\.sm-/)
  const classes = highlighter.html('fn f() {}', { lang: 'rust', theme, classPrefix: 'sm' })
  assert.doesNotMatch(classes, /style=/)
  theme.free()
})

test('Theme.fromJson decodes UTF-8 bytes', () => {
  const json = JSON.stringify({
    name: 'Bytes é',
    colors: { 'editor.foreground': '#010203' },
    tokenColors: [{ scope: 'keyword', settings: { foreground: '#ff0000' } }],
  })
  const encoded = new TextEncoder().encode(json)
  const expected = Theme.fromJson(json)
  const offset = new Uint8Array(encoded.length + 3)
  offset.set(encoded, 3)
  for (const bytes of [
    encoded,
    Buffer.from(json),
    encoded.buffer,
    new DataView(offset.buffer, 3),
    offset.subarray(3),
  ]) {
    const theme = Theme.fromJson(bytes)
    assert.equal(theme.name, 'Bytes é')
    assert.deepEqual(theme.defaultStyle, expected.defaultStyle)
    assert.equal(theme.stylesheet('sm'), expected.stylesheet('sm'))
    theme.free()
  }
  expected.free()
  for (const bad of [new Uint8Array([0xff, 0x7b, 0x7d]), Buffer.from('{"name": "\xe9"}', 'latin1')]) {
    throwsKind(() => Theme.fromJson(bad), 'InvalidInput', 6)
    throwsKind(() => Theme.fromJson(bad.buffer.slice(bad.byteOffset, bad.byteOffset + bad.length)), 'InvalidInput', 6)
  }
  // A byte-order mark is kept, as in the Python and C bindings, so it is not JSON.
  const bom = new Uint8Array([0xef, 0xbb, 0xbf, ...encoded])
  throwsKind(() => Theme.fromJson(bom), 'InvalidTheme', 4)
})

test('html and ansi options', () => {
  const bare = highlighter.html('<a>', { lang: 'rust', theme: 'github-dark', includeWrapper: false })
  assert.doesNotMatch(bare, /<pre/)
  assert.match(bare, /&lt;a&gt;/)
  const noClass = highlighter.html('x', { lang: 'rust', theme: 'github-dark', class: null })
  assert.match(noClass, /^<pre style=/)
  assert.equal(highlighter.ansi('fn x\u0007', { lang: 'rust', theme: 'github-dark', colors: false }), 'fn x␇')
})

test('sessions carry state across lines and reset', () => {
  const session = highlighter.session({ lang: 'rust', theme: 'github-dark', includeScopes: true })
  session.line('/* open')
  const inside = session.line('still comment')
  assert.ok(inside.scopeStacks[inside.tokenScopes[0]].some((s) => s.startsWith('comment.block')))
  session.reset()
  const fresh = session.line('still comment')
  assert.ok(!fresh.scopeStacks.flat().some((s) => s.startsWith('comment.block')))
  session[Symbol.dispose]()
})

test('free is idempotent and use-after-free throws', async () => {
  const own = Highlighter.fromBundle(await loadBundle())
  assert.ok(own.html('x', { lang: 'rust', theme: 'github-dark' }).length > 0)
  own.free()
  own.free()
  assert.throws(() => own.languages(), /freed/)
  let escaped
  {
    using theme = Theme.bundled('github-light')
    escaped = theme
  }
  assert.throws(() => escaped.name, /freed/)
})

test('SyntaxmateError can be constructed and subclassed by callers', () => {
  const error = new SyntaxmateError('Invalid source', 6)
  assert.equal(error.kind, 'InvalidInput')
  assert.equal(error.code, 6)
  assert.equal(error.name, 'SyntaxmateError')
  assert.equal(new SyntaxmateError('x', 99).kind, 'Internal')
  class AppError extends SyntaxmateError {}
  assert.ok(new AppError('x', 1) instanceof SyntaxmateError)
})

test('token buffers own their arrays across calls, memory growth, and disposal', async () => {
  const own = Highlighter.fromBundle(await loadBundle())
  const theme = Theme.bundled('github-dark')
  const options = { lang: 'rust', theme, includeScopes: true }
  const source = 'let s = "😀e\u0301\0";\r\nfn main() {}\n'
  const tokens = own.tokens(source, options)
  const session = own.session(options)
  const line = session.line('/* 😀 comment')
  const snapshot = structuredClone(tokens)
  const lineSnapshot = structuredClone(line)
  const { memory } = initSync()

  for (const value of Object.values(tokens)) {
    if (ArrayBuffer.isView(value)) assert.notEqual(value.buffer, memory.buffer)
  }
  own.tokens('fn later() {}', options)
  own.free()
  theme.free()
  // Sessions retain their engine/theme state independently of the creator.
  const continued = session.line('still comment */')
  assert.ok(continued.scopeStacks.flat().includes('comment.block.rust'))
  session.free()

  const previous = memory.buffer
  const bytes = previous.byteLength
  memory.grow(1)
  assert.equal(memory.buffer.byteLength, bytes + 65536)
  assert.equal(previous.byteLength, 0, 'WASM growth detaches the old memory buffer')
  assert.deepEqual(structuredClone(tokens), snapshot)
  assert.deepEqual(structuredClone(line), lineSnapshot)
  assert.equal(highlighter.tokens(source, { lang: 'rust', theme: 'github-dark' }).complete, true)
})

test('lone UTF-16 surrogates use replacement characters without shifting offsets', () => {
  const source = 'let s = "\ud800\0😀e\u0301\udc00";\r\nfn main() {}\n'
  const replacement = source.toWellFormed()
  const options = { lang: 'rust', theme: 'github-dark', includeScopes: true }
  const tokens = highlighter.tokens(source, options)
  const normalized = highlighter.tokens(replacement, options)
  assert.equal(tokens.complete, true)
  assert.deepEqual(tokens, normalized)
  assert.equal(tokens.lineStarts[1], source.indexOf('\n') + 1)
  assert.equal(tokens.lineStarts[2], source.length)
  assert.equal(highlighter.html(source, options), highlighter.html(replacement, options))
  assert.equal(highlighter.ansi(source, options), highlighter.ansi(replacement, options))
})

test('withStatus reports whether html and ansi output is complete', () => {
  const options = { lang: 'rust', theme: 'github-dark' }
  const long = 'x'.repeat(8192)
  const degraded = `fn a() {}\n${long}\nlet b = 1;\n`
  for (const method of ['html', 'ansi']) {
    const plain = highlighter[method]('let x = 1;', options)
    assert.equal(typeof plain, 'string')
    assert.equal(typeof highlighter[method]('let x = 1;', { ...options, withStatus: false }), 'string')
    assert.deepEqual(highlighter[method]('let x = 1;', { ...options, withStatus: true }), {
      text: plain,
      complete: true,
    })
    const result = highlighter[method](degraded, { ...options, withStatus: true })
    assert.equal(result.complete, false)
    assert.equal(result.text, highlighter[method](degraded, options))
    assert.ok(result.text.includes(long))
    assert.throws(() => highlighter[method]('x', { ...options, withStatus: 1 }), TypeError)
  }
})

test('oversized lines report degraded tokens and sessions recover after reset', () => {
  const options = { lang: 'rust', theme: 'github-dark' }
  const source = '😀'.repeat(8192)
  assert.equal(highlighter.tokens(source, options).complete, false)
  const session = highlighter.session(options)
  try {
    assert.equal(session.line(source).complete, false)
    session.reset()
    assert.deepEqual(session.line('fn main() {}'), highlighter.tokens('fn main() {}', options))
  } finally {
    session.free()
  }
})
