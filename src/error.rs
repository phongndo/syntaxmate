use std::{
    fmt::{self, Write as _},
    sync::Arc,
};

/// Names with more characters than this get no suggestion. Every bundled
/// language and theme name is under 40 characters.
const MAX_SUGGESTED_FOR_CHARS: usize = 256;

/// Display echoes at most this many characters of the requested name, half
/// from its start and half from its end, so a long path keeps its file name.
const MAX_DISPLAYED_NAME_CHARS: usize = 64;

/// A language or theme name that is not in the catalog.
///
/// Dereferences to the requested name and compares equal to it. When a known
/// name is within a small edit distance, [`Self::suggestion`] returns it and
/// the error message asks "did you mean". Names longer than 256 characters get
/// no suggestion. `Display` shows at most 64 characters of the name: a longer
/// name keeps its first and last 32, joined by `…`. It also escapes control and
/// bidirectional formatting characters as `\u{…}`. [`Self::name`] returns the
/// name unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownName(Box<UnknownNameInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnknownNameInner {
    name: String,
    suggestion: Option<String>,
}

impl UnknownName {
    /// Records `name` and the closest of `known`, ignoring ASCII case.
    pub(crate) fn new<'a>(name: &str, known: impl IntoIterator<Item = &'a str>) -> Self {
        Self(Box::new(UnknownNameInner {
            name: name.to_owned(),
            suggestion: closest_name(name.trim(), known).map(str::to_owned),
        }))
    }

    /// The requested name.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The closest known name, if one is near enough to suggest.
    pub fn suggestion(&self) -> Option<&str> {
        self.0.suggestion.as_deref()
    }

    fn write_suggestion(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.suggestion {
            Some(suggestion) => write!(f, "; did you mean `{suggestion}`?"),
            None => Ok(()),
        }
    }
}

impl From<String> for UnknownName {
    fn from(name: String) -> Self {
        Self(Box::new(UnknownNameInner {
            name,
            suggestion: None,
        }))
    }
}

impl From<&str> for UnknownName {
    fn from(name: &str) -> Self {
        name.to_owned().into()
    }
}

impl std::ops::Deref for UnknownName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0.name
    }
}

impl PartialEq<str> for UnknownName {
    fn eq(&self, other: &str) -> bool {
        self.0.name == other
    }
}

impl PartialEq<&str> for UnknownName {
    fn eq(&self, other: &&str) -> bool {
        self.0.name == *other
    }
}

impl PartialEq<String> for UnknownName {
    fn eq(&self, other: &String) -> bool {
        &self.0.name == other
    }
}

impl fmt::Display for UnknownName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = &self.0.name;
        if name.chars().nth(MAX_DISPLAYED_NAME_CHARS).is_none() {
            return write_escaped(f, name);
        }
        let head = MAX_DISPLAYED_NAME_CHARS / 2;
        let tail = MAX_DISPLAYED_NAME_CHARS - head;
        let head_end = name.char_indices().nth(head).map_or(name.len(), |(i, _)| i);
        let tail_start = name.char_indices().nth_back(tail - 1).map_or(0, |(i, _)| i);
        write_escaped(f, &name[..head_end])?;
        f.write_str("…")?;
        write_escaped(f, &name[tail_start..])
    }
}

/// Writes `text` with control and bidirectional formatting characters escaped,
/// so an untrusted name cannot drive a terminal or reorder the message.
fn write_escaped(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    for character in text.chars() {
        let hidden = character.is_control()
            || matches!(
                character,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            );
        if hidden {
            write!(f, "{}", character.escape_unicode())?;
        } else {
            f.write_char(character)?;
        }
    }
    Ok(())
}

/// The closest of `known` to `name`, ignoring ASCII case.
///
/// Allows one edit per three characters, and at least one. Among equally close
/// names, prefers the one closest in length (`rsut` -> `rust`), then the first.
fn closest_name<'a>(name: &str, known: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    // Checked before collecting, so a huge name costs a bounded scan.
    if name.chars().nth(MAX_SUGGESTED_FOR_CHARS).is_some() {
        return None;
    }
    let name = name
        .chars()
        .map(|character| character.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let length = name.len();
    let limit = (length / 3).max(1);
    let mut distance = EditDistance::default();
    let mut closest: Option<((usize, usize), &str)> = None;
    for candidate in known {
        let skew = length.abs_diff(candidate.chars().count());
        // The edit distance is never less than the length difference.
        if skew > limit {
            continue;
        }
        let rank = (distance.between(&name, candidate), skew);
        if rank.0 <= limit && closest.is_none_or(|(best, _)| rank < best) {
            closest = Some((rank, candidate));
        }
    }
    closest.map(|(_, candidate)| candidate)
}

/// Buffers reused across [`EditDistance::between`] calls.
#[derive(Default)]
struct EditDistance {
    candidate: Vec<char>,
    previous2: Vec<usize>,
    previous: Vec<usize>,
    current: Vec<usize>,
}

impl EditDistance {
    /// Optimal string alignment distance from `a` to `b` with `b` lowercased
    /// (ASCII only): insertions, deletions, substitutions, and adjacent
    /// transpositions each cost one.
    fn between(&mut self, a: &[char], b: &str) -> usize {
        let Self {
            candidate,
            previous2,
            previous,
            current,
        } = self;
        candidate.clear();
        candidate.extend(b.chars().map(|character| character.to_ascii_lowercase()));
        let b = &candidate[..];
        previous2.clear();
        previous2.resize(b.len() + 1, 0);
        previous.clear();
        previous.extend(0..=b.len());
        current.clear();
        current.resize(b.len() + 1, 0);
        for i in 1..=a.len() {
            current[0] = i;
            for j in 1..=b.len() {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                current[j] = (previous[j] + 1)
                    .min(current[j - 1] + 1)
                    .min(previous[j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    current[j] = current[j].min(previous2[j - 2] + 1);
                }
            }
            std::mem::swap(previous2, previous);
            std::mem::swap(previous, current);
        }
        previous[b.len()]
    }
}

/// Error returned by a fallible Syntaxmate operation.
///
/// Match the payload's kind to select recovery without parsing display text.
/// JSON causes remain available through [`std::error::Error::source`]. Clones
/// share those causes; equality compares their category, position and message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The requested language ID or alias is not present in the catalog.
    UnknownLanguage(UnknownName),
    /// The requested bundled theme is not present in the catalog.
    UnknownTheme(UnknownName),
    /// A grammar could not be parsed, validated, or prepared.
    Grammar(GrammarError),
    /// A theme could not be parsed or compiled.
    Theme(ThemeError),
    /// A bundled asset could not be decoded or validated.
    Bundle(BundleError),
    /// A feature-gated diagnostic operation failed.
    Diagnostic(DiagnosticError),
    /// Source validation or output writing failed.
    Render(RenderError),
    /// Incremental state belongs to another tokenizer.
    StateMismatch,
    /// Incremental input contained more than one logical line.
    InvalidLine,
    /// A resource limit degraded highlighting; see [`HighlightStatus`](crate::HighlightStatus).
    /// Returned only by the `require_complete` methods.
    Incomplete,
    /// The caller's interrupt stopped tokenizing a line.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownLanguage(value) => {
                write!(f, "unknown TextMate language `{value}`")?;
                value.write_suggestion(f)
            }
            Self::UnknownTheme(value) => {
                write!(f, "unknown TextMate theme `{value}`")?;
                value.write_suggestion(f)?;
                #[cfg(feature = "bundled-themes")]
                {
                    f.write_str(if value.suggestion().is_some() {
                        " Bundled themes: "
                    } else {
                        "; bundled themes: "
                    })?;
                    let names = crate::theme::BuiltinTextMateTheme::all();
                    for (index, theme) in names.iter().enumerate() {
                        if index != 0 {
                            f.write_str(", ")?;
                        }
                        f.write_str(theme.name())?;
                    }
                }
                Ok(())
            }
            Self::Grammar(error) => error.fmt(f),
            Self::Theme(error) => error.fmt(f),
            Self::Bundle(error) => error.fmt(f),
            Self::Diagnostic(error) => error.fmt(f),
            Self::Render(error) => error.fmt(f),
            Self::StateMismatch => {
                f.write_str("tokenizer state belongs to a different Syntaxmate tokenizer")
            }
            Self::InvalidLine => {
                f.write_str("tokenize_line expects one logical line without a newline terminator")
            }
            Self::Incomplete => {
                f.write_str("highlighting stopped at a resource limit, so the output is degraded")
            }
            Self::Interrupted => f.write_str("tokenizing the line was interrupted"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Grammar(error) => Some(error),
            Self::Theme(error) => Some(error),
            Self::Bundle(error) => Some(error),
            Self::Diagnostic(error) => Some(error),
            Self::Render(error) => Some(error),
            _ => None,
        }
    }
}

/// Result type for fallible Syntaxmate operations.
pub type Result<T> = std::result::Result<T, Error>;

/// A JSON decoding failure with its original serde cause.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JsonError(Arc<serde_json::Error>);

impl JsonError {
    pub(crate) fn new(error: serde_json::Error) -> Self {
        Self(Arc::new(error))
    }
    /// One-based input line reported by serde.
    pub fn line(&self) -> usize {
        self.0.line()
    }
    /// One-based input column reported by serde, or zero before any input.
    pub fn column(&self) -> usize {
        self.0.column()
    }
}
impl PartialEq for JsonError {
    fn eq(&self, other: &Self) -> bool {
        self.0.classify() == other.0.classify()
            && self.line() == other.line()
            && self.column() == other.column()
            && self.0.to_string() == other.0.to_string()
    }
}
impl Eq for JsonError {}
impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for JsonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// A missing local or external grammar include.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MissingInclude {
    scope: Option<String>,
    repository: Option<String>,
}
impl MissingInclude {
    pub(crate) fn new(scope: Option<String>, repository: Option<String>) -> Self {
        Self { scope, repository }
    }
    /// Referenced external scope, or `None` for a local repository include.
    pub fn scope_name(&self) -> Option<&str> {
        self.scope.as_deref()
    }
    /// Referenced repository key without the `#`, if present.
    pub fn repository_key(&self) -> Option<&str> {
        self.repository.as_deref()
    }
}

/// A regex parser diagnostic. Offsets count Unicode scalar values, not bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegexError {
    pattern: String,
    position: usize,
    message: String,
}
impl RegexError {
    pub(crate) fn new(pattern: String, position: usize, message: String) -> Self {
        Self {
            pattern,
            position,
            message,
        }
    }
    /// Original regex pattern.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
    /// Zero-based Unicode scalar offset, possibly at the end of the pattern.
    pub fn position(&self) -> usize {
        self.position
    }
    /// Human-readable parser diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// The custom grammar resource whose configured limit was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrammarResource {
    /// JSON input bytes for one grammar.
    GrammarBytes,
    /// Number of grammars in the registry.
    GrammarCount,
}

/// A configured grammar limit and the attempted resource usage.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LimitExceeded {
    resource: GrammarResource,
    limit: usize,
    actual: usize,
}
impl LimitExceeded {
    pub(crate) fn new(resource: GrammarResource, limit: usize, actual: usize) -> Self {
        Self {
            resource,
            limit,
            actual,
        }
    }
    /// Resource being measured; byte limits use UTF-8 bytes.
    pub fn resource(&self) -> GrammarResource {
        self.resource
    }
    /// Maximum permitted value.
    pub fn limit(&self) -> usize {
        self.limit
    }
    /// Attempted value, including the grammar being added.
    pub fn actual(&self) -> usize {
        self.actual
    }
}

/// Matchable cause of a grammar failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GrammarErrorKind {
    /// Invalid JSON syntax or grammar JSON structure.
    InvalidJson(JsonError),
    /// A local repository or external grammar include was not found.
    MissingInclude(MissingInclude),
    /// Explicit regex validation found a parser diagnostic.
    InvalidRegex(RegexError),
    /// A configured registry limit was exceeded.
    LimitExceeded(LimitExceeded),
    /// The root grammar ID does not belong to this registry.
    ForeignGrammarId,
    /// Preparation exceeded an internal graph-walk bound; use a tokenizer directly.
    PreparationLimit(String),
    /// A compiled reference is invalid for a reason other than a missing include.
    InvalidReference(String),
}

/// Grammar failure with the originating scope when available.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GrammarError(Box<GrammarErrorInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct GrammarErrorInner {
    scope: Option<String>,
    kind: GrammarErrorKind,
}
impl GrammarError {
    pub(crate) fn new(scope: Option<String>, kind: GrammarErrorKind) -> Self {
        Self(Box::new(GrammarErrorInner { scope, kind }))
    }
    /// Grammar scope, or `None` when parsing/limits failed before it was known.
    pub fn scope_name(&self) -> Option<&str> {
        self.0.scope.as_deref()
    }
    /// Matchable failure cause.
    pub fn kind(&self) -> &GrammarErrorKind {
        &self.0.kind
    }
}
impl fmt::Display for GrammarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(scope) = &self.0.scope {
            write!(f, "{scope}: ")?;
        }
        match &self.0.kind {
            GrammarErrorKind::InvalidJson(error) => write!(f, "JSON parse error: {error}"),
            GrammarErrorKind::MissingInclude(include) => write!(
                f,
                "unknown include {}{}{}",
                include.scope_name().unwrap_or(""),
                if include.repository.is_some() {
                    "#"
                } else {
                    ""
                },
                include.repository_key().unwrap_or("")
            ),
            GrammarErrorKind::InvalidRegex(error) => {
                write!(f, "invalid regex `{}`: {}", error.pattern, error.message)
            }
            GrammarErrorKind::LimitExceeded(error) => write!(
                f,
                "grammar {:?} value {} exceeds limit {}",
                error.resource, error.actual, error.limit
            ),
            GrammarErrorKind::ForeignGrammarId => {
                f.write_str("root grammar does not belong to this registry")
            }
            GrammarErrorKind::PreparationLimit(detail) => write!(
                f,
                "grammar exceeds PreparedLanguage preparation bounds ({detail}); use Tokenizer directly"
            ),
            GrammarErrorKind::InvalidReference(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for GrammarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0.kind {
            GrammarErrorKind::InvalidJson(error) => Some(error),
            _ => None,
        }
    }
}

/// Matchable cause of a theme failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThemeErrorKind {
    /// Invalid JSON syntax or theme JSON structure.
    InvalidJson(JsonError),
    /// Unsupported color syntax or alpha/background combination; contains the input value.
    InvalidColor(String),
    /// Invalid selector, font style, or empty rule settings.
    InvalidRule,
}

/// Theme parsing or rule compilation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ThemeError(Box<ThemeErrorInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThemeErrorInner {
    kind: ThemeErrorKind,
    message: String,
}
impl ThemeError {
    pub(crate) fn rule(message: String) -> Self {
        Self::new(ThemeErrorKind::InvalidRule, message)
    }
    pub(crate) fn new(kind: ThemeErrorKind, message: String) -> Self {
        Self(Box::new(ThemeErrorInner { kind, message }))
    }
    pub(crate) fn json(error: serde_json::Error) -> Self {
        let message = format!("invalid TextMate theme JSON: {error}");
        Self::new(ThemeErrorKind::InvalidJson(JsonError::new(error)), message)
    }
    pub(crate) fn color(value: &str, message: String) -> Self {
        Self::new(ThemeErrorKind::InvalidColor(value.to_owned()), message)
    }
    /// Matchable failure cause, including the invalid color when applicable.
    pub fn kind(&self) -> &ThemeErrorKind {
        &self.0.kind
    }
}
impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}
impl std::error::Error for ThemeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0.kind {
            ThemeErrorKind::InvalidJson(error) => Some(error),
            _ => None,
        }
    }
}

/// Matchable cause of a bundled asset failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BundleErrorKind {
    /// The embedded catalog has no languages.
    EmptyCatalog,
    /// A requested grammar or its closure is absent.
    MissingGrammar,
    /// Compiled grammar data could not be decoded.
    Decode,
    /// Caller-supplied bundle bytes are malformed or failed validation.
    Invalid,
    /// Caller-supplied bundle bytes exceed the accepted size.
    TooLarge,
}

/// Bundled asset failure without exposing the private bundle format.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BundleError(Box<BundleErrorInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct BundleErrorInner {
    kind: BundleErrorKind,
    language: Option<String>,
    message: String,
}
impl BundleError {
    pub(crate) fn new(kind: BundleErrorKind, language: Option<String>, message: String) -> Self {
        Self(Box::new(BundleErrorInner {
            kind,
            language,
            message,
        }))
    }
    /// Matchable failure cause.
    pub fn kind(&self) -> BundleErrorKind {
        self.0.kind
    }
    /// Affected language or scope, when known.
    pub fn language(&self) -> Option<&str> {
        self.0.language.as_deref()
    }
}
impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}
impl std::error::Error for BundleError {}

/// Matchable cause of a diagnostic regex operation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticErrorKind {
    /// The requested matcher cannot compile this pattern.
    MatcherBuild,
    /// The fallback matcher exhausted its execution budget.
    BudgetExceeded,
    /// The starting byte offset is outside the input or inside a UTF-8 character.
    InvalidStart,
}

/// Diagnostic regex failure with the original pattern and execution context.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiagnosticError(Box<DiagnosticErrorInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticErrorInner {
    kind: DiagnosticErrorKind,
    pattern: String,
    position: Option<usize>,
    steps: Option<usize>,
    message: String,
}
impl DiagnosticError {
    #[cfg(feature = "diagnostics")]
    pub(crate) fn build(pattern: &str, message: String) -> Self {
        Self(Box::new(DiagnosticErrorInner {
            kind: DiagnosticErrorKind::MatcherBuild,
            pattern: pattern.to_owned(),
            position: None,
            steps: None,
            message,
        }))
    }
    #[cfg(feature = "diagnostics")]
    pub(crate) fn fallback(pattern: &str, error: crate::engine::regex::FallbackError) -> Self {
        use crate::engine::regex::FallbackError;
        let (kind, position, steps) = match error {
            FallbackError::InvalidStart { from } => {
                (DiagnosticErrorKind::InvalidStart, Some(from), None)
            }
            FallbackError::BudgetExceeded { steps } => {
                (DiagnosticErrorKind::BudgetExceeded, None, Some(steps))
            }
        };
        Self(Box::new(DiagnosticErrorInner {
            kind,
            pattern: pattern.to_owned(),
            position,
            steps,
            message: format!("fallback error: {error:?}"),
        }))
    }
    /// Matchable failure cause.
    pub fn kind(&self) -> DiagnosticErrorKind {
        self.0.kind
    }
    /// Original regex pattern.
    pub fn pattern(&self) -> &str {
        &self.0.pattern
    }
    /// Invalid starting byte offset, if applicable.
    pub fn position(&self) -> Option<usize> {
        self.0.position
    }
    /// Executed fallback steps when the budget was exhausted.
    pub fn steps(&self) -> Option<usize> {
        self.0.steps
    }
}
impl fmt::Display for DiagnosticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}
impl std::error::Error for DiagnosticError {}

/// Matchable cause of a render failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenderErrorKind {
    /// Source line counts or byte ranges do not match the document.
    SourceMismatch,
    /// The output writer returned [`fmt::Error`]; output may be partial.
    Writer,
    /// Render options or theme names are invalid; nothing was rendered.
    InvalidOptions,
}

/// Render validation or writer failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderError(Box<RenderErrorInner>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderErrorInner {
    kind: RenderErrorKind,
    message: String,
    source: Option<fmt::Error>,
}
impl RenderError {
    #[cfg(any(feature = "html", feature = "ansi"))]
    pub(crate) fn mismatch(message: String) -> Self {
        Self(Box::new(RenderErrorInner {
            kind: RenderErrorKind::SourceMismatch,
            message,
            source: None,
        }))
    }
    #[cfg(any(feature = "html", feature = "ansi"))]
    pub(crate) fn writer(error: fmt::Error) -> Self {
        Self(Box::new(RenderErrorInner {
            kind: RenderErrorKind::Writer,
            message: "render output writer failed".to_owned(),
            source: Some(error),
        }))
    }
    #[cfg(feature = "html")]
    pub(crate) fn invalid_options(message: String) -> Self {
        Self(Box::new(RenderErrorInner {
            kind: RenderErrorKind::InvalidOptions,
            message,
            source: None,
        }))
    }
    /// Matchable failure cause.
    pub fn kind(&self) -> RenderErrorKind {
        self.0.kind
    }
}
impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}
impl std::error::Error for RenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source.as_ref().map(|error| error as _)
    }
}

pub(crate) fn grammar_load_error(error: crate::engine::grammar::GrammarLoadError) -> Error {
    use crate::engine::grammar::GrammarLoadError;
    match error {
        GrammarLoadError::Json { source, .. } => Error::Grammar(GrammarError::new(
            None,
            GrammarErrorKind::InvalidJson(JsonError::new(source)),
        )),
        GrammarLoadError::Validation { source, .. } => grammar_validation_error(*source),
    }
}

pub(crate) fn grammar_validation_error(
    error: crate::engine::grammar::GrammarValidationError,
) -> Error {
    let message = error.to_string();
    let kind = match error.missing_include {
        Some(target) => {
            let (scope, repository) = *target;
            GrammarErrorKind::MissingInclude(MissingInclude::new(scope, repository))
        }
        None => GrammarErrorKind::InvalidReference(message),
    };
    Error::Grammar(GrammarError::new(Some(error.grammar), kind))
}

#[cfg(test)]
mod tests;
