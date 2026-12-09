use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering, fence},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxClass {
    Attribute,
    Comment,
    Constant,
    Constructor,
    Function,
    Keyword,
    Label,
    Module,
    Number,
    Operator,
    Property,
    Punctuation,
    String,
    Tag,
    Type,
    Variable,
}

/// A compact reference to one complete, ordered TextMate scope stack.
///
/// Compare only within one document, or across incremental calls on the same
/// tokenizer/session. Document and incremental IDs use separate namespaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ScopeStackId(pub(crate) u32);

/// An interned TextMate scope name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct ScopeAtomId(pub(crate) u32);

/// Shared ownership behind the public scope view. Incremental stacks share
/// chunked name runs; document tokens share one table owner.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScopeStorage {
    Table(Arc<HighlightScopeTable>),
    Shared(SharedScopePath),
}

impl ScopeStorage {
    pub(crate) fn shared_path(&self) -> &SharedScopePath {
        match self {
            Self::Shared(path) => path,
            Self::Table(_) => unreachable!("incremental scope storage"),
        }
    }
}

/// Scope names of one incremental stack, outermost first. Only the levels
/// past the last multiple of [`SCOPE_PATH_CHUNK_LEN`] are stored here; earlier
/// levels live in chunks shared with every stack that has the same prefix,
/// so a stack costs at most one run however deeply it is nested.
pub(crate) struct SharedScopePath {
    parent: Option<Arc<SharedScopeChunk>>,
    names: Box<[Arc<str>]>,
}

impl SharedScopePath {
    /// `names` must hold the levels after `parent`, at most one run.
    pub(crate) fn new(parent: Option<Arc<SharedScopeChunk>>, names: Box<[Arc<str>]>) -> Self {
        debug_assert!(names.len() <= SCOPE_PATH_CHUNK_LEN);
        Self { parent, names }
    }

    #[inline]
    fn first_level(&self) -> usize {
        self.parent
            .as_deref()
            .map_or(0, SharedScopeChunk::end_level)
    }

    /// Number of levels in the stack.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.first_level() + self.names.len()
    }

    /// The run holding `level`, with the level that run starts at.
    fn run_at(&self, level: usize) -> Option<(usize, &[Arc<str>])> {
        let first_level = self.first_level();
        if level >= first_level {
            return (level - first_level < self.names.len()).then_some((first_level, &*self.names));
        }
        let chunk = self.chunk_at(level / SCOPE_PATH_CHUNK_LEN)?;
        Some((chunk.index * SCOPE_PATH_CHUNK_LEN, &*chunk.names))
    }

    /// The chunk at `index`, in logarithmically many steps.
    fn chunk_at(&self, index: usize) -> Option<&SharedScopeChunk> {
        let mut chunk = self.parent.as_deref()?;
        while chunk.index > index {
            chunk = match chunk.jump.as_deref() {
                Some(jump) if jump.index >= index => jump,
                _ => chunk.parent.as_deref()?,
            };
        }
        (chunk.index == index).then_some(chunk)
    }

    /// Number of outermost levels `self` and `other` share. A chunk common
    /// to both proves every level up to its end equal, so after the deepest
    /// such chunk only the remaining levels are compared by name.
    pub(crate) fn common_prefix_len(&self, other: &Self) -> usize {
        let limit = self.len().min(other.len());
        let chunks = limit / SCOPE_PATH_CHUNK_LEN;
        let mut start = 0;
        if chunks > 0
            && let (Some(mut left), Some(mut right)) =
                (self.chunk_at(chunks - 1), other.chunk_at(chunks - 1))
        {
            loop {
                if std::ptr::eq(left, right) {
                    start = left.end_level();
                    break;
                }
                match (left.parent.as_deref(), right.parent.as_deref()) {
                    (Some(next_left), Some(next_right)) => {
                        left = next_left;
                        right = next_right;
                    }
                    _ => break,
                }
            }
        }
        let mut left = SharedScopeCursor::default();
        let mut right = SharedScopeCursor::default();
        (start..limit)
            .find(|level| self.name_at(*level, &mut left) != other.name_at(*level, &mut right))
            .unwrap_or(limit)
    }

    /// The name at `level`, reusing `cursor` while consecutive lookups stay
    /// within one run.
    #[inline]
    pub(crate) fn name_at<'a>(
        &'a self,
        level: usize,
        cursor: &mut SharedScopeCursor<'a>,
    ) -> Option<&'a str> {
        if let Some(name) = level
            .checked_sub(cursor.first_level)
            .and_then(|index| cursor.names.get(index))
        {
            return Some(name);
        }
        let (first_level, names) = self.run_at(level)?;
        *cursor = SharedScopeCursor { first_level, names };
        names.get(level - first_level).map(AsRef::as_ref)
    }

    /// Names from outermost to innermost.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> + '_ {
        let mut cursor = SharedScopeCursor::default();
        (0..self.len()).map_while(move |level| self.name_at(level, &mut cursor))
    }

    /// Heap bytes of this run's own name slots; chunks are shared and
    /// counted where they are cached.
    pub(crate) fn run_heap_bytes(&self) -> usize {
        self.names.len() * std::mem::size_of::<Arc<str>>()
    }
}

impl PartialEq for SharedScopePath {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && match (&self.parent, &other.parent) {
                (Some(left), Some(right)) if Arc::ptr_eq(left, right) => self.names == other.names,
                _ => self.names().eq(other.names()),
            }
    }
}

impl Eq for SharedScopePath {}

impl std::fmt::Debug for SharedScopePath {
    // A flat list: deep stacks must not format through nested chunks.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// [`SCOPE_PATH_CHUNK_LEN`] levels of incremental stacks, starting at level
/// `index * SCOPE_PATH_CHUNK_LEN`, shared by every stack with that prefix.
pub(crate) struct SharedScopeChunk {
    parent: Option<Arc<SharedScopeChunk>>,
    /// An earlier chunk on the same path. Jumps follow the skew-binary scheme
    /// (Myers, 1983), so finding any earlier chunk takes logarithmic steps.
    jump: Option<Arc<SharedScopeChunk>>,
    index: usize,
    names: Box<[Arc<str>]>,
}

impl SharedScopeChunk {
    pub(crate) fn new(parent: Option<Arc<SharedScopeChunk>>, names: Box<[Arc<str>]>) -> Self {
        debug_assert_eq!(names.len(), SCOPE_PATH_CHUNK_LEN);
        let index = parent.as_ref().map_or(0, |parent| parent.index + 1);
        let jump = parent.as_ref().map(|parent| {
            match parent
                .jump
                .as_ref()
                .and_then(|jump| Some((jump, jump.jump.as_ref()?)))
            {
                Some((jump, next)) if parent.index - jump.index == jump.index - next.index => {
                    Arc::clone(next)
                }
                _ => Arc::clone(parent),
            }
        });
        Self {
            parent,
            jump,
            index,
            names,
        }
    }

    /// Chunks on the path through this one.
    #[inline]
    pub(crate) fn chunks(&self) -> usize {
        self.index + 1
    }

    #[inline]
    fn end_level(&self) -> usize {
        self.chunks() * SCOPE_PATH_CHUNK_LEN
    }

    /// Heap bytes of one chunk behind its `Arc`.
    pub(crate) const HEAP_BYTES: usize = 2 * std::mem::size_of::<usize>()
        + std::mem::size_of::<Self>()
        + SCOPE_PATH_CHUNK_LEN * std::mem::size_of::<Arc<str>>();
}

impl Drop for SharedScopeChunk {
    // Release a long chain iteratively instead of through nested drops.
    fn drop(&mut self) {
        // A jump target is also reachable through `parent`, so this only
        // decrements a count.
        self.jump = None;
        let mut parent = self.parent.take();
        while let Some(chunk) = parent {
            match Arc::try_unwrap(chunk) {
                Ok(mut chunk) => {
                    chunk.jump = None;
                    parent = chunk.parent.take();
                }
                Err(_) => break,
            }
        }
    }
}

impl std::fmt::Debug for SharedScopeChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedScopeChunk")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

/// The incremental run that served the last name lookup.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SharedScopeCursor<'a> {
    first_level: usize,
    names: &'a [Arc<str>],
}

// Rendering can resolve a base theme and a post-theme scope override for each
// segment. Keep both generations warm instead of making them evict each other.
const STYLE_CACHE_SLOTS: usize = 2;
// Stable slot epochs are always even. Writers publish this sentinel while a
// slot is being reset, then advance its previous epoch by two.
const STYLE_CACHE_UPDATING_EPOCH: u64 = 1;

/// Stacks at most this deep keep every atom in one contiguous run. A deeper
/// stack keeps only the atoms past the last multiple of this length and links
/// to shared chunks for the rest, so a table grows linearly with its stacks
/// rather than with the square of nesting depth.
pub(crate) const SCOPE_PATH_CHUNK_LEN: usize = 64;

/// `ScopePathNode::parent` of a run that starts at the outermost level.
pub(crate) const NO_SCOPE_PATH_PARENT: u32 = u32::MAX;

/// One run of a stack's atoms: levels `depth - len..depth`, stored at
/// `path_atoms[start..start + len]`. Earlier levels belong to `parent`, a
/// chunk whose own depth is `depth - len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopePathNode {
    pub(crate) parent: u32,
    pub(crate) len: u32,
    pub(crate) depth: u32,
    /// For a chunk, an earlier chunk on its path chosen by
    /// [`scope_path_chunk_jump`], or [`NO_SCOPE_PATH_PARENT`].
    pub(crate) jump: u32,
    pub(crate) start: usize,
}

impl ScopePathNode {
    pub(crate) const EMPTY: Self = Self {
        parent: NO_SCOPE_PATH_PARENT,
        len: 0,
        depth: 0,
        jump: NO_SCOPE_PATH_PARENT,
        start: 0,
    };

    #[inline]
    fn first_level(self) -> usize {
        (self.depth - self.len) as usize
    }
}

/// The jump of a new chunk whose parent is `parent`. Jumps follow the
/// skew-binary scheme (Myers, 1983), so finding any earlier chunk on a path
/// takes logarithmically many steps.
pub(crate) fn scope_path_chunk_jump(chunks: &[ScopePathNode], parent: u32) -> u32 {
    let Some(node) = chunks.get(parent as usize) else {
        return NO_SCOPE_PATH_PARENT;
    };
    match chunks.get(node.jump as usize) {
        Some(jump)
            if chunks
                .get(jump.jump as usize)
                .is_some_and(|next| node.depth - jump.depth == jump.depth - next.depth) =>
        {
            jump.jump
        }
        _ => parent,
    }
}

/// The table run that served the last atom lookup. Iterators keep one so a
/// sequential walk costs one slice index per level.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScopePathCursor<'a> {
    first_level: usize,
    atoms: &'a [ScopeAtomId],
}

/// Atoms of one table stack from outermost to innermost.
#[derive(Debug, Clone)]
pub(crate) struct StackAtoms<'a> {
    table: &'a HighlightScopeTable,
    stack: ScopeStackId,
    position: usize,
    len: usize,
    cursor: ScopePathCursor<'a>,
}

impl Iterator for StackAtoms<'_> {
    type Item = ScopeAtomId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.position >= self.len {
            return None;
        }
        let atom = self
            .table
            .atom_at(self.stack, self.position, &mut self.cursor)?;
        self.position += 1;
        Some(atom)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len - self.position;
        (len, Some(len))
    }
}

/// Immutable scope data shared by every line in one highlighting result.
///
/// Entry zero is always the empty stack. Keeping this table separate from
/// segments allows themes to be changed without tokenizing the source again.
#[derive(Debug)]
pub(crate) struct HighlightScopeTable {
    atoms: Vec<Arc<str>>,
    /// Concatenated atom runs referenced by `stacks` and `chunks`.
    path_atoms: Vec<ScopeAtomId>,
    stacks: Vec<ScopePathNode>,
    /// Shared prefixes of stacks deeper than [`SCOPE_PATH_CHUNK_LEN`]. A
    /// chunk's depth is a multiple of that length and its run holds the last
    /// `SCOPE_PATH_CHUNK_LEN` levels.
    chunks: Vec<ScopePathNode>,
    /// A stack that is a strict prefix of each stack, usually the nearest
    /// earlier one, or `u32::MAX`. Theme resolution resumes from it instead
    /// of rescanning every level, keeping deeply nested documents linear.
    ancestors: Vec<u32>,
    /// Per-level states of the last stack resolved on a cache miss, so a
    /// sibling stack resumes from their longest common prefix.
    style_cursor: Mutex<StyleCursor>,
    resolved_styles: Vec<[AtomicU64; STYLE_CACHE_SLOTS]>,
    style_cache_generations: [AtomicU64; STYLE_CACHE_SLOTS],
    style_cache_epochs: [AtomicU64; STYLE_CACHE_SLOTS],
    style_cache_next_slot: AtomicUsize,
    style_cache_lock: RwLock<()>,
    style_cache_hits: AtomicU64,
    style_cache_misses: AtomicU64,
    style_cache_stats_enabled: bool,
}

/// Resolution states for every level of one stack under one theme.
#[derive(Debug, Default)]
pub(crate) struct StyleCursor {
    /// Theme generation the states belong to; zero is never a generation.
    pub(crate) theme: u64,
    /// The stack whose states `levels` holds.
    pub(crate) last: Option<ScopeStackId>,
    /// `levels[i]` is the packed state after `base + i` levels.
    pub(crate) base: usize,
    pub(crate) levels: Vec<u64>,
}

impl Clone for HighlightScopeTable {
    fn clone(&self) -> Self {
        Self {
            atoms: self.atoms.clone(),
            path_atoms: self.path_atoms.clone(),
            stacks: self.stacks.clone(),
            chunks: self.chunks.clone(),
            ancestors: self.ancestors.clone(),
            style_cursor: Mutex::default(),
            resolved_styles: (0..self.stacks.len())
                .map(|_| std::array::from_fn(|_| AtomicU64::new(0)))
                .collect(),
            style_cache_generations: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_epochs: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_next_slot: AtomicUsize::new(0),
            style_cache_lock: RwLock::new(()),
            style_cache_hits: AtomicU64::new(0),
            style_cache_misses: AtomicU64::new(0),
            style_cache_stats_enabled: self.style_cache_stats_enabled,
        }
    }
}

impl PartialEq for HighlightScopeTable {
    // Equal stacks may be split into runs differently, so compare levels.
    fn eq(&self, other: &Self) -> bool {
        self.atoms == other.atoms
            && self.stacks.len() == other.stacks.len()
            && (0..self.stacks.len()).all(|index| {
                let stack = ScopeStackId(index as u32);
                self.stack_len(stack) == other.stack_len(stack)
                    && self
                        .stack_atoms_iter(stack)
                        .eq(other.stack_atoms_iter(stack))
            })
    }
}

impl Eq for HighlightScopeTable {}

impl Default for HighlightScopeTable {
    fn default() -> Self {
        Self {
            atoms: Vec::new(),
            path_atoms: Vec::new(),
            stacks: vec![ScopePathNode::EMPTY],
            chunks: Vec::new(),
            ancestors: Vec::new(),
            style_cursor: Mutex::default(),
            resolved_styles: vec![std::array::from_fn(|_| AtomicU64::new(0))],
            style_cache_generations: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_epochs: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_next_slot: AtomicUsize::new(0),
            style_cache_lock: RwLock::new(()),
            style_cache_hits: AtomicU64::new(0),
            style_cache_misses: AtomicU64::new(0),
            style_cache_stats_enabled: style_cache_stats_enabled(),
        }
    }
}

impl HighlightScopeTable {
    pub(crate) fn empty_shared() -> Arc<Self> {
        static EMPTY: std::sync::OnceLock<Arc<HighlightScopeTable>> = std::sync::OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| Arc::new(HighlightScopeTable::default())))
    }

    /// Builds a small standalone table for diagnostics and theme tooling.
    pub fn from_scope_names(scopes: &[&str]) -> (Self, ScopeStackId) {
        let atoms = scopes
            .iter()
            .map(|scope| Arc::<str>::from(*scope))
            .collect::<Vec<_>>();
        let path_atoms = (0..atoms.len())
            .map(|index| ScopeAtomId(index as u32))
            .collect::<Vec<_>>();
        let stack = ScopePathNode {
            parent: NO_SCOPE_PATH_PARENT,
            len: path_atoms.len() as u32,
            depth: path_atoms.len() as u32,
            jump: NO_SCOPE_PATH_PARENT,
            start: 0,
        };
        (
            Self {
                atoms,
                path_atoms,
                stacks: vec![ScopePathNode::EMPTY, stack],
                chunks: Vec::new(),
                ancestors: Vec::new(),
                style_cursor: Mutex::default(),
                resolved_styles: (0..2)
                    .map(|_| std::array::from_fn(|_| AtomicU64::new(0)))
                    .collect(),
                style_cache_generations: std::array::from_fn(|_| AtomicU64::new(0)),
                style_cache_epochs: std::array::from_fn(|_| AtomicU64::new(0)),
                style_cache_next_slot: AtomicUsize::new(0),
                style_cache_lock: RwLock::new(()),
                style_cache_hits: AtomicU64::new(0),
                style_cache_misses: AtomicU64::new(0),
                style_cache_stats_enabled: style_cache_stats_enabled(),
            },
            ScopeStackId(1),
        )
    }

    /// Number of levels in `stack`.
    #[inline]
    pub(crate) fn stack_len(&self, stack: ScopeStackId) -> Option<usize> {
        self.stacks
            .get(stack.0 as usize)
            .map(|node| node.depth as usize)
    }

    /// The stored run holding level `index` of `stack`, with the level at
    /// which that run starts. A stack within [`SCOPE_PATH_CHUNK_LEN`] levels
    /// is one run.
    pub(crate) fn stack_run(
        &self,
        stack: ScopeStackId,
        index: usize,
    ) -> Option<(usize, &[ScopeAtomId])> {
        let mut node = *self.stacks.get(stack.0 as usize)?;
        if index >= node.depth as usize {
            return None;
        }
        if index < node.first_level() {
            node = *self.chunk_containing(node, index)?;
        }
        let atoms = self
            .path_atoms
            .get(node.start..node.start + node.len as usize)?;
        Some((node.first_level(), atoms))
    }

    /// The chunk on `node`'s path holding `level`, which must precede
    /// `node`'s own run.
    fn chunk_containing(&self, node: ScopePathNode, level: usize) -> Option<&ScopePathNode> {
        let mut chunk = self.chunks.get(node.parent as usize)?;
        while chunk.first_level() > level {
            chunk = match self.chunks.get(chunk.jump as usize) {
                Some(jump) if jump.depth as usize > level => jump,
                _ => self.chunks.get(chunk.parent as usize)?,
            };
        }
        Some(chunk)
    }

    /// Number of outermost levels `left` and `right` share. Chunks are
    /// shared between stacks, so the deepest chunk on both paths proves every
    /// level up to its end equal; only the remaining levels are compared.
    pub(crate) fn common_prefix_len(&self, left: ScopeStackId, right: ScopeStackId) -> usize {
        let (Some(left_node), Some(right_node)) = (
            self.stacks.get(left.0 as usize),
            self.stacks.get(right.0 as usize),
        ) else {
            return 0;
        };
        if left == right {
            return left_node.depth as usize;
        }
        let limit = left_node.depth.min(right_node.depth) as usize;
        let chunk_levels = left_node.first_level().min(right_node.first_level());
        let mut start = 0;
        if chunk_levels > 0
            && let (Some(mut left_chunk), Some(mut right_chunk)) = (
                self.chunk_containing(*left_node, chunk_levels - 1),
                self.chunk_containing(*right_node, chunk_levels - 1),
            )
        {
            loop {
                if std::ptr::eq(left_chunk, right_chunk) {
                    start = left_chunk.depth as usize;
                    break;
                }
                match (
                    self.chunks.get(left_chunk.parent as usize),
                    self.chunks.get(right_chunk.parent as usize),
                ) {
                    (Some(next_left), Some(next_right)) => {
                        left_chunk = next_left;
                        right_chunk = next_right;
                    }
                    _ => break,
                }
            }
        }
        let mut left_cursor = ScopePathCursor::default();
        let mut right_cursor = ScopePathCursor::default();
        (start..limit)
            .find(|level| {
                self.atom_at(left, *level, &mut left_cursor)
                    != self.atom_at(right, *level, &mut right_cursor)
            })
            .unwrap_or(limit)
    }

    /// Level `index` of `stack`, reusing `cursor` when it already holds it.
    #[inline]
    pub(crate) fn atom_at<'a>(
        &'a self,
        stack: ScopeStackId,
        index: usize,
        cursor: &mut ScopePathCursor<'a>,
    ) -> Option<ScopeAtomId> {
        if let Some(atom) = index
            .checked_sub(cursor.first_level)
            .and_then(|offset| cursor.atoms.get(offset))
        {
            return Some(*atom);
        }
        let (first_level, atoms) = self.stack_run(stack, index)?;
        *cursor = ScopePathCursor { first_level, atoms };
        atoms.get(index - first_level).copied()
    }

    /// Iterates the atoms of `stack` from outermost to innermost.
    pub(crate) fn stack_atoms_iter(&self, stack: ScopeStackId) -> StackAtoms<'_> {
        StackAtoms {
            table: self,
            stack,
            position: 0,
            len: self.stack_len(stack).unwrap_or(0),
            cursor: ScopePathCursor::default(),
        }
    }

    /// All atoms of `stack`, borrowed when the stack is stored as one run.
    pub(crate) fn stack_atoms(&self, stack: ScopeStackId) -> Cow<'_, [ScopeAtomId]> {
        match self.stack_run(stack, 0) {
            Some((_, atoms)) if Some(atoms.len()) == self.stack_len(stack) => Cow::Borrowed(atoms),
            Some(_) => Cow::Owned(self.stack_atoms_iter(stack).collect()),
            None => Cow::Borrowed(&[]),
        }
    }

    pub(crate) fn style_cursor(&self) -> MutexGuard<'_, StyleCursor> {
        self.style_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The nearest recorded strict-prefix stack of `stack`.
    pub(crate) fn ancestor(&self, stack: ScopeStackId) -> Option<ScopeStackId> {
        self.ancestors
            .get(stack.0 as usize)
            .filter(|ancestor| **ancestor != u32::MAX)
            .map(|ancestor| ScopeStackId(*ancestor))
    }

    pub fn atom(&self, atom: ScopeAtomId) -> Option<&str> {
        self.atoms.get(atom.0 as usize).map(AsRef::as_ref)
    }

    pub fn stack_names(&self, stack: ScopeStackId) -> impl Iterator<Item = &str> {
        self.stack_atoms_iter(stack)
            .filter_map(|atom| self.atom(atom))
    }

    pub fn stack_count(&self) -> usize {
        self.stacks.len()
    }

    pub fn atom_count(&self) -> usize {
        self.atoms.len()
    }

    /// Number of shared chunks behind stacks deeper than
    /// [`SCOPE_PATH_CHUNK_LEN`].
    #[cfg(test)]
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Stored atom slots across every stack and chunk run.
    #[cfg(test)]
    pub(crate) fn path_atom_count(&self) -> usize {
        self.path_atoms.len()
    }

    pub fn memory_bytes(&self) -> usize {
        let cached_styles =
            self.resolved_styles.capacity() * std::mem::size_of::<[AtomicU64; STYLE_CACHE_SLOTS]>();
        std::mem::size_of::<Self>()
            .saturating_add(self.atoms.capacity() * std::mem::size_of::<Arc<str>>())
            .saturating_add(self.atoms.iter().map(|atom| atom.len()).sum::<usize>())
            .saturating_add(self.path_atoms.capacity() * std::mem::size_of::<ScopeAtomId>())
            .saturating_add(
                (self.stacks.capacity() + self.chunks.capacity())
                    * std::mem::size_of::<ScopePathNode>(),
            )
            .saturating_add(self.ancestors.capacity() * std::mem::size_of::<u32>())
            .saturating_add(cached_styles)
    }

    /// Cumulative resolved-style cache hits and misses for benchmark tooling.
    pub fn style_cache_stats(&self) -> (u64, u64) {
        (
            self.style_cache_hits.load(Ordering::Relaxed),
            self.style_cache_misses.load(Ordering::Relaxed),
        )
    }

    /// Every node's run must lie inside `path_atoms`, and a node whose run
    /// does not start at level zero must name a chunk of depth
    /// `depth - len`. `ancestors[i]` must name a stack that is a strict
    /// prefix of stack `i`, or be `u32::MAX`; an empty list records none.
    pub(crate) fn from_parts(
        atoms: Vec<Arc<str>>,
        path_atoms: Vec<ScopeAtomId>,
        stacks: Vec<ScopePathNode>,
        chunks: Vec<ScopePathNode>,
        ancestors: Vec<u32>,
    ) -> Self {
        let stack_count = stacks.len();
        debug_assert!(ancestors.is_empty() || ancestors.len() == stack_count);
        debug_assert!(stacks.iter().chain(&chunks).all(|node| {
            node.start + node.len as usize <= path_atoms.len()
                && if node.len == node.depth {
                    true
                } else {
                    chunks
                        .get(node.parent as usize)
                        .is_some_and(|parent| parent.depth == node.depth - node.len)
                }
        }));
        debug_assert!(chunks.iter().all(|chunk| {
            chunk.jump == NO_SCOPE_PATH_PARENT
                || chunks
                    .get(chunk.jump as usize)
                    .is_some_and(|jump| jump.depth < chunk.depth)
        }));
        Self {
            atoms,
            path_atoms,
            stacks,
            chunks,
            ancestors,
            style_cursor: Mutex::default(),
            resolved_styles: (0..stack_count)
                .map(|_| std::array::from_fn(|_| AtomicU64::new(0)))
                .collect(),
            style_cache_generations: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_epochs: std::array::from_fn(|_| AtomicU64::new(0)),
            style_cache_next_slot: AtomicUsize::new(0),
            style_cache_lock: RwLock::new(()),
            style_cache_hits: AtomicU64::new(0),
            style_cache_misses: AtomicU64::new(0),
            style_cache_stats_enabled: style_cache_stats_enabled(),
        }
    }

    pub(crate) fn cached_style(&self, theme: u64, stack: ScopeStackId) -> (usize, Option<u64>) {
        let (slot, style) = loop {
            // Cached rendering is overwhelmingly a read-only operation. Use
            // a monotonically advancing slot epoch for seqlock-style
            // validation so a warm segment does not acquire the table-wide
            // RwLock. Unlike the theme generation, the epoch cannot return to
            // its prior value when a slot transitions A -> C -> A.
            let mut found = None;
            for (slot, generation) in self.style_cache_generations.iter().enumerate() {
                let epoch = self.style_cache_epochs[slot].load(Ordering::Acquire);
                if epoch == STYLE_CACHE_UPDATING_EPOCH
                    || generation.load(Ordering::Acquire) != theme
                {
                    continue;
                }
                let style = self
                    .resolved_styles
                    .get(stack.0 as usize)
                    .and_then(|styles| styles[slot].load(Ordering::Acquire).checked_sub(1));
                // The acquire keeps the entry load ahead of epoch validation.
                // If it observes a late release publication, the publisher's
                // stable epoch happens-before the validation load, preventing
                // that entry from being paired with stale slot metadata.
                if self.style_cache_epochs[slot].load(Ordering::Relaxed) == epoch {
                    found = Some((slot, style));
                    break;
                }
            }
            if let Some(found) = found {
                break found;
            }

            // Only installing a new theme generation needs exclusive access.
            // `cache_style` retains a shared lock while publishing an entry,
            // so a reset cannot overwrite another generation's value.
            let _write = self
                .style_cache_lock
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self
                .style_cache_generations
                .iter()
                .all(|generation| generation.load(Ordering::Relaxed) != theme)
            {
                let slot =
                    self.style_cache_next_slot.fetch_add(1, Ordering::Relaxed) % STYLE_CACHE_SLOTS;
                // Mark the slot unstable before clearing it. The write lock
                // serializes installers, while the stamped epoch lets
                // lock-free readers detect every reuse, including A -> C -> A.
                let previous_epoch = self.style_cache_epochs[slot]
                    .swap(STYLE_CACHE_UPDATING_EPOCH, Ordering::Acquire);
                debug_assert_ne!(previous_epoch, STYLE_CACHE_UPDATING_EPOCH);
                fence(Ordering::Release);
                for styles in &self.resolved_styles {
                    styles[slot].store(0, Ordering::Relaxed);
                }
                self.style_cache_generations[slot].store(theme, Ordering::Release);
                self.style_cache_epochs[slot]
                    .store(previous_epoch.wrapping_add(2), Ordering::Release);
            }
        };
        if self.style_cache_stats_enabled {
            if style.is_some() {
                self.style_cache_hits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.style_cache_misses.fetch_add(1, Ordering::Relaxed);
            }
        }
        // Return the slot even on a miss so cache_style can populate exactly
        // the generation reserved by this lookup.
        (slot, style)
    }

    pub(crate) fn cache_style(&self, theme: u64, stack: ScopeStackId, slot: usize, style: u64) {
        let _read = self
            .style_cache_lock
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.style_cache_generations[slot].load(Ordering::Acquire) == theme
            && let Some(entries) = self.resolved_styles.get(stack.0 as usize)
        {
            // Readers validate the slot without taking the lock. Publish with
            // release ordering so a reader that observes this entry cannot
            // validate it against generation metadata from before this slot
            // was installed.
            entries[slot].store(style + 1, Ordering::Release);
        }
    }
}

const fn style_cache_stats_enabled() -> bool {
    cfg!(feature = "diagnostics")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSegment {
    pub byte_start: usize,
    pub byte_end: usize,
    pub class: Option<SyntaxClass>,
    /// Exact TextMate scopes. `class` is retained only as a coarse fallback.
    pub scope_stack: ScopeStackId,
}

impl SyntaxSegment {
    pub fn new(byte_start: usize, byte_end: usize, class: Option<SyntaxClass>) -> Self {
        debug_assert!(byte_start <= byte_end);
        Self {
            byte_start,
            byte_end,
            class,
            scope_stack: ScopeStackId::default(),
        }
    }

    pub fn with_scope_stack(mut self, scope_stack: ScopeStackId) -> Self {
        self.scope_stack = scope_stack;
        self
    }

    pub fn len(&self) -> usize {
        self.byte_end.saturating_sub(self.byte_start)
    }

    pub fn is_empty(&self) -> bool {
        self.byte_start >= self.byte_end
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightedLine {
    pub degraded: bool,
    pub fingerprint: LineTextFingerprint,
    pub segments: Vec<SyntaxSegment>,
    pub scope_table: Arc<HighlightScopeTable>,
}

impl Default for HighlightedLine {
    fn default() -> Self {
        Self::new("")
    }
}

impl HighlightedLine {
    pub fn new(text: &str) -> Self {
        Self {
            degraded: false,
            fingerprint: LineTextFingerprint::from_text(text),
            segments: Vec::new(),
            scope_table: HighlightScopeTable::empty_shared(),
        }
    }

    pub fn matches_text(&self, text: &str) -> bool {
        self.fingerprint.matches(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineTextFingerprint {
    byte_len: usize,
    hash: u64,
}

impl Default for LineTextFingerprint {
    fn default() -> Self {
        Self::from_text("")
    }
}

impl LineTextFingerprint {
    pub fn from_text(text: &str) -> Self {
        Self {
            byte_len: text.len(),
            hash: stable_text_hash(text.as_bytes()),
        }
    }

    pub fn byte_len(self) -> usize {
        self.byte_len
    }

    pub fn matches(self, text: &str) -> bool {
        self.byte_len == text.len() && self.hash == stable_text_hash(text.as_bytes())
    }

    pub(crate) fn without_trailing_byte(self, byte: u8) -> Self {
        // FNV-1a update is `(hash ^ byte) * PRIME`. PRIME is odd, so it has a
        // multiplicative inverse modulo 2^64 and the final byte can be removed
        // without hashing the line a second time.
        const PRIME_INVERSE: u64 = 0xce96_5057_aff6_957b;
        Self {
            byte_len: self.byte_len.saturating_sub(1),
            hash: self.hash.wrapping_mul(PRIME_INVERSE) ^ u64::from(byte),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightedText {
    pub lines: Vec<HighlightedLine>,
}

fn stable_text_hash(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

pub(crate) const DEFAULT_MAX_LINE_BYTES: usize = 8 * 1024;
pub(crate) const DEFAULT_LINE_CACHE_ENTRIES: usize = 32_768;

/// Resource options applied to one TextMate tokenizer.
/// See [`Self::default`] for the default limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenizerOptions {
    /// Maximum source-line size accepted by the tokenizer.
    pub max_line_bytes: usize,
    /// Maximum number of tokenized lines retained in the tokenizer-local cache.
    /// Set to zero to disable line-result caching.
    pub line_cache_entries: usize,
}

impl Default for TokenizerOptions {
    /// Uses an 8 KiB maximum parse-line size and 32,768 cached lines.
    /// Parsing includes the newline terminator when one is supplied or synthesized.
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            line_cache_entries: DEFAULT_LINE_CACHE_ENTRIES,
        }
    }
}

/// One caller-supplied TextMate theme rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Deserialize)]
pub struct ThemeRule {
    /// TextMate selector, or a comma-separated list of selectors.
    pub scope: String,
    /// Optional foreground color in supported hexadecimal notation.
    pub foreground: Option<String>,
    /// Optional background color in supported hexadecimal notation.
    pub background: Option<String>,
    /// Space-separated font styles; an empty string clears decorations.
    pub font_style: Option<String>,
}

#[cfg(test)]
mod shared_scope_path_tests {
    use super::*;

    /// A path of `depth` levels named by level, with chunks built on `base`.
    fn path(names: &[Arc<str>], base: Option<Arc<SharedScopeChunk>>) -> SharedScopePath {
        let first = base.as_deref().map_or(0, SharedScopeChunk::end_level);
        let mut parent = base;
        let mut level = first;
        while names.len() - level > SCOPE_PATH_CHUNK_LEN {
            let run = names[level..level + SCOPE_PATH_CHUNK_LEN].into();
            parent = Some(Arc::new(SharedScopeChunk::new(parent, run)));
            level += SCOPE_PATH_CHUNK_LEN;
        }
        SharedScopePath::new(parent, names[level..].into())
    }

    fn level_names(depth: usize, tag: &str) -> Vec<Arc<str>> {
        (0..depth)
            .map(|level| Arc::from(format!("{tag}.{level}")))
            .collect()
    }

    #[test]
    fn every_level_is_found_through_chunk_jumps() {
        let names = level_names(300 * SCOPE_PATH_CHUNK_LEN + 17, "s");
        let path = path(&names, None);
        assert_eq!(path.len(), names.len());
        assert!(path.names().eq(names.iter().map(AsRef::as_ref)));
        // Lookups in any order, each from a fresh cursor.
        for level in (0..names.len()).rev().step_by(7) {
            let mut cursor = SharedScopeCursor::default();
            assert_eq!(path.name_at(level, &mut cursor), Some(&*names[level]));
        }
        assert_eq!(
            path.name_at(names.len(), &mut SharedScopeCursor::default()),
            None
        );
    }

    #[test]
    fn common_prefixes_use_shared_chunks_and_compare_the_rest() {
        let names = level_names(10 * SCOPE_PATH_CHUNK_LEN + 5, "s");
        let full = path(&names, None);
        let shorter = path(&names[..7 * SCOPE_PATH_CHUNK_LEN + 3], None);
        // Separately built chunks with equal names still compare equal.
        assert_eq!(full.common_prefix_len(&shorter), shorter.len());
        assert_eq!(shorter.common_prefix_len(&full), shorter.len());
        assert_eq!(full.common_prefix_len(&full), full.len());

        let mut diverging = names.clone();
        diverging[5 * SCOPE_PATH_CHUNK_LEN + 9] = Arc::from("other");
        let diverging = path(&diverging, None);
        assert_eq!(
            full.common_prefix_len(&diverging),
            5 * SCOPE_PATH_CHUNK_LEN + 9
        );
        assert_ne!(full, diverging);

        // Paths sharing chunk objects compare by identity up to them.
        let base = full.parent.clone();
        let sibling = SharedScopePath::new(base, vec![Arc::<str>::from("leaf")].into_boxed_slice());
        assert_eq!(full.common_prefix_len(&sibling), 10 * SCOPE_PATH_CHUNK_LEN);
    }

    #[test]
    fn long_chunk_chains_drop_without_recursion() {
        let name: Arc<str> = Arc::from("s");
        let names = vec![name; 5_000 * SCOPE_PATH_CHUNK_LEN];
        let path = path(&names, None);
        // A recursive drop of this chain would overflow so small a stack.
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || drop(path))
            .unwrap()
            .join()
            .unwrap();
    }
}
