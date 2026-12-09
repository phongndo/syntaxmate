// Type-checked, never run, against lib/*.d.ts by `npm run typecheck`.
import {
  BOLD,
  createHighlighter,
  Highlighter,
  init,
  loadBundleSync,
  SyntaxmateError,
  Theme,
  type AnsiOptions,
  type ErrorKind,
  type HtmlOptions,
  type Rendered,
  type StatusOptions,
  type Style,
  type Token,
  TokenBuffer,
  version,
} from '../../lib/node.js'

export async function main(): Promise<void> {
  await init()
  const v: string = version()
  const highlighter: Highlighter = await createHighlighter({ bundle: loadBundleSync() })
  const own = Highlighter.fromBundle(new ArrayBuffer(0))
  own.free()
  const html: string = highlighter.html('x', { lang: 'rust', theme: 'github-dark', class: null })
  const ansi: string = highlighter.ansi('x', { lang: 'rust', theme: 'github-dark', colors: false })
  const plain: string = highlighter.html('x', { lang: 'rust', theme: 'github-dark', withStatus: false })
  const rendered: Rendered = highlighter.html('x', { lang: 'rust', theme: 'github-dark', withStatus: true })
  const { text, complete }: { text: string; complete: boolean } = highlighter.ansi('x', {
    lang: 'rust',
    theme: 'github-dark',
    withStatus: true,
  })
  // Options typed without `withStatus` still return a string.
  const htmlOptions: HtmlOptions = { lang: 'rust', theme: 'github-dark' }
  const ansiOptions: AnsiOptions = { lang: 'rust', theme: 'github-dark' }
  const strings: [string, string] = [highlighter.html('x', htmlOptions), highlighter.ansi('x', ansiOptions)]
  const statusOptions: HtmlOptions & StatusOptions = { ...htmlOptions, withStatus: complete }
  const either: string | Rendered = highlighter.html('x', statusOptions)
  // @ts-expect-error a non-literal `withStatus` may return either form.
  const notKnown: string = highlighter.html('x', statusOptions)
  // @ts-expect-error `withStatus: true` returns a Rendered, not a string.
  const notString: string = highlighter.ansi('x', { lang: 'rust', theme: 'github-dark', withStatus: true })
  // @ts-expect-error the result's fields are read-only.
  rendered.complete = false
  void [plain, text, strings, either, notKnown, notString]
  const lang: string | null = highlighter.detect({ path: 'a.rs' }) ?? highlighter.detect()
  for (const json of ['{}', new Uint8Array(), new ArrayBuffer(0), new DataView(new ArrayBuffer(0))]) {
    Theme.fromJson(json).free()
  }
  {
    using theme = Theme.fromJson({ name: 'x' })
    const tokens: TokenBuffer = highlighter.tokens('x', { lang: 'rust', theme })
    const starts: Uint32Array = tokens.tokenStarts
    const style: Style | undefined = tokens.styles[0]
    const bold: boolean = ((style?.modifiers ?? 0) & BOLD) !== 0
    for (const token of tokens) {
      const t: Token = token
      const scopes: readonly string[] | undefined = t.scopes
      void [scopes, starts, bold]
    }
  }
  using session = highlighter.session({ lang: 'rust', theme: 'github-dark', includeScopes: true })
  const line: TokenBuffer = session.line('x')
  try {
    Theme.bundled('nope')
  } catch (error) {
    if (error instanceof SyntaxmateError) {
      const kind: ErrorKind = error.kind
      const code: number = error.code
      void [kind, code]
    }
  }
  // @ts-expect-error `lang` is required.
  highlighter.html('x', { theme: 'github-dark' })
  // @ts-expect-error constructors are private.
  new TokenBuffer()
  const custom = new SyntaxmateError('Invalid source', 6)
  const customKind: ErrorKind = custom.kind
  // @ts-expect-error the second argument is a numeric error code.
  new SyntaxmateError('Invalid source', { cause: 'x' })
  class AppError extends SyntaxmateError {
    constructor() {
      super('app', 8)
    }
  }
  void [customKind, new AppError()]
  void [v, html, ansi, lang, line]
}
