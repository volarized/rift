//! A worktree index as the main checkout's index plus an overlay.
//!
//! An overlay index holds only the files that differ from its base: the changed and the
//! added ones. Every path it shadows - changed, deleted, or the old name of a renamed
//! file - is never read from the base, so a deleted file is a shadowed path with no
//! overlay entry. Every other path is read from the base, which is shared and never
//! copied.

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::fmt;
use std::iter::Peekable;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use rift_core::{FileKey, PortableSymbolFacts, ProjectPath};
use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};

use rift_analysis::WorkspaceSemantics;

use super::widen::Structure;
use super::{
    Binding, IndexContents, IndexedFile, ReadRecord, ReadableSymbol, ReadableSymbolMissing,
    Resolution, SharedFiles, SymbolDeclarations, TextSourceFile, WorkspaceIndex,
    WorkspaceIndexWarning, built_contents_resolving,
};

/// The publication of the main checkout that an overlay index builds on.
#[derive(Clone)]
pub struct WorkspaceBase {
    generation: Option<i64>,
    index: Arc<WorkspaceIndex>,
}

impl WorkspaceBase {
    /// Pins `index` as the base published as repository generation `generation`, which
    /// is `None` while the generation is not stored yet.
    #[must_use]
    pub const fn new(generation: Option<i64>, index: Arc<WorkspaceIndex>) -> Self {
        Self { generation, index }
    }

    /// The repository generation of the base's publication, once it is stored.
    #[must_use]
    pub const fn generation(&self) -> Option<i64> {
        self.generation
    }

    /// The base index, shared with every overlay built on it.
    #[must_use]
    pub const fn index(&self) -> &Arc<WorkspaceIndex> {
        &self.index
    }
}

impl fmt::Debug for WorkspaceBase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceBase")
            .field("generation", &self.generation)
            .field("revision", self.index.revision())
            .finish_non_exhaustive()
    }
}

/// Whether an index holds every file itself or reads the unchanged ones from a base.
#[derive(Clone, Debug)]
pub(super) enum IndexLayer {
    /// The index holds every file: the main checkout's.
    Whole,
    /// The index holds the files that differ from `base` and reads the rest from it.
    Overlay {
        base: WorkspaceBase,
        /// A build over the whole tree already observed the paths of its
        /// unchanged packages. An index of only the changed files did not.
        observed_tree: bool,
        /// Paths never read from the base: changed, deleted, and renamed-from.
        shadowed: Arc<BTreeSet<ProjectPath>>,
        /// Paths whose rows the base no longer answers for: the shadowed and the added
        /// paths, the files whose module placement depends on one of them, the files
        /// whose recorded static pass read one of them, and, once resolved, every other
        /// file the resolution of this tree states other uses for than the base.
        invalidated: Arc<BTreeSet<ProjectPath>>,
        /// The static resolution of this tree over the base's, once resolved.
        edges: Option<Arc<WorkspaceSemantics>>,
        /// What this tree's own read of each file it shares with the base observed: the
        /// stat and the identity a capture of the tree compares the file against. The
        /// base's records are its own checkout's.
        reads: Arc<CheckoutReads>,
    },
}

impl IndexLayer {
    pub(super) fn reselect_documentation(
        &self,
        selection: &rift_protocol::documentation::DocumentationConfiguration,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        match self {
            Self::Whole => Ok(Self::Whole),
            Self::Overlay {
                base,
                observed_tree,
                shadowed,
                invalidated,
                edges,
                reads,
            } => {
                let index = base.index.reselect_documentation(selection, cancelled)?;
                Ok(Self::Overlay {
                    base: WorkspaceBase::new(base.generation, Arc::new(index)),
                    observed_tree: *observed_tree,
                    shadowed: Arc::clone(shadowed),
                    invalidated: Arc::clone(invalidated),
                    edges: edges.clone(),
                    reads: Arc::clone(reads),
                })
            }
        }
    }
}

/// The original checkout observation is shared by all edits. Only paths
/// read again can move to or from the base. A checkout laid over its own
/// first publication already has the original observations on the files.
#[derive(Clone, Debug, Default)]
pub(super) struct CheckoutReads {
    captured: Arc<BTreeMap<ProjectPath, ReadRecord>>,
    changed: BTreeMap<ProjectPath, Option<ReadRecord>>,
    inherited: bool,
}

impl CheckoutReads {
    pub(super) fn get(&self, path: &ProjectPath) -> Option<&ReadRecord> {
        self.changed
            .get(path)
            .map_or_else(|| self.captured.get(path), Option::as_ref)
    }
}

/// The base side of one layered map.
#[derive(Clone)]
struct Under<Value> {
    base: Arc<WorkspaceIndex>,
    shadowed: Arc<BTreeSet<ProjectPath>>,
    /// Selects the base's map of the same kind.
    field: fn(&WorkspaceIndex) -> &LayeredMap<Value>,
    /// How many base entries are not shadowed.
    visible: usize,
}

impl<Value> Under<Value> {
    fn map(&self) -> &LayeredMap<Value> {
        (self.field)(&self.base)
    }
}

/// One path-keyed map of an index: its own entries, over the base's unshadowed ones.
///
/// Every read answers for both layers, so a reader never tells an overlay index from a
/// whole one. An own entry and a visible base entry never share a path, because every
/// own path the base holds is shadowed.
#[derive(Clone)]
pub(super) struct LayeredMap<Value> {
    own: BTreeMap<ProjectPath, Value>,
    under: Option<Under<Value>>,
}

impl<Value> Default for LayeredMap<Value> {
    fn default() -> Self {
        Self {
            own: BTreeMap::new(),
            under: None,
        }
    }
}

impl<Value> From<BTreeMap<ProjectPath, Value>> for LayeredMap<Value> {
    fn from(own: BTreeMap<ProjectPath, Value>) -> Self {
        Self { own, under: None }
    }
}

impl<Value: fmt::Debug> fmt::Debug for LayeredMap<Value> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LayeredMap")
            .field("own", &self.own)
            .field("layered", &self.under.is_some())
            .finish()
    }
}

impl<Value> LayeredMap<Value> {
    /// Shares the same files with a base whose documentation selection changed.
    pub(super) fn with_layer(&self, layer: &IndexLayer) -> Self
    where
        Value: Clone,
    {
        self.with_entries(layer, self.own.clone())
    }

    pub(super) fn with_entries(
        &self,
        layer: &IndexLayer,
        entries: BTreeMap<ProjectPath, Value>,
    ) -> Self {
        match (&self.under, layer) {
            (Some(under), IndexLayer::Overlay { base, shadowed, .. }) => {
                Self::over(entries, &base.index, shadowed, under.field)
            }
            _ => entries.into(),
        }
    }

    /// Lays `own` over the base map `field` selects, less the `shadowed` paths.
    pub(super) fn over(
        own: BTreeMap<ProjectPath, Value>,
        base: &Arc<WorkspaceIndex>,
        shadowed: &Arc<BTreeSet<ProjectPath>>,
        field: fn(&WorkspaceIndex) -> &Self,
    ) -> Self {
        let below = field(base);
        let hidden = shadowed
            .iter()
            .filter(|path| below.contains_key(*path))
            .count();
        Self {
            own,
            under: Some(Under {
                base: Arc::clone(base),
                shadowed: Arc::clone(shadowed),
                field,
                visible: below.len().saturating_sub(hidden),
            }),
        }
    }

    /// The entry at `path`: this index's own, else the base's unless the path is shadowed.
    pub(super) fn get<Key>(&self, path: &Key) -> Option<&Value>
    where
        ProjectPath: Borrow<Key>,
        Key: Ord + ?Sized,
    {
        self.own.get(path).or_else(|| {
            let under = self.under.as_ref()?;
            if under.shadowed.contains(path) {
                return None;
            }
            under.map().get(path)
        })
    }

    pub(super) fn contains_key<Key>(&self, path: &Key) -> bool
    where
        ProjectPath: Borrow<Key>,
        Key: Ord + ?Sized,
    {
        self.get(path).is_some()
    }

    /// How many entries both layers answer for.
    pub(super) fn len(&self) -> usize {
        self.own
            .len()
            .saturating_add(self.under.as_ref().map_or(0, |under| under.visible))
    }

    /// The entries this index holds itself, none of them read from a base.
    pub(super) fn placement_base(&self) -> Option<&WorkspaceIndex> {
        self.under.as_ref().map(|under| under.base.as_ref())
    }

    pub(super) const fn own(&self) -> &BTreeMap<ProjectPath, Value> {
        &self.own
    }

    pub(super) const fn own_mut(&mut self) -> &mut BTreeMap<ProjectPath, Value> {
        &mut self.own
    }

    /// Hide a shared entry before replacing or removing it in a build.
    fn hide(&mut self, path: &ProjectPath) {
        if let Some(under) = &mut self.under
            && under.map().contains_key(path)
            && !under.shadowed.contains(path)
        {
            Arc::make_mut(&mut under.shadowed).insert(path.clone());
            under.visible -= 1;
        }
    }

    pub(super) fn insert(&mut self, path: ProjectPath, value: Value) {
        self.hide(&path);
        self.own.insert(path, value);
    }

    pub(super) fn remove(&mut self, path: &ProjectPath) -> Option<Value>
    where
        Value: Clone,
    {
        let value = self.own.remove(path).or_else(|| self.get(path).cloned());
        self.hide(path);
        value
    }

    /// Takes the entries this index holds itself and drops the base side.
    pub(super) fn into_own(self) -> BTreeMap<ProjectPath, Value> {
        self.own
    }

    /// Whether any entry lies below `prefix`, one directory's spelling with its trailing
    /// separator.
    pub(super) fn holds_below(&self, prefix: &str) -> bool {
        self.any_below(prefix, &|_| false)
    }

    /// Whether an entry below `prefix` is not `hidden` by a layer above this map.
    fn any_below(&self, prefix: &str, hidden: &dyn Fn(&ProjectPath) -> bool) -> bool {
        paths_below(&self.own, prefix).any(|path| !hidden(path))
            || self.under.as_ref().is_some_and(|under| {
                under.map().any_below(prefix, &|path| {
                    hidden(path) || under.shadowed.contains(path)
                })
            })
    }

    /// The paths of both layers that start with `prefix`, this index's own ones first.
    pub(super) fn keys_below<'map>(
        &'map self,
        prefix: &'map str,
    ) -> Box<dyn Iterator<Item = &'map ProjectPath> + 'map> {
        let own = paths_below(&self.own, prefix);
        let Some(under) = &self.under else {
            return Box::new(own);
        };
        let below = under.map().keys_below(prefix);
        let below = below.filter(move |path| !under.shadowed.contains(*path));
        Box::new(own.chain(below))
    }
}

/// The paths of `entries` that start with `prefix`. The map is ordered by path, so no other
/// entry is looked at.
pub(super) fn paths_below<'map, Value>(
    entries: &'map BTreeMap<ProjectPath, Value>,
    prefix: &'map str,
) -> impl Iterator<Item = &'map ProjectPath> {
    entries
        .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .map(|(path, _)| path)
        .take_while(move |path| path.as_str().starts_with(prefix))
}

impl<Value> FromIterator<(ProjectPath, Value)> for LayeredMap<Value> {
    fn from_iter<I: IntoIterator<Item = (ProjectPath, Value)>>(iter: I) -> Self {
        Self::from(BTreeMap::from_iter(iter))
    }
}

impl<Value: Sync> LayeredMap<Value> {
    /// Every entry of both layers in project-path order.
    pub(super) fn iter(&self) -> Iter<'_, Value> {
        let base = self.under.as_ref().map(|under| {
            let entries: BaseEntries<'_, Value> = Box::new(
                under
                    .map()
                    .iter()
                    .filter(|(path, _)| !under.shadowed.contains(*path)),
            );
            entries.peekable()
        });
        Iter {
            own: self.own.iter().peekable(),
            base,
            remaining: self.len(),
        }
    }

    pub(super) fn keys(&self) -> impl ExactSizeIterator<Item = &ProjectPath> {
        self.iter().map(|(path, _)| path)
    }

    pub(super) fn values(&self) -> impl ExactSizeIterator<Item = &Value> {
        self.iter().map(|(_, value)| value)
    }
}

impl<Value: Sync + Clone> LayeredMap<Value> {
    pub(super) fn materialized(self) -> BTreeMap<ProjectPath, Value> {
        if self.under.is_none() {
            self.own
        } else {
            self.flattened().into_owned()
        }
    }

    /// Both layers as one map: this index's own map when it has no base, else a copy
    /// that holds every entry.
    pub(super) fn flattened(&self) -> Cow<'_, BTreeMap<ProjectPath, Value>> {
        if self.under.is_none() {
            return Cow::Borrowed(&self.own);
        }
        Cow::Owned(
            self.iter()
                .map(|(path, value)| (path.clone(), value.clone()))
                .collect(),
        )
    }
}

impl<'map, Value: Sync> IntoIterator for &'map LayeredMap<Value> {
    type Item = (&'map ProjectPath, &'map Value);
    type IntoIter = Iter<'map, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

type BaseEntries<'map, Value> =
    Box<dyn Iterator<Item = (&'map ProjectPath, &'map Value)> + Send + 'map>;

/// The entries of a [`LayeredMap`] in project-path order.
pub(super) struct Iter<'map, Value> {
    own: Peekable<btree_map::Iter<'map, ProjectPath, Value>>,
    /// The base's entries less the shadowed ones.
    base: Option<Peekable<BaseEntries<'map, Value>>>,
    remaining: usize,
}

impl<'map, Value> Iterator for Iter<'map, Value> {
    type Item = (&'map ProjectPath, &'map Value);

    fn next(&mut self) -> Option<Self::Item> {
        let below = self.base.as_mut().and_then(Peekable::peek);
        let from_own = match (self.own.peek(), below) {
            (None, None) => return None,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((own, _)), Some((base, _))) => own <= base,
        };
        self.remaining = self.remaining.saturating_sub(1);
        if from_own {
            self.own.next()
        } else {
            self.base.as_mut()?.next()
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<Value> ExactSizeIterator for Iter<'_, Value> {}

impl WorkspaceIndex {
    /// Lays this index over `base`: it keeps the files it holds as the overlay and reads
    /// every other path from the base.
    ///
    /// This index must hold only the files that differ from the base, the changed and the
    /// added ones. `removed` names the paths the base holds and this tree does not: the
    /// deleted files, the old names of renamed ones, and the changed files the read left
    /// out with a warning alone. The warnings of this index shadow no path: a warning
    /// can name a file the base holds unchanged. Root, owner, revision, lineage and
    /// warnings stay this index's own. An index that already is an overlay moves to the
    /// new base and keeps the paths it shadowed.
    ///
    /// The overlay holds no file beside these. Those another one places elsewhere, as an
    /// edit of a manifest can, are found by a build over the tree.
    #[must_use]
    pub fn over(self, base: WorkspaceBase, removed: BTreeSet<ProjectPath>) -> Self {
        self.laid_over(base, removed, &BTreeSet::new(), false)
    }

    /// Lays this index over `base` as [`Self::over`] does, where the files of `republished`
    /// declare what the base's do and publish other names of other files. The overlay
    /// answers for their rows, and no reader of such a file is read again for its sake: a
    /// use of a published name is one of the declaration, which a changed file holds.
    #[rift_tracing::timed("index.overlay_lay", component = "index")]
    fn laid_over(
        mut self,
        base: WorkspaceBase,
        removed: BTreeSet<ProjectPath>,
        republished: &BTreeSet<ProjectPath>,
        observed_tree: bool,
    ) -> Self {
        self.build_inputs = OnceLock::new();
        let files = std::mem::take(&mut self.files).into_own();
        let text_files = std::mem::take(&mut self.text_files).into_own();
        let framework_sources = std::mem::take(&mut self.framework_sources).into_own();
        let raw_syntax = std::mem::take(&mut self.raw_syntax).into_own();
        let left_out = std::mem::take(&mut self.left_out).into_own();
        let notebooks = std::mem::take(&mut self.notebooks).into_own();
        let mut shadowed = removed;
        let mut reads = Arc::default();
        if let IndexLayer::Overlay {
            shadowed: former,
            reads: former_reads,
            ..
        } = &self.layer
        {
            shadowed.extend(former.iter().cloned());
            reads = Arc::clone(former_reads);
        }
        shadowed.extend(
            files
                .keys()
                .chain(text_files.keys())
                .chain(framework_sources.keys())
                .chain(raw_syntax.keys())
                .chain(left_out.keys())
                .chain(notebooks.keys())
                .filter(|path| base.index.holds_path(path))
                .cloned(),
        );
        let changed = shadowed
            .iter()
            .chain(files.keys())
            .filter(|path| !republished.contains(*path))
            .cloned()
            .collect::<BTreeSet<_>>();
        let shadowed = Arc::new(shadowed);
        let index = &base.index;
        self.files = LayeredMap::over(files, index, &shadowed, |base| &base.files);
        self.text_files = LayeredMap::over(text_files, index, &shadowed, |base| &base.text_files);
        self.framework_sources = LayeredMap::over(framework_sources, index, &shadowed, |base| {
            &base.framework_sources
        });
        self.raw_syntax = LayeredMap::over(raw_syntax, index, &shadowed, |base| &base.raw_syntax);
        self.left_out = LayeredMap::over(left_out, index, &shadowed, |base| &base.left_out);
        self.notebooks = LayeredMap::over(notebooks, index, &shadowed, |base| &base.notebooks);
        let mut placed = Structure::new(&self, &base.index).placed(&changed);
        placed.referring.extend(republished.iter().cloned());
        let invalidated = Arc::new(base.index.semantics.invalidated_by(
            &changed,
            &placed.roots,
            &placed.moved,
            &placed.referring,
        ));
        self.layer = IndexLayer::Overlay {
            base,
            observed_tree,
            shadowed,
            invalidated,
            edges: None,
            reads,
        };
        // A directory, a view, a documentation layer or the modules of the closed places, built
        // before this index had this base, answer for no path of it.
        self.symbol_declarations = OnceLock::new();
        self.symbol_view = OnceLock::new();
        self.left_out_reads.denied_places = OnceLock::new();
        self.left_out_reads.rust_manifests = OnceLock::new();
        self.documentation_layer = OnceLock::new();
        self
    }

    /// Builds the tree `contents` holds as an overlay of `base`: the files that differ
    /// from the base are derived and held, their edges are resolved against the base's,
    /// and every other fact is read from it. A file whose module placement the delta changes
    /// is held too: its declarations have other addresses than the base's. So is a file whose
    /// own rows follow a changed one, over any number of files between them: it publishes
    /// its names, implements its type or expands its macro.
    ///
    /// Which files those are is known once the modules of the tree are placed. The build
    /// starts with the ones `prior` held, and when this tree has others it derives the delta
    /// again with them, out of what the first pass derived. The modules are placed over the
    /// whole tree in both passes, so the second one finds the files the first did.
    ///
    /// A tree that differs at more than half of its files outgrows the base whatever else
    /// follows from them. It is built whole before anything is searched for, unless this is an
    /// edit or `prior` is an overlay.
    ///
    /// `contents` holds every file of the tree. A file the base holds under the same
    /// bytes is one the build took from it, and the overlay holds none of those. `edit`
    /// names where the tree can differ from the base; without it every file is compared.
    ///
    /// A tree whose invalidated files are more than half of it is built whole, but not by an
    /// edit, which waits for the files it changed alone: the whole build is left to the next
    /// scan of the tree or to the fold behind the publication.
    ///
    /// # Errors
    ///
    /// Returns the build error of the changed files, or of the resolution of their edges, and
    /// refuses once `cancelled` answers that the build is of no use.
    pub(super) fn built_over(
        base: &WorkspaceBase,
        (root, owner): (PathBuf, SymbolNamespace),
        contents: &IndexContents,
        (composition, limits, language, text_inclusion, (cache, lineage, proof)): IndexParts,
        (prior, edit): (Option<&Self>, Option<&EditedPaths<'_>>),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let changed = contents.changed_over(base.index(), edit.and_then(|edit| edit.near.as_ref()));
        // An overlay built before can have resolved this very tree, and it alone holds the
        // ordinary syntax of a file these contents took from it under a framework's.
        let laid = prior.is_some_and(|prior| prior.under().is_some());
        if edit.is_none() && !laid && contents.outgrow(base.index(), &changed) {
            return Self::from_parts_cancellable(
                (root, owner),
                contents.clone(),
                composition,
                limits,
                language,
                text_inclusion,
                (cache, lineage, proof),
                (
                    Some(&**base.index()),
                    super::SnapshotDocumentation::Collected,
                    cancelled,
                ),
            );
        }
        let moved = contents.moved_over(base.index(), &changed);
        super::check_cancelled(cancelled)?;
        let following = |index: &Self| {
            let (placed, published) = (
                index.semantics.placed_apart(),
                index.semantics.published_apart(),
            );
            placed
                .union(published)
                .filter(|path| contents.files.contains_key(*path))
                .filter(|path| !changed.contains(*path) && !moved.contains(*path))
                .cloned()
                .collect::<BTreeSet<_>>()
        };
        let derived = |followers: &BTreeSet<ProjectPath>, previous: Option<&Self>| {
            let (contents, frameworks, promoted, carried) = contents.reframed_over(
                (base.index(), &changed),
                moved.union(followers).cloned().collect(),
                &language,
                limits.syntax(),
                cancelled,
            )?;
            let (mut delta, removed, reads) =
                contents.differing_from(base.index(), (&changed, &promoted), edit);
            delta.shared.frameworks = Some(frameworks);
            delta.shared.framework_warnings = carried;
            let index = Self::from_parts_cancellable(
                (root.clone(), owner.clone()),
                delta,
                composition.clone(),
                limits,
                Arc::clone(&language),
                text_inclusion.clone(),
                (cache.clone(), lineage.clone(), proof.clone()),
                (previous, super::SnapshotDocumentation::Collected, cancelled),
            )?;
            Ok::<_, RiftError>((index, removed, reads))
        };
        // The files the last publication held over its base keep what it derived: an edit on
        // a branch derives the edited file, not every file of the branch.
        let previous = prior.filter(|prior| prior.under().is_some());
        let expected = previous.map(following).unwrap_or_default();
        let mut built = derived(&expected, previous)?;
        let found = following(&built.0);
        if found != expected {
            // What moved since `prior` is what the first pass found.
            let moved_since = std::mem::take(&mut built.0.lexical_projection_changes);
            built = derived(&found, Some(&built.0))?;
            built.0.lexical_projection_changes = moved_since;
        }
        let (index, removed, reads) = built;
        // A file the framework context reads otherwise has other syntax than the base's.
        let republished = found
            .into_iter()
            .filter(|path| index.semantics.published_apart().contains(path))
            .filter(|path| {
                index.frameworks.for_path(path) == base.index().frameworks.for_path(path)
            })
            .collect();
        super::check_cancelled(cancelled)?;
        let index = index
            .laid_over(base.clone(), removed, &republished, true)
            .with_shared_reads(reads);
        // Placement supplies the whole tree's binding dependents. An empty
        // overlay may have skipped placement and still needs the base's.
        if edit.is_some_and(|edit| edit.declarations_only) && !index.files.own().is_empty() {
            return Ok(index);
        }
        index.resolved_after(prior, edit.is_some(), cancelled)
    }

    /// This overlay with its edges resolved: the edges of `prior`, another build over the
    /// same base, when this overlay answers for exactly the tree that build resolved, and
    /// otherwise a resolution of the invalidated files over the base. A tree that outgrows
    /// its base is built whole unless this overlay is one of an edit.
    fn resolved_after(
        self,
        prior: Option<&Self>,
        edited: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        match prior.filter(|prior| self.holds_tree_resolved_by(prior)) {
            Some(prior) => Ok(self.carrying_resolution_of(prior)),
            None if !edited && self.outgrows_base() => self.folded(cancelled),
            None => self.resolve_edges_after(
                prior.and_then(Self::resolved_edges).map(Arc::as_ref),
                cancelled,
            ),
        }
    }

    /// Whether the invalidated files of this overlay cover more than half of its tree, which
    /// resolves no cheaper than a whole build.
    fn outgrows_base(&self) -> bool {
        self.invalidated()
            .is_some_and(|invalidated| covers_most(invalidated.len(), self.files.len()))
    }

    /// The paths at which a tree can differ from `base` once `touched` changed in this one:
    /// those and the ones this index differs at. An index that is `base` differs at none.
    pub(super) fn paths_near(&self, touched: &BTreeSet<&ProjectPath>) -> BTreeSet<ProjectPath> {
        let mut near = touched
            .iter()
            .map(|path| (*path).clone())
            .collect::<BTreeSet<_>>();
        if let Some((_, shadowed)) = self.under() {
            near.extend(
                shadowed
                    .iter()
                    .chain(self.files.own().keys())
                    .chain(self.text_files.own().keys())
                    .cloned(),
            );
        }
        near
    }

    /// Whether this overlay lies over the tree `prior` resolved: the same base, the same
    /// shadowed paths, the same bytes in every file the overlay holds, and the same build
    /// observations. The resolution reads nothing else, so its result is `prior`'s, and so
    /// are the paths `prior` invalidated once it was resolved: they hold those this overlay
    /// names before it is. A rescan that finds the bytes it read before meets this.
    fn holds_tree_resolved_by(&self, prior: &Self) -> bool {
        let (
            IndexLayer::Overlay {
                base,
                observed_tree,
                shadowed,
                invalidated,
                ..
            },
            IndexLayer::Overlay {
                base: prior_base,
                observed_tree: prior_observed_tree,
                shadowed: prior_shadowed,
                invalidated: prior_invalidated,
                edges: Some(_),
                ..
            },
        ) = (&self.layer, &prior.layer)
        else {
            return false;
        };
        !prior.has_limited_lookups()
            && Arc::ptr_eq(base.index(), prior_base.index())
            && observed_tree == prior_observed_tree
            && self.root == prior.root
            && self.build_path_requests == prior.build_path_requests
            && self.python_imports == prior.python_imports
            && self.build_paths == prior.build_paths
            && (Arc::ptr_eq(shadowed, prior_shadowed) || shadowed == prior_shadowed)
            && prior_invalidated.is_superset(invalidated)
            && same_held_bytes(self.files.own(), prior.files.own(), |file| {
                (file.source_content(), file.executable(), file.file_key())
            })
            && same_held_bytes(self.text_files.own(), prior.text_files.own(), |file| {
                (&file.content, file.executable, &file.file_key)
            })
            && same_held_bytes(
                self.framework_sources.own(),
                prior.framework_sources.own(),
                |file| (&file.content, file.executable, &file.file_key),
            )
            && same_held_bytes(self.left_out.own(), prior.left_out.own(), |state| {
                (&state.source, state.executable, &state.content)
            })
            && self
                .raw_syntax
                .own()
                .keys()
                .eq(prior.raw_syntax.own().keys())
            && self.notebooks.own().keys().eq(prior.notebooks.own().keys())
    }

    /// Takes the resolved edges and the paths they answer for of `prior`, the build of the
    /// tree this overlay holds again.
    fn carrying_resolution_of(mut self, prior: &Self) -> Self {
        if let (
            IndexLayer::Overlay {
                edges, invalidated, ..
            },
            IndexLayer::Overlay {
                edges: prior_edges,
                invalidated: prior_invalidated,
                ..
            },
        ) = (&mut self.layer, &prior.layer)
        {
            edges.clone_from(prior_edges);
            invalidated.clone_from(prior_invalidated);
        }
        self
    }

    /// Records `reads` as this overlay's own reads of the files it shares with its base.
    /// An index that holds every file has none.
    #[must_use]
    pub(super) fn with_shared_reads(mut self, shared: Arc<CheckoutReads>) -> Self {
        if let IndexLayer::Overlay { reads, .. } = &mut self.layer {
            *reads = shared;
        }
        self
    }

    /// Whether this index reads the file at `path` from its base: an overlay holds no file
    /// of its own there. An index that holds every file takes none.
    #[must_use]
    pub fn takes_from_base(&self, path: &ProjectPath) -> bool {
        self.base().is_some()
            && self.files.get(path).is_some()
            && !self.files.own().contains_key(path)
    }

    /// Whether this index takes the file at `path` from its base, and the base holds it as
    /// exactly the committed blob `blob`. The repository content table already holds the
    /// syntax facts of such a blob: the base's own build derived and stored them, so a
    /// repository seed leaves the file out instead of reading, restoring and storing it
    /// again. An index that holds every file takes none.
    #[must_use]
    pub(crate) fn takes_committed_blob_from_base(
        &self,
        path: &str,
        blob: rift_core::GitBlobId,
    ) -> bool {
        self.base().is_some()
            && !self.files.own().contains_key(path)
            && self.files.get(path).is_some_and(|file| {
                matches!(
                    file.file_key().capture_identity(),
                    Some(rift_core::FileIdentity::Blob { id, .. }) if id == blob
                )
            })
    }

    /// This tree's own reads of the files it shares with the base, when `path` is one of
    /// those files: the overlay takes the file from its base.
    pub(super) fn reads_taking(&self, path: &ProjectPath) -> Option<&CheckoutReads> {
        let IndexLayer::Overlay { reads, .. } = &self.layer else {
            return None;
        };
        (!self.text_files.own().contains_key(path)
            && !self.left_out.own().contains_key(path)
            && (!reads.inherited || reads.changed.contains_key(path)))
        .then(|| &**reads)
    }

    /// The declaration directory of this index, built by the first read that asks.
    pub(super) fn declarations(&self) -> Result<&Arc<SymbolDeclarations>, RiftError> {
        self.symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The base and the paths never read from it; `None` for an index that holds every file.
    pub(super) const fn under(&self) -> Option<(&WorkspaceBase, &Arc<BTreeSet<ProjectPath>>)> {
        match &self.layer {
            IndexLayer::Whole => None,
            IndexLayer::Overlay { base, shadowed, .. } => Some((base, shadowed)),
        }
    }

    /// Lays a directory built over this index's own files over the base's directory.
    ///
    /// A symbol that both layers declare lists its own declarations with the base's
    /// unshadowed ones, each ranked by the layer that holds it. A file that leaves its
    /// package or language incomplete does so from the layer that answers for it.
    pub(super) fn lay_declarations_over_base(
        &self,
        declarations: &mut SymbolDeclarations,
    ) -> Result<(), RiftError> {
        let Some((base, shadowed)) = self.under() else {
            return Ok(());
        };
        let mut layers = self.graph_layers();
        let (Some(above), Some(beneath)) = (layers.next(), layers.next()) else {
            return Ok(());
        };
        let below = base.index.declarations()?;
        let own_rows = std::mem::take(&mut declarations.canonical);
        declarations.canonical.reserve_exact(own_rows.len());
        for rows in own_rows.chunk_by(|a, b| a.0 == b.0) {
            let identity = &rows[0].0;
            let shared = below
                .bindings(identity)
                .filter(|(path, _)| !shadowed.contains(path.as_ref()))
                .cloned()
                .collect::<Vec<_>>();
            if shared.is_empty() {
                declarations.canonical.extend_from_slice(rows);
                continue;
            }
            let own = rows
                .iter()
                .map(|(_, binding)| binding.clone())
                .collect::<Vec<_>>();
            let [own_keys, shared_keys] = [(above, own.as_slice()), (beneath, shared.as_slice())]
                .map(|(layer, bindings)| {
                    layer
                        .index()
                        .order_keys(bindings, |held| self.definition_ranks(layer, held))
                });
            let mut ordered = own_keys
                .into_iter()
                .zip(own)
                .chain(shared_keys.into_iter().zip(shared))
                .collect::<Vec<_>>();
            ordered.sort();
            declarations.canonical.extend(
                ordered
                    .into_iter()
                    .map(|(_, binding)| (identity.clone(), binding)),
            );
        }
        for (language, packages) in &below.incomplete {
            for (package, files) in packages {
                let left = files
                    .iter()
                    .filter(|file| file.as_ref().is_none_or(|file| !shadowed.contains(file)))
                    .cloned()
                    .collect::<BTreeSet<_>>();
                if !left.is_empty() {
                    declarations
                        .incomplete
                        .entry(language.clone())
                        .or_default()
                        .entry(package.clone())
                        .or_default()
                        .extend(left);
                }
            }
        }
        let mut selected = BTreeMap::new();
        // A name a file publishes of another one is a record of that file and no declaration.
        let graph = beneath.graph();
        let recorded = shadowed
            .iter()
            .filter_map(|path| rift_core::SourceUnitId::for_project(path).ok())
            .flat_map(|unit| graph.file_record_positions(&unit).to_vec())
            .filter_map(|position| graph.record_state(position)?.1);
        let touched = declarations
            .own_from(Bound::Unbounded)
            .map(|(identity, _)| identity)
            .chain(shadowed.iter().flat_map(|path| below.declared_in(path)))
            .chain(recorded)
            .collect::<BTreeSet<_>>();
        let mut failures = Vec::new();
        for identity in touched {
            let choice = self.select_object(identity, below);
            if matches!(&choice, Selected::Recovered(object) if object.is_err()) {
                failures.push(identity.clone());
            }
            selected.insert(identity.clone(), choice);
        }
        // Old names split the base's ordered runs even when a declaration
        // was removed or its replacement has a different name.
        let previous_names = below
            .records
            .as_ref()
            .map_or_else(RecordNames::default, |records| {
                let positions = selected
                    .keys()
                    .flat_map(|id| base.index.candidate_reads.positions(graph, id));
                RecordNames::of(graph, &records.rows, positions)
            });
        declarations.under = Some(DeclarationsUnder {
            previous_names,
            base: Arc::clone(below),
            shadowed: Arc::clone(shadowed),
            selected,
            failures,
        });
        Ok(())
    }

    /// Chooses the object of `identity` among the records of the tree this overlay answers
    /// for, as a whole build counts and assembles them.
    fn select_object(&self, identity: &SymbolAddress, below: &SymbolDeclarations) -> Selected {
        let records = self.tree_records(identity);
        let record = match records.as_slice() {
            [] => return Selected::Hidden,
            [record] => record,
            _ => return Selected::Ambiguous,
        };
        match record.alone() {
            Some(index) if std::ptr::eq(index, self) => Selected::Own,
            Some(_) if matches!(below.held(identity), Held::Object(_)) => Selected::Base,
            _ => Selected::Recovered(Box::new(self.tree_object(identity, record))),
        }
    }

    /// Whether any path-keyed map of this index answers for `path`.
    pub(super) fn holds_path(&self, path: &ProjectPath) -> bool {
        self.files.contains_key(path)
            || self.text_files.contains_key(path)
            || self.framework_sources.contains_key(path)
            || self.raw_syntax.contains_key(path)
            || self.left_out.contains_key(path)
    }

    /// The base this index is laid over; `None` for an index that holds every file.
    #[must_use]
    pub const fn base(&self) -> Option<&WorkspaceBase> {
        match &self.layer {
            IndexLayer::Whole => None,
            IndexLayer::Overlay { base, .. } => Some(base),
        }
    }

    /// Whether this index never reads `path` from its base: the path is changed, deleted,
    /// or the old name of a renamed file. An index that holds every file shadows none.
    #[must_use]
    pub fn shadows(&self, path: &ProjectPath) -> bool {
        match &self.layer {
            IndexLayer::Whole => false,
            IndexLayer::Overlay { shadowed, .. } => shadowed.contains(path),
        }
    }

    /// The paths whose rows this overlay answers for in place of its base's: the changed,
    /// added, deleted and renamed files, the files whose module placement depends on one
    /// of them, the files whose recorded static pass read one of them, and every other file
    /// the resolution of this tree states other uses for. `None` for an index that holds
    /// every file.
    #[must_use]
    pub fn invalidated(&self) -> Option<&BTreeSet<ProjectPath>> {
        match &self.layer {
            IndexLayer::Whole => None,
            IndexLayer::Overlay { invalidated, .. } => Some(invalidated),
        }
    }

    /// The static resolution of this overlay's tree, resolved over its base's, as the rows
    /// of the invalidated files: every other file reads from the base. `None` for an index
    /// that holds every file and for an overlay whose edges are not resolved.
    #[must_use]
    pub fn resolved_edges(&self) -> Option<&Arc<WorkspaceSemantics>> {
        match &self.layer {
            IndexLayer::Whole => None,
            IndexLayer::Overlay { edges, .. } => edges.as_ref(),
        }
    }

    /// Resolves the edges of this overlay's tree against its base.
    ///
    /// The tree is the overlay's own files with every base file the overlay does not
    /// shadow, resolved after the base's publication: a file whose recorded passes replay
    /// keeps the rows the base holds, and every other file is resolved again with the
    /// base's files and the overlay's as context. A file that then states other uses than
    /// the base joins the invalidated set. The overlay's declarations and symbol view stay
    /// as [`Self::over`] left them. An index that holds every file resolves nothing.
    ///
    /// The build of the overlay's own files prepared the modules of this tree, so the
    /// resolution takes them from it.
    ///
    /// # Errors
    ///
    /// Returns the build error of the resolution when the tree does not index.
    pub fn resolve_edges(self) -> Result<Self, RiftError> {
        self.resolve_edges_after(None, &|| false)
    }

    /// Finish the graph of a commit held for comparisons. Concurrent
    /// comparisons keep reading the same declarations while this runs.
    ///
    /// # Errors
    /// Returns the resolution error or cancellation.
    pub fn resolve_commit(
        &self,
        earlier: &WorkspaceSemantics,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        self.with_layer(
            self.layer.clone(),
            self.notebooks.clone(),
            self.documentation_declarations.clone(),
        )
        .resolve_edges_after(Some(earlier), cancelled)
    }

    /// A module with only local bindings can resolve its own body against
    /// the placements already held by the base. A changed exported result
    /// or a reader outside this set needs the tree's resolution.
    fn local_leaf_edges(
        &self,
        base: &Self,
        contents: &IndexContents,
        invalidated: &BTreeSet<ProjectPath>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<WorkspaceSemantics>, RiftError> {
        let own = self.files.own();
        if own.is_empty() || own.len() != invalidated.len() || !own.keys().eq(invalidated.iter()) {
            return Ok(None);
        }
        let local = |file: &IndexedFile| {
            file.syntax().static_facts().is_some_and(|facts| {
                facts.has_javascript_module_statement()
                    && facts.typescript_module_imports().is_empty()
                    && facts.javascript_dynamic_imports().is_empty()
                    && facts.reexports().is_empty()
                    && facts.commonjs_writes().is_empty()
                    && facts.bindings().iter().all(|binding| {
                        matches!(
                            binding.kind,
                            rift_syntax::StaticBindingKind::Local
                                | rift_syntax::StaticBindingKind::Shadow
                        )
                    })
            })
        };
        for (path, file) in own {
            let Some(before) = base.files.get(path) else {
                return Ok(None);
            };
            if !local(before)
                || !local(file)
                || before
                    .syntax()
                    .ecmascript_body_edit(before.source(), file.syntax(), file.source())
                    .is_none_or(|edit| !edit.results.is_empty())
            {
                return Ok(None);
            }
        }
        let documents = own.values().map(Arc::as_ref).collect::<Vec<_>>();
        #[cfg(test)]
        super::PLACEMENT_DOCUMENTS.set(super::PLACEMENT_DOCUMENTS.get() + documents.len());
        let built = super::prepare_leaf_placements(
            (&self.owner, contents),
            self.limits,
            None,
            (&self.content_cache, cancelled),
            Resolution {
                preparation: Some(self.semantics.as_ref()),
                ..Resolution::default()
            },
            &documents,
            super::next_semantic_revision()?,
        )?;
        let Some(super::ProjectSemanticsAdmission::Built(built)) = built else {
            return Ok(None);
        };
        Ok(Some(built.semantics))
    }

    /// Resolves the edges as [`Self::resolve_edges`] does, and asks `cancelled` between the
    /// phases. A file that differs from the base is resolved again only when
    /// it, or something its passes read, changed since `earlier`.
    fn resolve_edges_after(
        mut self,
        earlier: Option<&WorkspaceSemantics>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        let IndexLayer::Overlay {
            base, invalidated, ..
        } = &self.layer
        else {
            return Ok(self);
        };
        let invalidated = Arc::clone(invalidated);
        let base = base.index();
        let (build_path_requests, build_paths) = self.build_observations(base);
        let contents =
            rift_tracing::traced!(component = "index", operation = "index.overlay_tree", {
                IndexContents {
                    files: self.files.clone(),
                    text_files: self.text_files.clone(),
                    framework_sources: self.framework_sources.flattened().into_owned(),
                    python_imports: Arc::clone(&self.python_imports),
                    build_path_requests,
                    build_paths,
                    raw_syntax: self.raw_syntax.flattened().into_owned(),
                    left_out: self.left_out.flattened().into_owned(),
                    warnings: Vec::new(),
                    partial: false,
                    shared: SharedFiles::default(),
                }
                .sorted()
            });
        if !base.has_limited_lookups()
            && let Some(local) = self.local_leaf_edges(base, &contents, &invalidated, cancelled)?
        {
            let answering = local.answering(&invalidated, &base.semantics);
            if let IndexLayer::Overlay { edges, .. } = &mut self.layer {
                *edges = Some(Arc::new(answering));
            }
            return Ok(self);
        }
        let built = built_contents_resolving(
            (&self.root, &self.owner),
            contents,
            self.limits,
            Some(base.semantics.as_ref()),
            (&self.content_cache, cancelled),
            Resolution {
                paths: Some(invalidated.as_ref()),
                preparation: Some(self.semantics.as_ref()),
                overlaid: Some(rift_analysis::OverlaidResolution {
                    base: base.semantics.as_ref(),
                    earlier,
                }),
            },
        )?;
        let mut answered = built.semantics.files_stating_other_uses(&base.semantics);
        answered.extend(invalidated.iter().cloned());
        let answering = built.semantics.answering(&answered, &base.semantics);
        if let IndexLayer::Overlay {
            edges, invalidated, ..
        } = &mut self.layer
        {
            *edges = Some(Arc::new(answering));
            *invalidated = Arc::new(answered);
        }
        Ok(self)
    }

    /// Resolution must see the same candidates as placement. Only an overlay
    /// built from changed files alone needs the base's other observations.
    fn build_observations(
        &self,
        base: &Self,
    ) -> (
        BTreeSet<rift_protocol::read::ProjectPath>,
        BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>,
    ) {
        if matches!(
            self.layer,
            IndexLayer::Overlay {
                observed_tree: true,
                ..
            }
        ) {
            return (self.build_path_requests.clone(), self.build_paths.clone());
        }
        let mut build_path_requests = base.build_path_requests.clone();
        build_path_requests.extend(self.build_path_requests.iter().cloned());
        let mut build_paths = base.build_paths.clone();
        build_paths.extend(
            self.build_paths
                .iter()
                .map(|(path, kind)| (path.clone(), *kind)),
        );
        (build_path_requests, build_paths)
    }

    /// What the build saw at each path the manifests of this tree ask for.
    pub(super) fn observed_builds(
        &self,
    ) -> BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>> {
        self.base().map_or_else(
            || self.build_paths.clone(),
            |base| self.build_observations(base.index()).1,
        )
    }

    /// This tree's own reads of the files it shares with its base.
    pub(super) fn shared_reads(&self) -> Option<&Arc<CheckoutReads>> {
        match &self.layer {
            IndexLayer::Whole => None,
            IndexLayer::Overlay { reads, .. } => Some(reads),
        }
    }

    /// The files each edit of this checkout resolves again: those whose rows this overlay
    /// answers for in place of its base's, and at least the ones it holds itself. An index
    /// that holds every file has none.
    #[must_use]
    pub fn resolved_file_count(&self) -> usize {
        self.invalidated().map_or(0, |invalidated| {
            invalidated.len().max(self.own_file_count())
        })
    }

    /// The files at which this tree and the one `base` holds differ, in bytes or executable
    /// bit, or `None` when `base` was derived under other inputs. Texts at two addresses are
    /// compared once; no file is read.
    #[must_use]
    pub fn files_beside(&self, base: &Self) -> Option<usize> {
        if !self.accepts_base(base) {
            return None;
        }
        let texts = self
            .text_files
            .iter()
            .filter(|(path, file)| {
                !base
                    .text_files
                    .get(*path)
                    .is_some_and(|held| shares_text(held, file) || equal_text(held, file))
            })
            .count();
        // A source outside the text selection is held for its syntax alone.
        let sources = self
            .files
            .iter()
            .filter(|(path, _)| !self.text_files.contains_key(*path))
            .filter(|(path, file)| {
                !base
                    .files
                    .get(*path)
                    .is_some_and(|held| shares_bytes(held, file) || equal_source(held, file))
            })
            .count();
        let removed = base
            .files
            .keys()
            .chain(base.text_files.keys())
            .filter(|path| !self.files.contains_key(*path) && !self.text_files.contains_key(*path))
            .collect::<BTreeSet<_>>()
            .len();
        Some(texts.saturating_add(sources).saturating_add(removed))
    }

    /// The files this index holds itself; the others are its base's.
    #[must_use]
    pub fn own_file_count(&self) -> usize {
        self.text_files.own().len()
    }

    /// Builds this tree whole: every file the overlay and its base share, held by an index
    /// that reads no base. A tree that shares less than half of its files with a base it is
    /// first laid over is built this way, and a checkout's edits are folded this way into the
    /// base its next ones lie over.
    ///
    /// The result holds the tree this overlay holds, so it answers for the same revision and
    /// can take its place. `cancelled` is asked between the phases of the build.
    ///
    /// # Errors
    ///
    /// Returns the build error of the tree, or cancellation.
    pub fn folded(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Self, RiftError> {
        let base = self.base().map(|base| Arc::clone(base.index()));
        let (build_path_requests, build_paths) = base.as_deref().map_or(
            (self.build_path_requests.clone(), self.build_paths.clone()),
            |base| self.build_observations(base),
        );
        let mut contents = IndexContents {
            files: self.files.flattened().into_owned().into(),
            text_files: self.text_files.flattened().into_owned().into(),
            framework_sources: self.framework_sources.flattened().into_owned(),
            python_imports: Arc::clone(&self.python_imports),
            build_path_requests,
            build_paths: BTreeMap::new(),
            raw_syntax: self.raw_syntax.flattened().into_owned(),
            left_out: self.left_out.flattened().into_owned(),
            warnings: self.warnings.clone(),
            partial: false,
            shared: SharedFiles::default(),
        }
        .with_own_reads(self.shared_reads());
        // The base observed the paths of packages this tree removed as well. The fold asks for
        // what its own manifests state, as the edit that follows it does, and keeps the kinds
        // this tree was resolved with.
        let inputs = contents.build_inputs();
        self.incremental_build_paths(
            &mut contents,
            &inputs,
            &super::PathChanges::default(),
            cancelled,
        )?;
        for (path, kind) in &mut contents.build_paths {
            if let Some(held) = build_paths.get(path) {
                *kind = *held;
            }
        }
        let mut folded = Self::from_parts_cancellable(
            (self.root.clone(), self.owner.clone()),
            contents,
            self.composition.clone(),
            self.limits,
            Arc::clone(&self.language),
            self.text_inclusion.clone(),
            (
                self.content_cache.clone(),
                self.lineage.clone(),
                self.read_proof.clone(),
            ),
            (
                base.as_deref(),
                super::SnapshotDocumentation::Collected,
                cancelled,
            ),
        )?;
        folded.revision = self.revision;
        folded.text_revision = self.text_revision;
        Ok(folded)
    }

    /// Source bytes this index holds that its base does not: the bytes of the overlay's
    /// own files. An index that holds every file reports its whole size.
    #[must_use]
    pub fn owned_bytes(&self) -> usize {
        Self::indexed_bytes(self.files.own(), self.text_files.own(), self.left_out.own())
    }
}

/// Whether `resolved` files are more than half of a tree of `files`: resolving that many again
/// over a base is no cheaper than a whole build.
const fn covers_most(resolved: usize, files: usize) -> bool {
    resolved.saturating_mul(2) > files
}

/// Whether two maps of held files name the same paths and hold the same bytes, executable
/// bit and file key at each, as `bytes` reads them. The key is what the resolved uses state
/// as their source, so bytes held again under a new key are not the tree resolved before.
fn same_held_bytes<Value>(
    held: &BTreeMap<ProjectPath, Value>,
    prior: &BTreeMap<ProjectPath, Value>,
    bytes: impl Fn(&Value) -> (&Arc<String>, bool, &FileKey),
) -> bool {
    held.len() == prior.len()
        && held
            .iter()
            .zip(prior)
            .all(|((path, file), (prior_path, prior_file))| {
                let ((content, executable, key), (prior_content, prior_executable, prior_key)) =
                    (bytes(file), bytes(prior_file));
                path == prior_path
                    && executable == prior_executable
                    && key == prior_key
                    && (Arc::ptr_eq(content, prior_content) || content == prior_content)
            })
}

/// The contents a build holds once the base's framework syntax is accounted for, the
/// framework context of the whole tree, the shared files promoted into the delta, and the
/// warnings of the framework syntax the other shared files keep.
pub(super) type Reframed<'contents> = (
    Cow<'contents, IndexContents>,
    Arc<rift_analysis::FrameworkContext>,
    BTreeSet<ProjectPath>,
    Vec<WorkspaceIndexWarning>,
);

/// What an edit of a publication can have changed over the base both trees lie over.
pub(super) struct EditedPaths<'edit> {
    /// A comparison reads the placed declarations without their uses.
    pub(super) declarations_only: bool,
    /// Every path at which the edited tree can differ from the base, or `None` when the
    /// publication lay over another base: every file is then compared, by the address of its
    /// text.
    pub(super) near: Option<BTreeSet<ProjectPath>>,
    /// The paths the edit read again: the read of each is the one its file records.
    pub(super) read_again: &'edit BTreeSet<&'edit ProjectPath>,
    /// The publication's own reads of the files it shares with the base.
    pub(super) reads: Option<&'edit Arc<CheckoutReads>>,
    pub(super) inherits_reads: bool,
}

impl EditedPaths<'_> {
    /// The read the edited publication records for the file at `path` in place of the
    /// base's.
    fn read_of(&self, path: &ProjectPath) -> Option<ReadRecord> {
        if self.read_again.contains(path) {
            return None;
        }
        self.reads?.get(path).copied()
    }
}

/// Whether a tree takes `text` from its base, as [`shares_bytes`] tells of a source.
pub(super) fn shares_text(held: &TextSourceFile, text: &TextSourceFile) -> bool {
    Arc::ptr_eq(&held.content, &text.content) && held.executable == text.executable
}

/// Whether a tree takes `file` from its base: the bytes the base `held` at the same path,
/// with the same executable bit.
fn shares_bytes(held: &IndexedFile, file: &IndexedFile) -> bool {
    Arc::ptr_eq(held.source_content(), file.source_content())
        && held.executable() == file.executable()
}

/// The inputs of one index publication besides its files: the provider composition, the
/// bounds, the language policy, the text selection, and the content cache, lineage and
/// read proof.
pub(super) type IndexParts = (
    rift_provider::ProviderComposition,
    crate::WorkspaceIndexLimits,
    Arc<super::WorkspaceLanguagePolicy>,
    rift_core::TextFileInclusion,
    (
        crate::WorkspaceContentCache,
        super::IndexLineage,
        super::ReadProof,
    ),
);

/// Whether two reads of a file hold the same bytes and executable bit at two addresses.
fn equal_text(held: &TextSourceFile, text: &TextSourceFile) -> bool {
    held.executable == text.executable && held.content == text.content
}

/// Whether two sources hold the same bytes and executable bit, as [`equal_text`] tells of a
/// text.
fn equal_source(held: &IndexedFile, file: &IndexedFile) -> bool {
    held.executable() == file.executable() && held.source_content() == file.source_content()
}

impl IndexContents {
    /// Takes from `base` each file these contents hold with the same bytes and executable
    /// bit at another address, so that it counts as shared: a file edited back to the text
    /// of the base leaves the overlay. The file keeps this tree's own read. Only the paths
    /// of `among` are looked at, when given, and only texts of one length are compared.
    #[rift_tracing::timed("index.overlay_equal_files", component = "index")]
    pub(super) fn take_equal_files(
        &mut self,
        base: &WorkspaceIndex,
        among: Option<&BTreeSet<&ProjectPath>>,
    ) {
        fn visit<T>(
            files: &mut BTreeMap<ProjectPath, T>,
            among: Option<&BTreeSet<&ProjectPath>>,
            mut take: impl FnMut(&ProjectPath, &mut T),
        ) {
            if let Some(paths) = among {
                for &path in paths {
                    if let Some(file) = files.get_mut(path) {
                        take(path, file);
                    }
                }
            } else {
                for (path, file) in files {
                    take(path, file);
                }
            }
        }
        if among.is_none() {
            // A different base may hold equal files the previous overlay
            // borrowed. Compare all of them once when changing bases.
            self.files = std::mem::take(&mut self.files).materialized().into();
            self.text_files = std::mem::take(&mut self.text_files).materialized().into();
        }
        let take = |files: &mut BTreeMap<ProjectPath, Arc<TextSourceFile>>,
                    held: &LayeredMap<Arc<TextSourceFile>>| {
            visit(files, among, |path, file| {
                if let Some(held) = held.get(path)
                    && !shares_text(held, file)
                    && equal_text(held, file)
                {
                    *file = Arc::new(TextSourceFile {
                        read: file.read,
                        ..(**held).clone()
                    });
                }
            });
        };
        take(self.text_files.own_mut(), &base.text_files);
        take(&mut self.framework_sources, &base.framework_sources);
        visit(self.files.own_mut(), among, |path, file| {
            if let Some(held) = base.files.get(path)
                && !shares_bytes(held, file)
                && equal_source(held, file)
            {
                *file = Arc::clone(held);
            }
        });
        visit(&mut self.left_out, among, |path, state| {
            if let Some(held) = base.left_out.get(path)
                && held.executable == state.executable
                && held.source == state.source
            {
                state.source = Arc::clone(&held.source);
            }
        });
    }

    /// The one of `earlier` that lies over `base` and holds the
    /// fewest other files than these contents, or `None` when `base` itself holds as few.
    /// `touched` names every path at which these contents can differ from `base`.
    pub(super) fn nearest_over<'index>(
        &self,
        base: &WorkspaceBase,
        earlier: &[&'index WorkspaceIndex],
        touched: &BTreeSet<&ProjectPath>,
    ) -> Option<&'index WorkspaceIndex> {
        let to_base = touched
            .iter()
            .filter(|path| self.differs_at(base.index(), path))
            .count();
        earlier
            .iter()
            .filter(|index| {
                index
                    .base()
                    .is_some_and(|held| Arc::ptr_eq(held.index(), base.index()))
            })
            .map(|index| {
                let near = index.paths_near(touched);
                let differing = near.iter().filter(|path| self.differs_at(index, path));
                (differing.count(), *index)
            })
            .filter(|(differing, _)| *differing < to_base)
            .min_by_key(|(differing, _)| *differing)
            .map(|(_, index)| index)
    }

    /// Whether these contents and `index` hold other bytes at `path`, or one of them none.
    fn differs_at(&self, index: &WorkspaceIndex, path: &ProjectPath) -> bool {
        let source = match (self.files.get(path), index.files.get(path)) {
            (Some(file), Some(held)) => !shares_bytes(held, file) && !equal_source(held, file),
            (None, None) => false,
            _ => true,
        };
        source
            || match (self.text_files.get(path), index.text_files.get(path)) {
                (Some(file), Some(held)) => !shares_text(held, file) && !equal_text(held, file),
                (None, None) => false,
                _ => true,
            }
    }

    /// Takes from `earlier` each file among `touched` that both hold with the same bytes and
    /// executable bit, so that a recorded pass finds the file it read. The text, the syntax
    /// and the file key come together: references and documentation of a file whose syntax was
    /// read under another key than its own are lost.
    ///
    /// These contents keep what their read of the file captured, unless `earlier` could not
    /// prove its own: a key made of such a read may name other bytes too, and no cache may keep
    /// a text under it. A file whose syntax follows from a framework stays as it is.
    pub(super) fn share_equal_files(
        &mut self,
        earlier: &WorkspaceIndex,
        touched: &BTreeSet<&ProjectPath>,
    ) {
        for &path in touched {
            let held = earlier.text_files.get(path);
            let (Some(text), Some(held)) = (self.text_files.get(path), held) else {
                continue;
            };
            let follows_framework = earlier.raw_syntax.contains_key(path)
                || earlier.framework_sources.contains_key(path)
                || self.framework_sources.contains_key(path);
            if follows_framework || !equal_text(held, text) {
                continue;
            }
            let captured = held.capture_identity.and(text.capture_identity);
            match (self.files.own_mut().get_mut(path), earlier.files.get(path)) {
                (Some(file), Some(parsed)) => {
                    let shared = (**parsed).clone().with_capture_identity(captured);
                    *file = Arc::new(shared);
                }
                (None, None) => {}
                _ => continue,
            }
            let shared = TextSourceFile {
                content: Arc::clone(&held.content),
                file_key: held.file_key.clone(),
                capture_identity: captured,
                ..(**text).clone()
            };
            self.text_files.insert(path.clone(), Arc::new(shared));
        }
    }

    /// The files of these contents that differ from `base`, the paths `base` holds that
    /// these contents do not, and this tree's reads of the files both share.
    ///
    /// A file is the base's when it shares the base's bytes at the same path and holds
    /// the same executable bit, which is how a read takes a file from the base. Those that
    /// do not are in `changed`, and a `forced` one is held all the same. Warnings and build
    /// observations stay whole: they describe the tree, not a file.
    #[rift_tracing::timed("index.overlay_delta", component = "index")]
    pub(super) fn differing_from(
        &self,
        base: &Arc<WorkspaceIndex>,
        (changed, forced): (&BTreeSet<ProjectPath>, &BTreeSet<ProjectPath>),
        edit: Option<&EditedPaths<'_>>,
    ) -> (Self, BTreeSet<ProjectPath>, Arc<CheckoutReads>) {
        let read_of = |path: &ProjectPath| edit.and_then(|edit| edit.read_of(path));
        let files = changed
            .union(forced)
            .filter_map(|path| Some((path, self.files.get(path)?)))
            .filter(|(path, file)| {
                forced.contains(*path)
                    || !base
                        .files
                        .get(*path)
                        .is_some_and(|held| shares_bytes(held, file))
            })
            .map(|(path, file)| (path.clone(), Arc::clone(file)))
            .collect();
        let differs =
            |path: &ProjectPath, file: &TextSourceFile, held: &LayeredMap<Arc<TextSourceFile>>| {
                forced.contains(path) || !held.get(path).is_some_and(|held| shares_text(held, file))
            };
        // The overlay records a file it holds with the read of its own checkout.
        let own = |(path, file): (&ProjectPath, &Arc<TextSourceFile>)| {
            let file = read_of(path).map_or_else(
                || Arc::clone(file),
                |read| {
                    Arc::new(TextSourceFile {
                        read: Some(read),
                        ..(**file).clone()
                    })
                },
            );
            (path.clone(), file)
        };
        let text_files = changed
            .union(forced)
            .filter_map(|path| Some((path, self.text_files.get(path)?)))
            .filter(|(path, file)| differs(path, file, &base.text_files))
            .map(own)
            .collect();
        let framework_sources = self
            .framework_sources
            .iter()
            .filter(|(path, file)| differs(path, file, &base.framework_sources))
            .map(own)
            .collect();
        let left_out = self
            .left_out
            .iter()
            .filter(|(path, state)| {
                forced.contains(*path)
                    || !base.left_out.get(*path).is_some_and(|held| {
                        Arc::ptr_eq(&held.source, &state.source)
                            && held.executable == state.executable
                    })
            })
            .map(|(path, state)| {
                let mut state = state.clone();
                state.read = read_of(path).or(state.read);
                (path.clone(), state)
            })
            .collect();
        let delta = Self {
            files,
            text_files,
            framework_sources,
            python_imports: Arc::clone(&self.python_imports),
            build_path_requests: self.build_path_requests.clone(),
            build_paths: self.build_paths.clone(),
            raw_syntax: self.raw_syntax.clone(),
            left_out,
            warnings: self.warnings.clone(),
            partial: false,
            shared: SharedFiles::default(),
        };
        let hidden = |own: &dyn Fn(&ProjectPath) -> bool,
                      present: &dyn Fn(&ProjectPath) -> bool| {
            Arc::new(
                changed
                    .union(forced)
                    .filter(|path| own(path) || !present(path))
                    .cloned()
                    .collect(),
            )
        };
        let sources = hidden(&|p| delta.files.contains_key(p), &|p| {
            self.files.contains_key(p)
        });
        let texts = hidden(&|p| delta.text_files.contains_key(p), &|p| {
            self.text_files.contains_key(p)
        });
        let mut texts = LayeredMap::over(BTreeMap::new(), base, &texts, |base| &base.text_files);
        for (path, file) in &self.framework_sources {
            if !delta.framework_sources.contains_key(path) {
                texts.insert(path.clone(), Arc::clone(file));
            }
        }
        let shared = SharedFiles {
            frameworks: None,
            framework_warnings: Vec::new(),
            base: Some(Arc::clone(base)),
            differs: !changed.is_empty()
                || self.build_paths != base.build_paths
                || self.python_imports != base.python_imports,
            files: LayeredMap::over(BTreeMap::new(), base, &sources, |base| &base.files),
            texts,
        };
        let delta = Self { shared, ..delta };
        let held = |path: &ProjectPath| {
            self.files.contains_key(path)
                || self.text_files.contains_key(path)
                || self.framework_sources.contains_key(path)
                || self.left_out.contains_key(path)
        };
        // A source or text file the base holds and this tree does not is a changed one.
        let removed = changed
            .iter()
            .chain(base.framework_sources.keys())
            .chain(base.left_out.keys())
            .filter(|path| !held(path))
            .cloned()
            .collect();
        // What the build read of each file it shares: the base's own records are those of
        // its checkout, which a capture of this tree never compares against.
        if let Some(edit) =
            edit.filter(|edit| edit.near.is_some() && (edit.reads.is_some() || edit.inherits_reads))
        {
            let mut reads = edit.reads.cloned().unwrap_or_else(|| {
                Arc::new(CheckoutReads {
                    inherited: true,
                    ..CheckoutReads::default()
                })
            });
            for path in edit
                .near
                .iter()
                .flat_map(|paths| paths.iter())
                .chain(forced)
            {
                let read =
                    if delta.text_files.contains_key(path) || delta.left_out.contains_key(path) {
                        None
                    } else {
                        read_of(path)
                            .or_else(|| self.text_files.get(path).and_then(|file| file.read))
                            .or_else(|| self.left_out.get(path).and_then(|file| file.read))
                    };
                // Only a live, borrowed file can need an override. A file
                // owned by this layer carries its own read, even after a fold.
                let borrowed = held(path)
                    && !delta.text_files.contains_key(path)
                    && !delta.left_out.contains_key(path);
                let original = if reads.inherited {
                    base.held_record(path).and_then(|held| held.read.copied())
                } else {
                    reads.captured.get(path).copied()
                };
                if !borrowed || read == original {
                    if reads.changed.contains_key(path) {
                        Arc::make_mut(&mut reads).changed.remove(path);
                    }
                } else if reads.changed.get(path) != Some(&read) {
                    Arc::make_mut(&mut reads).changed.insert(path.clone(), read);
                }
            }
            return (delta, removed, reads);
        }
        let reads = self
            .text_files
            .iter()
            .filter(|(path, _)| !delta.text_files.contains_key(*path))
            .filter_map(|(path, file)| Some((path.clone(), read_of(path).or(file.read)?)))
            .chain(
                self.left_out
                    .iter()
                    .filter(|(path, _)| !delta.left_out.contains_key(*path))
                    .filter_map(|(path, state)| {
                        Some((path.clone(), read_of(path).or(state.read)?))
                    }),
            )
            .collect();
        (
            delta,
            removed,
            Arc::new(CheckoutReads {
                captured: Arc::new(reads),
                ..CheckoutReads::default()
            }),
        )
    }

    /// Whether the files of `changed` that an overlay of `base` resolves again are by
    /// themselves more than half of this tree. A text file `base` does not hold has nothing
    /// to resolve.
    fn outgrow(&self, base: &WorkspaceIndex, changed: &BTreeSet<ProjectPath>) -> bool {
        let resolved = changed
            .iter()
            .filter(|path| self.files.contains_key(*path) || base.holds_path(path));
        covers_most(resolved.count(), self.files.len())
    }

    /// The files these contents share with `base` whose module placement the source files of
    /// `changed` can move: a `mod` line or a `#[path]` that puts an unchanged file at another
    /// address. What a manifest or a build path moves is found once the tree is placed.
    #[rift_tracing::timed("index.overlay_moved", component = "index")]
    fn moved_over(
        &self,
        base: &WorkspaceIndex,
        changed: &BTreeSet<ProjectPath>,
    ) -> BTreeSet<ProjectPath> {
        let mut moved = Structure::new(self, base).moved(changed);
        moved.retain(|path| self.files.contains_key(path) && !changed.contains(path));
        moved
    }

    /// The source and text files that differ from `base`, those it alone holds included.
    /// With `near` no other path is compared.
    #[rift_tracing::timed("index.overlay_changed", component = "index")]
    fn changed_over(
        &self,
        base: &WorkspaceIndex,
        near: Option<&BTreeSet<ProjectPath>>,
    ) -> BTreeSet<ProjectPath> {
        let differs = |path: &&ProjectPath| {
            let source = match (self.files.get(*path), base.files.get(*path)) {
                (Some(file), Some(held)) => !shares_bytes(held, file),
                (None, None) => false,
                _ => true,
            };
            source
                || match (self.text_files.get(*path), base.text_files.get(*path)) {
                    (Some(file), Some(held)) => !shares_text(held, file),
                    (Some(_), None) => true,
                    (None, Some(_)) => !self.files.contains_key(*path),
                    (None, None) => false,
                }
        };
        let compared = || {
            self.files
                .keys()
                .chain(self.text_files.keys())
                .chain(base.files.keys())
                .chain(base.text_files.keys())
                .filter(differs)
                .cloned()
                .collect::<BTreeSet<_>>()
        };
        let Some(near) = near else {
            return compared();
        };
        let changed = near
            .iter()
            .filter(differs)
            .cloned()
            .collect::<BTreeSet<_>>();
        #[cfg(test)]
        assert_eq!(changed, compared(), "an edit names every path it changed");
        changed
    }

    /// The framework context of this tree: the base's while no path of `changed` bears on
    /// it, else the base's with the changed sources read again.
    fn frameworks_over(
        &self,
        base: &WorkspaceIndex,
        changed: &BTreeSet<ProjectPath>,
        language: &super::WorkspaceLanguagePolicy,
        limits: rift_syntax::SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Arc<rift_analysis::FrameworkContext>, RiftError> {
        fn source(file: &TextSourceFile) -> rift_analysis::PackageSource<'_> {
            rift_analysis::PackageSource::new(file.path(), file.content())
                .with_identity(file.file_key())
        }
        let explicit = language.frameworks();
        if !base.frameworks.resolved_under(explicit, limits) {
            let sources = self
                .text_files
                .values()
                .chain(self.framework_sources.values())
                .map(|file| source(file))
                .collect::<Vec<_>>();
            return rift_analysis::FrameworkContext::resolve(&sources, explicit, limits, cancelled)
                .map(Arc::new);
        }
        // The sources only the framework context reads are none of the changed files above.
        let mut changed = changed.clone();
        changed.extend(
            self.framework_sources
                .iter()
                .filter(|(path, file)| {
                    !base
                        .framework_sources
                        .get(*path)
                        .is_some_and(|held| Arc::ptr_eq(&held.content, &file.content))
                })
                .map(|(path, _)| path)
                .chain(
                    base.framework_sources
                        .keys()
                        .filter(|path| !self.framework_sources.contains_key(*path)),
                )
                .cloned(),
        );
        let updated = base.frameworks.updated(
            &changed,
            &|path| {
                self.framework_sources
                    .get(path)
                    .or_else(|| self.text_files.get(path))
                    .map(|file| source(file))
            },
            cancelled,
        )?;
        Ok(updated.map_or_else(|| Arc::clone(&base.frameworks), Arc::new))
    }

    /// The framework context of the whole tree these contents hold, the contents that
    /// carry it to the files a base shares, the shared files the context moves, and the
    /// warnings of the ones it does not.
    ///
    /// The base applied its own context to the files it holds. A file this tree shares
    /// with it keeps that syntax only where this tree's context is the base's at the
    /// path: an Angular component added over an unchanged template, or removed from one,
    /// moves the template's syntax. Such a file joins `promoted`, the shared files whose rows
    /// the changed ones move. A promoted file returns with the ordinary syntax the base kept
    /// apart, and the build applies the context to it as to a changed file. A shared file the
    /// context leaves as it was brings the warnings its framework syntax recorded.
    ///
    /// # Errors
    ///
    /// Returns the refusal of the framework resolution, or cancellation.
    #[rift_tracing::timed("index.overlay_frameworks", component = "index")]
    pub(super) fn reframed_over(
        &self,
        (base, changed): (&WorkspaceIndex, &BTreeSet<ProjectPath>),
        mut promoted: BTreeSet<ProjectPath>,
        language: &super::WorkspaceLanguagePolicy,
        limits: rift_syntax::SyntaxLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Reframed<'_>, RiftError> {
        let context = self.frameworks_over(base, changed, language, limits, cancelled)?;
        let mut carried = Vec::new();
        // Any other path has no context in either tree.
        let interpreted = context
            .paths()
            .chain(base.frameworks.paths())
            .collect::<BTreeSet<_>>();
        for path in interpreted {
            let Some(file) = self.files.get(path) else {
                continue;
            };
            let shared = base
                .files
                .get(path)
                .is_some_and(|held| shares_bytes(held, file));
            if !shared || promoted.contains(path) {
                continue;
            }
            let now = context.for_path(path);
            if now != base.frameworks.for_path(path) {
                promoted.insert(path.clone());
            } else if now.is_some()
                && let Some(raw) = base.raw_syntax.get(path)
            {
                carried.extend(raw.warnings.iter().cloned());
            }
        }
        if promoted.is_empty() {
            return Ok((Cow::Borrowed(self), context, promoted, carried));
        }
        let mut adjusted = self.clone();
        for path in &promoted {
            if base.frameworks.for_path(path).is_some()
                && let Some(raw) = base.raw_syntax.get(path)
                && let Some(file) = adjusted.files.get(path)
            {
                // The file shares the text of the base, and one address of a text has one file
                // key. References and documentation of a file whose syntax was read under
                // another key than its own are lost.
                debug_assert_eq!(raw.syntax.source_identity(), Some(file.file_key()));
                let ordinary = IndexedFile::new_with_shared_syntax(
                    path.clone(),
                    Arc::clone(file.source_content()),
                    file.file_key().clone(),
                    file.executable(),
                    Arc::clone(&raw.syntax),
                )
                .with_capture_identity(file.capture_identity());
                adjusted.files.insert(path.clone(), Arc::new(ordinary));
            }
        }
        Ok((Cow::Owned(adjusted), context, promoted, carried))
    }

    /// These contents with the reads `reads` records in place of the ones their shared
    /// files hold: the files an overlay takes from its base hold the base's.
    pub(super) fn with_own_reads(mut self, reads: Option<&Arc<CheckoutReads>>) -> Self {
        let Some(reads) = reads else { return self };
        let observed = reads.captured.keys().chain(reads.changed.keys());
        for path in observed {
            let Some(read) = reads.get(path) else {
                continue;
            };
            if let Some(file) = self.text_files.own_mut().get_mut(path) {
                *file = Arc::new(TextSourceFile {
                    read: Some(*read),
                    ..(**file).clone()
                });
            }
            if let Some(state) = self.left_out.get_mut(path) {
                state.read = Some(*read);
            }
        }
        self
    }
}

/// The base side of an overlay's declaration directory: the base's own directory, shared
/// and never rebuilt, and the paths never read from it.
#[derive(Debug)]
pub(super) struct DeclarationsUnder {
    base: Arc<SymbolDeclarations>,
    shadowed: Arc<BTreeSet<ProjectPath>>,
    /// The object of every symbol the base's directory alone cannot answer for: one the
    /// overlay holds a record of, and one with a declaration in a shadowed path.
    selected: BTreeMap<SymbolAddress, Selected>,
    /// Names on the base records affected by this layer.
    previous_names: RecordNames,
    /// Failed assemblies have no declaration name to look up.
    failures: Vec<SymbolAddress>,
}

/// The object that answers for one symbol, chosen among the visible records of both
/// layers.
#[derive(Debug)]
enum Selected {
    /// Every record of the symbol lies in shadowed paths.
    Hidden,
    /// Independent visible records share the symbol.
    Ambiguous,
    /// The overlay's own record.
    Own,
    /// The base's one visible record, which the base's directory answers with.
    Base,
    /// The one record of the tree no layer's directory answers for: declarations of both
    /// layers, a base record that lost some to a shadowed path, or the one visible record
    /// of several the base holds.
    Recovered(Box<Result<ReadableSymbol, RiftError>>),
}

/// What a directory answers for one symbol.
enum Held<'held> {
    Absent,
    Ambiguous,
    Object(HeldObject<'held>),
}

type HeldObject<'held> = (&'held SymbolAddress, Object<'held>);

/// The objects of one graph's records, each assembled when it is first read and then held.
///
/// The graph is the one the directory was built over, which no edit changes, so an object
/// first read long after that still states the directory's own tree.
#[derive(Debug)]
pub(super) struct RecordObjects {
    semantics: Arc<WorkspaceSemantics>,
    /// Read once, by the first object with a declaration that states a reference or an edge.
    sources: OnceLock<rift_provider::AssemblySources>,
    rows: Vec<RecordObject>,
    names: RecordNames,
}

#[derive(Debug)]
pub(super) struct RecordObject {
    /// Whether the record assembles to an object with facts.
    readable: bool,
    /// Only this record has its address in the graph.
    unique: bool,
    object: OnceLock<Box<Result<ReadableSymbol, RiftError>>>,
}

/// One position per record, sorted by its first declaration name. Only
/// additional names and module specifiers need their own strings.
#[derive(Debug, Default)]
struct RecordNames {
    first: Box<[usize]>,
    other: BTreeMap<Box<str>, Vec<usize>>,
    failures: Vec<usize>,
}

impl RecordNames {
    fn of(
        graph: &rift_provider::NormalizedGraph,
        rows: &[RecordObject],
        positions: impl Iterator<Item = usize>,
    ) -> Self {
        let mut names = Self::default();
        let mut first = Vec::with_capacity(positions.size_hint().0);
        for pos in positions {
            let row = &rows[pos];
            let Some((_, id)) = graph.record_state(pos) else {
                continue;
            };
            if !row.readable {
                names.failures.push(pos);
                continue;
            }
            let mut members = graph
                .record_member_facts(pos)
                .filter_map(|(_, facts)| facts.map(rift_core::PortableSymbolFacts::name));
            let Some(name) = members.next() else {
                continue;
            };
            first.push((name, pos));
            for alias in members.filter(|alias| *alias != name) {
                names.other.entry(alias.into()).or_default().push(pos);
            }
            if let Some(id) = id
                && !id.as_str().contains('#')
            {
                let specifier = id.path().specifier();
                if specifier != name {
                    names
                        .other
                        .entry(specifier.into_boxed_str())
                        .or_default()
                        .push(pos);
                }
            }
        }
        first.sort_unstable_by_key(|(name, _)| *name);
        names.first = first.into_iter().map(|(_, pos)| pos).collect();
        names
    }

    fn visit(
        &self,
        graph: &rift_provider::NormalizedGraph,
        names: &[&str],
        mut add: impl FnMut(&usize),
    ) {
        let first = |pos: usize| {
            #[cfg(any(test, feature = "fixtures"))]
            super::symbol_view::count_name_entry();
            graph
                .record_member_facts(pos)
                .find_map(|(_, facts)| facts.map(rift_core::PortableSymbolFacts::name))
                .expect("indexed name")
        };
        self.failures.iter().for_each(&mut add);
        for &name in names {
            let at = self.first.partition_point(|&pos| first(pos) < name);
            self.first[at..]
                .iter()
                .take_while(|&&pos| first(pos) == name)
                .for_each(&mut add);
            self.other
                .get(name)
                .into_iter()
                .flatten()
                .for_each(&mut add);
        }
    }
}

impl RecordObjects {
    pub(super) fn of(semantics: &Arc<WorkspaceSemantics>, positions: &[usize]) -> Self {
        let graph = semantics.graph();
        let mut rows = (0..graph.record_count())
            .map(|position| RecordObject {
                readable: graph.record_assembles_facts(position),
                unique: false,
                object: OnceLock::new(),
            })
            .collect::<Vec<_>>();
        // The directory already sorted the addresses. Mark the singletons in
        // their existing slots, so each declaration can use its record number
        // directly, including when many declarations share one record.
        let groups = SymbolDeclarations::positions_from(
            positions,
            |i| SymbolDeclarations::object_identity(graph, i),
            Bound::Unbounded,
        );
        for position in groups.filter_map(|(_, position)| position) {
            rows[position].unique = true;
        }
        let names = RecordNames::of(graph, &rows, 0..rows.len());
        Self {
            semantics: Arc::clone(semantics),
            sources: OnceLock::new(),
            rows,
            names,
        }
    }

    pub(super) fn unique(&self, position: usize) -> bool {
        self.rows[position].unique
    }

    pub(super) fn readable(&self, position: usize) -> bool {
        self.rows.get(position).is_some_and(|row| row.readable)
    }

    fn assemble(
        &self,
        identity: &SymbolAddress,
        position: usize,
    ) -> Result<ReadableSymbol, RiftError> {
        #[cfg(any(test, feature = "fixtures"))]
        OBJECTS_ASSEMBLED.set(OBJECTS_ASSEMBLED.get() + 1);
        let semantics = &self.semantics;
        let related = semantics
            .graph()
            .record_contributions(position)
            .any(|held| !held.references().is_empty() || !held.edges().is_empty());
        semantics
            .graph()
            .record_at(position)
            .and_then(|record| {
                if related {
                    let sources = self.sources.get_or_init(|| semantics.assembly_sources());
                    semantics.assembled_record_from(sources, &record)
                } else {
                    semantics.assembled_record(&record)
                }
            })
            .and_then(ReadableSymbol::new)
            .ok_or_else(|| {
                errors::index::workspace_provider()
                    .source(ReadableSymbolMissing {
                        identity: identity.as_str().to_owned(),
                    })
                    .error()
            })
    }
}

/// The object one symbol has.
#[derive(Debug, Clone, Copy)]
pub(super) enum Object<'held> {
    /// The one of a record of a layer's graph.
    Record {
        records: &'held RecordObjects,
        row: &'held RecordObject,
        position: usize,
    },
    /// The one of a [`Selected::Recovered`] symbol.
    Recovered(&'held Result<ReadableSymbol, RiftError>),
}

impl<'held> Object<'held> {
    /// The object of `identity`, the symbol the directory holds it under.
    pub(super) fn read(self, identity: &SymbolAddress) -> &'held Result<ReadableSymbol, RiftError> {
        match self {
            Self::Record {
                records,
                row,
                position,
            } => row
                .object
                .get_or_init(|| Box::new(records.assemble(identity, position))),
            Self::Recovered(object) => object,
        }
    }

    /// One readable declaration needs neither grouping nor a cached presentation.
    pub(super) fn sole_source(
        self,
    ) -> Option<(
        Option<&'held rift_core::DeclarationBinding>,
        &'held rift_core::ContributionOrigin,
    )> {
        let Self::Record {
            records,
            row,
            position,
        } = self
        else {
            return None;
        };
        if !row.readable {
            return None;
        }
        records.semantics.graph().sole_record_source(position)
    }

    /// Whether a declaration of the object can have facts `select` accepts, decided without
    /// assembling it. An object that cannot be read is accepted, for its failure, and so is
    /// one that is assembled from declarations of both layers.
    pub(super) fn may_state(self, select: impl Fn(&PortableSymbolFacts) -> bool) -> bool {
        match self {
            Self::Record {
                records,
                row,
                position,
            } => {
                let mut members = records.semantics.graph().record_member_facts(position);
                !row.readable || members.any(|(_, facts)| facts.is_some_and(&select))
            }
            Self::Recovered(_) => true,
        }
    }
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    static OBJECTS_ASSEMBLED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many objects of a declaration directory this thread assembled so far. A test uses it
/// to tell which symbols a read touched.
#[cfg(any(test, feature = "fixtures"))]
#[must_use]
pub fn objects_assembled() -> usize {
    OBJECTS_ASSEMBLED.get()
}

/// The complete run for one key, in definition order within the run.
fn declaration_run<'a, K: Borrow<Q>, Q: Ord + ?Sized>(
    rows: &'a [(K, Binding)],
    key: &Q,
) -> &'a [(K, Binding)] {
    let first = rows.partition_point(|(id, _)| id.borrow() < key);
    let rest = &rows[first..];
    &rest[..rest.partition_point(|(id, _)| id.borrow() == key)]
}

impl SymbolDeclarations {
    /// The declarations of `identity` in rank order. An overlay that declares the symbol
    /// holds the list of both layers; otherwise the base's unshadowed ones answer.
    pub(super) fn bindings<'held>(
        &'held self,
        identity: &SymbolAddress,
    ) -> Box<dyn Iterator<Item = &'held Binding> + 'held> {
        let own = declaration_run(&self.canonical, identity);
        if !own.is_empty() {
            return Box::new(own.iter().map(|(_, binding)| binding));
        }
        self.below(|base| base.bindings(identity))
    }

    /// The declarations one provider-local key names.
    pub(super) fn provider_bindings<'held>(
        &'held self,
        key: &str,
    ) -> Box<dyn Iterator<Item = &'held Binding> + 'held> {
        let own = declaration_run(&self.provider, key);
        if !own.is_empty() {
            return Box::new(own.iter().map(|(_, binding)| binding));
        }
        self.below(|base| base.provider_bindings(key))
    }

    /// The base's bindings `read` selects, less the ones in a shadowed path.
    fn below<'held>(
        &'held self,
        read: impl FnOnce(&'held Self) -> Box<dyn Iterator<Item = &'held Binding> + 'held>,
    ) -> Box<dyn Iterator<Item = &'held Binding> + 'held> {
        match &self.under {
            Some(under) => Box::new(
                read(&under.base).filter(|(path, _)| !under.shadowed.contains(path.as_ref())),
            ),
            None => Box::new(std::iter::empty()),
        }
    }

    /// The base's symbol at one declaration, unless its path is shadowed.
    pub(super) fn address_below(
        &self,
        path: &ProjectPath,
        position: usize,
    ) -> Option<&SymbolAddress> {
        let under = self.under.as_ref()?;
        if under.shadowed.contains(path) {
            return None;
        }
        under.base.address(path, position)
    }

    /// The symbols with a declaration in `path`, in declaration order.
    fn declared_in<'held>(
        &'held self,
        path: &ProjectPath,
    ) -> Box<dyn Iterator<Item = &'held SymbolAddress> + 'held> {
        let own = self
            .addresses
            .get(path)
            .into_iter()
            .flat_map(|rows| rows.iter().flatten());
        match &self.under {
            Some(under) if !under.shadowed.contains(path) => {
                Box::new(own.chain(under.base.declared_in(path)))
            }
            _ => Box::new(own),
        }
    }

    fn own_from<'a>(
        &'a self,
        first: Bound<&SymbolAddress>,
    ) -> impl DoubleEndedIterator<Item = (&'a SymbolAddress, Option<usize>)> + use<'a> {
        Self::positions_from(
            &self.objects,
            |i| {
                self.records
                    .as_ref()
                    .and_then(|r| r.semantics.graph().record_state(i))
                    .and_then(|row| row.1)
                    .expect("named record")
            },
            first,
        )
    }

    fn own_position(&self, id: &SymbolAddress) -> Option<(&SymbolAddress, Option<usize>)> {
        Self::position(&self.objects, self.records.as_ref()?.semantics.graph(), id)
    }

    /// The object of one record of the graph this directory was built over.
    fn record(&self, position: usize) -> Option<Object<'_>> {
        let records = self.records.as_ref()?;
        Some(Object::Record {
            records,
            row: records.rows.get(position)?,
            position,
        })
    }

    /// The answer for `identity` from the visible records of both layers.
    fn held(&self, identity: &SymbolAddress) -> Held<'_> {
        let own = || match self.own_position(identity) {
            None => Held::Absent,
            Some((_, None)) => Held::Ambiguous,
            Some((identity, Some(position))) => self
                .record(position)
                .map_or(Held::Absent, |object| Held::Object((identity, object))),
        };
        let Some(under) = &self.under else {
            return own();
        };
        match under.selected.get_key_value(identity) {
            None | Some((_, Selected::Base)) => under.base.held(identity),
            Some((_, Selected::Hidden)) => Held::Absent,
            Some((_, Selected::Ambiguous)) => Held::Ambiguous,
            Some((_, Selected::Own)) => own(),
            Some((identity, Selected::Recovered(object))) => {
                Held::Object((identity, Object::Recovered(object.as_ref())))
            }
        }
    }

    /// The object of `identity` that no single layer's record answers for.
    pub(super) fn recovered(
        &self,
        identity: &SymbolAddress,
    ) -> Option<&Result<ReadableSymbol, RiftError>> {
        match self.under.as_ref()?.selected.get(identity)? {
            Selected::Recovered(object) => Some(object.as_ref()),
            _ => None,
        }
    }

    /// Whether independent records share `identity`, so no one object answers for it.
    pub(super) fn ambiguous(&self, identity: &SymbolAddress) -> bool {
        matches!(self.held(identity), Held::Ambiguous) || self.rust_namespace_ambiguous(identity)
    }

    pub(super) fn rust_namespace_ambiguous(&self, identity: &SymbolAddress) -> bool {
        if identity.as_str().starts_with("rift://symbol/rust/")
            && matches!(self.held(identity), Held::Absent)
        {
            let path = identity.path();
            let mut members = path.declarations().to_vec();
            let Some(last) = members.last_mut() else {
                return false;
            };
            last.push('@');
            let Ok(prefix) = identity.with_path(&path.with_declarations(members)) else {
                return false;
            };
            self.held_objects_from(Bound::Included(&prefix))
                .map_while(|(candidate, _)| candidate.as_str().strip_prefix(prefix.as_str()))
                .filter(|suffix| {
                    matches!(*suffix, "field" | "value" | "type" | "variant" | "macro")
                        || (suffix.starts_with("trait(") && suffix.ends_with(')'))
                })
                .nth(1)
                .is_some()
        } else {
            false
        }
    }

    /// The object of `identity` with the key the directory holds it under.
    pub(super) fn object(&self, identity: &SymbolAddress) -> Option<HeldObject<'_>> {
        match self.held(identity) {
            Held::Object(object) => Some(object),
            Held::Absent | Held::Ambiguous => None,
        }
    }

    /// Whether every identity of both layers has one object.
    pub(super) fn all_established(&self) -> bool {
        match &self.under {
            None => self
                .own_from(Bound::Unbounded)
                .all(|(_, position)| position.is_some()),
            Some(under) => {
                !under
                    .selected
                    .values()
                    .any(|selected| matches!(selected, Selected::Ambiguous))
                    && under.base.established_but(&|identity| {
                        under
                            .selected
                            .get(identity)
                            .is_some_and(|selected| !matches!(selected, Selected::Base))
                    })
            }
        }
    }

    /// Whether every identity has one object, the ones a layer above `decided` aside.
    fn established_but(&self, decided: &dyn Fn(&SymbolAddress) -> bool) -> bool {
        match &self.under {
            None => self
                .own_from(Bound::Unbounded)
                .all(|(identity, state)| state.is_some() || decided(identity)),
            Some(under) => {
                under.selected.iter().all(|(identity, selected)| {
                    !matches!(selected, Selected::Ambiguous) || decided(identity)
                }) && under.base.established_but(&|identity| {
                    decided(identity)
                        || under
                            .selected
                            .get(identity)
                            .is_some_and(|selected| !matches!(selected, Selected::Base))
                })
            }
        }
    }

    /// Addresses that this overlay can add to or remove from a name page.
    pub(super) fn changed_named<'a>(&'a self, name: &str, out: &mut BTreeSet<&'a SymbolAddress>) {
        let Some(under) = &self.under else { return };
        let mut include = |records: &'a RecordObjects, names: &RecordNames| {
            let graph = records.semantics.graph();
            names.visit(graph, &[name], |&pos| {
                if let Some((_, Some(id))) = graph.record_state(pos) {
                    out.insert(id);
                }
            });
        };
        if let Some(records) = &self.records {
            include(records, &records.names);
        }
        if let Some(records) = &under.base.records {
            include(records, &under.previous_names);
        }
        out.extend(&under.failures);
    }

    pub(super) fn named<'a>(
        &'a self,
        names: &[&str],
        accepts: &impl Fn(&SymbolAddress, &rift_provider::NormalizedGraph, usize) -> bool,
        out: &mut BTreeSet<&'a SymbolAddress>,
    ) {
        if let Some(records) = &self.records {
            let graph = records.semantics.graph();
            records.names.visit(graph, names, |&pos| {
                let Some((_, Some(id))) = graph.record_state(pos) else {
                    return;
                };
                if !records.readable(pos) || accepts(id, graph, pos) {
                    out.insert(id);
                }
            });
        }
        if let Some(under) = &self.under {
            under.base.named(names, accepts, out);
            // Both directories include every member name, including aliases
            // of objects assembled from the two layers.
            out.extend(&under.failures);
        }
    }

    /// The provider runs for matching records without an address, in provider order.
    pub(super) fn named_unidentified(
        &self,
        names: &[&str],
        language: Option<&str>,
    ) -> BTreeSet<usize> {
        let mut found = BTreeSet::new();
        if let Some(records) = &self.records {
            let graph = records.semantics.graph();
            records.names.visit(graph, names, |&pos| {
                if matches!(graph.record_state(pos), Some((_, None)))
                    && language.is_none_or(|language| {
                        graph.record_member_facts(pos).any(|(_, facts)| {
                            facts.is_some_and(|facts| {
                                facts.language().identity_segment() == language
                            })
                        })
                    })
                    && let Some(record) = graph.record_at(pos)
                {
                    for key in record.contributions() {
                        let symbol = key.reference().symbol();
                        if let Ok(i) = self
                            .unidentified
                            .binary_search_by(|range| self.provider[range.start].0.cmp(symbol))
                        {
                            found.insert(i);
                        }
                    }
                }
            });
        }
        found
    }

    /// The objects of both layers in address order, none of them assembled yet.
    pub(super) fn held_objects<'held>(
        &'held self,
    ) -> Box<dyn Iterator<Item = HeldObject<'held>> + 'held> {
        self.held_objects_from(Bound::Unbounded)
    }

    /// [`Self::held_objects`] from the address `first` on, without passing those before it.
    pub(super) fn held_objects_from<'held>(
        &'held self,
        first: Bound<&SymbolAddress>,
    ) -> Box<dyn Iterator<Item = HeldObject<'held>> + 'held> {
        self.ordered_objects(first, false)
    }

    pub(super) fn ordered_objects<'held>(
        &'held self,
        first: Bound<&SymbolAddress>,
        descending: bool,
    ) -> Box<dyn Iterator<Item = HeldObject<'held>> + 'held> {
        fn ordered<T>(
            mut rows: impl DoubleEndedIterator<Item = T>,
            descending: bool,
        ) -> impl Iterator<Item = T> {
            std::iter::from_fn(move || {
                if descending {
                    rows.next_back()
                } else {
                    rows.next()
                }
            })
        }
        let range = (first, Bound::Unbounded);
        let own = move |(identity, position): (&'held SymbolAddress, Option<usize>)| {
            Some((identity, self.record(position?)?))
        };
        let Some(under) = &self.under else {
            return Box::new(ordered(self.own_from(first), descending).filter_map(own));
        };
        let decided = ordered(under.selected.range::<SymbolAddress, _>(range), descending)
            .filter_map(move |(identity, selected)| match selected {
                Selected::Own => own(self.own_position(identity)?),
                Selected::Recovered(object) => Some((identity, Object::Recovered(object.as_ref()))),
                Selected::Hidden | Selected::Ambiguous | Selected::Base => None,
            });
        let base = under
            .base
            .ordered_objects(first, descending)
            .filter(|(identity, _)| {
                under
                    .selected
                    .get(*identity)
                    .is_none_or(|selected| matches!(selected, Selected::Base))
            });
        if descending {
            let reverse = |(id, object)| (std::cmp::Reverse(id), object);
            Box::new(
                Ascending::new(decided.map(reverse), base.map(reverse))
                    .map(|(id, object)| (id.0, object)),
            )
        } else {
            Box::new(Ascending::new(decided, base))
        }
    }

    #[cfg(test)]
    pub(super) fn own_provider(
        &self,
    ) -> impl Iterator<Item = &[(rift_core::ProviderSymbolId, Binding)]> {
        self.provider.chunk_by(|a, b| a.0 == b.0)
    }
}

/// Two key-ordered iterators with no key in common, read as one in key order.
pub(super) struct Ascending<Own: Iterator, Base: Iterator> {
    own: Peekable<Own>,
    base: Peekable<Base>,
}

impl<Own: Iterator, Base: Iterator> Ascending<Own, Base> {
    pub(super) fn new(own: Own, base: Base) -> Self {
        Self {
            own: own.peekable(),
            base: base.peekable(),
        }
    }
}

impl<Key, Value, Own, Base> Iterator for Ascending<Own, Base>
where
    Key: Ord,
    Own: Iterator<Item = (Key, Value)>,
    Base: Iterator<Item = (Key, Value)>,
{
    type Item = (Key, Value);

    fn next(&mut self) -> Option<Self::Item> {
        let from_own = match (self.own.peek(), self.base.peek()) {
            (None, None) => return None,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((own, _)), Some((base, _))) => own <= base,
        };
        if from_own {
            self.own.next()
        } else {
            self.base.next()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use rift_analysis::documentation::{DocumentationLayer, DocumentationProjection};
    use rift_core::{SourceVisibility, TextFileInclusion};
    use rift_protocol::documentation::DocumentationSourceIdentity;

    use super::*;
    use crate::{IndexedFile, WorkspaceIndexLimits};

    const KEPT: &str = "pub fn kept() -> u8 {\n    1\n}\n";
    const CHANGED_BASE: &str = "pub fn changed() -> u8 {\n    2\n}\n";
    const CHANGED_OVERLAY: &str = "pub fn changed() -> u16 {\n    20\n}\n";
    const DELETED: &str = "pub fn deleted() -> u8 {\n    3\n}\n";
    const RENAMED: &str = "pub fn renamed() -> u8 {\n    4\n}\n";
    const ADDED: &str = "pub fn added() -> u8 {\n    5\n}\n";

    fn path(name: &str) -> ProjectPath {
        ProjectPath::new(name).expect("fixture project path")
    }

    fn indexed(root: &Path, files: &[(&str, &str)]) -> WorkspaceIndex {
        for (name, source) in files {
            let file = root.join(name);
            fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
            fs::write(file, source).expect("fixture file");
        }
        WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture workspace must index")
    }

    #[test]
    fn a_leaf_body_edit_visits_only_the_documents_it_invalidates() {
        use super::super::PLACEMENT_DOCUMENTS;
        let root = tempfile::tempdir().expect("root");
        fs::write(
            root.path().join("unit127.ts"),
            "export function other() {} export function caller() { other(); }",
        )
        .expect("unrelated edge");
        for n in 0..127 {
            fs::write(
                root.path().join(format!("unit{n}.ts")),
                "export function leaf() { return 1; }",
            )
            .expect("unit");
        }
        let index = Arc::new(indexed(root.path(), &[]));
        index.prepare_edits();
        fs::write(
            root.path().join("unit0.ts"),
            "export function leaf() { return 2; }",
        )
        .expect("edit");
        PLACEMENT_DOCUMENTS.set(0);
        let edited = edit_now(root.path(), &index);
        let visited = PLACEMENT_DOCUMENTS.get();
        let invalidated = edited.invalidated().expect("overlay");
        assert_eq!(invalidated.len(), 1);
        assert!(
            (1..=2).contains(&visited),
            "visited {visited} documents for one leaf"
        );
        let cold = indexed(root.path(), &[]);
        let expected = use_rows(cold.static_uses());
        assert!(!expected.is_empty());
        assert_eq!(use_rows(edited.static_uses()), expected);
        assert_eq!(
            edited.symbols("leaf").expect("edited").len(),
            cold.symbols("leaf").expect("cold").len()
        );
    }

    #[test]
    fn a_leaf_edit_places_the_same_number_of_sources_in_a_larger_tree() {
        use super::super::PLACEMENT_SOURCES;
        for (extension, before, after) in [
            (
                "rs",
                "pub fn leaf() -> usize { 1 }",
                "pub fn leaf() -> usize { 2 }",
            ),
            (
                "ts",
                "export function leaf() { let x = 1; return x; }",
                "export function leaf() { let x = 2; return x; }",
            ),
            (
                "py",
                "def leaf():\n    return 1\n",
                "def leaf():\n    return 2\n",
            ),
        ] {
            for size in [8, 128] {
                let root = tempfile::tempdir().expect("root");
                for n in 0..size {
                    fs::write(root.path().join(format!("unit{n}.{extension}")), before)
                        .expect("unit");
                }
                let index = Arc::new(indexed(root.path(), &[]));
                index.prepare_edits();
                fs::write(root.path().join(format!("unit0.{extension}")), after).expect("edit");
                PLACEMENT_SOURCES.set(0);
                let edited = edit_now(root.path(), &index);
                let visited = PLACEMENT_SOURCES.get();
                assert!(
                    (1..=2).contains(&visited),
                    "{extension} placed {visited} files in a tree of {size}"
                );
                let cold = indexed(root.path(), &[]);
                assert_eq!(edited.file_count(), cold.file_count());
                assert_eq!(use_rows(edited.static_uses()), use_rows(cold.static_uses()));
                assert_eq!(
                    edited.symbols("leaf").expect("edited").len(),
                    cold.symbols("leaf").expect("cold").len()
                );
            }
        }
    }

    fn edit_now(root: &Path, index: &Arc<WorkspaceIndex>) -> Arc<WorkspaceIndex> {
        let changes = crate::capture_changes(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            index,
        )
        .expect("capture")
        .into_changes();
        Arc::new(index.edited_cancellable(&changes, &|| false).expect("edit"))
    }

    #[test]
    fn deleted_additions_leave_only_live_checkout_observations() {
        let root = tempfile::tempdir().expect("root");
        let mut index = Arc::new(indexed(
            root.path(),
            &[
                ("a.rs", KEPT),
                ("b.rs", DELETED),
                ("c.rs", RENAMED),
                ("d.rs", ADDED),
            ],
        ));
        fs::write(root.path().join("a.rs"), CHANGED_BASE).expect("edit");
        index = edit_now(root.path(), &index);
        let before = index.shared_reads().expect("overlay").changed.len();
        for n in 0..24 {
            let path = root.path().join(format!("extra{n}.rs"));
            fs::write(&path, "fn extra() {}").expect("add");
            index = edit_now(root.path(), &index);
            fs::remove_file(path).expect("delete");
            index = edit_now(root.path(), &index);
            assert_eq!(index.file_count(), 4);
            assert_eq!(index.shared_reads().expect("overlay").changed.len(), before);
        }
    }

    #[test]
    fn editing_a_worktree_borrows_the_unchanged_file_maps() {
        let (index, _roots) = overlay();
        let kept = path("src/kept.rs");
        let file = index.files.get(&kept).expect("shared source");
        let text = index.text_files.get(&kept).expect("shared text");
        let counts = || (Arc::strong_count(file), Arc::strong_count(text));
        let before = counts();
        let touched = path("src/changed.rs");
        let contents = IndexContents::without(&index, &BTreeSet::from([&touched]));
        assert_eq!(counts(), before);
        assert!(Arc::ptr_eq(
            file,
            contents.files.get(&kept).expect("held source")
        ));
        assert!(Arc::ptr_eq(
            text,
            contents.text_files.get(&kept).expect("held text")
        ));
    }

    /// A base of four files and an overlay that changes one, deletes one, renames one and
    /// adds one.
    fn overlay() -> (WorkspaceIndex, [tempfile::TempDir; 2]) {
        let main = tempfile::tempdir().expect("main checkout");
        let worktree = tempfile::tempdir().expect("worktree");
        let base = indexed(
            main.path(),
            &[
                ("src/changed.rs", CHANGED_BASE),
                ("src/deleted.rs", DELETED),
                ("src/kept.rs", KEPT),
                ("src/old/renamed.rs", RENAMED),
            ],
        );
        let delta = indexed(
            worktree.path(),
            &[
                ("src/added.rs", ADDED),
                ("src/changed.rs", CHANGED_OVERLAY),
                ("src/new/renamed.rs", RENAMED),
            ],
        );
        let removed = BTreeSet::from([path("src/deleted.rs"), path("src/old/renamed.rs")]);
        let index = delta.over(WorkspaceBase::new(Some(7), Arc::new(base)), removed);
        (index, [main, worktree])
    }

    #[test]
    fn a_changed_path_reads_the_overlay() {
        let (index, _roots) = overlay();
        let changed = path("src/changed.rs");
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        assert_eq!(
            index.file(&changed).expect("file").source(),
            CHANGED_OVERLAY
        );
        assert_eq!(
            index.text_file(&changed).expect("text file").content(),
            CHANGED_OVERLAY
        );
        assert_ne!(index.file_state(&changed), base.file_state(&changed));
        assert!(index.shadows(&changed));
    }

    #[test]
    fn an_added_path_reads_the_overlay_and_an_unchanged_one_the_base() {
        let (index, _roots) = overlay();
        let added = path("src/added.rs");
        let kept = path("src/kept.rs");
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        assert_eq!(index.file(&added).expect("file").source(), ADDED);
        assert!(!index.shadows(&added));
        assert!(std::ptr::eq(
            index.file(&kept).expect("file"),
            base.file(&kept).expect("base file"),
        ));
        assert_eq!(index.text_file(&kept).expect("text file").content(), KEPT);
        assert_eq!(index.file_state(&kept), base.file_state(&kept));
    }

    #[test]
    fn a_deleted_path_reads_neither_layer() {
        let (index, _roots) = overlay();
        let deleted = path("src/deleted.rs");

        assert!(index.file(&deleted).is_none());
        assert!(index.text_file(&deleted).is_none());
        assert!(index.file_state(&deleted).is_none());
        assert!(index.file_key(&deleted).is_none());
        assert!(index.shadows(&deleted));
    }

    #[test]
    fn a_renamed_path_reads_its_new_name_alone() {
        let (index, _roots) = overlay();
        let old = path("src/old/renamed.rs");
        let new = path("src/new/renamed.rs");

        assert!(index.file(&old).is_none());
        assert!(index.text_file(&old).is_none());
        assert_eq!(index.file(&new).expect("file").source(), RENAMED);
        assert!(!index.holds_files_below(&path("src/old")));
        assert!(index.holds_files_below(&path("src/new")));
    }

    #[test]
    fn iterators_walk_both_layers_in_path_order() {
        let (index, _roots) = overlay();
        let expected = [
            "src/added.rs",
            "src/changed.rs",
            "src/kept.rs",
            "src/new/renamed.rs",
        ];

        let files = index.files();
        assert_eq!(files.len(), expected.len());
        assert_eq!(
            files.map(|file| file.path().as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            index
                .text_files()
                .map(|file| file.path().as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(index.file_count(), expected.len());
        assert_eq!(index.text_file_count(), expected.len());
        assert_eq!(
            index
                .file_states()
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// Lays a delta that holds only `src/changed.rs` with `bytes` over a base of two
    /// files, next to a whole build of the same tree.
    fn left_out_overlay(bytes: &[u8]) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 3]) {
        let main = tempfile::tempdir().expect("main checkout");
        let worktree = tempfile::tempdir().expect("worktree");
        let whole = tempfile::tempdir().expect("whole tree");
        let base = indexed(
            main.path(),
            &[("src/changed.rs", CHANGED_BASE), ("src/kept.rs", KEPT)],
        );
        for root in [worktree.path(), whole.path()] {
            fs::create_dir_all(root.join("src")).expect("fixture directory");
            fs::write(root.join("src/changed.rs"), bytes).expect("left-out file");
        }
        let delta = indexed(worktree.path(), &[]);
        let whole_index = indexed(whole.path(), &[("src/kept.rs", KEPT)]);
        let removed = BTreeSet::from([path("src/changed.rs")]);
        let index = delta.over(WorkspaceBase::new(Some(7), Arc::new(base)), removed);
        (index, whole_index, [main, worktree, whole])
    }

    fn assert_reads_as_whole(index: &WorkspaceIndex, whole: &WorkspaceIndex) {
        let changed = path("src/changed.rs");
        let kept = path("src/kept.rs");

        assert!(index.shadows(&changed));
        assert!(index.file(&changed).is_none());
        assert!(index.text_file(&changed).is_none());
        assert_eq!(index.file_state(&changed), whole.file_state(&changed));
        assert_eq!(index.record(&changed), whole.record(&changed));
        assert!(index.file_state(&kept).is_some());
        assert_eq!(index.warnings(), whole.warnings());
        assert_eq!(index.file_count(), whole.file_count());
        assert_eq!(index.text_file_count(), whole.text_file_count());
        let paths = |index: &WorkspaceIndex| {
            (
                index
                    .files()
                    .map(|file| file.path().clone())
                    .collect::<Vec<_>>(),
                index
                    .text_files()
                    .map(|file| file.path().clone())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(paths(index), paths(whole));
        assert_eq!(paths(index).0, [kept]);
    }

    #[test]
    fn a_base_file_turned_binary_reads_as_a_whole_build() {
        let (index, whole, _roots) = left_out_overlay(b"pub fn changed() {}\0");

        assert_eq!(
            index.warnings(),
            [super::super::WorkspaceIndexWarning::BinarySource(path(
                "src/changed.rs"
            ))]
        );
        assert_reads_as_whole(&index, &whole);
    }

    #[test]
    fn a_base_file_turned_invalid_utf8_reads_as_a_whole_build() {
        let (index, whole, _roots) = left_out_overlay(&[0xff]);

        assert_eq!(index.warnings().len(), 1);
        assert_reads_as_whole(&index, &whole);
    }

    #[test]
    fn a_base_file_turned_oversized_reads_as_a_whole_build() {
        let oversized = vec![b'x'; WorkspaceIndexLimits::default().file_bytes_max() + 1];
        let (index, whole, _roots) = left_out_overlay(&oversized);

        assert_eq!(index.warnings().len(), 1);
        assert_reads_as_whole(&index, &whole);
    }

    const MANIFEST_A: &str = "[package]\nname = \"alpha\"\nversion = \"1.0.0\"\n";
    const MANIFEST_B: &str = "[package]\nname = \"beta\"\nversion = \"1.0.0\"\n";
    const LIB_A: &str = "pub mod changed;\npub mod kept;\n";
    const SYMBOLS_BASE: &str = "pub fn stays() {}\npub fn removed() {}\n";
    const SYMBOLS_OVERLAY: &str = "pub fn stays() {}\npub fn added() {}\n";
    const SHARED: &str = "pub fn shared() {}\n";
    const LIB_B: &str = "pub mod broken;\npub fn other() {}\n";
    /// A module with a parse error leaves its package's identities incomplete.
    const BROKEN: &str = "pub fn stray( {}\n";

    /// Two packages on main, a worktree that edits one file of `alpha`, and a whole build
    /// of the worktree's tree.
    fn symbol_layers() -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 3]) {
        let main = tempfile::tempdir().expect("main checkout");
        let worktree = tempfile::tempdir().expect("worktree");
        let whole = tempfile::tempdir().expect("whole tree");
        let untouched = [
            ("alpha/Cargo.toml", MANIFEST_A),
            ("alpha/src/lib.rs", LIB_A),
            ("alpha/src/kept.rs", SHARED),
            ("beta/Cargo.toml", MANIFEST_B),
            ("beta/src/lib.rs", LIB_B),
            ("beta/src/broken.rs", BROKEN),
        ];
        indexed(main.path(), &untouched);
        let base = indexed(main.path(), &[("alpha/src/changed.rs", SYMBOLS_BASE)]);
        let delta = indexed(
            worktree.path(),
            &[
                ("alpha/Cargo.toml", MANIFEST_A),
                ("alpha/src/lib.rs", LIB_A),
                ("alpha/src/changed.rs", SYMBOLS_OVERLAY),
            ],
        );
        indexed(whole.path(), &untouched);
        let whole_index = indexed(whole.path(), &[("alpha/src/changed.rs", SYMBOLS_OVERLAY)]);
        let removed = BTreeSet::from([path("src/changed.rs")]);
        let index = delta.over(WorkspaceBase::new(Some(7), Arc::new(base)), removed);
        (index, whole_index, [main, worktree, whole])
    }

    /// The symbol of the declaration named `name` in `file`, as `index` establishes it.
    fn symbol_of(index: &WorkspaceIndex, file: &str, name: &str) -> Option<SymbolAddress> {
        let file = path(file);
        let position = index
            .file(&file)?
            .syntax()
            .symbols()
            .iter()
            .position(|symbol| symbol.name == name)?;
        index.symbol_fqdn_at(&file, position).expect("directory")
    }

    fn declared_in(index: &WorkspaceIndex, identity: &SymbolAddress) -> Vec<(ProjectPath, String)> {
        let (page, total) = index
            .symbols_by_identity_page(identity, 0, 64)
            .expect("page");
        assert_eq!(page.len(), total);
        page.iter()
            .map(|matched| (matched.file.path().clone(), matched.symbol.name.clone()))
            .collect()
    }

    #[test]
    fn a_symbol_removed_in_the_worktree_is_not_found() {
        let (index, whole, _roots) = symbol_layers();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let removed =
            symbol_of(&base, "alpha/src/changed.rs", "removed").expect("the base's symbol");

        assert!(symbol_of(&index, "alpha/src/changed.rs", "removed").is_none());
        assert!(declared_in(&index, &removed).is_empty());
        assert!(index.object_by_identity(&removed).expect("read").is_none());
        let view = index.symbol_view().expect("view");
        assert!(view.object_by_identity(&removed).expect("read").is_none());
        assert!(view.established_identity(&removed).is_none());
        assert!(view.objects().all(|(identity, _)| *identity != removed));
        assert!(whole.object_by_identity(&removed).expect("read").is_none());
    }

    #[test]
    fn a_symbol_added_in_the_worktree_is_found() {
        let (index, whole, _roots) = symbol_layers();
        let added = symbol_of(&index, "alpha/src/changed.rs", "added").expect("the added symbol");

        assert_eq!(
            Some(&added),
            symbol_of(&whole, "alpha/src/changed.rs", "added").as_ref()
        );
        assert_eq!(declared_in(&index, &added), declared_in(&whole, &added));
        assert!(index.object_by_identity(&added).expect("read").is_some());
        let view = index.symbol_view().expect("view");
        let (page, total) = view.symbols_by_identity_page(&added, 0, 8).expect("page");
        assert_eq!((page.len(), total), (1, 1));
        assert_eq!(page[0].file.source(), SYMBOLS_OVERLAY);
    }

    #[test]
    fn rust_declarations_in_an_untouched_crate_use_its_base_placement() {
        let (index, whole, _roots) = symbol_layers();
        let file = "beta/src/lib.rs";
        assert!(index.takes_from_base(&path(file)));
        let other = symbol_of(&whole, file, "other").expect("function");
        assert_eq!(symbol_of(&index, file, "other").as_ref(), Some(&other));
        assert_eq!(
            declared_in(&index, &other),
            [(path(file), "other".to_owned())]
        );
        let view = index.symbol_view().expect("view");
        let (rows, total) = view.symbols_by_identity_page(&other, 0, 1).expect("page");
        assert_eq!((rows.len(), total), (1, 1));
        assert_eq!(rows[0].symbol.name, "other");
    }

    #[test]
    fn a_symbol_in_a_shared_file_is_found_through_the_base() {
        let (index, whole, _roots) = symbol_layers();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let shared = symbol_of(&index, "alpha/src/kept.rs", "shared").expect("the shared symbol");

        assert_eq!(
            Some(&shared),
            symbol_of(&whole, "alpha/src/kept.rs", "shared").as_ref()
        );
        assert_eq!(declared_in(&index, &shared), declared_in(&whole, &shared));
        let view = index.symbol_view().expect("view");
        let below = base.symbol_view().expect("base view");
        let kept = path("alpha/src/kept.rs");
        assert!(std::ptr::eq(
            view.file(&kept).expect("file"),
            below.file(&kept).expect("base file"),
        ));
        assert_eq!(
            view.object_by_identity(&shared)
                .expect("read")
                .expect("object")
                .facts(),
            whole
                .object_by_identity(&shared)
                .expect("read")
                .expect("object")
                .facts()
        );
        assert_eq!(view.symbol_fqdn_at(&kept, 0), Some(&shared));
    }

    #[test]
    fn symbol_lookups_equal_a_whole_build() {
        let (index, whole, _roots) = symbol_layers();
        let view = index.symbol_view().expect("view");
        let whole_view = whole.symbol_view().expect("whole view");

        assert_eq!(
            view.files().map(IndexedFile::path).collect::<Vec<_>>(),
            whole_view
                .files()
                .map(IndexedFile::path)
                .collect::<Vec<_>>()
        );
        for file in whole.files() {
            for position in 0..file.syntax().symbols().len() {
                let identity = whole.symbol_fqdn_at(file.path(), position).expect("whole");
                assert_eq!(
                    index
                        .symbol_fqdn_at(file.path(), position)
                        .expect("overlay"),
                    identity,
                    "{} declaration {position}",
                    file.path().as_str()
                );
                assert_eq!(
                    view.symbol_fqdn_at(file.path(), position),
                    identity.as_ref()
                );
                let Some(identity) = identity else { continue };
                assert_eq!(
                    declared_in(&index, &identity),
                    declared_in(&whole, &identity)
                );
                assert_eq!(
                    view.object_by_identity(&identity).expect("read").is_some(),
                    whole_view
                        .object_by_identity(&identity)
                        .expect("read")
                        .is_some(),
                    "{}",
                    identity.as_str()
                );
            }
        }
        assert_eq!(
            view.objects()
                .map(|(identity, _)| identity)
                .collect::<Vec<_>>(),
            whole_view
                .objects()
                .map(|(identity, _)| identity)
                .collect::<Vec<_>>()
        );
        assert_eq!(view.objects_complete(), whole_view.objects_complete());
    }

    /// From any address on, both layers give the objects that they give from the first one.
    #[test]
    fn the_objects_from_an_address_on_are_the_last_of_all() {
        let (index, _whole, _roots) = symbol_layers();
        let declarations = index.declarations().expect("declarations");
        let from = |first: Bound<&SymbolAddress>| {
            let objects = declarations.held_objects_from(first);
            objects
                .map(|(identity, _)| identity.clone())
                .collect::<Vec<_>>()
        };
        let all = from(Bound::Unbounded);
        for (file, name) in [("changed", "added"), ("kept", "shared")] {
            let held = symbol_of(&index, &format!("alpha/src/{file}.rs"), name);
            assert!(all.contains(&held.expect("a symbol of each layer")));
        }
        for (position, first) in all.iter().enumerate() {
            assert_eq!(from(Bound::Included(first)), all[position..]);
        }
    }

    #[test]
    fn objects_over_a_base_equal_a_whole_builds_and_are_assembled_when_read() {
        let (index, whole, _roots) = symbol_layers();
        let whole_view = whole.symbol_view().expect("whole view");
        let before = objects_assembled();
        let view = index.symbol_view().expect("view");
        let identities = view.established_identities().collect::<Vec<_>>();
        assert_eq!(objects_assembled(), before);
        assert!(
            whole_view
                .established_identities()
                .eq(identities.iter().copied())
        );

        let facts = |view: &crate::WorkspaceSymbolView| {
            view.objects()
                .map(|(identity, object)| {
                    let object = object.expect("readable");
                    (identity.clone(), format!("{:?}", object.facts()))
                })
                .collect::<Vec<_>>()
        };
        for name in ["added", "removed", "shared", "stays"] {
            let named = |view: &crate::WorkspaceSymbolView| {
                view.objects_matching(|_, facts| facts.name() == name)
                    .map(|(identity, object)| (identity.clone(), object.expect("readable")))
                    .filter(|(_, object)| object.facts().name() == name)
                    .map(|(identity, _)| identity)
                    .collect::<Vec<_>>()
            };
            assert_eq!(named(&view), named(&whole_view), "{name}");
        }
        let objects = facts(&view);
        assert_eq!(objects, facts(&whole_view));
        assert_eq!(objects.len(), identities.len());
    }

    /// An edit reads the objects of the files it leaves alone from the base, where the reads
    /// of the state before it left them.
    #[test]
    fn an_edit_assembles_no_object_of_its_base_again() {
        let (index, _whole, _roots) = symbol_layers();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let base_view = base.symbol_view().expect("base view");
        let held = base_view.objects().count();
        assert!(held > 0);

        let view = index.symbol_view().expect("view");
        let before = objects_assembled();
        let objects = view
            .objects()
            .map(|(identity, object)| (identity, object.expect("readable")))
            .collect::<Vec<_>>();
        let assembled = objects_assembled() - before;
        let shared = objects
            .iter()
            .filter(|(identity, object)| {
                let below = base_view.objects().find(|(below, _)| below == identity);
                below.is_some_and(|(_, below)| std::ptr::eq(below.expect("readable"), *object))
            })
            .count();
        assert!(shared > 0, "the unchanged file's objects are the base's");
        assert!(assembled > 0, "the edited files' objects are new");
        assert!(assembled + shared <= objects.len(), "{assembled} {shared}");

        let before = objects_assembled();
        assert_eq!(view.objects().count(), objects.len());
        assert_eq!(objects_assembled(), before, "each is assembled once");
    }

    #[test]
    fn completeness_of_an_untouched_package_is_the_bases() {
        let (index, whole, _roots) = symbol_layers();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let other = symbol_of(&index, "beta/src/lib.rs", "other").expect("beta's symbol");
        let stays = symbol_of(&index, "alpha/src/changed.rs", "stays").expect("alpha's symbol");
        let view = index.symbol_view().expect("view");

        let held = &base.declarations().expect("directory").incomplete;
        assert_eq!(
            held.values().flat_map(BTreeMap::keys).collect::<Vec<_>>(),
            [&Some("beta".to_owned())]
        );
        assert_eq!(&index.declarations().expect("directory").incomplete, held);
        assert!(!base.exact_coverage_complete(&other).expect("coverage"));
        assert!(!index.exact_coverage_complete(&other).expect("coverage"));
        assert!(!view.exact_coverage_complete(&other));
        assert!(index.exact_coverage_complete(&stays).expect("coverage"));
        assert!(view.exact_coverage_complete(&stays));
        for identity in [&other, &stays] {
            assert_eq!(
                index.exact_coverage_complete(identity).expect("coverage"),
                whole.exact_coverage_complete(identity).expect("coverage")
            );
        }
        let rust = other.language();
        assert_eq!(
            index.identity_coverage_complete(&rust).expect("coverage"),
            whole.identity_coverage_complete(&rust).expect("coverage")
        );
    }

    /// A worktree adds a component over a template and removes it again.
    #[test]
    fn a_template_of_a_worktree_is_ordinary_markup_without_its_component() {
        const COMPONENT: &str = "import { Component } from '@angular/core';\n@Component({ selector: 'app-view', templateUrl: './view.html' })\nexport class View {\n  note = 'view';\n}\n";
        const OTHERS: [(&str, &str); 7] = [
            ("package.json", "{}\n"),
            ("a.ts", "export const a = 1;\n"),
            ("b.ts", "export const b = 1;\n"),
            ("c.ts", "export const c = 1;\n"),
            ("d.ts", "export const d = 1;\n"),
            ("e.ts", "export const e = 1;\n"),
            ("f.ts", "export const f = 1;\n"),
        ];
        let template = ("view.html", "<p>{{ note }}</p>\n");
        let markup = |index: &WorkspaceIndex| {
            let file = index.file(&path("view.html")).expect("the template");
            let names = file.syntax().symbols().iter();
            (
                file.syntax().language().identity_segment(),
                names.map(|symbol| symbol.name.clone()).collect::<Vec<_>>(),
            )
        };
        for (case, main, layered) in [
            ("a template of the worktree", OTHERS.to_vec(), true),
            (
                "a worktree that outgrows main",
                vec![OTHERS[0], template],
                false,
            ),
        ] {
            let roots = [(); 2].map(|()| tempfile::tempdir().expect("root"));
            let base = indexed(roots[0].path(), &main);
            let root = roots[1].path();
            let ordinary = markup(&indexed(root, &[&main[..], &[template]].concat()));
            let component = root.join("view.ts");
            fs::write(&component, COMPONENT).expect("the component");

            let mut preparation = crate::WorkspaceIndexPreparation::new(
                root,
                WorkspaceIndexLimits::default(),
                &TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            )
            .expect("preparation");
            assert!(preparation.overlay_on(WorkspaceBase::new(Some(7), Arc::new(base))));
            let total = preparation
                .discover(&SourceVisibility::default(), &|| false)
                .expect("discovery");
            let owned = preparation
                .advance_to(total, &|| false)
                .expect("overlay build");
            assert_eq!(owned.base().is_some(), layered, "{case}");
            assert_eq!(markup(&owned).0, "html:angular", "{case}");

            fs::remove_file(&component).expect("delete the component");
            let capture = crate::capture_changes(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &owned,
            )
            .expect("capture");
            let alone = owned.rebuilt(capture.changes()).expect("rebuild");
            assert_eq!(markup(&alone), ordinary, "{case}");
        }
    }

    #[test]
    fn a_package_is_as_complete_as_the_files_left_in_it() {
        const EDITED: &str = "pub mod broken;\npub fn other() -> u8 {\n    1\n}\n";
        const ALONE: &str = "pub fn other() {}\n";
        let manifest = ("beta/Cargo.toml", MANIFEST_B);
        let broken = ("beta/src/broken.rs", BROKEN);
        let library = |text| ("beta/src/lib.rs", text);
        let note = ("note.md", "# Note\n");
        let gone: &[&str] = &["beta/src/broken.rs"];
        for (edit, main, changed, removed, tree, complete) in [
            (
                "another file of the package",
                [manifest, library(LIB_B), broken],
                vec![manifest, library(EDITED)],
                &[][..],
                vec![manifest, library(EDITED), broken],
                false,
            ),
            (
                "the broken file is deleted",
                [manifest, library(ALONE), broken],
                vec![note],
                gone,
                vec![manifest, library(ALONE), note],
                true,
            ),
        ] {
            let (index, whole, _roots) = layers(&main, &changed, removed, &tree);
            let base = index.base().expect("an overlay has a base").index();
            let other = symbol_of(&whole, "beta/src/lib.rs", "other").expect("beta's symbol");
            let covered = |index: &WorkspaceIndex| {
                let covered = index.exact_coverage_complete(&other);
                covered.expect("coverage")
            };
            assert!(!covered(base), "{edit}: main holds the broken file");
            assert_eq!(covered(&whole), complete, "{edit}");
            assert_eq!(covered(&index), complete, "{edit}");
        }
    }

    /// `files` as an index, then `edit` as an edit over it, next to a whole build.
    fn edited_beside_whole(
        files: &[(&str, &str)],
        edit: (&str, &str),
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 2]) {
        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(root.path(), files));
        let file = root.path().join(edit.0);
        fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        fs::write(file, edit.1).expect("edit");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &base,
        )
        .expect("capture")
        .into_changes();
        let edited = base
            .edited_cancellable(&changes, &|| false)
            .expect("the edit");
        let other = tempfile::tempdir().expect("other root");
        indexed(other.path(), files);
        let whole = indexed(other.path(), &[edit]);
        (edited, whole, [root, other])
    }

    #[test]
    fn the_uses_of_an_edited_file_are_resolved_with_the_whole_tree_alone() {
        let trees = [
            (
                [
                    ("shape.py", "def area():\n    return 1\n"),
                    (
                        "report.py",
                        "from shape import area\n\n\ndef first():\n    return area()\n",
                    ),
                ],
                (
                    "report.py",
                    "from shape import area\n\n\ndef first():\n    return area() + area()\n",
                ),
            ),
            (
                [
                    ("shape.ts", "export function area() { return 1; }\n"),
                    (
                        "report.ts",
                        "import { area } from './shape';\nexport function first() { return area(); }\n",
                    ),
                ],
                (
                    "report.ts",
                    "import { area } from './shape';\nexport function first() { return area() + area(); }\n",
                ),
            ),
        ];
        for (files, edit) in trees {
            let (edited, whole, _roots) = edited_beside_whole(&files, edit);
            assert!(edited.base().is_some(), "{}", edit.0);
            // The build of the edited file alone resolves none of them.
            assert_eq!(edited.semantics.static_use_count(), 0, "{}", edit.0);
            assert!(whole.static_use_count() > 0, "{}", edit.0);
            assert_eq!(
                edited.static_use_count(),
                whole.static_use_count(),
                "{}",
                edit.0
            );
            assert_eq!(edited.usage_counts(), whole.usage_counts(), "{}", edit.0);
        }
    }

    /// The edit of a Rust file takes the names of the JavaScript and TypeScript files over
    /// from the base. The edges of these files stay those of a build from nothing, also after
    /// the edits that follow.
    #[test]
    fn edits_beside_the_ecmascript_files_keep_their_names_and_edges() {
        const FILES: [(&str, &str); 7] = [
            (
                "Cargo.toml",
                "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "package.json",
                "{ \"name\": \"sample\", \"version\": \"0.1.0\" }\n",
            ),
            ("src/lib.rs", "pub fn start() -> u8 {\n    1\n}\n"),
            ("pkg/names.ts", "export function first() { return 1; }\n"),
            (
                "pkg/index.ts",
                "export { first as renamed } from './names';\n",
            ),
            (
                "pkg/plain.js",
                "function inner() { return 1; }\nexport function outer() { return inner(); }\n",
            ),
            (
                "pkg/user.ts",
                "import { renamed } from './index';\nexport function used() { return renamed(); }\n",
            ),
        ];
        // The third edit and the unrelated addition keep the second edit's placements.
        const EDITS: [(&str, &str, Option<bool>); 5] = [
            (
                "src/lib.rs",
                "pub fn start() -> u8 {\n    added()\n}\npub fn added() -> u8 {\n    2\n}\n",
                Some(true),
            ),
            (
                "pkg/names.ts",
                "export function other() { return 2; }\nexport function first() { return other(); }\n",
                Some(false),
            ),
            ("src/lib.rs", "pub fn start() {}\n", Some(true)),
            ("another.py", "def another():\n    pass\n", Some(true)),
            ("pkg/extra.ts", "export const extra = 1;\n", Some(false)),
        ];
        let edges = |index: &WorkspaceIndex| {
            let uses = index.static_uses();
            let uses = uses.filter(|row| row.source.unit().key().as_str().starts_with("pkg/"));
            use_rows(uses)
        };
        let root = tempfile::tempdir().expect("root");
        let mut index = Arc::new(indexed(root.path(), &FILES));
        for (name, text, keeps) in EDITS {
            fs::write(root.path().join(name), text).expect("edit");
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &index,
            )
            .expect("capture")
            .into_changes();
            let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
                .capture("info")
                .install()
                .expect("recorder");
            let edited = index
                .edited_cancellable(&changes, &|| false)
                .expect("the edit");
            drop(recorder);
            let records = drain.queued_records();
            let decided = records
                .iter()
                .filter(|record| record.operation() == "analysis.ecmascript_placements")
                .map(|record| record.fields().contains("\"kept\":\"true\""))
                .collect::<BTreeSet<_>>();
            if let Some(keeps) = keeps {
                assert_eq!(decided, BTreeSet::from([keeps]), "{name}");
            }
            let cold = indexed(root.path(), &[]);
            assert!(!edges(&cold).is_empty(), "{name}");
            assert_eq!(edges(&edited), edges(&cold), "{name}");
            assert_eq!(recorded(&edited), recorded(&cold), "{name}");
            index = Arc::new(edited);
        }
    }

    #[test]
    fn an_edited_file_leaves_the_rest_of_its_package_as_complete_as_it_was() {
        let files = [
            ("beta/Cargo.toml", MANIFEST_B),
            ("beta/src/lib.rs", LIB_B),
            ("beta/src/broken.rs", BROKEN),
        ];
        let library = "pub mod broken;\npub fn other() -> u8 {\n    1\n}\n";
        for (edit, expected) in [
            (("beta/src/lib.rs", library), false),
            (("beta/src/broken.rs", "pub fn stray() {}\n"), true),
        ] {
            let (edited, whole, _roots) = edited_beside_whole(&files, edit);
            assert!(edited.base().is_some());
            let other = symbol_of(&edited, "beta/src/lib.rs", "other").expect("beta's symbol");
            for index in [&edited, &whole] {
                assert_eq!(
                    index.exact_coverage_complete(&other).expect("coverage"),
                    expected,
                    "{}",
                    edit.0
                );
            }
        }
    }

    /// Whichever file leaves a package or a language incomplete, an edit that repairs,
    /// deletes, moves or adds one names the files a whole build does.
    #[test]
    fn the_incomplete_files_of_an_edit_are_those_of_a_whole_build() {
        type Edit<'a> = &'a [(&'a str, Option<&'a str>)];
        type Tree<'a> = (&'a [(&'a str, &'a str)], &'a str, &'a str, &'a str);
        const PYTHON: &str = "def stray():\n    pass\n\n\ndef broken(:\n    pass\n";
        const SCRIPT: &str = "export function stray() {}\nexport const broken = { value: (globalThis as any)?.value ?? }\n";
        let trees: [Tree<'_>; 3] = [
            (
                &[
                    ("beta/Cargo.toml", MANIFEST_B),
                    ("beta/src/lib.rs", LIB_B),
                    ("beta/src/broken.rs", BROKEN),
                ],
                "beta/src/broken.rs",
                "beta/src/second.rs",
                "pub fn stray() {}\n",
            ),
            (
                &[
                    (
                        "pyproject.toml",
                        "[project]\nname = \"held\"\nversion = \"1\"\n",
                    ),
                    ("held/__init__.py", ""),
                    ("held/sound.py", "def sound():\n    pass\n"),
                    ("held/broken.py", PYTHON),
                ],
                "held/broken.py",
                "held/second.py",
                "def stray():\n    pass\n",
            ),
            (
                &[
                    (
                        "package.json",
                        "{\"name\": \"held\", \"version\": \"1.0.0\"}\n",
                    ),
                    ("src/sound.ts", "export function sound() {}\n"),
                    ("src/broken.ts", SCRIPT),
                ],
                "src/broken.ts",
                "src/second.ts",
                "export function stray() {}\n",
            ),
        ];
        for (files, broken, second, repaired) in trees {
            let text = files
                .iter()
                .find(|(path, _)| *path == broken)
                .map(|(_, text)| *text)
                .expect("the broken file");
            let edits: [Edit<'_>; 4] = [
                &[(broken, Some(repaired))],
                &[(broken, None)],
                &[(broken, None), (second, Some(text))],
                &[(second, Some(text))],
            ];
            for edit in edits {
                let root = tempfile::tempdir().expect("root");
                let base = Arc::new(indexed(root.path(), files));
                let held = &base.declarations().expect("directory").incomplete;
                assert!(!held.is_empty(), "{broken} leaves its language incomplete");
                for (path, text) in edit {
                    let file = root.path().join(path);
                    match text {
                        Some(text) => fs::write(file, text).expect("edit"),
                        None => fs::remove_file(file).expect("removal"),
                    }
                }
                let changes = crate::capture_changes(
                    root.path(),
                    WorkspaceIndexLimits::default(),
                    &SourceVisibility::default(),
                    &base,
                )
                .expect("capture")
                .into_changes();
                let edited = base
                    .edited_cancellable(&changes, &|| false)
                    .expect("the edit");
                assert!(edited.base().is_some(), "{edit:?}");
                let whole = indexed(root.path(), &[]);
                assert_eq!(
                    edited.declarations().expect("directory").incomplete,
                    whole.declarations().expect("directory").incomplete,
                    "{edit:?}"
                );
            }
        }
    }

    /// The only file that leaves a package incomplete moves to a package of its own.
    #[test]
    fn a_package_is_complete_once_its_incomplete_file_has_left() {
        let library = format!("{}pub mod absent;\n", RUST_MAIN[1].1);
        let mut files = RUST_MAIN.to_vec();
        files[1].1 = &library;
        files.push(("tools/extra.rs", "pub fn helper() {}\n"));
        let before = tempfile::tempdir().expect("root");
        let base = indexed(before.path(), &files);
        let manifest = "[package]\nname = \"tools\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let (edited, whole, _roots) = edited_beside_whole(&files, ("tools/Cargo.toml", manifest));

        let callee = symbol_of(&base, "src/a.rs", "callee").expect("a declaration");
        let complete =
            |index: &WorkspaceIndex| index.exact_coverage_complete(&callee).expect("coverage");
        assert!(!complete(&base));
        assert!(complete(&whole));
        assert!(complete(&edited));
    }

    /// A file the base could not read leaves the inventory of an edit or of a worktree
    /// short only while that tree holds it so.
    #[test]
    fn each_tree_answers_for_the_files_it_leaves_out_itself() {
        const HELD: [(&str, &str); 2] = [("src/kept.rs", KEPT), ("src/deleted.rs", DELETED)];
        const BROKEN_FILE: &str = "src/broken.rs";
        let trees = [
            ((BROKEN_FILE, CHANGED_BASE), false),
            (("src/added.rs", ADDED), true),
        ];
        for ((name, text), short) in trees {
            let roots = [(); 2].map(|()| tempfile::tempdir().expect("root"));
            for root in &roots {
                fs::create_dir_all(root.path().join("src")).expect("source directory");
                fs::write(root.path().join(BROKEN_FILE), [0xff, 0xfe, 0xff])
                    .expect("left-out source");
            }
            let base = Arc::new(indexed(roots[0].path(), &HELD));
            assert!(base.inventory_partial());

            fs::write(roots[0].path().join(name), text).expect("edit");
            let changes = crate::capture_changes(
                roots[0].path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &base,
            )
            .expect("capture")
            .into_changes();
            let edited = base
                .edited_cancellable(&changes, &|| false)
                .expect("the edit");

            let whole = indexed(roots[1].path(), &[HELD[0], HELD[1], (name, text)]);
            let worktree = whole
                .relaid_over(&WorkspaceBase::new(Some(7), Arc::clone(&base)), &|| false)
                .expect("the worktree")
                .expect("a base of the same inputs");

            assert_eq!(whole.inventory_partial(), short, "{name}");
            for index in [&edited, &worktree] {
                assert!(index.base().is_some(), "{name}");
                assert_eq!(index.inventory_partial(), short, "{name}");
            }
            assert!(base.inventory_partial(), "{name}");
        }
    }

    /// Lays a delta of `changed` files over a base of `main` files with `removed` paths
    /// gone, next to a whole build of `tree`, the worktree's every file.
    fn layers(
        main: &[(&str, &str)],
        changed: &[(&str, &str)],
        removed: &[&str],
        tree: &[(&str, &str)],
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 3]) {
        let roots = [(); 3].map(|()| tempfile::tempdir().expect("root"));
        let base = indexed(roots[0].path(), main);
        let delta = indexed(roots[1].path(), changed);
        let whole = indexed(roots[2].path(), tree);
        let removed = removed.iter().map(|name| path(name)).collect();
        let index = delta.over(WorkspaceBase::new(Some(7), Arc::new(base)), removed);
        (index, whole, roots)
    }

    /// Files no edit touches, so that a worktree of a few edits stays an overlay.
    const FILLERS: [(&str, &str); 8] = [
        ("other/fill_a.py", "def fill_a():\n    return 1\n"),
        ("other/fill_b.py", "def fill_b():\n    return 1\n"),
        ("other/fill_c.py", "def fill_c():\n    return 1\n"),
        ("other/fill_d.py", "def fill_d():\n    return 1\n"),
        ("other/fill_e.py", "def fill_e():\n    return 1\n"),
        ("other/fill_f.py", "def fill_f():\n    return 1\n"),
        ("other/fill_g.py", "def fill_g():\n    return 1\n"),
        ("other/fill_h.py", "def fill_h():\n    return 1\n"),
    ];

    /// The worktree `tree` built over the index of `main` as a server builds it, next to a
    /// whole build of it. Unlike the delta of [`layers`], which knows its own files alone,
    /// this one places the modules of the whole tree.
    fn worktree_layers(
        main: &[(&'static str, &'static str)],
        tree: &[(&'static str, &'static str)],
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 2]) {
        let roots = [(); 2].map(|()| tempfile::tempdir().expect("root"));
        let filled = |files: &[(&'static str, &'static str)]| [files, &FILLERS[..]].concat();
        let base = indexed(roots[0].path(), &filled(main));
        let whole = indexed(roots[1].path(), &filled(tree));
        let mut preparation = crate::WorkspaceIndexPreparation::new(
            roots[1].path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )
        .expect("preparation");
        assert!(preparation.overlay_on(WorkspaceBase::new(Some(7), Arc::new(base))));
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("discovery");
        let index = preparation
            .advance_to(total, &|| false)
            .expect("overlay build");
        assert!(index.base().is_some(), "the build lies over main");
        (index, whole, roots)
    }

    /// The page of candidates a caller is answered for `identity`, in its order.
    fn candidate_page(
        index: &WorkspaceIndex,
        identity: &SymbolAddress,
    ) -> rift_protocol::symbol_read::SymbolCandidatesResult {
        let request = serde_json::from_value(serde_json::json!({
            "fqdn": identity,
            "include": ["signatures", "documentation"],
        }))
        .expect("candidate request");
        let catalog = index.symbol_candidates(&request).expect("catalog");
        catalog.read(&request).expect("candidate page")
    }

    /// The sources of the candidates `index` reads for `identity`, in the order it answers.
    fn sources(index: &WorkspaceIndex, identity: &SymbolAddress) -> Vec<String> {
        let request = serde_json::from_value(serde_json::json!({ "fqdn": identity }))
            .expect("candidate request");
        let catalog = index.symbol_candidates(&request).expect("catalog");
        catalog
            .contributions()
            .map(|row| format!("{:?}", row.source().uri))
            .collect()
    }

    /// The candidate rows and completeness `index` reads for `identity`, in row order of
    /// candidate, source and facts.
    fn candidates(index: &WorkspaceIndex, identity: &SymbolAddress) -> (Vec<String>, bool) {
        let request = serde_json::from_value(serde_json::json!({ "fqdn": identity }))
            .expect("candidate request");
        let catalog = index.symbol_candidates(&request).expect("catalog");
        let mut rows = catalog
            .contributions()
            .map(|row| {
                format!(
                    "{:?} {:?} {:?} {:?}",
                    row.identity(),
                    row.member(),
                    row.symbol(),
                    row.source()
                )
            })
            .collect::<Vec<_>>();
        rows.sort();
        (rows, catalog.is_complete())
    }

    /// The object `index` answers for `identity`: its facts, nothing, or a refusal.
    fn object(index: &WorkspaceIndex, identity: &SymbolAddress) -> Result<Option<String>, String> {
        let read = |object: Result<Option<ReadableSymbol>, RiftError>| {
            object
                .map(|object| object.map(|object| format!("{:?}", object.facts())))
                .map_err(|error| error.to_string())
        };
        let held = read(index.object_by_identity(identity));
        let view = index.symbol_view().expect("view");
        assert_eq!(read(view.object_by_identity(identity)), held);
        held
    }

    #[test]
    fn a_repaired_package_reads_candidates_as_a_whole_build() {
        const REPAIRED: &str = "pub fn stray() {}\n";
        let alpha = [
            ("alpha/Cargo.toml", MANIFEST_A),
            ("alpha/src/lib.rs", "pub mod kept;\n"),
            ("alpha/src/kept.rs", SHARED),
        ];
        let beta = [("beta/Cargo.toml", MANIFEST_B), ("beta/src/lib.rs", LIB_B)];
        let broken = ("beta/src/broken.rs", BROKEN);
        let repaired = ("beta/src/broken.rs", REPAIRED);
        let main = [alpha[0], alpha[1], alpha[2], beta[0], beta[1], broken];
        let tree = [alpha[0], alpha[1], alpha[2], beta[0], beta[1], repaired];
        let (index, whole, _roots) = layers(&main, &[beta[0], beta[1], repaired], &[], &tree);
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        for (file, name) in [
            ("alpha/src/kept.rs", "shared"),
            ("beta/src/lib.rs", "other"),
            ("beta/src/broken.rs", "stray"),
        ] {
            let identity = symbol_of(&whole, file, name).expect("the whole build's symbol");
            assert_eq!(symbol_of(&index, file, name).as_ref(), Some(&identity));
            let read = candidates(&index, &identity);
            assert!(read.1, "{file} reads complete once the package is repaired");
            assert_eq!(read, candidates(&whole, &identity), "{file}");
        }
        let shared = symbol_of(&base, "alpha/src/kept.rs", "shared").expect("the base's symbol");
        assert!(
            !candidates(&base, &shared).1,
            "the base's package is broken"
        );
    }

    #[test]
    fn a_symbol_spanning_both_layers_reads_candidates_as_a_whole_build() {
        const LIB: &str = "pub mod changed;\npub mod kept;\n";
        const TYPE_BASE: &str = "pub struct Thing;\npub fn removed() {}\n";
        const TYPE_OVERLAY: &str = "pub struct Thing;\npub fn added() {}\n";
        const IMPLEMENTATION: &str =
            "use crate::changed::Thing;\nimpl Thing {\n    pub fn go(&self) {}\n}\n";
        let fixed = [
            ("alpha/Cargo.toml", MANIFEST_A),
            ("alpha/src/lib.rs", LIB),
            ("alpha/src/kept.rs", IMPLEMENTATION),
        ];
        let before = ("alpha/src/changed.rs", TYPE_BASE);
        let after = ("alpha/src/changed.rs", TYPE_OVERLAY);
        let (index, whole, _roots) = layers(
            &[fixed[0], fixed[1], fixed[2], before],
            &[fixed[0], fixed[1], after],
            &[],
            &[fixed[0], fixed[1], fixed[2], after],
        );
        let thing = symbol_of(&whole, "alpha/src/changed.rs", "Thing").expect("the type");

        assert_eq!(
            symbol_of(&index, "alpha/src/changed.rs", "Thing").as_ref(),
            Some(&thing)
        );
        let read = candidates(&index, &thing);
        assert_eq!(read.0.len(), 2, "the type and its implementation: {read:?}");
        assert_eq!(read, candidates(&whole, &thing));
        assert!(matches!(object(&index, &thing), Ok(Some(_))));
        assert_eq!(declared_in(&index, &thing), declared_in(&whole, &thing));
    }

    /// The base keeps the rows of a file the worktree deleted. A symbol that file alone
    /// declared has no candidate left, and a type it implemented loses that one.
    #[test]
    fn symbols_of_a_deleted_file_read_candidates_as_a_whole_build() {
        const TYPE: &str = "pub struct Thing;\n";
        const DELETED: &str = "use crate::kept::Thing;\n\
            impl Thing {\n    pub fn go(&self) {}\n}\npub fn lost() {}\n";
        let main = [
            ("alpha/Cargo.toml", MANIFEST_A),
            ("alpha/src/lib.rs", "pub mod gone;\npub mod kept;\n"),
            ("alpha/src/gone.rs", DELETED),
            ("alpha/src/kept.rs", TYPE),
        ];
        let tree = [main[0], ("alpha/src/lib.rs", "pub mod kept;\n"), main[3]];
        let (index, whole, _roots) = worktree_layers(&main, &tree);
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        for (file, name, before, after) in [
            ("alpha/src/kept.rs", "Thing", 2, 1),
            ("alpha/src/gone.rs", "lost", 1, 0),
        ] {
            let identity = symbol_of(&base, file, name).expect("the base's symbol");
            assert_eq!(candidates(&base, &identity).0.len(), before, "{name}");
            let read = candidates(&index, &identity);
            assert_eq!(read.0.len(), after, "{name}: {read:?}");
            assert_eq!(read, candidates(&whole, &identity), "{name}");
            assert_eq!(
                object(&index, &identity),
                object(&whole, &identity),
                "{name}"
            );
        }
    }

    #[test]
    fn a_symbol_declared_in_both_layers_reads_as_the_one_of_a_whole_build() {
        const TYPE: &str = "/// The type.\npub struct Thing {\n    pub size: u8,\n}\n";
        const EDITED: &str = "/// The edited type.\npub struct Thing;\n";
        const IMPLEMENTATION: &str =
            "use crate::kept::Thing;\n/// Runs.\nimpl Thing {\n    pub fn go(&self) {}\n}\n";
        const SECOND: &str =
            "use crate::kept::Thing;\n/// Stops.\nimpl Thing {\n    pub fn stop(&self) {}\n}\n";
        const EMPTY: &str = "pub fn empty() {}\n";
        const LIB: &str = "pub mod added;\npub mod kept;\npub mod other;\n";
        let crate_files = [("alpha/Cargo.toml", MANIFEST_A), ("alpha/src/lib.rs", LIB)];
        let held_files = [
            "alpha/src/added.rs",
            "alpha/src/kept.rs",
            "alpha/src/other.rs",
        ];
        for (edit, main, tree) in [
            (
                "an implementation of a type of main",
                [EMPTY, TYPE, EMPTY],
                [IMPLEMENTATION, TYPE, EMPTY],
            ),
            (
                "a second implementation of a type of main",
                [EMPTY, TYPE, SECOND],
                [IMPLEMENTATION, TYPE, SECOND],
            ),
            (
                "a changed type with an implementation of main",
                [IMPLEMENTATION, TYPE, EMPTY],
                [IMPLEMENTATION, EDITED, EMPTY],
            ),
            (
                "a type of main that loses an implementation",
                [IMPLEMENTATION, TYPE, SECOND],
                [EMPTY, TYPE, SECOND],
            ),
        ] {
            let files = |texts: [&'static str; 3]| {
                let held = held_files.into_iter().zip(texts);
                crate_files.into_iter().chain(held).collect::<Vec<_>>()
            };
            let (index, whole, _roots) = worktree_layers(&files(main), &files(tree));
            let thing = symbol_of(&whole, "alpha/src/kept.rs", "Thing").expect("the type");

            let read = object(&index, &thing);
            assert_eq!(index.symbol_count(), whole.symbol_count(), "{edit}");
            assert!(matches!(read, Ok(Some(_))), "{edit}: {read:?}");
            assert_eq!(read, object(&whole, &thing), "{edit}");
            assert_eq!(
                declared_in(&index, &thing),
                declared_in(&whole, &thing),
                "{edit}"
            );
            assert_eq!(
                candidates(&index, &thing),
                candidates(&whole, &thing),
                "{edit}"
            );
            assert_eq!(sources(&index, &thing), sources(&whole, &thing), "{edit}");
            // The lookup also finds the members of the type, by their qualified names.
            let named = index.symbols("Thing").expect("declarations");
            let named = named
                .into_iter()
                .filter(|matched| matched.symbol.qualified_name == "Thing")
                .collect::<Vec<_>>();
            assert!(!named.is_empty(), "{edit}");
            for matched in named {
                let assembled = index.assembled_symbol(matched).expect("readable");
                assert_eq!(
                    Ok(Some(format!("{:?}", assembled.facts()))),
                    read,
                    "{edit}: {} reads the object of the symbol",
                    matched.file.path().as_str()
                );
            }
        }
    }

    #[test]
    fn declarations_of_both_layers_make_the_candidates_of_a_whole_build() {
        const LIB: &str = "#[cfg(unix)]\n#[path = \"one.rs\"]\npub mod system;\n#[cfg(not(unix))]\n#[path = \"two.rs\"]\npub mod system;\n";
        const OPEN: &str = "/// Opens.\npub fn open() {}\n";
        const OTHER: &str = "pub fn other() {}\n";
        const PACKAGE: (&str, &str) = (
            "package.json",
            "{\"name\":\"beacon\",\"version\":\"1.0.0\",\"main\":\"index.js\",\"types\":\"index.d.ts\"}",
        );
        const SCRIPT: &str = "/** Implementation. */\nexport function open(path) {}\n";
        const TYPES: &str = "export declare function open(path: string): void;\n";
        const OVERLOADS: &str = "export declare function open(path: string): void;\nexport declare function open(path: number): void;\n";
        let system = |one, two| {
            vec![
                ("alpha/Cargo.toml", MANIFEST_A),
                ("alpha/src/lib.rs", LIB),
                ("alpha/src/one.rs", one),
                ("alpha/src/two.rs", two),
            ]
        };
        let script = |source, types| vec![PACKAGE, ("index.js", source), ("index.d.ts", types)];
        for (edit, main, tree, declared, count) in [
            (
                "the later file of two under conditions",
                system(OPEN, OTHER),
                system(OPEN, OPEN),
                "alpha/src/one.rs",
                2,
            ),
            (
                "the earlier file of two under conditions",
                system(OTHER, OPEN),
                system(OPEN, OPEN),
                "alpha/src/two.rs",
                2,
            ),
            (
                "the declarations of a script",
                script(SCRIPT, TYPES),
                script(SCRIPT, OVERLOADS),
                "index.js",
                3,
            ),
            (
                "the script below its declarations",
                script("export function open() {}\n", OVERLOADS),
                script(SCRIPT, OVERLOADS),
                "index.js",
                3,
            ),
        ] {
            let (index, whole, _roots) = worktree_layers(&main, &tree);
            let open = symbol_of(&whole, declared, "open").expect("the function");
            let page = candidate_page(&index, &open);

            assert_eq!(page, candidate_page(&whole, &open), "{edit}");
            assert_eq!(page.candidates.len(), 1, "{edit}: one symbol");
            assert_eq!(page.candidates[0].sources.len(), count, "{edit}");
            assert_eq!(
                candidates(&index, &open),
                candidates(&whole, &open),
                "{edit}"
            );
        }
    }

    #[test]
    fn a_kind_added_in_the_overlay_parts_the_declarations_of_a_type() {
        const PACKAGE: (&str, &str) = (
            "package.json",
            "{\"name\":\"beacon\",\"version\":\"1.0.0\",\"main\":\"index.js\",\"types\":\"index.d.ts\"}",
        );
        let files = |source, types| [PACKAGE, ("index.js", source), ("index.d.ts", types)];
        let types = "export declare class Shape {}\nexport declare namespace Shape {}\n";
        let main = files("export class Other {}\n", types);
        for script in ["export class Shape {}\n", "export function Shape() {}\n"] {
            let (index, whole, _roots) = worktree_layers(&main, &files(script, types));
            let shape = symbol_of(&whole, "index.js", "Shape").expect("the declaration");
            assert_eq!(
                candidate_page(&index, &shape),
                candidate_page(&whole, &shape),
                "{script}"
            );
        }
    }

    #[test]
    fn an_overlay_view_retains_only_its_own_files() {
        let (index, _whole, _roots) = symbol_layers();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let view = index.symbol_view().expect("view");
        let below = base.symbol_view().expect("base view");

        let own = view.own_files();
        assert!(!own.is_empty());
        assert!(own.len() < below.own_files().len());
    }

    #[test]
    fn owned_bytes_counts_only_overlay_files() {
        let (index, _roots) = overlay();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        assert_eq!(
            index.owned_bytes(),
            ADDED.len() + CHANGED_OVERLAY.len() + RENAMED.len()
        );
        assert_eq!(
            base.owned_bytes(),
            CHANGED_BASE.len() + DELETED.len() + KEPT.len() + RENAMED.len()
        );
        assert_eq!(index.base().expect("base").generation(), Some(7));
    }

    #[test]
    fn an_overlay_counts_the_symbols_of_the_tree_it_answers() {
        let (index, _roots) = overlay();
        let whole_root = tempfile::tempdir().expect("whole checkout");
        let whole = indexed(
            whole_root.path(),
            &[
                ("src/added.rs", ADDED),
                ("src/changed.rs", CHANGED_OVERLAY),
                ("src/kept.rs", KEPT),
                ("src/new/renamed.rs", RENAMED),
            ],
        );

        assert!(index.symbol_count() > index.own_graph().record_count());
        assert_eq!(index.symbol_count(), whole.symbol_count());
    }

    #[test]
    fn an_overlay_names_the_generation_of_its_base_as_its_parent() {
        let (index, _roots) = overlay();
        let base = Arc::clone(index.base().expect("an overlay has a base").index());
        let unpinned_root = tempfile::tempdir().expect("worktree");
        let unpinned = indexed(unpinned_root.path(), &[("src/added.rs", ADDED)])
            .over(WorkspaceBase::new(None, Arc::clone(&base)), BTreeSet::new());

        assert_eq!(index.base_generation("policy").expect("pinned"), Some(7));
        assert_eq!(
            unpinned.base_generation("policy").expect("unpinned"),
            None,
            "a base whose publication no store holds names no parent"
        );
        assert_eq!(base.base_generation("policy").expect("whole"), None);
    }

    /// The documentation blocks of `index`, by the private identity each ranks under and
    /// the hit the layer answers for it.
    fn documentation_hits(index: &WorkspaceIndex) -> Vec<(String, String)> {
        let layer = index.documentation_layer().expect("documentation layer");
        let projection = rift_index_projection(layer);
        let mut rows = index
            .visible_documentation_blocks()
            .map(|block| {
                let identity =
                    rift_ranking::DocumentIdentity::for_documentation_block(&block.identity.0)
                        .expect("block identity");
                let hit = projection.hit(&identity);
                (block.identity.0.clone(), format!("{hit:?}"))
            })
            .collect::<Vec<_>>();
        rows.sort();
        rows
    }

    fn rift_index_projection<'layer>(
        layer: &'layer DocumentationLayer<'static>,
    ) -> DocumentationProjection<'layer> {
        DocumentationProjection::default().with_layer(layer)
    }

    #[test]
    fn documentation_over_an_overlay_equals_a_whole_build() {
        const MAIN: [(&str, &str); 5] = [
            ("README.md", "# Guide\n\nRun the tool.\n"),
            ("docs/old.md", "# Old\n\nGone soon.\n"),
            ("docs/keep.md", "# Keep\n\nStays here.\n"),
            (
                "src/lib.rs",
                "/// Adds one.\npub fn add(x: u8) -> u8 {\n    x + 1\n}\n",
            ),
            ("src/changed.rs", "/// Before text.\npub fn changed() {}\n"),
        ];
        const CHANGED: [(&str, &str); 3] = [
            ("README.md", "# Guide\n\nRun the tool twice.\n"),
            ("docs/new.md", "# New\n\nFresh page.\n"),
            ("src/changed.rs", "/// After text.\npub fn changed() {}\n"),
        ];
        let tree = [MAIN[2], MAIN[3], CHANGED[0], CHANGED[1], CHANGED[2]];
        let (index, whole, _roots) = layers(&MAIN, &CHANGED, &["docs/old.md"], &tree);
        let base = Arc::clone(index.base().expect("an overlay has a base").index());

        assert!(
            index.documentation().index().blocks.len() < whole.documentation().index().blocks.len(),
            "the overlay's own collection holds its own files' blocks alone"
        );
        let layer = index.documentation_layer().expect("overlay layer");
        let expected = whole.documentation_layer().expect("whole layer");
        assert_eq!(layer.block_count(), expected.block_count());
        assert_eq!(layer.mapping_count(), expected.mapping_count());
        assert_eq!(documentation_hits(&index), documentation_hits(&whole));
        assert_eq!(
            index.documentation_warnings().collect::<Vec<_>>(),
            whole.documentation_warnings().collect::<Vec<_>>()
        );

        let projection = rift_index_projection(layer);
        for source in &base.documentation().index().sources {
            assert_eq!(
                projection.source(&source.identity).is_some(),
                whole.documentation().source(&source.identity).is_some(),
                "{:?}",
                source.identity
            );
        }
        let removed = base
            .documentation()
            .index()
            .sources
            .iter()
            .find(|source| {
                matches!(&source.identity.source,
                DocumentationSourceIdentity::Project { path } if path.0 == "docs/old.md")
            })
            .expect("the base holds the removed page");
        assert!(projection.source(&removed.identity).is_none());
    }

    /// The block that documents each symbol of `index`, by the symbol.
    fn documenting_sources(index: &WorkspaceIndex) -> BTreeMap<String, String> {
        let layer = index.documentation_layer().expect("documentation layer");
        let projection = rift_index_projection(layer);
        index
            .visible_documentation_blocks()
            .filter_map(|block| block.symbol.as_ref())
            .map(|symbol| {
                let identity =
                    rift_ranking::DocumentIdentity::new(symbol.as_str()).expect("symbol identity");
                let source = projection.document_source(&identity);
                (symbol.as_str().to_owned(), format!("{source:?}"))
            })
            .collect()
    }

    /// One symbol is documented in three files. After an edit or the removal of one of them,
    /// the file that documents the symbol is the one a cold build of the tree names, although
    /// the base ranked its blocks in another tree.
    #[test]
    fn a_symbol_documented_in_two_layers_is_ranked_as_in_a_cold_build() {
        const TYPE: &str = "/// The type.\npub struct Task;\n";
        const FIRST: &str =
            "use crate::task::Task;\n/// The first block.\nimpl Task { pub fn first() {} }\n";
        const LAST: &str =
            "use crate::task::Task;\n/// The last block.\nimpl Task { pub fn last() {} }\n";
        let main = [
            ("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"),
            (
                "src/lib.rs",
                "pub mod first; pub mod last; pub mod task; pub mod a; pub mod b; pub mod c;\n",
            ),
            ("src/first.rs", FIRST),
            ("src/last.rs", LAST),
            ("src/task.rs", TYPE),
            ("src/a.rs", "pub fn a() {}\n"),
            ("src/b.rs", "pub fn b() {}\n"),
            ("src/c.rs", "pub fn c() {}\n"),
        ];
        let cases = [
            ("src/first.rs", Some("//! Moved down.\n\n"), FIRST),
            ("src/last.rs", Some("//! Moved down.\n\n"), LAST),
            ("src/task.rs", Some("//! Moved down.\n\n"), TYPE),
            ("src/task.rs", Some(""), "pub struct Task;\n"),
            ("src/first.rs", None, ""),
        ];
        for (edited, above, text) in cases {
            let root = tempfile::tempdir().expect("root");
            let whole = Arc::new(indexed(root.path(), &main));
            let file = root.path().join(edited);
            match above {
                Some(above) => fs::write(file, format!("{above}{text}")).expect("edit"),
                None => fs::remove_file(file).expect("removal"),
            }
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &whole,
            )
            .expect("capture")
            .into_changes();
            let index = whole
                .edited_cancellable(&changes, &|| false)
                .expect("the edit must land");
            assert!(index.base().is_some(), "{edited} lies over the whole index");

            let expected = documenting_sources(&indexed(root.path(), &[]));
            assert!(!expected.is_empty(), "{edited}");
            assert_eq!(documenting_sources(&index), expected, "{edited}");
        }
    }

    #[test]
    fn documentation_prepared_before_the_base_attaches_reads_the_base() {
        const MAIN: [(&str, &str); 2] = [
            ("docs/keep.md", "# Keep\n\nStays here.\n"),
            ("src/lib.rs", "/// Adds one.\npub fn add() {}\n"),
        ];
        const CHANGED: [(&str, &str); 1] = [("docs/new.md", "# New\n\nFresh page.\n")];
        let tree = [MAIN[0], MAIN[1], CHANGED[0]];
        let roots = [(); 3].map(|()| tempfile::tempdir().expect("root"));
        let base = Arc::new(indexed(roots[0].path(), &MAIN));
        let delta = indexed(roots[1].path(), &CHANGED);
        let whole = indexed(roots[2].path(), &tree);
        delta.prepare_reads();
        let alone = delta
            .documentation_layer()
            .expect("own layer")
            .block_count();
        let index = delta.over(WorkspaceBase::new(Some(7), base), BTreeSet::new());
        let layer = index.documentation_layer().expect("layer over the base");

        assert!(alone < whole.documentation_layer().expect("whole").block_count());
        assert_eq!(
            layer.block_count(),
            whole.documentation_layer().expect("whole").block_count()
        );
        assert_eq!(documentation_hits(&index), documentation_hits(&whole));
    }

    #[test]
    fn a_notebook_the_overlay_shares_with_its_base_reads_as_a_whole_build() {
        const NOTEBOOK: &str = r##"{"cells":[{"cell_type":"markdown","metadata":{},"source":["# Cells\n","Notebook words.\n"],"id":"first"}],"metadata":{},"nbformat":4,"nbformat_minor":5}"##;
        const MAIN: [(&str, &str); 2] = [("nb/analysis.ipynb", NOTEBOOK), ("README.md", "# One\n")];
        const CHANGED: [(&str, &str); 1] = [("README.md", "# Two\n")];
        let tree = [MAIN[0], CHANGED[0]];
        let (index, whole, _roots) = layers(&MAIN, &CHANGED, &[], &tree);
        let notebook = path("nb/analysis.ipynb");
        let words = |index: &WorkspaceIndex| {
            let mut rows = index
                .index_documents_for([&notebook])
                .iter()
                .map(|document| format!("{document:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };

        assert!(whole.notebooks.contains_key(&notebook));
        assert!(!index.notebooks.own().contains_key(&notebook));
        assert!(index.notebooks.contains_key(&notebook));
        assert_eq!(
            index.lexical_context(&notebook),
            whole.lexical_context(&notebook)
        );
        assert!(!words(&whole).is_empty());
        assert_eq!(words(&index), words(&whole));
        let cell = whole
            .documentation()
            .index()
            .sources
            .iter()
            .find(|source| source.identity.cell.is_some())
            .expect("the notebook's cell is a documentation source")
            .identity
            .clone();
        assert_eq!(
            index.documentation_content(&cell),
            whole.documentation_content(&cell)
        );
        assert!(index.documentation_content(&cell).is_some());
    }

    /// One tree of a language, and the edits a worktree makes to it: a file with its new
    /// source, or `None` for a deleted one.
    struct Edit {
        main: &'static [(&'static str, &'static str)],
        edits: &'static [(&'static str, Option<&'static str>)],
    }

    impl Edit {
        /// The overlay resolved over main, next to a whole build of the worktree's tree.
        fn built(&self) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 3]) {
            let changed = self
                .edits
                .iter()
                .filter_map(|(name, source)| source.map(|source| (*name, source)))
                .collect::<Vec<_>>();
            let removed = self
                .edits
                .iter()
                .filter(|(_, source)| source.is_none())
                .map(|(name, _)| *name)
                .collect::<Vec<_>>();
            let tree = self
                .main
                .iter()
                .filter(|(name, _)| !self.edits.iter().any(|(edited, _)| edited == name))
                .copied()
                .chain(changed.iter().copied())
                .collect::<Vec<_>>();
            let (index, whole, roots) = layers(self.main, &changed, &removed, &tree);
            (index.resolve_edges().expect("resolved edges"), whole, roots)
        }
    }

    /// The uses of one build as the complete rows a cold build states, in a form two
    /// builds of one tree agree on.
    fn use_rows<'a>(uses: impl Iterator<Item = rift_analysis::StaticUse<'a>>) -> Vec<String> {
        let mut rows = uses.map(|used| format!("{used:?}")).collect::<Vec<_>>();
        rows.sort();
        rows
    }

    /// Asserts that the edges `index` resolved over its base are those of `whole`, read
    /// as the layered rows of the overlay over the base, and that the invalidated set holds
    /// every changed path.
    fn assert_edges_equal_a_whole_build(
        index: &WorkspaceIndex,
        whole: &WorkspaceIndex,
        changed: &[&str],
    ) {
        let base = index.base().expect("an overlay has a base").index();
        let edges = index.resolved_edges().expect("resolved edges");
        let invalidated = index.invalidated().expect("an overlay invalidates");
        for name in changed {
            assert!(invalidated.contains(&path(name)), "{name} is invalidated");
        }
        let hidden = |unit: &rift_core::SourceUnitId| {
            let name = unit.key();
            index.shadows(&path(name.as_str())) || invalidated.contains(&path(name.as_str()))
        };
        let layers = edges
            .layered_static_uses(base.semantics.as_ref(), &hidden)
            .collect::<Vec<_>>();
        for (layer, used) in &layers {
            if *layer == rift_provider::RowLayer::Overlay {
                assert!(
                    invalidated.contains(&path(used.source.unit().key().as_str())),
                    "an overlay row states a file the overlay resolved again"
                );
            }
        }
        assert!(
            layers
                .iter()
                .any(|(layer, _)| *layer == rift_provider::RowLayer::Base),
            "a file the overlay did not invalidate reads from the base"
        );
        let layered = use_rows(layers.into_iter().map(|(_, used)| used));
        let expected = use_rows(whole.static_uses());
        assert!(!expected.is_empty(), "the fixture states uses");
        assert_eq!(layered, expected);
        assert_eq!(
            index.static_use_count(),
            index.static_uses().count(),
            "the overlay counts its uses from its base's held count"
        );
        assert_eq!(whole.static_use_count(), expected.len());
    }

    const RUST_MAIN: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub mod c;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\n",
        ),
        ("src/f1.rs", "pub fn f1() {}\n"),
        ("src/f2.rs", "pub fn f2() {}\n"),
        ("src/f3.rs", "pub fn f3() {}\n"),
        ("src/f4.rs", "pub fn f4() {}\n"),
        ("src/f5.rs", "pub fn f5() {}\n"),
        ("src/f6.rs", "pub fn f6() {}\n"),
        ("src/a.rs", "pub fn callee() -> u8 {\n    1\n}\n"),
        (
            "src/b.rs",
            "pub fn caller() -> u8 {\n    crate::a::callee()\n}\n",
        ),
        ("src/c.rs", "pub fn helper() -> u8 {\n    7\n}\n"),
    ];

    const TYPESCRIPT_MAIN: &[(&str, &str)] = &[
        ("f1.ts", "export function f1(): number {\n  return 1;\n}\n"),
        ("f2.ts", "export function f2(): number {\n  return 2;\n}\n"),
        ("f3.ts", "export function f3(): number {\n  return 3;\n}\n"),
        ("f4.ts", "export function f4(): number {\n  return 4;\n}\n"),
        ("f5.ts", "export function f5(): number {\n  return 5;\n}\n"),
        ("f6.ts", "export function f6(): number {\n  return 6;\n}\n"),
        (
            "a.ts",
            "export function callee(): number {\n  return 1;\n}\n",
        ),
        (
            "b.ts",
            "import { callee } from './a';\nexport function caller(): number {\n  return callee();\n}\n",
        ),
        (
            "c.ts",
            "export function helper(): number {\n  return 7;\n}\n",
        ),
    ];

    fn check(edit: &Edit, changed: &[&str]) {
        let (index, whole, _roots) = edit.built();
        assert_edges_equal_a_whole_build(&index, &whole, changed);
    }

    #[test]
    fn a_rust_body_edit_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[(
                    "src/a.rs",
                    Some("pub fn callee() -> u8 {\n    let value = 2;\n    value\n}\n"),
                )],
            },
            &["src/a.rs"],
        );
    }

    #[test]
    fn a_rust_file_edited_alone_keeps_the_module_its_unchanged_crate_root_gives_it() {
        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(root.path(), RUST_MAIN));
        fs::write(
            root.path().join("src/a.rs"),
            "pub fn callee() -> u8 {\n    2\n}\npub fn added() {}\n",
        )
        .expect("edit");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &base,
        )
        .expect("capture")
        .into_changes();
        let edited = base
            .edited_cancellable(&changes, &|| false)
            .expect("the edit");
        assert_eq!(edited.own_file_count(), 1);
        let cold = indexed(root.path(), &[]);
        for name in ["callee", "added"] {
            let address = symbol_of(&edited, "src/a.rs", name);
            assert!(address.is_some(), "{name}");
            assert_eq!(address, symbol_of(&cold, "src/a.rs", name), "{name}");
        }
    }

    /// The address of every record `index` answers for, published names included.
    fn recorded(index: &WorkspaceIndex) -> BTreeSet<String> {
        index
            .graph_layers()
            .flat_map(|layer| {
                layer
                    .records()
                    .filter_map(move |position| layer.graph().record_state(position)?.1)
            })
            .map(|identity| identity.as_str().to_owned())
            .collect()
    }

    #[test]
    fn a_file_that_publishes_an_edited_ones_names_is_held_until_they_are_the_bases() {
        let root = tempfile::tempdir().expect("root");
        let library = format!("{}pub use a::*;\n", RUST_MAIN[1].1);
        let mut files = RUST_MAIN.to_vec();
        files[1].1 = &library;
        let base = Arc::new(indexed(root.path(), &files));
        let edited = |index: &Arc<WorkspaceIndex>, text: &str| {
            fs::write(root.path().join("src/a.rs"), text).expect("edit");
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                index,
            )
            .expect("capture")
            .into_changes();
            Arc::new(
                index
                    .edited_cancellable(&changes, &|| false)
                    .expect("the edit"),
            )
        };
        let (library, unread) = (path("src/lib.rs"), path("src/c.rs"));

        let added = edited(
            &base,
            "pub fn added() {}\npub fn callee() -> u8 {\n    1\n}\n",
        );
        assert_eq!(recorded(&added), recorded(&indexed(root.path(), &[])));
        assert_ne!(recorded(&added), recorded(&base));
        let invalidated = added.invalidated().expect("an overlay");
        assert!(added.shadows(&library) && invalidated.contains(&library));
        assert!(!invalidated.contains(&unread), "{invalidated:?}");

        let again = edited(
            &added,
            "pub fn added() {}\npub fn callee() -> u8 {\n    1 + 1\n}\n",
        );
        assert_eq!(recorded(&again), recorded(&added));
        assert!(again.shadows(&library));

        let back = edited(&again, "pub fn callee() -> u8 {\n    1\n}\n");
        assert_eq!(recorded(&back), recorded(&base));
        assert!(!back.shadows(&library), "the base's rows answer again");
    }

    /// The file that declares the name is main's and still declares it at its own address.
    #[test]
    fn a_name_the_worktree_no_longer_publishes_has_no_object() {
        let manifest = (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        );
        let area = ("src/area.rs", "pub fn scale() -> u32 {\n    1\n}\n");
        let published = ("src/lib.rs", "pub mod area;\npub use area::scale;\n");
        let edited = ("src/lib.rs", "pub mod area;\n");
        let (index, whole, _roots) = layers(
            &[manifest, area, published],
            &[manifest, edited],
            &[],
            &[manifest, area, edited],
        );
        let base = index.base().expect("an overlay has a base").index();
        let names = |index: &WorkspaceIndex| {
            let view = index.symbol_view().expect("view");
            view.objects()
                .map(|(identity, _)| identity.clone())
                .collect::<BTreeSet<_>>()
        };
        let gone = names(base)
            .difference(&names(&whole))
            .cloned()
            .collect::<Vec<_>>();
        let [gone] = gone.as_slice() else {
            panic!("the published name alone goes: {gone:?}");
        };
        assert!(!names(&index).contains(gone));
        assert!(index.object_by_identity(gone).expect("read").is_none());
        let declared = symbol_of(&whole, "src/area.rs", "scale").expect("the function");
        assert!(names(&index).contains(&declared));
    }

    /// A file that publishes the names of an edited one keeps its text and loses a name.
    #[test]
    fn a_name_a_file_no_longer_publishes_has_no_object() {
        let root = tempfile::tempdir().expect("root");
        let library = format!("{}pub use a::*;\n", RUST_MAIN[1].1);
        let mut files = RUST_MAIN.to_vec();
        files[1].1 = &library;
        let base = Arc::new(indexed(root.path(), &files));
        fs::write(root.path().join("src/a.rs"), "pub fn renamed() {}\n").expect("edit");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &base,
        )
        .expect("capture")
        .into_changes();
        let index = base
            .edited_cancellable(&changes, &|| false)
            .expect("the edit");
        let whole = indexed(root.path(), &[]);

        let names = |index: &WorkspaceIndex| {
            let view = index.symbol_view().expect("view");
            view.objects()
                .map(|(identity, _)| identity.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&index), names(&whole));
        let gone = names(&base)
            .into_iter()
            .filter(|identity| !names(&whole).contains(identity))
            .collect::<Vec<_>>();
        assert_eq!(
            gone.len(),
            2,
            "the function and its published name: {gone:?}"
        );
        for identity in gone {
            assert_eq!(object(&index, &identity), object(&whole, &identity));
        }
    }

    /// A file edited back to the text of the base is read from the base again, and one edited
    /// back since a fold differs from the fold.
    #[test]
    fn a_file_edited_back_leaves_the_overlay_and_differs_from_an_earlier_fold() {
        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(root.path(), RUST_MAIN));
        let own = path("src/a.rs");
        let text = fs::read_to_string(root.path().join(own.as_str())).expect("source");
        let edited = |index: &Arc<WorkspaceIndex>, text: &str| {
            fs::write(root.path().join(own.as_str()), text).expect("edit");
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                index,
            )
            .expect("capture")
            .into_changes();
            Arc::new(
                index
                    .edited_cancellable(&changes, &|| false)
                    .expect("the edit"),
            )
        };

        let added = edited(&base, &format!("{text}pub fn added() {{}}\n"));
        assert!(added.own_file_count() > 0);
        let folded = Arc::new(added.folded(&|| false).expect("the fold"));

        let back = edited(&added, &text);
        assert_eq!(back.own_file_count(), 0);
        assert_eq!(back.resolved_file_count(), 0);
        assert_eq!(back.files_beside(&base), Some(0));
        assert_eq!(recorded(&back), recorded(&base));

        let laid = back
            .relaid_over(&WorkspaceBase::new(None, folded), &|| false)
            .expect("the overlay")
            .expect("one set of inputs");
        assert!(laid.shadows(&own));
        assert_eq!(laid.tree_revision(), back.tree_revision());
        assert_eq!(recorded(&laid), recorded(&base));
    }

    /// A fold takes the place of its overlay, so a template a component stops owning after it
    /// has the ordinary syntax it had before.
    #[test]
    fn a_template_reads_as_ordinary_markup_once_its_component_goes_after_a_fold() {
        const COMPONENT: &str = "import { Component } from '@angular/core';\n@Component({ selector: 'app-loose', templateUrl: './loose.html' })\nexport class Loose {\n  note = 'loose';\n}\n";
        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(
            root.path(),
            &[
                ("package.json", "{}\n"),
                ("loose.html", "<p>{{ note }}</p>\n"),
                ("plain.ts", "export const plain = 1;\n"),
            ],
        ));
        let rebuilt = |index: &Arc<WorkspaceIndex>| {
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                index,
            )
            .expect("capture")
            .into_changes();
            Arc::new(
                index
                    .edited_cancellable(&changes, &|| false)
                    .expect("the edit"),
            )
        };
        let language = |index: &WorkspaceIndex| {
            let template = index.file(&path("loose.html")).expect("the template");
            template.syntax().language().identity_segment()
        };
        assert_eq!(language(&base), "html");

        let component = root.path().join("loose.ts");
        fs::write(&component, COMPONENT).expect("the component");
        let owned = rebuilt(&base);
        assert_eq!(language(&owned), "html:angular");
        let folded = Arc::new(owned.folded(&|| false).expect("the fold"));
        assert_eq!(language(&folded), "html:angular");

        fs::remove_file(&component).expect("delete");
        let back = rebuilt(&folded);
        assert_eq!(language(&back), "html");
        assert_eq!(back.symbol_count(), base.symbol_count());
    }

    /// Work on an overlay in the background ends in the resolution of its edges too, the
    /// longest phase of it.
    #[test]
    fn a_cancelled_resolution_ends_without_edges() {
        let main_root = tempfile::tempdir().expect("main root");
        let root = tempfile::tempdir().expect("worktree root");
        let base = WorkspaceBase::new(None, Arc::new(indexed(main_root.path(), RUST_MAIN)));
        let delta = indexed(
            root.path(),
            &[("src/a.rs", "pub fn renamed() -> u8 {\n    1\n}\n")],
        );
        let index = delta.over(base, BTreeSet::new());

        assert!(index.resolved_after(None, true, &|| true).is_err());
    }

    #[test]
    fn a_file_that_publishes_a_deleted_ones_names_is_held_until_it_returns() {
        let root = tempfile::tempdir().expect("root");
        let library = format!("{}pub use a::*;\n", RUST_MAIN[1].1);
        let mut files = RUST_MAIN.to_vec();
        files[1].1 = &library;
        let base = Arc::new(indexed(root.path(), &files));
        let rebuilt = |index: &Arc<WorkspaceIndex>| {
            let changes = crate::capture_changes(
                root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                index,
            )
            .expect("capture")
            .into_changes();
            Arc::new(
                index
                    .edited_cancellable(&changes, &|| false)
                    .expect("the edit"),
            )
        };
        let (library, deleted) = (path("src/lib.rs"), root.path().join("src/a.rs"));
        let text = fs::read_to_string(&deleted).expect("the module");

        // The deletion alone: no file of the tree is a changed one.
        fs::remove_file(&deleted).expect("delete");
        let without = rebuilt(&base);
        assert_eq!(recorded(&without), recorded(&indexed(root.path(), &[])));
        assert_ne!(recorded(&without), recorded(&base));
        assert!(without.shadows(&library));

        fs::write(&deleted, text).expect("return");
        let back = rebuilt(&without);
        assert_eq!(recorded(&back), recorded(&base));
        assert!(!back.shadows(&library), "the base's rows answer again");
    }

    #[test]
    fn a_rust_signature_change_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[(
                    "src/a.rs",
                    Some("pub fn callee(extra: u8) -> u8 {\n    extra\n}\n"),
                )],
            },
            &["src/a.rs"],
        );
    }

    #[test]
    fn a_rust_rename_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[("src/a.rs", Some("pub fn renamed() -> u8 {\n    1\n}\n"))],
            },
            &["src/a.rs"],
        );
    }

    #[test]
    fn a_rust_removed_function_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[("src/a.rs", Some("pub fn other() -> u8 {\n    1\n}\n"))],
            },
            &["src/a.rs"],
        );
    }

    #[test]
    fn a_rust_new_caller_in_a_changed_file_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[(
                    "src/b.rs",
                    Some(
                        "pub fn caller() -> u8 {\n    crate::a::callee()\n}\npub fn again() -> u8 {\n    crate::a::callee()\n}\n",
                    ),
                )],
            },
            &["src/b.rs"],
        );
    }

    #[test]
    fn a_rust_new_callee_in_an_unchanged_file_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[(
                    "src/b.rs",
                    Some(
                        "pub fn caller() -> u8 {\n    crate::a::callee() + crate::c::helper()\n}\n",
                    ),
                )],
            },
            &["src/b.rs"],
        );
    }

    #[test]
    fn a_rescan_after_a_rust_body_edit_adding_a_crate_path_states_a_whole_builds_uses() {
        const EDITED: &str =
            "pub fn caller() -> u8 {\n    crate::a::callee() + crate::c::helper()\n}\n";
        let root = tempfile::tempdir().expect("root");
        let whole_root = tempfile::tempdir().expect("whole root");
        let base = indexed(root.path(), RUST_MAIN);
        fs::write(root.path().join("src/b.rs"), EDITED).expect("edited file");
        let rescanned = base
            .rescanned(&SourceVisibility::default())
            .expect("rescanned index");
        let tree = RUST_MAIN
            .iter()
            .map(|(name, source)| (*name, if *name == "src/b.rs" { EDITED } else { *source }))
            .collect::<Vec<_>>();
        let whole = indexed(whole_root.path(), &tree);
        let expected = use_rows(whole.static_uses());
        assert!(!expected.is_empty(), "the fixture states uses");
        assert_eq!(use_rows(rescanned.static_uses()), expected);
    }

    #[test]
    fn an_overlay_rebased_onto_a_new_base_reads_as_a_whole_build_and_frees_the_old_base() {
        const CHANGED: &str = "pub fn helper() -> u8 {\n    70\n}\n";
        const MOVED: &str = "pub fn caller() -> u8 {\n    crate::a::callee() + 1\n}\n";
        const ADDED_BY_MAIN: &str = "pub fn arrived() {}\n";
        let roots = [(); 4].map(|()| tempfile::tempdir().expect("root"));
        let old_base = Arc::new(indexed(roots[0].path(), RUST_MAIN));
        let watch_old_base = Arc::downgrade(&old_base);
        let delta = indexed(roots[1].path(), &[("src/c.rs", CHANGED)]);
        for (name, source) in RUST_MAIN.iter().filter(|(name, _)| *name != "src/c.rs") {
            let file = roots[1].path().join(name);
            fs::create_dir_all(file.parent().expect("parent")).expect("directory");
            fs::write(file, source).expect("worktree file");
        }
        let overlay = delta
            .over(WorkspaceBase::new(Some(7), old_base), BTreeSet::new())
            .resolve_edges()
            .expect("resolved edges");
        assert!(watch_old_base.upgrade().is_some(), "the overlay holds it");
        // Main moves: its commit changes one file and adds one, and the worktree takes
        // both, as a checkout of the same commit does.
        let moved = RUST_MAIN
            .iter()
            .map(|(name, source)| (*name, if *name == "src/b.rs" { MOVED } else { *source }))
            .chain([("src/arrived.rs", ADDED_BY_MAIN)])
            .collect::<Vec<_>>();
        let new_base = Arc::new(indexed(roots[2].path(), &moved));
        for (name, source) in [("src/b.rs", MOVED), ("src/arrived.rs", ADDED_BY_MAIN)] {
            fs::write(roots[1].path().join(name), source).expect("worktree file");
        }
        let tree = moved
            .iter()
            .map(|(name, source)| {
                (
                    *name,
                    if *name == "src/c.rs" {
                        CHANGED
                    } else {
                        *source
                    },
                )
            })
            .collect::<Vec<_>>();
        let whole = indexed(roots[3].path(), &tree);

        let rebased = overlay
            .rebased_cancellable(
                &WorkspaceBase::new(Some(8), Arc::clone(&new_base)),
                &SourceVisibility::default(),
                &|| false,
            )
            .expect("rebased index")
            .expect("an overlay accepts a base derived under its inputs");
        drop(overlay);

        // Without Git proofs every file differs from the new base's copy, so the delta is
        // over half the tree and the build is whole; a base is kept only over a small delta.
        if let Some(base) = rebased.base() {
            assert!(Arc::ptr_eq(base.index(), &new_base));
        }
        assert!(
            watch_old_base.upgrade().is_none(),
            "no reference to the old base remains"
        );
        assert_eq!(rebased.file_count(), whole.file_count());
        assert_eq!(documentation_hits(&rebased), documentation_hits(&whole));
    }

    /// An edit of an index that holds every file answers what a cold build of the edited
    /// tree answers, holds the edited file alone, and folds into the same tree.
    #[test]
    fn an_edited_whole_index_shares_its_unchanged_files_and_answers_as_a_cold_build() {
        const EDITED: &str = "pub fn kept() -> u8 {\n    9\n}\npub fn joined() {}\n";
        let root = tempfile::tempdir().expect("root");
        let whole = Arc::new(indexed(
            root.path(),
            &[
                ("src/changed.rs", CHANGED_BASE),
                ("src/deleted.rs", DELETED),
                ("src/kept.rs", KEPT),
                ("src/renamed.rs", RENAMED),
            ],
        ));
        fs::write(root.path().join("src/kept.rs"), EDITED).expect("edit");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &whole,
        )
        .expect("capture")
        .into_changes();
        let edited = whole
            .edited_cancellable(&changes, &|| false)
            .expect("the edit must land");
        assert!(Arc::ptr_eq(edited.base().expect("a base").index(), &whole));
        assert_eq!(edited.own_file_count(), 1);

        let cold = indexed(root.path(), &[]);
        let folded = edited.folded(&|| false).expect("the edit must fold");
        assert!(folded.base().is_none());
        for index in [&edited, &folded] {
            assert_eq!(index.file_count(), cold.file_count());
            assert_eq!(use_rows(index.static_uses()), use_rows(cold.static_uses()));
            assert_eq!(documentation_hits(index), documentation_hits(&cold));
            assert_eq!(index.symbols("joined").expect("symbols").len(), 1);
        }
    }

    /// Most of the tree differs from the base, so the rebase builds it whole again.
    #[test]
    fn a_whole_index_that_shares_little_with_the_base_stays_whole() {
        let root = tempfile::tempdir().expect("root");
        let other = tempfile::tempdir().expect("other root");
        let whole = indexed(root.path(), RUST_MAIN);
        let base = Arc::new(indexed(other.path(), TYPESCRIPT_MAIN));

        let rebased = whole
            .rebased_cancellable(
                &WorkspaceBase::new(None, base),
                &SourceVisibility::default(),
                &|| false,
            )
            .expect("no refusal")
            .expect("the base was derived under the same inputs");

        assert!(rebased.base().is_none());
        assert_eq!(rebased.file_count(), whole.file_count());
        assert_eq!(
            use_rows(rebased.static_uses()),
            use_rows(whole.static_uses())
        );
    }

    #[test]
    fn a_typescript_body_edit_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "a.ts",
                    Some(
                        "export function callee(): number {\n  const value = 2;\n  return value;\n}\n",
                    ),
                )],
            },
            &["a.ts"],
        );
    }

    #[test]
    fn a_typescript_signature_change_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "a.ts",
                    Some("export function callee(extra: number): number {\n  return extra;\n}\n"),
                )],
            },
            &["a.ts"],
        );
    }

    #[test]
    fn a_typescript_rename_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "a.ts",
                    Some("export function renamed(): number {\n  return 1;\n}\n"),
                )],
            },
            &["a.ts"],
        );
    }

    #[test]
    fn a_typescript_removed_function_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "a.ts",
                    Some("export function other(): number {\n  return 1;\n}\n"),
                )],
            },
            &["a.ts"],
        );
    }

    #[test]
    fn a_typescript_new_caller_in_a_changed_file_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "b.ts",
                    Some(
                        "import { callee } from './a';\nexport function caller(): number {\n  return callee();\n}\nexport function again(): number {\n  return callee();\n}\n",
                    ),
                )],
            },
            &["b.ts"],
        );
    }

    #[test]
    fn a_typescript_new_callee_in_an_unchanged_file_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: TYPESCRIPT_MAIN,
                edits: &[(
                    "b.ts",
                    Some(
                        "import { callee } from './a';\nimport { helper } from './c';\nexport function caller(): number {\n  return callee() + helper();\n}\n",
                    ),
                )],
            },
            &["b.ts"],
        );
    }

    #[test]
    fn a_deleted_file_resolves_as_a_whole_build() {
        check(
            &Edit {
                main: RUST_MAIN,
                edits: &[("src/c.rs", None)],
            },
            &["src/c.rs"],
        );
    }

    #[test]
    fn a_reader_of_a_changed_file_is_invalidated() {
        let (index, _whole, _roots) = Edit {
            main: TYPESCRIPT_MAIN,
            edits: &[(
                "a.ts",
                Some("export function renamed(): number {\n  return 1;\n}\n"),
            )],
        }
        .built();
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(invalidated.contains(&path("a.ts")));
        assert!(invalidated.contains(&path("b.ts")), "b.ts imports a.ts");
        assert!(!invalidated.contains(&path("c.ts")));
    }

    /// The lib.rs of `RUST_MAIN` with one more module declaration.
    const LIB_WITH_USER: &str = "pub mod a;\npub mod b;\npub mod c;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\npub mod user;\n";
    const USER: &str = "pub fn user() -> u8 {\n    crate::late::value()\n}\n";
    const LATE: &str = "pub fn value() -> u8 {\n    9\n}\n";

    fn rust_main_with_user() -> Vec<(&'static str, &'static str)> {
        let mut main = RUST_MAIN.to_vec();
        main.push(("src/user.rs", USER));
        main
    }

    fn built(
        main: &[(&str, &str)],
        edits: &[(&str, Option<&str>)],
    ) -> (WorkspaceIndex, WorkspaceIndex, [tempfile::TempDir; 3]) {
        let changed = edits
            .iter()
            .filter_map(|(name, source)| source.map(|source| (*name, source)))
            .collect::<Vec<_>>();
        let removed = edits
            .iter()
            .filter(|(_, source)| source.is_none())
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        let tree = main
            .iter()
            .filter(|(name, _)| !edits.iter().any(|(edited, _)| edited == name))
            .copied()
            .chain(changed.iter().copied())
            .collect::<Vec<_>>();
        let (index, whole, roots) = layers(main, &changed, &removed, &tree);
        (index.resolve_edges().expect("resolved edges"), whole, roots)
    }

    #[test]
    fn a_module_added_in_the_crate_root_resolves_as_a_whole_build() {
        let main = rust_main_with_user();
        let (index, whole, _roots) = built(
            &main,
            &[
                ("src/lib.rs", Some(LIB_WITH_USER)),
                ("src/late.rs", Some(LATE)),
            ],
        );
        assert_edges_equal_a_whole_build(&index, &whole, &["src/lib.rs", "src/late.rs"]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(
            invalidated.contains(&path("src/user.rs")),
            "user.rs names the new module"
        );
        assert!(!invalidated.contains(&path("src/a.rs")));
        assert!(!invalidated.contains(&path("src/f1.rs")));
    }

    #[test]
    fn a_renamed_module_resolves_as_a_whole_build() {
        let (index, whole, _roots) = built(
            RUST_MAIN,
            &[
                (
                    "src/lib.rs",
                    Some(
                        "pub mod a;\npub mod b;\npub mod cc;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\n",
                    ),
                ),
                ("src/c.rs", None),
                ("src/cc.rs", Some("pub fn helper() -> u8 {\n    7\n}\n")),
            ],
        );
        assert_edges_equal_a_whole_build(&index, &whole, &["src/lib.rs", "src/c.rs", "src/cc.rs"]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(!invalidated.contains(&path("src/a.rs")));
        assert!(!invalidated.contains(&path("src/f2.rs")));
    }

    #[test]
    fn an_edit_of_the_crate_root_alone_stays_small() {
        let lib = format!("{}pub fn root() {{}}\n", RUST_MAIN[1].1);
        let (index, whole, _roots) = built(RUST_MAIN, &[("src/lib.rs", Some(lib.as_str()))]);
        assert_edges_equal_a_whole_build(&index, &whole, &["src/lib.rs"]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(!invalidated.contains(&path("src/a.rs")));
        assert!(!invalidated.contains(&path("src/f3.rs")));
    }

    #[test]
    fn a_version_bump_stays_small() {
        let (index, whole, _roots) = built(
            RUST_MAIN,
            &[(
                "Cargo.toml",
                Some("[package]\nname = \"sample\"\nversion = \"0.2.0\"\nedition = \"2021\"\n"),
            )],
        );
        assert_edges_equal_a_whole_build(&index, &whole, &[]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(!invalidated.contains(&path("src/lib.rs")));
        assert!(!invalidated.contains(&path("src/a.rs")));
    }

    #[test]
    fn a_dependency_change_resolves_the_files_that_name_it() {
        let mut main = RUST_MAIN.to_vec();
        main[1] = ("src/lib.rs", LIB_WITH_USER);
        main.push((
            "src/user.rs",
            "pub fn user() {\n    dependency::call();\n}\n",
        ));
        let (index, whole, _roots) = built(
            &main,
            &[(
                "Cargo.toml",
                Some(
                    "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndependency = \"1\"\n",
                ),
            )],
        );
        assert_edges_equal_a_whole_build(&index, &whole, &[]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(invalidated.contains(&path("src/user.rs")));
        assert!(!invalidated.contains(&path("src/a.rs")));
        assert!(!invalidated.contains(&path("src/f1.rs")));
    }

    /// A manifest edit of `RUST_MAIN` that moves every module to another crate name.
    const RENAMED_LIBRARY: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"renamed\"\n",
    );

    #[test]
    fn an_edit_over_half_the_files_keeps_its_base_and_a_first_overlay_builds_whole() {
        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(root.path(), RUST_MAIN));
        let (name, source) = RENAMED_LIBRARY;
        fs::write(root.path().join(name), source).expect("manifest");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &base,
        )
        .expect("capture")
        .into_changes();
        let edited = base
            .edited_cancellable(&changes, &|| false)
            .expect("the edit");
        let held = edited.base().expect("an edit keeps its base").index();
        assert!(Arc::ptr_eq(held, &base));
        assert!(edited.outgrows_base(), "the edit moves most of the tree");
        assert!(edited.resolved_edges().is_some());

        // Another checkout with that manifest has no publication over this base yet.
        let other = tempfile::tempdir().expect("other root");
        let tree = RUST_MAIN
            .iter()
            .copied()
            .filter(|(held, _)| *held != name)
            .chain([(name, source)])
            .collect::<Vec<_>>();
        let whole = indexed(other.path(), &tree);
        let rebased = whole
            .rebased_cancellable(
                &WorkspaceBase::new(None, base),
                &SourceVisibility::default(),
                &|| false,
            )
            .expect("no refusal")
            .expect("the base was derived under the same inputs");
        assert!(rebased.base().is_none(), "the index holds every file");
        assert_eq!(
            use_rows(edited.static_uses()),
            use_rows(rebased.static_uses())
        );
        let address = symbol_of(&edited, "src/a.rs", "callee");
        assert!(address.is_some());
        assert_eq!(address, symbol_of(&rebased, "src/a.rs", "callee"));
    }

    /// Where the changed files alone are more than half of a tree, nothing is searched for on
    /// their account: the tree is built whole at once, with the rows it has without a base.
    #[test]
    fn a_first_overlay_that_differs_at_most_of_its_files_is_built_whole_at_once() {
        const COMPONENT: &str = "import { Component } from '@angular/core';\n@Component({ selector: 'app-view', templateUrl: './view.html' })\nexport class View {\n  note = 'view';\n}\n";
        let mut main = RUST_MAIN.to_vec();
        main.extend([
            ("package.json", "{}\n"),
            ("view.html", "<p>{{ note }}</p>\n"),
            ("view.ts", COMPONENT),
        ]);
        let root = tempfile::tempdir().expect("root");
        let base = WorkspaceBase::new(None, Arc::new(indexed(root.path(), &main)));

        let mut edited = main.clone();
        for file in &mut edited {
            if file.0 == "src/c.rs" {
                file.1 = "pub fn helper() -> u8 {\n    8\n}\n";
            }
        }
        let mut reduced = main.clone();
        reduced.retain(|(name, _)| !name.starts_with("src/f") && *name != "src/c.rs");
        for file in &mut reduced {
            if file.0 == "src/lib.rs" {
                file.1 = "pub mod a;\npub mod b;\n";
            }
        }
        for (tree, searches) in [(edited, true), (reduced, false)] {
            let other = tempfile::tempdir().expect("other root");
            let whole = indexed(other.path(), &tree);
            let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
                .capture("info")
                .install()
                .expect("recorder");
            let laid = whole
                .rebased_cancellable(&base, &SourceVisibility::default(), &|| false)
                .expect("no refusal")
                .expect("the base was derived under the same inputs");
            drop(recorder);
            let records = drain.queued_records();
            for span in ["index.overlay_moved", "index.overlay_lay"] {
                let ran = records.iter().any(|record| record.operation() == span);
                assert_eq!(ran, searches, "{span}");
            }
            assert_eq!(laid.base().is_some(), searches);
            assert!(whole.static_uses().next().is_some());
            assert_eq!(use_rows(laid.static_uses()), use_rows(whole.static_uses()));
            assert_eq!(laid.symbol_count(), whole.symbol_count());
            let template = laid.file(&path("view.html")).expect("the template");
            let language = template.syntax().language().identity_segment();
            assert_eq!(language, "html:angular");
        }
    }

    /// A template a component stops owning has its ordinary syntax again when the overlay that
    /// held both is laid over a base most of whose files are others. No base holds the template,
    /// and its time of change proves nothing of its bytes, so the scan takes it from the overlay.
    #[test]
    fn a_template_reads_as_ordinary_markup_once_its_component_goes_before_a_far_rebase() {
        const COMPONENT: &str = "import { Component } from '@angular/core';\n@Component({ selector: 'app-view', templateUrl: './view.html' })\nexport class View {\n  note = 'view';\n}\n";
        let mut tree = RUST_MAIN.to_vec();
        tree.push(("package.json", "{}\n"));
        let main = tempfile::tempdir().expect("main checkout");
        let near = WorkspaceBase::new(None, Arc::new(indexed(main.path(), &tree)));
        let mut moved_on = tree.clone();
        for file in &mut moved_on {
            if file.0.starts_with("src/f") || file.0 == "src/c.rs" {
                file.1 = "pub fn moved_on() {}\n";
            }
        }
        let far = WorkspaceBase::new(None, Arc::new(indexed(main.path(), &moved_on)));
        let rebased = |index: &WorkspaceIndex, base: &WorkspaceBase| {
            index
                .rebased_cancellable(base, &SourceVisibility::default(), &|| false)
                .expect("no refusal")
                .expect("the base was derived under the same inputs")
        };
        let language = |index: &WorkspaceIndex| {
            let template = index.file(&path("view.html")).expect("the template");
            template.syntax().language().identity_segment()
        };

        let worktree = tempfile::tempdir().expect("worktree");
        let markup = worktree.path().join("view.html");
        fs::write(&markup, "<p>{{ note }}</p>\n").expect("the template");
        fs::File::options()
            .write(true)
            .open(&markup)
            .expect("the template's handle")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("a modification time past the build boundary");
        tree.push(("view.ts", COMPONENT));
        let laid = rebased(&indexed(worktree.path(), &tree), &near);
        assert!(laid.base().is_some());
        assert_eq!(language(&laid), "html:angular");

        fs::remove_file(worktree.path().join("view.ts")).expect("delete");
        let whole = rebased(&laid, &far);
        assert!(whole.base().is_none(), "most files differ from the base");
        assert_eq!(language(&whole), "html");
        let cold = indexed(worktree.path(), &[]);
        assert_eq!(whole.symbol_count(), cold.symbol_count());
        assert_eq!(use_rows(whole.static_uses()), use_rows(cold.static_uses()));
    }

    /// A manifest decides which package answers for a file no module reaches: the file states
    /// the same declarations under the same names, and the package is no longer complete.
    #[test]
    fn a_file_that_is_no_build_script_any_more_counts_for_its_package() {
        let manifest = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let scripted = format!("{manifest}build = \"tools/extra.rs\"\n");
        let mut main = RUST_MAIN.to_vec();
        // The module without a file leaves open which files the library holds.
        let library = format!("{}pub mod absent;\n", main[1].1);
        main[1].1 = &library;
        main.push(("tools/extra.rs", "pub fn helper() {}\n"));
        let mut tree = main.clone();
        main[0].1 = &scripted;
        tree[0].1 = manifest;

        let root = tempfile::tempdir().expect("root");
        let base = Arc::new(indexed(root.path(), &main));
        fs::write(root.path().join("Cargo.toml"), manifest).expect("manifest");
        let changes = crate::capture_changes(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &base,
        )
        .expect("capture")
        .into_changes();
        let edited = base
            .edited_cancellable(&changes, &|| false)
            .expect("the edit");
        let other = tempfile::tempdir().expect("other root");
        let whole = indexed(other.path(), &tree);

        let invalidated = edited.invalidated().expect("an overlay invalidates");
        assert!(invalidated.contains(&path("tools/extra.rs")));
        assert!(!invalidated.contains(&path("src/f1.rs")));
        let rust = symbol_of(&base, "src/a.rs", "callee")
            .expect("a declaration")
            .language();
        let complete =
            |index: &WorkspaceIndex| index.identity_coverage_complete(&rust).expect("coverage");
        assert!(complete(&base));
        assert!(!complete(&whole));
        assert!(!complete(&edited));
    }

    /// The edit an overlay of `main` holds, next to a whole build, with the files that
    /// answer from the overlay and those that keep the base's rows.
    fn assert_resolves_as_a_whole_build(
        main: &[(&str, &str)],
        edit: (&str, &str),
        answered: &[&str],
        kept: &[&str],
    ) {
        let (name, source) = edit;
        let (index, whole, _roots) = built(main, &[(name, Some(source))]);
        assert_edges_equal_a_whole_build(&index, &whole, &[name]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        for name in answered {
            assert!(
                invalidated.contains(&path(name)),
                "{name} answers otherwise"
            );
        }
        for name in kept {
            assert!(!invalidated.contains(&path(name)), "{name} reads the base");
        }
    }

    /// Six Python modules nothing imports but `other.py`, which uses the first.
    const PYTHON_FILLER: [(&str, &str); 7] = [
        ("f1.py", "def f1():\n    return 1\n"),
        ("f2.py", "def f2():\n    return 2\n"),
        ("f3.py", "def f3():\n    return 3\n"),
        ("f4.py", "def f4():\n    return 4\n"),
        ("f5.py", "def f5():\n    return 5\n"),
        ("f6.py", "def f6():\n    return 6\n"),
        (
            "other.py",
            "from f1 import f1\n\n\ndef other():\n    return f1()\n",
        ),
    ];

    #[test]
    fn a_python_rename_resolves_as_a_whole_build() {
        let mut main = PYTHON_FILLER.to_vec();
        main.extend([
            ("util.py", "def a():\n    return 1\n"),
            (
                "main.py",
                "from util import a\n\n\ndef run():\n    return a()\n",
            ),
        ]);
        assert_resolves_as_a_whole_build(
            &main,
            ("util.py", "def b():\n    return 1\n"),
            &["main.py"],
            &["other.py", "f2.py"],
        );
    }

    /// `edits` of a Python tree over its base, next to a whole build, with the files that
    /// answer from the overlay and those that keep the base's rows.
    fn assert_python_edits(
        main: &[(&str, &str)],
        edits: &[(&str, Option<&str>)],
        answered: &[&str],
    ) {
        let mut tree = PYTHON_FILLER.to_vec();
        tree.extend(main);
        let (index, whole, _roots) = built(&tree, edits);
        assert_edges_equal_a_whole_build(&index, &whole, &[]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        for name in answered {
            assert!(
                invalidated.contains(&path(name)),
                "{name} answers otherwise"
            );
        }
        for name in ["other.py", "f2.py"] {
            assert!(!invalidated.contains(&path(name)), "{name} reads the base");
        }
    }

    const PYTHON_USER: (&str, &str) = (
        "main.py",
        "from pkg import value\n\n\ndef run():\n    return value()\n",
    );

    /// `main.py` lies outside the folder, and its lookup of the package found nothing in the
    /// base.
    #[test]
    fn an_added_python_package_file_resolves_as_a_whole_build() {
        assert_python_edits(
            &[
                PYTHON_USER,
                ("pkg/first.py", "def first():\n    return 1\n"),
            ],
            &[("pkg/__init__.py", Some("def value():\n    return 1\n"))],
            &["main.py"],
        );
    }

    #[test]
    fn a_removed_python_package_file_resolves_as_a_whole_build() {
        assert_python_edits(
            &[
                PYTHON_USER,
                ("pkg/__init__.py", "from .first import value\n"),
                ("pkg/first.py", "def value():\n    return 1\n"),
            ],
            &[("pkg/__init__.py", None)],
            &["main.py"],
        );
    }

    /// A package comes before a module file of the same name.
    #[test]
    fn a_python_package_beside_a_module_resolves_as_a_whole_build() {
        assert_python_edits(
            &[PYTHON_USER, ("pkg.py", "def value():\n    return 1\n")],
            &[("pkg/__init__.py", Some("def value():\n    return 2\n"))],
            &["main.py"],
        );
    }

    /// The subclass and the call lie in files the edit does not touch.
    #[test]
    fn a_changed_python_base_class_resolves_as_a_whole_build() {
        assert_python_edits(
            &[
                (
                    "root.py",
                    "class Root:\n    def go(self):\n        return 1\n",
                ),
                (
                    "middle.py",
                    "from root import Root\n\n\nclass Middle(Root):\n    pass\n",
                ),
                (
                    "main.py",
                    "from middle import Middle\n\n\ndef run():\n    item = Middle()\n    return item.go()\n",
                ),
            ],
            &[(
                "root.py",
                Some("class Root:\n    def stop(self):\n        return 1\n"),
            )],
            &["main.py"],
        );
    }

    /// The manifest makes `service/src` an import root.
    #[test]
    fn a_new_python_import_root_resolves_as_a_whole_build() {
        assert_python_edits(
            &[
                PYTHON_USER,
                ("service/src/pkg.py", "def value():\n    return 1\n"),
            ],
            &[(
                "service/pyproject.toml",
                Some("[project]\nname = 'service'\nversion = '1.0.0'\n"),
            )],
            &["main.py"],
        );
    }

    /// The importer names the package, and its uses name the module behind the re-export.
    #[test]
    fn a_python_reexport_of_another_module_resolves_as_a_whole_build() {
        let mut main = PYTHON_FILLER.to_vec();
        main.extend([
            ("pkg/__init__.py", "from .first import value\n"),
            ("pkg/first.py", "def value():\n    return 1\n"),
            ("pkg/second.py", "def value():\n    return 2\n"),
            (
                "main.py",
                "from pkg import value\n\n\ndef run():\n    return value()\n",
            ),
        ]);
        assert_resolves_as_a_whole_build(
            &main,
            ("pkg/__init__.py", "from .second import value\n"),
            &["main.py"],
            &["other.py", "f2.py"],
        );
    }

    const REEXPORT_LIB: &str = "pub mod a;\npub mod b;\npub mod c;\npub mod d;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\npub mod m;\npub mod user;\n";
    const REEXPORTED: [(&str, &str); 3] = [
        ("src/d.rs", "pub fn callee() -> u8 {\n    2\n}\n"),
        ("src/m.rs", "pub use crate::a::callee;\n"),
        (
            "src/user.rs",
            "pub fn user() -> u8 {\n    crate::m::callee()\n}\n",
        ),
    ];

    /// A lookup through `pub use` is not recorded: the user's pass names the file of the
    /// function alone, not the one that re-exports it.
    #[test]
    fn a_rust_reexport_of_another_module_resolves_as_a_whole_build() {
        assert_resolves_as_a_whole_build(
            &rust_main_with(REEXPORT_LIB, &REEXPORTED),
            ("src/m.rs", "pub use crate::d::callee;\n"),
            &["src/user.rs"],
            &["src/b.rs", "src/f1.rs"],
        );
    }

    /// The build after a resolution that widened the invalidated files finds the tree it
    /// resolved: it takes the edges, and answers for the same files.
    #[test]
    fn an_overlay_of_the_same_tree_carries_the_files_its_resolution_added() {
        let main_root = tempfile::tempdir().expect("main root");
        let root = tempfile::tempdir().expect("worktree root");
        let main = rust_main_with(REEXPORT_LIB, &REEXPORTED);
        let base = WorkspaceBase::new(None, Arc::new(indexed(main_root.path(), &main)));
        let delta = indexed(root.path(), &[("src/m.rs", "pub use crate::d::callee;\n")]);
        let again = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the same files");

        let first = delta
            .over(base.clone(), BTreeSet::new())
            .resolve_edges()
            .expect("resolved edges");
        let next = again
            .over(base, BTreeSet::new())
            .resolved_after(Some(&first), false, &|| false)
            .expect("carried edges");

        assert!(Arc::ptr_eq(
            first.resolved_edges().expect("resolved edges"),
            next.resolved_edges().expect("carried edges")
        ));
        let invalidated = next.invalidated().expect("an overlay invalidates");
        assert!(invalidated.contains(&path("src/user.rs")));
        assert_eq!(Some(invalidated), first.invalidated());
    }

    #[test]
    fn external_names_follow_only_visible_uses() {
        let main_root = tempfile::tempdir().expect("main");
        let root = tempfile::tempdir().expect("worktree");
        let main = Arc::new(indexed(
            main_root.path(),
            &[("app.py", "def size(): return len([])\n")],
        ));
        let named = |index: &crate::WorkspaceIndex, name: &str| {
            index
                .external_named(&BTreeSet::from([name.to_owned()]))
                .len()
        };
        assert_eq!(named(&main, "len"), 1);
        let delta = indexed(root.path(), &[("app.py", "def size(): return abs(1)\n")]);
        let edited = delta
            .over(WorkspaceBase::new(None, Arc::clone(&main)), BTreeSet::new())
            .resolve_edges()
            .expect("resolve");
        assert_eq!(named(&edited, "len"), 0);
        assert_eq!(named(&edited, "abs"), 1);
        assert_eq!(named(&main, "abs"), 0);
    }

    /// A read by symbol asks each layer for a directory of its uses. That of a prepared base
    /// serves the overlays over it, so the first read of one builds the overlay's alone, and
    /// the read of a worktree without a prepared base builds both.
    #[test]
    fn an_overlay_reads_its_uses_with_the_directory_of_its_base() {
        let main_root = tempfile::tempdir().expect("main root");
        let root = tempfile::tempdir().expect("worktree root");
        let main = Arc::new(indexed(main_root.path(), RUST_MAIN));
        let delta = indexed(
            root.path(),
            &[("src/a.rs", "pub fn renamed() -> u8 {\n    1\n}\n")],
        );
        let index = delta
            .over(WorkspaceBase::new(None, Arc::clone(&main)), BTreeSet::new())
            .resolve_edges()
            .expect("resolved edges");
        assert!(!main.uses_prepared() && !index.uses_prepared());

        main.prepare_uses();
        assert!(main.uses_prepared());
        assert!(!index.uses_prepared(), "the overlay states uses of its own");
        let held = std::ptr::from_ref(main.semantics.use_units());
        index.prepare_uses();
        assert!(index.uses_prepared());
        assert!(std::ptr::eq(held, main.semantics.use_units()));
    }

    /// Two test crates compile `tests/common/mod.rs`, whose uses in the second one come
    /// from a pass without a record.
    #[test]
    fn a_rust_tree_with_a_shared_source_resolves_as_a_whole_build() {
        const USES_COMMON: &str = "mod common;\n\n#[test]\nfn runs() {\n    common::shared();\n}\n";
        let main = rust_main_with(
            RUST_MAIN[1].1,
            &[
                ("tests/one.rs", USES_COMMON),
                ("tests/two.rs", USES_COMMON),
                (
                    "tests/common/mod.rs",
                    "pub fn shared() {\n    helper();\n}\n\nfn helper() {}\n",
                ),
            ],
        );
        assert_resolves_as_a_whole_build(
            &main,
            (
                "src/a.rs",
                "pub fn first() {}\n\npub fn callee() -> u8 {\n    1\n}\n",
            ),
            &["src/b.rs"],
            &["src/c.rs", "src/f1.rs"],
        );
        assert_resolves_as_a_whole_build(
            &main,
            (
                "tests/common/mod.rs",
                "pub fn shared() {\n    helper();\n    helper();\n}\n\nfn helper() {}\n",
            ),
            &[],
            &["src/b.rs", "src/f1.rs"],
        );
        assert_resolves_as_a_whole_build(
            &main,
            (
                "tests/common/mod.rs",
                "pub fn shared() {\n    other();\n}\n\nfn other() {}\n",
            ),
            &[],
            &["src/b.rs", "src/f1.rs"],
        );
        // A body edit keeps the record of the files that read nothing of it.
        assert_resolves_as_a_whole_build(
            &main,
            ("src/a.rs", "pub fn callee() -> u8 {\n    1 + 1\n}\n"),
            &["src/b.rs"],
            &["src/c.rs", "tests/one.rs", "tests/common/mod.rs"],
        );
        assert_resolves_as_a_whole_build(
            &main,
            ("tests/three.rs", USES_COMMON),
            &[],
            &["src/b.rs", "src/f1.rs"],
        );
    }

    /// A pass that reads more declarations than a record holds has none.
    #[test]
    fn a_reader_of_too_many_declarations_to_record_resolves_as_a_whole_build() {
        const DECLARED: usize = 4_200;
        let declared = |renamed: &str| {
            (0..DECLARED)
                .map(|number| {
                    if number == 7 {
                        format!("export function {renamed}(): void {{}}\n")
                    } else {
                        format!("export function g{number}(): void {{}}\n")
                    }
                })
                .collect::<Vec<_>>()
                .concat()
        };
        let names = (0..DECLARED).map(|number| format!("g{number}"));
        let reader = format!(
            "import {{ {} }} from './many';\nexport function reader(): void {{\n{}}}\n",
            names.clone().collect::<Vec<_>>().join(", "),
            names
                .map(|name| format!("  {name}();\n"))
                .collect::<Vec<_>>()
                .concat()
        );
        let many = declared("g7");
        let mut main = TYPESCRIPT_MAIN.to_vec();
        main.extend([("many.ts", many.as_str()), ("reader.ts", reader.as_str())]);
        assert_resolves_as_a_whole_build(
            &main,
            ("many.ts", declared("renamed").as_str()),
            &["reader.ts"],
            &["b.ts", "c.ts"],
        );
    }

    /// The `RUST_MAIN` tree with its crate root replaced and `extra` files added.
    fn rust_main_with<'a>(lib: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        RUST_MAIN
            .iter()
            .map(|(name, source)| {
                if *name == "src/lib.rs" {
                    (*name, lib)
                } else {
                    (*name, *source)
                }
            })
            .chain(extra.iter().copied())
            .collect()
    }

    const PATH_LIB_OLD: &str = "pub mod a;\npub mod b;\npub mod c;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\npub mod user;\n#[path = \"impl/old.rs\"]\npub mod m;\n";
    const PATH_USER: &str = "pub fn user() -> u8 {\n    crate::m::value()\n}\n";
    const PATH_OLD: &str = "pub fn value() -> u8 {\n    3\n}\n";
    const PATH_NEW: &str = "pub fn value() -> u8 {\n    4\n}\npub fn extra() {}\n";

    #[test]
    fn a_changed_path_attribute_resolves_as_a_whole_build() {
        let main = rust_main_with(
            PATH_LIB_OLD,
            &[("src/user.rs", PATH_USER), ("src/impl/old.rs", PATH_OLD)],
        );
        let lib = PATH_LIB_OLD.replace("impl/old.rs", "impl/new.rs");
        let (index, whole, _roots) = built(
            &main,
            &[
                ("src/lib.rs", Some(lib.as_str())),
                ("src/impl/new.rs", Some(PATH_NEW)),
                ("src/impl/old.rs", None),
            ],
        );
        assert_edges_equal_a_whole_build(
            &index,
            &whole,
            &["src/lib.rs", "src/impl/new.rs", "src/impl/old.rs"],
        );
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(
            invalidated.contains(&path("src/user.rs")),
            "user.rs names the module"
        );
        assert!(!invalidated.contains(&path("src/a.rs")));
    }

    #[test]
    fn a_path_attribute_pointing_to_a_file_the_base_holds_places_both_files() {
        let main = rust_main_with(
            PATH_LIB_OLD,
            &[
                ("src/user.rs", PATH_USER),
                ("src/impl/old.rs", PATH_OLD),
                ("src/impl/new.rs", PATH_NEW),
            ],
        );
        let lib = PATH_LIB_OLD.replace("impl/old.rs", "impl/new.rs");
        let (index, whole, _roots) = built(&main, &[("src/lib.rs", Some(lib.as_str()))]);
        assert_edges_equal_a_whole_build(&index, &whole, &["src/lib.rs"]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(
            invalidated.contains(&path("src/impl/old.rs")),
            "the old target"
        );
        assert!(
            invalidated.contains(&path("src/impl/new.rs")),
            "the new target"
        );
        assert!(invalidated.contains(&path("src/user.rs")));
        assert!(!invalidated.contains(&path("src/a.rs")));
    }

    /// A file a `#[path]` names has its modules beside it, as a crate root has. A `mod` line
    /// added there places a file the base holds, and one taken away leaves it without a place.
    #[test]
    fn a_module_line_in_a_file_a_path_attribute_names_resolves_as_a_whole_build() {
        const LIB: &str = "#[path = \"impl/named.rs\"]\npub mod m;\npub mod user;\n";
        const WITH: &str = "pub mod inner;\npub fn outer() -> u8 {\n    1\n}\n";
        const WITHOUT: &str = "pub fn outer() -> u8 {\n    1\n}\n";
        const INNER: &str = "pub fn value() -> u8 {\n    super::outer()\n}\n";
        const CALLER: &str = "pub fn user() -> u8 {\n    crate::m::inner::value()\n}\n";
        let files = |named| {
            [
                ("alpha/Cargo.toml", MANIFEST_A),
                ("alpha/src/lib.rs", LIB),
                ("alpha/src/impl/named.rs", named),
                ("alpha/src/impl/inner.rs", INNER),
                ("alpha/src/user.rs", CALLER),
            ]
        };
        for (edit, main, tree) in [("added", WITHOUT, WITH), ("removed", WITH, WITHOUT)] {
            let (index, whole, _roots) = worktree_layers(&files(main), &files(tree));
            assert_edges_equal_a_whole_build(&index, &whole, &["alpha/src/impl/named.rs"]);

            let base = index.base().expect("an overlay has a base").index();
            let value =
                |index: &WorkspaceIndex| symbol_of(index, "alpha/src/impl/inner.rs", "value");
            assert_ne!(
                value(base),
                value(&whole),
                "{edit}: the line places the file"
            );
            assert_eq!(value(&index), value(&whole), "{edit}");
            let invalidated = index.invalidated().expect("an overlay invalidates");
            assert!(invalidated.contains(&path("alpha/src/user.rs")), "{edit}");
        }
    }

    #[test]
    fn a_build_script_added_or_deleted_resolves_itself_alone() {
        let script = ("build.rs", "fn main() {}\n");
        let with_script = RUST_MAIN
            .iter()
            .copied()
            .chain([script])
            .collect::<Vec<_>>();
        for (main, edit) in [(RUST_MAIN.to_vec(), Some(script.1)), (with_script, None)] {
            let (index, whole, _roots) = built(&main, &[("build.rs", edit)]);
            assert_edges_equal_a_whole_build(&index, &whole, &["build.rs"]);
            let invalidated = index.invalidated().expect("an overlay invalidates");
            assert_eq!(invalidated, &BTreeSet::from([path("build.rs")]));
        }
    }

    #[test]
    fn a_dependency_added_in_one_package_leaves_the_other_alone() {
        let alpha = "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let beta = "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let main = [
            ("alpha/Cargo.toml", alpha),
            ("alpha/src/lib.rs", "pub mod user;\npub mod plain;\n"),
            (
                "alpha/src/user.rs",
                "pub fn user() {\n    dependency::call();\n}\n",
            ),
            (
                "alpha/src/plain.rs",
                "pub fn plain() {\n    unrelated::call();\n}\n",
            ),
            ("beta/Cargo.toml", beta),
            ("beta/src/lib.rs", "pub mod user;\n"),
            (
                "beta/src/user.rs",
                "pub fn user() {\n    dependency::call();\n}\n",
            ),
        ];
        let updated = format!("{alpha}[dependencies]\ndependency = \"1\"\n");
        let (index, whole, _roots) = built(&main, &[("alpha/Cargo.toml", Some(updated.as_str()))]);
        assert_edges_equal_a_whole_build(&index, &whole, &["alpha/Cargo.toml"]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(
            invalidated.contains(&path("alpha/src/user.rs")),
            "it names the dependency"
        );
        assert!(
            !invalidated.contains(&path("alpha/src/plain.rs")),
            "it names another crate"
        );
        assert!(
            !invalidated.contains(&path("beta/src/user.rs")),
            "another package"
        );
        assert!(!invalidated.contains(&path("beta/src/lib.rs")));
    }

    #[test]
    fn a_renamed_dependency_alias_resolves_as_a_whole_build() {
        let manifest = |alias: &str| {
            format!(
                "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{alias} = {{ package = \"dependency\", version = \"1\" }}\n"
            )
        };
        let old = manifest("old");
        let mut main = RUST_MAIN.to_vec();
        main[0] = ("Cargo.toml", old.as_str());
        main.push(("src/user.rs", "pub fn user() {\n    renamed::call();\n}\n"));
        main[1] = (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub mod c;\npub mod f1;\npub mod f2;\npub mod f3;\npub mod f4;\npub mod f5;\npub mod f6;\npub mod user;\n",
        );
        let new = manifest("renamed");
        let (index, whole, _roots) = built(&main, &[("Cargo.toml", Some(new.as_str()))]);
        assert_edges_equal_a_whole_build(&index, &whole, &[]);
        let invalidated = index.invalidated().expect("an overlay invalidates");
        assert!(invalidated.contains(&path("src/user.rs")));
        assert!(!invalidated.contains(&path("src/f1.rs")));
    }

    /// A fold observes the paths its own manifests name. One of a removed package would never
    /// match the disk again.
    #[test]
    fn a_fold_leaves_the_build_paths_of_a_removed_package() {
        let alpha = "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let beta = "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let main = [
            ("alpha/Cargo.toml", alpha),
            ("alpha/src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("alpha/src/a.rs", "pub fn callee() {}\n"),
            (
                "alpha/src/b.rs",
                "pub fn caller() {\n    crate::a::callee();\n}\n",
            ),
            ("beta/Cargo.toml", beta),
            ("beta/src/lib.rs", "pub fn deep() {}\n"),
        ];
        let removed = [("beta/Cargo.toml", None), ("beta/src/lib.rs", None)];
        let (index, whole, _roots) = built(&main, &removed);
        let base = index.base().expect("an overlay has a base").index();
        let gone = rift_protocol::read::ProjectPath("beta/src/lib.rs".to_owned());
        assert!(base.build_paths.contains_key(&gone));
        let folded = index.folded(&|| false).expect("the whole build");
        assert_eq!(folded.build_path_requests, whole.build_path_requests);
        assert_eq!(folded.build_paths, whole.build_paths);
        assert_eq!(
            use_rows(folded.static_uses()),
            use_rows(whole.static_uses())
        );
    }

    #[test]
    fn a_whole_fallback_keeps_the_observations_of_unchanged_packages() {
        let alpha = "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let beta = "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let main = [
            ("alpha/Cargo.toml", alpha),
            ("alpha/src/lib.rs", "pub mod a;\npub mod b;\n"),
            ("alpha/src/a.rs", "pub fn callee() {}\n"),
            (
                "alpha/src/b.rs",
                "pub fn caller() {\n    crate::a::callee();\n}\n",
            ),
            ("beta/Cargo.toml", beta),
            ("beta/src/lib.rs", "pub mod inner;\n"),
            ("beta/src/inner.rs", "pub fn deep() {}\n"),
        ];
        let widened = format!("{alpha}[lib]\nname = \"renamed\"\n");
        let (index, whole, _roots) = built(&main, &[("alpha/Cargo.toml", Some(widened.as_str()))]);
        let index = index.folded(&|| false).expect("the whole build");
        assert!(index.base().is_none(), "the index holds every file");
        assert_eq!(
            use_rows(index.static_uses()),
            use_rows(whole.static_uses()),
            "a whole build of the tree"
        );
        assert!(
            whole
                .build_paths
                .contains_key(&rift_protocol::read::ProjectPath(
                    "beta/src/lib.rs".to_owned()
                )),
            "the unchanged package states a target observation"
        );
        assert!(
            index
                .build_path_requests
                .is_superset(&whole.build_path_requests)
        );
        assert!(
            whole
                .build_paths
                .iter()
                .all(|(path, kind)| index.build_paths.get(path) == Some(kind)),
            "every observation of the whole build is held"
        );
    }

    /// A name of the runtime has many uses, and an edit replaces every file that states one:
    /// the overlay of main after the edit and a worktree both find its owner with a question
    /// for each file, not one for each use.
    #[test]
    fn the_owner_of_a_widely_used_name_is_found_by_file_when_every_file_is_replaced() {
        const USES: usize = 200;
        let body = |edit: &str| {
            let uses = "describe('runs');\n".repeat(USES);
            format!("import {{ describe }} from 'node:test';\n{uses}{edit}")
        };
        let target = SymbolAddress::parse("rift://symbol/javascript/test#describe").expect("name");
        for count in [1, 4] {
            let paths = (0..count)
                .map(|file| format!("f{file}.mjs"))
                .collect::<Vec<_>>();
            let (before, after) = (body(""), body("describe('edited');\n"));
            let mut files = vec![("package.json", r#"{ "name": "app" }"#)];
            files.extend(paths.iter().map(|path| (path.as_str(), before.as_str())));
            let main_root = tempfile::tempdir().expect("main checkout");
            let main = Arc::new(indexed(main_root.path(), &files));
            let replaced = paths
                .iter()
                .map(|path| (path.as_str(), after.as_str()))
                .collect::<Vec<_>>();
            let worktree_root = tempfile::tempdir().expect("worktree");
            let base = WorkspaceBase::new(Some(7), Arc::clone(&main));
            let worktree = indexed(worktree_root.path(), &replaced)
                .over(base, BTreeSet::new())
                .resolve_edges()
                .expect("resolved edges");
            for path in &paths {
                fs::write(main_root.path().join(path), &after).expect("edited file");
            }
            let changes = crate::capture_changes(
                main_root.path(),
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &main,
            )
            .expect("capture")
            .into_changes();
            let edited = main
                .edited_cancellable(&changes, &|| false)
                .expect("the edit must land");
            for (checkout, index) in [("main", &edited), ("worktree", &worktree)] {
                let base = index.base().expect("an overlay").index();
                let named = rift_provider::NormalizedTarget::Symbol(target.clone());
                let mut uses = 0;
                for row in base.static_uses().filter(|row| row.target == named) {
                    assert!(index.hides_base_uses(row.source.unit()), "{checkout}");
                    uses += 1;
                }
                assert!(uses >= count * USES, "{checkout}: {uses}");

                let asked = std::cell::Cell::new(0);
                let owner = index.external_target_owner_within(&target, &|_| {
                    asked.set(asked.get() + 1);
                    true
                });
                assert!(owner.is_some(), "{checkout}");
                assert_eq!(
                    owner,
                    index.external_target_owners().get(&target).copied(),
                    "{checkout}"
                );
                // A file states its uses in a few runs, one for each pass that resolves them.
                assert!(
                    asked.get() <= 6 * (count + 1),
                    "{checkout}: {} questions for {uses} uses in {count} files",
                    asked.get()
                );
            }
        }
    }
}
