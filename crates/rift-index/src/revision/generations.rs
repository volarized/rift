//! Imports the retained default branch revisions from immutable Git objects.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::{FileDigest, FileIdentity, ProjectPath, SourceVisibility};
use rift_error::{RiftError, errors};
use rift_history::{Repository, ResolvedRevision, TreeFile, WindowCommit};
use rift_protocol::source::{SOURCE_FILES_FIELD, SOURCE_WORKSPACE_SIZE_FIELD};

use super::{RevisionPaths, directory_depth};
use crate::repository_generation::{
    GenerationChange, GenerationEntry, GenerationFile, GenerationHead, RepositoryView,
};
use crate::workspace::{CommittedFile, WorkspaceIndex};

/// The key of one committed file: its blob id names the bytes, so a checkout whose file
/// is that blob keys it the same without reading it.
fn committed_digest(file: &TreeFile, text: &str) -> FileDigest {
    FileDigest::of_identity(FileIdentity::Blob {
        id: file.blob(),
        length: u64::try_from(text.len()).unwrap_or(u64::MAX),
    })
}

impl WorkspaceIndex {
    /// Imports the retained default branch commits oldest first. The first generation
    /// holds a complete inventory. Later generations replace only changed paths.
    /// Returns the newest generation selected while holding the seed lock.
    ///
    /// # Errors
    /// Returns a Git, index, limit or cancellation error. A failed commit stays unpublished.
    pub fn seed_repository_generations(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        view: &RepositoryView,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<GenerationHead>, RiftError> {
        let _seed = view.claim_commit_seed(cancelled)?;
        let repository = Repository::open(self.root())?;
        let Some(head) = repository.default_branch_head()? else {
            return Ok(None);
        };
        let window = repository.first_parent_window(&head, commits_max)?;
        let paths = RevisionPaths::build(self.root(), visibility)?;
        let mut prior: Option<(ResolvedRevision, GenerationHead)> = None;
        let mut previous_tree = None;
        let mut retained = BTreeSet::new();
        let newest = newest_position(view, &window)?;
        for (index, entry) in window.iter().enumerate().rev() {
            check_cancelled(cancelled)?;
            let revision = entry.revision();
            let oid = revision.commit_id();
            retained.insert(oid.clone());
            if let Some(existing) = view.commit(&oid)? {
                prior = Some((revision.clone(), existing));
                previous_tree = None;
                continue;
            }
            let tree = |rev: &ResolvedRevision| {
                let listed = repository.tree_files(
                    rev,
                    &|path| paths.includes(path),
                    self.limits().revision_tree_entries_max(),
                )?;
                Ok::<_, RiftError>(
                    listed
                        .into_iter()
                        .map(|file| (file.path().to_owned(), file))
                        .collect::<BTreeMap<_, _>>(),
                )
            };
            let older = match (&prior, previous_tree.take()) {
                (_, Some(listed)) => listed,
                (Some((revision, _)), None) => tree(revision)?,
                (None, None) => BTreeMap::new(),
            };
            let listed = tree(revision)?;
            let parent = prior.as_ref().map(|(_, head)| head.id);
            let inventory = parent
                .map(|id| view.inventory(id, self.limits().files_max()))
                .transpose()?
                .unwrap_or_default();
            let mut changes = BTreeMap::<ProjectPath, Option<(String, bool, FileDigest)>>::new();
            let mut admitted = (0usize, 0usize);
            for (path, entry) in &inventory {
                if listed
                    .get(path.as_str())
                    .is_some_and(|file| older.get(path.as_str()) == Some(file))
                {
                    admitted.0 += 1;
                    admitted.1 = admitted.1.saturating_add(entry.bytes);
                } else {
                    changes.insert(path.clone(), None);
                }
            }
            for (path, file) in &listed {
                check_cancelled(cancelled)?;
                let previous = older.get(path);
                if previous == Some(file) {
                    continue;
                }
                let path = ProjectPath::new(path.clone()).map_err(|error| {
                    errors::index::workspace_invalid_path()
                        .path(Path::new(path))
                        .cause(error)
                        .error()
                })?;
                let old = inventory.get(&path);
                if let Some(text) =
                    self.generation_source(&repository, view, parent, previous, file, old)?
                {
                    admitted.0 = admitted.0.saturating_add(1);
                    admitted.1 = admitted.1.saturating_add(text.len());
                    self.admit_generation(Path::new(path.as_str()), admitted)?;
                    let digest = committed_digest(file, &text);
                    changes.insert(path, Some((text, file.executable(), digest)));
                }
            }
            let delta = changes
                .iter()
                .map(|(path, file)| GenerationChange {
                    path,
                    file: file.as_ref().map(|(text, executable, digest)| {
                        GenerationFile::source(text, *digest, *executable)
                    }),
                })
                .collect::<Vec<_>>();
            check_cancelled(cancelled)?;
            let position = newest.saturating_sub(i64::try_from(index).unwrap_or(i64::MAX));
            let next = view.publish_commit_at(&oid, parent, position, &delta)?;
            prior = Some((revision.clone(), next));
            previous_tree = Some(listed);
        }
        check_cancelled(cancelled)?;
        view.retain_commits(&retained)?;
        Ok(prior.map(|(_, generation)| generation))
    }

    /// Derives lexical rows for retained commit file versions that hold none and that
    /// the served generation does not serve. Each pass reads the unfilled versions of every
    /// retained commit again, so a version the served tree held at an earlier pass is
    /// filled once it leaves that tree. The versions are compared by path and the source
    /// key the commit stored; no text is read for them. Runs after the checkout
    /// publication, so a branch switch never pays for it. Each batch of at most 4 MiB of
    /// source commits on its own, so the writer lock is held for one batch at a time. Rows
    /// are derived on `pool` when given. Answers the commits and the paths that took rows.
    ///
    /// A batch whose rows cannot be derived or written is logged, its paths are named in
    /// [`HistoryFill::unfilled`], and the pass goes on; the next pass reads them again.
    ///
    /// # Errors
    /// Returns a storage or cancellation error. Batches written before it stay written.
    pub fn fill_commit_history(
        &self,
        view: &RepositoryView,
        (unit_bytes_max, pool): (usize, Option<&rayon::ThreadPool>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<HistoryFill, RiftError> {
        let mut fill = HistoryFill::default();
        let Some(served) = view.head()? else {
            return Ok(fill);
        };
        let live = view.served_keys(served.id)?;
        let mut commits = BTreeMap::<i64, Vec<(String, usize)>>::new();
        let mut order = Vec::new();
        for version in view.unfilled_versions()? {
            if live.contains(&(version.path.clone(), version.source)) {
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
                let written = self
                    .history_rows(view, generation, &paths, (unit_bytes_max, pool))
                    .and_then(|rows| {
                        check_cancelled(cancelled)?;
                        view.fill_history(generation, &rows)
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
        view: &RepositoryView,
        generation: i64,
        paths: &[String],
        (unit_bytes_max, pool): (usize, Option<&rayon::ThreadPool>),
    ) -> Result<BTreeMap<ProjectPath, Vec<u8>>, RiftError> {
        let gaps = view.history_gaps(generation, paths)?;
        let committed = gaps
            .iter()
            .map(|gap| CommittedFile {
                path: &gap.path,
                source: &gap.source,
                digest: gap.source_digest,
                executable: gap.executable,
            })
            .collect::<Vec<_>>();
        let derive = || self.committed_lexical_rows(&committed, unit_bytes_max);
        let mut rows = match pool {
            Some(pool) => pool.install(derive),
            None => derive(),
        }?;
        for gap in &gaps {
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
        view: &RepositoryView,
        parent: Option<i64>,
        before: Option<&TreeFile>,
        file: &TreeFile,
        old: Option<&GenerationEntry>,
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
        if let Some(parent) = parent
            && before.is_some_and(|item| item.blob_id() == file.blob_id())
        {
            if old.is_none() {
                return Ok(None);
            }
            let key = ProjectPath::new(file.path().to_owned()).map_err(|error| {
                errors::index::workspace_invalid_path()
                    .path(path)
                    .cause(error)
                    .error()
            })?;
            return Ok(view.file(parent, &key)?.map(|file| file.source));
        }
        let bytes = match repository.blob_bytes(file, self.limits().file_bytes_max()) {
            Ok(bytes) => bytes,
            Err(error) if error.slug() == errors::history::blob_too_large::SLUG => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.contains(&0) {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    }
}

/// Source bytes one history fill batch reads, derives and commits at most, unless one
/// file alone is larger.
pub(crate) const HISTORY_FILL_BATCH_BYTES: usize = 4 << 20;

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
mod tests {
    use super::*;
    use crate::{WorkspaceContentCache, WorkspaceIndexLimits};
    use rift_history::fixture::{commit_all, git, init};
    use rift_protocol::identity::SymbolNamespace;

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
            units_max: 100_000,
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
        let fill = index.fill_commit_history(&view, (65_536, None), &|| false)?;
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
        let hits = read.search_history(&query, QueryPhase::Broad, None, 10)?;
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
            index.fill_commit_history(&view, (65_536, None), &|| false)?,
            HistoryFill::default()
        );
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
            units_max: 100_000,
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
            index.fill_commit_history(&view()?, (65_536, None), &|| false)?,
            HistoryFill::default()
        );

        std::fs::write(root.join("lib.rs"), "pub fn steady() {}\n")?;
        settle(root, &["lib.rs"])?;
        commit_all(root, "remove the beacon");
        let index = sync()?;
        let view = view()?;
        assert_eq!(
            index.fill_commit_history(&view, (65_536, None), &|| false)?,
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
            10,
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
        // The wider window adds the oldest commit after the two newer ones: its generation
        // id is the largest, its position the smallest.
        index.seed_repository_generations(&visibility, 2, &view, &|| false)?;
        index.seed_repository_generations(&visibility, 3, &view, &|| false)?;
        let bounds = crate::repository_generation::RepositoryLexicalBounds {
            unit_bytes_max: 65_536,
            units_max: 100_000,
        };
        assert!(index.publish_repository_generation(
            "policy",
            bounds,
            false,
            None,
            (&visibility, 3),
            &|| false
        )?);
        index.fill_commit_history(&view, (65_536, None), &|| false)?;
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        let hits = read.search_history(
            &ParsedQuery::parse("middle_era")?,
            QueryPhase::Broad,
            None,
            10,
        )?;
        let named = |suffix: &str| {
            hits.iter()
                .find(|hit| hit.lexical().identity().as_str().ends_with(suffix))
                .map(|hit| hit.commit().to_owned())
        };
        assert_eq!(named("/middle_era"), Some(middle.clone()));
        assert_eq!(named("/first_era"), Some(first));
        // Both older commits hold old.rs: the newer of them names it, whatever the order
        // the seeds wrote them in.
        let hits = read.search_history(
            &ParsedQuery::parse("shared_old")?,
            QueryPhase::Broad,
            None,
            10,
        )?;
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
            units_max: 100_000,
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
        index.fill_commit_history(&view, (65_536, None), &|| false)?;
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        // Only the first version matches. The reworded version still held the function
        // until the commit that removed it, so the last revision is the commit before.
        let hits = read.search_history(
            &ParsedQuery::parse("obsidian")?,
            QueryPhase::Broad,
            None,
            10,
        )?;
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
        let polls = Cell::new(0);
        let cancelled = peer
            .claim_commit_seed(&|| {
                polls.set(polls.get() + 1);
                polls.get() > 1
            })
            .expect_err("cancellation while another checkout owns the seed");
        assert_eq!(cancelled.slug(), errors::index::workspace_cancelled::SLUG);
        polls.set(0);
        let selected = index.seed_repository_generations(&visibility, 1, &peer, &|| {
            polls.set(polls.get() + 1);
            if polls.get() == 2 {
                std::fs::write(root.join("second.rs"), "fn second() {}").expect("fixture");
                commit_all(&root, "second");
                drop(active.take());
            }
            false
        })?;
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
