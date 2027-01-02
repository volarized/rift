//! Imports the retained default branch revisions from immutable Git objects.

mod templates;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use rift_core::{FileIdentity, FileKey, ProjectPath, SourceVisibility};
use rift_error::{RiftError, errors};
use rift_history::{ChangedBlobs, Repository, ResolvedRevision, TreeFile, WindowCommit};
use rift_protocol::source::{SOURCE_FILES_FIELD, SOURCE_WORKSPACE_SIZE_FIELD};

use super::{RevisionPaths, SEED_BATCH_FILES, directory_depth};
use crate::repository_generation::{
    BusyWait, CommitTemplates, CommitWindow, GenerationChange, GenerationFile, GenerationHead,
    LOCK_WAIT_MAX, PendingSave, RepositoryView, StoredFile, compute, next_turn,
};
use crate::workspace::{CommittedFile, WorkspaceIndex};

/// The key of one committed file: its blob id names the bytes, so a checkout whose file
/// is that blob keys it the same without reading it.
fn committed_key(file: &TreeFile, length: u64) -> FileKey {
    FileKey::captured(
        Path::new(file.path()),
        FileIdentity::Blob {
            id: file.blob(),
            length,
        },
    )
}

type CommitChanges = BTreeMap<ProjectPath, Option<(String, bool, FileKey)>>;

#[derive(Default)]
struct CommitFiles {
    differing: Option<ChangedBlobs>,
    admitted: (usize, usize),
    removed: usize,
    read: usize,
    replaced: BTreeMap<ProjectPath, StoredFile>,
    changes: CommitChanges,
    templates: Option<templates::TemplatePass>,
}

/// A turn ends between files. One large source can use the whole turn.
#[derive(Default)]
struct CommitBatch {
    visits: usize,
    bytes: usize,
}

impl CommitBatch {
    fn full(&self) -> bool {
        self.visits >= SEED_BATCH_FILES || self.bytes >= HISTORY_FILL_BATCH_BYTES
    }

    fn count(&mut self, bytes: usize) {
        self.visits += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

impl CommitWindow<'_> {
    /// Write all source paths before any component references them. Only the
    /// final publication names the generation, even when a save runs here.
    async fn write_commit(
        &mut self,
        oid: &str,
        parent: Option<i64>,
        (changes, admitted): (&CommitChanges, (usize, usize)),
        mut templates: CommitTemplates,
        cancelled: &impl Fn() -> bool,
        between: &mut impl PendingSave,
    ) -> Result<GenerationHead, RiftError> {
        let mut reset_links = parent.is_none();
        let angular = std::mem::take(&mut templates.angular);
        let mut paths = changes.iter().peekable();
        let mut head: Option<GenerationHead> = None;
        loop {
            check_cancelled(cancelled)?;
            let mut batch = CommitBatch::default();
            let mut delta = Vec::new();
            while !batch.full() {
                let Some((path, file)) = paths.next() else {
                    break;
                };
                let file = file.as_ref().map(|(text, executable, key)| GenerationFile {
                    angular: angular.contains(path),
                    ..GenerationFile::source(text, key.clone(), *executable)
                });
                batch.count(file.as_ref().map_or(0, |file| file.source.len()));
                delta.push(GenerationChange { path, file });
            }
            let last = paths.peek().is_none();
            let room = SEED_BATCH_FILES - batch.visits;
            let edits = if last && room > 0 {
                // A full page of removals leaves no room for additions.
                // Start adding links only after clearing the previous root.
                if reset_links {
                    let old = self.old_components(room)?;
                    reset_links = old.len() == room;
                    templates.removed.extend(old);
                }
                templates.take_edits(room)
            } else {
                CommitTemplates::default()
            };
            let written = {
                let wait = BusyWait::new(cancelled);
                if let Some(head) = head {
                    self.append(head.id, parent, &delta, &edits, &wait)?;
                    head
                } else {
                    self.prepare(oid, parent, &delta, &edits, admitted, &wait)?
                }
            };
            if last && !reset_links && !templates.has_edits() {
                return Ok(written);
            }
            head = Some(written);
            next_turn(between).await?;
        }
    }
}

impl WorkspaceIndex {
    /// Imports the newest `commits_max` first-parent commits of the default branch, oldest
    /// first, each with the files `visibility` admits, and retains no other commit for that
    /// policy. The first generation holds a complete inventory. Later generations replace
    /// only changed paths, named by the object ids of the two commits' trees.
    /// Returns the newest generation selected while holding the seed lock.
    ///
    /// # Errors
    /// Returns a Git, index, limit or cancellation error. A failed import leaves
    /// the previous window in place.
    pub fn seed_repository_generations(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        view: &RepositoryView,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<GenerationHead>, RiftError> {
        crate::repository_generation::complete(self.seed_in_turns(
            visibility,
            commits_max,
            view,
            cancelled,
            &mut || Ok(false),
        ))
    }

    /// One blocking step of the default branch import per call. The worker
    /// driver chooses the next thread at each yield, including CPU work.
    #[must_use = "call the step on the worker until the import finishes"]
    pub fn seed_steps(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        view: &RepositoryView,
        cancelled: impl Fn() -> bool,
    ) -> impl FnMut(
        &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Option<GenerationHead>, RiftError>> {
        let mut job = Box::pin(async move {
            self.seed_in_turns(visibility, commits_max, view, cancelled, &mut || Ok(false))
                .await
        });
        move |context| job.as_mut().poll(context)
    }

    pub(crate) async fn seed_in_turns(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        view: &RepositoryView,
        cancelled: impl Fn() -> bool,
        between: &mut impl PendingSave,
    ) -> Result<Option<GenerationHead>, RiftError> {
        let cancelled = &cancelled;
        let view = &view.selecting(visibility);
        let _seed = view.claim_seed(cancelled, between).await?;
        next_turn(between).await?;
        view.reap_abandoned(cancelled, between).await?;
        let capacity = view.capacity.as_ref();
        let Some((window, paths)) =
            compute(capacity, || self.seed_window(visibility, commits_max)).await?
        else {
            return Ok(None);
        };
        let mut prior: Option<(ResolvedRevision, GenerationHead)> = None;
        // The files and source bytes the generation of `prior` holds, once this pass counted
        // them.
        let mut counted = None;
        let mut retained = BTreeMap::new();
        let mut commits = CommitWindow::new(view);
        let newest = newest_position(view, &window)?;
        for (index, entry) in window.iter().enumerate().rev() {
            if counted.is_some() {
                next_turn(between).await?;
            }
            check_cancelled(cancelled)?;
            let revision = entry.revision();
            let oid = revision.commit_id();
            let position = newest.saturating_sub(i64::try_from(index).unwrap_or(i64::MAX));
            let parent = prior.as_ref().map(|(_, head)| head.id);
            if let Some(existing) = commits.reuse(&oid, parent)? {
                retained.insert(oid, (existing.id, position));
                prior = Some((revision.clone(), existing));
                counted = None;
                continue;
            }
            let admitted = match (counted.take(), parent) {
                (Some(size), _) => size,
                (None, Some(parent)) => view.generation_size(parent)?,
                (None, None) => (0usize, 0usize),
            };
            if let Some(parent) = parent {
                commits.position_links(parent, cancelled, between).await?;
            }
            let mut files = CommitFiles {
                admitted,
                ..CommitFiles::default()
            };
            let mut batched = false;
            let templates = loop {
                let ready = compute(capacity, || {
                    self.commit_batch(
                        &commits,
                        prior.as_ref(),
                        revision,
                        &paths,
                        &mut files,
                        cancelled,
                    )
                })
                .await?;
                if let Some(templates) = ready {
                    break templates;
                }
                files.clear_replaced(&commits, cancelled)?;
                next_turn(between).await?;
                batched = true;
            };
            // Offer a save the writer before starting the first transaction.
            if batched {
                next_turn(between).await?;
            }
            let admitted = files.admitted;
            let changes = std::mem::take(&mut files.changes);
            drop(files);
            let next = commits
                .write_commit(
                    &oid,
                    parent,
                    (&changes, admitted),
                    templates,
                    cancelled,
                    between,
                )
                .await?;
            retained.insert(oid, (next.id, position));
            prior = Some((revision.clone(), next));
            counted = Some(admitted);
        }
        next_turn(between).await?;
        check_cancelled(cancelled)?;
        if let Some((_, tip)) = &prior {
            commits.position_links(tip.id, cancelled, between).await?;
        }
        commits.publish(retained, &BusyWait::new(cancelled))?;
        Ok(prior.map(|(_, generation)| generation))
    }

    fn seed_window(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
    ) -> Result<Option<(Vec<WindowCommit>, RevisionPaths)>, RiftError> {
        let repository = Repository::open(self.root())?;
        let Some(head) = repository.default_branch_head()? else {
            return Ok(None);
        };
        let window = repository.first_parent_window(&head, commits_max)?;
        Ok(Some((
            window,
            RevisionPaths::build(self.root(), visibility)?,
        )))
    }

    /// One turn of a private commit. Stop only between files, including
    /// when a single source uses more than one batch of bytes.
    fn commit_batch(
        &self,
        commits: &CommitWindow<'_>,
        prior: Option<&(ResolvedRevision, GenerationHead)>,
        revision: &ResolvedRevision,
        paths: &RevisionPaths,
        files: &mut CommitFiles,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<CommitTemplates>, RiftError> {
        check_cancelled(cancelled)?;
        let parent = prior.map(|(_, head)| head.id);
        let mut batch = CommitBatch::default();
        if files.templates.is_some() {
            return self.commit_templates(commits, parent, files, &mut batch, cancelled);
        }
        // Git handles belong to the worker. Carry only the sorted blob
        // identities and our position across a change of worker.
        let repository = Repository::open(self.root())?;
        if files.differing.is_none() {
            files.differing = repository.changed_blobs_until(
                prior.map(|(revision, _)| revision),
                revision,
                &|path| paths.includes(path),
                cancelled,
            )?;
        }
        let blobs = files
            .differing
            .as_ref()
            .ok_or_else(|| errors::index::workspace_cancelled().error())?
            .blobs();
        let admitted = &mut files.admitted;
        // The replaced files leave the count before any new one enters it, so no order of
        // the paths passes a bound the commit keeps.
        if let Some(parent) = parent {
            for blob in &blobs[files.removed..] {
                check_cancelled(cancelled)?;
                if batch.full() {
                    return Ok(None);
                }
                batch.count(0);
                files.removed += 1;
                // A name that is no project path is one no generation holds.
                let Ok(path) = ProjectPath::new(blob.path().to_owned()) else {
                    continue;
                };
                if let Some(file) = commits.file(parent, &path)? {
                    admitted.0 = admitted.0.saturating_sub(1);
                    admitted.1 = admitted.1.saturating_sub(file.source.len());
                    batch.bytes = batch.bytes.saturating_add(file.source.len());
                    files.changes.insert(path.clone(), None);
                    files.replaced.insert(path, file);
                }
            }
        }
        for blob in &blobs[files.read..] {
            check_cancelled(cancelled)?;
            if batch.full() {
                return Ok(None);
            }
            batch.count(0);
            files.read += 1;
            let Some(file) = blob.new_blob() else {
                continue;
            };
            let path = ProjectPath::new(blob.path().to_owned()).map_err(|error| {
                errors::index::workspace_invalid_path()
                    .path(Path::new(blob.path()))
                    .cause(error)
                    .error()
            })?;
            let old = files.replaced.get(&path);
            if let Some(text) = self.generation_source(&repository, blob.old_blob(), file, old)? {
                admitted.0 = admitted.0.saturating_add(1);
                admitted.1 = admitted.1.saturating_add(text.len());
                self.admit_generation(Path::new(path.as_str()), *admitted)?;
                let file_key = committed_key(file, repository.blob_length(file)?);
                batch.bytes = batch.bytes.saturating_add(text.len());
                files
                    .changes
                    .insert(path, Some((text, file.executable(), file_key)));
            }
        }
        self.commit_templates(commits, parent, files, &mut batch, cancelled)
    }

    /// Derives lexical rows for file versions that hold none, of the commits retained with
    /// the files `visibility` admits, and that the served generation does not serve. Each
    /// pass reads the unfilled versions of every retained commit again, so a version the
    /// served tree held at an earlier pass is filled once it leaves that tree. The versions
    /// are compared by path, source key and template interpretation; no text is read for them.
    /// Runs after the checkout publication, so a branch switch never pays for it. Each batch
    /// of at most 4 MiB of source commits on its own, so the writer lock is held for one
    /// batch at a time. Rows are derived on `pool` when given. Answers the commits and the
    /// paths that took rows.
    ///
    /// A batch whose rows cannot be derived or written is logged, its paths are named in
    /// [`HistoryFill::unfilled`]. If the store still holds the write lock after the pass's
    /// wait budget, the remaining paths join that list. The next pass reads them again.
    ///
    /// # Errors
    /// Returns a storage or cancellation error. Batches written before it stay written.
    pub fn fill_commit_history(
        &self,
        visibility: &SourceVisibility,
        view: &RepositoryView,
        derive: (usize, Option<&rayon::ThreadPool>),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<HistoryFill, RiftError> {
        self.fill_commit_history_with_wait(
            visibility,
            view,
            derive,
            HistoryFillWait::default(),
            cancelled,
        )
    }

    /// Fills history with the supplied wait budget and reports when each lock wait starts and ends.
    ///
    /// # Errors
    /// As [`Self::fill_commit_history`].
    pub fn fill_commit_history_with_wait(
        &self,
        visibility: &SourceVisibility,
        view: &RepositoryView,
        (unit_bytes_max, pool): (usize, Option<&rayon::ThreadPool>),
        wait: HistoryFillWait<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<HistoryFill, RiftError> {
        crate::repository_generation::complete(self.history_in_turns(
            visibility,
            view,
            (unit_bytes_max, pool),
            (wait.budget, wait.waiting),
            cancelled,
        ))
    }

    /// Fills one batch of retained versions per worker turn.
    ///
    /// # Errors
    /// As [`Self::fill_commit_history`].
    pub async fn history_in_turns(
        &self,
        visibility: &SourceVisibility,
        view: &RepositoryView,
        (unit_bytes_max, pool): (usize, Option<&rayon::ThreadPool>),
        (budget, waiting): (Duration, impl Fn(bool)),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<HistoryFill, RiftError> {
        let view = &view.selecting(visibility);
        let mut remaining = Some(budget);
        let mut fill = HistoryFill::default();
        let Some(served) = view.head()? else {
            return Ok(fill);
        };
        let live = view.served_keys(served.id)?;
        let mut commits = BTreeMap::<i64, Vec<(String, usize)>>::new();
        let mut order = Vec::new();
        for version in view.unfilled_versions()? {
            if live.contains(&(version.path.clone(), version.source, version.angular)) {
                continue;
            }
            let paths = commits.entry(version.generation).or_insert_with(|| {
                order.push(version.generation);
                Vec::new()
            });
            paths.push((version.path, version.bytes));
        }
        for generation in order {
            check_cancelled(cancelled)?;
            let versions = commits.remove(&generation).unwrap_or_default();
            let mut batches = Vec::new();
            let mut batch = Vec::new();
            let mut bytes = 0usize;
            for (path, length) in versions {
                if !batch.is_empty() && bytes.saturating_add(length) > HISTORY_FILL_BATCH_BYTES {
                    batches.push(std::mem::take(&mut batch));
                    bytes = 0;
                }
                bytes = bytes.saturating_add(length);
                batch.push(path);
            }
            batches.push(batch);
            let mut filled = 0;
            for paths in batches {
                check_cancelled(cancelled)?;
                let Some(left) = remaining else {
                    fill.unfilled.extend(paths);
                    continue;
                };
                tokio::task::yield_now().await;
                let gaps = view.history_gaps(generation, &paths);
                let rows = compute(view.capacity.as_ref(), || {
                    self.history_rows(&gaps?, (unit_bytes_max, pool), cancelled)
                })
                .await;
                let wait = BusyWait::for_history(left, cancelled, &waiting);
                let written = rows.and_then(|rows| {
                    check_cancelled(cancelled)?;
                    view.fill_history_with_wait(generation, &rows, &wait)
                });
                match written {
                    Ok(count) => filled += count,
                    Err(error) => {
                        check_cancelled(cancelled)?;
                        // The batch keeps no rows, so the next pass reads it again.
                        rift_tracing::warn!(
                            component = "index",
                            operation = "index.history_fill",
                            generation,
                            paths = paths.len(),
                            %error,
                            "a history fill batch took no rows"
                        );
                        fill.unfilled.extend(paths);
                    }
                }
                remaining = wait.remaining();
            }
            fill.commits += usize::from(filled > 0);
            fill.paths += filled;
        }
        Ok(fill)
    }

    /// Derives the rows of one batch of committed versions. A version that yields no
    /// document takes an empty projection, so it is not derived again.
    fn history_rows(
        &self,
        gaps: &[crate::repository_generation::HistoryGap],
        (unit_bytes_max, pool): (usize, Option<&rayon::ThreadPool>),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
        let committed = gaps
            .iter()
            .map(|gap| CommittedFile {
                path: &gap.path,
                source: &gap.source,
                file_key: gap.source_key.clone(),
                angular: gap.angular,
                executable: gap.executable,
            })
            .collect::<Vec<_>>();
        let derive = || self.committed_lexical_rows(&committed, unit_bytes_max, cancelled);
        let mut rows = match pool {
            Some(pool) => pool.install(derive),
            None => derive(),
        }?;
        for gap in gaps {
            if !rows.contains_key(&gap.path) {
                rows.insert(
                    gap.path.clone(),
                    crate::lexical::empty_repository_projection()?,
                );
            }
        }
        Ok(rows)
    }

    fn admit_generation(
        &self,
        path: &Path,
        (files, bytes): (usize, usize),
    ) -> Result<(), RiftError> {
        if files > self.limits().files_max() {
            return errors::index::workspace_too_many_files()
                .path(path)
                .field(SOURCE_FILES_FIELD)
                .observed(files)
                .maximum(self.limits().files_max())
                .fail();
        }
        if bytes > self.limits().workspace_bytes_max() {
            return errors::index::workspace_workspace_too_large()
                .path(path)
                .field(SOURCE_WORKSPACE_SIZE_FIELD)
                .observed(bytes)
                .maximum(self.limits().workspace_bytes_max())
                .fail();
        }
        Ok(())
    }

    fn generation_source(
        &self,
        repository: &Repository,
        before: Option<&TreeFile>,
        file: &TreeFile,
        old: Option<&StoredFile>,
    ) -> Result<Option<String>, RiftError> {
        let path = Path::new(file.path());
        let depth = directory_depth(file.path());
        if depth > self.limits().directory_depth_max() {
            return errors::index::workspace_too_deep()
                .path(path)
                .field("source.directory_depth")
                .observed(depth)
                .maximum(self.limits().directory_depth_max())
                .fail();
        }
        if self.language_policy().excludes_lockfile(path)
            || (self.language_policy().classifies(path)?.is_none()
                && path.file_name().is_none_or(|name| name != "Cargo.toml"))
        {
            return Ok(None);
        }
        if before.is_some_and(|item| item.blob_id() == file.blob_id()) {
            return Ok(old.map(|file| file.source.clone()));
        }
        let bytes = match repository.blob_bytes(file, self.limits().file_bytes_max()) {
            Ok(bytes) => bytes,
            Err(error) if error.slug() == errors::history::blob_too_large::SLUG => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.contains(&0) {
            return Ok(None);
        }
        history_source(path, &bytes)
    }
}

fn history_source(path: &std::path::Path, bytes: &[u8]) -> Result<Option<String>, RiftError> {
    match rift_core::source_text::decode(path, bytes) {
        Ok(text) => Ok(Some(text.into_owned())),
        Err(error) if rift_core::source_text::python_path(path) => Err(error),
        Err(_) => Ok(None),
    }
}

#[test]
fn history_reports_python_cookie_conflicts_and_skips_unrelated_binary_data() {
    use std::path::Path;
    let path = Path::new("conflict.py");
    let conflict = b"\xef\xbb\xbf# coding: latin-1\n";
    assert!(
        history_source(path, conflict)
            .expect_err("BOM")
            .detail()
            .contains("conflict.py")
    );
    assert!(
        history_source(Path::new("other.rs"), b"\xff")
            .expect("skip")
            .is_none()
    );
    assert_eq!(
        history_source(path, b"# coding: latin-1\n# \xe9")
            .expect("source")
            .as_deref(),
        Some("# coding: latin-1\n# é")
    );
}

/// Source bytes one history fill batch reads, derives and commits at most, unless one
/// file alone is larger.
pub(crate) const HISTORY_FILL_BATCH_BYTES: usize = 4 << 20;

/// The pause budget and wait notifications for one history fill.
#[derive(Clone, Copy)]
pub struct HistoryFillWait<'a> {
    /// Time the pass can spend waiting for the repository's write lock.
    pub budget: Duration,
    /// Called with true when a batch starts waiting for the write lock and false when it stops.
    pub waiting: &'a dyn Fn(bool),
}

impl HistoryFillWait<'_> {
    /// The default pause budget of a history fill.
    pub const DEFAULT_BUDGET: Duration = LOCK_WAIT_MAX;
}

impl Default for HistoryFillWait<'_> {
    fn default() -> Self {
        Self {
            budget: Self::DEFAULT_BUDGET,
            waiting: &|_| {},
        }
    }
}

/// What one history fill wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryFill {
    /// Retained commits of which at least one version took rows.
    pub commits: usize,
    /// File versions that took rows.
    pub paths: usize,
    /// Paths of the versions whose batch took no rows, in fill order. The next pass reads
    /// them again.
    pub unfilled: Vec<String>,
}

/// The position of the window's newest commit. Positions count along the first-parent
/// chain, anchored on a commit already retained, so a wider or moved window keeps the
/// order earlier seeds wrote.
fn newest_position(view: &RepositoryView, window: &[WindowCommit]) -> Result<i64, RiftError> {
    for (index, entry) in window.iter().enumerate() {
        if let Some(position) = view.commit_position(&entry.revision().commit_id())? {
            return Ok(position.saturating_add(i64::try_from(index).unwrap_or(i64::MAX)));
        }
    }
    Ok(i64::try_from(window.len())
        .unwrap_or(i64::MAX)
        .saturating_sub(1))
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), RiftError> {
    if cancelled() {
        errors::index::workspace_cancelled().fail()
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod angular_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WorkspaceContentCache, WorkspaceIndexLimits};
    use rift_history::fixture::{commit_all, git, init};
    use rift_protocol::identity::SymbolNamespace;
    use std::collections::BTreeSet;

    /// Moves the modification time of each of `files` below `root` a minute back, so the
    /// Git index the next commit writes is never racy and each clean file names its blob.
    fn settle(root: &std::path::Path, files: &[&str]) -> std::io::Result<()> {
        for file in files {
            std::fs::File::options()
                .write(true)
                .open(root.join(file))?
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))?;
        }
        Ok(())
    }

    #[test]
    fn large_commits_keep_every_replacement_private_across_file_turns()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        let path = |number| format!("item{number}.rs");
        let files = super::super::SEED_BATCH_FILES + 1;
        let old = "fn original() {}";
        let new = "fn revised() {}";
        for number in 0..files {
            std::fs::write(root.join(path(number)), old)?;
        }
        commit_all(root, "first");
        let repository = Repository::open(root)?;
        let first = repository.resolve("HEAD")?.commit_id();
        std::fs::remove_file(root.join(path(0)))?;
        for number in 1..=files {
            std::fs::write(root.join(path(number)), new)?;
        }
        commit_all(root, "second");
        let second = repository.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .ok_or("repository")?;
        let mut turns = 0;
        crate::repository_generation::complete(index.seed_in_turns(
            &visibility,
            2,
            &view,
            || false,
            &mut || {
                assert!(view.commit(&first)?.is_none());
                assert!(view.commit(&second)?.is_none());
                turns += 1;
                Ok(false)
            },
        ))?;
        // A turn before, between and after commits, plus one inside each.
        assert!(turns >= 5, "only {turns} turns");
        for (oid, start, text) in [(&first, 0, old), (&second, 1, new)] {
            let generation = view.commit(oid)?.ok_or("commit")?.id;
            assert_eq!(
                view.generation_size(generation)?,
                (files, files * text.len())
            );
            assert_eq!(view.inventory(generation, files)?.len(), files);
            for number in start..start + files {
                let key = ProjectPath::new(path(number))?;
                let stored = view.file(generation, &key)?.ok_or("file")?;
                assert_eq!(stored.source, text);
            }
        }
        Ok(())
    }

    #[test]
    fn history_fill_has_one_wait_budget_for_multiple_commits()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::cell::Cell;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        for (path, previous) in [
            ("first.rs", None),
            ("second.rs", Some("first.rs")),
            ("current.rs", Some("second.rs")),
        ] {
            if let Some(previous) = previous {
                std::fs::remove_file(root.join(previous))?;
            }
            std::fs::write(root.join(path), "pub fn beacon() {}\n")?;
            settle(root, &[path])?;
            commit_all(root, path);
        }
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 3),
            &|| false
        )?);
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .ok_or("repository view")?;
        let database =
            WorkspaceContentCache::repository_database_path(root)?.ok_or("repository database")?;
        let lock = rusqlite::Connection::open(database)?;
        lock.execute_batch("BEGIN IMMEDIATE")?;

        let unlock = || {
            lock.execute_batch("COMMIT")
                .expect("release the write lock");
        };
        let waits = Cell::new(0);
        let release = || {
            waits.set(waits.get() + 1);
            // A second wait would give this commit a chance to write its rows.
            if waits.get() == 2 {
                unlock();
            }
        };
        let fill = |waiting: &dyn Fn(), cancelled: &(dyn Fn() -> bool + Sync)| {
            index.fill_commit_history_with_wait(
                &visibility,
                &view,
                (bounds.unit_bytes_max, None),
                HistoryFillWait {
                    budget: Duration::from_millis(80),
                    waiting: &|active| {
                        if active {
                            waiting();
                        }
                    },
                },
                cancelled,
            )
        };
        assert_eq!(
            fill(&release, &|| false)?,
            HistoryFill {
                commits: 0,
                paths: 0,
                unfilled: vec!["first.rs".to_owned(), "second.rs".to_owned()],
            },
            "both owed transactions share one wait budget"
        );
        assert_eq!(waits.get(), 1);
        let ended = std::sync::atomic::AtomicBool::new(false);
        let cancelled_at = Cell::new(None);
        let error = fill(
            &|| {
                cancelled_at.set(Some(std::time::Instant::now()));
                ended.store(true, std::sync::atomic::Ordering::Relaxed);
            },
            &|| ended.load(std::sync::atomic::Ordering::Relaxed),
        )
        .expect_err("cancellation ends the lock wait");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert!(cancelled_at.get().ok_or("the fill waited")?.elapsed() < Duration::from_secs(1));

        let filled = fill(&unlock, &|| false)?;
        assert_eq!(filled.paths, 2);
        assert!(filled.unfilled.is_empty());
        Ok(())
    }

    #[test]
    fn history_fill_finds_a_declaration_a_later_commit_removed()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(
            root.join("lib.rs"),
            "pub fn vanished_beacon() {}\npub fn kept_steady() {}\n",
        )?;
        std::fs::write(root.join("other.rs"), "pub fn untouched() {}\n")?;
        settle(root, &["lib.rs", "other.rs"])?;
        commit_all(root, "base");
        let repo = Repository::open(root)?;
        let base = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("lib.rs"), "pub fn kept_steady() {}\n")?;
        settle(root, &["lib.rs"])?;
        commit_all(root, "remove beacon");
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 2),
            &|| false
        )?);
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        let query = ParsedQuery::parse("vanished_beacon")?;
        // Settled files are clean under Git's racy rule, so the checkout names their blobs
        // and only the removed version of lib.rs is filled.
        let fill = index.fill_commit_history(&visibility, &view, (65_536, None), &|| false)?;
        assert_eq!(
            fill,
            HistoryFill {
                commits: 1,
                paths: 1,
                unfilled: Vec::new()
            }
        );
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        let hits = read.search_history(&query, QueryPhase::Broad, None)?;
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit.commit() == base));
        let beacon = hits
            .iter()
            .find(|hit| {
                hit.lexical()
                    .identity()
                    .as_str()
                    .contains("vanished_beacon")
            })
            .expect("the removed declaration answers");
        let declaration = beacon.declaration();
        assert_eq!(declaration.name(), "vanished_beacon");
        assert_eq!(declaration.exact_kind().0, "function");
        assert_eq!(declaration.language().identity_segment(), "rust");
        assert_eq!(declaration.range(), &(0..27));
        // The fill stored the line, and the text is read out of the retained file version.
        assert_eq!(declaration.line(), 1);
        assert_eq!(
            read.history_text(beacon)?.as_deref(),
            Some("pub fn vanished_beacon() {}")
        );
        assert_eq!(
            index.fill_commit_history(&visibility, &view, (65_536, None), &|| false)?,
            HistoryFill::default()
        );
        Ok(())
    }

    /// History answers from the commits retained with the files the asking source policy
    /// admits, so a file a policy excludes never answers under it.
    #[test]
    fn history_answers_from_the_files_its_source_policy_admits()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        let files = ["shown.rs", "hidden.rs"];
        for file in files {
            let name = file.trim_end_matches(".rs");
            let source = format!("pub fn departed_{name}() {{}}\npub fn steady_{name}() {{}}\n");
            std::fs::write(root.join(file), source)?;
        }
        settle(root, &files)?;
        commit_all(root, "base");
        for file in files {
            let name = file.trim_end_matches(".rs");
            std::fs::write(root.join(file), format!("pub fn steady_{name}() {{}}\n"))?;
        }
        settle(root, &files)?;
        commit_all(root, "remove one declaration of each");
        let everything = SourceVisibility::default();
        let narrowed = SourceVisibility::new(Vec::new(), vec!["hidden.rs".to_owned()], true);
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &everything,
            &rift_core::TextFileInclusion::default(),
        )?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&everything, 2),
            &|| false
        )?);
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        index.seed_repository_generations(&narrowed, 2, &view, &|| false)?;
        for (visibility, names) in [
            (&everything, vec!["departed_hidden", "departed_shown"]),
            (&narrowed, vec!["departed_shown"]),
        ] {
            index.fill_commit_history(visibility, &view, (65_536, None), &|| false)?;
            let read = view
                .pin_revision(&index.tree_revision())?
                .expect("served generation")
                .selecting(visibility);
            let query = ParsedQuery::parse("departed")?;
            let found = read
                .search_history(&query, QueryPhase::Broad, None)?
                .iter()
                .map(|hit| hit.declaration().name().to_owned())
                .collect::<BTreeSet<_>>();
            assert!(found.iter().eq(&names), "{found:?} is not {names:?}");
        }
        Ok(())
    }

    #[test]
    fn a_later_fill_finds_a_version_that_left_the_served_tree_after_an_earlier_fill()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(
            root.join("lib.rs"),
            "pub fn steady() {}\npub fn departed_beacon() {}\n",
        )?;
        settle(root, &["lib.rs"])?;
        commit_all(root, "base");
        let base = Repository::open(root)?.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        let sync = || -> Result<WorkspaceIndex, Box<dyn std::error::Error>> {
            let index = WorkspaceIndex::build(
                root,
                WorkspaceIndexLimits::default(),
                &visibility,
                &rift_core::TextFileInclusion::default(),
            )?;
            index.publish_repository_generation(
                "policy",
                bounds,
                false,
                None,
                (&visibility, 2),
                &|| false,
            )?;
            Ok(index)
        };
        let view = || -> Result<RepositoryView, Box<dyn std::error::Error>> {
            Ok(WorkspaceContentCache::default()
                .for_workspace(root)?
                .repository_view(&SymbolNamespace::Local, "policy")?
                .expect("versioned root"))
        };
        let index = sync()?;
        // The served tree holds every version of the only commit, so nothing is filled.
        assert_eq!(
            index.fill_commit_history(&visibility, &view()?, (65_536, None), &|| false)?,
            HistoryFill::default()
        );

        std::fs::write(root.join("lib.rs"), "pub fn steady() {}\n")?;
        settle(root, &["lib.rs"])?;
        commit_all(root, "remove the beacon");
        let index = sync()?;
        let view = view()?;
        assert_eq!(
            index.fill_commit_history(&visibility, &view, (65_536, None), &|| false)?,
            HistoryFill {
                commits: 1,
                paths: 1,
                unfilled: Vec::new()
            }
        );
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        let hits = read.search_history(
            &ParsedQuery::parse("departed_beacon")?,
            QueryPhase::Precise,
            None,
        )?;
        let removed = hits
            .iter()
            .find(|hit| hit.declaration().name() == "departed_beacon")
            .expect("the removed declaration answers");
        assert_eq!(removed.commit(), base);
        Ok(())
    }

    #[test]
    fn a_store_of_an_earlier_commit_layout_is_rebuilt_and_seeded_again()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        commit_all(root, "base");
        let repo = Repository::open(root)?;
        let base = repo.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let seed = || -> Result<RepositoryView, Box<dyn std::error::Error>> {
            let view = WorkspaceContentCache::default()
                .for_workspace(root)?
                .repository_view(&SymbolNamespace::Local, "policy")?
                .expect("versioned root");
            index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
            Ok(view)
        };
        drop(seed()?);
        let path = crate::repository_content::RepositoryContent::path(repo.common_directory());
        rusqlite::Connection::open(&path)?.execute_batch(
            "DROP TABLE repo_commits;
             CREATE TABLE repo_commits(
                scope BLOB NOT NULL, oid TEXT NOT NULL,
                generation INTEGER NOT NULL REFERENCES repo_generations,
                PRIMARY KEY(scope,oid)
             ) WITHOUT ROWID;
             INSERT INTO repo_commits SELECT scope,'stale',id FROM repo_generations;",
        )?;
        let view = seed()?;
        assert_eq!(view.commit_position(&base)?, Some(0));
        assert!(view.commit("stale")?.is_none());
        Ok(())
    }

    #[test]
    fn an_interrupted_amend_keeps_the_old_window_until_the_whole_replacement_is_ready()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(root.join("base.rs"), "fn base() {}")?;
        commit_all(root, "base");
        let repo = Repository::open(root)?;
        let base = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("old.rs"), "fn old() {}")?;
        commit_all(root, "old");
        let old = repo.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .ok_or("repository")?;
        let seed = || index.seed_repository_generations(&visibility, 3, &view, &|| false);
        seed()?;
        std::fs::remove_file(root.join("old.rs"))?;
        std::fs::write(root.join("new.rs"), "fn new() {}")?;
        git(root, &["add", "--all"]);
        git(root, &["commit", "--amend", "-m", "replacement"]);
        let amended = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("new.rs"), "fn changed() {}")?;
        commit_all(root, "later");
        let later = repo.resolve("HEAD")?.commit_id();

        let db = rusqlite::Connection::open(
            WorkspaceContentCache::repository_database_path(root)?.ok_or("database")?,
        )?;
        let prepared = || {
            view.read("count prepared commits", |db| {
                db.query_row("SELECT count(*) FROM repo_stages", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
        };
        let mut stages = Vec::new();
        let interrupted = crate::repository_generation::complete(index.seed_in_turns(
            &visibility,
            3,
            &view,
            || false,
            &mut || {
                // Rewinding template links also yields. Check every turn, and
                // interrupt publication only after both commits are staged.
                assert_eq!(view.commit_position(&old)?, Some(1));
                assert_eq!(view.commit_position(&amended)?, None);
                assert_eq!(view.commit_position(&later)?, None);
                let pending = prepared()?;
                if stages.last() == Some(&pending) {
                    return Ok(false);
                }
                stages.push(pending);
                if pending == 2 {
                    assert!(WorkspaceContentCache::compact_repository(root)?);
                    assert_eq!(prepared()?, 2);
                    db.execute_batch(
                        "CREATE TRIGGER interrupt AFTER INSERT ON repo_commits
                         WHEN (SELECT count(*) FROM repo_commits)=3
                         BEGIN SELECT RAISE(ABORT,'interrupted'); END",
                    )
                    .expect("interrupt the final write");
                }
                Ok(false)
            },
        ));
        assert_eq!(stages, [0, 1, 2]);
        assert_eq!(
            interrupted.expect_err("interrupted").slug(),
            errors::index::database_failed::SLUG
        );
        db.execute_batch("DROP TRIGGER interrupt")?;
        assert_eq!(view.commit_position(&base)?, Some(0));
        assert_eq!(view.commit_position(&old)?, Some(1));
        assert!(view.commit(&amended)?.is_none());
        assert!(WorkspaceContentCache::compact_repository(root)?);
        seed()?;
        assert!(view.commit(&old)?.is_none());
        assert_eq!(view.commit_position(&amended)?, Some(1));
        assert_eq!(view.commit_position(&later)?, Some(2));
        Ok(())
    }

    #[test]
    fn widening_from_b_c_to_a_b_c_restores_the_deletion_in_b()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(root.join("x.rs"), "pub fn x() {}")?;
        std::fs::write(root.join("y.rs"), "pub fn y() {}")?;
        commit_all(root, "A");
        let repo = Repository::open(root)?;
        let a = repo.resolve("HEAD")?.commit_id();
        std::fs::remove_file(root.join("x.rs"))?;
        commit_all(root, "B");
        let b = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("y.rs"), "pub fn changed_y() {}")?;
        commit_all(root, "C");
        let c = repo.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .ok_or("repository")?;
        let first = index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
        let border = view.commit(&b)?.ok_or("B")?;
        assert!(view.commit(&a)?.is_none());
        assert_eq!(view.commit(&c)?, first);

        index.seed_repository_generations(&visibility, 3, &view, &|| false)?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 3),
            &|| false
        )?);
        index.fill_commit_history(&visibility, &view, (bounds.unit_bytes_max, None), &|| false)?;
        for compact in [false, true] {
            if compact {
                assert!(WorkspaceContentCache::compact_repository(root)?);
            }
            let read = view
                .pin_revision(&index.tree_revision())?
                .ok_or("checkout")?;
            let hits = read.search_history(&ParsedQuery::parse("x")?, QueryPhase::Precise, None)?;
            let hit = hits
                .iter()
                .find(|row| row.declaration().name() == "x")
                .ok_or("x")?;
            assert_eq!(hit.commit(), a);
        }
        assert_ne!(view.commit(&b)?.ok_or("rebuilt B")?.id, border.id);
        assert_eq!(view.commit(&c)?, first);
        Ok(())
    }

    #[test]
    fn a_wider_window_keeps_history_naming_the_newest_holding_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(
            root.join("lib.rs"),
            "pub fn first_era() {}\npub fn kept() {}\n",
        )?;
        std::fs::write(root.join("old.rs"), "pub fn shared_old() {}\n")?;
        commit_all(root, "first");
        let repo = Repository::open(root)?;
        let first = repo.resolve("HEAD")?.commit_id();
        std::fs::write(
            root.join("lib.rs"),
            "pub fn middle_era() {}\npub fn kept() {}\n",
        )?;
        commit_all(root, "middle");
        let middle = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("lib.rs"), "pub fn kept() {}\n")?;
        std::fs::remove_file(root.join("old.rs"))?;
        commit_all(root, "last");
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let cache = WorkspaceContentCache::default().for_workspace(root)?;
        let view = cache
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        // The wider window adds the oldest commit after the newest one was
        // written. Their generation ids run in the opposite order to their positions.
        index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
        index.seed_repository_generations(&visibility, 3, &view, &|| false)?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 3),
            &|| false
        )?);
        index.fill_commit_history(&visibility, &view, (65_536, None), &|| false)?;
        // A fold into the last commit would erase its deletion of old.rs.
        assert!(WorkspaceContentCache::compact_repository(root)?);
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        let hits =
            read.search_history(&ParsedQuery::parse("middle_era")?, QueryPhase::Broad, None)?;
        let named = |suffix: &str| {
            hits.iter()
                .find(|hit| hit.lexical().identity().as_str().ends_with(suffix))
                .map(|hit| hit.commit().to_owned())
        };
        assert_eq!(named("/middle_era"), Some(middle.clone()));
        assert_eq!(named("/first_era"), Some(first));
        // Both older commits hold old.rs: the newer of them names it, whatever the order
        // the seeds wrote them in.
        let hits =
            read.search_history(&ParsedQuery::parse("shared_old")?, QueryPhase::Broad, None)?;
        assert_eq!(
            hits.iter()
                .find(|hit| hit.lexical().identity().as_str().ends_with("/shared_old"))
                .map(|hit| hit.commit().to_owned()),
            Some(middle)
        );
        Ok(())
    }

    #[test]
    fn a_match_on_older_wording_names_the_last_revision_that_held_the_declaration()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        let write = |text: &str| -> std::io::Result<()> {
            std::fs::write(root.join("lib.rs"), text)?;
            settle(root, &["lib.rs"])
        };
        write("/// Polishes the obsidian lantern.\npub fn lantern_glow() {}\npub fn kept() {}\n")?;
        std::fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
        settle(root, &["other.rs"])?;
        commit_all(root, "first");
        write("/// Brightens the copper beacon.\npub fn lantern_glow() {}\npub fn kept() {}\n")?;
        commit_all(root, "reword");
        std::fs::write(
            root.join("other.rs"),
            "pub fn other() {}\npub fn more() {}\n",
        )?;
        settle(root, &["other.rs"])?;
        commit_all(root, "unrelated");
        let held = Repository::open(root)?.resolve("HEAD")?.commit_id();
        write("pub fn kept() {}\n")?;
        commit_all(root, "remove");
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 4),
            &|| false
        )?);
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        index.fill_commit_history(&visibility, &view, (65_536, None), &|| false)?;
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        // Only the first version matches. The reworded version still held the function
        // until the commit that removed it, so the last revision is the commit before.
        let hits =
            read.search_history(&ParsedQuery::parse("obsidian")?, QueryPhase::Broad, None)?;
        let glow = hits
            .iter()
            .find(|hit| hit.declaration().name() == "lantern_glow")
            .expect("the older wording answers");
        assert_eq!(glow.commit(), held);
        Ok(())
    }

    #[test]
    fn a_waiting_commit_seed_selects_the_new_default_after_its_peer_releases()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::cell::Cell;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        std::fs::create_dir(&root)?;
        init(&root);
        std::fs::write(root.join("first.rs"), "fn first() {}")?;
        commit_all(&root, "first");
        git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("fixture path")?,
            ],
        );
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            &linked,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let scope = |root: &Path| {
            WorkspaceContentCache::default()
                .for_workspace(root)?
                .repository_view(&SymbolNamespace::Local, "policy")
                .map(|view| view.expect("versioned root"))
        };
        let main = scope(&root)?;
        let peer = scope(&linked)?;
        let repo = Repository::open(&root)?;
        let previous = repo.resolve("HEAD")?.commit_id();
        index.seed_repository_generations(&visibility, 1, &peer, &|| false)?;
        let active = Cell::new(Some(main.claim_commit_seed(&|| false)?));
        let blocked = Cell::new(false);
        let cancelled =
            crate::repository_generation::complete(peer.claim_seed(|| blocked.get(), &mut || {
                blocked.set(true);
                Ok(false)
            }))
            .expect_err("cancellation while another checkout owns the seed");
        assert_eq!(cancelled.slug(), errors::index::workspace_cancelled::SLUG);
        let selected = crate::repository_generation::complete(index.seed_in_turns(
            &visibility,
            1,
            &peer,
            || false,
            &mut || {
                // Release only after try_lock returned WouldBlock.
                if let Some(lock) = active.take() {
                    std::fs::write(root.join("second.rs"), "fn second() {}").expect("fixture");
                    commit_all(&root, "second");
                    drop(lock);
                }
                Ok(false)
            },
        ))?;
        let current = repo.resolve("HEAD")?.commit_id();
        assert!(selected.is_some());
        assert_eq!(selected, peer.commit(&current)?);
        assert!(main.commit(&previous)?.is_none());
        Ok(())
    }

    /// A committed source holding a NUL byte is binary: the seeded generation leaves it
    /// out and keeps the text sources beside it.
    #[test]
    fn a_committed_binary_source_is_left_out_of_the_seeded_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        std::fs::write(root.join("blob.rs"), "pub fn held() {}\0\n")?;
        commit_all(root, "base");
        let commit = Repository::open(root)?.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        index.seed_repository_generations(&visibility, 1, &view, &|| false)?;
        let seeded = view.commit(&commit)?.expect("seeded commit");
        assert!(
            view.file(seeded.id, &ProjectPath::new("blob.rs")?)?
                .is_none()
        );
        let lib = view
            .file(seeded.id, &ProjectPath::new("lib.rs")?)?
            .expect("text source");
        assert_eq!(lib.source, "pub fn beacon() {}\n");
        Ok(())
    }

    /// A name that no project path can spell is left out of its commit alone: the seeded
    /// generations of that commit and of the next one hold every other file.
    #[test]
    fn seeded_generations_leave_out_a_name_no_project_path_spells()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        rift_history::fixture::commit_raw_paths(
            root,
            &[
                (b"bad\\name.rs", "pub fn odd() {}\n"),
                (b"tab\there.txt", "odd\n"),
                (b"kept.rs", "pub fn kept() {}\n"),
            ],
            "refs/heads/main",
        );
        std::fs::write(root.join("kept.rs"), "pub fn kept() {}\n")?;
        std::fs::write(root.join("later.rs"), "pub fn later() {}\n")?;
        commit_all(root, "remove the odd names");
        let repository = Repository::open(root)?;
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
        for (revision, files) in [("HEAD~1", 1), ("HEAD", 2)] {
            let commit = repository.resolve(revision)?.commit_id();
            let seeded = view.commit(&commit)?.expect("seeded commit");
            assert_eq!(view.generation_size(seeded.id)?.0, files, "{revision}");
            let kept = view.file(seeded.id, &ProjectPath::new("kept.rs")?)?;
            assert!(kept.is_some(), "{revision}");
        }
        Ok(())
    }

    /// Two files of a commit can have one path, and the commit serves one of them. When that
    /// one goes, the generation holds the other, as the commit does.
    #[test]
    fn seeded_generations_hold_the_file_a_commit_serves_under_two_spellings()
    -> Result<(), Box<dyn std::error::Error>> {
        const DECOMPOSED: &str = "cafe\u{301}.rs";
        const COMPOSED: &str = "caf\u{e9}.rs";
        let states: [&[(&str, &str)]; 5] = [
            &[(DECOMPOSED, "one.rs")],
            &[(DECOMPOSED, "one.rs"), (COMPOSED, "two.rs")],
            &[(DECOMPOSED, "one.rs")],
            &[(DECOMPOSED, "one.rs"), (COMPOSED, "two.rs")],
            &[(DECOMPOSED, "two.rs")],
        ];
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        git(root, &["config", "core.precomposeUnicode", "false"]);
        std::fs::write(root.join("one.rs"), "pub fn one() {}\n")?;
        std::fs::write(root.join("two.rs"), "pub fn two() {}\n")?;
        commit_all(root, "base");
        let repository = Repository::open(root)?;
        for files in states {
            for name in [DECOMPOSED, COMPOSED] {
                git(root, &["update-index", "--force-remove", name]);
            }
            for (name, text) in files {
                let blob = rift_history::fixture::hash_object(root, text);
                let entry = format!("100644,{blob},{name}");
                git(root, &["update-index", "--add", "--cacheinfo", &entry]);
            }
            git(root, &["commit", "-q", "-m", "change the spellings"]);
        }
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        index.seed_repository_generations(&visibility, states.len(), &view, &|| false)?;
        for back in 0..states.len() {
            let revision = repository.resolve(&format!("HEAD~{back}"))?;
            let seeded = view.commit(&revision.commit_id())?.expect("seeded commit");
            let served = repository
                .tree_file(&revision, COMPOSED)?
                .expect("the commit serves one of the two");
            let held = view.file(seeded.id, &ProjectPath::new(COMPOSED)?)?;
            let held = held.map(|file| file.source.as_bytes().to_vec());
            assert_eq!(held, Some(repository.blob_bytes(&served, 1_024)?), "{back}");
        }
        Ok(())
    }

    #[test]
    fn default_commit_generations_track_mode_changes_removals_and_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        std::fs::write(root.join("gone.rs"), "pub fn retired() {}\n")?;
        commit_all(root, "base");
        let repo = Repository::open(root)?;
        let base = repo.resolve("HEAD")?.commit_id();
        std::fs::remove_file(root.join("gone.rs"))?;
        std::fs::write(root.join("more.rs"), "pub fn more() {}\n")?;
        commit_all(root, "add and remove");
        let middle = repo.resolve("HEAD")?.commit_id();
        git(root, &["update-index", "--chmod=+x", "lib.rs"]);
        git(root, &["commit", "-m", "mode only"]);
        let newest = repo.resolve("HEAD")?.commit_id();
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        let cache = WorkspaceContentCache::default().for_workspace(root)?;
        let view = cache
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        let lib = ProjectPath::new("lib.rs")?;
        let gone = ProjectPath::new("gone.rs")?;
        let error = index
            .seed_repository_generations(&visibility, 3, &view, &|| true)
            .expect_err("cancelled");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert!(view.commit(&base)?.is_none());
        index.seed_repository_generations(&visibility, 3, &view, &|| false)?;
        let a = view.commit(&base)?.expect("base");
        let b = view.commit(&middle)?.expect("second commit");
        let c = view.commit(&newest)?.expect("latest commit");
        assert!(view.file(a.id, &gone)?.is_some());
        assert!(view.file(b.id, &gone)?.is_none());
        assert!(!view.file(b.id, &lib)?.expect("old mode").executable);
        let current = view.file(c.id, &lib)?.expect("new mode");
        assert!(current.executable);
        assert_eq!(current.source, "pub fn beacon() {}\n");
        let db = rusqlite::Connection::open(crate::repository_content::RepositoryContent::path(
            repo.common_directory(),
        ))?;
        for (generation, changes) in [(a.id, 2), (b.id, 2), (c.id, 1)] {
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM repo_paths WHERE generation=?1",
                    [generation],
                    |r| r.get::<_, i64>(0)
                )?,
                changes
            );
        }
        index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
        assert!(view.commit(&base)?.is_none());
        assert_eq!(view.commit(&newest)?, Some(c));
        Ok(())
    }
}
