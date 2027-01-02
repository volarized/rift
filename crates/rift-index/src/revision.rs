//! Builds a read index over one committed revision of the workspace.
//!
//! The composition mirrors the workspace scan with the history source
//! resolver in place of the directory walk: `git-history-source` supplies
//! committed file bytes, and the same syntax and index steps derive facts
//! from them, so a revision index answers every query the workspace index
//! answers. A future language joins revision reads the same way it joins
//! the scan - by its provider's declared extensions and a syntax step.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rift_core::{CompositionId, FileKey, ProjectPath, SourceVisibility};
use rift_error::{RiftError, errors};
use rift_history::{GitSourceSelection, PathState, Repository, ResolvedRevision, TreeFile};
use rift_protocol::source::SOURCE_FILES_FIELD;
use rift_provider::CompositionBuilder;
use rift_provider::ProviderComposition;

use crate::language::ClassifiedPath;
use crate::workspace::{
    IndexContents, ReadIndex, RustFacts, UnparsedSource, WorkspaceIndex, WorkspaceIndexLimits,
    component, source_parsers,
};
use rift_analysis::PathMatcher;

#[derive(Debug)]
pub(crate) struct RevisionFiles;

/// Reads one committed file's bytes under the per-file byte bound it is handed; `None`
/// leaves the file out.
type CommittedBytes<'read> =
    dyn FnMut(&TreeFile, usize) -> Result<Option<Vec<u8>>, RiftError> + 'read;

/// Whether a build reads the listed path as one of its sources.
type PathSelection<'read> = dyn Fn(&str) -> bool + 'read;

type TreeLookup<'read> = dyn Fn(&str) -> Option<TreeFile> + 'read;

/// How a build that lists only a part of a tree reads its other files and folders.
type TreeReads<'read> = (
    &'read TreeLookup<'read>,
    &'read rift_analysis::FolderNames<'read>,
);

/// Paths to read from the selected tree. A true value marks a package entry
/// candidate, including one requested by another manifest as well.
pub(crate) type SelectedBuildPaths = BTreeMap<rift_protocol::read::ProjectPath, bool>;

/// What a Git tree states of the paths the build manifests request. A path without a state
/// is unknown.
pub(crate) type BuildPathStates<'read> = dyn Fn(
        &SelectedBuildPaths,
    ) -> BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>>
    + 'read;

pub(crate) const SEED_BATCH_FILES: usize = 32;

/// Files one batch reads before several workers parse them. After a batch the workers are free
/// for other reads, and the build asks whether it stops.
const PARSE_BATCH_FILES: usize = 32;

/// What ends a build of committed files: the signal asked on the calling thread, and the one
/// asked on many.
pub type BuildSignals<'a> = (&'a dyn Fn() -> bool, &'a (dyn Fn() -> bool + Sync));

mod generations;

pub use generations::{HistoryFill, HistoryFillWait};

impl WorkspaceIndex {
    /// Saves provider facts at the default branch tip and for blobs changed in its
    /// recent first-parent history. Git objects are read without a checkout. `files` grows
    /// by each selection of committed files the seed reads, and advances as each batch of
    /// them is written.
    ///
    /// # Errors
    /// Returns an error for unreadable Git objects, refused bounds, or a failed index write.
    pub fn seed_repository_syntax(
        &self,
        visibility: &SourceVisibility,
        (commits_max, policy): (usize, &str),
        cache: &crate::WorkspaceContentCache,
        (files_written, cancelled): (&crate::FileProgress, &(dyn Fn() -> bool + Sync)),
    ) -> Result<(), RiftError> {
        crate::repository_generation::complete(self.syntax_in_turns(
            visibility,
            (commits_max, policy),
            cache,
            (files_written, cancelled),
            None,
        ))
    }

    /// Releases the collection turn between syntax batches. The same worker
    /// driver as for commit imports runs each batch on the shared CPU pool.
    ///
    /// # Errors
    /// As [`Self::seed_repository_syntax`].
    pub async fn syntax_in_turns(
        &self,
        visibility: &SourceVisibility,
        (commits_max, policy): (usize, &str),
        cache: &crate::WorkspaceContentCache,
        (files_written, cancelled): (&crate::FileProgress, &(dyn Fn() -> bool + Sync)),
        capacity: Option<&std::sync::Arc<dyn crate::repository_generation::WorkCapacity>>,
    ) -> Result<(), RiftError> {
        use crate::repository_generation::compute;

        if !cache.has_repository() {
            files_written.skip(crate::WriteStep::Syntax);
            return Ok(());
        }
        let Some(head) = Repository::open(self.root())?.default_branch_head()? else {
            files_written.skip(crate::WriteStep::Syntax);
            return Ok(());
        };
        // The seed depends on the default branch tip, its window, the derivation policy and
        // the files the source policy admits, never on the checkout: one that finished for
        // them leaves nothing to write for another checkout, a linked worktree among them.
        let head_commit = head.commit_id();
        let selection = crate::repository_generation::commit_selection(visibility);
        let seeded = serde_json::json!([policy, &*selection]).to_string();
        if cache.syntax_seeded(&head_commit, commits_max, &seeded) {
            files_written.skip(crate::WriteStep::Syntax);
            return Ok(());
        }
        let (paths, baseline, window) = compute(capacity, || {
            let repository = Repository::open(self.root())?;
            let paths = RevisionPaths::build(self.root(), visibility)?;
            let baseline = repository.tree_files(&head, &|path| paths.includes(path))?;
            let window = repository.first_parent_window(&head, commits_max)?;
            Ok((paths, baseline, window))
        })
        .await?;
        let seed = async |files: Vec<TreeFile>| -> Result<(), RiftError> {
            let files = compute(capacity, || {
                Ok(files
                    .into_iter()
                    .filter(|file| !self.takes_committed_blob_from_base(file.path(), file.blob()))
                    .collect::<Vec<_>>())
            })
            .await?;
            files_written.grow(crate::WriteStep::Syntax, files.len());
            let mut workspace_bytes = 0;
            let mut previous_files = 0;
            for batch in files.chunks(SEED_BATCH_FILES) {
                tokio::task::yield_now().await;
                let contents = compute(capacity, || {
                    self.syntax_batch(
                        batch,
                        cache,
                        cancelled,
                        (&mut workspace_bytes, previous_files),
                    )
                })
                .await?;
                // Pending cache writes hold weak references to the batch's syntax.
                // Keep it alive until the writer has encoded its facts.
                cache.flush_repository()?;
                previous_files += contents.held_count();
                files_written.advance(crate::WriteStep::Syntax, batch.len());
            }
            Ok(())
        };
        seed(baseline).await?;
        for pair in window.windows(2) {
            tokio::task::yield_now().await;
            let older = compute(capacity, || {
                let repository = Repository::open(self.root())?;
                let delta = repository.changed_blobs(
                    Some(pair[1].revision()),
                    pair[0].revision(),
                    &|path| paths.includes(path),
                )?;
                Ok(delta
                    .blobs()
                    .iter()
                    .filter_map(|change| change.old_blob())
                    .cloned()
                    .collect::<Vec<_>>())
            })
            .await?;
            seed(older).await?;
        }
        cache.flush_repository()?;
        cache.mark_syntax_seeded(&head_commit, commits_max, &seeded)
    }

    fn syntax_batch(
        &self,
        files: &[TreeFile],
        cache: &crate::WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
        (workspace_bytes, previous_files): (&mut usize, usize),
    ) -> Result<IndexContents, RiftError> {
        let language = self.language_policy();
        let bounds = self.limits();
        let repository = Repository::open(self.root())?;
        let mut batch = IndexContents::default();
        for file in files {
            if cancelled() {
                return errors::index::workspace_cancelled().fail();
            }
            let path = Path::new(file.path());
            if language.excludes_lockfile(path)
                || !matches!(language.classifies(path)?, Some(ClassifiedPath::Source(_)))
            {
                continue;
            }
            let source = read_revision_file(
                &mut batch,
                (workspace_bytes, previous_files),
                file,
                language,
                bounds,
                (cache, true),
                &mut |file, limit| repository.blob_bytes(file, limit).map(Some),
            )?;
            batch.hold_unparsed_sources(source.into_iter().collect(), bounds, cache, cancelled)?;
        }
        Ok(batch)
    }

    /// Builds read index over one committed tree.
    ///
    /// Hard floor and source policy apply to every path. Registered providers add
    /// syntax facts; every accepted UTF-8 file also enters baseline content catalog.
    ///
    /// # Errors
    ///
    /// Returns `RiftError` for invalid paths, bounds, history reads, or syntax.
    pub fn at_revision(
        repository: &Repository,
        revision: &ResolvedRevision,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_languages(
            repository,
            revision,
            limits,
            visibility,
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )
    }

    /// Builds one committed-tree index with configured language entries.
    ///
    /// A committed file the index leaves out is absent from the index, as it is under
    /// the workspace scan: a blob past the per-file byte bound, bytes outside the source encoding,
    /// or a syntax tree the provider refuses under one of its bounds. The index's
    /// warnings name each refused syntax tree.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid paths, configuration,
    /// bounds, history reads, or syntax.
    pub fn at_revision_with_languages(
        repository: &Repository,
        revision: &ResolvedRevision,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &rift_core::TextFileInclusion,
        languages: &rift_core::LanguageFileSelections,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_selection(
            repository,
            revision,
            limits,
            visibility,
            text_inclusion,
            languages,
            &|_| true,
        )
    }

    /// Builds one committed-tree index over the paths `selection` keeps.
    ///
    /// The visible-path policy applies first, so a selection can only narrow
    /// what the revision read would otherwise hold. A caller that already
    /// knows which paths it will read - a comparison of two revisions, which
    /// reads the changed ones alone - passes them here instead of paying for
    /// the whole tree.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid paths, configuration,
    /// bounds, history reads, or syntax.
    pub fn at_revision_with_selection(
        repository: &Repository,
        revision: &ResolvedRevision,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        text_inclusion: &rift_core::TextFileInclusion,
        languages: &rift_core::LanguageFileSelections,
        selection: &dyn Fn(&str) -> bool,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_blob_reader(
            repository,
            revision,
            limits,
            visibility,
            (text_inclusion, languages),
            selection,
            &mut |file, bytes_max| repository.blob_bytes(file, bytes_max).map(Some),
        )
    }

    /// Builds one committed-tree index over the paths `selection` keeps, reading
    /// each file's bytes through `read`, which is handed the per-file byte bound.
    ///
    /// `read` answering `None` leaves the file out with no warning; a blob past
    /// the byte bound is left out the way [`Self::at_revision_with_selection`]
    /// leaves it out. A comparison against the working tree reads the base
    /// side's files in the working form this way.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid paths, configuration,
    /// bounds, history reads, or syntax.
    pub fn at_revision_with_blob_reader(
        repository: &Repository,
        revision: &ResolvedRevision,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        selection: &dyn Fn(&str) -> bool,
        read: &mut CommittedBytes<'_>,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_owner(
            (repository, rift_protocol::identity::SymbolNamespace::Local),
            revision,
            limits,
            visibility,
            (text_inclusion, languages),
            selection,
            read,
        )
    }

    /// Builds a committed-tree index under one fixed local owner.
    ///
    /// # Errors
    /// Returns [`RiftError`] for invalid owner, paths, configuration, bounds, or history reads.
    pub fn at_revision_with_owner(
        (repository, owner): (&Repository, rift_protocol::identity::SymbolNamespace),
        revision: &ResolvedRevision,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
        (text_inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        selection: &dyn Fn(&str) -> bool,
        read: &mut CommittedBytes<'_>,
    ) -> Result<Self, RiftError> {
        Self::at_revision_with_owner_and_cache(
            (repository, owner),
            &rift_history::GitSourceState::Commit(revision.clone()),
            limits,
            &RevisionPaths::build(repository.root(), visibility)?,
            (text_inclusion, languages),
            selection,
            read,
            (
                crate::WorkspaceContentCache::default(),
                crate::SnapshotDocumentation::Collected,
            ),
            (&|| false, &|| false),
            &|_| Ok(()),
        )
    }

    /// Builds the tree one Git source state holds - a commit, or the index's unconflicted
    /// entries - using an existing content cache. Each file is named by the blob its entry
    /// records, so no file content is hashed to identify it. The index holds the
    /// documentation `documentation` names. Expanding sparse directories charges
    /// the caller's listing reservation before retaining each entry.
    ///
    /// # Errors
    /// Returns an error for invalid owner, paths, configuration, bounds, or Git objects.
    #[expect(
        clippy::too_many_arguments,
        reason = "One revision selection and its admission policy"
    )]
    pub fn at_revision_with_owner_and_cache(
        (repository, owner): (&Repository, rift_protocol::identity::SymbolNamespace),
        state: &rift_history::GitSourceState,
        limits: WorkspaceIndexLimits,
        visible: &RevisionPaths,
        (text_inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        selection: &dyn Fn(&str) -> bool,
        read: &mut CommittedBytes<'_>,
        (cache, documentation): (crate::WorkspaceContentCache, crate::SnapshotDocumentation),
        signals: BuildSignals<'_>,
        listing: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<Self, RiftError> {
        refuse_cancelled(signals.0)?;
        let selected = Repository::open(repository.root())?.select_source(state.clone(), None)?;
        let listed = list_revision(&selected, visible, signals.0, listing)?;
        Self::from_git_files(
            (selected.repository(), owner),
            // The listing holds every file the policy keeps. No other file is looked up, so a
            // manifest or a module it leaves out is neither read nor answered.
            (&listed, None, None, false),
            limits,
            (text_inclusion, languages),
            (selection, signals),
            read,
            (cache, documentation),
        )
    }

    /// Build the complete selected tree. A worker borrowing a turn returns
    /// after one file. Only the captured blob ids and the files already held
    /// cross turns, never the worker's Git handle.
    ///
    /// # Errors
    /// Returns a selection, source, analysis or cancellation error.
    pub async fn revision_in_turns(
        (root, owner): (&Path, rift_protocol::identity::SymbolNamespace),
        (state, visible): (rift_history::GitSourceState, &RevisionPaths),
        limits: WorkspaceIndexLimits,
        (inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        (cache, documentation): (crate::WorkspaceContentCache, crate::SnapshotDocumentation),
        (cancelled, file_read): (&(impl Fn() -> bool + Sync), &(impl Fn() + Sync)),
        (listing, borrowed): (
            &(impl Fn(usize) -> Result<(), RiftError> + Sync),
            &(impl Fn() -> bool + Sync),
        ),
    ) -> Result<Self, RiftError> {
        super::workspace::validate_project_owner(&owner)?;
        refuse_cancelled(cancelled)?;
        // Git lists both the index and a commit in path order, once per path.
        let listed = {
            let selected = Repository::open(root)?.select_source(state, None)?;
            list_revision(&selected, visible, cancelled, listing)?
        };
        let language = std::sync::Arc::new(crate::WorkspaceLanguagePolicy::build(
            root, languages, inclusion,
        )?);
        let selected = selected_paths(&listed, &|_| true)?;
        let mut start = 0;
        let mut contents = IndexContents::default();
        let mut bytes = 0;
        while start < listed.len() {
            let loan = borrowed();
            let end = if loan { start + 1 } else { listed.len() };
            {
                let repository = Repository::open(root)?;
                hold_revision_files(
                    &mut contents,
                    &mut bytes,
                    listed[start..end].iter().cloned(),
                    (&language, limits, &cache),
                    &mut |file, limit| {
                        let bytes = repository.blob_bytes(file, limit)?;
                        file_read();
                        Ok(Some(bytes))
                    },
                    (cancelled, cancelled),
                )?;
            }
            start = end;
            if loan {
                tokio::task::yield_now().await;
            }
        }
        refuse_cancelled(cancelled)?;
        // The entire visible inventory is already held. Validate the same
        // module requests as a partial read, with no second file pass.
        let inventory = listed
            .iter()
            .map(|file| (file.path(), file))
            .collect::<BTreeMap<_, _>>();
        contents.module_source_paths(
            &owner,
            limits,
            (
                &|path| !cancelled() && inventory.contains_key(path),
                &|folder| refuse_cancelled(cancelled).map(|()| listed_names(&inventory, folder)),
            ),
            &selected,
        )?;
        refuse_cancelled(cancelled)?;
        Self::from_parts_cancellable(
            (root.to_owned(), owner),
            contents,
            revision_composition()?,
            limits,
            language,
            inclusion.clone(),
            (
                cache,
                crate::workspace::IndexLineage::detached(),
                crate::workspace::ReadProof::default(),
            ),
            (None, documentation, cancelled),
        )
    }

    /// Builds one selected Git index or commit through the shared source selection.
    ///
    /// The first signal is asked on the calling thread, before each file, so a caller can also
    /// pause there. The second is asked by workers during parsing and after the last file.
    ///
    /// # Errors
    /// Refuses incomplete inventories, invalid paths, configuration or analysis bounds, and a
    /// build that either signal cancelled.
    pub fn at_source_selection(
        selected: &rift_history::GitSourceSelection,
        limits: WorkspaceIndexLimits,
        (listed, visibility): (&[TreeFile], &SourceVisibility),
        (text_inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        cache: crate::WorkspaceContentCache,
        selection: &dyn Fn(&str) -> bool,
        signals: BuildSignals<'_>,
    ) -> Result<Self, RiftError> {
        let repository = selected.repository();
        let visible = RevisionPaths::build(repository.root(), visibility)?;
        Self::from_git_files(
            (repository, rift_protocol::identity::SymbolNamespace::Local),
            (
                listed,
                Some((
                    &|path| {
                        visible
                            .includes(path)
                            .then(|| selected.entry(path).ok().flatten())
                            .flatten()
                    },
                    &|folder| selected.folder_names(folder),
                )),
                Some(&|paths| selected_path_states(selected, paths)),
                true,
            ),
            limits,
            (text_inclusion, languages),
            (selection, signals),
            &mut |file, limit| repository.blob_bytes(file, limit).map(Some),
            (cache, crate::SnapshotDocumentation::Collected),
        )
    }

    fn from_git_files(
        (repository, owner): (&Repository, rift_protocol::identity::SymbolNamespace),
        (listed, tree, states, partial): (
            &[TreeFile],
            Option<TreeReads<'_>>,
            Option<&BuildPathStates<'_>>,
            bool,
        ),
        limits: WorkspaceIndexLimits,
        (text_inclusion, languages): (
            &rift_core::TextFileInclusion,
            &rift_core::LanguageFileSelections,
        ),
        (selection, (cancelled, ended)): (&PathSelection<'_>, BuildSignals<'_>),
        read: &mut CommittedBytes<'_>,
        (cache, documentation): (crate::WorkspaceContentCache, crate::SnapshotDocumentation),
    ) -> Result<Self, RiftError> {
        super::workspace::validate_project_owner(&owner)?;
        let root = repository.root().to_path_buf();
        let composition = revision_composition()?;
        let language = std::sync::Arc::new(crate::WorkspaceLanguagePolicy::build(
            &root,
            languages,
            text_inclusion,
        )?);

        let inventory = listed
            .iter()
            .map(|file| (file.path(), file))
            .collect::<std::collections::BTreeMap<_, _>>();
        let selected = selected_paths(listed, selection)?;
        let selected_names = selected
            .iter()
            .map(ProjectPath::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        let partial = partial || selected.len() < inventory.len();
        let lookup = |path: &str| {
            inventory
                .get(path)
                .map(|file| (*file).clone())
                .or_else(|| tree.and_then(|(lookup, _)| lookup(path)))
        };
        let names = |folder: &str| match tree {
            Some((_, names)) => names(folder),
            None => Ok(listed_names(&inventory, folder)),
        };
        let mut pending = selected_names
            .iter()
            .filter_map(|path| lookup(path))
            .collect::<Vec<_>>();
        let context = module_context(&selected_names);
        pending.extend(context.iter().filter_map(|path| lookup(path)));
        let mut attempted = std::collections::BTreeSet::new();
        let mut catalog_bytes = 0_usize;
        let mut contents = IndexContents::default();
        loop {
            let files = pending
                .drain(..)
                .filter(|file| attempted.insert(file.path().to_owned()));
            hold_revision_files(
                &mut contents,
                &mut catalog_bytes,
                files,
                (language.as_ref(), limits, &cache),
                &mut |file, bytes_max| {
                    if selected_names.contains(file.path()) {
                        read(file, bytes_max)
                    } else {
                        repository.blob_bytes(file, bytes_max).map(Some)
                    }
                },
                (cancelled, ended),
            )?;
            refuse_cancelled(cancelled)?;
            let requested = contents.module_source_paths(
                &owner,
                limits,
                // The walk asks for one path or folder after another on this thread, so a
                // caller that pauses its build pauses here too.
                (&|path| !cancelled() && lookup(path).is_some(), &|folder| {
                    refuse_cancelled(cancelled).and_then(|()| names(folder))
                }),
                &selected,
            )?;
            pending.extend(requested.iter().filter_map(|path| {
                (!attempted.contains(path.as_str()))
                    .then(|| lookup(path.as_str()))
                    .flatten()
            }));
            if pending.is_empty() {
                break;
            }
        }
        refuse_cancelled(cancelled)?;
        if let Some(states) = states {
            contents.capture_committed_build_paths(&root, limits, &cache, states)?;
        }
        // Resolver context establishes the selected declarations; comparison filters its rows.
        contents.set_partial(partial);
        Self::from_parts_cancellable(
            (root, owner),
            contents,
            composition,
            limits,
            language,
            text_inclusion.clone(),
            (
                cache,
                crate::workspace::IndexLineage::detached(),
                crate::workspace::ReadProof::default(),
            ),
            (None, documentation, ended),
        )
    }
}

fn list_revision(
    selected: &GitSourceSelection,
    visible: &RevisionPaths,
    cancelled: &dyn Fn() -> bool,
    listing: &dyn Fn(usize) -> Result<(), RiftError>,
) -> Result<Vec<TreeFile>, RiftError> {
    let (listed, _) = selected.inventory_with(&|path| visible.includes(path), &|bytes| {
        refuse_cancelled(cancelled)?;
        if bytes > 0 {
            listing(bytes)?;
        }
        Ok(())
    })?;
    Ok(listed)
}

/// Ends a build its caller cancelled. A caller that gives way to other work pauses inside
/// `cancelled`.
fn refuse_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), RiftError> {
    if cancelled() {
        errors::index::workspace_cancelled().fail()
    } else {
        Ok(())
    }
}

/// The paths of the `listed` files that `selection` admits.
fn selected_paths(
    listed: &[TreeFile],
    selection: &dyn Fn(&str) -> bool,
) -> Result<BTreeSet<ProjectPath>, RiftError> {
    listed
        .iter()
        .filter(|file| selection(file.path()))
        .map(|file| {
            ProjectPath::new(file.path().to_owned()).map_err(|error| {
                errors::index::workspace_invalid_path()
                    .path(PathBuf::from(file.path()))
                    .cause(error)
                    .error()
            })
        })
        .collect()
}

/// Names of the files and folders that `listed` holds directly in `folder`.
fn listed_names(listed: &BTreeMap<&str, &TreeFile>, folder: &str) -> Vec<String> {
    let prefix = format!("{folder}/");
    let mut names = listed
        .range(prefix.as_str()..)
        .map_while(|(path, _)| path.strip_prefix(&prefix)?.split('/').next())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    names.dedup();
    names
}

/// The files above the `selected` ones that module placement reads, each named once.
fn module_context(selected: &BTreeSet<&str>) -> BTreeSet<String> {
    let paths = selected.iter();
    paths
        .flat_map(|path| rift_analysis::module_context_paths(path))
        .collect()
}

/// What `selected` states of `paths`.
///
/// Package entries belong to this tree alone, including missing folders.
/// For Python import roots a missing folder may still be a build output.
pub(crate) fn selected_path_states(
    selected: &GitSourceSelection,
    paths: &SelectedBuildPaths,
) -> BTreeMap<rift_protocol::read::ProjectPath, Option<rift_analysis::ArchiveMemberKind>> {
    let holds_folder = |path: &str| {
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        matches!(selected.path_state(folder), Ok(PathState::Directory))
    };
    let mut states = BTreeMap::new();
    for (path, &entry) in paths {
        let found = if entry {
            selected.package_path_state(&path.0)
        } else {
            selected.path_state(&path.0)
        };
        let state = match found {
            Ok(PathState::File) => Some(rift_analysis::ArchiveMemberKind::File),
            Ok(PathState::Directory) => Some(rift_analysis::ArchiveMemberKind::Directory),
            Ok(PathState::Absent) if entry || holds_folder(&path.0) => None,
            Ok(PathState::Absent) | Err(_) => continue,
        };
        states.insert(path.clone(), state);
    }
    states
}

/// The committed paths one revision read may hold: the hard floor every
/// workspace applies, then the workspace's `[source]` policy.
///
/// One predicate owns both rules, so a caller that lists changed paths
/// before the index is built screens them the way the build itself would.
#[derive(Debug)]
pub struct RevisionPaths {
    root: PathBuf,
    submodule: Option<String>,
    matcher: PathMatcher,
}

impl RevisionPaths {
    /// Compiles the visible-path policy for the revision reads of one
    /// workspace root.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an invalid `[source]` pattern.
    pub fn build(root: &Path, visibility: &SourceVisibility) -> Result<Self, RiftError> {
        Ok(Self {
            root: root.to_path_buf(),
            submodule: None,
            matcher: PathMatcher::build_with_force_include(
                visibility.pattern_root(root),
                visibility.include(),
                visibility.exclude(),
                visibility.force_include(),
            )?,
        })
    }

    /// The same policy for the files of the child checkout at `submodule`, whose paths
    /// are relative to the child and checked at their path below the workspace root.
    ///
    /// # Errors
    /// Refuses a child below a hard-floor directory or outside the `[source]` policy.
    pub fn below(mut self, submodule: &str) -> Result<Self, RiftError> {
        if floored(submodule)
            || !self
                .matcher
                .may_include_descendant(&self.root.join(submodule))
        {
            return errors::server::read_source_unavailable()
                .path(rift_core::excerpt(submodule))
                .fail();
        }
        self.submodule = Some(submodule.to_owned());
        Ok(self)
    }

    /// Whether one committed path is visible: no component of its workspace-relative
    /// path is a hard-floor directory - `.git`, `.rift`, and `target` are never indexed -
    /// and the `[source]` policy keeps it.
    #[must_use]
    pub fn includes(&self, path: &str) -> bool {
        let path = self
            .submodule
            .as_ref()
            .map_or_else(|| path.to_owned(), |child| format!("{child}/{path}"));
        !floored(&path) && self.matcher.includes(&self.root.join(path))
    }
}

/// Whether any component of a workspace-relative path is a hard-floor directory.
fn floored(path: &str) -> bool {
    path.split('/')
        .any(|component| rift_core::is_ignored_workspace_name(component.as_ref()))
}

/// The number of directories above a workspace-relative file path - the
/// depth the directory walk would have descended to reach it.
fn directory_depth(path: &str) -> usize {
    path.matches('/').count()
}

/// The revision read recipe: the history source resolver supplies committed
/// bytes to the same syntax and index steps the workspace scan uses.
pub(crate) fn revision_composition() -> Result<ProviderComposition, RiftError> {
    let source = component::<(), RevisionFiles>("git-history-source")?;
    let syntax = component::<RevisionFiles, RustFacts>("rust-tree-sitter")?;
    let index = component::<RustFacts, ReadIndex>("memory-index")?;
    let mut builder = CompositionBuilder::new(
        CompositionId::new("rust-revision-read")
            .map_err(|source| errors::index::workspace_composition().cause(source).error())?,
    );
    let files = builder.source("history", &source);
    let facts = builder.then(files, "syntax", &syntax);
    let reads = builder.then(facts, "index", &index);
    builder
        .output(reads)
        .build()
        .map_err(|source| errors::index::workspace_composition().cause(source).error())
}

/// Whether the repository content table holds the syntax facts of the source file at
/// `path` under `identity`: a seed writes the facts the table lacks, so a blob it holds
/// under this analyzer, these limits and this language is neither parsed nor stored again.
fn stored_facts(
    cache: &crate::WorkspaceContentCache,
    (context_path, project_path): (&Path, &ProjectPath),
    identity: rift_core::FileIdentity,
    class: ClassifiedPath,
    limits: WorkspaceIndexLimits,
) -> bool {
    let ClassifiedPath::Source(provider) = class else {
        return false;
    };
    cache.holds_syntax(
        &FileKey::captured(context_path, identity),
        (
            limits.syntax(),
            rift_syntax::syntax_cache_path_mode(provider.language(), project_path),
        ),
        provider,
    )
}

/// Holds `files` as reading and parsing one after another does. The Git objects are read here,
/// for a repository belongs to its thread; the source files are parsed in batches where the
/// build runs on a pool that has workers to spare.
pub(crate) fn hold_revision_files(
    contents: &mut IndexContents,
    catalog_bytes: &mut usize,
    files: impl Iterator<Item = TreeFile>,
    (language, limits, cache): (
        &crate::WorkspaceLanguagePolicy,
        WorkspaceIndexLimits,
        &crate::WorkspaceContentCache,
    ),
    read: &mut CommittedBytes<'_>,
    (cancelled, ended): BuildSignals<'_>,
) -> Result<(), RiftError> {
    let batch_files = if source_parsers() > 1 {
        PARSE_BATCH_FILES
    } else {
        1
    };
    let mut unparsed = Vec::new();
    for file in files {
        refuse_cancelled(cancelled)?;
        let held = read_revision_file(
            contents,
            (catalog_bytes, unparsed.len()),
            &file,
            language,
            limits,
            (cache, false),
            read,
        );
        match held {
            Ok(source) => unparsed.extend(source),
            Err(error) => {
                // A file before this one that does not parse fails the build first.
                contents.hold_unparsed_sources(unparsed, limits, cache, ended)?;
                return Err(error);
            }
        }
        // A source file refused by its parser can leave its place under the limit free, so
        // the limit is asked of parsed files.
        let is_full = contents.held_count().saturating_add(unparsed.len()) >= limits.files_max();
        if unparsed.len() >= batch_files || is_full {
            contents.hold_unparsed_sources(std::mem::take(&mut unparsed), limits, cache, ended)?;
        }
    }
    contents.hold_unparsed_sources(unparsed, limits, cache, ended)
}

/// Refuses the file at `path` when the `held_count` files held before it reach the limit.
pub(crate) fn refuse_beyond_files(
    path: &Path,
    held_count: usize,
    limits: WorkspaceIndexLimits,
) -> Result<(), RiftError> {
    if held_count < limits.files_max() {
        return Ok(());
    }
    errors::index::workspace_too_many_files()
        .path(path)
        .field(SOURCE_FILES_FIELD)
        .observed(held_count.saturating_add(1))
        .maximum(limits.files_max())
        .fail()
}

/// Reads one committed file and holds it, unless it is a source file: that one is the
/// caller's to parse and hold.
fn read_revision_file(
    contents: &mut IndexContents,
    (catalog_bytes, previous_files): (&mut usize, usize),
    tree_file: &TreeFile,
    language: &crate::WorkspaceLanguagePolicy,
    limits: WorkspaceIndexLimits,
    (cache, skip_stored): (&crate::WorkspaceContentCache, bool),
    read: &mut CommittedBytes<'_>,
) -> Result<Option<UnparsedSource>, RiftError> {
    let context_path = PathBuf::from(tree_file.path());
    if directory_depth(tree_file.path()) > limits.directory_depth_max() {
        return errors::index::workspace_too_deep()
            .path(&context_path)
            .field("source.directory_depth")
            .observed(directory_depth(tree_file.path()))
            .maximum(limits.directory_depth_max())
            .fail();
    }
    let bytes = match read(tree_file, limits.file_bytes_max()) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.slug() == rift_error::errors::history::blob_too_large::SLUG => {
            contents.leave_out(crate::WorkspaceIndexWarning::FileTooLarge {
                path: ProjectPath::new(tree_file.path().to_owned())?,
                error: std::sync::Arc::new(error),
            });
            return Ok(None);
        }
        Err(error) => return error.fail(),
    };
    if bytes.contains(&0) {
        contents.leave_out(crate::WorkspaceIndexWarning::BinarySource(
            ProjectPath::new(tree_file.path().to_owned())?,
        ));
        return Ok(None);
    }
    let Some(class) = language.classifies(&context_path)?.or_else(|| {
        (tree_file.path() == "Cargo.toml" || tree_file.path().ends_with("/Cargo.toml"))
            .then_some(ClassifiedPath::Text)
    }) else {
        return Ok(None);
    };
    if language.excludes_lockfile(&context_path) {
        return Ok(None);
    }
    let project_path = ProjectPath::new(tree_file.path().to_owned()).map_err(|error| {
        errors::index::workspace_invalid_path()
            .path(&context_path)
            .cause(error)
            .error()
    })?;
    let identity = rift_core::FileIdentity::Blob {
        id: tree_file.blob(),
        length: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
    };
    if skip_stored
        && stored_facts(
            cache,
            (&context_path, &project_path),
            identity,
            class,
            limits,
        )
    {
        return Ok(None);
    }
    let held_count = previous_files.saturating_add(contents.held_count());
    refuse_beyond_files(&context_path, held_count, limits)?;
    let text_file = match super::workspace::included_text_file(
        project_path,
        bytes,
        &context_path,
        limits,
        catalog_bytes,
        (identity, tree_file.executable()),
    ) {
        Ok(text) => text,
        Err(error) if error.slug() == errors::index::workspace_invalid_source::SLUG => {
            contents.leave_out(crate::WorkspaceIndexWarning::InvalidUtf8Source {
                path: ProjectPath::new(tree_file.path().to_owned())?,
                error: std::sync::Arc::new(error),
            });
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match class {
        ClassifiedPath::Source(provider) => Ok(Some((text_file, context_path, provider))),
        ClassifiedPath::Text => {
            contents.hold_text_file(text_file);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_history::fixture::{commit_all, init};
    use std::fs;
    use std::path::Path;

    #[test]
    fn python_workspace_and_revision_decode_but_keep_the_original_blob()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        let raw = b"# coding: latin-1\n# caf\xe9\ndef read_value():\n    return 1\n";
        fs::write(root.join("sample.py"), raw)?;
        fs::write(root.join("bad.py"), b"\xef\xbb\xbf# coding: latin-1\n")?;
        commit_all(root, "Python sources");
        let repository = Repository::open(root)?;
        let revision = repository.resolve("HEAD")?;
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let saved = WorkspaceIndex::build(
            root,
            limits,
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let commit = WorkspaceIndex::at_revision(&repository, &revision, limits, &visibility)?;
        let path = ProjectPath::new("sample.py")?;
        for index in [&saved, &commit] {
            let file = index.file(&path).ok_or("missing decoded module")?;
            assert!(file.source().contains("café"));
            assert_eq!(file.source().len(), raw.len() + 1);
            assert!(index.file(&ProjectPath::new("bad.py")?).is_none());
        }
        let hash = rift_history::fixture::hash_object(root, "sample.py");
        let mut bytes = [0_u8; 20];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16)?;
        }
        let identity = rift_core::FileIdentity::Blob {
            id: rift_core::GitBlobId::from_bytes(bytes),
            length: raw.len() as u64,
        };
        assert_eq!(
            commit
                .file_key(&path)
                .and_then(rift_core::FileKey::capture_identity),
            Some(identity)
        );
        Ok(())
    }

    /// A seed that finished for a branch tip, window and policy leaves the next one nothing
    /// to write, whichever index runs it; another policy seeds again.
    #[test]
    fn a_finished_seed_is_not_written_again_for_the_same_tip_window_and_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
        commit_all(root, "one");
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let cache = crate::WorkspaceContentCache::default().for_workspace(root)?;
        let files = crate::FileProgress::over(1);
        let seed = |policy: &str| {
            index.seed_repository_syntax(&visibility, (1, policy), &cache, (&files, &|| false))
        };
        let rows = || -> Result<i64, Box<dyn std::error::Error>> {
            let path = crate::WorkspaceContentCache::repository_database_path(root)?
                .ok_or("repository database")?;
            Ok(rusqlite::Connection::open(path)?.query_row(
                "SELECT count(*) FROM source_syntax WHERE inputs NOT LIKE '[\"seed\"%'",
                [],
                |row| row.get(0),
            )?)
        };
        let clear = || -> Result<(), Box<dyn std::error::Error>> {
            let path = crate::WorkspaceContentCache::repository_database_path(root)?
                .ok_or("repository database")?;
            rusqlite::Connection::open(path)?.execute(
                "DELETE FROM source_syntax WHERE inputs NOT LIKE '[\"seed\"%'",
                [],
            )?;
            Ok(())
        };
        seed("first")?;
        assert_eq!(rows()?, 1, "the seed writes the facts of the tip");
        clear()?;
        seed("first")?;
        assert_eq!(rows()?, 0, "the same tip, window and policy write nothing");
        seed("second")?;
        assert_eq!(rows()?, 1, "another policy seeds again");
        Ok(())
    }

    #[test]
    fn staged_preparation_checks_sparse_growth_before_reading_blobs()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_history::fixture::git;
        use std::cell::Cell;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::create_dir(root.join("visible"))?;
        fs::write(root.join("visible/kept.rs"), "fn kept() {}")?;
        fs::create_dir(root.join("hidden"))?;
        for name in ["amber", "beacon"] {
            fs::write(
                root.join(format!("hidden/{name}.rs")),
                format!("fn {name}() {{}}"),
            )?;
        }
        commit_all(root, "sparse files");
        git(
            root,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "visible",
            ],
        );
        let repository = Repository::open(root)?;
        let visible = RevisionPaths::build(root, &SourceVisibility::default())?;
        let charged = Cell::new(false);
        for cancel in [false, true] {
            charged.set(false);
            let built = WorkspaceIndex::at_revision_with_owner_and_cache(
                (&repository, rift_protocol::identity::SymbolNamespace::Local),
                &rift_history::GitSourceState::Index,
                WorkspaceIndexLimits::default(),
                &visible,
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                &|_| true,
                &mut |_, _| panic!("the listing must stop before reading a blob"),
                (
                    crate::WorkspaceContentCache::default(),
                    crate::SnapshotDocumentation::LeftOut,
                ),
                (&|| cancel && charged.get(), &|| false),
                &|bytes| {
                    assert!(bytes > 0);
                    assert!(!charged.replace(true), "cancel before the second entry");
                    if cancel {
                        Ok(())
                    } else {
                        errors::core::server_memory_limit().fail()
                    }
                },
            );
            let expected = if cancel {
                errors::index::workspace_cancelled::SLUG
            } else {
                errors::core::server_memory_limit::SLUG
            };
            assert_eq!(built.expect_err("listing refused").slug(), expected);
            assert!(charged.get());
        }
        Ok(())
    }

    #[test]
    fn revision_preparation_counts_files_and_observes_its_signals()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::write(root.join("a.ts"), "export function amber() {}")?;
        fs::write(root.join("b.ts"), "export function beacon() {}")?;
        commit_all(root, "two files");
        let repository = Repository::open(root)?;
        let state = rift_history::GitSourceState::Commit(repository.resolve("HEAD")?);
        let visible = RevisionPaths::build(root, &SourceVisibility::default())?;
        let read = AtomicUsize::new(0);
        let cancelled = || read.load(Ordering::Relaxed) == 1;
        let built = WorkspaceIndex::at_revision_with_owner_and_cache(
            (&repository, rift_protocol::identity::SymbolNamespace::Local),
            &state,
            WorkspaceIndexLimits::default(),
            &visible,
            (
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            ),
            &|_| true,
            &mut |file, limit| {
                let bytes = repository.blob_bytes(file, limit)?;
                read.fetch_add(1, Ordering::Relaxed);
                Ok(Some(bytes))
            },
            (
                crate::WorkspaceContentCache::default(),
                crate::SnapshotDocumentation::LeftOut,
            ),
            (&cancelled, &cancelled),
            &|_| Ok(()),
        );
        assert_eq!(
            built.expect_err("one file cancels the build").slug(),
            errors::index::workspace_cancelled::SLUG
        );
        assert_eq!(read.load(Ordering::Relaxed), 1);
        Ok(())
    }

    /// A commit read for its symbols collects no documentation, and holds the files,
    /// declarations and edges the index with documentation holds.
    #[test]
    fn a_commit_read_without_documentation_holds_every_other_fact()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::SnapshotDocumentation;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        // Without a package no Rust use is resolved.
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"amber\"\nversion = \"0.1.0\"\n",
        )?;
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("src/lib.rs"),
            "/// Says amber.\npub fn amber() {}\npub fn caller() { amber() }\n",
        )?;
        fs::write(root.join("README.md"), "# Amber\n\nCall `amber`.\n")?;
        commit_all(root, "one");
        let repository = Repository::open(root)?;
        let state = rift_history::GitSourceState::Commit(repository.resolve("HEAD")?);
        let visible = RevisionPaths::build(repository.root(), &SourceVisibility::default())?;
        let built = |documentation: SnapshotDocumentation| {
            WorkspaceIndex::at_revision_with_owner_and_cache(
                (&repository, rift_protocol::identity::SymbolNamespace::Local),
                &state,
                WorkspaceIndexLimits::default(),
                &visible,
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                &|_| true,
                &mut |file, bytes_max| repository.blob_bytes(file, bytes_max).map(Some),
                (crate::WorkspaceContentCache::default(), documentation),
                (&|| false, &|| false),
                &|_| Ok(()),
            )
        };
        let whole = built(SnapshotDocumentation::Collected)?;
        let read = built(SnapshotDocumentation::LeftOut)?;

        assert!(!whole.documentation().index().blocks.is_empty());
        assert!(read.documentation().index().sources.is_empty());
        assert!(read.documentation().index().blocks.is_empty());
        assert_eq!(read.held_bytes(), whole.held_bytes());
        let symbols = |index: &WorkspaceIndex| -> Result<Vec<String>, RiftError> {
            let view = index.symbol_view()?;
            Ok(view
                .objects()
                .map(|(identity, _)| identity.as_str().to_owned())
                .collect())
        };
        assert!(!symbols(&read)?.is_empty());
        assert_eq!(symbols(&read)?, symbols(&whole)?);
        let uses = |index: &WorkspaceIndex| {
            let mut rows = index
                .static_uses()
                .map(|row| format!("{row:?}"))
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert!(!uses(&read).is_empty());
        assert_eq!(uses(&read), uses(&whole));
        Ok(())
    }

    #[test]
    fn default_branch_seed_restores_only_the_selected_commits()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        let file = root.join("lib.rs");
        let oldest = "pub fn amber() {}\n";
        let previous = "pub fn beacon() {}\n";
        let latest = "pub fn cobalt() {}\n";
        for (source, message) in [(oldest, "one"), (previous, "two"), (latest, "three")] {
            fs::write(&file, source)?;
            commit_all(root, message);
        }
        rift_history::fixture::git(root, &["switch", "-c", "feature"]);
        fs::write(&file, "pub fn drift() {}\n")?;
        commit_all(root, "worktree head");
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            limits,
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let cache = crate::WorkspaceContentCache::default().for_workspace(root)?;
        let files = crate::FileProgress::over(4);
        index.seed_repository_syntax(&visibility, (2, "policy"), &cache, (&files, &|| false))?;
        // The seed is one of four write steps, so finishing it moves a quarter of each file.
        assert_eq!(
            files.read(),
            (1, 4),
            "the seed writes every file it selects"
        );
        let provider =
            rift_syntax::registry::provider_for_extension("rs").ok_or("Rust provider")?;
        for (source, saved) in [(oldest, false), (previous, true), (latest, true)] {
            fs::write(root.join("probe.rs"), source)?;
            let id = rift_history::fixture::hash_object(root, "probe.rs");
            let mut bytes = [0_u8; 20];
            for (position, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&id[position * 2..position * 2 + 2], 16)?;
            }
            let identity = rift_core::FileIdentity::Blob {
                id: rift_core::GitBlobId::from_bytes(bytes),
                length: source.len() as u64,
            };
            assert_eq!(
                cache
                    .restore(
                        &rift_core::FileKey::captured(&root.join("probe.rs"), identity),
                        (
                            source,
                            rift_core::FileKey::captured(&root.join("probe.rs"), identity)
                        ),
                        (limits.syntax(), 0),
                        provider
                    )
                    .is_some(),
                saved,
                "{source}",
            );
        }
        Ok(())
    }

    fn committed_workspace() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temp dir");
        init(directory.path());
        fs::create_dir_all(directory.path().join("src")).expect("directory");
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn committed() {}\n",
        )
        .expect("source");
        fs::write(directory.path().join("README.txt"), "prose\n").expect("prose");
        commit_all(directory.path(), "introduce committed");
        directory
    }

    /// One predicate owns visibility, so a revision read keeps the paths
    /// `force_include` names exactly as the current-tree walk does.
    #[test]
    fn test_revision_paths_keep_a_force_included_path_include_never_names() {
        let directory = committed_workspace();
        let visibility = SourceVisibility::new(vec!["src/**".to_owned()], Vec::new(), true)
            .with_force_include(vec!["README.txt".to_owned()]);
        let visible = RevisionPaths::build(directory.path(), &visibility).expect("visible paths");

        assert!(visible.includes("src/lib.rs"));
        assert!(
            visible.includes("README.txt"),
            "a force_include match needs no include match at a revision either"
        );
        assert!(!visible.includes("other.txt"));
    }

    #[test]
    fn revision_paths_refuse_hard_floor_components_at_any_depth() {
        let directory = committed_workspace();
        let visible = || {
            RevisionPaths::build(directory.path(), &SourceVisibility::default())
                .expect("visible paths")
        };
        assert!(visible().includes("vendor/lib/src/lib.rs"));
        assert!(!visible().includes("src/target/lib.rs"));
        assert!(!visible().includes("src/.Rift/lib.rs"));
        for child in ["target/lib", "vendor/.git/lib", "vendor/.GIT/lib"] {
            assert!(visible().below(child).is_err(), "{child}");
        }
        let long = format!("target/{}", "a".repeat(1_000));
        let error = visible().below(&long).expect_err("a hard-floor folder");
        let shown = format!("{}...", &long[..200]);
        assert!(error.message().ends_with(&shown), "{error}");
        let child = visible().below("vendor/lib").expect("visible child");
        assert!(child.includes("src/lib.rs"));
        assert!(!child.includes("src/.rift/lib.rs"));
    }

    fn committed_module_workspace() -> tempfile::TempDir {
        let directory = committed_workspace();
        fs::write(
            directory.path().join("Cargo.toml"),
            r#"[package]
name = "fixture"
version = "1.0.0"
[lib]
path = "src/lib.rs"
"#,
        )
        .expect("captured Cargo metadata");
        fs::write(directory.path().join("src/lib.rs"), "mod from;\n")
            .expect("committed module declaration");
        fs::write(directory.path().join("src/from.rs"), "pub fn beacon() {}\n")
            .expect("selected declaration");
        commit_all(
            directory.path(),
            "capture selected declaration and module context",
        );
        directory
    }

    /// A build of one selected file asks its caller before each file of its context and in
    /// the walk over the modules too, and ends once an answer cancels it.
    #[test]
    fn a_selected_build_asks_between_the_files_of_its_context() {
        let directory = committed_module_workspace();
        let (repository, head) = open_head(directory.path());
        let selected = repository
            .select_source(rift_history::GitSourceState::Commit(head), None)
            .expect("selected commit");
        let listed = selected
            .files(&|path| path == "src/from.rs")
            .expect("one changed file");
        let build = |cancelled: &dyn Fn() -> bool| {
            WorkspaceIndex::at_source_selection(
                &selected,
                WorkspaceIndexLimits::default(),
                (&listed, &SourceVisibility::default()),
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                crate::WorkspaceContentCache::default(),
                &|path| path == "src/from.rs",
                (cancelled, &|| false),
            )
        };
        let asked = std::cell::Cell::new(0_usize);
        build(&|| {
            asked.set(asked.get() + 1);
            false
        })
        .expect("a build nobody cancels");
        let steps = asked.get();
        assert!(
            steps > 3,
            "a selected file, its context and a walk: {steps}"
        );
        for last in 1..steps {
            asked.set(0);
            let error = build(&|| {
                asked.set(asked.get() + 1);
                asked.get() > last
            })
            .expect_err("a cancelled build");
            assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        }
    }

    /// The work after the last file asks the second signal, and ends once it cancels.
    #[test]
    fn a_selected_build_ends_in_the_work_after_its_files() {
        let directory = committed_module_workspace();
        let (repository, head) = open_head(directory.path());
        let selected = repository
            .select_source(rift_history::GitSourceState::Commit(head), None)
            .expect("selected commit");
        let listed = selected.files(&|_| true).expect("every file");
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let count = std::sync::atomic::Ordering::SeqCst;
        let build = |last: usize| {
            asked.store(0, count);
            WorkspaceIndex::at_source_selection(
                &selected,
                WorkspaceIndexLimits::default(),
                (&listed, &SourceVisibility::default()),
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                crate::WorkspaceContentCache::default(),
                &|_| true,
                (&|| false, &|| asked.fetch_add(1, count) >= last),
            )
        };
        build(usize::MAX).expect("a build nobody cancels");
        let steps = asked.load(count);
        assert!(steps >= 2, "between the steps of the work: {steps}");
        for last in [0, 1] {
            let error = build(last).expect_err("a cancelled build");
            assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        }
    }

    /// The documentation of a commit asks the second signal at each file it can come from.
    #[test]
    fn a_revision_checks_cancellation_before_another_parser_reservation() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let directory = committed_module_workspace();
        fs::write(
            directory.path().join("src/from.rs"),
            format!("pub fn beacon() {{}}\n{}", " ".repeat(1 << 19)),
        )
        .expect("source");
        commit_all(directory.path(), "extend source");
        let (repository, head) = open_head(directory.path());
        let selected = repository
            .select_source(rift_history::GitSourceState::Commit(head), None)
            .expect("selected commit");
        let listed = selected.files(&|_| true).expect("every file");
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let mut cache = crate::WorkspaceContentCache::default();
        cache.syntax_memory = crate::syntax_memory::SyntaxMemory::new(1 << 30, move |_| {
            (count.fetch_add(1, Ordering::Relaxed) > 0).then(|| Box::new(()) as Box<dyn Send>)
        });
        let error = WorkspaceIndex::at_source_selection(
            &selected,
            WorkspaceIndexLimits::default(),
            (&listed, &SourceVisibility::default()),
            (
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            ),
            cache,
            &|_| true,
            (&|| false, &|| attempts.load(Ordering::Relaxed) > 0),
        )
        .expect_err("cancelled");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_documentation_of_a_commit_ends_with_its_build() {
        let directory = committed_module_workspace();
        let (repository, head) = open_head(directory.path());
        let listed = repository.tree_files(&head, &|_| true).expect("every file");
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let count = std::sync::atomic::Ordering::SeqCst;
        let questions = |documentation: crate::SnapshotDocumentation| {
            asked.store(0, count);
            WorkspaceIndex::from_git_files(
                (&repository, rift_protocol::identity::SymbolNamespace::Local),
                (&listed, None, None, false),
                WorkspaceIndexLimits::default(),
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                (
                    &|_| true,
                    (&|| false, &|| {
                        asked.fetch_add(1, count);
                        false
                    }),
                ),
                &mut |file, bytes_max| repository.blob_bytes(file, bytes_max).map(Some),
                (crate::WorkspaceContentCache::default(), documentation),
            )
            .expect("a build nobody cancels");
            asked.load(count)
        };
        let without = questions(crate::SnapshotDocumentation::LeftOut);
        let with = questions(crate::SnapshotDocumentation::Collected);
        assert!(listed.len() >= 3, "{listed:?}");
        assert!(with >= without + listed.len(), "{with} after {without}");
    }

    /// Runs `build` on a pool where a build parses two files at once.
    fn on_workers<Output: Send>(build: impl FnOnce() -> Output + Send) -> Output {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build();
        pool.expect("worker pool").install(|| {
            assert_eq!(source_parsers(), 2);
            build()
        })
    }

    /// Two batches of source files, with one past a syntax bound and one that is no text.
    fn committed_batches() -> tempfile::TempDir {
        let directory = committed_workspace();
        let source = |name: String, text: &[u8]| {
            fs::write(directory.path().join("src").join(name), text).expect("source");
        };
        for number in 0..2 * PARSE_BATCH_FILES {
            let text = format!("pub fn beacon{number}() {{}}\n");
            source(format!("f{number:02}.rs"), text.as_bytes());
        }
        let deep = format!(
            "pub fn deep() {{ {}1{}; }}\n",
            "(".repeat(600),
            ")".repeat(600)
        );
        source("f07_deep.rs".to_owned(), deep.as_bytes());
        source("f08_bytes.rs".to_owned(), &[0xff, 0xfe]);
        commit_all(directory.path(), "commit two batches of sources");
        directory
    }

    #[test]
    fn a_commit_parsed_by_several_workers_holds_what_one_thread_holds() {
        let directory = committed_batches();
        let build = |limits| {
            let index = revision_index(directory.path(), limits, &SourceVisibility::default());
            let index = index.map_err(|error| error.to_string())?;
            let files = index
                .files()
                .map(|file| format!("{} {:?}", file.path(), file.syntax().symbols()));
            let texts = index.text_files().map(|file| file.path().clone());
            let warnings = format!("{:?}", index.warnings());
            Ok::<_, String>((
                files.collect::<Vec<_>>(),
                texts.collect::<Vec<_>>(),
                warnings,
            ))
        };
        let limits = WorkspaceIndexLimits::default();
        let one = build(limits).expect("a build on one thread");
        let held = one.1.len();
        assert!(one.0.iter().any(|file| file.contains("f07_deep.rs")));
        assert!(!one.2.contains("f07_deep.rs") && one.2.contains("f08_bytes.rs"));
        assert_eq!(on_workers(|| build(limits)), Ok(one));
        for (files_max, is_built) in [(held, true), (held - 1, false)] {
            let limits = WorkspaceIndexLimits::new(files_max, 4096, 1 << 20, 8).expect("limits");
            let one = build(limits);
            assert_eq!(one.is_ok(), is_built, "{one:?}");
            assert_eq!(on_workers(|| build(limits)), one);
        }
    }

    #[test]
    fn a_build_on_several_workers_ends_once_it_is_cancelled() {
        let directory = committed_batches();
        // How often the build asked, and the failure it ended with.
        let build = |last: usize| {
            let (repository, head) = open_head(directory.path());
            let state = rift_history::GitSourceState::Commit(head);
            let selected = repository.select_source(state, None).expect("commit");
            let listed = selected.files(&|_| true).expect("every file");
            let asked = std::cell::Cell::new(0_usize);
            let built = WorkspaceIndex::at_source_selection(
                &selected,
                WorkspaceIndexLimits::default(),
                (&listed, &SourceVisibility::default()),
                (
                    &rift_core::TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                crate::WorkspaceContentCache::default(),
                &|_| true,
                (
                    &|| {
                        asked.set(asked.get() + 1);
                        asked.get() > last
                    },
                    &|| false,
                ),
            );
            (asked.get(), built.err().map(|error| error.slug()))
        };
        let one = build(usize::MAX);
        assert_eq!(one.1, None);
        assert_eq!(on_workers(|| build(usize::MAX)), one);
        for last in [0, 1, PARSE_BATCH_FILES, PARSE_BATCH_FILES + 1, one.0 - 1] {
            let (_, failure) = on_workers(|| build(last));
            assert_eq!(failure, Some(errors::index::workspace_cancelled::SLUG));
        }
    }

    #[test]
    fn selected_revision_keeps_committed_namespace_witnesses() {
        let directory = committed_module_workspace();
        let (repository, head) = open_head(directory.path());
        fs::write(
            directory.path().join("Cargo.toml"),
            "invalid current metadata",
        )
        .expect("change current metadata");
        fs::write(directory.path().join("src/lib.rs"), "mod other;\n")
            .expect("change current module declaration");
        let mut requested = Vec::new();
        let index = WorkspaceIndex::at_revision_with_blob_reader(
            &repository,
            &head,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            (
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
            ),
            &|path| path == "src/from.rs",
            &mut |file, bytes_max| {
                requested.push(file.path().to_owned());
                repository.blob_bytes(file, bytes_max).map(Some)
            },
        )
        .expect("selected committed index");
        assert_eq!(requested, ["src/from.rs"]);
        let matches = index.symbols("beacon").expect("selected declaration");
        let identity = index.assembled_symbol(matches[0]).expect("captured object");
        assert_eq!(
            identity.identity().expect("established identity").as_str(),
            "rift://symbol/rust/fixture/from#beacon",
        );
        assert_eq!(matches[0].file.source(), "pub fn beacon() {}\n");
        assert!(!has_symbol(&index, "other"));
    }

    #[test]
    fn selected_revision_refuses_missing_or_corrupt_namespace_witnesses() {
        for corrupt in [false, true] {
            let directory = committed_module_workspace();
            if corrupt {
                fs::write(directory.path().join("Cargo.toml"), "[package")
                    .expect("corrupt committed metadata");
            } else {
                fs::remove_file(directory.path().join("src/lib.rs"))
                    .expect("remove committed module witness");
            }
            commit_all(
                directory.path(),
                "refuse incomplete committed namespace context",
            );
            let (repository, head) = open_head(directory.path());
            let index = WorkspaceIndex::at_revision_with_selection(
                &repository,
                &head,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
                &rift_core::LanguageFileSelections::default(),
                &|path| path == "src/from.rs",
            )
            .expect("raw selected declaration remains available");
            let matches = index.symbols("beacon").expect("raw declaration");
            assert_eq!(matches.len(), 1);
            assert!(
                index
                    .assembled_symbol(matches[0])
                    .expect("raw facts")
                    .identity()
                    .is_none()
            );
            assert_eq!(matches[0].file.source(), "pub fn beacon() {}\n");
        }
    }

    #[test]
    fn selected_revision_counts_namespace_witnesses_against_source_bounds() {
        let directory = committed_module_workspace();
        let (repository, head) = open_head(directory.path());
        let error = WorkspaceIndex::at_revision_with_selection(
            &repository,
            &head,
            WorkspaceIndexLimits::new(2, 1024, 4096, 8).expect("bounded sources"),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
            &|path| path == "src/from.rs",
        )
        .expect_err("selected source, metadata and module witness exceed two files");
        assert_eq!(error.slug(), errors::index::workspace_too_many_files::SLUG);
    }

    fn open_head(root: &Path) -> (Repository, ResolvedRevision) {
        let repository = Repository::open(root).expect("repository");
        let head = repository.resolve("main").expect("head resolves");
        (repository, head)
    }

    fn revision_index(
        root: &Path,
        limits: WorkspaceIndexLimits,
        visibility: &SourceVisibility,
    ) -> Result<WorkspaceIndex, RiftError> {
        let (repository, head) = open_head(root);
        WorkspaceIndex::at_revision(&repository, &head, limits, visibility)
    }

    fn has_symbol(index: &WorkspaceIndex, name: &str) -> bool {
        !index.symbols(name).expect("symbol read").is_empty()
    }

    #[test]
    fn a_committed_source_leaves_the_tree_slot_for_the_first_working_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = committed_module_workspace();
        let root = directory.path();
        let path = ProjectPath::new("src/from.rs")?;
        let source = format!(
            "pub fn beacon() {{}}\n{}",
            " ".repeat(crate::held_trees::HELD_ON_BUILD_BYTES_MIN)
        );
        fs::write(root.join(path.as_str()), &source)?;
        commit_all(root, "large committed declaration");
        let index = revision_index(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )?;
        let file = index.file(&path).ok_or("committed source")?;
        assert_eq!(file.source(), source);
        assert!(has_symbol(&index, "beacon"));
        // The working copy can prepare its own tree in the same cache.
        assert!(index.hold_ahead(&path), "the commit already held a tree");
        assert!(
            !index.hold_ahead(&path),
            "the first edit already has a tree"
        );
        Ok(())
    }

    #[test]
    fn test_at_revision_serves_the_committed_tree_not_the_working_tree() {
        let directory = committed_workspace();
        fs::write(directory.path().join("src/lib.rs"), "pub fn drifted() {}\n")
            .expect("working-tree drift");
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("revision index");
        assert!(
            has_symbol(&index, "committed"),
            "the committed declaration answers"
        );
        assert!(
            !has_symbol(&index, "drifted"),
            "working-tree drift is invisible"
        );
        let paths: Vec<&str> = index.files().map(|file| file.path().as_str()).collect();
        assert_eq!(paths, ["src/lib.rs"], "prose files stay outside the index");
        let path = ProjectPath::new("src/lib.rs").expect("path");
        assert!(
            !index
                .syntax(&path)
                .map(|document| document.map(|document| document
                    .syntax_elements_at(4)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()))
                .expect("syntax element parse")
                .expect("indexed path")
                .is_empty(),
            "syntax elements parse from committed bytes"
        );
        let lines = index.source_matches("committed", 5).expect("lexical read");
        assert_eq!(lines[0].1, 1);
    }

    /// A committed `.md` file joins revision reads through the markdown
    /// provider's declared extension, like any other source file.
    #[test]
    fn test_at_revision_serves_committed_markdown_headings() {
        let directory = committed_workspace();
        fs::write(
            directory.path().join("docs.md"),
            "# Install\n\nRun the beacon.\n",
        )
        .expect("markdown fixture");
        commit_all(directory.path(), "introduce docs");
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("revision index");
        let matches = index.symbols("Install").expect("symbol read");
        assert_eq!(matches[0].symbol.qualified_name, "Install");
        assert_eq!(matches[0].symbol.kind, "heading");
        assert_eq!(matches[0].file.syntax().language().name, "markdown");
    }

    /// Committed `.json` and `.yml` files join revision reads through their
    /// claiming providers' declared extensions, like any other source file.
    #[test]
    fn test_at_revision_serves_committed_json_and_yaml_members() {
        let directory = committed_workspace();
        fs::write(
            directory.path().join("config.json"),
            "{\"server\": {\"port\": 8080}}\n",
        )
        .expect("json fixture");
        fs::write(directory.path().join("deploy.yml"), "retries: 3\n").expect("yaml fixture");
        commit_all(directory.path(), "introduce configuration");
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("revision index");
        let members = index.symbols("port").expect("symbol read");
        assert_eq!(members[0].symbol.qualified_name, "server > port");
        assert_eq!(members[0].symbol.kind, "member");
        assert_eq!(members[0].file.syntax().language().name, "json");
        let entries = index.symbols("retries").expect("symbol read");
        assert_eq!(entries[0].symbol.qualified_name, "retries");
        assert_eq!(entries[0].symbol.kind, "mapping_entry");
        assert_eq!(entries[0].file.syntax().language().name, "yaml");
    }

    #[test]
    fn test_at_revision_applies_source_policy_and_hard_floor() {
        let directory = committed_workspace();
        fs::create_dir_all(directory.path().join("vendor")).expect("directory");
        fs::write(
            directory.path().join("vendor/dep.rs"),
            "pub fn vendored() {}\n",
        )
        .expect("source");
        fs::create_dir_all(directory.path().join("target")).expect("directory");
        fs::write(
            directory.path().join("target/gen.rs"),
            "pub fn floor() {}\n",
        )
        .expect("source");
        commit_all(directory.path(), "commit vendored and floor files");
        let visibility = SourceVisibility::new(Vec::new(), vec!["vendor/**".to_owned()], true);
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
        )
        .expect("revision index");
        assert!(has_symbol(&index, "committed"));
        assert!(!has_symbol(&index, "vendored"), "[source] exclude applies");
        assert!(!has_symbol(&index, "floor"), "the hard floor applies");
    }

    /// What a manifest, a package or a `mod` item leads to stays out of a commit's index when
    /// the source policy leaves it out, and the visible files keep the names of the saved tree.
    #[test]
    fn test_at_revision_reads_no_context_the_source_policy_leaves_out() {
        const MODULES: &str = "[build-system]\nrequires = ['setuptools==80.9.0']\n\
            build-backend = 'setuptools.build_meta'\n[tool.setuptools]\n\
            py-modules = ['a', 'hidden']\npackage-dir = { '' = 'lib' }\n";
        const CARGO: &str = "[package]\nname = \"fixture\"\nversion = \"1.0.0\"\n";
        let directory = tempfile::tempdir().expect("temp dir");
        let root = directory.path();
        init(root);
        for (path, text) in [
            ("kit/pyproject.toml", MODULES),
            ("kit/lib/a.py", "def shown():\n    pass\n"),
            ("kit/lib/hidden.py", "def listed():\n    pass\n"),
            ("kit/lib/pkg/__init__.py", "def packaged():\n    pass\n"),
            ("kit/lib/pkg/inner.py", "def inner():\n    pass\n"),
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "mod hidden;\npub fn outer() {}\n"),
            ("src/hidden.rs", "pub fn declared() {}\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("folder")).expect("directory");
            fs::write(path, text).expect("source");
        }
        commit_all(root, "projects of two languages");
        let hidden = [
            "kit/lib/hidden.py",
            "kit/lib/pkg/__init__.py",
            "src/hidden.rs",
        ];
        let excluding = SourceVisibility::new(
            Vec::new(),
            hidden.iter().map(ToString::to_string).collect(),
            true,
        );
        let sources = vec!["**/*.py".to_owned(), "**/*.rs".to_owned()];
        let including = SourceVisibility::new(sources, Vec::new(), true);
        let paths = |index: &WorkspaceIndex| {
            let files = index.text_files().map(|file| file.path().clone());
            files.collect::<Vec<_>>()
        };
        let names = |index: &WorkspaceIndex| {
            let view = index.symbol_view().expect("symbol view");
            view.objects()
                .map(|(identity, _)| identity.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        for (visibility, left_out, answered) in [
            (&excluding, &hidden[..], false),
            (&including, &["kit/pyproject.toml", "Cargo.toml"][..], true),
        ] {
            let limits = WorkspaceIndexLimits::default();
            let committed = revision_index(root, limits, visibility).expect("revision index");
            let saved = WorkspaceIndex::build(
                root,
                limits,
                visibility,
                &rift_core::TextFileInclusion::default(),
            )
            .expect("saved index");
            for path in left_out {
                let path = ProjectPath::new(*path).expect("path");
                assert!(committed.text_file(&path).is_none(), "{path:?}");
                assert!(committed.file(&path).is_none(), "{path:?}");
            }
            for name in ["listed", "packaged", "declared"] {
                assert_eq!(has_symbol(&committed, name), answered, "{name}");
            }
            for name in ["shown", "inner", "outer"] {
                assert!(has_symbol(&committed, name), "{name}");
            }
            assert_eq!(paths(&committed), paths(&saved));
            assert_eq!(names(&committed), names(&saved));
            for name in ["#shown", "#inner"] {
                let identities = names(&committed);
                assert!(
                    identities.iter().any(|identity| identity.ends_with(name)),
                    "{identities:?}"
                );
            }
        }
    }

    /// The effective language table compiles before any blob is read, so an
    /// invalid `[search.text].include` pattern refuses the whole revision read.
    #[test]
    fn test_at_revision_refuses_an_invalid_text_include_pattern() {
        let directory = committed_workspace();
        let (repository, head) = open_head(directory.path());
        let error = WorkspaceIndex::at_revision_with_languages(
            &repository,
            &head,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::new(vec!["[".to_owned()], 1_024),
            &rift_core::LanguageFileSelections::default(),
        )
        .expect_err("an unclosed character class must refuse");
        assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
    }

    /// An empty `[search.text].include` selects no plain text, so a committed
    /// path no language claims joins neither lane of the revision index.
    #[test]
    fn test_at_revision_with_an_empty_text_selection_drops_a_path_no_language_claims() {
        let directory = committed_workspace();
        let (repository, head) = open_head(directory.path());
        let index = WorkspaceIndex::at_revision_with_languages(
            &repository,
            &head,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::new(Vec::new(), 1_024),
            &rift_core::LanguageFileSelections::default(),
        )
        .expect("revision index");
        assert!(
            index
                .file(&ProjectPath::new("src/lib.rs").expect("path"))
                .is_some(),
            "a shipped language still claims its own committed path"
        );
        assert!(
            index
                .text_file(&ProjectPath::new("README.txt").expect("path"))
                .is_none(),
            "no text pattern selects the committed prose file"
        );
    }

    #[test]
    fn test_at_revision_composition_names_the_history_source_step() {
        let directory = committed_workspace();
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("revision index");
        let steps: Vec<&str> = index
            .composition()
            .steps()
            .iter()
            .map(|step| step.component().as_str())
            .collect();
        assert_eq!(
            steps,
            ["git-history-source", "rust-tree-sitter", "memory-index"]
        );
    }

    #[test]
    fn test_at_revision_refuses_file_count_and_depth_bounds() {
        let directory = committed_workspace();
        fs::write(directory.path().join("extra.rs"), "pub fn extra() {}\n").expect("source");
        commit_all(directory.path(), "second source file");
        let one_file = WorkspaceIndexLimits::new(1, 1_000, 2_000, 4).expect("limits");
        let count_error = revision_index(directory.path(), one_file, &SourceVisibility::default())
            .expect_err("two committed sources must refuse a one-file bound");
        assert_eq!(
            count_error.slug(),
            errors::index::workspace_too_many_files::SLUG
        );

        fs::create_dir_all(directory.path().join("deep/nest")).expect("directories");
        fs::write(
            directory.path().join("deep/nest/lowest.rs"),
            "pub fn lowest() {}\n",
        )
        .expect("source");
        commit_all(directory.path(), "deeply nested source");
        let shallow = WorkspaceIndexLimits::new(5, 1_000, 4_000, 1).expect("limits");
        let depth_error = revision_index(directory.path(), shallow, &SourceVisibility::default())
            .expect_err("deep/nest/lowest.rs must refuse a one-level depth bound");
        assert_eq!(depth_error.slug(), errors::index::workspace_too_deep::SLUG);
    }

    #[test]
    fn test_at_revision_skips_oversized_blob_without_hiding_valid_text() {
        let directory = committed_workspace();
        let tight = WorkspaceIndexLimits::new(5, 8, 2_000, 4).expect("limits");
        let index = revision_index(directory.path(), tight, &SourceVisibility::default())
            .expect("oversized blob must not hide valid revision text");
        assert!(
            index
                .text_file(&ProjectPath::new("README.txt").expect("path"))
                .is_some()
        );
        assert!(
            index
                .file(&ProjectPath::new("src/lib.rs").expect("path"))
                .is_none()
        );
        assert!(
            index
                .text_file(&ProjectPath::new("src/lib.rs").expect("path"))
                .is_none()
        );
    }

    #[test]
    fn test_at_revision_serves_the_files_beside_a_name_the_project_contract_forbids() {
        let directory = committed_workspace();
        // Git stores each of these names, and `ProjectPath` refuses them on every platform;
        // plumbing commits them without touching the host filesystem.
        rift_history::fixture::commit_raw_paths(
            directory.path(),
            &[
                (b"bad\\path.rs", "pub fn odd() {}\n"),
                (b"c:notes.rs", "pub fn odd() {}\n"),
                (b"tab\there.txt", "odd\n"),
                (b"evil-\xff.rs", "pub fn odd() {}\n"),
                ("cafe\u{301}.rs".as_bytes(), "pub fn decomposed() {}\n"),
                (b"kept.rs", "pub fn kept() {}\n"),
                (b"README.txt", "kept\n"),
            ],
            "refs/heads/raw",
        );
        let (repository, _) = open_head(directory.path());
        let raw = repository.resolve("raw").expect("raw branch resolves");
        let index = WorkspaceIndex::at_revision(
            &repository,
            &raw,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("the other committed files are served");
        let path = |text: &str| ProjectPath::new(text).expect("path");
        assert!(index.file(&path("kept.rs")).is_some());
        assert!(index.file(&path("caf\u{e9}.rs")).is_some());
        assert!(index.text_file(&path("README.txt")).is_some());
        assert_eq!(index.files().count(), 2);
    }

    #[test]
    fn test_at_revision_skips_non_utf8_blob_without_hiding_valid_source() {
        let directory = committed_workspace();
        fs::write(directory.path().join("evil.rs"), [0xff, 0xfe]).expect("binary blob");
        commit_all(directory.path(), "commit a binary rust path");
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("invalid blob must not hide valid revision source");
        assert!(
            index
                .file(&ProjectPath::new("src/lib.rs").expect("path"))
                .is_some()
        );
        assert!(
            index
                .file(&ProjectPath::new("evil.rs").expect("path"))
                .is_none()
        );
        assert!(
            index
                .text_file(&ProjectPath::new("evil.rs").expect("path"))
                .is_none()
        );
    }

    #[test]
    fn test_at_revision_indexes_both_sides_of_a_depth_boundary() {
        let directory = committed_workspace();
        let deep = format!(
            "pub fn deep() -> i32 {{ {open}1{close} }}\n",
            open = "(".repeat(600),
            close = ")".repeat(600),
        );
        fs::write(directory.path().join("src/deep.rs"), &deep).expect("deep source");
        commit_all(
            directory.path(),
            "commit a source past the syntax depth bound",
        );
        let index = revision_index(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
        )
        .expect("revision build");
        assert!(
            has_symbol(&index, "committed"),
            "the file beside it answers"
        );
        assert!(has_symbol(&index, "deep"));
        let deep_path = ProjectPath::new("src/deep.rs").expect("path");
        assert!(index.file(&deep_path).is_some());
        assert_eq!(
            index
                .text_file(&deep_path)
                .map(crate::TextSourceFile::content),
            Some(deep.as_str())
        );
        assert_eq!(index.left_out_file_count(), 0);
        assert!(index.warnings().is_empty());
    }
}
