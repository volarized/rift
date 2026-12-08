//! Imports the retained default branch revisions from immutable Git objects.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::{FileIdentity, ProjectPath, SourceVisibility};
use rift_error::{RiftError, errors};
use rift_history::{Repository, ResolvedRevision, TreeFile};
use rift_protocol::source::{SOURCE_FILES_FIELD, SOURCE_WORKSPACE_SIZE_FIELD};

use super::{RevisionPaths, directory_depth};
use crate::repository_generation::{
    GenerationChange, GenerationEntry, GenerationFile, GenerationHead, RepositoryLexicalBounds,
    RepositoryView,
};
use crate::workspace::{CommittedFile, WorkspaceIndex};

/// The identity of one committed file: its blob id names the bytes, so a checkout whose
/// file is that blob keys it the same without reading it.
fn committed_identity(file: &TreeFile, text: &str) -> FileIdentity {
    FileIdentity::Blob {
        id: file.blob(),
        length: u64::try_from(text.len()).unwrap_or(u64::MAX),
    }
}

impl WorkspaceIndex {
    /// Imports the retained default branch commits oldest first. The first generation
    /// holds a complete inventory. Later generations replace only changed paths. Each
    /// changed path carries lexical rows derived from its committed static facts, under
    /// `bounds`, so history search reads every retained commit.
    /// Returns the newest generation selected while holding the seed lock.
    ///
    /// # Errors
    /// Returns a Git, index, limit or cancellation error. A failed commit stays unpublished.
    pub fn seed_repository_generations(
        &self,
        visibility: &SourceVisibility,
        commits_max: usize,
        (view, bounds): (&RepositoryView, RepositoryLexicalBounds),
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
        let writer = view.with_units_max(bounds.units_max);
        for entry in window.iter().rev() {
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
            let mut changes = BTreeMap::<ProjectPath, Option<(String, bool, FileIdentity)>>::new();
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
                    let identity = committed_identity(file, &text);
                    changes.insert(path, Some((text, file.executable(), identity)));
                }
            }
            check_cancelled(cancelled)?;
            let next = self.publish_seeded_commit(&writer, (&oid, parent), &changes, bounds)?;
            prior = Some((revision.clone(), next));
            previous_tree = Some(listed);
        }
        check_cancelled(cancelled)?;
        view.retain_commits(&retained)?;
        Ok(prior.map(|(_, generation)| generation))
    }

    /// Publishes one retained commit with lexical rows derived from its changed paths.
    fn publish_seeded_commit(
        &self,
        writer: &RepositoryView,
        (oid, parent): (&str, Option<i64>),
        changes: &BTreeMap<ProjectPath, Option<(String, bool, FileIdentity)>>,
        bounds: RepositoryLexicalBounds,
    ) -> Result<GenerationHead, RiftError> {
        let committed = changes
            .iter()
            .filter_map(|(path, file)| {
                let (source, executable, identity) = file.as_ref()?;
                Some(CommittedFile {
                    path,
                    source,
                    identity: *identity,
                    executable: *executable,
                })
            })
            .collect::<Vec<_>>();
        let rows = self.committed_lexical_rows(&committed, bounds.unit_bytes_max)?;
        let delta = changes
            .iter()
            .map(|(path, file)| GenerationChange {
                path,
                file: file
                    .as_ref()
                    .map(|(text, executable, identity)| GenerationFile {
                        lexical: Some(rows.get(path).map_or(b"[]", Vec::as_slice)),
                        ..GenerationFile::source(text, identity.digest(), *executable)
                    }),
            })
            .collect::<Vec<_>>();
        writer.publish_commit_with(oid, parent, &delta, crate::repository_lexical::mark_ready)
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

    const BOUNDS: RepositoryLexicalBounds = RepositoryLexicalBounds {
        unit_bytes_max: 65_536,
        units_max: 100_000,
    };

    #[test]
    fn history_finds_a_declaration_a_later_commit_removed() -> Result<(), Box<dyn std::error::Error>>
    {
        use rift_ranking::{ParsedQuery, QueryPhase};

        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root);
        std::fs::write(
            root.join("lib.rs"),
            "pub fn vanished_beacon() {}\npub fn kept_steady() {}\n",
        )?;
        commit_all(root, "base");
        let repo = Repository::open(root)?;
        let base = repo.resolve("HEAD")?.commit_id();
        std::fs::write(root.join("lib.rs"), "pub fn kept_steady() {}\n")?;
        commit_all(root, "remove beacon");
        let visibility = SourceVisibility::default();
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            &rift_core::TextFileInclusion::default(),
        )?;
        assert!(index.publish_repository_generation(
            "policy",
            BOUNDS,
            false,
            None,
            (&visibility, 2),
            &|| false
        )?);
        let view = WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "policy")?
            .expect("versioned root");
        let read = view
            .pin_revision(&index.tree_revision())?
            .expect("served generation");
        let hits = read.search_history(
            &ParsedQuery::parse("vanished_beacon")?,
            QueryPhase::Broad,
            None,
            10,
        )?;
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|hit| hit.commit() == base));
        assert!(hits.iter().any(|hit| {
            hit.lexical()
                .identity()
                .as_str()
                .contains("vanished_beacon")
        }));
        let kept = read.search_history(
            &ParsedQuery::parse("kept_steady")?,
            QueryPhase::Broad,
            None,
            10,
        )?;
        assert!(kept.is_empty());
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
        index.seed_repository_generations(&visibility, 1, (&peer, BOUNDS), &|| false)?;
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
        let selected =
            index.seed_repository_generations(&visibility, 1, (&peer, BOUNDS), &|| {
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
        index.seed_repository_generations(&visibility, 1, (&view, BOUNDS), &|| false)?;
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
            .seed_repository_generations(&visibility, 3, (&view, BOUNDS), &|| true)
            .expect_err("cancelled");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
        assert!(view.commit(&base)?.is_none());
        index.seed_repository_generations(&visibility, 3, (&view, BOUNDS), &|| false)?;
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
        index.seed_repository_generations(&visibility, 2, (&view, BOUNDS), &|| false)?;
        assert!(view.commit(&base)?.is_none());
        assert_eq!(view.commit(&newest)?, Some(c));
        Ok(())
    }
}
