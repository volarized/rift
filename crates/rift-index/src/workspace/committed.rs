//! The tree of a commit as an index already held plus the files that differ from it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use rift_core::{FileIdentity, LanguageFileSelections, ProjectPath, TextFileInclusion};
use rift_error::RiftError;
use rift_history::{GitSourceSelection, Repository, TreeFile, WorkingForm};
use rift_protocol::identity::SymbolNamespace;

use super::overlay::{EditedPaths, shares_text};
use super::{
    IndexContents, IndexLineage, IndexedFile, ReadProof, TextSourceFile, WorkspaceBase,
    WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexWarning, WorkspaceLanguagePolicy,
};

/// A tree already indexed over the base a commit is laid over.
#[derive(Clone, Copy, Debug)]
pub struct EarlierTree<'held> {
    /// The index of the tree.
    pub index: &'held WorkspaceIndex,
    /// The files `index` was read from, when it is the tree of a commit read under the same
    /// rules, and `None` for a checkout.
    pub committed: Option<&'held [TreeFile]>,
}

/// What the read of a committed file gave before.
enum HeldRead<'held> {
    /// Its text, and its syntax when a provider parsed it.
    Text(&'held Arc<TextSourceFile>, Option<&'held Arc<IndexedFile>>),
    /// The reason its bytes were left out for.
    LeftOut(&'held WorkspaceIndexWarning),
}

/// The files of a commit read before, by path. A file of another commit that names the same
/// blob there has the same bytes, so what its read gave is known.
struct HeldCommit<'held> {
    index: &'held WorkspaceIndex,
    files: BTreeMap<&'held str, &'held TreeFile>,
    warnings: BTreeMap<&'held str, &'held WorkspaceIndexWarning>,
}

impl<'held> HeldCommit<'held> {
    /// The first commit of `earlier` that is held over `base`.
    fn over(base: &WorkspaceBase, earlier: &[EarlierTree<'held>]) -> Option<Self> {
        let (index, files) = earlier.iter().find_map(|tree| {
            let files = tree.committed?;
            let held = tree.index.base()?;
            Arc::ptr_eq(held.index(), base.index()).then_some((tree.index, files))
        })?;
        let files = files.iter().map(|file| (file.path(), file)).collect();
        let warnings = index.warnings.iter();
        let warnings = warnings.map(|warning| (warning.path().as_str(), warning));
        Some(Self {
            index,
            files,
            warnings: warnings.collect(),
        })
    }

    /// Whether the commit names the blob and the executable bit of `file` at its path.
    fn names(&self, file: &TreeFile) -> bool {
        self.files
            .get(file.path())
            .is_some_and(|held| *held == file)
    }

    /// Whether `text` is the very text the commit holds of `file`.
    fn holds(&self, file: &TreeFile, text: &TextSourceFile) -> bool {
        let held = || self.index.text_files.get(file.path());
        self.names(file) && held().is_some_and(|held| shares_text(held, text))
    }

    /// What the read of `file` gave, or `None` when it has to be read: the commit names
    /// another blob, or keeps more of the file than its text and ordinary syntax.
    fn read_of(&self, file: &TreeFile) -> Option<HeldRead<'held>> {
        let (index, path) = (self.index, file.path());
        if !self.names(file)
            || index.left_out.contains_key(path)
            || index.framework_sources.contains_key(path)
            || index.raw_syntax.contains_key(path)
            || index.notebooks.contains_key(path)
        {
            return None;
        }
        match (index.text_files.get(path), self.warnings.get(path)) {
            (Some(text), None) => {
                let is_of_blob = matches!(
                    text.capture_identity,
                    Some(FileIdentity::Blob { id, .. }) if id == file.blob()
                );
                is_of_blob.then(|| HeldRead::Text(text, index.files.get(path)))
            }
            (None, Some(warning)) => {
                let is_of_bytes = matches!(
                    warning,
                    WorkspaceIndexWarning::BinarySource(_)
                        | WorkspaceIndexWarning::InvalidUtf8Source { .. }
                        | WorkspaceIndexWarning::FileTooLarge { .. }
                );
                is_of_bytes.then_some(HeldRead::LeftOut(warning))
            }
            _ => None,
        }
    }
}

/// Puts what the reads of `files` gave before into `contents`, within the limits a read keeps
/// too, and answers the files that have to be read.
fn take_known<'files>(
    known: Option<&HeldCommit<'_>>,
    files: impl Iterator<Item = &'files TreeFile>,
    (contents, workspace_bytes): (&mut IndexContents, &mut usize),
    limits: WorkspaceIndexLimits,
) -> Result<Vec<TreeFile>, RiftError> {
    let mut unread = Vec::new();
    for file in files {
        match known.and_then(|known| known.read_of(file)) {
            Some(HeldRead::Text(text, source)) => {
                let at = Path::new(file.path());
                crate::revision::refuse_beyond_files(at, contents.held_count(), limits)?;
                super::count_workspace_bytes(workspace_bytes, text.content.len(), at, limits)?;
                let path = text.path();
                contents.text_files.insert(path.clone(), Arc::clone(text));
                if let Some(source) = source {
                    contents.files.insert(path.clone(), Arc::clone(source));
                }
            }
            Some(HeldRead::LeftOut(warning)) => contents.leave_out(warning.clone()),
            None => unread.push(file.clone()),
        }
    }
    Ok(unread)
}

impl WorkspaceIndex {
    /// The tree of the commit `selected`, whose files `listed` names, laid over `base`: it
    /// reads from there every file the base holds with the committed bytes, and only the
    /// other ones from the repository. It answers as an index of a checkout of the commit at
    /// `root`, the workspace folder in any checkout of the repository.
    ///
    /// A file is the committed one when the blob its read recorded is the one the commit
    /// names, both have one length and Git converts none of its bytes. A file read without a
    /// blob is compared with the committed bytes. Nothing is hashed.
    ///
    /// A file whose blob a commit of `earlier` names too is not read again: what its read gave
    /// there holds here.
    ///
    /// `earlier` are indexes laid over the same base: of other commits, or of the edited
    /// checkout. No place of a declaration comes from them. The edges follow the ones of the
    /// nearest tree, the one with the fewest other files: a pass recorded there replays when
    /// all it read is the same in the commit, and runs again otherwise.
    ///
    /// Answers `None` when `base` was derived under other inputs than the ones given, reads
    /// files from a base itself, or is of a checkout whose repository cannot be read.
    /// `cancelled` is asked between the phases of the build.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable repository, for committed files that do not
    /// index within bounds, and for a cancelled build.
    #[rift_tracing::timed("index.commit_over", component = "index")]
    pub fn of_commit_over(
        (root, base): (&Path, &WorkspaceBase),
        earlier: &[EarlierTree<'_>],
        selected: &GitSourceSelection,
        listed: &[TreeFile],
        limits: WorkspaceIndexLimits,
        (text_inclusion, languages): (&TextFileInclusion, &LanguageFileSelections),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Self>, RiftError> {
        let held = base.index();
        let repository = selected.repository();
        let language = Arc::new(WorkspaceLanguagePolicy::build(
            root,
            languages,
            text_inclusion,
        )?);
        if held.under().is_some()
            || held.owner != SymbolNamespace::Local
            || held.limits != limits
            || held.text_inclusion != *text_inclusion
            || !language.selects_as(&held.language)
        {
            return Ok(None);
        }
        let committed = listed
            .iter()
            .map(|file| (file.path(), file))
            .collect::<BTreeMap<_, _>>();
        let known = HeldCommit::over(base, earlier);
        let differing = held.differing_from_commit(&committed, repository, known.as_ref())?;
        let Some(differing) = differing else {
            return Ok(None);
        };
        let read_again = differing.iter().collect::<BTreeSet<_>>();
        let mut contents = IndexContents::without(held, &read_again);
        // What a read of the checkout left out says nothing of the commit.
        let texts = &contents.text_files;
        contents
            .warnings
            .retain(|warning| texts.contains_key(warning.path()));
        let mut workspace_bytes = Self::indexed_bytes(
            &contents.files.flattened(),
            &contents.text_files.flattened(),
            &contents.left_out,
        );
        let files = differing
            .iter()
            .filter_map(|path| committed.get(path.as_str()))
            .copied();
        let holding = (&mut contents, &mut workspace_bytes);
        let unread = take_known(known.as_ref(), files, holding, limits)?;
        crate::revision::hold_revision_files(
            &mut contents,
            &mut workspace_bytes,
            unread.into_iter(),
            (language.as_ref(), limits, &held.content_cache),
            &mut |file, bytes_max| repository.blob_bytes(file, bytes_max).map(Some),
            (cancelled, cancelled),
        )?;
        contents.sort_warnings();
        let earlier = earlier.iter().map(|tree| tree.index).collect::<Vec<_>>();
        let earlier = contents.nearest_over(base, &earlier, &read_again);
        if let Some(earlier) = earlier {
            contents.share_equal_files(earlier, &read_again);
        }
        contents.capture_committed_build_paths(root, limits, &held.content_cache, &|paths| {
            crate::revision::selected_path_states(selected, paths)
        })?;
        // Placement and resolution read one set of states: what the checkout observed, less
        // the paths the commit holds otherwise, and what the commit itself states.
        let stated = std::mem::replace(&mut contents.build_paths, held.build_paths.clone());
        contents
            .build_path_requests
            .extend(held.build_path_requests.iter().cloned());
        for path in &held.build_path_requests {
            if differing.contains(path.0.as_str()) {
                let state = committed
                    .contains_key(path.0.as_str())
                    .then_some(rift_analysis::ArchiveMemberKind::File);
                contents.build_paths.insert(path.clone(), state);
            }
        }
        contents.build_paths.extend(stated);
        let edit = EditedPaths {
            near: Some(differing.clone()),
            read_again: &read_again,
            reads: None,
            inherits_reads: false,
            resolved: earlier,
        };
        Self::built_over(
            base,
            (root.to_path_buf(), held.owner.clone()),
            &contents,
            (
                crate::revision::revision_composition()?,
                limits,
                language,
                text_inclusion.clone(),
                (
                    held.content_cache.clone(),
                    IndexLineage::detached(),
                    ReadProof::default(),
                ),
            ),
            (None, Some(&edit)),
            cancelled,
        )
        .map(Some)
    }

    /// The paths at which this whole index holds other bytes than the `committed` files, or
    /// another set of files. A path whose file it left out or holds beside the text files is
    /// always one of them: a commit decides by itself what it leaves out. A file is the
    /// committed one without another look when `known` reads it from this index and names the
    /// same blob.
    ///
    /// Answers `None` when the repository of this checkout cannot be read, as after the
    /// checkout was moved away.
    fn differing_from_commit(
        &self,
        committed: &BTreeMap<&str, &TreeFile>,
        repository: &Repository,
        known: Option<&HeldCommit<'_>>,
    ) -> Result<Option<BTreeSet<ProjectPath>>, RiftError> {
        let Ok(checkout) = Repository::open(&self.root) else {
            return Ok(None);
        };
        let Ok(mut forms) = checkout.working_forms() else {
            return Ok(None);
        };
        let mut unchanged = BTreeSet::new();
        for (path, text) in self.text_files.own() {
            let Some(file) = committed.get(path.as_str()) else {
                continue;
            };
            if known.is_some_and(|known| known.holds(file, text)) {
                unchanged.insert(path.as_str());
                continue;
            }
            let original =
                rift_core::source_text::original_bytes(Path::new(path.as_str()), text.content())?;
            let bytes = original.as_ref();
            let is_committed = match text.capture_identity {
                Some(FileIdentity::Blob { id, length }) => {
                    // Git still names the blob of a file it converted under a rule that is
                    // gone since. Their lengths tell such a file.
                    let is_named = id == file.blob()
                        && text.executable == file.executable()
                        && repository
                            .blob_length(file)
                            .is_ok_and(|held| held == length);
                    // A form Git cannot give leaves the file to the commit's own bytes.
                    is_named
                        && matches!(
                            forms.repository_form(path.as_str(), bytes),
                            Ok(WorkingForm::Converted(form)) if form == bytes
                        )
                }
                Some(FileIdentity::Stat(_)) | None => self.holds_blob_of(text, file, repository),
            };
            if is_committed {
                unchanged.insert(path.as_str());
            }
        }
        let beside = self
            .framework_sources
            .own()
            .keys()
            .chain(self.left_out.own().keys());
        let mut differing = beside.cloned().collect::<BTreeSet<_>>();
        differing.extend(
            self.files
                .own()
                .keys()
                .chain(self.text_files.own().keys())
                .filter(|path| !unchanged.contains(path.as_str()))
                .cloned(),
        );
        for path in committed.keys().filter(|path| !unchanged.contains(*path)) {
            differing.insert(ProjectPath::new((*path).to_owned())?);
        }
        Ok(Some(differing))
    }

    /// Whether `text` holds the bytes and the executable bit `file` has in `repository`.
    fn holds_blob_of(
        &self,
        text: &TextSourceFile,
        file: &TreeFile,
        repository: &Repository,
    ) -> bool {
        text.executable == file.executable()
            && repository
                .blob_bytes(file, self.limits.file_bytes_max())
                .is_ok_and(|bytes| {
                    rift_core::source_text::decode(Path::new(file.path()), &bytes)
                        .is_ok_and(|view| view.as_ref() == text.content())
                })
    }
}
