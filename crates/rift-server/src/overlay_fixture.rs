//! A linked worktree served over its main checkout's index, beside a whole build of it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rift_core::{LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_all, commit_settled, git, init};
use rift_history::{GitSourceSelection, GitSourceState, Repository, TreeFile};
use rift_index::{
    EarlierTree, WorkspaceBase, WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexPreparation,
    WorkspaceSourcePolicy,
};
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::dependencies::DependenciesConfiguration;

use crate::read::ReadService;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One path of the worktree with the text written there, or `None` for a deleted file.
pub(crate) type Edit = (&'static str, Option<&'static str>);

const MOVED: &str = "def moved():\n    return 4\n";

/// The files both commits hold. The second commit changes the two `kept` files.
const FILES: &[(&str, &str)] = &[
    ("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n"),
    (
        "src/lib.rs",
        "pub mod edited;\npub mod kept;\npub struct Task;\npub fn alpha() {}\nfn main() { alpha(); }\n",
    ),
    ("src/edited.rs", "pub fn edited() -> u8 { 1 }\n"),
    (
        "src/kept.rs",
        "pub fn kept() -> u8 { 1 }\npub fn still() {}\n",
    ),
    ("pkg/kept.py", "def held():\n    return 1\n"),
    ("pkg/gone.py", "def gone():\n    return 3\n"),
    ("pkg/moved.py", MOVED),
    ("pkg/first.py", "def first():\n    return 5\n"),
    ("pkg/second.py", "def second():\n    return 6\n"),
    ("README.md", "# Title\n"),
    ("docs/guide.md", "# Guide\n"),
];

const SECOND_COMMIT: &[(&str, &str)] = &[
    (
        "src/kept.rs",
        "pub fn kept() -> u8 { 2 }\npub fn still() {}\n",
    ),
    ("pkg/kept.py", "def held():\n    return 2\n"),
];

/// The worktrees a layered read is compared over: what each one changes on top of `HEAD`.
pub(crate) const TREES: &[(&str, &[Edit])] = &[
    ("no own change", &[]),
    (
        "a changed file",
        &[(
            "src/edited.rs",
            Some("pub fn edited() -> u8 { 2 }\npub fn added() {}\n"),
        )],
    ),
    ("a deleted file", &[("pkg/gone.py", None)]),
    (
        "a renamed file",
        &[("pkg/moved.py", None), ("pkg/renamed.py", Some(MOVED))],
    ),
];

/// A main checkout and a linked worktree of its `HEAD` with edits on top.
pub(crate) struct LinkedWorktree {
    main: tempfile::TempDir,
    _parent: tempfile::TempDir,
    root: PathBuf,
    /// The time every unedited file was last written at, or an earlier one: Git proves an
    /// unchanged file by a modification time older than its index.
    settled: SystemTime,
    /// How often files were settled. Each time takes a second off `settled`: Git compares whole
    /// seconds, so it keeps the old record of a file that was removed and written again with the
    /// same time, and that record proves nothing where nanoseconds are compared.
    settlings: AtomicU64,
}

impl LinkedWorktree {
    /// A worktree of the two commits every layered read is compared over.
    pub(crate) fn new(edits: &[Edit]) -> TestResult<Self> {
        let worktree = Self::of(&[("first", FILES), ("second", SECOND_COMMIT)])?;
        worktree.edit(edits)?;
        Ok(worktree)
    }

    /// A worktree of `commits`, each its message and the files it writes.
    pub(crate) fn of(commits: &[(&str, &[(&str, &str)])]) -> TestResult<Self> {
        let main = tempfile::tempdir()?;
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("linked");
        init(main.path());
        for (message, files) in commits {
            for (path, text) in *files {
                write(main.path(), path, text)?;
            }
            commit_settled(main.path(), message, files.iter().map(|(path, _)| path));
        }
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                root.to_str().ok_or("worktree path is UTF-8")?,
                "HEAD",
            ],
        );
        let worktree = Self {
            main,
            _parent: parent,
            root,
            settled: SystemTime::now() - Duration::from_secs(60),
            settlings: AtomicU64::new(0),
        };
        let files = commits.iter().flat_map(|(_, files)| files.iter());
        worktree.settle(files.map(|(path, _)| *path))?;
        Ok(worktree)
    }

    /// Makes `edits` to the worktree's files.
    pub(crate) fn edit(&self, edits: &[Edit]) -> TestResult {
        make(&self.root, edits)
    }

    /// Makes `edits` to the main checkout's files.
    pub(crate) fn edit_main(&self, edits: &[Edit]) -> TestResult {
        make(self.main.path(), edits)
    }

    /// Commits what the main checkout holds.
    pub(crate) fn commit_main(&self, message: &str) {
        commit_all(self.main.path(), message);
    }

    /// The commit the main checkout stands on, laid over `base`, an index of that checkout.
    pub(crate) fn commit_over(&self, base: Arc<WorkspaceIndex>) -> TestResult<ReadService> {
        self.commit_after(base, &[])
    }

    /// The commit `revision` names, and its files.
    pub(crate) fn committed(
        &self,
        revision: &str,
    ) -> TestResult<(GitSourceSelection, Vec<TreeFile>)> {
        let root = self.main.path();
        let repository = Repository::open(root)?;
        let commit = GitSourceState::Commit(repository.resolve(revision)?);
        let selected = repository.select_source(commit, None)?;
        let visible = rift_index::RevisionPaths::build(root, &SourceVisibility::default())?;
        let files = selected.files(&|path| visible.includes(path))?;
        Ok((selected, files))
    }

    /// As [`Self::commit_over`], after the trees of `earlier`.
    pub(crate) fn commit_after(
        &self,
        base: Arc<WorkspaceIndex>,
        earlier: &[EarlierTree<'_>],
    ) -> TestResult<ReadService> {
        self.revision_after("HEAD", base, earlier)
    }

    /// The commit `revision` names, laid over `base`, an index of the main checkout.
    pub(crate) fn revision_over(
        &self,
        revision: &str,
        base: Arc<WorkspaceIndex>,
    ) -> TestResult<ReadService> {
        self.revision_after(revision, base, &[])
    }

    fn revision_after(
        &self,
        revision: &str,
        base: Arc<WorkspaceIndex>,
        earlier: &[EarlierTree<'_>],
    ) -> TestResult<ReadService> {
        let limits = WorkspaceIndexLimits::default();
        let index = self.index_after(revision, base, earlier, limits)?;
        serve(self.main.path(), index)
    }

    /// The index of the commit `revision` names over `base`, both built under `limits`.
    pub(crate) fn index_after(
        &self,
        revision: &str,
        base: Arc<WorkspaceIndex>,
        earlier: &[EarlierTree<'_>],
        limits: WorkspaceIndexLimits,
    ) -> TestResult<WorkspaceIndex> {
        let (selected, files) = self.committed(revision)?;
        let index = WorkspaceIndex::of_commit_over(
            (self.main.path(), &WorkspaceBase::new(None, base)),
            earlier,
            &selected,
            (&files, false),
            limits,
            (
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
            ),
            &|| false,
        )?
        .ok_or("the base was built under the same rules")?;
        Ok(index)
    }

    /// Takes `edits` of the main checkout back: `files` holds the text the commit gives each
    /// edited file.
    pub(crate) fn restore_main(
        &self,
        files: &[(&'static str, &'static str)],
        edits: &[Edit],
    ) -> TestResult {
        let committed = edits
            .iter()
            .map(|(edited, _)| {
                let held = files.iter().find(|(path, _)| path == edited);
                (*edited, held.map(|(_, text)| *text))
            })
            .collect::<Vec<_>>();
        self.edit_main(&committed)
    }

    /// Takes `edits` back: `files` holds the text the commit gives each edited file.
    pub(crate) fn restore(&self, files: &[(&str, &str)], edits: &[Edit]) -> TestResult {
        let committed = |edited: &str| files.iter().find(|(path, _)| *path == edited);
        for (path, _) in edits {
            match committed(path) {
                Some((path, text)) => write(&self.root, path, text)?,
                None => std::fs::remove_file(self.root.join(path))?,
            }
        }
        let edited = edits.iter().filter_map(|(path, _)| committed(path));
        self.settle(edited.map(|(path, _)| *path))
    }

    fn settle<'path>(&self, paths: impl Iterator<Item = &'path str>) -> TestResult {
        let earlier = self.settlings.fetch_add(1, Ordering::Relaxed);
        let settled = self.settled - Duration::from_secs(earlier);
        for path in paths {
            std::fs::File::options()
                .write(true)
                .open(self.root.join(path))?
                .set_modified(settled)?;
        }
        git(&self.root, &["update-index", "--refresh"]);
        Ok(())
    }

    /// The index of the main checkout.
    pub(crate) fn main_index(&self) -> TestResult<Arc<WorkspaceIndex>> {
        Ok(Arc::new(whole_index(self.main.path())?))
    }

    /// The main checkout served from an index built whole.
    pub(crate) fn whole_main(&self) -> TestResult<ReadService> {
        serve(self.main.path(), whole_index(self.main.path())?)
    }

    /// The next publication of the main checkout after `current`: the files that moved since
    /// are read, and every other one is shared.
    pub(crate) fn edited_main(&self, current: &ReadService) -> TestResult<ReadService> {
        edited(self.main.path(), current)
    }

    /// The next publication of the worktree after `current`, as [`Self::edited_main`] makes
    /// the one of the main checkout.
    pub(crate) fn edited(&self, current: &ReadService) -> TestResult<ReadService> {
        edited(&self.root, current)
    }

    /// The main checkout's tree laid over `folded`, a whole index folded from an earlier
    /// publication of it.
    pub(crate) fn rebased_main(
        &self,
        current: &ReadService,
        folded: &Arc<WorkspaceIndex>,
    ) -> TestResult<ReadService> {
        rebased(self.main.path(), current, folded)
    }

    /// The worktree's tree laid over `folded`, a whole index of the main checkout.
    pub(crate) fn rebased(
        &self,
        current: &ReadService,
        folded: &Arc<WorkspaceIndex>,
    ) -> TestResult<ReadService> {
        rebased(&self.root, current, folded)
    }

    /// The worktree served over the main checkout's index.
    pub(crate) fn overlay(&self) -> TestResult<ReadService> {
        let service = self.overlay_on(self.main_index()?)?;
        let shared = ProjectPath::new("src/lib.rs")?;
        assert!(service.index().takes_from_base(&shared));
        Ok(service)
    }

    /// The worktree served over `base`, the main checkout's index.
    pub(crate) fn overlay_on(&self, base: Arc<WorkspaceIndex>) -> TestResult<ReadService> {
        let limits = WorkspaceIndexLimits::default();
        let mut preparation = WorkspaceIndexPreparation::new(
            &self.root,
            limits,
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )?;
        assert!(preparation.overlay_on(WorkspaceBase::new(None, base)));
        let total = preparation.discover(&SourceVisibility::default(), &|| false)?;
        let index = preparation.advance_to(total, &|| false)?;
        assert!(index.base().is_some(), "the worktree lies over main");
        serve(&self.root, index)
    }

    /// The same tree served from an index that holds every file.
    pub(crate) fn whole(&self) -> TestResult<ReadService> {
        serve(&self.root, whole_index(&self.root)?)
    }
}

/// The checkout at `root` served from `index`, with no dependency.
fn serve(root: &Path, index: WorkspaceIndex) -> TestResult<ReadService> {
    let policy = WorkspaceSourcePolicy::build_with_languages(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
    )?;
    Ok(ReadService::from_prepared_index(
        index,
        Some(Arc::new(policy)),
        Arc::default(),
        HistoryConfiguration::default(),
        DependenciesConfiguration::default(),
    ))
}

/// The next publication of the checkout at `root` after `current`.
fn edited(root: &Path, current: &ReadService) -> TestResult<ReadService> {
    let changes = rift_index::capture_changes(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        current.index(),
    )?
    .into_changes();
    let edited = current.edited_cancellable(&changes, &|| false)?;
    Ok(edited.with_dependency_context(Arc::default()))
}

/// The tree of the checkout at `root` laid over `folded`.
fn rebased(
    root: &Path,
    current: &ReadService,
    folded: &Arc<WorkspaceIndex>,
) -> TestResult<ReadService> {
    let rebased = current
        .rebased_cancellable(
            root,
            &WorkspaceBase::new(None, Arc::clone(folded)),
            (
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
            ),
            &|| false,
        )?
        .ok_or("the checkout accepts an index folded from the edits of main")?;
    let base = rebased
        .index()
        .base()
        .ok_or("the checkout lies over the fold")?;
    assert!(Arc::ptr_eq(base.index(), folded));
    Ok(rebased.with_dependency_context(Arc::default()))
}

/// Makes `edits` to the files below `root`.
fn make(root: &Path, edits: &[Edit]) -> TestResult {
    for (path, text) in edits {
        match text {
            Some(text) => write(root, path, text)?,
            None => std::fs::remove_file(root.join(path))?,
        }
    }
    Ok(())
}

pub(crate) fn whole_index(root: &Path) -> TestResult<WorkspaceIndex> {
    whole_index_within(root, WorkspaceIndexLimits::default())
}

/// As [`whole_index`], under `limits`.
pub(crate) fn whole_index_within(
    root: &Path,
    limits: WorkspaceIndexLimits,
) -> TestResult<WorkspaceIndex> {
    Ok(WorkspaceIndex::build_with_languages(
        root,
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &LanguageFileSelections::default(),
    )?)
}

fn write(root: &Path, path: &str, text: &str) -> TestResult {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    Ok(std::fs::write(path, text)?)
}

/// Every declaration of a worktree assembles, whichever layer holds its file.
#[test]
fn every_declaration_of_an_overlay_reads_as_in_a_whole_build() -> TestResult {
    let declared = |service: &ReadService| -> TestResult<Vec<serde_json::Value>> {
        let index = service.index();
        let mut rows = Vec::new();
        for file in index.files() {
            for symbol in file.syntax().symbols() {
                let matched = rift_index::SymbolMatch {
                    file,
                    symbol,
                    rank: rift_ranking::IdentifierMatchClass::Substring.into(),
                };
                let (symbol, _) = crate::read::wire_symbol(index, matched)?;
                rows.push(serde_json::json!([file.path().as_str(), symbol]));
            }
        }
        Ok(rows)
    };
    for (tree, edits) in TREES {
        let worktree = LinkedWorktree::new(edits)?;
        assert_eq!(
            declared(&worktree.overlay()?)?,
            declared(&worktree.whole()?)?,
            "{tree}"
        );
    }
    Ok(())
}
