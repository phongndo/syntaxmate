//! TextMate color-theme parsing and selector resolution.
//!
//! This is deliberately independent of the tokenizer: a theme can be changed
//! while reusing the immutable scope table in [`crate::HighlightedLine`].

use crate::ThemeError;

use std::sync::Arc;
use std::{cell::Cell, cmp::Ordering, collections::HashMap};

#[cfg(feature = "bundled-themes")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use serde::Deserialize;

use crate::{HighlightScopeTable, ScopeStackId, ThemeRule};

#[cfg(feature = "bundled-themes")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinTextMateTheme {
    Dark,
    DarkHighContrast,
    Light,
    LightHighContrast,
}

#[cfg(feature = "bundled-themes")]
impl BuiltinTextMateTheme {
    pub fn from_name(name: &str) -> Option<Self> {
        Self::all()
            .iter()
            .copied()
            .find(|theme| theme.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Dark => crate::themes::GITHUB_DARK,
            Self::DarkHighContrast => crate::themes::GITHUB_DARK_HIGH_CONTRAST,
            Self::Light => crate::themes::GITHUB_LIGHT,
            Self::LightHighContrast => crate::themes::GITHUB_LIGHT_HIGH_CONTRAST,
        }
    }

    pub fn get(self) -> &'static TextMateTheme {
        builtin_theme(self)
    }

    pub const fn all() -> &'static [Self] {
        &[
            Self::Dark,
            Self::DarkHighContrast,
            Self::Light,
            Self::LightHighContrast,
        ]
    }
}

/// An opaque sRGB color with 8-bit channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    /// Red channel, from 0 to 255.
    pub red: u8,
    /// Green channel, from 0 to 255.
    pub green: u8,
    /// Blue channel, from 0 to 255.
    pub blue: u8,
}

/// A set of resolved font decorations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FontModifiers(u8);

impl FontModifiers {
    /// Bold text.
    pub const BOLD: Self = Self(0b0001);
    /// Italic text.
    pub const ITALIC: Self = Self(0b0010);
    /// Underlined text.
    pub const UNDERLINED: Self = Self(0b0100);
    /// Struck-through text.
    pub const CROSSED_OUT: Self = Self(0b1000);

    /// Returns an empty modifier set.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Returns whether all modifiers in `other` are present.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns whether the collection is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Resolved foreground, background, and font decorations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Style {
    /// Foreground color, or `None` to inherit.
    pub foreground: Option<RgbColor>,
    /// Background color, or `None` to inherit.
    pub background: Option<RgbColor>,
    /// Resolved font decorations.
    pub modifiers: FontModifiers,
}

/// Render-relevant theme resolution data, excluding diagnostic selector data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ResolvedThemeStyle {
    /// Whether a selector explicitly supplied the foreground.
    pub foreground_matched: bool,
    /// Whether a selector explicitly supplied the background.
    pub background_matched: bool,
    /// Whether a selector explicitly supplied font decorations.
    pub modifiers_matched: bool,
    /// Resolved style including theme defaults.
    pub style: Style,
}

/// Diagnostic style resolution and representative selector metadata.
#[cfg(any(feature = "diagnostics", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeMatch<'a> {
    /// Representative matching selector, if any.
    pub selector: Option<&'a str>,
    /// Specificity of the representative selector.
    pub score: Option<ThemeSelectorScore>,
    /// Zero-based rule order in the theme.
    pub source_order: Option<usize>,
    /// Whether a selector explicitly supplied the foreground.
    pub foreground_matched: bool,
    /// Whether a selector explicitly supplied the background.
    pub background_matched: bool,
    /// Whether a selector explicitly supplied font decorations.
    pub modifiers_matched: bool,
    /// Resolved style including theme defaults.
    pub style: Style,
}

struct ScopeResolution<'a> {
    // Only selector diagnostics consume this metadata.
    #[cfg_attr(not(any(feature = "diagnostics", test)), allow(dead_code))]
    representative: Option<&'a CompiledThemeRule>,
    foreground_matched: bool,
    background_matched: bool,
    modifiers_matched: bool,
    style: Style,
}

/// Diagnostic specificity components for a matching selector.
#[cfg(any(feature = "diagnostics", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSelectorScore {
    /// Number of dotted components in the selector target.
    pub target_depth: usize,
    /// Lengths of ancestor selector components, from nearest to farthest.
    pub parent_lengths: Vec<usize>,
    /// Number of ancestor selector components.
    pub parent_count: usize,
    /// Zero-based rule order in the theme.
    pub source_order: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextMateTheme {
    name: String,
    generation: u64,
    colors: HashMap<String, RgbColor>,
    default_style: Style,
    rules: Vec<CompiledThemeRule>,
    candidates_by_head: HashMap<String, Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompiledThemeRule {
    selector_text: String,
    target: String,
    // Deepest parent first, matching vscode-textmate's representation.
    parents: Vec<String>,
    foreground: Option<RgbColor>,
    background: Option<RgbColor>,
    modifiers: Option<FontModifiers>,
    source_order: usize,
}

pub(crate) trait ThemeScopeStack {
    fn len(&self) -> usize;
    fn scope_name(&self, index: usize) -> Option<&str>;
}

/// One table stack read in place through a run cursor, so sequential levels
/// cost one slice index each and no stack is copied.
struct TableScopeStack<'a> {
    table: &'a HighlightScopeTable,
    stack: ScopeStackId,
    len: usize,
    cursor: Cell<crate::types::ScopePathCursor<'a>>,
}

impl<'a> TableScopeStack<'a> {
    fn new(table: &'a HighlightScopeTable, stack: ScopeStackId) -> Self {
        Self {
            table,
            stack,
            len: table.stack_len(stack).unwrap_or(0),
            cursor: Cell::default(),
        }
    }
}

impl ThemeScopeStack for TableScopeStack<'_> {
    fn len(&self) -> usize {
        self.len
    }

    fn scope_name(&self, index: usize) -> Option<&str> {
        let mut cursor = self.cursor.get();
        let atom = self.table.atom_at(self.stack, index, &mut cursor);
        self.cursor.set(cursor);
        self.table.atom(atom?)
    }
}

/// Per-level resolution states of the last incremental stack a session
/// resolved.
#[derive(Debug, Default)]
pub(crate) struct SharedStyleCursor {
    /// Theme generation the states belong to; zero is never a generation.
    theme: u64,
    last: Option<Arc<crate::types::ScopeStorage>>,
    /// `levels[i]` is the packed state after the first `i` levels of `last`.
    levels: Vec<u64>,
}

/// An incremental stack read through a run cursor, so sequential levels
/// cost one slice index each.
struct SharedPathScopeStack<'a> {
    path: &'a crate::types::SharedScopePath,
    cursor: Cell<crate::types::SharedScopeCursor<'a>>,
}

impl ThemeScopeStack for SharedPathScopeStack<'_> {
    fn len(&self) -> usize {
        self.path.len()
    }

    fn scope_name(&self, index: usize) -> Option<&str> {
        let mut cursor = self.cursor.get();
        let name = self.path.name_at(index, &mut cursor);
        self.cursor.set(cursor);
        name
    }
}

impl ThemeScopeStack for [Arc<str>] {
    fn len(&self) -> usize {
        <[Arc<str>]>::len(self)
    }

    fn scope_name(&self, index: usize) -> Option<&str> {
        self.get(index).map(AsRef::as_ref)
    }
}

impl ThemeScopeStack for crate::Scopes<'_> {
    fn len(&self) -> usize {
        ExactSizeIterator::len(self)
    }
    fn scope_name(&self, index: usize) -> Option<&str> {
        self.name(index)
    }
}

impl ThemeScopeStack for [&str] {
    fn len(&self) -> usize {
        <[&str]>::len(self)
    }
    fn scope_name(&self, index: usize) -> Option<&str> {
        self.get(index).copied()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTheme {
    #[serde(default)]
    name: String,
    #[serde(default)]
    colors: RawColors,
    #[serde(default)]
    token_colors: Vec<RawRule>,
}

/// Workbench colors in document order. Non-string values are kept as `None`
/// so a later duplicate key still overrides an earlier one, as with a map.
#[derive(Debug, Default)]
struct RawColors(Vec<(String, Option<String>)>);

impl RawColors {
    /// The last value recorded for `name`, if it is a string.
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.as_deref())
    }
}

impl<'de> Deserialize<'de> for RawColors {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ColorsVisitor;

        impl<'de> serde::de::Visitor<'de> for ColorsVisitor {
            type Value = RawColors;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map of workbench colors")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut colors = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((key, value)) = map.next_entry::<String, MaybeString>()? {
                    colors.push((key, value.0));
                }
                Ok(RawColors(colors))
            }
        }

        deserializer.deserialize_map(ColorsVisitor)
    }
}

/// Any JSON value, keeping only strings.
struct MaybeString(Option<String>);

impl<'de> Deserialize<'de> for MaybeString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaybeStringVisitor;

        impl<'de> serde::de::Visitor<'de> for MaybeStringVisitor {
            type Value = MaybeString;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(value.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(value)))
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeString(None))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(MaybeString(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(MaybeString(None))
            }
        }

        deserializer.deserialize_any(MaybeStringVisitor)
    }
}

#[derive(Debug, Deserialize)]
struct RawRule {
    #[serde(default)]
    scope: Option<RawScopes>,
    settings: RawSettings,
}

#[derive(Debug)]
enum RawScopes {
    One(String),
    Many(Vec<String>),
}

impl<'de> Deserialize<'de> for RawScopes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ScopesVisitor;

        impl<'de> serde::de::Visitor<'de> for ScopesVisitor {
            type Value = RawScopes;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a scope selector string or a list of them")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawScopes::One(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(RawScopes::One(value))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut scopes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(scope) = seq.next_element::<String>()? {
                    scopes.push(scope);
                }
                Ok(RawScopes::Many(scopes))
            }
        }

        deserializer.deserialize_any(ScopesVisitor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSettings {
    #[serde(default)]
    foreground: Option<String>,
    #[serde(default)]
    background: Option<String>,
    #[serde(default)]
    font_style: Option<String>,
}

impl TextMateTheme {
    pub fn from_json(json: &str) -> Result<Self, ThemeError> {
        let raw: RawTheme = serde_json::from_str(json).map_err(ThemeError::json)?;
        let editor_background = raw
            .colors
            .get("editor.background")
            .map(parse_editor_background)
            .transpose()?;
        let mut colors = HashMap::with_capacity(raw.colors.0.len());
        for (name, value) in &raw.colors.0 {
            // The last value for a key wins; one that is not a valid color
            // removes the key, as the final map value would be skipped.
            match value
                .as_deref()
                .and_then(|value| parse_color(value, editor_background).ok())
            {
                Some(color) => {
                    colors.insert(name.clone(), color);
                }
                None => {
                    colors.remove(name);
                }
            }
        }
        let default_style = Style {
            foreground: parse_optional_color(
                raw.colors.get("editor.foreground"),
                editor_background,
            )?,
            background: editor_background,
            modifiers: FontModifiers::empty(),
        };
        let mut rules = Vec::new();
        let mut defaults = default_style;
        for (source_order, raw_rule) in raw.token_colors.into_iter().enumerate() {
            let foreground =
                parse_optional_color(raw_rule.settings.foreground.as_deref(), editor_background)?;
            let background =
                parse_optional_color(raw_rule.settings.background.as_deref(), editor_background)?;
            let modifiers = raw_rule
                .settings
                .font_style
                .as_deref()
                .map(parse_modifiers)
                .transpose()?;
            let scopes = match raw_rule.scope {
                Some(RawScopes::One(scope)) => scope
                    .trim_matches(',')
                    .split(',')
                    .map(str::to_owned)
                    .collect(),
                Some(RawScopes::Many(scopes)) => scopes
                    .into_iter()
                    .flat_map(|scope| scope.split(',').map(str::to_owned).collect::<Vec<_>>())
                    .collect(),
                None => Vec::new(),
            };
            if scopes.is_empty() {
                if foreground.is_some() {
                    defaults.foreground = foreground;
                }
                if background.is_some() {
                    defaults.background = background;
                }
                if let Some(modifiers) = modifiers {
                    defaults.modifiers = modifiers;
                }
                continue;
            }
            for selector in scopes {
                let selector = selector.trim();
                if selector.is_empty() {
                    continue;
                }
                let mut parts = selector.split_whitespace().collect::<Vec<_>>();
                let target = parts.pop().ok_or_else(|| {
                    ThemeError::rule(format!("empty theme selector at rule {source_order}"))
                })?;
                validate_scope_pattern(target, source_order)?;
                for parent in &parts {
                    if *parent != ">" {
                        validate_scope_pattern(parent, source_order)?;
                    }
                }
                parts.reverse();
                rules.push(CompiledThemeRule {
                    selector_text: selector.to_owned(),
                    target: target.to_owned(),
                    parents: parts.into_iter().map(str::to_owned).collect(),
                    foreground,
                    background,
                    modifiers,
                    source_order,
                });
            }
        }
        let mut candidates_by_head = HashMap::<String, Vec<usize>>::new();
        for (index, rule) in rules.iter().enumerate() {
            let head = rule.target.split('.').next().unwrap_or(&rule.target);
            candidates_by_head
                .entry(head.to_owned())
                .or_default()
                .push(index);
        }
        Ok(Self {
            name: raw.name,
            generation: next_theme_generation(),
            colors,
            default_style: defaults,
            rules,
            candidates_by_head,
        })
    }

    /// Compiles post-theme user selector rules through the same matcher as
    /// built-in TextMate themes.
    pub fn from_rules(rules: &[ThemeRule]) -> Result<Self, ThemeError> {
        let mut compiled = Vec::new();
        for (source_order, rule) in rules.iter().enumerate() {
            let foreground = parse_optional_syntax_rule_color(rule.foreground.as_deref())?;
            let background = parse_optional_syntax_rule_color(rule.background.as_deref())?;
            let modifiers = rule
                .font_style
                .as_deref()
                .map(parse_modifiers)
                .transpose()?;
            if foreground.is_none() && background.is_none() && modifiers.is_none() {
                return Err(ThemeError::rule(format!(
                    "syntax rule {source_order} must set foreground, background, or font_style"
                )));
            }
            for selector in rule.scope.split(',').map(str::trim) {
                if selector.is_empty() {
                    return Err(ThemeError::rule(format!(
                        "empty syntax rule selector at rule {source_order}"
                    )));
                }
                compiled.push(compile_rule(
                    selector,
                    foreground,
                    background,
                    modifiers,
                    source_order,
                )?);
            }
        }
        let mut candidates_by_head = HashMap::<String, Vec<usize>>::new();
        for (index, rule) in compiled.iter().enumerate() {
            candidates_by_head
                .entry(selector_head(&rule.target).to_owned())
                .or_default()
                .push(index);
        }
        Ok(Self {
            name: "user syntax rules".to_owned(),
            generation: next_theme_generation(),
            colors: HashMap::new(),
            default_style: Style::default(),
            rules: compiled,
            candidates_by_head,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn default_style(&self) -> Style {
        self.default_style
    }

    // Ascending rank; the bool preserves explicit font resets versus inheritance.
    #[cfg(feature = "html")]
    pub(crate) fn rendering_rules(&self) -> impl Iterator<Item = (&str, Style, bool)> {
        let mut rules = self.rules.iter().collect::<Vec<_>>();
        rules.sort_by(|a, b| compare_specificity(a, b));
        rules.into_iter().map(|rule| {
            (
                rule.selector_text.as_str(),
                Style {
                    foreground: rule.foreground,
                    background: rule.background,
                    modifiers: rule.modifiers.unwrap_or_default(),
                },
                rule.modifiers.is_some(),
            )
        })
    }

    pub fn color(&self, name: &str) -> Option<RgbColor> {
        self.colors.get(name).copied()
    }

    pub(crate) fn resolve_scopes(&self, scopes: crate::Scopes<'_>) -> Style {
        if let Some(crate::types::ScopeStorage::Table(table)) = scopes.storage.owner.as_deref()
            && Some(ExactSizeIterator::len(&scopes)) == table.stack_len(scopes.storage.stack)
        {
            return self.resolve(table, scopes.storage.stack);
        }
        self.resolve_scope_stack(&scopes).style
    }

    pub(crate) fn resolve_names(&self, scopes: &[&str]) -> Style {
        self.resolve_scope_stack(scopes).style
    }

    pub fn resolve(&self, table: &HighlightScopeTable, stack: ScopeStackId) -> Style {
        self.resolve_style(table, stack).style
    }

    #[cfg(test)]
    pub(crate) fn resolve_shared_scope_names(&self, scopes: &[Arc<str>]) -> Style {
        self.resolve_scope_stack(scopes).style
    }

    /// Resolves an incremental stack, resuming from the per-level states of
    /// the previous stack `cursor` resolved for their common prefix, so a
    /// line that nests deeper token by token costs its new levels only.
    pub(crate) fn resolve_shared_scope_path(
        &self,
        scopes: &Arc<crate::types::ScopeStorage>,
        cursor: &mut SharedStyleCursor,
    ) -> Style {
        let path = scopes.shared_path();
        let shared = match cursor.last.as_deref() {
            Some(last) if cursor.theme == self.generation => {
                path.common_prefix_len(last.shared_path())
            }
            _ => 0,
        };
        if shared == 0 {
            cursor.levels.clear();
            cursor.levels.push(pack_style(ResolvedThemeStyle {
                style: self.default_style,
                ..ResolvedThemeStyle::default()
            }));
        } else {
            cursor.levels.truncate(shared + 1);
        }
        let initial = unpack_style(cursor.levels[shared]);
        let stack = SharedPathScopeStack {
            path,
            cursor: Cell::default(),
        };
        let matched = self.resolve_scope_levels(&stack, shared, initial, Some(&mut cursor.levels));
        cursor.theme = self.generation;
        cursor.last = Some(Arc::clone(scopes));
        matched.style
    }

    /// Resolves and caches all style and property-match data needed by a
    /// renderer. Diagnostic selector metadata remains available separately
    /// through the diagnostics feature.
    pub fn resolve_style(
        &self,
        table: &HighlightScopeTable,
        stack: ScopeStackId,
    ) -> ResolvedThemeStyle {
        let (slot, cached) = table.cached_style(self.generation, stack);
        if let Some(style) = cached {
            return unpack_style(style);
        }
        // Resolution at each level depends only on the levels above it, so a
        // stack resumes from its nearest resolved ancestor. Collect uncached
        // ancestors iteratively, then resolve them outermost first.
        let mut pending = vec![(stack, slot)];
        let mut base = None;
        let mut cursor = stack;
        while let Some(ancestor) = table.ancestor(cursor) {
            let (slot, cached) = table.cached_style(self.generation, ancestor);
            if let Some(style) = cached {
                base = Some((ancestor, unpack_style(style)));
                break;
            }
            pending.push((ancestor, slot));
            cursor = ancestor;
        }
        let (mut start, mut resolved) = match base {
            Some((ancestor, style)) => (table.stack_len(ancestor).unwrap_or(0), style),
            None => (
                0,
                ResolvedThemeStyle {
                    style: self.default_style,
                    ..ResolvedThemeStyle::default()
                },
            ),
        };
        // Stacks emitted in document order usually share a long prefix with
        // the previous miss even when no shared prefix was emitted on its own
        // (for example `[...openers, punctuation]`), so also resume from the
        // per-level states of the last resolved stack.
        let mut cursor = table.style_cursor();
        for (pending_stack, slot) in pending.into_iter().rev() {
            let scopes = TableScopeStack::new(table, pending_stack);
            let len = scopes.len;
            if len - start <= DIRECT_RESOLUTION_LEVELS {
                // Comparing against the cursor costs more than a few levels.
                let matched = self.resolve_scope_levels(&scopes, start, resolved, None);
                resolved = ResolvedThemeStyle {
                    foreground_matched: matched.foreground_matched,
                    background_matched: matched.background_matched,
                    modifiers_matched: matched.modifiers_matched,
                    style: matched.style,
                };
                table.cache_style(self.generation, pending_stack, slot, pack_style(resolved));
                start = len;
                continue;
            }
            let shared = match cursor.last {
                Some(last) if cursor.theme == self.generation => {
                    table.common_prefix_len(last, pending_stack)
                }
                _ => 0,
            };
            if shared > start && shared >= cursor.base {
                resolved = unpack_style(cursor.levels[shared - cursor.base]);
                start = shared;
            }
            if cursor.theme == self.generation && shared >= start && start >= cursor.base {
                let keep = start - cursor.base + 1;
                cursor.levels.truncate(keep);
            } else {
                cursor.theme = self.generation;
                cursor.base = start;
                cursor.levels.clear();
                cursor.levels.push(pack_style(resolved));
            }
            cursor.last = Some(pending_stack);
            let matched =
                self.resolve_scope_levels(&scopes, start, resolved, Some(&mut cursor.levels));
            resolved = ResolvedThemeStyle {
                foreground_matched: matched.foreground_matched,
                background_matched: matched.background_matched,
                modifiers_matched: matched.modifiers_matched,
                style: matched.style,
            };
            table.cache_style(self.generation, pending_stack, slot, pack_style(resolved));
            start = len;
        }
        resolved
    }

    #[cfg(test)]
    pub fn resolve_with_match<'a>(
        &'a self,
        table: &HighlightScopeTable,
        stack: ScopeStackId,
    ) -> ThemeMatch<'a> {
        self.inspect_scopes(&TableScopeStack::new(table, stack))
    }

    #[cfg(any(feature = "diagnostics", test))]
    pub(crate) fn inspect_scopes<S: ThemeScopeStack + ?Sized>(&self, scopes: &S) -> ThemeMatch<'_> {
        let resolved = self.resolve_scope_stack(scopes);
        ThemeMatch {
            selector: resolved
                .representative
                .map(|rule| rule.selector_text.as_str()),
            score: resolved.representative.map(selector_score),
            source_order: resolved.representative.map(|rule| rule.source_order),
            foreground_matched: resolved.foreground_matched,
            background_matched: resolved.background_matched,
            modifiers_matched: resolved.modifiers_matched,
            style: resolved.style,
        }
    }

    fn resolve_scope_stack<'a, S>(&'a self, scopes: &S) -> ScopeResolution<'a>
    where
        S: ThemeScopeStack + ?Sized,
    {
        let initial = ResolvedThemeStyle {
            style: self.default_style,
            ..ResolvedThemeStyle::default()
        };
        self.resolve_scope_levels(scopes, 0, initial, None)
    }

    /// Applies levels `start + 1..=scopes.len()` on top of `initial`, the
    /// resolution of the first `start` levels. Selectors only inspect the
    /// matched level and its ancestors, so a prefix resolves independently of
    /// deeper levels. A resumed resolution has no representative for the
    /// skipped levels; only diagnostics read it, and they start at zero.
    /// `levels` receives the packed state after each applied level.
    fn resolve_scope_levels<'a, S>(
        &'a self,
        scopes: &S,
        start: usize,
        initial: ResolvedThemeStyle,
        mut levels: Option<&mut Vec<u64>>,
    ) -> ScopeResolution<'a>
    where
        S: ThemeScopeStack + ?Sized,
    {
        // vscode-textmate applies theme attributes every time a scope is
        // pushed, merging only properties set by the new scope into the
        // attributes inherited from its parent. Resolving only the innermost
        // scope incorrectly turns punctuation nested in support.function back
        // to the editor default, which was the remaining LaTeX discrepancy.
        let mut style = initial.style;
        let mut representative: Option<&CompiledThemeRule> = None;
        let mut foreground_matched = initial.foreground_matched;
        let mut background_matched = initial.background_matched;
        let mut modifiers_matched = initial.modifiers_matched;
        for depth in start + 1..=scopes.len() {
            let Some(scope) = scopes.scope_name(depth - 1) else {
                continue;
            };
            let head = scope.split('.').next().unwrap_or(scope);
            let mut foreground = None;
            let mut background = None;
            let mut modifiers = None;
            let mut level_representative: Option<&CompiledThemeRule> = None;
            for rule_index in self.candidates_by_head.get(head).into_iter().flatten() {
                let rule = &self.rules[*rule_index];
                if !rule.matches(scopes, depth) {
                    continue;
                }
                if level_representative
                    .is_none_or(|current| compare_specificity(rule, current).is_gt())
                {
                    level_representative = Some(rule);
                }
                update_property(&mut foreground, rule, rule.foreground);
                update_property(&mut background, rule, rule.background);
                update_property(&mut modifiers, rule, rule.modifiers);
            }
            if let Some((_, foreground)) = foreground {
                style.foreground = Some(foreground);
                foreground_matched = true;
            }
            if let Some((_, background)) = background {
                style.background = Some(background);
                background_matched = true;
            }
            if let Some((_, modifiers)) = modifiers {
                style.modifiers = modifiers;
                modifiers_matched = true;
            }
            if level_representative.is_some() {
                representative = level_representative;
            }
            if let Some(levels) = levels.as_deref_mut() {
                levels.push(pack_style(ResolvedThemeStyle {
                    foreground_matched,
                    background_matched,
                    modifiers_matched,
                    style,
                }));
            }
        }
        ScopeResolution {
            representative,
            foreground_matched,
            background_matched,
            modifiers_matched,
            style,
        }
    }
}

fn compile_rule(
    selector: &str,
    foreground: Option<RgbColor>,
    background: Option<RgbColor>,
    modifiers: Option<FontModifiers>,
    source_order: usize,
) -> Result<CompiledThemeRule, ThemeError> {
    let mut parts = selector.split_whitespace().collect::<Vec<_>>();
    let target = parts
        .pop()
        .ok_or_else(|| ThemeError::rule(format!("empty theme selector at rule {source_order}")))?;
    validate_scope_pattern(target, source_order)?;
    for parent in &parts {
        if *parent != ">" {
            validate_scope_pattern(parent, source_order)?;
        }
    }
    parts.reverse();
    Ok(CompiledThemeRule {
        selector_text: selector.to_owned(),
        target: target.to_owned(),
        parents: parts.into_iter().map(str::to_owned).collect(),
        foreground,
        background,
        modifiers,
        source_order,
    })
}

fn selector_head(target: &str) -> &str {
    target.split('.').next().unwrap_or(target)
}

#[cfg(any(feature = "diagnostics", test))]
fn selector_score(rule: &CompiledThemeRule) -> ThemeSelectorScore {
    let parent_lengths = rule
        .parents
        .iter()
        .filter(|scope| scope.as_str() != ">")
        .map(String::len)
        .collect::<Vec<_>>();
    ThemeSelectorScore {
        target_depth: dot_depth(&rule.target),
        parent_count: parent_lengths.len(),
        parent_lengths,
        source_order: rule.source_order,
    }
}

/// Levels a style-cache miss applies directly before consulting the
/// resolution cursor.
const DIRECT_RESOLUTION_LEVELS: usize = 8;

fn next_theme_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, AtomicOrdering::Relaxed)
}

fn pack_style(resolved: ResolvedThemeStyle) -> u64 {
    fn color(color: Option<RgbColor>) -> u64 {
        color.map_or(0, |color| {
            (1 << 24)
                | (u64::from(color.red) << 16)
                | (u64::from(color.green) << 8)
                | u64::from(color.blue)
        })
    }
    let style = resolved.style;
    color(style.foreground)
        | (color(style.background) << 25)
        | (u64::from(style.modifiers.0) << 50)
        | (u64::from(resolved.foreground_matched) << 58)
        | (u64::from(resolved.background_matched) << 59)
        | (u64::from(resolved.modifiers_matched) << 60)
}

fn unpack_style(packed: u64) -> ResolvedThemeStyle {
    fn color(packed: u64) -> Option<RgbColor> {
        (packed & (1 << 24) != 0).then_some(RgbColor {
            red: ((packed >> 16) & 0xff) as u8,
            green: ((packed >> 8) & 0xff) as u8,
            blue: (packed & 0xff) as u8,
        })
    }
    ResolvedThemeStyle {
        foreground_matched: packed & (1 << 58) != 0,
        background_matched: packed & (1 << 59) != 0,
        modifiers_matched: packed & (1 << 60) != 0,
        style: Style {
            foreground: color(packed & 0x1ff_ffff),
            background: color((packed >> 25) & 0x1ff_ffff),
            modifiers: FontModifiers(((packed >> 50) & 0xff) as u8),
        },
    }
}

impl CompiledThemeRule {
    fn matches<S>(&self, stack: &S, depth: usize) -> bool
    where
        S: ThemeScopeStack + ?Sized,
    {
        let Some(inner) = depth
            .checked_sub(1)
            .and_then(|index| stack.scope_name(index))
        else {
            return false;
        };
        if !scope_matches(inner, &self.target) {
            return false;
        }
        let mut ancestor_index = depth - 1;
        let mut parent_index = 0;
        while parent_index < self.parents.len() {
            let mut direct = false;
            let mut pattern = self.parents[parent_index].as_str();
            if pattern == ">" {
                parent_index += 1;
                let Some(next) = self.parents.get(parent_index) else {
                    return false;
                };
                pattern = next;
                direct = true;
            }
            let mut found = false;
            while ancestor_index > 0 {
                ancestor_index -= 1;
                if stack
                    .scope_name(ancestor_index)
                    .is_some_and(|scope| scope_matches(scope, pattern))
                {
                    found = true;
                    break;
                }
                if direct {
                    return false;
                }
            }
            if !found {
                return false;
            }
            parent_index += 1;
        }
        true
    }
}

fn update_property<'a, T: Copy>(
    current: &mut Option<(&'a CompiledThemeRule, T)>,
    candidate: &'a CompiledThemeRule,
    value: Option<T>,
) {
    let Some(value) = value else { return };
    if current
        .as_ref()
        .is_none_or(|(rule, _)| compare_specificity(candidate, rule).is_gt())
    {
        *current = Some((candidate, value));
    }
}

fn compare_specificity(a: &CompiledThemeRule, b: &CompiledThemeRule) -> Ordering {
    let target = dot_depth(&a.target).cmp(&dot_depth(&b.target));
    if target != Ordering::Equal {
        return target;
    }
    let a_parents = a.parents.iter().filter(|scope| scope.as_str() != ">");
    let b_parents = b.parents.iter().filter(|scope| scope.as_str() != ">");
    for (a_parent, b_parent) in a_parents.clone().zip(b_parents.clone()) {
        let ordering = a_parent.len().cmp(&b_parent.len());
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    let parents = a_parents.count().cmp(&b_parents.count());
    if parents != Ordering::Equal {
        return parents;
    }
    a.source_order.cmp(&b.source_order)
}

fn dot_depth(scope: &str) -> usize {
    scope.bytes().filter(|byte| *byte == b'.').count() + 1
}

fn scope_matches(scope: &str, pattern: &str) -> bool {
    scope == pattern
        || scope
            .strip_prefix(pattern)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

fn validate_scope_pattern(pattern: &str, source_order: usize) -> Result<(), ThemeError> {
    if pattern.is_empty()
        || pattern.starts_with('.')
        || pattern.ends_with('.')
        || pattern.contains("..")
        || !pattern.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':' | b'.' | b'*')
        })
    {
        return Err(ThemeError::rule(format!(
            "unsupported TextMate selector `{pattern}` at rule {source_order}"
        )));
    }
    Ok(())
}

fn parse_modifiers(value: &str) -> Result<FontModifiers, ThemeError> {
    let mut modifiers = FontModifiers::empty();
    for modifier in value.split_whitespace() {
        match modifier {
            // VS Code themes use `normal` to explicitly clear inherited styles.
            "normal" | "regular" => {}
            "bold" => modifiers.insert(FontModifiers::BOLD),
            "italic" => modifiers.insert(FontModifiers::ITALIC),
            "underline" => modifiers.insert(FontModifiers::UNDERLINED),
            "strikethrough" => modifiers.insert(FontModifiers::CROSSED_OUT),
            unsupported => {
                return Err(ThemeError::rule(format!(
                    "unsupported TextMate fontStyle `{unsupported}`"
                )));
            }
        }
    }
    Ok(modifiers)
}

fn parse_optional_color(
    value: Option<&str>,
    background: Option<RgbColor>,
) -> Result<Option<RgbColor>, ThemeError> {
    value
        .map(|value| parse_color(value, background))
        .transpose()
}

fn parse_optional_syntax_rule_color(value: Option<&str>) -> Result<Option<RgbColor>, ThemeError> {
    // User rules have no single background to composite against: their tokens
    // can be rendered over theme, diff, or inline-diff backgrounds. Preserve
    // the historical behavior of accepting alpha forms and using their RGB
    // channels rather than rejecting an existing configuration.
    value
        .map(|value| parse_rgba_color(value).map(|(color, _)| color))
        .transpose()
}

fn parse_editor_background(value: &str) -> Result<RgbColor, ThemeError> {
    let (color, alpha) = parse_rgba_color(value)?;
    if alpha != u8::MAX {
        return Err(ThemeError::color(
            value,
            format!("TextMate editor.background must be opaque, got `{value}`"),
        ));
    }
    Ok(color)
}

fn parse_color(value: &str, background: Option<RgbColor>) -> Result<RgbColor, ThemeError> {
    let (color, alpha) = parse_rgba_color(value)?;
    if alpha == u8::MAX {
        return Ok(color);
    }
    let background = background.ok_or_else(|| {
        ThemeError::color(
            value,
            format!("translucent TextMate color `{value}` requires an opaque editor.background"),
        )
    })?;
    let composite = |foreground: u8, background: u8| {
        let alpha = u32::from(alpha);
        ((u32::from(foreground) * alpha
            + u32::from(background) * (u32::from(u8::MAX) - alpha)
            + 127)
            / u32::from(u8::MAX)) as u8
    };
    Ok(RgbColor {
        red: composite(color.red, background.red),
        green: composite(color.green, background.green),
        blue: composite(color.blue, background.blue),
    })
}

fn parse_rgba_color(value: &str) -> Result<(RgbColor, u8), ThemeError> {
    let invalid = || ThemeError::color(value, format!("unsupported TextMate color `{value}`"));
    let hex = value.strip_prefix('#').ok_or_else(invalid)?;
    if !hex.is_ascii() {
        return Err(invalid());
    }
    let byte = |start| u8::from_str_radix(&hex[start..start + 2], 16).map_err(|_| invalid());
    let nibble = |index| {
        u8::from_str_radix(&hex[index..index + 1], 16)
            .map(|value| value * 0x11)
            .map_err(|_| invalid())
    };
    let (red, green, blue, alpha) = match hex.len() {
        3 => (nibble(0)?, nibble(1)?, nibble(2)?, u8::MAX),
        4 => (nibble(0)?, nibble(1)?, nibble(2)?, nibble(3)?),
        6 => (byte(0)?, byte(2)?, byte(4)?, u8::MAX),
        8 => (byte(0)?, byte(2)?, byte(4)?, byte(6)?),
        _ => return Err(invalid()),
    };
    Ok((RgbColor { red, green, blue }, alpha))
}

#[cfg(feature = "bundled-themes")]
macro_rules! vendored_theme {
    ($function:ident, $file:literal) => {
        pub fn $function() -> &'static TextMateTheme {
            static THEME: OnceLock<TextMateTheme> = OnceLock::new();
            THEME.get_or_init(|| {
                TextMateTheme::from_json(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/assets/themes/",
                    $file
                )))
                .unwrap_or_else(|error| panic!("vendored theme {} is invalid: {error}", $file))
            })
        }
    };
}

#[cfg(feature = "bundled-themes")]
vendored_theme!(github_dark, "github-dark.json");
#[cfg(feature = "bundled-themes")]
vendored_theme!(github_dark_high_contrast, "github-dark-high-contrast.json");
#[cfg(feature = "bundled-themes")]
vendored_theme!(github_light, "github-light.json");
#[cfg(feature = "bundled-themes")]
vendored_theme!(
    github_light_high_contrast,
    "github-light-high-contrast.json"
);

#[cfg(feature = "bundled-themes")]
fn builtin_theme(theme: BuiltinTextMateTheme) -> &'static TextMateTheme {
    match theme {
        BuiltinTextMateTheme::Dark => github_dark(),
        BuiltinTextMateTheme::DarkHighContrast => github_dark_high_contrast(),
        BuiltinTextMateTheme::Light => github_light(),
        BuiltinTextMateTheme::LightHighContrast => github_light_high_contrast(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn official_theme_loads() {
        let theme = github_dark_high_contrast();
        assert_eq!(theme.name(), "GitHub Dark High Contrast");
        assert_eq!(theme.rules.len(), 87);
    }

    #[test]
    fn every_named_builtin_theme_loads() {
        for theme in BuiltinTextMateTheme::all() {
            let theme = theme.get();
            assert!(!theme.name().is_empty());
            assert!(
                !theme.rules.is_empty(),
                "{} has no token rules",
                theme.name()
            );
        }
    }

    #[test]
    fn translucent_theme_colors_are_composited_over_editor_background() {
        let theme = TextMateTheme::from_json(
            r##"{
                "colors": {
                    "editor.background": "#102030",
                    "editor.foreground": "#ffffff80",
                    "editor.lineHighlightBackground": "#fff8"
                },
                "tokenColors": [{
                    "scope": "markup.raw",
                    "settings": { "background": "#f000" }
                }]
            }"##,
        )
        .unwrap();

        assert_eq!(
            theme.default_style().foreground,
            Some(RgbColor {
                red: 0x88,
                green: 0x90,
                blue: 0x98,
            })
        );
        assert_eq!(
            theme.color("editor.lineHighlightBackground"),
            Some(RgbColor {
                red: 0x8f,
                green: 0x97,
                blue: 0x9e,
            })
        );
        let (table, stack) = HighlightScopeTable::from_scope_names(&["markup.raw"]);
        assert_eq!(
            theme.resolve(&table, stack).background,
            Some(RgbColor {
                red: 0x10,
                green: 0x20,
                blue: 0x30,
            })
        );
    }

    #[test]
    fn scope_prefix_requires_a_dot_boundary() {
        assert!(scope_matches("support.function", "support"));
        assert!(!scope_matches("supportive.function", "support"));
    }

    #[test]
    fn reset_font_styles_are_supported() {
        assert_eq!(parse_modifiers("").unwrap(), FontModifiers::empty());
        assert_eq!(parse_modifiers("normal").unwrap(), FontModifiers::empty());
        assert_eq!(parse_modifiers("regular").unwrap(), FontModifiers::empty());
    }

    #[test]
    fn cached_style_encoding_round_trips() {
        let style = ResolvedThemeStyle {
            foreground_matched: true,
            background_matched: false,
            modifiers_matched: true,
            style: Style {
                foreground: Some(RgbColor {
                    red: 1,
                    green: 2,
                    blue: 3,
                }),
                background: Some(RgbColor {
                    red: 0xfd,
                    green: 0xfe,
                    blue: 0xff,
                }),
                modifiers: FontModifiers(FontModifiers::BOLD.0 | FontModifiers::CROSSED_OUT.0),
            },
        };
        assert_eq!(unpack_style(pack_style(style)), style);
    }

    #[test]
    fn render_cache_keeps_base_theme_and_scope_override_matches() {
        let base = TextMateTheme::from_json(
            r##"{"tokenColors":[{"scope":"entity.name","settings":{"foreground":"#123456"}}]}"##,
        )
        .unwrap();
        let overrides = TextMateTheme::from_rules(&[ThemeRule {
            scope: "entity.name".to_owned(),
            font_style: Some(String::new()),
            ..ThemeRule::default()
        }])
        .unwrap();
        let (table, stack) =
            HighlightScopeTable::from_scope_names(&["source.test", "entity.name.test"]);

        let base_match = base.resolve_style(&table, stack);
        let override_match = overrides.resolve_style(&table, stack);
        assert!(base_match.foreground_matched);
        assert!(!base_match.modifiers_matched);
        assert!(!override_match.foreground_matched);
        assert!(override_match.modifiers_matched);

        let (_, cached_base) = table.cached_style(base.generation, stack);
        let (_, cached_override) = table.cached_style(overrides.generation, stack);
        assert_eq!(cached_base.map(unpack_style), Some(base_match));
        assert_eq!(cached_override.map(unpack_style), Some(override_match));
    }

    #[test]
    fn shared_scope_table_cache_is_correct_across_concurrent_themes() {
        let red = Arc::new(
            TextMateTheme::from_json(
                r##"{"tokenColors":[{"scope":"entity.name","settings":{"foreground":"#ff0000"}}]}"##,
            )
            .unwrap(),
        );
        let blue = Arc::new(
            TextMateTheme::from_json(
                r##"{"tokenColors":[{"scope":"entity.name","settings":{"foreground":"#0000ff"}}]}"##,
            )
            .unwrap(),
        );
        let green = Arc::new(
            TextMateTheme::from_json(
                r##"{"tokenColors":[{"scope":"entity.name","settings":{"foreground":"#00ff00"}}]}"##,
            )
            .unwrap(),
        );
        let (table, stack) =
            HighlightScopeTable::from_scope_names(&["source.test", "entity.name.test"]);
        let table = Arc::new(table);

        std::thread::scope(|threads| {
            let start = Arc::new(std::sync::Barrier::new(6));
            for (theme, expected) in [
                (
                    red,
                    RgbColor {
                        red: 0xff,
                        green: 0,
                        blue: 0,
                    },
                ),
                (
                    blue,
                    RgbColor {
                        red: 0,
                        green: 0,
                        blue: 0xff,
                    },
                ),
                (
                    green,
                    RgbColor {
                        red: 0,
                        green: 0xff,
                        blue: 0,
                    },
                ),
            ] {
                for _ in 0..2 {
                    let theme = Arc::clone(&theme);
                    let table = Arc::clone(&table);
                    let start = Arc::clone(&start);
                    threads.spawn(move || {
                        start.wait();
                        for _ in 0..2_000 {
                            assert_eq!(theme.resolve(&table, stack).foreground, Some(expected));
                        }
                    });
                }
            }
        });
    }

    #[test]
    fn official_theme_distinguishes_lossy_coarse_classes() {
        let theme = github_dark_high_contrast();
        let resolve = |scopes: &[&str]| {
            let (table, stack) = HighlightScopeTable::from_scope_names(scopes);
            theme.resolve(&table, stack)
        };
        assert_eq!(
            resolve(&["text.tex.latex", "support.function.general.tex"]).foreground,
            Some(RgbColor {
                red: 0x91,
                green: 0xcb,
                blue: 0xff,
            })
        );
        assert_eq!(
            resolve(&["source.test", "entity.name.function"]).foreground,
            Some(RgbColor {
                red: 0xdb,
                green: 0xb7,
                blue: 0xff,
            })
        );
        assert_eq!(
            resolve(&["text.tex.latex", "constant.character.math.tex"]).foreground,
            Some(RgbColor {
                red: 0xff,
                green: 0x94,
                blue: 0x92,
            })
        );
    }

    #[test]
    fn shared_scope_name_resolution_matches_table_resolution() {
        let theme = github_dark_high_contrast();
        for scopes in [
            &[
                "text.tex.latex",
                "support.function.be.latex",
                "punctuation.definition.function.latex",
            ][..],
            &["source.test", "string.quoted", "variable.custom"][..],
            &["text.html.markdown", "markup.bold.markdown"][..],
        ] {
            let (table, stack) = HighlightScopeTable::from_scope_names(scopes);
            let shared = scopes
                .iter()
                .map(|scope| Arc::<str>::from(*scope))
                .collect::<Vec<_>>();
            assert_eq!(
                theme.resolve_shared_scope_names(&shared),
                theme.resolve(&table, stack)
            );
        }
    }

    #[test]
    fn nested_unmatched_scope_inherits_parent_theme_attributes() {
        let theme = github_dark_high_contrast();
        let (table, stack) = HighlightScopeTable::from_scope_names(&[
            "text.tex.latex",
            "support.function.be.latex",
            "punctuation.definition.function.latex",
        ]);
        assert_eq!(
            theme.resolve(&table, stack).foreground,
            Some(RgbColor {
                red: 0x91,
                green: 0xcb,
                blue: 0xff,
            })
        );
    }

    #[test]
    fn parent_selectors_and_font_modifiers_resolve() {
        let theme = github_dark_high_contrast();
        let (table, stack) =
            HighlightScopeTable::from_scope_names(&["text.html.markdown", "markup.bold.markdown"]);
        assert!(
            theme
                .resolve(&table, stack)
                .modifiers
                .contains(FontModifiers::BOLD)
        );

        let (table, stack) = HighlightScopeTable::from_scope_names(&[
            "source.test",
            "string.quoted",
            "variable.custom",
        ]);
        assert_eq!(
            theme.resolve(&table, stack).foreground,
            Some(RgbColor {
                red: 0x91,
                green: 0xcb,
                blue: 0xff,
            })
        );
    }

    #[test]
    fn nonopaque_user_syntax_rule_colors_preserve_their_rgb_channels() {
        let theme = TextMateTheme::from_rules(&[ThemeRule {
            scope: "constant.numeric".to_owned(),
            foreground: Some("#ff000080".to_owned()),
            background: Some("#0f08".to_owned()),
            ..ThemeRule::default()
        }])
        .unwrap();
        let (table, stack) = HighlightScopeTable::from_scope_names(&["constant.numeric"]);

        assert_eq!(
            theme.resolve(&table, stack),
            Style {
                foreground: Some(RgbColor {
                    red: 0xff,
                    green: 0,
                    blue: 0,
                }),
                background: Some(RgbColor {
                    red: 0,
                    green: 0xff,
                    blue: 0,
                }),
                modifiers: FontModifiers::empty(),
            }
        );
    }

    #[test]
    fn user_syntax_rules_use_the_theme_selector_engine() {
        let theme = TextMateTheme::from_rules(&[
            ThemeRule {
                scope: "source.test support.function".to_owned(),
                foreground: Some("#123456".to_owned()),
                font_style: Some("bold italic".to_owned()),
                ..ThemeRule::default()
            },
            ThemeRule {
                scope: "support.function.deep".to_owned(),
                font_style: Some(String::new()),
                ..ThemeRule::default()
            },
        ])
        .unwrap();
        let (table, stack) = HighlightScopeTable::from_scope_names(&[
            "source.test",
            "meta.middle",
            "support.function.deep",
        ]);
        let matched = theme.resolve_with_match(&table, stack);
        assert_eq!(matched.selector, Some("support.function.deep"));
        assert!(matched.foreground_matched);
        assert!(matched.modifiers_matched);
        assert_eq!(matched.style.modifiers, FontModifiers::empty());
        assert_eq!(
            matched.style.foreground,
            Some(RgbColor {
                red: 0x12,
                green: 0x34,
                blue: 0x56
            })
        );
        assert_eq!(
            matched.score.as_ref().map(|score| score.target_depth),
            Some(3)
        );
    }
}
