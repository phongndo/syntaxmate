//! TextMate color-theme parsing and selector resolution.
//!
//! This is deliberately independent of the tokenizer: a theme can be changed
//! while reusing the immutable scope table in [`crate::HighlightedLine`].
//!
//! Loading and matching follow vscode-textmate 9.3.2 (`theme.ts`). Rules are
//! inserted into a trie of dot-separated scope segments, and each pushed scope
//! takes the properties of the single most specific rule whose parent scopes
//! match. Properties that rule leaves unset are inherited from the enclosing
//! scope.

use crate::ThemeError;

use std::sync::Arc;
use std::{cell::Cell, cmp::Ordering, collections::HashMap};

#[cfg(feature = "bundled-themes")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::engine::hashing::{FastMap, fast_map};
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
    representative: Option<&'a ThemeSelector>,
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
    /// Every non-default selector in theme order, for diagnostics.
    selectors: Vec<ThemeSelector>,
    trie: ThemeTrie,
}

/// One compiled selector from a theme rule.
#[derive(Debug, Clone, PartialEq, Eq)]
// Only selector diagnostics read the fields.
#[cfg_attr(not(any(feature = "diagnostics", test)), allow(dead_code))]
struct ThemeSelector {
    text: Box<str>,
    /// Trie depth of the target, vscode-textmate's `scopeDepth`.
    target_depth: usize,
    /// Index into [`ThemeTrie::parent_lists`], if the selector has parents.
    parents: Option<usize>,
    source_order: usize,
}

/// vscode-textmate's `ThemeTrieElement` tree, stored without its per-child
/// copies of inherited rules.
///
/// vscode-textmate clones a node's main rule and parent-scoped rules into
/// every new child. A clone that the child never overwrites keeps its scope
/// depth and position, so it is equivalent to looking the rule up on the
/// ancestor that last wrote it. Matching therefore walks from the deepest
/// node towards the root, which keeps loading linear in the theme size.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ThemeTrie {
    nodes: Vec<TrieNode>,
    parent_lists: Vec<ParentList>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrieNode {
    parent: usize,
    depth: usize,
    /// Child nodes by scope segment.
    children: HashMap<Box<str>, usize>,
    /// The main rule as vscode-textmate holds it on this node, including
    /// properties inherited from ancestors.
    main: TrieRule,
    /// Parent-scoped rules last written on this node, in match order.
    rules: Vec<TrieRule>,
}

/// vscode-textmate's `ThemeTrieElementRule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrieRule {
    /// Depth of the node that last wrote the rule.
    scope_depth: usize,
    /// Position in vscode-textmate's per-node rule array, which breaks ties
    /// between equally specific rules.
    order: usize,
    /// Index into [`ThemeTrie::parent_lists`]; `NO_PARENTS` for a main rule.
    parents: usize,
    props: RuleProps,
    /// The selector that last wrote the rule, for diagnostics.
    origin: Option<usize>,
}

/// Interned parent scopes, nearest first, as vscode-textmate stores them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParentList {
    scopes: Box<[Box<str>]>,
    /// JavaScript string lengths (UTF-16 code units), used for ranking.
    lengths: Box<[usize]>,
    /// Whether a scope has a character from U+E000; see [`js_strcmp`].
    high: bool,
}

/// Rule properties; `None` is vscode-textmate's "not set".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RuleProps {
    foreground: Option<RgbColor>,
    background: Option<RgbColor>,
    modifiers: Option<FontModifiers>,
}

impl RuleProps {
    /// vscode-textmate's `acceptOverwrite`: properties set by `other` win.
    fn overwrite(&mut self, other: Self) {
        self.foreground = other.foreground.or(self.foreground);
        self.background = other.background.or(self.background);
        self.modifiers = other.modifiers.or(self.modifiers);
    }
}

const ROOT: usize = 0;
const NO_NODE: usize = usize::MAX;
const NO_PARENTS: usize = usize::MAX;

/// vscode-textmate's `ParsedThemeRule`.
struct ParsedRule {
    scope: Box<str>,
    /// Whether `scope` has a character from U+E000; see [`js_strcmp`].
    high: bool,
    parents: Option<usize>,
    index: usize,
    props: RuleProps,
    selector: Option<usize>,
}

/// Collects parsed rules and interned parent scope lists before the trie is built.
#[derive(Default)]
struct ThemeBuilder {
    rules: Vec<ParsedRule>,
    selectors: Vec<ThemeSelector>,
    parent_lists: Vec<ParentList>,
    parent_ids: HashMap<Box<[Box<str>]>, usize>,
}

impl ThemeBuilder {
    /// Adds a selector already split on spaces, outermost scope first. An
    /// empty selector is a default rule.
    fn add_selector(&mut self, text: &str, segments: &[&str], index: usize, props: RuleProps) {
        let Some((target, parents)) = segments.split_last() else {
            return;
        };
        if target.is_empty() && parents.is_empty() {
            self.rules.push(ParsedRule {
                scope: Box::from(""),
                high: false,
                parents: None,
                index,
                props,
                selector: None,
            });
            return;
        }
        let parents = (!parents.is_empty()).then(|| self.intern_parents(parents));
        let selector = self.selectors.len();
        self.selectors.push(ThemeSelector {
            text: Box::from(text),
            target_depth: trie_depth(target),
            parents,
            source_order: index,
        });
        self.rules.push(ParsedRule {
            scope: Box::from(*target),
            high: has_high_char(target),
            parents,
            index,
            props,
            selector: Some(selector),
        });
    }

    fn intern_parents(&mut self, outermost_first: &[&str]) -> usize {
        let scopes = outermost_first
            .iter()
            .rev()
            .map(|scope| Box::from(*scope))
            .collect::<Box<[Box<str>]>>();
        if let Some(&id) = self.parent_ids.get(&scopes) {
            return id;
        }
        let id = self.parent_lists.len();
        self.parent_lists.push(ParentList {
            lengths: scopes
                .iter()
                .map(|scope| scope.encode_utf16().count())
                .collect(),
            high: scopes.iter().any(|scope| has_high_char(scope)),
            scopes: scopes.clone(),
        });
        self.parent_ids.insert(scopes, id);
        id
    }

    /// vscode-textmate's `resolveParsedThemeRules` and trie insertion.
    ///
    /// vscode-textmate sorts the rules by scope, then parent scopes, then
    /// position, and inserts them in that order, cloning a parent when it
    /// first creates a child. A scope sorts before every scope it is a prefix
    /// of, so a node has all of its own rules before any child exists, and
    /// each child starts from its parent's final state. Building the nodes
    /// first and then visiting them parents first, applying each node's own
    /// rules in sorted order, gives the same trie while comparing only rules
    /// that share a node.
    fn finish(
        self,
        name: String,
        colors: HashMap<String, RgbColor>,
        defaults: Style,
    ) -> TextMateTheme {
        let lists = &self.parent_lists;
        let parents = |id: Option<usize>| id.map(|id| &lists[id]);
        let compare = |a: &ParsedRule, b: &ParsedRule| {
            compare_js_strings(&a.scope, &b.scope, a.high && b.high)
                .then_with(|| compare_parent_lists(parents(a.parents), parents(b.parents)))
                .then(a.index.cmp(&b.index))
        };
        let mut trie = ThemeTrie {
            nodes: vec![TrieNode::new(NO_NODE, 0)],
            parent_lists: Vec::new(),
        };
        let mut default_rules = Vec::new();
        let mut placed = Vec::with_capacity(self.rules.len());
        for rule in &self.rules {
            if rule.scope.is_empty() {
                default_rules.push(rule);
            } else {
                placed.push((trie.node(&rule.scope), rule));
            }
        }
        default_rules.sort_by(|a, b| compare(a, b));
        let mut default_style = defaults;
        for rule in default_rules {
            if let Some(foreground) = rule.props.foreground {
                default_style.foreground = Some(foreground);
            }
            if let Some(background) = rule.props.background {
                default_style.background = Some(background);
            }
            if let Some(modifiers) = rule.props.modifiers {
                default_style.modifiers = modifiers;
            }
        }
        placed.sort_by(|(a_node, a), (b_node, b)| a_node.cmp(b_node).then_with(|| compare(a, b)));
        let mut placed = placed.into_iter().peekable();
        let mut written = fast_map();
        let mut next_order = 0;
        // A node is created after its parent, so index order visits parents
        // first.
        for node in 1..trie.nodes.len() {
            trie.nodes[node].main = trie.nodes[trie.nodes[node].parent].main;
            while let Some((_, rule)) = placed.next_if(|&(owner, _)| owner == node) {
                trie.insert(node, rule, &mut written, &mut next_order);
            }
        }
        trie.parent_lists = self.parent_lists;
        trie.sort_rules();
        TextMateTheme {
            name,
            generation: next_theme_generation(),
            colors,
            default_style,
            selectors: self.selectors,
            trie,
        }
    }
}

impl TrieRule {
    const fn unset_main(scope_depth: usize) -> Self {
        Self {
            scope_depth,
            order: 0,
            parents: NO_PARENTS,
            props: RuleProps {
                foreground: None,
                background: None,
                modifiers: None,
            },
            origin: None,
        }
    }

    /// vscode-textmate's `acceptOverwrite`.
    fn accept_overwrite(&mut self, scope_depth: usize, rule: &ParsedRule) {
        self.scope_depth = self.scope_depth.max(scope_depth);
        self.props.overwrite(rule.props);
        self.origin = rule.selector;
    }
}

impl TrieNode {
    fn new(parent: usize, depth: usize) -> Self {
        Self {
            parent,
            depth,
            children: HashMap::new(),
            main: TrieRule::unset_main(0),
            rules: Vec::new(),
        }
    }
}

impl ThemeTrie {
    /// Finds or creates the node for `scope`, one per dot-separated segment.
    fn node(&mut self, scope: &str) -> usize {
        let mut node = ROOT;
        let mut rest = scope;
        while !rest.is_empty() {
            let (head, tail) = rest.split_once('.').unwrap_or((rest, ""));
            node = match self.nodes[node].children.get(head) {
                Some(&child) => child,
                None => {
                    let child = self.nodes.len();
                    let created = TrieNode::new(node, self.nodes[node].depth + 1);
                    self.nodes[node].children.insert(Box::from(head), child);
                    self.nodes.push(created);
                    child
                }
            };
            rest = tail;
        }
        node
    }

    /// vscode-textmate's `ThemeTrieElement.insert` at `node`, whose ancestors
    /// already hold their final rules; see [`ThemeBuilder::finish`].
    fn insert(
        &mut self,
        node: usize,
        rule: &ParsedRule,
        written: &mut FastMap<(usize, usize), usize>,
        next_order: &mut usize,
    ) {
        let depth = self.nodes[node].depth;
        let Some(parents) = rule.parents else {
            self.nodes[node].main.accept_overwrite(depth, rule);
            return;
        };
        if let Some(&index) = written.get(&(node, parents)) {
            self.nodes[node].rules[index].accept_overwrite(depth, rule);
            return;
        }
        // The node's array holds a clone of the nearest ancestor's rule with
        // the same parent scopes, if any, in that rule's position.
        let mut ancestor = self.nodes[node].parent;
        let mut inherited = None;
        while ancestor != NO_NODE {
            if let Some(&index) = written.get(&(ancestor, parents)) {
                inherited = Some(self.nodes[ancestor].rules[index]);
                break;
            }
            ancestor = self.nodes[ancestor].parent;
        }
        let entry = match inherited {
            Some(mut entry) => {
                entry.accept_overwrite(depth, rule);
                entry
            }
            None => {
                // A new rule inherits unset properties from the main rule.
                let mut props = self.nodes[node].main.props;
                props.overwrite(rule.props);
                *next_order += 1;
                TrieRule {
                    scope_depth: depth,
                    order: *next_order,
                    parents,
                    props,
                    origin: rule.selector,
                }
            }
        };
        written.insert((node, parents), self.nodes[node].rules.len());
        self.nodes[node].rules.push(entry);
    }

    /// Orders each node's rules as vscode-textmate's stable sort by
    /// `_cmpBySpecificity` orders that node's array.
    fn sort_rules(&mut self) {
        let lists = &self.parent_lists;
        for node in &mut self.nodes {
            node.rules.sort_by_key(|rule| rule.order);
            merge_sort_by(&mut node.rules, &mut |a, b| {
                compare_specificity(&lists[a.parents], &lists[b.parents])
            });
        }
    }

    /// vscode-textmate's `ThemeTrieElement.match`: the deepest node reached
    /// by following the scope's dot-separated segments.
    fn find(&self, scope: &str) -> usize {
        let mut node = ROOT;
        let mut rest = scope;
        while !rest.is_empty() {
            let (head, tail) = rest.split_once('.').unwrap_or((rest, ""));
            match self.nodes[node].children.get(head) {
                Some(&child) => node = child,
                None => break,
            }
            rest = tail;
        }
        node
    }

    /// vscode-textmate's `Theme.match` for the scope at `index`: the first
    /// rule, in specificity order, whose parent scopes match the ancestors.
    ///
    /// Rules are ordered by scope depth first, and every rule on a node has
    /// that node's depth, so the walk visits nodes from deepest to shallowest.
    /// The main rule follows the rules of the node at its depth and always
    /// matches. An ancestor's rule that a deeper node overwrote has the same
    /// parent scopes as its replacement, which was tried first, so the stale
    /// copy can never be the first match.
    fn match_scope<S>(&self, stack: &S, index: usize, scope: &str) -> &TrieRule
    where
        S: ThemeScopeStack + ?Sized,
    {
        let deepest = self.find(scope);
        let main = &self.nodes[deepest].main;
        let mut node = &self.nodes[deepest];
        loop {
            for rule in &node.rules {
                if parents_match(stack, index, &self.parent_lists[rule.parents].scopes) {
                    return rule;
                }
            }
            if node.depth <= main.scope_depth || node.parent == NO_NODE {
                return main;
            }
            node = &self.nodes[node.parent];
        }
    }
}

/// vscode-textmate's `_scopePathMatchesParentScopes` for the ancestors of
/// the scope at `target`. Parents are nearest first; `>` requires the next
/// parent to be the immediate ancestor of the previous match.
fn parents_match<S>(stack: &S, target: usize, parents: &[Box<str>]) -> bool
where
    S: ThemeScopeStack + ?Sized,
{
    let mut next = target;
    let mut index = 0;
    while index < parents.len() {
        let mut pattern = &*parents[index];
        let direct = pattern == ">";
        if direct {
            index += 1;
            let Some(scope) = parents.get(index) else {
                return false;
            };
            pattern = scope;
        }
        loop {
            let Some(candidate) = next.checked_sub(1) else {
                return false;
            };
            next = candidate;
            if stack
                .scope_name(candidate)
                .is_some_and(|scope| scope_matches(scope, pattern))
            {
                break;
            }
            if direct {
                return false;
            }
        }
        index += 1;
    }
    true
}

/// vscode-textmate's `_cmpBySpecificity` for two rules of equal scope depth:
/// longer parent scopes first, compared nearest first and skipping one `>`
/// per step, then more parent scopes (including `>`) first.
fn compare_specificity(a: &ParentList, b: &ParentList) -> Ordering {
    let (mut i, mut j) = (0, 0);
    loop {
        if a.scopes.get(i).is_some_and(|scope| &**scope == ">") {
            i += 1;
        }
        if b.scopes.get(j).is_some_and(|scope| &**scope == ">") {
            j += 1;
        }
        if i >= a.scopes.len() || j >= b.scopes.len() {
            break;
        }
        let ordering = b.lengths[j].cmp(&a.lengths[i]);
        if ordering.is_ne() {
            return ordering;
        }
        i += 1;
        j += 1;
    }
    b.scopes.len().cmp(&a.scopes.len())
}

/// A stable merge sort. Unlike `slice::sort_by`, it accepts a comparison that
/// is not a total order, which `>` combinators can make `compare_specificity`.
fn merge_sort_by<T: Copy>(items: &mut [T], compare: &mut impl FnMut(&T, &T) -> Ordering) {
    if items.len() < 2 {
        return;
    }
    let middle = items.len() / 2;
    merge_sort_by(&mut items[..middle], compare);
    merge_sort_by(&mut items[middle..], compare);
    let mut merged = Vec::with_capacity(items.len());
    let (mut left, mut right) = (0, middle);
    while left < middle && right < items.len() {
        if compare(&items[right], &items[left]).is_lt() {
            merged.push(items[right]);
            right += 1;
        } else {
            merged.push(items[left]);
            left += 1;
        }
    }
    merged.extend_from_slice(&items[left..middle]);
    merged.extend_from_slice(&items[right..]);
    items.copy_from_slice(&merged);
}

/// JavaScript string comparison: UTF-16 code units.
///
/// UTF-8 byte order is code point order, which differs from UTF-16 order only
/// at the first differing character, so only that character is re-encoded.
fn js_strcmp(a: &str, b: &str) -> Ordering {
    let Some(index) = a.bytes().zip(b.bytes()).position(|(x, y)| x != y) else {
        return a.len().cmp(&b.len());
    };
    // The strings share every byte before `index`, so both have a character
    // boundary at `start`.
    let start = (0..=index)
        .rev()
        .find(|&start| a.is_char_boundary(start))
        .unwrap_or(0);
    let first_unit = |c: char| {
        let code = u32::from(c);
        if code >= 0x1_0000 {
            0xd800 + ((code - 0x1_0000) >> 10)
        } else {
            code
        }
    };
    match (a[start..].chars().next(), b[start..].chars().next()) {
        (Some(x), Some(y)) => first_unit(x).cmp(&first_unit(y)).then(x.cmp(&y)),
        _ => a.len().cmp(&b.len()),
    }
}

/// vscode-textmate's `strArrCmp`: no parents first, then fewer parents, then
/// the scopes in order.
fn compare_parent_lists(a: Option<&ParentList>, b: Option<&ParentList>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => a.scopes.len().cmp(&b.scopes.len()).then_with(|| {
            a.scopes
                .iter()
                .zip(&b.scopes)
                .map(|(x, y)| compare_js_strings(x, y, a.high && b.high))
                .find(|ordering| ordering.is_ne())
                .unwrap_or(Ordering::Equal)
        }),
    }
}

/// [`js_strcmp`], given whether both strings may have a character from
/// U+E000. UTF-8 byte order is code point order, which differs from UTF-16
/// order only between two such characters.
fn compare_js_strings(a: &str, b: &str, both_high: bool) -> Ordering {
    if both_high { js_strcmp(a, b) } else { a.cmp(b) }
}

fn has_high_char(value: &str) -> bool {
    // UTF-8 lead bytes from 0xEE start U+E000 and above.
    value.bytes().any(|byte| byte >= 0xee)
}

/// The trie depth vscode-textmate assigns to a selector target: one per
/// dot-separated segment, where a trailing dot adds none.
fn trie_depth(scope: &str) -> usize {
    let dots = scope.bytes().filter(|&byte| byte == b'.').count();
    dots + usize::from(!scope.is_empty() && !scope.ends_with('.'))
}

/// JavaScript `String.prototype.trim`: Unicode white space and line
/// terminators, including U+FEFF but not U+0085.
fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// JavaScript truthiness of a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Records the first problem lenient loading tolerated, when validating.
struct ThemeIssues {
    collect: bool,
    first: Option<ThemeError>,
}

impl ThemeIssues {
    fn active(&self) -> bool {
        self.collect && self.first.is_none()
    }

    fn report(&mut self, issue: impl FnOnce() -> ThemeError) {
        if self.active() {
            self.first = Some(issue());
        }
    }
}

/// A theme file read leniently, before its trie is built.
struct ParsedThemeJson {
    name: String,
    colors: HashMap<String, RgbColor>,
    default_style: Style,
    builder: ThemeBuilder,
}

/// The top level of a theme file: only the keys the loader reads, so that
/// workbench colors and unrelated sections are not built into JSON values.
/// Duplicate keys keep the last value, as `JSON.parse` does.
#[derive(Default)]
struct ThemeDocument {
    name: Option<Value>,
    colors: Option<WorkbenchColors>,
    token_colors: Option<Value>,
    settings: Option<Value>,
}

/// Workbench colors in document order, or `None` when `colors` is not an
/// object. `null` reads as no colors.
struct WorkbenchColors(Option<Vec<(String, Value)>>);

impl<'de> Deserialize<'de> for ThemeDocument {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocumentVisitor;

        impl<'de> Visitor<'de> for DocumentVisitor {
            type Value = ThemeDocument;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a TextMate theme object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut document = ThemeDocument::default();
                while let Some(key) = map.next_key::<DocumentKey>()? {
                    match key {
                        DocumentKey::Name => document.name = Some(map.next_value()?),
                        DocumentKey::Colors => document.colors = Some(map.next_value()?),
                        DocumentKey::TokenColors => document.token_colors = Some(map.next_value()?),
                        DocumentKey::Settings => document.settings = Some(map.next_value()?),
                        DocumentKey::Other => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(document)
            }
        }

        deserializer.deserialize_map(DocumentVisitor)
    }
}

enum DocumentKey {
    Name,
    Colors,
    TokenColors,
    Settings,
    Other,
}

impl<'de> Deserialize<'de> for DocumentKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;

        impl Visitor<'_> for KeyVisitor {
            type Value = DocumentKey;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a key")
            }

            fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
                Ok(match key {
                    "name" => DocumentKey::Name,
                    "colors" => DocumentKey::Colors,
                    "tokenColors" => DocumentKey::TokenColors,
                    "settings" => DocumentKey::Settings,
                    _ => DocumentKey::Other,
                })
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

impl<'de> Deserialize<'de> for WorkbenchColors {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ColorsVisitor;

        impl<'de> Visitor<'de> for ColorsVisitor {
            type Value = WorkbenchColors;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut colors = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(entry) = map.next_entry()? {
                    colors.push(entry);
                }
                Ok(WorkbenchColors(Some(colors)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(Some(Vec::new())))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(WorkbenchColors(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(WorkbenchColors(None))
            }
        }

        deserializer.deserialize_any(ColorsVisitor)
    }
}

/// Reads theme JSON as vscode-textmate's `parseTheme` reads `settings`: rules
/// without `settings` are skipped, and invalid colors and unknown font style
/// words are ignored. Only malformed JSON or a non-object theme fails.
fn parse_theme_json(json: &str, issues: &mut ThemeIssues) -> Result<ParsedThemeJson, ThemeError> {
    let theme: ThemeDocument = serde_json::from_str(json).map_err(ThemeError::json)?;
    let name = match theme.name {
        Some(Value::String(name)) => name,
        None | Some(Value::Null) => String::new(),
        Some(_) => {
            issues.report(|| ThemeError::rule("TextMate theme `name` is not a string".to_owned()));
            String::new()
        }
    };
    let workbench = theme.colors.map_or(Some(Vec::new()), |colors| colors.0);
    let workbench = workbench.unwrap_or_else(|| {
        issues.report(|| ThemeError::rule("TextMate theme `colors` is not an object".to_owned()));
        Vec::new()
    });
    // Duplicate keys keep the last value, as `JSON.parse` does.
    let last = |key: &str| {
        workbench
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    };
    let editor_background = last("editor.background").and_then(|value| {
        let parsed = match value.as_str() {
            Some(text) => parse_editor_background(text),
            None => Err(non_string_color("editor.background", value)),
        };
        parsed.map_err(|error| issues.report(|| error)).ok()
    });
    let foreground = last("editor.foreground").and_then(|value| {
        let parsed = match value.as_str() {
            Some(text) => parse_color(text, editor_background),
            None => Err(non_string_color("editor.foreground", value)),
        };
        parsed.map_err(|error| issues.report(|| error)).ok()
    });
    let mut colors = HashMap::with_capacity(workbench.len());
    for (name, value) in workbench {
        // Workbench colors other than the editor defaults are optional, and
        // an unusable value leaves the color unset.
        match value
            .as_str()
            .and_then(|value| parse_color(value, editor_background).ok())
        {
            Some(color) => colors.insert(name, color),
            None => colors.remove(&name),
        };
    }
    let default_style = Style {
        foreground,
        background: editor_background,
        modifiers: FontModifiers::empty(),
    };
    // VS Code themes use `tokenColors`; tmTheme-style JSON uses `settings`.
    let present = |value: Option<Value>| value.filter(|value| !value.is_null());
    let rules = match (present(theme.token_colors), present(theme.settings)) {
        (Some(rules), settings) => {
            if settings.is_some() {
                issues.report(|| {
                    ThemeError::rule(
                        "TextMate theme has both `tokenColors` and `settings`; `settings` is ignored"
                            .to_owned(),
                    )
                });
            }
            Some(rules)
        }
        (None, settings) => settings,
    };
    let mut builder = ThemeBuilder::default();
    match rules {
        Some(Value::Array(rules)) => {
            for (index, rule) in rules.iter().enumerate() {
                parse_json_rule(index, rule, editor_background, &mut builder, issues);
            }
        }
        Some(_) => issues
            .report(|| ThemeError::rule("TextMate theme `tokenColors` is not an array".to_owned())),
        None => {}
    }
    Ok(ParsedThemeJson {
        name,
        colors,
        default_style,
        builder,
    })
}

fn parse_json_rule(
    index: usize,
    rule: &Value,
    editor_background: Option<RgbColor>,
    builder: &mut ThemeBuilder,
    issues: &mut ThemeIssues,
) {
    let Value::Object(rule) = rule else {
        issues.report(|| ThemeError::rule(format!("TextMate rule {index} is not an object")));
        return;
    };
    let Some(settings) = rule.get("settings").filter(|settings| is_truthy(settings)) else {
        issues.report(|| ThemeError::rule(format!("TextMate rule {index} has no settings")));
        return;
    };
    // vscode-textmate still inserts a rule whose settings are not an object;
    // it sets nothing but can outrank other rules.
    let settings = settings.as_object();
    if settings.is_none() {
        issues.report(|| {
            ThemeError::rule(format!("TextMate rule {index} settings are not an object"))
        });
    }
    let props = settings.map_or_else(RuleProps::default, |settings| RuleProps {
        foreground: rule_color(settings, "foreground", index, editor_background, issues),
        background: rule_color(settings, "background", index, editor_background, issues),
        modifiers: rule_font_style(settings, index, issues),
    });
    match rule.get("scope") {
        Some(Value::String(scope)) => {
            let list = scope.trim_matches(',');
            let several = list.contains(',');
            for selector in list.split(',') {
                add_json_selector(builder, selector, several, index, props, issues);
            }
        }
        Some(Value::Array(scopes)) => {
            if scopes.is_empty() {
                issues.report(|| {
                    ThemeError::rule(format!("TextMate rule {index} has an empty scope list"))
                });
            }
            for scope in scopes {
                let Some(selector) = scope.as_str() else {
                    issues.report(|| {
                        ThemeError::rule(format!(
                            "TextMate rule {index} has a scope that is not a string: {scope}"
                        ))
                    });
                    continue;
                };
                if selector.contains(',') {
                    issues.report(|| {
                        ThemeError::rule(format!(
                            "TextMate selector `{selector}` at rule {index} is one selector; \
                             commas only separate selectors in a scope string"
                        ))
                    });
                }
                add_json_selector(builder, selector, true, index, props, issues);
            }
        }
        // A rule without a usable scope sets the theme defaults.
        None | Some(Value::Null) => builder.add_selector("", &[""], index, props),
        Some(scope) => {
            issues.report(|| {
                ThemeError::rule(format!(
                    "TextMate rule {index} has a scope that is not a string or list: {scope}"
                ))
            });
            builder.add_selector("", &[""], index, props);
        }
    }
}

/// Adds one selector exactly as vscode-textmate splits it: trimmed, then
/// split on single spaces.
fn add_json_selector(
    builder: &mut ThemeBuilder,
    raw: &str,
    listed: bool,
    index: usize,
    props: RuleProps,
    issues: &mut ThemeIssues,
) {
    let selector = js_trim(raw);
    let segments = selector.split(' ').collect::<Vec<_>>();
    if issues.active() {
        check_json_selector(selector, &segments, listed, index, issues);
    }
    builder.add_selector(selector, &segments, index, props);
}

fn check_json_selector(
    selector: &str,
    segments: &[&str],
    listed: bool,
    index: usize,
    issues: &mut ThemeIssues,
) {
    if selector.is_empty() {
        if listed {
            issues.report(|| {
                ThemeError::rule(format!(
                    "empty TextMate selector at rule {index} sets the theme defaults"
                ))
            });
        }
        return;
    }
    for (position, segment) in segments.iter().enumerate() {
        if segment.is_empty() {
            issues.report(|| {
                ThemeError::rule(format!(
                    "TextMate selector `{selector}` at rule {index} has an empty component; \
                     separate scopes with one space"
                ))
            });
        } else if *segment == ">" {
            if position == 0 || position + 1 == segments.len() || segments[position - 1] == ">" {
                issues.report(|| {
                    ThemeError::rule(format!(
                        "misplaced child combinator in TextMate selector `{selector}` at rule {index}"
                    ))
                });
            }
        } else if let Err(error) = validate_scope_pattern(segment, index) {
            issues.report(|| error);
        }
    }
}

fn rule_color(
    settings: &Map<String, Value>,
    key: &str,
    index: usize,
    editor_background: Option<RgbColor>,
    issues: &mut ThemeIssues,
) -> Option<RgbColor> {
    let value = settings.get(key)?;
    let parsed = match value.as_str() {
        Some(text) => parse_color(text, editor_background),
        None => Err(non_string_color(key, value)),
    };
    parsed
        .map_err(|error| {
            issues.report(|| {
                let message = format!("{error} at rule {index}");
                ThemeError::new(error.kind().clone(), message)
            });
        })
        .ok()
}

/// vscode-textmate's font style parsing: any string sets the style, words are
/// separated by single spaces, and unknown words are ignored.
fn rule_font_style(
    settings: &Map<String, Value>,
    index: usize,
    issues: &mut ThemeIssues,
) -> Option<FontModifiers> {
    let value = settings.get("fontStyle")?;
    let Some(text) = value.as_str() else {
        issues.report(|| {
            ThemeError::rule(format!(
                "TextMate fontStyle at rule {index} is not a string: {value}"
            ))
        });
        return None;
    };
    let mut modifiers = FontModifiers::empty();
    for word in text.split(' ') {
        match word {
            "italic" => modifiers.insert(FontModifiers::ITALIC),
            "bold" => modifiers.insert(FontModifiers::BOLD),
            "underline" => modifiers.insert(FontModifiers::UNDERLINED),
            "strikethrough" => modifiers.insert(FontModifiers::CROSSED_OUT),
            // VS Code themes use `normal` and `regular` to clear inherited
            // styles; any string without a known word does that.
            "" | "normal" | "regular" => {}
            unsupported => issues.report(|| {
                ThemeError::rule(format!(
                    "unsupported TextMate fontStyle `{unsupported}` at rule {index}"
                ))
            }),
        }
    }
    Some(modifiers)
}

fn non_string_color(name: &str, value: &Value) -> ThemeError {
    let text = value.to_string();
    let message = format!("TextMate color `{name}` is not a string: {text}");
    ThemeError::color(&text, message)
}

/// A rule in a class-mode stylesheet; see [`TextMateTheme::rendering_rules`].
#[cfg(feature = "html")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderingRule {
    /// Scope patterns, outermost first; the last is the target.
    pub scopes: Vec<String>,
    pub foreground: RuleValue<RgbColor>,
    pub background: RuleValue<RgbColor>,
    pub modifiers: RuleValue<FontModifiers>,
}

/// One property of a [`RenderingRule`].
#[cfg(feature = "html")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleValue<T> {
    /// The rule does not mention the property.
    Unset,
    /// The rule takes the property from the enclosing scope.
    Inherit,
    Set(T),
}

impl TextMateTheme {
    /// Parses a VS Code or tmTheme-style JSON theme as leniently as
    /// vscode-textmate. Only malformed JSON or a non-object theme fails.
    pub fn from_json(json: &str) -> Result<Self, ThemeError> {
        let mut issues = ThemeIssues {
            collect: false,
            first: None,
        };
        let parsed = parse_theme_json(json, &mut issues)?;
        Ok(parsed
            .builder
            .finish(parsed.name, parsed.colors, parsed.default_style))
    }

    /// Returns the first problem that [`Self::from_json`] would tolerate.
    pub fn validate_json(json: &str) -> Result<(), ThemeError> {
        let mut issues = ThemeIssues {
            collect: true,
            first: None,
        };
        parse_theme_json(json, &mut issues)?;
        issues.first.map_or(Ok(()), Err)
    }

    /// Compiles post-theme user selector rules through the same matcher as
    /// built-in TextMate themes.
    pub fn from_rules(rules: &[ThemeRule]) -> Result<Self, ThemeError> {
        let mut builder = ThemeBuilder::default();
        for (source_order, rule) in rules.iter().enumerate() {
            let props = RuleProps {
                foreground: parse_optional_syntax_rule_color(rule.foreground.as_deref())?,
                background: parse_optional_syntax_rule_color(rule.background.as_deref())?,
                modifiers: rule
                    .font_style
                    .as_deref()
                    .map(parse_modifiers)
                    .transpose()?,
            };
            if props == RuleProps::default() {
                return Err(ThemeError::rule(format!(
                    "syntax rule {source_order} must set foreground, background, or font_style"
                )));
            }
            for selector in rule.scope.split(',').map(str::trim) {
                let segments = selector.split_whitespace().collect::<Vec<_>>();
                let Some((target, parents)) = segments.split_last() else {
                    return Err(ThemeError::rule(format!(
                        "empty syntax rule selector at rule {source_order}"
                    )));
                };
                validate_scope_pattern(target, source_order)?;
                for parent in parents {
                    if *parent != ">" {
                        validate_scope_pattern(parent, source_order)?;
                    }
                }
                builder.add_selector(selector, &segments, source_order, props);
            }
        }
        Ok(builder.finish(
            "user syntax rules".to_owned(),
            HashMap::new(),
            Style::default(),
        ))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn default_style(&self) -> Style {
        self.default_style
    }

    /// Stylesheet rules in ascending rank, so that CSS's later-wins cascade
    /// picks the rule vscode-textmate picks for each scope.
    ///
    /// Each trie node contributes its own main rule, then its parent-scoped
    /// rules from least to most specific, and nodes are ordered by depth.
    /// Rules carry the properties they hold in the trie, including inherited
    /// ones. A property a rule leaves unset is [`RuleValue::Inherit`] when a
    /// lower-ranked rule that can match the same scope sets it, so the
    /// cascade cannot take it from that rule.
    #[cfg(feature = "html")]
    pub(crate) fn rendering_rules(&self) -> Vec<RenderingRule> {
        const FOREGROUND: u8 = 1;
        const BACKGROUND: u8 = 2;
        const MODIFIERS: u8 = 4;
        fn value<T>(value: Option<T>, flag: u8, lower: u8) -> RuleValue<T> {
            match value {
                Some(value) => RuleValue::Set(value),
                None if lower & flag != 0 => RuleValue::Inherit,
                None => RuleValue::Unset,
            }
        }
        fn flag(set: bool, flag: u8) -> u8 {
            if set { flag } else { 0 }
        }
        let trie = &self.trie;
        let mut nodes = (1..trie.nodes.len()).collect::<Vec<_>>();
        nodes.sort_by_key(|&node| trie.nodes[node].depth);
        let mut segments = vec![""; trie.nodes.len()];
        for node in &trie.nodes {
            for (segment, &child) in &node.children {
                segments[child] = segment;
            }
        }
        // Only nodes that emit a rule need their dotted path, which a
        // selector targeting the node spelled out, so paths stay linear in the
        // theme size even for deep scopes.
        let path = |mut id: usize| {
            let mut parts = Vec::new();
            while id != ROOT {
                parts.push(segments[id]);
                id = trie.nodes[id].parent;
            }
            parts.reverse();
            parts.join(".")
        };
        let mut lower = vec![0_u8; trie.nodes.len()];
        let mut output = Vec::new();
        for id in nodes {
            let node = &trie.nodes[id];
            let mut set = lower[node.parent];
            let mut node_path = None;
            let own_main = (node.main.scope_depth == node.depth).then_some(&node.main);
            for rule in own_main.into_iter().chain(node.rules.iter().rev()) {
                let props = rule.props;
                let foreground = value(props.foreground, FOREGROUND, set);
                let background = value(props.background, BACKGROUND, set);
                let modifiers = value(props.modifiers, MODIFIERS, set);
                set |= flag(props.foreground.is_some(), FOREGROUND)
                    | flag(props.background.is_some(), BACKGROUND)
                    | flag(props.modifiers.is_some(), MODIFIERS);
                if foreground == RuleValue::Unset
                    && background == RuleValue::Unset
                    && modifiers == RuleValue::Unset
                {
                    continue;
                }
                let target: &String = node_path.get_or_insert_with(|| path(id));
                output.push(RenderingRule {
                    scopes: trie
                        .parent_lists
                        .get(rule.parents)
                        .into_iter()
                        .flat_map(|parents| parents.scopes.iter().rev())
                        .map(ToString::to_string)
                        .chain(std::iter::once(target.clone()))
                        .collect(),
                    foreground,
                    background,
                    modifiers,
                });
            }
            lower[id] = set;
        }
        output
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
            selector: resolved.representative.map(|selector| &*selector.text),
            score: resolved
                .representative
                .map(|selector| self.selector_score(selector)),
            source_order: resolved
                .representative
                .map(|selector| selector.source_order),
            foreground_matched: resolved.foreground_matched,
            background_matched: resolved.background_matched,
            modifiers_matched: resolved.modifiers_matched,
            style: resolved.style,
        }
    }

    #[cfg(any(feature = "diagnostics", test))]
    fn selector_score(&self, selector: &ThemeSelector) -> ThemeSelectorScore {
        let parent_lengths = selector
            .parents
            .map(|parents| &*self.trie.parent_lists[parents].scopes)
            .unwrap_or_default()
            .iter()
            .filter(|scope| &***scope != ">")
            .map(|scope| scope.len())
            .collect::<Vec<_>>();
        ThemeSelectorScore {
            target_depth: selector.target_depth,
            parent_count: parent_lengths.len(),
            parent_lengths,
            source_order: selector.source_order,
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
        // vscode-textmate matches the theme every time a scope is pushed and
        // merges only the properties the winning rule sets into the
        // attributes inherited from the enclosing scope.
        let mut style = initial.style;
        let mut representative = None;
        let mut foreground_matched = initial.foreground_matched;
        let mut background_matched = initial.background_matched;
        let mut modifiers_matched = initial.modifiers_matched;
        for index in start..scopes.len() {
            if let Some(scope) = scopes.scope_name(index) {
                let rule = self.trie.match_scope(scopes, index, scope);
                if let Some(foreground) = rule.props.foreground {
                    style.foreground = Some(foreground);
                    foreground_matched = true;
                }
                if let Some(background) = rule.props.background {
                    style.background = Some(background);
                    background_matched = true;
                }
                if let Some(modifiers) = rule.props.modifiers {
                    style.modifiers = modifiers;
                    modifiers_matched = true;
                }
                if let Some(origin) = rule.origin {
                    representative = Some(&self.selectors[origin]);
                }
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

/// vscode-textmate's `_matchesScope`: equal, or a prefix ending at a dot.
fn scope_matches(scope: &str, pattern: &str) -> bool {
    scope == pattern
        || scope
            .strip_prefix(pattern)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

/// Accepts the scope syntax real grammars use. `from_rules` rejects anything
/// else, and `validate_json` reports it.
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

/// Strict font style parsing for [`TextMateTheme::from_rules`].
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

/// vscode-textmate's `isValidHexColor` forms: `#rgb`, `#rgba`, `#rrggbb`, and
/// `#rrggbbaa`, with hexadecimal digits only.
fn parse_rgba_color(value: &str) -> Result<(RgbColor, u8), ThemeError> {
    let invalid = || ThemeError::color(value, format!("unsupported TextMate color `{value}`"));
    let hex = value
        .strip_prefix('#')
        .filter(|hex| {
            matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(invalid)?
        .as_bytes();
    let digit = |index: usize| match hex[index] {
        byte @ b'0'..=b'9' => byte - b'0',
        byte => (byte | 0x20) - b'a' + 10,
    };
    let nibble = |index| digit(index) * 0x11;
    let byte = |index| digit(index) * 0x10 + digit(index + 1);
    let (red, green, blue, alpha) = match hex.len() {
        3 => (nibble(0), nibble(1), nibble(2), u8::MAX),
        4 => (nibble(0), nibble(1), nibble(2), nibble(3)),
        6 => (byte(0), byte(2), byte(4), u8::MAX),
        _ => (byte(0), byte(2), byte(4), byte(6)),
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
        assert_eq!(theme.selectors.len(), 87);
    }

    #[test]
    fn every_named_builtin_theme_loads() {
        for theme in BuiltinTextMateTheme::all() {
            let theme = theme.get();
            assert!(!theme.name().is_empty());
            assert!(
                !theme.selectors.is_empty(),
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
        // The deeper plain rule outranks the shallower parent-scoped one and
        // decides every property, so the foreground stays unset (vscode-textmate).
        let matched = theme.resolve_with_match(&table, stack);
        assert_eq!(matched.selector, Some("support.function.deep"));
        assert!(!matched.foreground_matched);
        assert!(matched.modifiers_matched);
        assert_eq!(matched.style.modifiers, FontModifiers::empty());
        assert_eq!(matched.style.foreground, None);
        assert_eq!(
            matched.score.as_ref().map(|score| score.target_depth),
            Some(3)
        );

        let (table, stack) = HighlightScopeTable::from_scope_names(&[
            "source.test",
            "meta.middle",
            "support.function.other",
        ]);
        let matched = theme.resolve_with_match(&table, stack);
        assert_eq!(matched.selector, Some("source.test support.function"));
        assert_eq!(matched.style.foreground, Some(rgb(0x123456)));
        assert_eq!(
            matched.style.modifiers,
            FontModifiers(FontModifiers::BOLD.0 | FontModifiers::ITALIC.0)
        );
        assert_eq!(
            matched.score,
            Some(ThemeSelectorScore {
                target_depth: 2,
                parent_lengths: vec![11],
                parent_count: 1,
                source_order: 0,
            })
        );
    }

    fn rgb(value: u32) -> RgbColor {
        let [_, red, green, blue] = value.to_be_bytes();
        RgbColor { red, green, blue }
    }

    const NONE: FontModifiers = FontModifiers::empty();
    const BOLD: FontModifiers = FontModifiers::BOLD;
    const ITALIC: FontModifiers = FontModifiers::ITALIC;
    const UNDERLINE: FontModifiers = FontModifiers::UNDERLINED;

    /// A theme with `#eeeeee` on `#101010` defaults and the given rules.
    fn theme_with(token_colors: &str) -> TextMateTheme {
        TextMateTheme::from_json(&format!(
            r##"{{"colors":{{"editor.foreground":"#eeeeee","editor.background":"#101010"}},
            "tokenColors":{token_colors}}}"##
        ))
        .unwrap()
    }

    /// Checks name and interned-table resolution against expected
    /// `(scopes, foreground, background, modifiers)`. The expectations in the
    /// tests below were produced by vscode-textmate 9.3.2.
    #[track_caller]
    fn assert_resolves(theme: &TextMateTheme, cases: &[(&[&str], u32, u32, FontModifiers)]) {
        for &(scopes, foreground, background, modifiers) in cases {
            let expected = Style {
                foreground: Some(rgb(foreground)),
                background: Some(rgb(background)),
                modifiers,
            };
            assert_eq!(theme.resolve_names(scopes), expected, "{scopes:?}");
            let (table, stack) = HighlightScopeTable::from_scope_names(scopes);
            assert_eq!(theme.resolve(&table, stack), expected, "{scopes:?}");
        }
    }

    #[test]
    fn the_winning_rule_decides_every_property() {
        // The deeper `entity.name` outranks the parent-scoped `entity` rule,
        // so its unset foreground is inherited, not taken from the red rule.
        let theme = theme_with(
            r##"[
            {"scope":"markup.heading entity","settings":{"foreground":"#ff0000"}},
            {"scope":"entity.name","settings":{"fontStyle":"bold"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (
                    &["markup.heading", "entity.name.x"],
                    0xeeeeee,
                    0x101010,
                    BOLD,
                ),
                (
                    &["markup.heading", "entity.other"],
                    0xff0000,
                    0x101010,
                    NONE,
                ),
                (&["entity.name.x"], 0xeeeeee, 0x101010, BOLD),
            ],
        );
    }

    #[test]
    fn parent_scoped_rules_build_on_ancestor_rules_with_the_same_parents() {
        // `x entity.name` overwrites a copy of `x entity`, keeping its color;
        // a new `y entity.name` rule starts from the `entity.name` rule. Equal
        // ranks fall back to vscode-textmate's per-node array order.
        let theme = theme_with(
            r##"[
            {"scope":"x entity","settings":{"foreground":"#ff0000"}},
            {"scope":"x entity.name","settings":{"fontStyle":"bold"}},
            {"scope":"entity.name","settings":{"foreground":"#0000ff"}},
            {"scope":"y entity.name","settings":{"fontStyle":"italic"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["x", "entity.name.y"], 0xff0000, 0x101010, BOLD),
                (&["y", "entity.name"], 0x0000ff, 0x101010, ITALIC),
                (&["x", "y", "entity.name"], 0xff0000, 0x101010, BOLD),
                (&["x", "entity.other"], 0xff0000, 0x101010, NONE),
            ],
        );
    }

    #[test]
    fn equally_specific_rules_prefer_lower_sorting_parent_scopes() {
        let theme = theme_with(
            r##"[
            {"scope":"z.a meta.x, a.b meta.x","settings":{"foreground":"#111111"}},
            {"scope":"c.d meta.x","settings":{"foreground":"#222222"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["a.b", "z.a", "meta.x"], 0x111111, 0x101010, NONE),
                (&["z.a", "c.d", "meta.x"], 0x222222, 0x101010, NONE),
                (&["a.b", "c.d", "meta.x.q"], 0x111111, 0x101010, NONE),
            ],
        );
    }

    #[test]
    fn child_combinators_count_toward_specificity() {
        let theme = theme_with(
            r##"[
            {"scope":"cc b x","settings":{"foreground":"#cccccc"}},
            {"scope":"aa > b x","settings":{"foreground":"#aaaaaa"}},
            {"scope":"q meta.y","settings":{"foreground":"#123123"}},
            {"scope":"p > q meta.y","settings":{"foreground":"#321321"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["cc", "aa", "b", "x"], 0xaaaaaa, 0x101010, NONE),
                (&["aa", "cc", "b", "x"], 0xcccccc, 0x101010, NONE),
                (&["p", "q", "meta.y"], 0x321321, 0x101010, NONE),
                (&["p", "r", "q", "meta.y"], 0x123123, 0x101010, NONE),
            ],
        );
    }

    #[test]
    fn selectors_split_on_single_spaces_only() {
        // A double space leaves an empty parent that never matches, a tab
        // stays inside one scope name, and an array entry is one selector.
        let theme = theme_with(
            r##"[
            {"scope":"a  b","settings":{"foreground":"#abcabc"}},
            {"scope":"t1\tt2","settings":{"foreground":"#bcabca"}},
            {"scope":["m1, m2"],"settings":{"foreground":"#a1a1a1"}},
            {"scope":"n1 n2","settings":{"background":"#b2b2b2"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["a", "b"], 0xeeeeee, 0x101010, NONE),
                (&["b"], 0xeeeeee, 0x101010, NONE),
                (&["t2"], 0xeeeeee, 0x101010, NONE),
                (&["t1\tt2"], 0xbcabca, 0x101010, NONE),
                (&["m1", "m2"], 0xeeeeee, 0x101010, NONE),
                (&["m1,", "m2"], 0xa1a1a1, 0x101010, NONE),
                (&["n1", "n2"], 0xeeeeee, 0xb2b2b2, NONE),
            ],
        );
    }

    #[test]
    fn empty_selectors_set_defaults_and_empty_scope_lists_add_nothing() {
        let theme = theme_with(
            r##"[
            {"scope":"x.y, ","settings":{"fontStyle":"underline"}},
            {"scope":"","settings":{"background":"#202020"}},
            {"scope":",","settings":{"foreground":"#303030"}},
            {"scope":[],"settings":{"foreground":"#ff0000"}},
            {"scope":"x.y","settings":{"foreground":"#404040"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["anything"], 0x303030, 0x202020, UNDERLINE),
                (&["x.y"], 0x404040, 0x202020, UNDERLINE),
            ],
        );
    }

    #[test]
    fn loading_tolerates_what_vscode_textmate_tolerates() {
        // A rule without settings is skipped, invalid colors are ignored,
        // `Bold` is not a known word so it clears inherited styles, and
        // unusual selectors only match literally.
        let theme = theme_with(
            r##"[
            {"scope":"comment"},
            {"scope":"comment","settings":{"foreground":"inherit","fontStyle":"italic"}},
            {"scope":"keyword","settings":{"fontStyle":"Bold"}},
            {"scope":"keyword.control","settings":{"foreground":"#+f+f+f"}},
            {"scope":".punctuation.binary, keyword.control.@, source | meta",
             "settings":{"foreground":"#00ff00"}},
            {"scope":"string","settings":{"foreground":"#ff0000"}},
            {"scope":"markup.bold","settings":{"fontStyle":"bold"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["comment"], 0xeeeeee, 0x101010, ITALIC),
                (&["source.x", "keyword.control"], 0xeeeeee, 0x101010, NONE),
                (&["keyword.control.@"], 0x00ff00, 0x101010, NONE),
                (&[".punctuation.binary"], 0x00ff00, 0x101010, NONE),
                (&["punctuation.binary"], 0xeeeeee, 0x101010, NONE),
                (&["string"], 0xff0000, 0x101010, NONE),
                (&["markup.bold", "keyword"], 0xeeeeee, 0x101010, NONE),
                (&["markup.bold", "comment"], 0xeeeeee, 0x101010, ITALIC),
            ],
        );

        // As with JSON.parse, the last duplicate key wins, even when invalid.
        let theme = theme_with(
            r##"[
            {"scope":"a","settings":{"foreground":"#ff0000","foreground":"#00ff00"}},
            {"scope":"b","settings":{"foreground":"#ff0000","foreground":"nope"}}]"##,
        );
        assert_resolves(
            &theme,
            &[
                (&["a"], 0x00ff00, 0x101010, NONE),
                (&["b"], 0xeeeeee, 0x101010, NONE),
            ],
        );

        // tmTheme-style JSON keeps its rules in `settings`.
        let theme = TextMateTheme::from_json(
            r##"{"colors":{"editor.foreground":"#eeeeee","editor.background":"#101010"},
            "settings":[{"scope":"keyword","settings":{"foreground":"#00ff00"}}]}"##,
        )
        .unwrap();
        assert_resolves(&theme, &[(&["keyword"], 0x00ff00, 0x101010, NONE)]);

        // Duplicate workbench colors and top-level keys also keep the last
        // value; unrelated top-level sections are skipped.
        let theme = TextMateTheme::from_json(
            r##"{"colors":{"editor.foreground":"#eeeeee","editor.foreground":"#dddddd",
            "list.border":"#111111","list.border":"nope","x.y":"#222222"},
            "semanticTokenColors":{"a":{"b":[1,{"c":null}]}},"name":"first","name":"second",
            "tokenColors":[{"scope":"a","settings":{"foreground":"#ff0000"}}],
            "tokenColors":[{"scope":"b","settings":{"foreground":"#00ff00"}}]}"##,
        )
        .unwrap();
        assert_eq!(theme.name, "second");
        assert_eq!(theme.default_style.foreground, Some(rgb(0xdddddd)));
        assert_eq!(theme.colors.get("list.border"), None);
        assert_eq!(theme.colors.get("x.y"), Some(&rgb(0x222222)));
        assert_eq!(theme.resolve_names(&["a"]).foreground, Some(rgb(0xdddddd)));
        assert_eq!(theme.resolve_names(&["b"]).foreground, Some(rgb(0x00ff00)));
        for colors in ["null", "[1,[2]]", "\"x\"", "1", "true"] {
            let theme = TextMateTheme::from_json(&format!(r#"{{"colors":{colors}}}"#)).unwrap();
            assert!(theme.colors.is_empty(), "{colors}");
        }

        for malformed in ["{", "null", "[]", r#"{"tokenColors":[}"#] {
            let error = TextMateTheme::from_json(malformed).unwrap_err();
            assert!(matches!(
                error.kind(),
                crate::ThemeErrorKind::InvalidJson(_)
            ));
        }
    }

    #[test]
    fn validation_reports_what_loading_tolerates() {
        use crate::ThemeErrorKind::{InvalidColor, InvalidJson, InvalidRule};
        let rule = |scope: &str, settings: &str| {
            format!(r#"{{"tokenColors":[{{"scope":{scope},"settings":{settings}}}]}}"#)
        };
        let color = |value: &str| InvalidColor(value.to_owned());
        for (json, expected) in [
            (
                r#"{"tokenColors":[{"scope":"comment"}]}"#.to_owned(),
                InvalidRule,
            ),
            (r#"{"tokenColors":[5]}"#.to_owned(), InvalidRule),
            (rule(r#""a""#, "true"), InvalidRule),
            (
                rule(r#""a""#, r#"{"foreground":"inherit"}"#),
                color("inherit"),
            ),
            (
                rule(r#""a""#, r##"{"background":"#+f+f+f"}"##),
                color("#+f+f+f"),
            ),
            (
                rule(r#""a""#, r##"{"foreground":"#fff8"}"##),
                color("#fff8"),
            ),
            (rule(r#""a""#, r#"{"foreground":5}"#), color("5")),
            (rule(r#""a""#, r#"{"fontStyle":"Bold"}"#), InvalidRule),
            (
                rule(r#""a""#, r#"{"fontStyle":"bold\titalic"}"#),
                InvalidRule,
            ),
            (rule(r#"".punctuation""#, "{}"), InvalidRule),
            (rule(r#""a | b""#, "{}"), InvalidRule),
            (rule(r#""a  b""#, "{}"), InvalidRule),
            (rule(r#""a\tb""#, "{}"), InvalidRule),
            (rule(r#""> a""#, "{}"), InvalidRule),
            (rule(r#""a >""#, "{}"), InvalidRule),
            (rule(r#"["a, b"]"#, "{}"), InvalidRule),
            (rule(r#""a, ""#, "{}"), InvalidRule),
            (rule("[]", "{}"), InvalidRule),
            (rule("[5]", "{}"), InvalidRule),
            (rule("5", "{}"), InvalidRule),
            (r#"{"tokenColors":"theme.tmTheme"}"#.to_owned(), InvalidRule),
            (
                r#"{"tokenColors":[],"settings":[]}"#.to_owned(),
                InvalidRule,
            ),
            (r#"{"name":5}"#.to_owned(), InvalidRule),
            (r#"{"colors":[]}"#.to_owned(), InvalidRule),
            (
                r##"{"colors":{"editor.background":"#0000"}}"##.to_owned(),
                color("#0000"),
            ),
            (
                r#"{"colors":{"editor.foreground":"red"}}"#.to_owned(),
                color("red"),
            ),
        ] {
            let error = TextMateTheme::validate_json(&json).unwrap_err();
            assert_eq!(error.kind(), &expected, "{json}: {error}");
            TextMateTheme::from_json(&json).unwrap();
        }
        for json in [
            "{}",
            r##"{"name":"ok","colors":{"editor.background":"#000","list.border":["x"]}}"##,
            r##"{"colors":{"editor.background":"#101010"},"tokenColors":[
                {"settings":{"foreground":"#123","fontStyle":"normal"}},
                {"scope":"","settings":{"fontStyle":""}},
                {"scope":"a > b.c, d e,f","settings":{"fontStyle":"bold italic","foreground":"#1234"}},
                {"scope":["g","h i"],"settings":{"background":"#12345678"}}]}"##,
            r##"{"settings":[{"scope":"a","settings":{"foreground":"#abcdef"}}]}"##,
        ] {
            TextMateTheme::validate_json(json).unwrap();
        }
        assert!(matches!(
            TextMateTheme::validate_json("{").unwrap_err().kind(),
            InvalidJson(_)
        ));
    }

    #[cfg(feature = "bundled-themes")]
    #[test]
    fn bundled_themes_pass_validation() {
        for source in [
            include_str!("../../assets/themes/github-dark.json"),
            include_str!("../../assets/themes/github-dark-high-contrast.json"),
            include_str!("../../assets/themes/github-light.json"),
            include_str!("../../assets/themes/github-light-high-contrast.json"),
        ] {
            TextMateTheme::validate_json(source).unwrap();
        }
    }

    #[test]
    fn colors_accept_only_hexadecimal_digits() {
        for invalid in ["#+f+f+f", "#+fff", "#-1-1-1", "#ff ff ff", "#fffff"] {
            assert!(parse_rgba_color(invalid).is_err(), "{invalid}");
        }
        assert_eq!(parse_rgba_color("#AbC").unwrap(), (rgb(0xaabbcc), u8::MAX));
        assert_eq!(
            parse_rgba_color("#12345678").unwrap(),
            (rgb(0x123456), 0x78)
        );
    }

    #[test]
    fn string_order_follows_javascript_utf16_comparison() {
        let cases = [
            ("a", "b"),
            ("a", "a.b"),
            ("a-b", "a.b"),
            ("\u{e000}", "\u{10000}"),
            ("x\u{ffff}", "x\u{1f600}"),
            ("\u{1f600}", "\u{1f601}"),
            ("\u{d7ff}", "\u{10000}"),
            ("é", "\u{10000}"),
        ];
        for (a, b) in cases {
            let expected = a.encode_utf16().cmp(b.encode_utf16());
            assert_eq!(js_strcmp(a, b), expected, "{a:?} {b:?}");
            assert_eq!(js_strcmp(b, a), expected.reverse(), "{b:?} {a:?}");
            let both_high = has_high_char(a) && has_high_char(b);
            assert_eq!(compare_js_strings(a, b, both_high), expected, "{a:?} {b:?}");
        }
    }

    #[test]
    fn specificity_sorting_tolerates_inconsistent_child_combinator_ranks() {
        // `>` skipping makes these three lists rank in a cycle, which
        // `slice::sort_by` may reject; the merge sort must still finish.
        let list = |scopes: &[&str]| ParentList {
            lengths: scopes.iter().map(|scope| scope.len()).collect(),
            scopes: scopes.iter().map(|scope| Box::from(*scope)).collect(),
            high: false,
        };
        let lists = [
            list(&[">", "abc", ">"]),
            list(&["abc", "abcde"]),
            list(&[">", "abc", ">", "abcd"]),
        ];
        assert!(compare_specificity(&lists[0], &lists[1]).is_lt());
        assert!(compare_specificity(&lists[1], &lists[2]).is_lt());
        assert!(compare_specificity(&lists[2], &lists[0]).is_lt());
        let mut order = (0..30).map(|index| index % 3).collect::<Vec<_>>();
        merge_sort_by(&mut order, &mut |a, b| {
            compare_specificity(&lists[*a], &lists[*b])
        });
        assert_eq!(order.len(), 30);
    }
}
