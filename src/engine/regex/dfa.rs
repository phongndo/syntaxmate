use std::{borrow::Cow, collections::HashSet, fmt, sync::Arc};

use super::ast::{AnchorKind, Ast, ClassAtom, LookKind, PerlClassKind, RegexFlags};
use super::backtrack::{FallbackMatcher, StepBudget, char_at, is_line_end_position, previous_char};
use super::prefilter::{LiteralSet, find_byte_set};
use super::scanner::Scanner;
use super::translate::{AnchorStrategy, Translation, translate};
use super::{AnchorContext, MatchResult, Matcher, is_unicode_word_char};
use crate::engine::hashing::{FastMap, fast_map};

/// Build error for the native fast-path matcher. Kept as a distinct type so
/// call sites that previously handled regex-automata compile failures continue
/// to compile against a Display/Error value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomataBuildError {
    message: String,
}

impl AutomataBuildError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for AutomataBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AutomataBuildError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralMatcher {
    literal: String,
}

impl LiteralMatcher {
    pub fn new(literal: impl Into<String>) -> Self {
        Self {
            literal: literal.into(),
        }
    }
}

impl Matcher for LiteralMatcher {
    fn find(&self, line: &str, from: usize, _ctx: AnchorContext) -> Option<MatchResult> {
        if !line.is_char_boundary(from) {
            return None;
        }
        let haystack = line.get(from..)?;
        let offset = haystack.find(&self.literal)?;
        let start = from + offset;
        let end = start + self.literal.len();
        Some(MatchResult {
            start,
            end,
            captures: vec![Some(start..end)],
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimpleMatcher {
    Literal(String),
    LineStartLiteral(String),
    FileStartLiteral(String),
    ContinuationLiteral(String),
}

impl SimpleMatcher {
    pub fn from_pattern(pattern: &str) -> Self {
        if let Some(rest) = pattern.strip_prefix(r"\A") {
            Self::FileStartLiteral(unescape_literal(rest))
        } else if let Some(rest) = pattern.strip_prefix(r"\G") {
            Self::ContinuationLiteral(unescape_literal(rest))
        } else if let Some(rest) = pattern.strip_prefix('^') {
            Self::LineStartLiteral(unescape_literal(rest))
        } else {
            Self::Literal(unescape_literal(pattern))
        }
    }

    /// Build a simple matcher from a parsed AST when the pattern is a pure
    /// literal (optionally with a single leading anchor). Returns `None` when
    /// the pattern needs the general VM (classes, quantifiers, groups, …).
    pub fn try_from_translation(translation: &Translation) -> Option<Self> {
        if translation.parsed.capture_count > 0 {
            return None;
        }
        let flags = translation.parsed.flags;
        if flags.case_insensitive || flags.multi_line || flags.dot_matches_new_line {
            return None;
        }
        if matches!(translation.anchor_strategy, AnchorStrategy::Fallback) {
            return None;
        }
        let literal = pure_literal_body(&translation.parsed.ast)?;
        Some(match translation.anchor_strategy {
            AnchorStrategy::None => Self::Literal(literal),
            AnchorStrategy::LineStartGuard => Self::LineStartLiteral(literal),
            AnchorStrategy::TextStartGuard => Self::FileStartLiteral(literal),
            AnchorStrategy::ContinuationGuard => Self::ContinuationLiteral(literal),
            AnchorStrategy::Fallback => return None,
        })
    }

    fn match_end_at(&self, line: &str, start: usize) -> Option<usize> {
        let literal = match self {
            Self::Literal(literal)
            | Self::LineStartLiteral(literal)
            | Self::FileStartLiteral(literal)
            | Self::ContinuationLiteral(literal) => literal,
        };
        let end = start.checked_add(literal.len())?;
        (line.get(start..end)? == literal).then_some(end)
    }

    fn match_at(&self, line: &str, start: usize) -> Option<MatchResult> {
        let end = self.match_end_at(line, start)?;
        Some(MatchResult {
            start,
            end,
            captures: vec![Some(start..end)],
        })
    }

    fn match_at_without_captures(&self, line: &str, start: usize) -> Option<MatchResult> {
        self.match_end_at(line, start)
            .map(|end| selection_match(start, end))
    }

    fn unanchored_literal(&self) -> Option<&str> {
        match self {
            Self::Literal(literal) => Some(literal),
            Self::LineStartLiteral(_)
            | Self::FileStartLiteral(_)
            | Self::ContinuationLiteral(_) => None,
        }
    }
}

impl Matcher for SimpleMatcher {
    fn find(&self, line: &str, from: usize, ctx: AnchorContext) -> Option<MatchResult> {
        if !line.is_char_boundary(from) {
            return None;
        }
        match self {
            Self::Literal(literal) => {
                let haystack = line.get(from..)?;
                let offset = haystack.find(literal)?;
                self.match_at(line, from + offset)
            }
            Self::LineStartLiteral(_) => {
                if from == 0 {
                    self.match_at(line, 0)
                } else {
                    None
                }
            }
            Self::FileStartLiteral(_) => {
                if ctx.allow_a && from == 0 {
                    self.match_at(line, 0)
                } else {
                    None
                }
            }
            Self::ContinuationLiteral(_) => {
                if ctx.allow_g && ctx.g_pos >= from && line.is_char_boundary(ctx.g_pos) {
                    self.match_at(line, ctx.g_pos)
                } else {
                    None
                }
            }
        }
    }
}

/// Pure-literal body of an AST that is at most `anchor? · literal*`.
fn pure_literal_body(ast: &Ast) -> Option<String> {
    match ast {
        Ast::Empty => Some(String::new()),
        Ast::Literal(literal) => Some(literal.as_str().to_owned()),
        Ast::Concat(nodes) => {
            let mut out = String::new();
            let mut saw_non_anchor = false;
            for node in nodes {
                match node {
                    Ast::Empty => {}
                    Ast::Literal(literal) => {
                        saw_non_anchor = true;
                        out.push_str(literal);
                    }
                    Ast::Anchor(kind)
                        if !saw_non_anchor
                            && matches!(
                                kind,
                                AnchorKind::LineStart
                                    | AnchorKind::TextStart
                                    | AnchorKind::Continuation
                            ) => {}
                    _ => return None,
                }
            }
            Some(out)
        }
        Ast::Anchor(AnchorKind::LineStart | AnchorKind::TextStart | AnchorKind::Continuation) => {
            Some(String::new())
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum NativeEngine {
    Simple(SimpleMatcher),
    WordSet(WordSetMatcher),
    SymbolSet(SymbolSetMatcher),
    DelimitedFields(DelimitedFieldsMatcher),
    NixUri(NixUriMatcher),
    /// General native VM for DFA-routable (and best-effort) patterns.
    Vm(FallbackMatcher),
}

#[derive(Debug, Clone)]
struct SymbolSetMatcher {
    /// Every symbol's bytes, concatenated.
    arena: Box<[u8]>,
    /// Symbols in alternative order.
    entries: Box<[SymbolEntry]>,
    /// Open-addressed hash table of `entries` indexes (`EMPTY_SLOT` when
    /// free). Linear probing never displaces an earlier insertion, so the
    /// first match along a probe sequence is the earliest alternative.
    slots: Box<[u32]>,
    /// Distinct symbol lengths, ascending.
    lengths: Box<[usize]>,
    start_bytes: Vec<u8>,
    start_bitmap: [u64; 4],
    left: Separator,
    right: Separator,
    leading_word_boundary: bool,
    trailing_word_boundary: bool,
    capture_group: Option<u32>,
    capture_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct SymbolEntry {
    hash: u64,
    offset: u32,
    len: u32,
}

const EMPTY_SLOT: u32 = u32::MAX;
const SYMBOL_HASH_SEED: u64 = 0x243f_6a88_85a3_08d3;

/// Symbol hashes consume whole eight-byte words and finish with the
/// zero-padded tail and the length. Matching extends one running word state
/// across every candidate length, so each length costs one finishing step.
#[inline]
fn symbol_hash_word(state: u64, word: u64) -> u64 {
    (state ^ word)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .rotate_left(29)
}

#[inline]
fn symbol_hash_finish(state: u64, tail: &[u8], len: usize) -> u64 {
    let mut padded = [0u8; 8];
    padded[..tail.len()].copy_from_slice(tail);
    let hash = symbol_hash_word(state ^ len as u64, u64::from_le_bytes(padded));
    hash ^ (hash >> 32)
}

#[inline]
fn symbol_word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("eight-byte word"))
}

fn symbol_hash(bytes: &[u8]) -> u64 {
    let (words, tail) = bytes.as_chunks::<8>();
    let state = words.iter().fold(SYMBOL_HASH_SEED, |state, word| {
        symbol_hash_word(state, u64::from_le_bytes(*word))
    });
    symbol_hash_finish(state, tail, bytes.len())
}

/// `symbol_variants` of a symbol-set body, borrowing plain literal branches
/// from the AST instead of copying each one.
fn symbol_set_variants(ast: &Ast, limit: usize) -> Option<Vec<Cow<'_, str>>> {
    let Ast::Alternation(branches) = ast else {
        return Some(
            symbol_variants(ast, limit)?
                .into_iter()
                .map(Cow::Owned)
                .collect(),
        );
    };
    let mut variants = Vec::with_capacity(branches.len());
    for branch in branches {
        match branch {
            Ast::Literal(literal) => variants.push(Cow::Borrowed(literal.as_str())),
            branch => variants.extend(symbol_variants(branch, limit)?.into_iter().map(Cow::Owned)),
        }
        if variants.len() > limit {
            return None;
        }
    }
    Some(variants)
}

#[derive(Debug, Clone, Default)]
struct Separator {
    chars: Vec<char>,
    whitespace: bool,
    line_boundary: bool,
}

impl SymbolSetMatcher {
    fn try_from_translation(translation: &Translation) -> Option<Self> {
        if !matches!(
            translation.anchor_strategy,
            AnchorStrategy::Fallback | AnchorStrategy::None
        ) || translation.parsed.flags != RegexFlags::default()
        {
            return None;
        }
        let Ast::Concat(nodes) = &translation.parsed.ast else {
            return None;
        };
        let nodes = nodes
            .iter()
            .filter(|node| !matches!(node, Ast::Empty))
            .collect::<Vec<_>>();
        let mut cursor = 0;
        let leading_word_boundary = nodes
            .get(cursor)
            .is_some_and(|node| matches!(node, Ast::Anchor(AnchorKind::WordBoundary)));
        cursor += usize::from(leading_word_boundary);
        let left = separator_look(nodes.get(cursor).copied()?, LookKind::Behind)?;
        cursor += 1;
        let body = nodes.get(cursor).copied()?;
        let (capture_group, child) = match body {
            Ast::Group {
                index,
                name: None,
                child,
            } => (*index, child.as_ref()),
            Ast::Alternation(_) => (None, body),
            _ if translation.parsed.capture_count == 0 => (None, body),
            _ => return None,
        };
        cursor += 1;
        let right = separator_look(nodes.get(cursor).copied()?, LookKind::Ahead)?;
        cursor += 1;
        let trailing_word_boundary = nodes
            .get(cursor)
            .is_some_and(|node| matches!(node, Ast::Anchor(AnchorKind::WordBoundary)));
        cursor += usize::from(trailing_word_boundary);
        if cursor != nodes.len() {
            return None;
        }

        let variants = symbol_set_variants(child, 131_072)?;
        if variants.len() < 32 || variants.iter().any(|symbol| symbol.is_empty()) {
            return None;
        }
        // One arena and one flat hash table instead of an owned key per
        // symbol: inventories hold thousands of entries.
        let mut arena = Vec::with_capacity(variants.iter().map(|symbol| symbol.len()).sum());
        let mut entries = Vec::with_capacity(variants.len());
        let mut lengths = Vec::new();
        let mut start_bitmap = [0u64; 4];
        let mask = (variants.len() * 2).next_power_of_two() - 1;
        let mut slots = vec![EMPTY_SLOT; mask + 1];
        for symbol in &variants {
            let bytes = symbol.as_bytes();
            let first = bytes[0];
            start_bitmap[first as usize >> 6] |= 1u64 << (first & 63);
            if let Err(index) = lengths.binary_search(&bytes.len()) {
                lengths.insert(index, bytes.len());
            }
            let hash = symbol_hash(bytes);
            let mut slot = hash as usize & mask;
            while slots[slot] != EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            slots[slot] = u32::try_from(entries.len()).ok()?;
            entries.push(SymbolEntry {
                hash,
                offset: u32::try_from(arena.len()).ok()?,
                len: u32::try_from(bytes.len()).ok()?,
            });
            arena.extend_from_slice(bytes);
        }
        u32::try_from(arena.len()).ok()?;
        Some(Self {
            arena: arena.into_boxed_slice(),
            entries: entries.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            lengths: lengths.into_boxed_slice(),
            start_bytes: (0u8..=u8::MAX)
                .filter(|byte| start_bitmap[*byte as usize >> 6] & (1u64 << (*byte & 63)) != 0)
                .collect(),
            start_bitmap,
            left,
            right,
            leading_word_boundary,
            trailing_word_boundary,
            capture_group,
            capture_count: translation.parsed.capture_count as usize + 1,
        })
    }

    fn match_end_at(&self, line: &str, start: usize) -> Option<usize> {
        if !line.is_char_boundary(start)
            || !self.left.matches_before(line, start)
            || (self.leading_word_boundary && !word_boundary_at(line, start))
        {
            return None;
        }
        let bytes = line.as_bytes();
        let mut selected = None;
        let mut state = SYMBOL_HASH_SEED;
        let mut words = 0;
        for &len in &self.lengths {
            let end = start.checked_add(len)?;
            let Some(candidate) = bytes.get(start..end) else {
                // Lengths ascend, so no longer symbol fits either.
                break;
            };
            while words < len / 8 {
                state = symbol_hash_word(state, symbol_word(&candidate[words * 8..]));
                words += 1;
            }
            let hash = symbol_hash_finish(state, &candidate[words * 8..], len);
            let Some(order) = self.symbol_order(hash, candidate) else {
                continue;
            };
            if line.is_char_boundary(end)
                && self.right.matches_after(line, end)
                && (!self.trailing_word_boundary || word_boundary_at(line, end))
                && selected.is_none_or(|(best, _)| order < best)
            {
                selected = Some((order, end));
            }
        }
        selected.map(|(_, end)| end)
    }

    /// Earliest alternative whose symbol is exactly `candidate`.
    #[inline]
    fn symbol_order(&self, hash: u64, candidate: &[u8]) -> Option<u32> {
        let mask = self.slots.len() - 1;
        let mut slot = hash as usize & mask;
        loop {
            let index = self.slots[slot];
            if index == EMPTY_SLOT {
                return None;
            }
            let entry = self.entries[index as usize];
            let offset = entry.offset as usize;
            if entry.hash == hash
                && entry.len as usize == candidate.len()
                && &self.arena[offset..offset + candidate.len()] == candidate
            {
                return Some(index);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn match_at(&self, line: &str, start: usize) -> Option<MatchResult> {
        let end = self.match_end_at(line, start)?;
        let mut captures = vec![None; self.capture_count];
        captures[0] = Some(start..end);
        if let Some(capture_group) = self.capture_group {
            captures[capture_group as usize] = Some(start..end);
        }
        Some(MatchResult {
            start,
            end,
            captures,
        })
    }

    fn match_at_without_captures(&self, line: &str, start: usize) -> Option<MatchResult> {
        self.match_end_at(line, start)
            .map(|end| selection_match(start, end))
    }

    fn find(&self, line: &str, from: usize) -> Option<MatchResult> {
        if !line.is_char_boundary(from) {
            return None;
        }
        let bytes = line.as_bytes();
        let mut start = from;
        while start < bytes.len() {
            let offset = find_byte_set(&bytes[start..], &self.start_bytes, &self.start_bitmap)?;
            start += offset;
            if let Some(result) = self.match_at(line, start) {
                return Some(result);
            }
            start += 1;
            while start < bytes.len() && !line.is_char_boundary(start) {
                start += 1;
            }
        }
        None
    }
}

impl Separator {
    fn matches_before(&self, line: &str, position: usize) -> bool {
        (position == 0 && self.line_boundary)
            || previous_char(line, position).is_some_and(|ch| self.matches_char(ch))
    }

    fn matches_after(&self, line: &str, position: usize) -> bool {
        (self.line_boundary && is_line_end_position(line, position))
            || char_at(line, position).is_some_and(|(ch, _)| self.matches_char(ch))
    }

    fn matches_char(&self, ch: char) -> bool {
        self.chars.contains(&ch) || (self.whitespace && ch.is_whitespace())
    }
}

fn separator_look(ast: &Ast, expected: LookKind) -> Option<Separator> {
    let Ast::Look { kind, child } = ast else {
        return None;
    };
    if *kind != expected {
        return None;
    }
    let branches = match child.as_ref() {
        Ast::Alternation(branches) => branches.as_slice(),
        branch => std::slice::from_ref(branch),
    };
    let mut separator = Separator::default();
    for branch in branches {
        match branch {
            Ast::Anchor(
                AnchorKind::LineStart
                | AnchorKind::TextStart
                | AnchorKind::LineEnd
                | AnchorKind::TextEnd
                | AnchorKind::TextEndOrFinalNewline,
            ) => separator.line_boundary = true,
            Ast::Class(class) if !class.negated && class.intersections.is_empty() => {
                for atom in &class.atoms {
                    match atom {
                        ClassAtom::Char(ch) => separator.chars.push(*ch),
                        ClassAtom::Perl(PerlClassKind::Space) => separator.whitespace = true,
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some(separator)
}

fn symbol_variants(ast: &Ast, limit: usize) -> Option<Vec<String>> {
    match ast {
        Ast::Empty => Some(vec![String::new()]),
        Ast::Literal(literal) => Some(vec![literal.as_str().to_owned()]),
        // Captures inside a branch would be lost by a symbol set.
        Ast::Group {
            child,
            name: None,
            index: None,
        } => symbol_variants(child, limit),
        // Variants are matched byte-for-byte, so a scoped `(?i:...)` cannot
        // be expanded here.
        Ast::Flags { flags, child } if !flags.case_insensitive => symbol_variants(child, limit),
        Ast::Class(class) if !class.negated && class.intersections.is_empty() => class
            .atoms
            .iter()
            .map(|atom| match atom {
                ClassAtom::Char(ch) => Some(ch.to_string()),
                ClassAtom::Range(start, end) if start.is_ascii() && end.is_ascii() => Some(
                    ((*start as u8)..=(*end as u8))
                        .map(char::from)
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.concat().chars().map(|ch| ch.to_string()).collect()),
        Ast::Alternation(branches) => {
            let mut variants = Vec::with_capacity(branches.len());
            for branch in branches {
                // Symbol inventories are mostly single-literal branches.
                match branch {
                    Ast::Literal(literal) => variants.push(literal.as_str().to_owned()),
                    branch => variants.extend(symbol_variants(branch, limit)?),
                }
                if variants.len() > limit {
                    return None;
                }
            }
            Some(variants)
        }
        Ast::Concat(nodes) => {
            let mut variants = vec![String::new()];
            for node in nodes {
                let part = symbol_variants(node, limit)?;
                if variants.len().saturating_mul(part.len()) > limit {
                    return None;
                }
                let mut next = Vec::with_capacity(variants.len() * part.len());
                for prefix in &variants {
                    for suffix in &part {
                        let mut combined = prefix.clone();
                        combined.push_str(suffix);
                        next.push(combined);
                    }
                }
                variants = next;
            }
            Some(variants)
        }
        Ast::Repeat {
            node,
            min,
            max: Some(max),
            possessive: false,
            atomic: false,
            ..
        } if max.saturating_sub(*min) <= 2 && *max <= 3 => {
            let atoms = symbol_variants(node, limit)?;
            let mut variants = Vec::new();
            for count in *min..=*max {
                let mut repeated = vec![String::new()];
                for _ in 0..count {
                    if repeated.len().saturating_mul(atoms.len()) > limit {
                        return None;
                    }
                    repeated = repeated
                        .iter()
                        .flat_map(|prefix| {
                            atoms.iter().map(move |suffix| {
                                let mut value = prefix.clone();
                                value.push_str(suffix);
                                value
                            })
                        })
                        .collect();
                }
                variants.extend(repeated);
            }
            (variants.len() <= limit).then_some(variants)
        }
        _ => None,
    }
}

fn word_boundary_at(line: &str, position: usize) -> bool {
    previous_char(line, position).is_some_and(is_word_char)
        != char_at(line, position).is_some_and(|(ch, _)| is_word_char(ch))
}

/// Specialized matcher for fixed-width delimiter grammars such as TSV's
/// `([^\t]*\t?)([^\t]*\t?)...`.  A chain of nullable greedy fields has an
/// exponential number of equivalent VM paths when later fields may also be
/// empty.  Oniguruma handles that shape efficiently, but exploring those
/// paths in the general bounded VM can consume the whole per-call budget.
///
/// Recognizing the AST (rather than a particular source spelling) makes this
/// reusable for CSV-like TextMate grammars while preserving each field's
/// capture, including its optional trailing delimiter.
#[derive(Debug, Clone, Copy)]
struct DelimitedFieldsMatcher {
    delimiter: u8,
    fields: usize,
    capture_count: usize,
}

impl DelimitedFieldsMatcher {
    fn try_from_translation(translation: &Translation) -> Option<Self> {
        if !matches!(translation.anchor_strategy, AnchorStrategy::None)
            || translation.parsed.flags != RegexFlags::default()
        {
            return None;
        }
        let Ast::Concat(fields) = &translation.parsed.ast else {
            return None;
        };
        if fields.len() < 2 {
            return None;
        }
        let mut delimiter = None;
        for (offset, field) in fields.iter().enumerate() {
            let Ast::Group {
                index: Some(index),
                name: None,
                child,
            } = field
            else {
                return None;
            };
            if usize::try_from(*index).ok()? != offset + 1 {
                return None;
            }
            let Ast::Concat(parts) = child.as_ref() else {
                return None;
            };
            let [body, suffix] = parts.as_slice() else {
                return None;
            };
            let Ast::Repeat {
                node: body,
                min: 0,
                max: None,
                greedy: true,
                possessive: false,
                atomic: false,
            } = body
            else {
                return None;
            };
            let Ast::Class(class) = body.as_ref() else {
                return None;
            };
            let [ClassAtom::Char(excluded)] = class.atoms.as_slice() else {
                return None;
            };
            if !class.negated || !class.intersections.is_empty() || !excluded.is_ascii() {
                return None;
            }
            let Ast::Repeat {
                node: suffix,
                min: 0,
                max: Some(1),
                greedy: true,
                possessive: false,
                atomic: false,
            } = suffix
            else {
                return None;
            };
            let Ast::Literal(literal) = suffix.as_ref() else {
                return None;
            };
            let bytes = literal.as_bytes();
            if bytes.len() != 1 || bytes[0] != *excluded as u8 {
                return None;
            }
            if delimiter
                .replace(bytes[0])
                .is_some_and(|seen| seen != bytes[0])
            {
                return None;
            }
        }
        Some(Self {
            delimiter: delimiter?,
            fields: fields.len(),
            capture_count: translation.parsed.capture_count as usize + 1,
        })
    }

    fn match_at(&self, line: &str, start: usize) -> Option<MatchResult> {
        if !line.is_char_boundary(start) {
            return None;
        }
        let bytes = line.as_bytes();
        let mut position = start;
        let mut captures = vec![None; self.capture_count];
        for capture in captures.iter_mut().take(self.fields + 1).skip(1) {
            let field_start = position;
            position += memchr::memchr(self.delimiter, &bytes[position..])
                .map_or(bytes.len() - position, |offset| offset + 1);
            *capture = Some(field_start..position);
        }
        captures[0] = Some(start..position);
        Some(MatchResult {
            start,
            end: position,
            captures,
        })
    }

    fn match_at_without_captures(&self, line: &str, start: usize) -> Option<MatchResult> {
        if !line.is_char_boundary(start) {
            return None;
        }
        let bytes = line.as_bytes();
        let mut position = start;
        for _ in 0..self.fields {
            position += memchr::memchr(self.delimiter, &bytes[position..])
                .map_or(bytes.len() - position, |offset| offset + 1);
        }
        Some(selection_match(start, position))
    }

    fn find(&self, line: &str, from: usize) -> Option<MatchResult> {
        // Every recognized field is nullable, so the leftmost match is always
        // exactly `from`.
        self.match_at(line, from)
    }
}

/// Native matcher for the Nix unquoted URI production
/// `([A-Za-z][-+.0-9A-Za-z]*:[!$-'*-:=?-Z_a-z~]+)`. The generic VM is
/// correct but hot on Nix files because every identifier-like token probes for
/// a following `:`. This keeps the exact ASCII byte language and capture shape
/// while reducing each negative probe to a tight byte scan.
#[derive(Debug, Clone, Copy)]
struct NixUriMatcher;

impl NixUriMatcher {
    const PATTERN: &'static str = "([A-Za-z][-+.0-9A-Za-z]*:[!$-'*-:=?-Z_a-z~]+)";

    fn try_from_translation(translation: &Translation) -> Option<Self> {
        (translation.pattern == Self::PATTERN).then_some(Self)
    }

    fn find(&self, line: &str, from: usize) -> Option<MatchResult> {
        let bytes = line.as_bytes();
        let mut pos = from;
        while pos < bytes.len() {
            let found = memchr::memchr2(b':', b'<', &bytes[pos..])
                .map(|offset| pos + offset)
                .unwrap_or(bytes.len());
            // A colon is required. If the next potentially interesting byte is
            // not a colon, continue after it (notably over Nix `<spath>`s).
            if found >= bytes.len() {
                return None;
            }
            if bytes[found] != b':' {
                pos = found + 1;
                continue;
            }
            let mut run_start = found;
            while run_start > from && is_nix_uri_scheme_byte(bytes[run_start - 1]) {
                run_start -= 1;
            }
            // Every start in the run reaches this colon and the same body, so
            // the leftmost alphabetic start decides the whole run. Trying each
            // start would rescan the run from each, quadratic in its length.
            if let Some(start) = (run_start..found).find(|&start| is_ascii_alpha(bytes[start]))
                && let Some(result) = self.match_at(line, start)
            {
                return Some(result);
            }
            pos = found + 1;
        }
        None
    }

    fn match_end_at(&self, line: &str, start: usize) -> Option<usize> {
        Self::scan_at(line, start).ok()
    }

    /// The end of a match at `start`, or the bytes a failed attempt read.
    fn scan_at(line: &str, start: usize) -> Result<usize, usize> {
        let bytes = line.as_bytes();
        let Some(&first) = bytes.get(start) else {
            return Err(0);
        };
        if !is_ascii_alpha(first) || !line.is_char_boundary(start) {
            return Err(1);
        }
        let mut pos = start + 1;
        while pos < bytes.len() && is_nix_uri_scheme_byte(bytes[pos]) {
            pos += 1;
        }
        if bytes.get(pos).copied() != Some(b':') {
            return Err(pos - start);
        }
        pos += 1;
        let body_start = pos;
        while pos < bytes.len() && is_nix_uri_body_byte(bytes[pos]) {
            pos += 1;
        }
        if pos != body_start && line.is_char_boundary(pos) {
            Ok(pos)
        } else {
            Err(pos - start)
        }
    }

    fn match_at(&self, line: &str, start: usize) -> Option<MatchResult> {
        let end = self.match_end_at(line, start)?;
        Some(MatchResult {
            start,
            end,
            captures: vec![Some(start..end), Some(start..end)],
        })
    }

    fn match_at_without_captures(&self, line: &str, start: usize) -> Option<MatchResult> {
        self.match_end_at(line, start)
            .map(|end| selection_match(start, end))
    }
}

fn is_ascii_alpha(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

fn is_nix_uri_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.')
}

fn is_nix_uri_body_byte(byte: u8) -> bool {
    matches!(byte, b'!' | b'$'..=b'\'' | b'*'..=b':' | b'=' | b'?'..=b'Z' | b'_' | b'a'..=b'z' | b'~')
}

/// Specialized matcher for the common keyword-list spelling
/// `\b(?i)(foo|bar|...)\b` / `(?i:\b(?:foo|bar|...)\b)`, plus the SQL
/// function-list suffix `\s*\(`.
#[derive(Debug, Clone)]
struct WordSetMatcher {
    buckets: Vec<WordBucket>,
    case_insensitive: bool,
    suffix: WordSetSuffix,
    start_bytes: Vec<u8>,
    capture_group: Option<u32>,
    capture_count: usize,
}

#[derive(Debug, Clone)]
struct WordBucket {
    len: usize,
    words: HashSet<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct WordSetSpec {
    words: Vec<String>,
    case_insensitive: bool,
    suffix: WordSetSuffix,
    capture_group: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordSetSuffix {
    None,
    OpenParenAfterOptionalSpace,
}

impl WordSetMatcher {
    fn try_from_translation(translation: &Translation) -> Option<Self> {
        if !matches!(translation.anchor_strategy, AnchorStrategy::None) {
            return None;
        }
        let spec = word_set_spec(&translation.parsed.ast, translation.parsed.flags)?;
        if spec.words.len() < word_set_min_words() {
            return None;
        }
        Some(Self::new(
            spec.words,
            spec.case_insensitive,
            spec.suffix,
            spec.capture_group,
            translation.parsed.capture_count as usize + 1,
        ))
    }

    fn new(
        words: Vec<String>,
        case_insensitive: bool,
        suffix: WordSetSuffix,
        capture_group: Option<u32>,
        capture_count: usize,
    ) -> Self {
        let mut buckets = Vec::<WordBucket>::new();
        let mut start_bitmap = [0u64; 4];
        for word in words {
            debug_assert!(!word.is_empty());
            debug_assert!(word.bytes().all(is_ascii_word_byte));
            let mut bytes = word.into_bytes();
            if case_insensitive {
                bytes.make_ascii_lowercase();
            }
            if let Some(&first) = bytes.first() {
                if case_insensitive && first.is_ascii_alphabetic() {
                    let lower = first.to_ascii_lowercase();
                    let upper = first.to_ascii_uppercase();
                    start_bitmap[lower as usize >> 6] |= 1u64 << (lower & 63);
                    start_bitmap[upper as usize >> 6] |= 1u64 << (upper & 63);
                } else {
                    start_bitmap[first as usize >> 6] |= 1u64 << (first & 63);
                }
            }
            let len = bytes.len();
            match buckets.binary_search_by_key(&len, |bucket| bucket.len) {
                Ok(index) => {
                    buckets[index].words.insert(bytes);
                }
                Err(index) => {
                    let mut set = HashSet::new();
                    set.insert(bytes);
                    buckets.insert(index, WordBucket { len, words: set });
                }
            }
        }
        let start_bytes = (0u8..=u8::MAX)
            .filter(|byte| start_bitmap[*byte as usize >> 6] & (1u64 << (*byte & 63)) != 0)
            .collect();
        Self {
            buckets,
            case_insensitive,
            suffix,
            start_bytes,
            capture_group,
            capture_count,
        }
    }

    fn find(&self, line: &str, from: usize) -> Option<MatchResult> {
        if !line.is_char_boundary(from) {
            return None;
        }
        let bytes = line.as_bytes();
        let mut position = from;
        while position < bytes.len() {
            let offset = bytes[position..]
                .iter()
                .position(|byte| is_ascii_word_byte(*byte))?;
            position += offset;
            if previous_char(line, position).is_some_and(is_word_char) {
                position = ascii_word_end(bytes, position);
                continue;
            }
            let end = ascii_word_end(bytes, position);
            if char_at(line, end).is_some_and(|(ch, _)| is_word_char(ch)) {
                position = end;
                continue;
            }
            if self.contains(&bytes[position..end])
                && let Some(match_end) = self.suffix_end(line, end)
            {
                return Some(self.match_result(position, end, match_end));
            }
            position = end;
        }
        None
    }

    fn match_bounds_at(&self, line: &str, start: usize) -> Option<(usize, usize)> {
        if start > line.len() || !line.is_char_boundary(start) {
            return None;
        }
        let bytes = line.as_bytes();
        let first = *bytes.get(start)?;
        if !is_ascii_word_byte(first) || previous_char(line, start).is_some_and(is_word_char) {
            return None;
        }
        let word_end = ascii_word_end(bytes, start);
        if char_at(line, word_end).is_some_and(|(ch, _)| is_word_char(ch)) {
            return None;
        }
        if !self.contains(&bytes[start..word_end]) {
            return None;
        }
        let match_end = self.suffix_end(line, word_end)?;
        Some((word_end, match_end))
    }

    fn match_at(&self, line: &str, start: usize) -> Option<MatchResult> {
        let (word_end, match_end) = self.match_bounds_at(line, start)?;
        Some(self.match_result(start, word_end, match_end))
    }

    fn match_at_without_captures(&self, line: &str, start: usize) -> Option<MatchResult> {
        self.match_bounds_at(line, start)
            .map(|(_, end)| selection_match(start, end))
    }

    fn contains(&self, token: &[u8]) -> bool {
        let Ok(index) = self
            .buckets
            .binary_search_by_key(&token.len(), |bucket| bucket.len)
        else {
            return false;
        };
        let words = &self.buckets[index].words;
        if !self.case_insensitive {
            return words.contains(token);
        }
        const STACK: usize = 64;
        if token.len() <= STACK {
            let mut folded = [0u8; STACK];
            folded[..token.len()].copy_from_slice(token);
            let folded = &mut folded[..token.len()];
            folded.make_ascii_lowercase();
            words.contains(&folded[..])
        } else {
            let mut folded = token.to_vec();
            folded.make_ascii_lowercase();
            words.contains(folded.as_slice())
        }
    }

    fn suffix_end(&self, line: &str, word_end: usize) -> Option<usize> {
        match self.suffix {
            WordSetSuffix::None => Some(word_end),
            WordSetSuffix::OpenParenAfterOptionalSpace => {
                let mut position = word_end;
                while let Some((ch, next)) = char_at(line, position) {
                    if !ch.is_whitespace() {
                        break;
                    }
                    position = next;
                }
                (line.as_bytes().get(position) == Some(&b'(')).then_some(position + 1)
            }
        }
    }

    fn match_result(&self, start: usize, word_end: usize, match_end: usize) -> MatchResult {
        let mut captures = vec![None; self.capture_count];
        captures[0] = Some(start..match_end);
        if let Some(group) = self.capture_group
            && let Some(slot) = captures.get_mut(group as usize)
        {
            *slot = Some(start..word_end);
        }
        MatchResult {
            start,
            end: match_end,
            captures,
        }
    }
}

fn word_set_min_words() -> usize {
    4
}

fn word_set_spec(ast: &Ast, flags: RegexFlags) -> Option<WordSetSpec> {
    match ast {
        Ast::Flags {
            flags: scoped_flags,
            child,
        } => word_set_spec(child, *scoped_flags),
        Ast::Concat(nodes) => {
            // A bare option switch scopes the remainder of its enclosing
            // subexpression. `\b(?i)(foo|bar)\b` therefore has a default
            // boundary prefix followed by one insensitive remainder node.
            if let [
                prefix,
                Ast::Flags {
                    flags: scoped,
                    child,
                },
            ] = nodes.as_slice()
                && let Ast::Concat(remainder) = child.as_ref()
            {
                return word_set_spec_from_concat(
                    std::iter::once(prefix).chain(remainder.iter()),
                    *scoped,
                );
            }
            word_set_spec_from_concat(nodes.iter(), flags)
        }
        _ => None,
    }
}

fn word_set_spec_from_concat<'a>(
    nodes: impl Iterator<Item = &'a Ast>,
    flags: RegexFlags,
) -> Option<WordSetSpec> {
    let significant = nodes
        .filter(|node| !matches!(node, Ast::Empty))
        .collect::<Vec<_>>();
    if significant.len() < 3 {
        return None;
    }
    let mut effective_flags = snapshot_flags(significant[0]).unwrap_or(flags);
    if !matches!(
        unwrap_snapshot(significant[0]),
        Ast::Anchor(AnchorKind::WordBoundary)
    ) {
        return None;
    }
    if !matches!(
        unwrap_snapshot(significant[2]),
        Ast::Anchor(AnchorKind::WordBoundary)
    ) {
        return None;
    }
    let mut body = unwrap_snapshot(significant[1]);
    if let Ast::Flags {
        flags: scoped_flags,
        child,
    } = body
    {
        effective_flags = *scoped_flags;
        body = child.as_ref();
    } else if let Some(scoped_flags) = uniform_snapshot_flags(body) {
        if snapshot_flags(significant[0]).is_some() && effective_flags != scoped_flags {
            return None;
        }
        effective_flags = scoped_flags;
    } else if contains_snapshot(body) {
        return None;
    }
    let suffix = word_set_suffix(&significant[3..])?;
    let (alternation, capture_group) = match body {
        Ast::Group {
            index,
            child,
            name: None,
        } => (child.as_ref(), *index),
        Ast::Alternation(_) => (body, None),
        _ => return None,
    };
    let Ast::Alternation(branches) = alternation else {
        return None;
    };
    let mut words = Vec::with_capacity(branches.len());
    for branch in branches {
        let variants = word_variants(branch, effective_flags.case_insensitive)?;
        for word in variants {
            if word.is_empty() || !word.bytes().all(is_ascii_word_byte) {
                return None;
            }
            words.push(word);
        }
    }
    Some(WordSetSpec {
        words,
        case_insensitive: effective_flags.case_insensitive,
        suffix,
        capture_group,
    })
}

fn uniform_snapshot_flags(ast: &Ast) -> Option<RegexFlags> {
    match ast {
        Ast::Flags { flags, .. } => Some(*flags),
        Ast::Alternation(nodes) | Ast::Concat(nodes) => {
            let mut flags = None;
            for node in nodes {
                let node_flags = uniform_snapshot_flags(node)?;
                if flags.is_some_and(|flags| flags != node_flags) {
                    return None;
                }
                flags = Some(node_flags);
            }
            flags
        }
        Ast::Group { child, .. } => uniform_snapshot_flags(child),
        _ => None,
    }
}

fn snapshot_flags(ast: &Ast) -> Option<RegexFlags> {
    let Ast::Flags { flags, .. } = ast else {
        return None;
    };
    Some(*flags)
}

fn unwrap_snapshot(ast: &Ast) -> &Ast {
    if let Ast::Flags { child, .. } = ast {
        child
    } else {
        ast
    }
}

fn contains_snapshot(ast: &Ast) -> bool {
    match ast {
        Ast::Flags { .. } => true,
        Ast::Concat(nodes) | Ast::Alternation(nodes) => nodes.iter().any(contains_snapshot),
        Ast::Repeat { node, .. }
        | Ast::Group { child: node, .. }
        | Ast::Look { child: node, .. } => contains_snapshot(node),
        Ast::Conditional {
            matched, unmatched, ..
        } => contains_snapshot(matched) || contains_snapshot(unmatched),
        _ => false,
    }
}

fn word_set_suffix(nodes: &[&Ast]) -> Option<WordSetSuffix> {
    let nodes = nodes
        .iter()
        .map(|node| unwrap_snapshot(node))
        .collect::<Vec<_>>();
    match nodes.as_slice() {
        [] => Some(WordSetSuffix::None),
        [
            Ast::Repeat {
                node,
                min: 0,
                max: None,
                possessive: false,
                ..
            },
            Ast::Literal(literal),
        ] if literal == "(" && is_perl_space_class(unwrap_snapshot(node)) => {
            Some(WordSetSuffix::OpenParenAfterOptionalSpace)
        }
        _ => None,
    }
}

fn is_perl_space_class(ast: &Ast) -> bool {
    let Ast::Class(class) = ast else {
        return false;
    };
    !class.negated
        && class.intersections.is_empty()
        && matches!(
            class.atoms.as_slice(),
            [ClassAtom::Perl(PerlClassKind::Space)]
        )
}

/// Words a set branch spells under the set-wide case mode. Capturing groups
/// inside a branch and nested scopes with another case mode cannot be
/// represented by a word set.
fn word_variants(ast: &Ast, case_insensitive: bool) -> Option<Vec<String>> {
    match ast {
        Ast::Empty => Some(vec![String::new()]),
        Ast::Literal(literal) => Some(vec![literal.as_str().to_owned()]),
        Ast::Group {
            child,
            name: None,
            index: None,
        } => word_variants(child, case_insensitive),
        Ast::Flags { flags, child } if flags.case_insensitive == case_insensitive => {
            word_variants(child, case_insensitive)
        }
        Ast::Concat(nodes) => {
            let mut variants = vec![String::new()];
            for node in nodes {
                let part = word_variants(node, case_insensitive)?;
                if variants.len().saturating_mul(part.len()) > 8 {
                    return None;
                }
                let mut next = Vec::with_capacity(variants.len() * part.len());
                for prefix in &variants {
                    for suffix in &part {
                        let mut combined = prefix.clone();
                        combined.push_str(suffix);
                        next.push(combined);
                    }
                }
                variants = next;
            }
            Some(variants)
        }
        Ast::Repeat {
            node,
            min: 0,
            max: Some(1),
            possessive: false,
            atomic: false,
            ..
        } => {
            let mut variants = vec![String::new()];
            variants.extend(word_variants(node, case_insensitive)?);
            Some(variants)
        }
        _ => None,
    }
}

fn is_ascii_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn ascii_word_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while bytes.get(end).is_some_and(|byte| is_ascii_word_byte(*byte)) {
        end += 1;
    }
    end
}

fn is_word_char(ch: char) -> bool {
    is_unicode_word_char(ch)
}

/// Native "fast path" matcher. Previously backed by regex-automata; now uses
/// literal specializations plus the AST fallback VM
/// with a required-literal prefilter.
#[derive(Debug, Clone)]
pub struct AutomataMatcher {
    engine: NativeEngine,
    translation: Translation,
    generic_prefilter: bool,
}

impl AutomataMatcher {
    pub fn new(pattern: &str) -> Result<Self, AutomataBuildError> {
        let translation = translate(pattern);
        Self::from_translation(translation)
    }

    pub fn from_translation(translation: Translation) -> Result<Self, AutomataBuildError> {
        let engine = specialized_engine(&translation).unwrap_or_else(|| {
            // Match against the original Oniguruma pattern so anchors/classes
            // keep AST semantics (the translated spelling is diagnostic-only).
            NativeEngine::Vm(FallbackMatcher::from_parsed(
                Arc::clone(&translation.parsed),
                super::backtrack::DEFAULT_STEP_BUDGET,
            ))
        });
        // Native specializations already carry an exact literal/start-byte
        // search, so only VM-backed matchers consult the shared generic
        // prefilter retained by the immutable analysis.
        let generic_prefilter = matches!(&engine, NativeEngine::Vm(_));
        if !generic_prefilter {
            translation.parsed.initialize_analysis();
        }
        Ok(Self {
            engine,
            translation,
            generic_prefilter,
        })
    }

    /// Build only when a bounded native specialization recognizes the AST.
    /// This lets fallback-routed patterns (notably fixed-width separator
    /// lookarounds around huge symbol inventories) bypass the general VM
    /// without relabeling every fallback expression as an automata matcher.
    pub(crate) fn from_specialized_translation(
        translation: Translation,
    ) -> Result<Self, Translation> {
        let Some(engine) = specialized_engine(&translation) else {
            return Err(translation);
        };
        translation.parsed.initialize_analysis();
        Ok(Self {
            engine,
            translation,
            generic_prefilter: false,
        })
    }

    pub fn translation(&self) -> &Translation {
        &self.translation
    }

    pub fn is_simple(&self) -> bool {
        matches!(self.engine, NativeEngine::Simple(_))
    }

    pub fn is_word_set(&self) -> bool {
        matches!(self.engine, NativeEngine::WordSet(_))
    }

    pub(crate) fn unanchored_literal(&self) -> Option<&str> {
        match &self.engine {
            NativeEngine::Simple(matcher) => matcher.unanchored_literal(),
            NativeEngine::WordSet(_) => None,
            NativeEngine::SymbolSet(_) => None,
            NativeEngine::DelimitedFields(_) => None,
            NativeEngine::NixUri(_) => None,
            NativeEngine::Vm(_) => None,
        }
    }

    pub(crate) fn restricted_start_bytes(&self) -> Option<Vec<u8>> {
        match &self.engine {
            NativeEngine::Simple(matcher) => matcher
                .unanchored_literal()
                .and_then(|literal| literal.as_bytes().first().copied())
                .map(|byte| vec![byte]),
            NativeEngine::WordSet(matcher) => Some(matcher.start_bytes.clone()),
            NativeEngine::SymbolSet(matcher) => Some(matcher.start_bytes.clone()),
            NativeEngine::DelimitedFields(_) => None,
            NativeEngine::NixUri(_) => Some((b'A'..=b'Z').chain(b'a'..=b'z').collect()),
            NativeEngine::Vm(matcher) => matcher.restricted_start_bytes(),
        }
    }

    pub fn prefilter_may_match(&self, line: &str, from: usize) -> Option<bool> {
        let prefilter = self
            .generic_prefilter
            .then(|| self.translation.parsed.prefilter())?;
        prefilter
            .is_enabled()
            .then(|| prefilter.may_match(line, from))
    }

    pub(crate) fn is_vm(&self) -> bool {
        matches!(self.engine, NativeEngine::Vm(_))
    }

    /// Like [`Matcher::find`], but a VM search cut short by its step budget
    /// is reported as an error instead of reading as no match.
    pub(crate) fn find_report(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
    ) -> Result<(Option<MatchResult>, Option<usize>), super::FallbackError> {
        match &self.engine {
            NativeEngine::Vm(matcher) => {
                if !anchor_permits_search(self.translation.anchor_strategy, from, ctx, line) {
                    return Ok((None, None));
                }
                matcher.try_find(line, from, ctx).map(|report| {
                    let steps =
                        report.steps + search_span_steps(line, from, report.result.as_ref());
                    (report.result, Some(steps))
                })
            }
            _ => {
                let result = self.find(line, from, ctx);
                let steps = search_span_steps(line, from, result.as_ref());
                Ok((result, Some(steps)))
            }
        }
    }

    /// Bytes a native attempt at `start` read to return `result`: a match
    /// reads its own span, and a failed attempt at most the pattern's own
    /// length, except a URI's scheme and body runs, which may be long.
    fn native_attempt_bytes(
        &self,
        line: &str,
        start: usize,
        result: Option<&MatchResult>,
    ) -> usize {
        match (result, &self.engine) {
            (Some(result), _) => result.end.saturating_sub(start),
            (None, NativeEngine::NixUri(_)) => {
                NixUriMatcher::scan_at(line, start).err().unwrap_or(0)
            }
            (None, _) => 0,
        }
    }

    pub(crate) fn find_report_for_selection(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
    ) -> Result<(Option<MatchResult>, Option<usize>), super::FallbackError> {
        let result = match &self.engine {
            NativeEngine::Simple(matcher) => matcher.find(line, from, ctx),
            NativeEngine::WordSet(matcher) => matcher.find(line, from),
            NativeEngine::SymbolSet(matcher) => matcher.find(line, from),
            NativeEngine::DelimitedFields(matcher) => matcher.find(line, from),
            NativeEngine::NixUri(matcher) => matcher.find(line, from),
            NativeEngine::Vm(matcher) => {
                if !anchor_permits_search(self.translation.anchor_strategy, from, ctx, line) {
                    return Ok((None, None));
                }
                return matcher
                    .try_find_for_selection(line, from, ctx)
                    .map(|report| {
                        let steps =
                            report.steps + search_span_steps(line, from, report.result.as_ref());
                        (report.result, Some(steps))
                    });
            }
        };
        let steps = search_span_steps(line, from, result.as_ref());
        Ok((result, Some(steps)))
    }

    pub(crate) fn find_report_at(
        &self,
        line: &str,
        start: usize,
        ctx: AnchorContext,
    ) -> Result<(Option<MatchResult>, Option<usize>), super::FallbackError> {
        if !anchor_permits_at(self.translation.anchor_strategy, start, ctx, line) {
            return Ok((None, None));
        }
        let result = match &self.engine {
            NativeEngine::Simple(matcher) => matcher.match_at(line, start),
            NativeEngine::WordSet(matcher) => matcher.match_at(line, start),
            NativeEngine::SymbolSet(matcher) => matcher.match_at(line, start),
            NativeEngine::DelimitedFields(matcher) => matcher.match_at(line, start),
            NativeEngine::NixUri(matcher) => matcher.match_at(line, start),
            NativeEngine::Vm(matcher) => {
                return matcher
                    .try_find_at(line, start, ctx)
                    .map(|report| (report.result, Some(report.steps)));
            }
        };
        let steps = native_steps(self.native_attempt_bytes(line, start, result.as_ref()));
        Ok((result, Some(steps)))
    }

    pub(crate) fn selection_prefilter_viable(
        &self,
        line: &str,
        start: usize,
        scratch: &mut super::bytecode::BytecodeScratch,
    ) -> bool {
        match &self.engine {
            NativeEngine::Vm(matcher) => matcher.selection_prefilter_viable(line, start, scratch),
            _ => true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_at_for_selection_with_scratch(
        &self,
        line: &str,
        start: usize,
        ctx: AnchorContext,
        materialize_specialized_captures: bool,
        scratch: &mut super::bytecode::BytecodeScratch,
        prevalidated: bool,
        budget: &mut super::backtrack::StepBudget,
    ) -> Result<Option<MatchResult>, super::FallbackError> {
        if !anchor_permits_at(self.translation.anchor_strategy, start, ctx, line) {
            return Ok(None);
        }
        let result = match &self.engine {
            NativeEngine::Simple(matcher) => {
                if materialize_specialized_captures {
                    matcher.match_at(line, start)
                } else {
                    matcher.match_at_without_captures(line, start)
                }
            }
            NativeEngine::WordSet(matcher) => {
                if materialize_specialized_captures {
                    matcher.match_at(line, start)
                } else {
                    matcher.match_at_without_captures(line, start)
                }
            }
            NativeEngine::SymbolSet(matcher) => {
                if materialize_specialized_captures {
                    matcher.match_at(line, start)
                } else {
                    matcher.match_at_without_captures(line, start)
                }
            }
            NativeEngine::DelimitedFields(matcher) => {
                if materialize_specialized_captures {
                    matcher.match_at(line, start)
                } else {
                    matcher.match_at_without_captures(line, start)
                }
            }
            NativeEngine::NixUri(matcher) => {
                if materialize_specialized_captures {
                    matcher.match_at(line, start)
                } else {
                    matcher.match_at_without_captures(line, start)
                }
            }
            NativeEngine::Vm(matcher) => {
                return matcher
                    .try_find_at_for_selection(line, start, ctx, scratch, prevalidated, budget)
                    .map(|report| report.result);
            }
        };
        // A set search may attempt every entry at every start, so native
        // attempts draw on its budget like the VM's.
        budget
            .charge(native_steps(self.native_attempt_bytes(
                line,
                start,
                result.as_ref(),
            )))
            .map_err(|_| super::FallbackError::BudgetExceeded {
                steps: budget.used(),
            })?;
        Ok(result)
    }
}

fn specialized_engine(translation: &Translation) -> Option<NativeEngine> {
    if let Some(simple) = SimpleMatcher::try_from_translation(translation) {
        Some(NativeEngine::Simple(simple))
    } else if let Some(word_set) = WordSetMatcher::try_from_translation(translation) {
        Some(NativeEngine::WordSet(word_set))
    } else if let Some(symbol_set) = SymbolSetMatcher::try_from_translation(translation) {
        Some(NativeEngine::SymbolSet(symbol_set))
    } else if let Some(fields) = DelimitedFieldsMatcher::try_from_translation(translation) {
        Some(NativeEngine::DelimitedFields(fields))
    } else {
        NixUriMatcher::try_from_translation(translation).map(NativeEngine::NixUri)
    }
}

impl Matcher for AutomataMatcher {
    fn find(&self, line: &str, from: usize, ctx: AnchorContext) -> Option<MatchResult> {
        match &self.engine {
            NativeEngine::Simple(matcher) => matcher.find(line, from, ctx),
            NativeEngine::WordSet(matcher) => matcher.find(line, from),
            NativeEngine::SymbolSet(matcher) => matcher.find(line, from),
            NativeEngine::DelimitedFields(matcher) => matcher.find(line, from),
            NativeEngine::NixUri(matcher) => matcher.find(line, from),
            NativeEngine::Vm(matcher) => {
                // Anchor strategies previously enforced by regex-automata Input
                // spans. The VM also re-checks anchors, but bail early when the
                // strategy makes a match impossible.
                if !anchor_permits_search(self.translation.anchor_strategy, from, ctx, line) {
                    return None;
                }
                // FallbackMatcher applies its own prefilter; skip a redundant
                // outer check for the Vm path to avoid double work.
                matcher.find(line, from, ctx)
            }
        }
    }
}

fn anchor_permits_search(
    strategy: AnchorStrategy,
    from: usize,
    ctx: AnchorContext,
    line: &str,
) -> bool {
    match strategy {
        AnchorStrategy::None => true,
        AnchorStrategy::TextStartGuard => ctx.allow_a && from == 0,
        AnchorStrategy::LineStartGuard => from == 0,
        AnchorStrategy::ContinuationGuard => {
            ctx.allow_g && ctx.g_pos >= from && line.is_char_boundary(ctx.g_pos)
        }
        // Non-leading anchors are handled inside the VM.
        AnchorStrategy::Fallback => true,
    }
}

fn anchor_permits_at(
    strategy: AnchorStrategy,
    start: usize,
    ctx: AnchorContext,
    line: &str,
) -> bool {
    match strategy {
        AnchorStrategy::ContinuationGuard => {
            ctx.allow_g && ctx.g_pos == start && line.is_char_boundary(start)
        }
        _ => anchor_permits_search(strategy, start, ctx, line),
    }
}

/// Distinct start classes reported by [`position_class_bit`].
const START_CLASS_COUNT: usize = 8;

fn entry_words(entries: usize) -> usize {
    entries.div_ceil(64)
}

/// Bitmap view of an ordered candidate list, over entry indexes in runs of
/// [`entry_words`] words. The entries worth attempting at a start are the
/// intersection of the start byte's row (unrestricted entries plus those
/// whose start bytes include it) and the start class's mask, so the scan
/// visits only admissible entries, already in index order.
#[derive(Debug, Clone)]
struct EntryDispatch {
    words: usize,
    /// Unrestricted entries; the candidates at the end of the line.
    end_row: Box<[u64]>,
    /// Row index per start byte. Each byte adds at most one row, so indexes
    /// fit in a byte.
    byte_rows: Box<[u8]>,
    rows: Box<[u64]>,
    /// One run per start class (see `start_class`).
    class_masks: Box<[u64]>,
}

impl EntryDispatch {
    fn new(
        unrestricted: &[u32],
        start_byte_entries: &StartByteBuckets,
        start_class_masks: &[u8],
    ) -> Self {
        let words = entry_words(start_class_masks.len());
        let set = |row: &mut [u64], idx: usize| row[idx / 64] |= 1 << (idx % 64);
        let mut end_row = vec![0u64; words];
        for &idx in unrestricted {
            set(&mut end_row, idx as usize);
        }
        let mut rows = Vec::new();
        let mut byte_rows = vec![0u8; 256];
        if words > 0 {
            let mut end_row_index = None;
            let mut row = vec![0u64; words];
            for byte in 0..=u8::MAX {
                let bucket = start_byte_entries.get(byte);
                let push = |rows: &mut Vec<u64>, row: &[u64]| {
                    rows.extend_from_slice(row);
                    u8::try_from(rows.len() / words - 1).expect("each byte adds at most one row")
                };
                byte_rows[usize::from(byte)] = if bucket.is_empty() {
                    *end_row_index.get_or_insert_with(|| push(&mut rows, &end_row))
                } else {
                    row.copy_from_slice(&end_row);
                    for &idx in bucket {
                        set(&mut row, idx as usize);
                    }
                    // Adjacent bytes (letter and digit ranges) usually share
                    // a row.
                    let previous = byte
                        .checked_sub(1)
                        .map(|previous| byte_rows[usize::from(previous)]);
                    match previous {
                        Some(previous)
                            if rows[usize::from(previous) * words..][..words] == row[..] =>
                        {
                            previous
                        }
                        _ => push(&mut rows, &row),
                    }
                };
            }
        }
        let mut class_masks = vec![0u64; words * START_CLASS_COUNT];
        for (idx, &mask) in start_class_masks.iter().enumerate() {
            let mut mask = mask;
            while mask != 0 {
                let class = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                set(&mut class_masks[class * words..][..words], idx);
            }
        }
        Self {
            words,
            end_row: end_row.into_boxed_slice(),
            byte_rows: byte_rows.into_boxed_slice(),
            rows: rows.into_boxed_slice(),
            class_masks: class_masks.into_boxed_slice(),
        }
    }

    fn retained_heap_bytes(&self) -> usize {
        self.byte_rows.len().saturating_add(
            self.end_row
                .len()
                .saturating_add(self.rows.len())
                .saturating_add(self.class_masks.len())
                .saturating_mul(std::mem::size_of::<u64>()),
        )
    }

    /// Candidate row and class mask for a start with byte `byte` (`None` at
    /// the end of the line) and start-class bit `position_class`.
    #[inline]
    fn at(&self, byte: Option<u8>, position_class: u8) -> (&[u64], &[u64]) {
        let row = match byte {
            Some(byte) => {
                let row = usize::from(self.byte_rows[usize::from(byte)]);
                &self.rows[row * self.words..][..self.words]
            }
            None => &self.end_row[..],
        };
        let class = position_class.trailing_zeros() as usize;
        (row, &self.class_masks[class * self.words..][..self.words])
    }

    #[cfg(test)]
    fn disable_start_class_gate(&mut self) {
        self.class_masks.fill(u64::MAX);
    }
}

/// Set entries whose required-literal prefilter found no occurrence in the
/// rest of the line. Such an entry cannot match at the recorded start or any
/// later one, so the bit holds for every start at or after `watermark`.
#[derive(Debug, Clone, Default)]
struct ExhaustedEntries {
    set_id: u64,
    line_generation: u64,
    watermark: usize,
    words: Vec<u64>,
}

impl ExhaustedEntries {
    #[inline]
    fn contains(&self, idx: usize) -> bool {
        self.words[idx / 64] & (1 << (idx % 64)) != 0
    }

    #[inline]
    fn insert(&mut self, idx: usize, start: usize) {
        self.words[idx / 64] |= 1 << (idx % 64);
        self.watermark = self.watermark.max(start);
    }
}

const EXHAUSTED_MEMO_SLOTS: usize = 8;

/// Scratch-owned memo carrying [`ExhaustedEntries`] across searches of the
/// same line. The tokenizer re-searches a line from successive token ends,
/// often alternating between a few candidate sets, so a small direct-mapped
/// table keyed by set identity keeps rediscovering exhaustion off the hot
/// path. A slot is reused only for the same set, the same line generation,
/// and a search start at or after every recorded exhaustion point.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExhaustedEntryMemo {
    slots: [ExhaustedEntries; EXHAUSTED_MEMO_SLOTS],
}

impl ExhaustedEntryMemo {
    fn take(
        &mut self,
        set_id: u64,
        line_generation: u64,
        start: usize,
        words: usize,
    ) -> ExhaustedEntries {
        let slot = &mut self.slots[set_id as usize % EXHAUSTED_MEMO_SLOTS];
        let mut entries = std::mem::take(slot);
        if entries.set_id != set_id
            || entries.line_generation != line_generation
            || entries.watermark > start
            || entries.words.len() != words
        {
            entries.set_id = set_id;
            entries.line_generation = line_generation;
            entries.watermark = 0;
            entries.words.clear();
            entries.words.resize(words, 0);
        }
        entries
    }

    fn restore(&mut self, entries: ExhaustedEntries) {
        let slot = entries.set_id as usize % EXHAUSTED_MEMO_SLOTS;
        self.slots[slot] = entries;
    }
}

#[derive(Debug, Clone, Copy)]
enum PatternEntry {
    Literal,
    Matcher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontierBuildPolicy {
    Auto,
    #[cfg(test)]
    Force,
}

#[derive(Debug, Clone)]
struct CandidateFrontier {
    scanner: Scanner,
    opaque_dispatch: EntryDispatch,
    opaque_start_prefilter: Option<StartBytePrefilter>,
}

/// Compact immutable byte → candidate-index adjacency table.
///
/// Candidate sets used to retain 256 independent `Vec` headers (6 KiB on a
/// 64-bit target) plus one allocation for every populated byte. A tokenizer
/// can retain thousands of candidate sets, so the empty headers alone could
/// dominate engine memory. One offset table and one contiguous index slice
/// preserve ordered lookup while substantially improving locality.
#[derive(Debug, Clone)]
struct StartByteBuckets {
    offsets: [u32; 257],
    entries: Box<[u32]>,
}

impl StartByteBuckets {
    fn retained_heap_bytes(&self) -> usize {
        self.entries
            .len()
            .saturating_mul(std::mem::size_of::<u32>())
    }

    fn from_patterns(patterns: &[Arc<super::CompiledPattern>]) -> (Self, Vec<u32>) {
        let mut counts = [0u32; 256];
        let mut unrestricted = Vec::new();
        for (index, pattern) in patterns.iter().enumerate() {
            let index = u32::try_from(index).expect("candidate index fits in u32");
            if !for_each_pattern_start_byte(pattern, |byte| {
                counts[byte as usize] = counts[byte as usize]
                    .checked_add(1)
                    .expect("candidate bucket count fits in u32");
            }) {
                unrestricted.push(index);
            }
        }

        let mut offsets = [0u32; 257];
        for byte in 0..256 {
            offsets[byte + 1] = offsets[byte]
                .checked_add(counts[byte])
                .expect("candidate bucket offsets fit in u32");
        }
        let mut cursors: [u32; 256] = offsets[..256]
            .try_into()
            .expect("candidate offset prefix has 256 entries");
        let mut entries = vec![0u32; offsets[256] as usize];
        for (index, pattern) in patterns.iter().enumerate() {
            let index = u32::try_from(index).expect("candidate index fits in u32");
            for_each_pattern_start_byte(pattern, |byte| {
                let cursor = &mut cursors[byte as usize];
                entries[*cursor as usize] = index;
                *cursor += 1;
            });
        }
        (
            Self {
                offsets,
                entries: entries.into_boxed_slice(),
            },
            unrestricted,
        )
    }

    fn from_vecs(buckets: Vec<Vec<u32>>) -> Self {
        debug_assert_eq!(buckets.len(), usize::from(u8::MAX) + 1);
        let mut offsets = [0u32; 257];
        let total = buckets.iter().map(Vec::len).sum();
        let mut entries = Vec::with_capacity(total);
        for (byte, bucket) in buckets.into_iter().enumerate() {
            offsets[byte] = u32::try_from(entries.len()).expect("candidate bucket fits in u32");
            entries.extend(bucket);
        }
        offsets[256] = u32::try_from(entries.len()).expect("candidate bucket fits in u32");
        Self {
            offsets,
            entries: entries.into_boxed_slice(),
        }
    }

    #[inline]
    fn get(&self, byte: u8) -> &[u32] {
        let index = byte as usize;
        let start = self.offsets[index] as usize;
        let end = self.offsets[index + 1] as usize;
        &self.entries[start..end]
    }
}

fn for_each_pattern_start_byte(
    pattern: &super::CompiledPattern,
    mut visit: impl FnMut(u8),
) -> bool {
    if let Some(literal) = pattern.unanchored_literal() {
        if let Some(byte) = literal.as_bytes().first().copied() {
            visit(byte);
            return true;
        }
        return false;
    }
    let Some(bytes) = pattern.restricted_start_bytes() else {
        return false;
    };
    for byte in bytes {
        visit(*byte);
    }
    true
}

#[derive(Debug, Clone)]
struct StartBytePrefilter {
    bytes: Vec<u8>,
    bitmap: [u64; 4],
}

/// Step budget of a set search outside the tokenizer, which passes its own.
const DEFAULT_SET_SEARCH_STEPS: usize = 2_000_000;

/// Bytes a native engine reads, charged as one regex step. Native engines
/// compare bytes or run memchr, many bytes to a backtracking step's cost, but
/// nothing else bounds how often a grammar runs them: a line can search every
/// candidate from every token start. Charging what each search or attempt
/// read keeps that inside the line and call budgets.
const NATIVE_BYTES_PER_STEP: usize = 16;

/// Steps charged for a native search or attempt that read `bytes`.
fn native_steps(bytes: usize) -> usize {
    1 + bytes / NATIVE_BYTES_PER_STEP
}

/// Steps charged for the reading a search from `from` does outside any step
/// count, up to its match's end or the end of the line: a native engine's
/// whole search, or the prefilter and start-byte skips around the VM's
/// attempts. A line can search each of thousands of candidates from every
/// token start, and each search may read the rest of the line.
pub(crate) fn search_span_steps(line: &str, from: usize, result: Option<&MatchResult>) -> usize {
    native_steps(
        result
            .map_or(line.len(), |result| result.end)
            .saturating_sub(from),
    )
}

/// Scanner work charged as one regex step. A unit of work is a thread
/// stepped, an epsilon instruction followed, or a start examined: a few
/// comparisons, measured at 1.5 to 3.5 ns. A frontier search can rescan the
/// same suffix from every token start, so this is what bounds a line's
/// scanning: the line limit allows 0.1 to 0.25 s of it.
const SCANNER_WORK_PER_STEP: usize = 4;

/// Outcome of one [`PatternSetMatcher`] search. Its steps are the ones it
/// charged to the caller's budget.
#[derive(Debug, Default)]
pub(crate) struct SetSearch {
    /// Winning entry and its selection result.
    pub(crate) found: Option<(usize, MatchResult)>,
    /// Some attempt was cut short, or the search ran out of budget before it
    /// could finish. The selection is then not exact.
    pub(crate) budget_killed: bool,
    /// First entry whose attempt was cut short.
    pub(crate) killed_entry: Option<usize>,
    /// Entry attempts run on the budgeted VM.
    pub(crate) vm_attempts: u32,
    /// Entry attempts run by native matchers, plus whole-set native scans.
    pub(crate) native_attempts: u32,
    /// Entries whose attempt was cut short, skipped for the rest of the
    /// search; empty until the first kill.
    killed: Vec<u64>,
}

impl SetSearch {
    #[inline]
    fn killed_word(&self, word: usize) -> u64 {
        self.killed.get(word).copied().unwrap_or(0)
    }

    fn kill(&mut self, index: usize, entries: usize) {
        self.budget_killed = true;
        self.killed_entry.get_or_insert(index);
        if self.killed.is_empty() {
            self.killed.resize(entry_words(entries), 0);
        }
        self.killed[index / 64] |= 1 << (index % 64);
    }

    /// Whether an attempt was cut short and the shared budget is spent:
    /// every later attempt that needs a step would be cut short at once, so
    /// the search stops.
    fn is_stopped(&self, budget: &StepBudget) -> bool {
        self.budget_killed && budget.is_exhausted()
    }
}

/// Runs the scanner within what `budget` has left, charging its work. A
/// scan that runs out stops, exhausts the budget, and marks the search cut
/// short; one that finishes just past it keeps its result but is marked
/// cut short too.
fn scan(
    scanner: &Scanner,
    line: &str,
    from: usize,
    ctx: AnchorContext,
    scratch: &mut super::bytecode::BytecodeScratch,
    budget: &mut StepBudget,
    search: &mut SetSearch,
) -> Option<super::scanner::ScanMatch> {
    let scratch = scratch.scanner();
    let limit = budget.remaining().saturating_mul(SCANNER_WORK_PER_STEP);
    let scanned = scanner.find_within(line, from, ctx, scratch, limit);
    let charged = budget.charge(scratch.take_work().div_ceil(SCANNER_WORK_PER_STEP));
    if scanned.is_err() || charged.is_err() {
        let _ = budget.charge(budget.remaining());
        search.budget_killed = true;
    }
    scanned.ok().flatten()
}

/// Native multi-pattern matcher. Leftmost match wins; on equal start offsets
/// the lowest pattern index wins (regex-automata compatible).
#[derive(Debug, Clone)]
pub struct PatternSetMatcher {
    /// Process-unique identity keying the scratch [`ExhaustedEntryMemo`].
    /// Clones share it: they select over the same compiled patterns.
    id: u64,
    compiled: Arc<[Arc<super::CompiledPattern>]>,
    entries: Vec<PatternEntry>,
    dispatch: EntryDispatch,
    start_prefilter: Option<StartBytePrefilter>,
    /// Per-entry separator skip gates (see `skip_prefix`); `None` entries
    /// are always attempted.
    skip_gates: Vec<Option<super::skip_prefix::SkipGate>>,
    /// Present when every pattern is a pure unanchored literal.
    literal_set: Option<LiteralSet>,
    /// Shared ordered NFA for candidate sets wholly inside the regular subset.
    scanner: Option<Scanner>,
    /// Exact mixed frontier: regular candidates are scanned together, and the
    /// opaque candidates are searched only as far as the regular bound they can
    /// still beat. Candidate indexes are always the original grammar order.
    frontier: Option<CandidateFrontier>,
    #[cfg(test)]
    force_regular_replay_failure: Option<usize>,
}

impl PatternSetMatcher {
    /// Heap allocations uniquely retained by the selector. The shared
    /// compiled-pattern Arc slice is charged by the owning candidate blueprint.
    pub(crate) fn retained_heap_bytes(&self) -> usize {
        let entry_bytes = self
            .entries
            .capacity()
            .saturating_mul(std::mem::size_of::<PatternEntry>());
        let skip_gate_size = std::mem::size_of::<Option<super::skip_prefix::SkipGate>>();
        let skip_gate_bytes = self.skip_gates.capacity().saturating_mul(skip_gate_size);
        let mut bytes = entry_bytes
            .saturating_add(self.dispatch.retained_heap_bytes())
            .saturating_add(skip_gate_bytes);
        if let Some(prefilter) = &self.start_prefilter {
            bytes = bytes.saturating_add(prefilter.retained_heap_bytes());
        }
        if let Some(literal_set) = &self.literal_set {
            bytes = bytes.saturating_add(literal_set.retained_heap_bytes());
        }
        if let Some(scanner) = &self.scanner {
            bytes = bytes.saturating_add(scanner.retained_heap_bytes());
        }
        if let Some(frontier) = &self.frontier {
            bytes = bytes.saturating_add(frontier.retained_heap_bytes());
        }
        bytes
    }

    pub fn new(patterns: &[String]) -> Result<Self, AutomataBuildError> {
        let patterns = patterns
            .iter()
            .map(|pattern| Arc::new(super::CompiledPattern::new(pattern)))
            .collect::<Vec<_>>();
        Ok(Self::from_compiled(&patterns))
    }

    /// Builds the ordered set from already-compiled patterns. The tokenizer
    /// uses this path so constructing a candidate set never reparses regexes.
    pub fn from_compiled(patterns: &[Arc<super::CompiledPattern>]) -> Self {
        Self::from_shared_compiled(Arc::from(patterns))
    }

    pub(crate) fn from_shared_compiled(patterns: Arc<[Arc<super::CompiledPattern>]>) -> Self {
        Self::from_compiled_with_frontier_policy(patterns, FrontierBuildPolicy::Auto)
    }

    fn from_compiled_with_frontier_policy(
        patterns: Arc<[Arc<super::CompiledPattern>]>,
        frontier_policy: FrontierBuildPolicy,
    ) -> Self {
        let mut entries = Vec::with_capacity(patterns.len());
        let mut all_literals = Vec::with_capacity(patterns.len());
        let mut start_class_masks = Vec::with_capacity(patterns.len());
        let mut skip_gates = Vec::with_capacity(patterns.len());
        let masks_enabled = start_class_gate_enabled();
        let gates_enabled = skip_gate_enabled();
        let mut literals_only = true;
        let (start_byte_entries, unrestricted_entries) = StartByteBuckets::from_patterns(&patterns);
        for pattern in patterns.iter() {
            start_class_masks.push(if masks_enabled {
                pattern.start_class_mask()
            } else {
                super::start_class::START_CLASS_ALL
            });
            skip_gates.push(if gates_enabled {
                pattern.skip_gate().cloned()
            } else {
                None
            });
            if let Some(literal) = pattern.unanchored_literal() {
                let literal = literal.to_owned();
                if literals_only {
                    all_literals.push(literal.clone());
                }
                entries.push(PatternEntry::Literal);
            } else {
                literals_only = false;
                all_literals.clear();
                entries.push(PatternEntry::Matcher);
            }
        }
        let literal_set = if literals_only && !entries.is_empty() {
            Some(LiteralSet::new(all_literals))
        } else {
            None
        };
        let start_prefilter =
            StartBytePrefilter::from_buckets(&unrestricted_entries, &start_byte_entries);
        let (scanner, frontier) = if !literals_only && entries.len() > 1 {
            if frontier_explicitly_disabled() {
                (
                    Scanner::compile_with_hints(patterns.iter().enumerate().map(
                        |(index, pattern)| {
                            (index, pattern.parsed(), pattern.restricted_start_bytes())
                        },
                    ))
                    .ok(),
                    None,
                )
            } else {
                let regular = patterns
                    .iter()
                    .filter(|pattern| pattern.analysis().scanner_supported())
                    .count();
                let opaque = entries.len() - regular;
                if opaque == 0 {
                    (
                        Scanner::compile_with_hints(patterns.iter().enumerate().map(
                            |(index, pattern)| {
                                (index, pattern.parsed(), pattern.restricted_start_bytes())
                            },
                        ))
                        .ok(),
                        None,
                    )
                } else if regular != 0
                    && frontier_enabled(frontier_policy, entries.len(), regular, opaque)
                {
                    let (partial, failures) = Scanner::compile_partial_with_hints(
                        patterns.iter().enumerate().map(|(index, pattern)| {
                            (index, pattern.parsed(), pattern.restricted_start_bytes())
                        }),
                    );
                    let frontier = if partial.entry_count() != 0 {
                        let opaque_entries = failures
                            .into_iter()
                            .map(|failure| failure.pattern)
                            .collect::<Vec<_>>();
                        Some(CandidateFrontier::new(
                            partial,
                            &opaque_entries,
                            &patterns,
                            &start_class_masks,
                        ))
                    } else {
                        None
                    };
                    (None, frontier)
                } else {
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        static NEXT_SET_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dispatch = EntryDispatch::new(
            &unrestricted_entries,
            &start_byte_entries,
            &start_class_masks,
        );
        Self {
            id: NEXT_SET_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            compiled: patterns,
            entries,
            dispatch,
            start_prefilter,
            skip_gates,
            literal_set,
            scanner,
            frontier,
            #[cfg(test)]
            force_regular_replay_failure: None,
        }
    }

    #[cfg(test)]
    fn from_compiled_with_forced_frontier(patterns: &[Arc<super::CompiledPattern>]) -> Self {
        Self::from_compiled_with_frontier_policy(Arc::from(patterns), FrontierBuildPolicy::Force)
    }

    /// Admits every entry at every start class, for differential tests.
    #[cfg(test)]
    fn disable_start_class_gate(&mut self) {
        self.dispatch.disable_start_class_gate();
        if let Some(frontier) = &mut self.frontier {
            frontier.opaque_dispatch.disable_start_class_gate();
        }
    }

    #[cfg(test)]
    fn force_regular_replay_failure_for(&mut self, pattern: usize) {
        self.force_regular_replay_failure = Some(pattern);
    }

    pub fn find(&self, line: &str, from: usize) -> Option<(usize, MatchResult)> {
        self.find_with_context(line, from, AnchorContext::default())
    }

    pub fn find_with_context(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
    ) -> Option<(usize, MatchResult)> {
        let mut budget = StepBudget::new(DEFAULT_SET_SEARCH_STEPS);
        self.find_with_context_and_scratch(
            line,
            from,
            ctx,
            &mut super::bytecode::BytecodeScratch::default(),
            &mut budget,
        )
        .found
    }

    /// Ordered search for the leftmost match, lowest entry index first.
    ///
    /// Every attempt, scan, and replay in the search draws on `budget`, so the
    /// caller can charge the whole search to its own limits through
    /// [`StepBudget::used`]. One attempt may use at most its matcher's
    /// per-attempt budget; an attempt cut short drops that entry for the
    /// rest of this search, and once `budget` runs out the search stops. In
    /// both cases the report is flagged as budget-killed: the selection is no
    /// longer exact.
    pub(crate) fn find_with_context_and_scratch(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        budget: &mut StepBudget,
    ) -> SetSearch {
        let mut search = SetSearch::default();
        if !line.is_char_boundary(from) {
            return search;
        }
        if let Some(set) = &self.literal_set {
            search.native_attempts = 1;
            let found = set.find(line, from);
            let examined = found
                .map_or(line.len(), |(_, _, end)| end)
                .saturating_sub(from);
            if budget.charge(native_steps(examined)).is_err() {
                search.budget_killed = true;
            }
            search.found = found.map(|(idx, start, end)| {
                (
                    idx,
                    MatchResult {
                        start,
                        end,
                        // Pattern-set matching only selects a winner. The
                        // tokenizer replays captures for that one pattern, so
                        // allocating group zero here would be discarded.
                        captures: Vec::new(),
                    },
                )
            });
            return search;
        }
        search.found = if let Some(frontier) = &self.frontier {
            self.find_with_frontier(line, from, ctx, scratch, frontier, budget, &mut search)
        } else if scanner_candidate_enabled() && self.scanner.is_some() {
            self.find_with_scanner(line, from, ctx, scratch, budget, &mut search)
        } else {
            self.find_reference_with_buckets(
                line,
                from,
                ctx,
                scratch,
                &self.dispatch,
                self.start_prefilter.as_ref(),
                None,
                budget,
                &mut search,
            )
        };
        search
    }

    /// Ordered reference traversal: at each start (leftmost first) attempts
    /// the candidate entries `dispatch` admits there, in index order.
    #[allow(clippy::too_many_arguments)]
    fn find_reference_with_buckets(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        dispatch: &EntryDispatch,
        start_prefilter: Option<&StartBytePrefilter>,
        bound: Option<(usize, usize)>,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<(usize, MatchResult)> {
        let ascii_line = scratch.line_is_ascii(line);
        let start = match start_prefilter {
            Some(prefilter) => prefilter.next_start(line, from),
            None => Some(from),
        };
        let start = start?;
        let line_generation = scratch.line_generation(line);
        let words = entry_words(self.entries.len());
        let mut exhausted =
            scratch
                .exhausted_entries()
                .take(self.id, line_generation, start, words);
        let found = self.find_reference_from(
            line,
            start,
            ctx,
            scratch,
            dispatch,
            start_prefilter,
            bound,
            ascii_line,
            &mut exhausted,
            budget,
            search,
        );
        scratch.exhausted_entries().restore(exhausted);
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn find_reference_from(
        &self,
        line: &str,
        mut start: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        dispatch: &EntryDispatch,
        start_prefilter: Option<&StartBytePrefilter>,
        bound: Option<(usize, usize)>,
        ascii_line: bool,
        exhausted: &mut ExhaustedEntries,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<(usize, MatchResult)> {
        let mut skip_state = super::skip_prefix::SkipGateLineState::default();
        let mut line_has_comment: Option<bool> = None;
        let words = exhausted.words.len();
        debug_assert_eq!(dispatch.words, words);
        loop {
            if bound.is_some_and(|(bound_start, _)| start > bound_start) {
                break;
            }
            let position_class = position_class_bit(line, start);
            let (row, class_mask) =
                dispatch.at(line.as_bytes().get(start).copied(), position_class);
            let mut word_index = 0usize;
            // Admissible, not yet exhausted entries, one bitmap word at a
            // time. Exhaustion found during this start only concerns entries
            // already taken from `pending`.
            let mut pending = 0u64;
            loop {
                while pending == 0 && word_index < words {
                    pending = row[word_index]
                        & class_mask[word_index]
                        & !exhausted.words[word_index]
                        & !search.killed_word(word_index);
                    word_index += 1;
                }
                if pending == 0 {
                    break;
                }
                let idx = (word_index - 1) * 64 + pending.trailing_zeros() as usize;
                pending &= pending - 1;
                if let Some(gate) = &self.skip_gates[idx] {
                    match gate.decide(line, start, ctx, &mut skip_state) {
                        super::skip_prefix::SkipGateDecision::Allow => {}
                        super::skip_prefix::SkipGateDecision::Skip => continue,
                        super::skip_prefix::SkipGateDecision::NeedsCommentCheck => {
                            let has_comment = *line_has_comment
                                .get_or_insert_with(|| scratch.line_has_block_comment(line));
                            if !has_comment {
                                continue;
                            }
                        }
                    }
                }
                if bound.is_some_and(|(bound_start, bound_index)| {
                    start == bound_start && idx >= bound_index
                }) {
                    continue;
                }
                if matches!(self.entries[idx], PatternEntry::Matcher)
                    && !self.compiled[idx]
                        .matcher()
                        .selection_prefilter_viable(line, start, scratch)
                {
                    exhausted.insert(idx, start);
                    continue;
                }
                // Dispatch proved the start byte and UTF-8 boundary; the
                // required-literal check above proved the remaining guard.
                if let Some(result) =
                    self.match_entry_at(idx, line, start, ctx, scratch, true, budget, search)
                {
                    return Some((idx, result));
                }
                if search.is_stopped(budget) {
                    return None;
                }
            }
            if start == line.len() {
                break;
            }
            let next = start
                + if ascii_line {
                    1
                } else {
                    line[start..]
                        .chars()
                        .next()
                        .expect("start is before line end")
                        .len_utf8()
                };
            start = match start_prefilter {
                Some(prefilter) => prefilter.next_start(line, next),
                None => Some(next),
            }
            .unwrap_or(line.len());
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn find_with_frontier(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        frontier: &CandidateFrontier,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<(usize, MatchResult)> {
        let regular = scan(&frontier.scanner, line, from, ctx, scratch, budget, search);
        let opaque = self.find_reference_with_buckets(
            line,
            from,
            ctx,
            scratch,
            &frontier.opaque_dispatch,
            frontier.opaque_start_prefilter.as_ref(),
            regular.map(|selected| (selected.start, selected.pattern)),
            budget,
            search,
        );
        if opaque.is_some() || search.is_stopped(budget) {
            return opaque;
        }
        self.select_scanned(regular?, line, from, ctx, scratch, budget, search)
    }

    fn find_with_scanner(
        &self,
        line: &str,
        from: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<(usize, MatchResult)> {
        let scanner = self.scanner.as_ref()?;
        let selected = scan(scanner, line, from, ctx, scratch, budget, search)?;
        self.select_scanned(selected, line, from, ctx, scratch, budget, search)
    }

    /// Turns the scanner's pick into the selection: its own span when that
    /// is provably exact, else an exact replay of the picked entry. The
    /// scanner is a selector only, so if the replay disagrees (or a future
    /// scanner bug picks a non-authoritative endpoint), fall back to the
    /// exact reference traversal instead of reporting no match.
    #[allow(clippy::too_many_arguments)]
    fn select_scanned(
        &self,
        selected: super::scanner::ScanMatch,
        line: &str,
        from: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<(usize, MatchResult)> {
        if let Some(result) = self.exact_scanner_result(selected) {
            return Some((selected.pattern, result));
        }
        let replay = if selected.pattern < self.entries.len() {
            let result = self.match_entry_at(
                selected.pattern,
                line,
                selected.start,
                ctx,
                scratch,
                false,
                budget,
                search,
            );
            #[cfg(test)]
            {
                if self.force_regular_replay_failure == Some(selected.pattern) {
                    None
                } else {
                    result
                }
            }
            #[cfg(not(test))]
            {
                result
            }
        } else {
            None
        };
        match replay {
            Some(result)
                if result.start == selected.start
                    && result.end <= line.len()
                    && line.is_char_boundary(result.end) =>
            {
                Some((selected.pattern, result))
            }
            _ if search.is_stopped(budget) => None,
            _ => self.find_reference_with_buckets(
                line,
                from,
                ctx,
                scratch,
                &self.dispatch,
                self.start_prefilter.as_ref(),
                None,
                budget,
                search,
            ),
        }
    }

    /// The scanner's own result when it is provably the replay result: the
    /// pattern's scanner end is exact and the selection needs no captures.
    fn exact_scanner_result(&self, selected: super::scanner::ScanMatch) -> Option<MatchResult> {
        let pattern = self.compiled.get(selected.pattern)?;
        (pattern.analysis().scanner_end_exact() && !pattern.needs_capture_replay_after_selection())
            .then_some(MatchResult {
                start: selected.start,
                end: selected.end,
                captures: Vec::new(),
            })
    }

    /// Attempts one entry at `start`. An attempt cut short by its budget is
    /// recorded on `search` (which drops the entry for the rest of the
    /// search) and reads as no match here.
    #[allow(clippy::too_many_arguments)]
    fn match_entry_at(
        &self,
        index: usize,
        line: &str,
        start: usize,
        ctx: AnchorContext,
        scratch: &mut super::bytecode::BytecodeScratch,
        prevalidated: bool,
        budget: &mut StepBudget,
        search: &mut SetSearch,
    ) -> Option<MatchResult> {
        let entry = self.entries.get(index)?;
        let pattern = self.compiled.get(index)?;
        match entry {
            PatternEntry::Literal => {
                search.native_attempts += 1;
                let literal = pattern
                    .unanchored_literal()
                    .expect("literal entry retains literal pattern");
                if budget.charge(native_steps(literal.len())).is_err() {
                    search.kill(index, self.entries.len());
                    return None;
                }
                match_literal_at(line, start, literal)
            }
            PatternEntry::Matcher => {
                let matcher = pattern.matcher();
                if matcher.is_vm() {
                    search.vm_attempts += 1;
                } else {
                    search.native_attempts += 1;
                }
                match matcher.find_at_for_selection_with_scratch(
                    line,
                    start,
                    ctx,
                    pattern.needs_capture_replay_after_selection(),
                    scratch,
                    prevalidated,
                    budget,
                ) {
                    Ok(result) => result,
                    Err(super::FallbackError::BudgetExceeded { .. }) => {
                        search.kill(index, self.entries.len());
                        None
                    }
                    Err(_) => None,
                }
            }
        }
    }

    pub fn patterns(&self) -> impl ExactSizeIterator<Item = &str> {
        self.compiled
            .iter()
            .map(|pattern| pattern.translated_pattern())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl CandidateFrontier {
    fn retained_heap_bytes(&self) -> usize {
        let mut bytes = self
            .scanner
            .retained_heap_bytes()
            .saturating_add(self.opaque_dispatch.retained_heap_bytes());
        if let Some(prefilter) = &self.opaque_start_prefilter {
            bytes = bytes.saturating_add(prefilter.retained_heap_bytes());
        }
        bytes
    }

    fn new(
        scanner: Scanner,
        opaque_entries: &[usize],
        patterns: &[Arc<super::CompiledPattern>],
        start_class_masks: &[u8],
    ) -> Self {
        let mut opaque_unrestricted_entries = Vec::new();
        let mut opaque_start_byte_entries =
            (0..=u8::MAX).map(|_| Vec::<u32>::new()).collect::<Vec<_>>();
        for &index in opaque_entries {
            let start_bytes = patterns
                .get(index)
                .and_then(|pattern| pattern.restricted_start_bytes())
                .filter(|bytes| !bytes.is_empty());
            let index = u32::try_from(index).expect("candidate index fits in u32");
            if let Some(bytes) = start_bytes {
                for byte in bytes {
                    opaque_start_byte_entries[*byte as usize].push(index);
                }
            } else {
                opaque_unrestricted_entries.push(index);
            }
        }
        for bucket in &mut opaque_start_byte_entries {
            bucket.sort_unstable();
            bucket.dedup();
        }
        opaque_unrestricted_entries.sort_unstable();
        opaque_unrestricted_entries.dedup();
        let opaque_start_byte_entries = StartByteBuckets::from_vecs(opaque_start_byte_entries);
        let opaque_start_prefilter = StartBytePrefilter::from_buckets(
            &opaque_unrestricted_entries,
            &opaque_start_byte_entries,
        );
        let opaque_dispatch = EntryDispatch::new(
            &opaque_unrestricted_entries,
            &opaque_start_byte_entries,
            start_class_masks,
        );
        Self {
            scanner,
            opaque_dispatch,
            opaque_start_prefilter,
        }
    }
}

impl StartBytePrefilter {
    fn retained_heap_bytes(&self) -> usize {
        self.bytes
            .capacity()
            .saturating_mul(std::mem::size_of::<u8>())
    }

    fn from_buckets(
        unrestricted_entries: &[u32],
        start_byte_entries: &StartByteBuckets,
    ) -> Option<Self> {
        if !unrestricted_entries.is_empty() {
            return None;
        }
        let mut bytes = Vec::new();
        let mut bitmap = [0u64; 4];
        for byte in 0u8..=u8::MAX {
            if !start_byte_entries.get(byte).is_empty() {
                bytes.push(byte);
                bitmap[byte as usize >> 6] |= 1u64 << (byte & 63);
            }
        }
        (!bytes.is_empty()).then_some(Self { bytes, bitmap })
    }

    fn next_start(&self, line: &str, from: usize) -> Option<usize> {
        if from > line.len() {
            return None;
        }
        let mut base = from;
        loop {
            let slice = line.as_bytes().get(base..)?;
            let offset = find_start_byte(slice, &self.bytes, &self.bitmap)?;
            let position = base + offset;
            if line.is_char_boundary(position) {
                return Some(position);
            }
            base = position.saturating_add(1);
        }
    }
}

fn find_start_byte(haystack: &[u8], bytes: &[u8], bitmap: &[u64; 4]) -> Option<usize> {
    find_byte_set(haystack, bytes, bitmap)
}

fn frontier_enabled(
    policy: FrontierBuildPolicy,
    total: usize,
    regular: usize,
    opaque: usize,
) -> bool {
    match policy {
        #[cfg(test)]
        FrontierBuildPolicy::Force => return true,
        FrontierBuildPolicy::Auto => {}
    }
    // Measured guardrails: relaxing these to admit opaque-majority sets
    // (e.g. TypeScript root sets run 22 regular / 63 opaque) regressed
    // steady-state throughput by 14-48% because the NFA selection pass runs
    // ahead of an still-unbounded opaque reference scan. Only revisit with a
    // design that also bounds the opaque traversal.
    total >= frontier_min_total()
        && regular >= frontier_min_regular()
        && opaque <= frontier_max_opaque()
        && regular >= opaque.saturating_mul(frontier_min_regular_per_opaque())
}

fn frontier_explicitly_disabled() -> bool {
    false
}

fn frontier_min_total() -> usize {
    10
}

fn frontier_min_regular() -> usize {
    8
}

fn frontier_max_opaque() -> usize {
    4
}

fn frontier_min_regular_per_opaque() -> usize {
    4
}

/// Start-class bit of a scan position (see `start_class`). Positions with a
/// non-ASCII neighbor classify both neighbors with the Unicode `\w`
/// predicate and select the Unicode-sound nibble of the packed masks.
#[inline]
fn position_class_bit(line: &str, position: usize) -> u8 {
    let bytes = line.as_bytes();
    let prev = position.checked_sub(1).and_then(|prev| bytes.get(prev));
    let cur = bytes.get(position);
    if prev.is_some_and(|byte| !byte.is_ascii()) || cur.is_some_and(|byte| !byte.is_ascii()) {
        let prev_word = previous_char(line, position).is_some_and(is_unicode_word_char);
        let cur_word = char_at(line, position).is_some_and(|(ch, _)| is_unicode_word_char(ch));
        return 1
            << (super::start_class::UNICODE_SHIFT
                + ((u8::from(prev_word) << 1) | u8::from(cur_word)));
    }
    let prev_word = prev.copied().is_some_and(is_ascii_word_byte);
    let cur_word = cur.copied().is_some_and(is_ascii_word_byte);
    1 << ((u8::from(prev_word) << 1) | u8::from(cur_word))
}

fn start_class_gate_enabled() -> bool {
    true
}

fn skip_gate_enabled() -> bool {
    true
}

fn scanner_candidate_enabled() -> bool {
    true
}

fn selection_match(start: usize, end: usize) -> MatchResult {
    MatchResult {
        start,
        end,
        captures: Vec::new(),
    }
}

fn match_literal_at(line: &str, start: usize, literal: &str) -> Option<MatchResult> {
    let end = start.checked_add(literal.len())?;
    (line.as_bytes().get(start..end)? == literal.as_bytes()).then(|| selection_match(start, end))
}

fn unescape_literal(pattern: &str) -> String {
    let mut output = String::new();
    let mut escaped = false;
    for ch in pattern.chars() {
        if escaped {
            output.push(match ch {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            output.push(ch);
        }
    }
    if escaped {
        output.push('\\');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::regex::CompiledPattern;

    fn ctx() -> AnchorContext {
        AnchorContext {
            allow_a: false,
            allow_g: false,
            g_pos: 0,
        }
    }

    #[test]
    fn simple_literal_finds_unanchored_match() {
        let matcher = SimpleMatcher::from_pattern("foo");
        assert_eq!(matcher.find("xxfoo", 0, ctx()).unwrap().start, 2);
    }

    #[test]
    fn case_insensitive_word_set_matches_keyword_tokens() {
        let matcher =
            AutomataMatcher::new(r"\b(?i)(select|from|where|abort_after_wait)\b").unwrap();
        assert!(matcher.is_word_set());
        let result = matcher
            .find(
                "xx SELECT abort_after_waiting abort_after_wait",
                0,
                AnchorContext::default(),
            )
            .unwrap();
        assert_eq!(result.start..result.end, 3..9);
        assert_eq!(result.captures[1], Some(3..9));
        let result = matcher
            .find(
                "xx abort_after_waiting abort_after_wait",
                0,
                AnchorContext::default(),
            )
            .unwrap();
        assert_eq!(result.start..result.end, 23..39);
        assert!(
            matcher
                .find("éSELECT", 0, AnchorContext::default())
                .is_none()
        );
        assert!(
            matcher
                .find("SELECTé", 0, AnchorContext::default())
                .is_none()
        );
    }

    #[test]
    fn scoped_word_set_supports_noncapturing_inventory() {
        let matcher = AutomataMatcher::new(r"(?i:\b(?:select|from|where|join)\b)").unwrap();
        assert!(matcher.is_word_set());
        let result = matcher
            .find("xx JOIN", 0, AnchorContext::default())
            .unwrap();
        assert_eq!(result.start..result.end, 3..7);
        assert_eq!(result.captures, vec![Some(3..7)]);
    }

    #[test]
    fn word_set_allows_sql_function_call_suffix() {
        let matcher = AutomataMatcher::new(r"(?i)\b(abs|acos|asin|atan)\b\s*\(").unwrap();
        assert!(matcher.is_word_set());
        let result = matcher
            .find("xx ACOS (value)", 0, AnchorContext::default())
            .unwrap();
        assert_eq!(result.start..result.end, 3..9);
        assert_eq!(result.captures[1], Some(3..7));
        assert!(
            matcher
                .find("xx ACOS value", 0, AnchorContext::default())
                .is_none()
        );
    }

    #[test]
    fn word_set_rejects_inventories_with_multiword_branches() {
        let matcher = AutomataMatcher::new(concat!(
            r"\b(?i:define|select|distinct|reduced|from|named|construct|ask|describe|where|",
            r"graph|having|bind|as|filter|optional|union|order|by|group|limit|offset|values|",
            r"insert data|delete data|with|delete|insert|clear|silent|default|all|create|drop|",
            r"copy|move|add|to|using|service|not exists|exists|not in|in|minus|load)\b"
        ))
        .unwrap();
        assert!(!matcher.is_word_set());
        for phrase in ["NOT IN", "NOT EXISTS", "INSERT DATA", "DELETE DATA"] {
            let matched = matcher.find(phrase, 0, ctx()).expect(phrase);
            assert_eq!(matched.start..matched.end, 0..phrase.len());
        }
    }

    #[test]
    fn standalone_inline_flags_apply_from_their_position_only() {
        let matcher = AutomataMatcher::new(
            r"(?:(?i)\b(as|by|or|and|over|where|output|outputnew)|(?-i)\b(NOT|true|false))\b",
        )
        .unwrap();
        for sample in ["AS", "By", "outputNEW", "NOT", "true"] {
            assert!(matcher.find(sample, 0, ctx()).is_some(), "{sample}");
        }
        for sample in ["not", "TRUE", "False"] {
            assert!(matcher.find(sample, 0, ctx()).is_none(), "{sample}");
        }
    }

    #[test]
    fn bare_inline_flags_scope_the_remaining_subexpression() {
        let matcher = AutomataMatcher::new(r"a(?i)b|c").unwrap();
        for sample in ["ab", "aB", "ac", "aC"] {
            let matched = matcher.find(sample, 0, ctx()).expect(sample);
            assert_eq!(matched.start..matched.end, 0..sample.len());
        }
        for sample in ["c", "C"] {
            assert!(matcher.find(sample, 0, ctx()).is_none(), "{sample}");
        }

        let matcher = AutomataMatcher::new(r"(?:(?i)a|b)c").unwrap();
        for sample in ["ac", "Ac", "bc", "Bc"] {
            let matched = matcher.find(sample, 0, ctx()).expect(sample);
            assert_eq!(matched.start..matched.end, 0..sample.len());
        }
        for sample in ["aC", "BC"] {
            assert!(matcher.find(sample, 0, ctx()).is_none(), "{sample}");
        }

        let matcher = AutomataMatcher::new(r"(?i:foo(?-i:bar))").unwrap();
        assert!(matcher.find("FOObar", 0, ctx()).is_some());
        assert!(matcher.find("FOOBAR", 0, ctx()).is_none());

        let matcher = AutomataMatcher::new(r"(?i)(?-i:foo)").unwrap();
        assert!(matcher.find("foo", 0, ctx()).is_some());
        assert!(matcher.find("FOO", 0, ctx()).is_none());
    }

    #[test]
    fn start_byte_prefilter_jumps_to_candidate_bytes() {
        let mut buckets = (0..=u8::MAX).map(|_| Vec::<u32>::new()).collect::<Vec<_>>();
        buckets[b'x' as usize].push(0);
        buckets["é".as_bytes()[0] as usize].push(1);
        let buckets = StartByteBuckets::from_vecs(buckets);
        let prefilter = StartBytePrefilter::from_buckets(&[], &buckets).unwrap();
        assert_eq!(prefilter.next_start("abcx", 0), Some(3));
        assert_eq!(prefilter.next_start("abc", 0), None);
        assert_eq!(prefilter.next_start("aéx", 0), Some(1));
        assert!(StartBytePrefilter::from_buckets(&[0], &buckets).is_none());
    }

    #[test]
    fn line_anchor_does_not_match_after_resume() {
        let matcher = SimpleMatcher::from_pattern("^foo");
        assert!(matcher.find("foo", 1, ctx()).is_none());
        assert_eq!(matcher.find("foo", 0, ctx()).unwrap().start, 0);
    }

    #[test]
    fn file_and_g_anchors_use_context() {
        let file = SimpleMatcher::from_pattern(r"\Afoo");
        assert!(file.find("foo", 0, ctx()).is_none());
        assert!(
            file.find(
                "foo",
                0,
                AnchorContext {
                    allow_a: true,
                    allow_g: false,
                    g_pos: 0,
                },
            )
            .is_some()
        );

        let g = SimpleMatcher::from_pattern(r"\Gfoo");
        assert!(
            g.find(
                "xxfoo",
                0,
                AnchorContext {
                    allow_a: false,
                    allow_g: true,
                    g_pos: 2,
                },
            )
            .is_some()
        );
    }

    #[test]
    fn automata_returns_capture_spans() {
        let matcher = AutomataMatcher::new(r"foo(\d+)").unwrap();
        let result = matcher.find("xxfoo123", 0, ctx()).unwrap();
        assert_eq!(result.start..result.end, 2..8);
        assert_eq!(result.captures[1], Some(5..8));
    }

    #[test]
    fn automata_anchor_context_for_resume() {
        let matcher = AutomataMatcher::new("^foo").unwrap();
        assert!(matcher.find("foo", 1, ctx()).is_none());
        assert!(matcher.find("foo", 0, ctx()).is_some());

        let matcher = AutomataMatcher::new(r"\Gfoo").unwrap();
        assert!(
            matcher
                .find(
                    "xxfoo",
                    0,
                    AnchorContext {
                        allow_a: false,
                        allow_g: true,
                        g_pos: 2,
                    }
                )
                .is_some()
        );
    }

    #[test]
    fn pure_literal_uses_simple_engine() {
        let matcher = AutomataMatcher::new("foo").unwrap();
        assert!(matcher.is_simple());
        assert_eq!(matcher.find("xxfoo", 0, ctx()).unwrap().start, 2);
    }

    #[test]
    fn start_class_gate_is_selection_neutral() {
        // Differential: the word-context gate must never change the selected
        // candidate or match span, only skip provably impossible attempts.
        let patterns: Vec<String> = [
            r"(?<!\w)this(?!\w)",
            r"\bwhile\b",
            r"[A-Za-z_]\w*",
            r"\b(\h{7}|\h{10})\b",
            r"\b[0-9]+\b",
            r"(?<![\w$])if\b",
            r"[[:punct:]]+",
            r"\s*+(?:(?<=\W)|(?=\W)|^|\n?$)#",
            r"((?:\s*+/\*(?:[^*]++|\*+(?!/))*+\*/\s*+)+|\s++|(?<=\W)|(?=\W)|^|\n?$|\A|\Z)((?<!\w)template(?!\w))",
            r"\s*+(?<!\w)(?:(unsigned|signed|double)(?!\w))",
            r"\s++(#)\s*define",
            r"\{",
            r"^\s*#\s*define",
            r"=",
            r"\G\w+",
            r"_x",
            r"x_",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let texts = [
            "this that_this this_",
            "while awhile while_ WHILE while",
            "a_b 7f3a91c deadbeef42 12345 x",
            "if $if aif if",
            "#define FOO_BAR(x) x##y",
            "int template_arg = 0; /* c */ template <class T>",
            "  /* x */ template",
            "\ttemplate/* */unsigned",
            "  \u{a0} template",
            "   #define A 1",
            "foo{bar}_baz{}",
            "__x_ _x x_ =_= a=b",
            "  # trailing",
            "é_word wordé _é 7é",
            "",
            "_",
            "= =",
        ];
        let compiled: Vec<_> = patterns
            .iter()
            .map(|pattern| Arc::new(super::super::CompiledPattern::new(pattern)))
            .collect();
        let gated = PatternSetMatcher::from_compiled(&compiled);
        let mut ungated = gated.clone();
        ungated.disable_start_class_gate();
        ungated.skip_gates.iter_mut().for_each(|gate| *gate = None);
        assert!(
            gated.skip_gates.iter().any(Option::is_some),
            "expected at least one skip-gated pattern in the differential set"
        );
        for text in texts {
            for from in 0..=text.len() {
                if !text.is_char_boundary(from) {
                    continue;
                }
                for ctx in [
                    AnchorContext::line_start(),
                    AnchorContext::start_of_file(),
                    AnchorContext::continuation(from),
                ] {
                    let got = gated.find_with_context(text, from, ctx);
                    let expected = ungated.find_with_context(text, from, ctx);
                    assert_eq!(
                        got.as_ref()
                            .map(|(idx, result)| (*idx, result.start, result.end)),
                        expected
                            .as_ref()
                            .map(|(idx, result)| (*idx, result.start, result.end)),
                        "text={text:?} from={from}"
                    );
                }
            }
        }
    }

    #[test]
    fn nullable_prefix_skip_gates_are_selection_neutral() {
        // Each pattern alone, so an earlier winner cannot hide a wrong skip.
        let sep = r"((?:\s*+/\*(?:[^*]++|\*+(?!/))*+\*/\s*+)+|\s++|(?<=\W)|(?=\W)|^|\n?$|\A|\Z)";
        let patterns = [
            format!(r"(\s*+((?:\[\[.*?]]|__attribute\(.*?\)))?{sep}(?:unsigned|long)\b"),
            format!(r"^({sep}(#)\s+{{0,1}}define)\b"),
            format!(
                r"(?!class|enum)\b(\s*+(\[\[.*?]])?{sep}(?:(?:signed|short){sep})*[A-Z_a-z]\w*\s*+\("
            ),
            r"(?:(?:^|\G|(?<=[;}]))|(?<=>|\*/))\s*+(?:(template)\s+)?\w+\s*+\(".to_owned(),
            r"^(?:(\s+{0,1}(//)x)|(\s+{0,1}(/\*)y))".to_owned(),
            r"\s*^x".to_owned(),
            r"\s?(?<=[ \t])x".to_owned(),
            r"(?:x|\s+)(?<=[;x])y".to_owned(),
            r"(?<=;|^)\s*x".to_owned(),
            r"(?<=a\*/)\s*z".to_owned(),
            r"(?<=é)\s*x".to_owned(),
            r"(?i)(?<=k)\s+y".to_owned(),
            r"(?i)\s*(?:select|Kelvin)\b".to_owned(),
            r"(\s*)\1?x".to_owned(),
            r"(?:\s*+/\*.*?\*/)?\s*x".to_owned(),
            r"\G\s*(,)".to_owned(),
            r"(?:\s*[\[{])?\s*+(?!\w)(?:::|\()".to_owned(),
            r"(?:\s*;|\s*})+\s*x?".to_owned(),
            r"(?:^|x)\s*y".to_owned(),
            r"(?:(?<=;)|\s)\s*y".to_owned(),
            r"(?:(?<=;)|a?)\s*y".to_owned(),
            r"}|(?=\s*#\s*(?:elif|else|endif)\b)".to_owned(),
            r"(?<=}|%>|\?\?>)|(?=[];=>\[])".to_owned(),
            r"(?=\s*#)x?".to_owned(),
            r"(?i)(?=\s*select)\w+|;".to_owned(),
            r"(?=[ab])\s*|c".to_owned(),
            r"(?=\w)\s*x|;".to_owned(),
            // Case-insensitive ranges fold their bounds: `a-{` admits `\`.
            r"(?i)(?<=^|[(\s]|,@|,\.?)(([]!$%\&*+\--9<-\[^_a-{}~]+?)|(#))(?=::?)".to_owned(),
        ];
        let texts = [
            "unsigned x; long y;",
            "  [[nodiscard]] unsigned long",
            "__attribute(x)long",
            "/* c */ unsigned /* d */ long",
            "#define X 1",
            "  #  define Y",
            "/**/#define Z",
            "foo(x) static short bar (y)",
            "class Foo(",
            "a; b(c); }d( >e(*/f(",
            "template g(",
            "\tfoo (",
            " // x",
            "/* y */",
            "x \u{a0}x \tx",
            "; x;y xy ;xy",
            "a*/ z a*/z */z",
            "éx é x ex",
            "k y K y \u{212a} y ky",
            "SELECT \u{212a}elvin select",
            "  x xx",
            ", a,, ,",
            "{:: [( (::",
            ";;} }x ;",
            "ax y a y; ;y  y",
            "} x  #elif #else\t#  endif # x",
            "a}b%>c??>d]e;f=g>h[",
            "  SELECT x Select;cab",
            "\\*intint><::} (\\x::",
            "",
            "\n",
        ];
        let mut gated_count = 0;
        for pattern in &patterns {
            let compiled = [Arc::new(super::super::CompiledPattern::new(pattern))];
            let gated = PatternSetMatcher::from_compiled(&compiled);
            gated_count += usize::from(gated.skip_gates[0].is_some());
            let mut ungated = gated.clone();
            ungated.skip_gates.iter_mut().for_each(|gate| *gate = None);
            for text in texts {
                for from in (0..=text.len()).filter(|from| text.is_char_boundary(*from)) {
                    for ctx in [
                        AnchorContext::line_start(),
                        AnchorContext::start_of_file(),
                        AnchorContext::continuation(from),
                        AnchorContext::continuation(0),
                    ] {
                        let got = gated.find_with_context(text, from, ctx);
                        let expected = ungated.find_with_context(text, from, ctx);
                        assert_eq!(
                            got.map(|(idx, result)| (idx, result.start, result.end)),
                            expected.map(|(idx, result)| (idx, result.start, result.end)),
                            "pattern={pattern:?} text={text:?} from={from} ctx={ctx:?}"
                        );
                    }
                }
            }
        }
        // The backreference pattern stays ungated, and so do the one whose
        // start bytes the candidate buckets already restrict and the one
        // whose only token is a case-folded range.
        assert_eq!(gated_count, patterns.len() - 3);
    }

    #[test]
    fn unicode_start_class_gate_is_selection_neutral() {
        // Each pattern alone, so an earlier winner cannot hide a wrong skip.
        let patterns = [
            r"(?i:(?<=[^.а-яё\w]|^)(Если|If|ВЫБРАТЬ|ꟓx)(?=[^.а-яё\w]|$))",
            r"(?<=[^A-Za-z0-9_])x",
            r"(?<![A-Za-z0-9_])é",
            r"(?i)(?<![a-z])k",
            r"(?i)(?<=^|\W)[a-z]+",
            r"(?i)ꟓ",
            r"(?<=ꟓ)x",
            r"[[:alpha:]]+",
            r"(?<=[[:upper:]])x",
            r"(?<!\w)ё\w*",
            r"\bπ\b",
            r"(?<=\s|^)Σ",
        ];
        let texts = [
            "Если если ЕСЛИ ifЕсли .Если xЕсли Еслиx Если_ if",
            "выбрать ВЫБРАТЬ Выбрать; вЫбРаТь.",
            "éx x ÿx ßx _x 7x Ⓐx ⓐx x",
            "éé é _é aé Ⓐé",
            "k K Kk aK ſk",
            "Ⓐbc ⓐbc ǅx ꟒x ꟓx ꟓ ꟒",
            "ёж ёж_ёё аё ё",
            "π aπ πa (π) σπ",
            "Σ aΣ \tΣ ς Σ",
            "x\u{301}x e\u{301}k",
        ];
        for pattern in patterns {
            let compiled = [Arc::new(super::super::CompiledPattern::new(pattern))];
            let gated = PatternSetMatcher::from_compiled(&compiled);
            let mut ungated = gated.clone();
            ungated.disable_start_class_gate();
            for text in texts {
                for from in (0..=text.len()).filter(|from| text.is_char_boundary(*from)) {
                    let got = gated.find_with_context(text, from, AnchorContext::line_start());
                    let expected =
                        ungated.find_with_context(text, from, AnchorContext::line_start());
                    assert_eq!(
                        got.map(|(idx, result)| (idx, result.start, result.end)),
                        expected.map(|(idx, result)| (idx, result.start, result.end)),
                        "pattern={pattern:?} text={text:?} from={from}"
                    );
                }
            }
        }
    }

    #[test]
    fn pattern_set_leftmost_lowest_index() {
        let patterns = vec!["bb".into(), "b".into(), "a".into()];
        let set = PatternSetMatcher::new(&patterns).unwrap();
        let (idx, result) = set.find("abb", 0).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(result.start..result.end, 0..1);

        let (idx, result) = set.find("abb", 1).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 1..3);
    }

    #[test]
    fn pattern_set_handles_regex_entries() {
        let patterns = vec![r"\d+".into(), "foo".into()];
        let set = PatternSetMatcher::new(&patterns).unwrap();
        let (idx, result) = set.find("xfoo9", 0).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(result.start..result.end, 1..4);
        let (idx, result) = set.find("x9foo", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 1..2);
    }

    #[test]
    fn pattern_set_preserves_mixed_width_unicode_case_folds() {
        for (pattern, line) in [(r"(?i:k)", "K"), (r"(?i:ſ)", "S"), (r"(?i:ask)", "aſK")] {
            let set = PatternSetMatcher::new(&[pattern.into(), "zzz".into()]).unwrap();
            let (index, matched) = set.find(line, 0).expect(pattern);
            assert_eq!(index, 0);
            assert_eq!(matched.start..matched.end, 0..line.len());
        }
    }

    #[test]
    fn pattern_set_replays_continuation_anchor_only_at_g_position() {
        let patterns = vec![r"\Gfoo".into(), "nomatch".into()];
        let set = PatternSetMatcher::new(&patterns).unwrap();
        let (idx, result) = set
            .find_with_context("foo xxfoo", 0, AnchorContext::continuation(6))
            .unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 6..9);
    }

    #[test]
    fn pattern_set_reports_budget_kills_instead_of_silently_dropping() {
        // Regression: a candidate whose VM attempt exhausts its step budget
        // used to be indistinguishable from a plain no-match, so lines could
        // report Complete while matches were silently dropped.
        let patterns = vec!["zzz".into(), r"(a|aa)+b(?=x)".into()];
        let set = PatternSetMatcher::new(&patterns).unwrap();
        let adversarial = format!("{}c", "a".repeat(40));
        let mut budget = StepBudget::new(DEFAULT_SET_SEARCH_STEPS);
        let search = set.find_with_context_and_scratch(
            &adversarial,
            0,
            AnchorContext::line_start(),
            &mut super::super::bytecode::BytecodeScratch::default(),
            &mut budget,
        );
        assert!(
            search.budget_killed,
            "exponential candidate must surface its budget kill"
        );
        assert_eq!(search.killed_entry, Some(1));
        assert!(budget.used() > 0, "the killed attempt's steps are charged");

        // Benign inputs on the same set stay exact and unflagged.
        let mut budget = StepBudget::new(DEFAULT_SET_SEARCH_STEPS);
        let search = set.find_with_context_and_scratch(
            "zzz here",
            0,
            AnchorContext::line_start(),
            &mut super::super::bytecode::BytecodeScratch::default(),
            &mut budget,
        );
        assert!(search.found.is_some());
        assert!(!search.budget_killed);
    }

    #[test]
    fn pattern_set_search_shares_one_budget_and_stops_when_it_runs_out() {
        // Regression: every (entry, start) attempt used to get a fresh
        // per-attempt budget and the search kept scanning after a kill, so
        // one line could run for seconds while reporting no steps.
        let patterns = [
            r"(?=x{1})|(a|aa)+(?<=b)c",
            r"(?=x{2})|(a|aa)+(?<=b)c",
            "zzz",
        ]
        .map(str::to_owned);
        let set = PatternSetMatcher::new(&patterns).unwrap();
        let line = "a".repeat(8000);
        let mut scratch = super::super::bytecode::BytecodeScratch::default();
        scratch.begin_line(&line);
        let limit = 3 * super::super::backtrack::DEFAULT_STEP_BUDGET / 2;
        let mut budget = StepBudget::new(limit);
        let search = set.find_with_context_and_scratch(
            &line,
            0,
            AnchorContext::line_start(),
            &mut scratch,
            &mut budget,
        );
        assert!(search.budget_killed);
        assert!(search.found.is_none());
        assert_eq!(search.killed_entry, Some(0));
        // The first entry's attempt hits its own cap and is dropped; the
        // second one runs into the shared limit, which ends the search.
        assert_eq!(budget.used(), limit);
        assert!(budget.is_exhausted());
        assert_eq!(search.vm_attempts, 2);

        // A generous shared budget still drops each killed entry only once.
        let mut budget = StepBudget::new(DEFAULT_SET_SEARCH_STEPS);
        let search = set.find_with_context_and_scratch(
            &line,
            0,
            AnchorContext::line_start(),
            &mut scratch,
            &mut budget,
        );
        assert!(search.budget_killed);
        assert!(search.found.is_none());
        assert_eq!(search.vm_attempts, 2);
        assert!(budget.used() <= 2 * super::super::backtrack::DEFAULT_STEP_BUDGET + 64);
    }

    #[test]
    fn exhausted_entry_memo_is_scoped_to_line_and_start() {
        // `(?=//)` and `x=` carry required literals, so once a line runs out
        // of them the entries are memoized as exhausted in the shared scratch.
        let set = PatternSetMatcher::new(&[
            r"(^[\t ]+)?(?=//)".to_owned(),
            r"\w+(?==)".to_owned(),
            r"[a-z]".to_owned(),
        ])
        .unwrap();
        let summarize = |found: Option<(usize, MatchResult)>| {
            found.map(|(idx, result)| (idx, result.start, result.end))
        };
        let mut scratch = super::super::bytecode::BytecodeScratch::default();
        let mut shared = |line: &str, from: usize, begin: bool| {
            if begin {
                scratch.begin_line(line);
            }
            summarize(
                set.find_with_context_and_scratch(
                    line,
                    from,
                    AnchorContext::line_start(),
                    &mut scratch,
                    &mut StepBudget::new(DEFAULT_SET_SEARCH_STEPS),
                )
                .found,
            )
        };
        let fresh = |line: &str, from: usize| {
            summarize(set.find_with_context(line, from, AnchorContext::line_start()))
        };

        let line = "ab // c=d";
        // Searching late records `//` as exhausted at the end of the line...
        assert_eq!(shared(line, 7, true), fresh(line, 7));
        // ...which must not leak into an earlier start on the same line.
        for from in [0, 2, 3, 5, 7, 8, 9] {
            assert_eq!(shared(line, from, false), fresh(line, from), "from={from}");
        }
        // Reusing the same buffer for new content must not reuse the memo.
        let mut buffer = String::from("ab cd e");
        assert_eq!(shared(&buffer, 0, true), fresh(&buffer, 0));
        assert_eq!(shared(&buffer, 6, false), fresh(&buffer, 6));
        buffer.replace_range(.., "x// d=e");
        assert_eq!(shared(&buffer, 0, true), fresh(&buffer, 0));
        assert_eq!(shared(&buffer, 3, false), fresh(&buffer, 3));
    }

    fn forced_frontier(patterns: &[&str]) -> PatternSetMatcher {
        let compiled = patterns
            .iter()
            .map(|pattern| Arc::new(CompiledPattern::new(pattern)))
            .collect::<Vec<_>>();
        PatternSetMatcher::from_compiled_with_forced_frontier(&compiled)
    }

    #[test]
    fn partial_frontier_opaque_can_beat_regular_bound() {
        let set = forced_frontier(&["a", "(?=x)x"]);
        let (idx, result) = set.find("x a", 0).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(result.start..result.end, 0..1);
    }

    #[test]
    fn partial_frontier_preserves_equal_start_grammar_order() {
        let set = forced_frontier(&["(?=a)a", "a"]);
        let (idx, result) = set.find("a", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 0..1);

        let set = forced_frontier(&["a", "(?=a)a"]);
        let (idx, result) = set.find("a", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 0..1);
    }

    #[test]
    fn partial_frontier_ignores_opaque_after_regular_bound() {
        let set = forced_frontier(&["a", "(?=z)z"]);
        let (idx, result) = set.find("a z", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 0..1);
    }

    #[test]
    fn partial_frontier_falls_back_when_regular_replay_fails() {
        // Case-insensitive selections are always replayed.
        let mut set = forced_frontier(&["(?i)a", "(?=z)z"]);
        set.force_regular_replay_failure_for(0);
        let (idx, result) = set.find("A z", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 0..1);
    }

    #[test]
    fn scanner_selection_falls_back_when_replay_fails() {
        // Regression: when the whole set ran on the scanner, a pick whose
        // exact replay failed ended the search with no match, so the rest of
        // the line lost its tokens.
        let reference = |set: &PatternSetMatcher, line: &str| {
            set.find_reference_with_buckets(
                line,
                0,
                AnchorContext::line_start(),
                &mut super::super::bytecode::BytecodeScratch::default(),
                &set.dispatch,
                set.start_prefilter.as_ref(),
                None,
                &mut StepBudget::new(DEFAULT_SET_SEARCH_STEPS),
                &mut SetSearch::default(),
            )
            .map(summarize_match)
        };

        let mut set = PatternSetMatcher::new(&["(?i)a".to_owned(), "z".to_owned()]).unwrap();
        assert!(set.scanner.is_some() && set.frontier.is_none());
        set.force_regular_replay_failure_for(0);
        let (idx, result) = set.find("A z", 0).unwrap();
        assert_eq!((idx, result.start..result.end), (0, 0..1));

        // The scanner folds U+212A KELVIN SIGN onto `k`; the authoritative
        // word-set matcher does not, so its replay of the pick fails.
        let set =
            PatternSetMatcher::new(&[r"(?i)\b(?:key|kk|select|sum)\b".to_owned(), "zz".to_owned()])
                .unwrap();
        assert!(set.scanner.is_some() && set.frontier.is_none());
        let line = "k\u{212A} zz";
        let found = set.find(line, 0).map(summarize_match);
        assert!(found.is_some());
        assert_eq!(found, reference(&set, line));
    }

    #[test]
    fn exact_regular_selection_uses_scanner_end_without_replay() {
        // `\w+(?:\.\w+)*` has no nullable loop body, captures, or folds, so
        // the scanner end is authoritative and the replay is not consulted.
        let mut set = forced_frontier(&[r"\w+(?:\.\w+)*", "(?=z)z"]);
        set.force_regular_replay_failure_for(0);
        let (idx, result) = set.find("  math.max(", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 2..10);
    }

    #[test]
    fn partial_frontier_honors_continuation_anchor() {
        let set = forced_frontier(&[r"\Gfoo", "(?=q)q"]);
        let (idx, result) = set
            .find_with_context("xxfoo z", 0, AnchorContext::continuation(2))
            .unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 2..5);
        assert!(
            set.find_with_context("xxfoo z", 0, AnchorContext::continuation(3))
                .is_none()
        );
    }

    #[test]
    fn partial_frontier_selection_still_defers_captures_to_replay() {
        let set = forced_frontier(&["(a)", "(?=z)z"]);
        let (idx, result) = set.find("a", 0).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(result.start..result.end, 0..1);
        assert!(
            result.captures.is_empty(),
            "candidate selection should not eagerly materialize captures"
        );
    }

    #[test]
    fn pattern_set_selection_omits_unneeded_group_zero_allocations() {
        let cases = [
            ("literal", "xxliteral", 2..9),
            ("^literal", "literal", 0..7),
            (r"\b(?:one|two|three|four)\b", "xx four", 3..7),
        ];
        for (pattern, line, expected) in cases {
            let set = PatternSetMatcher::new(&[pattern.to_owned()]).unwrap();
            let (_, result) = set.find(line, 0).unwrap();
            assert_eq!(result.start..result.end, expected, "{pattern:?}");
            assert!(result.captures.is_empty(), "{pattern:?}");
            assert_eq!(result.capture(0), Some(expected), "{pattern:?}");
        }

        // A native specialization still materializes a nonzero group when its
        // caller requested it, rather than forcing a second winner replay.
        let captured = PatternSetMatcher::new(&[r"\b(one|two|three|four)\b".to_owned()]).unwrap();
        let (_, result) = captured.find("xx four", 0).unwrap();
        assert_eq!(result.captures[1], Some(3..7));
    }

    #[test]
    fn partial_frontier_matches_reference_search_on_mixed_sets() {
        let cases = [
            (
                vec!["a+", "(?=a)a", "b"],
                vec![
                    ("", 0, AnchorContext::default()),
                    ("baaa", 0, AnchorContext::default()),
                    ("xaa", 0, AnchorContext::default()),
                    ("xaa", 1, AnchorContext::default()),
                ],
            ),
            (
                vec![r"\Gfoo", "(?<=x)y", "foo"],
                vec![
                    ("xxfoo y", 0, AnchorContext::continuation(2)),
                    ("xy foo", 0, AnchorContext::continuation(0)),
                    ("xy foo", 2, AnchorContext::continuation(2)),
                ],
            ),
            (
                vec!["[A-Z]+", "(?=z)z", "end$"],
                vec![
                    ("aaZ z", 0, AnchorContext::default()),
                    ("end", 0, AnchorContext::default()),
                    ("lower", 0, AnchorContext::default()),
                ],
            ),
        ];

        for (patterns, probes) in cases {
            let set = forced_frontier(&patterns);
            for (line, from, ctx) in probes {
                let actual = set.find_with_context(line, from, ctx).map(summarize_match);
                let mut scratch = super::super::bytecode::BytecodeScratch::default();
                let expected = set
                    .find_reference_with_buckets(
                        line,
                        from,
                        ctx,
                        &mut scratch,
                        &set.dispatch,
                        set.start_prefilter.as_ref(),
                        None,
                        &mut StepBudget::new(DEFAULT_SET_SEARCH_STEPS),
                        &mut SetSearch::default(),
                    )
                    .map(summarize_match);
                assert_eq!(actual, expected, "patterns={patterns:?} line={line:?}");
            }
        }
    }

    #[test]
    fn nix_uri_specialization_matches_ascii_uri_shape() {
        let matcher = AutomataMatcher::new(NixUriMatcher::PATTERN).unwrap();
        let result = matcher
            .find(
                "xx 1abc:def <nixpkgs> mailto:user",
                0,
                AnchorContext::default(),
            )
            .unwrap();
        assert_eq!(result.start..result.end, 4..11);
        assert_eq!(result.captures, vec![Some(4..11), Some(4..11)]);
        assert!(
            matcher
                .find("<nixpkgs>", 0, AnchorContext::default())
                .is_none()
        );
        assert_eq!(
            matcher
                .find("prefix mailto:user", 7, AnchorContext::default())
                .unwrap()
                .start,
            7
        );
    }

    #[test]
    fn nix_uri_search_agrees_with_trying_every_start() {
        // Every string of up to six bytes over the bytes the URI shape
        // distinguishes, searched from every position.
        let matcher = AutomataMatcher::new(NixUriMatcher::PATTERN).unwrap();
        assert!(matches!(matcher.engine, NativeEngine::NixUri(_)));
        let alphabet = b"a1-:/ <";
        let mut lines = vec![String::new()];
        for _ in 0..6 {
            let longer: Vec<String> = lines
                .iter()
                .filter(|line| line.len() == lines.last().unwrap().len())
                .flat_map(|line| {
                    alphabet.iter().map(move |&byte| {
                        let mut longer = line.clone();
                        longer.push(byte as char);
                        longer
                    })
                })
                .collect();
            lines.extend(longer);
        }
        for line in &lines {
            for from in 0..=line.len() {
                let expected =
                    (from..line.len()).find_map(|start| NixUriMatcher.match_at(line, start));
                assert_eq!(
                    matcher.find(line, from, AnchorContext::default()),
                    expected,
                    "{line:?} from {from}"
                );
            }
        }
    }

    #[test]
    fn native_searches_charge_the_bytes_they_read() {
        let matcher = AutomataMatcher::new(NixUriMatcher::PATTERN).unwrap();
        // A failed search reads the rest of the line.
        let line = format!("{}: ", "a".repeat(1600));
        let (result, steps) = matcher.find_report(&line, 0, ctx()).unwrap();
        assert_eq!(result, None);
        assert_eq!(steps, Some(1 + line.len() / NATIVE_BYTES_PER_STEP));
        // A failed attempt reads the scheme run it starts.
        let (result, steps) = matcher.find_report_at(&line, 800, ctx()).unwrap();
        assert_eq!(result, None);
        assert_eq!(steps, Some(1 + 801 / NATIVE_BYTES_PER_STEP));
        // An attempt in a set search draws on its budget.
        let mut scratch = super::super::bytecode::BytecodeScratch::default();
        let mut budget = StepBudget::new(10);
        assert!(matches!(
            matcher.find_at_for_selection_with_scratch(
                &line,
                0,
                ctx(),
                false,
                &mut scratch,
                true,
                &mut budget,
            ),
            Err(super::super::FallbackError::BudgetExceeded { .. })
        ));
        let literal = AutomataMatcher::new("abc").unwrap();
        let (result, steps) = literal.find_report("xxxxabc", 1, ctx()).unwrap();
        assert_eq!(result.map(|result| result.start..result.end), Some(4..7));
        assert_eq!(steps, Some(1));
    }

    #[test]
    fn delimited_fields_specialization_preserves_captures_and_empty_fields() {
        let matcher = AutomataMatcher::new(r"([^\t]*\t?)([^\t]*\t?)([^\t]*\t?)").unwrap();
        assert!(matches!(matcher.engine, NativeEngine::DelimitedFields(_)));

        let result = matcher.find("alpha\t\tγamma\n", 0, ctx()).unwrap();
        assert_eq!(result.start..result.end, 0.."alpha\t\tγamma\n".len());
        assert_eq!(
            result.captures,
            vec![
                Some(0.."alpha\t\tγamma\n".len()),
                Some(0..6),
                Some(6..7),
                Some(7.."alpha\t\tγamma\n".len()),
            ]
        );
    }

    #[test]
    fn delimited_fields_specialization_stops_after_declared_columns() {
        let matcher = AutomataMatcher::new(r"([^,]*,?)([^,]*,?)").unwrap();
        let result = matcher.find("a,b,c", 0, ctx()).unwrap();
        assert_eq!(result.start..result.end, 0..4);
        assert_eq!(result.captures, vec![Some(0..4), Some(0..2), Some(2..4)]);
    }

    #[test]
    fn separator_bounded_symbol_set_preserves_capture_and_boundaries() {
        let symbols = (0..40)
            .map(|index| format!("dashboard-command-{index}"))
            .collect::<Vec<_>>()
            .join("|");
        let pattern = format!(r"(?<=[()\s]|^)({symbols})(?=[()\s]|$)");
        let matcher = AutomataMatcher::new(&pattern).unwrap();
        assert!(matches!(matcher.engine, NativeEngine::SymbolSet(_)));
        assert_eq!(
            matcher.prefilter_may_match("unrelated text", 0),
            None,
            "the exact symbol-set search must not build a redundant generic prefilter"
        );

        let line = "(dashboard-command-31) dashboard-command-310";
        let result = matcher.find(line, 0, ctx()).unwrap();
        assert_eq!(result.start..result.end, 1..21);
        assert_eq!(result.captures, vec![Some(1..21), Some(1..21)]);
        assert!(matcher.find(line, 21, ctx()).is_none());
    }

    #[test]
    fn separator_bounded_noncapturing_symbol_set_uses_direct_alternation() {
        let symbols = (0..40)
            .map(|index| format!("dashboard-face-{index}"))
            .collect::<Vec<_>>()
            .join("|");
        let pattern = format!(r"\b(?<=[()\s]|^)(?:{symbols})(?=[()\s]|$)\b");
        let matcher = AutomataMatcher::new(&pattern).unwrap();
        assert!(matches!(matcher.engine, NativeEngine::SymbolSet(_)));
        let result = matcher.find(" dashboard-face-7 ", 0, ctx()).unwrap();
        assert_eq!(result.start..result.end, 1..17);
        assert_eq!(result.captures, vec![Some(1..17)]);
    }

    #[test]
    fn word_set_keeps_captures_inside_branches() {
        // Fortran I/O keywords capture each alternative separately.
        let pattern = r"(?i)\b(?:(backspace)|(endfile)|(format)|(print)|(read)|(rewind))\b";
        let matcher = AutomataMatcher::new(pattern).unwrap();
        assert!(!matches!(matcher.engine, NativeEngine::WordSet(_)));
        let result = matcher.find("  FORMAT x", 0, ctx()).unwrap();
        assert_eq!(result.captures[3], Some(2..8));
        assert_eq!(result.captures[1], None);
    }

    #[test]
    fn separator_bounded_scoped_case_insensitive_symbols_fold_case() {
        // Batch-file command inventories wrap 300+ keywords in `(?i:...)`.
        let symbols = (0..40)
            .map(|index| format!("command{index}"))
            .chain(["shift".to_owned()])
            .collect::<Vec<_>>()
            .join("|");
        let pattern = format!(r"(?<=^|[@\s])(?i:{symbols})(?=$|\s)");
        let matcher = AutomataMatcher::new(&pattern).unwrap();
        assert!(!matches!(matcher.engine, NativeEngine::SymbolSet(_)));
        for line in ["SHIFT", "Shift", "shift", "x COMMAND7 y"] {
            assert!(matcher.find(line, 0, ctx()).is_some(), "{line:?}");
        }
    }

    fn summarize_match((idx, result): (usize, MatchResult)) -> (usize, usize, usize) {
        (idx, result.start, result.end)
    }
}
