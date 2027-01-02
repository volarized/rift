use std::collections::HashMap;
use std::fs;
use std::path::Path;

use rift_history::fixture::{commit_all, git, hash_object, init, loose_object};
use rift_history_store::{HistoryStore, StoreLocation};

use super::{BuildCheckout, IndexProgress, SyncMode, history, info, prune, state, sync};
use crate::validation::ConfigurationState;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn info_observes_only_the_held_sync_lock_and_never_creates_state() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let state = state::state_directory(root)?;
    let before = info(root)?;
    assert_eq!(before.workspaces.len(), 1);
    assert!(before.workspaces.iter().all(|workspace| !workspace.syncing));
    assert!(!state.exists());
    let lock = state::SyncLock::claim(&state)?;
    assert!(info(root)?.workspaces[0].syncing);
    assert!(state::SyncLock::claim(&state).is_err());
    drop(lock);
    assert!(!info(root)?.workspaces[0].syncing);
    Ok(())
}

/// `rift index info` holds the sync lock in shared mode for a moment. A sync that starts in
/// that moment waits for it and runs.
#[test]
fn a_sync_claims_its_lock_after_an_info_read_lets_go() -> TestResult {
    let directory = tempfile::tempdir()?;
    let state = state::state_directory(directory.path())?;
    drop(state::SyncLock::claim(&state)?);
    let read = fs::File::open(state.join("index-sync.lock"))?;
    read.try_lock_shared()?;
    let (claimed, released) = std::thread::scope(|scope| {
        let claiming = scope.spawn(|| state::SyncLock::claim(&state));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let released = read.unlock();
        (claiming.join(), released)
    });
    released?;
    let _lock = claimed.expect("the claim ends")?;
    assert!(state::sync_running(&state)?);
    Ok(())
}

/// A state file that leaves the folder between its listing and the read of its size, as
/// SQLite's `index-journal` does when a transaction ends, is no failure. Windows keeps the
/// size with the listing, so its answer there is the listed file.
#[test]
fn a_state_file_deleted_after_its_listing_is_no_failure() -> TestResult {
    let directory = tempfile::tempdir()?;
    let journal = directory.path().join("index-journal");
    fs::write(&journal, "journal")?;
    let listed = fs::read_dir(directory.path())?
        .next()
        .ok_or("one entry")??;
    let held = state::listed_metadata(&listed)?.ok_or("the file is there")?;
    assert_eq!(held.len(), 7);
    fs::remove_file(&journal)?;
    let deleted = state::listed_metadata(&listed)?;
    assert_eq!(deleted.is_some(), cfg!(windows));
    Ok(())
}

/// The summed length of the regular files below `directory`.
fn files_bytes(directory: &Path) -> Result<u64, std::io::Error> {
    fs::read_dir(directory)?.try_fold(0, |total, entry| {
        let entry = entry?;
        let data = entry.metadata()?;
        let bytes = if data.is_dir() {
            files_bytes(&entry.path())?
        } else if data.is_file() {
            data.len()
        } else {
            0
        };
        Ok(total + bytes)
    })
}

#[tokio::test]
async fn sync_writes_documentation_pages_while_source_preparation_is_held() -> TestResult {
    let repository = tempfile::tempdir()?;
    let root = repository.path().canonicalize()?;
    fixture(&root)?;
    let held = crate::collection_gate::test_hold::hold(&root);
    let progress = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&progress);
    let sync_root = root.clone();
    let running = tokio::spawn(async move {
        sync(
            &sync_root,
            BuildCheckout::Unversioned,
            (SyncMode::Initial, None),
            &move |event| recorded.lock().expect("progress").push(event),
        )
        .await
    });
    let (pages, source_indexed) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let steps = progress.lock().expect("progress").clone();
            if let Some(pages) = steps.iter().find_map(|step| match step {
                IndexProgress::DocumentationWritten { pages } => Some(*pages),
                _ => None,
            }) {
                return (pages, steps.contains(&IndexProgress::SourceIndexed));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(
        !source_indexed,
        "the source step stays held while the pages are written"
    );
    assert_eq!(pages, 1, "the held preparation read the README page");
    drop(held);
    let synced = running.await??;
    assert_eq!(synced.pages, 1, "the README is the one documentation page");
    assert!(
        progress
            .lock()
            .expect("progress")
            .contains(&IndexProgress::SourceIndexed)
    );
    Ok(())
}

#[test]
fn offline_sync_rebuilds_history_when_the_declaration_limit_changes() -> TestResult {
    use crate::validation::tests::{declaration_configuration, declaration_workspace};

    let directory = declaration_workspace()?;
    let root = directory.path();
    let head = rift_history::Repository::open(root)?
        .resolve("HEAD")?
        .commit_id();
    let workspace = crate::storage::WorkspaceIdentity::open(root)?;
    for (count, expected) in [(2, 2), (1, 0), (3, 2)] {
        let configuration = declaration_configuration(root, count);
        let written = history::sync(
            &workspace,
            &configuration,
            (SyncMode::Initial, None),
            &tokio_util::sync::CancellationToken::new(),
        )?;
        assert_eq!(written, 2, "both commits under a new limit of {count}");
        let revision = history::store_revision(&configuration);
        let store = HistoryStore::open(&StoreLocation::repository(&root.join(".git"), &revision))?;
        let reads = store.reader().connect()?;
        let commit = reads.commit(&head)?.ok_or("missing commit")?;
        assert_eq!(
            reads.changed_owners(&commit)?.len(),
            expected,
            "limit {count}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn sync_builds_counts_and_reuses_or_refreshes_git_revisions() -> TestResult {
    let repository = tempfile::tempdir()?;
    let root = repository.path();
    fixture(root)?;
    let progress = std::sync::Mutex::new(Vec::new());
    let record = |event| progress.lock().expect("progress").push(event);
    let first = sync(
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &record,
    )
    .await?;
    assert_eq!(first.revisions_written, 4);
    assert!(first.counts.symbols >= 2);
    assert!(first.counts.edges >= 1);
    assert!(first.pages >= 1, "the README is a documentation page");
    let (steps, files): (Vec<_>, Vec<_>) = progress
        .lock()
        .expect("progress")
        .iter()
        .copied()
        .partition(|event| !matches!(event, IndexProgress::Files { .. }));
    // The readings are timed; the one the write reports as it ends names every file.
    let Some(IndexProgress::Files { done, total }) = files.last() else {
        panic!("the write reports its files as it ends: {files:?}");
    };
    assert!(*total > 0);
    assert_eq!(done, total);
    // The docs line runs beside the source step, so only the source steps keep an order.
    let source_steps: Vec<_> = steps
        .iter()
        .copied()
        .filter(|step| !matches!(step, IndexProgress::DocumentationWritten { .. }))
        .collect();
    assert_eq!(
        source_steps,
        [
            IndexProgress::SourcePrepared {
                symbols: first.counts.symbols,
                edges: first.counts.edges,
            },
            IndexProgress::SourceIndexed,
        ]
    );
    assert_eq!(
        steps
            .iter()
            .filter(|step| **step == IndexProgress::DocumentationWritten { pages: first.pages })
            .count(),
        1
    );
    let mut indexed = info(root)?;
    assert!(indexed.shared_index_bytes() > 0);
    let workspace = indexed.workspaces.remove(0);
    assert_eq!(workspace.bytes, files_bytes(&root.join(".rift"))?);
    assert_eq!(workspace.counts, Some(first.counts));
    assert!(!workspace.syncing);
    let reused = sync(
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &|_| {},
    )
    .await?;
    assert_eq!(reused.revisions_written, 0);
    let refreshed = sync(
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Full, None),
        &|_| {},
    )
    .await?;
    assert_eq!(refreshed.revisions_written, 4);
    let revision = history::store_revision(&ConfigurationState::accept(root));
    let store = StoreLocation::repository(&root.join(".git"), &revision);
    assert_eq!(held(&store)?.len(), 4);
    let _ = sync(
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &|_| {},
    )
    .await?;
    let retained = held(&store)?;
    assert_eq!(retained.len(), 4);
    assert!(
        retained.contains_key(
            &rift_history::Repository::open(root)?
                .resolve("HEAD")?
                .commit_id()
        )
    );
    Ok(())
}

#[tokio::test]
async fn sync_analyzes_every_selected_revision_across_live_worktrees() -> TestResult {
    let (_runtime, _drain) =
        rift_tracing::TracingRuntime::builder(rift_tracing::StderrAudience::ServerLog)
            .readings()
            .install()?;
    let analyzed = || {
        rift_tracing::process_readings()
            .and_then(|readings| readings.collect().sum("history.revisions", &[]))
            .unwrap_or(0)
    };
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    fs::create_dir(&root)?;
    fixture(&root)?;
    fs::write(root.join("src/extra.rs"), "pub fn extra() {}\n")?;
    commit_all(&root, "revision 4");
    for name in ["first", "second", "third"] {
        let worktree = directory.path().join(name);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                name,
                worktree.to_str().expect("fixture path"),
            ],
        );
        fs::write(worktree.join(format!("{name}.rs")), "pub fn side() {}\n")?;
        commit_all(&worktree, &format!("{name} change"));
    }
    let during = std::sync::Mutex::new(Vec::new());
    let record = |_| during.lock().expect("readings").push(analyzed());

    let synced = sync(
        &root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &record,
    )
    .await?;

    assert_eq!(synced.revisions_written, 8);
    assert_eq!(analyzed(), 8);
    assert!(
        during
            .lock()
            .expect("readings")
            .iter()
            .all(|count| *count <= 8),
        "{during:?}"
    );
    let revision = history::store_revision(&ConfigurationState::accept(&root));
    let retained = held(&StoreLocation::repository(&root.join(".git"), &revision))?;
    assert_eq!(retained.len(), 8);
    assert!(
        retained.contains_key(
            &rift_history::Repository::open(&root)?
                .resolve("HEAD")?
                .commit_id()
        )
    );
    Ok(())
}

#[test]
fn startup_memory_for_offline_sync_comes_from_the_main_worktree() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (directory, root) = linked_worktree_fixture(&["linked"])?;
    let linked = directory.path().canonicalize()?.join("linked");
    fs::write(
        root.join("rift.toml"),
        "[server.limits]\nmemory = '512mb'\n",
    )?;
    let configuration = ConfigurationState::accept(&root);
    let revision = history::store_revision(&configuration);
    let location = StoreLocation::repository(&root.join(".git"), &revision);
    let run = super::SyncRun::over(vec![linked.clone(), root.clone()]);
    let selection = (SyncMode::Initial, None);
    let checkout = BuildCheckout::Unversioned;
    let first = runtime.block_on(super::sync_in(&run, &linked, checkout, selection, &|_| {}))?;
    assert_eq!(first.revisions_written, 4);
    assert_eq!(held(&location)?.len(), 4);
    fs::write(root.join("rift.toml"), "[server.limits]\nmemory = '1gb'\n")?;
    let second = runtime.block_on(super::sync_in(&run, &root, checkout, selection, &|_| {}))?;
    assert_eq!(second.revisions_written, 0);
    Ok(())
}

#[test]
fn startup_memory_selects_the_served_prune_store_after_an_edit() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fixture(&root)?;
    let configuration = ConfigurationState::accept(&root);
    let location =
        StoreLocation::repository(&root.join(".git"), &history::store_revision(&configuration));
    let workspace = std::sync::Arc::new(crate::storage::WorkspaceIdentity::open(&root)?);
    history::sync(
        &workspace,
        &configuration,
        (SyncMode::Initial, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;
    assert_eq!(held(&location)?.len(), 4);
    let lanes = crate::blocking::WorkerLanes::isolated(1);
    fs::write(
        root.join("rift.toml"),
        "[server.limits]\nmemory = '512mb'\n[providers.history]\nmax_revisions = 1\n",
    )?;
    let (result, _) = runtime.block_on(super::prune_served(
        &lanes.read,
        workspace,
        tokio_util::sync::CancellationToken::new(),
        crate::index_prune::PruneJob::for_test(),
    ))?;
    assert_eq!(result.revisions, 3);
    assert_eq!(held(&location)?.len(), 1);
    Ok(())
}

#[test]
fn startup_memory_groups_the_widest_prune_window() -> TestResult {
    let (directory, root) = linked_worktree_fixture(&["linked"])?;
    let linked = directory.path().canonicalize()?.join("linked");
    for (tree, window) in [(&root, 1), (&linked, 4)] {
        fs::write(
            tree.join("rift.toml"),
            format!(
                "[server.limits]\nmemory = '512mb'\n[providers.history]\nstrategy = 'everything'\nmax_revisions = {window}\n"
            ),
        )?;
    }
    let configuration = ConfigurationState::accept(&linked);
    let location =
        StoreLocation::repository(&root.join(".git"), &history::store_revision(&configuration));
    history::sync(
        &crate::storage::WorkspaceIdentity::open(&linked)?,
        &configuration,
        (SyncMode::Initial, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;
    assert_eq!(held(&location)?.len(), 4);
    assert_eq!(prune(&root, &|_, _| {})?.revisions, 0);
    assert_eq!(held(&location)?.len(), 4);
    Ok(())
}

#[test]
fn pruning_keeps_every_selected_revision_in_the_shared_store() -> TestResult {
    // The process also reports sizes while a history writer is open.
    let (_runtime, _drain) =
        rift_tracing::TracingRuntime::builder(rift_tracing::StderrAudience::ServerLog)
            .readings()
            .install()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let worktree = directory.path().join("linked");
    fs::create_dir(&root)?;
    fixture(&root)?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            worktree.to_str().expect("fixture path"),
        ],
    );
    for change in 0..2 {
        fs::write(
            worktree.join("linked.rs"),
            format!("pub fn linked() -> u8 {{ {change} }}\n"),
        )?;
        commit_all(&worktree, &format!("linked change {change}"));
    }
    let default = rift_history::Repository::open(&root)?
        .resolve("HEAD")?
        .commit_id();
    let previous = rift_history::Repository::open(&root)?
        .resolve("HEAD~1")?
        .commit_id();
    let side = rift_history::Repository::open(&worktree)?
        .resolve("HEAD")?
        .commit_id();
    let root_config = ConfigurationState::accept(&root);
    let worktree_config = ConfigurationState::accept(&worktree);
    let worktree_state = state::state_directory(&worktree)?;
    assert_eq!(
        history::sync(
            &crate::storage::WorkspaceIdentity::open(&root)?,
            &root_config,
            (SyncMode::Initial, None),
            &tokio_util::sync::CancellationToken::new(),
        )?,
        6
    );
    let revision = history::store_revision(&worktree_config);
    let shared = StoreLocation::repository(&root.join(".git"), &revision);
    assert_eq!(held(&shared)?.len(), 6);
    fs::create_dir_all(&worktree_state)?;
    fs::write(worktree_state.join("operator-file"), b"keep")?;
    let workspaces = info(&root)?.workspaces;
    assert_eq!(workspaces.len(), 2);
    for workspace in &workspaces {
        let text = workspace.root.to_string_lossy();
        assert!(
            !text.ends_with(std::path::MAIN_SEPARATOR),
            "a worktree root reads without a trailing separator: {text}"
        );
    }

    // Every stored commit is in the configured window, so a prune has nothing to remove.
    let pruned = prune(&root, &|_, _| {})?;

    assert_eq!(pruned.revisions, 0);
    assert!(
        pruned.bytes_after <= pruned.bytes_before,
        "a prune measures after the checkpoint, so removing rows never reads as growth: {pruned:?}"
    );
    assert!(
        pruned.bytes_before > 0 && pruned.bytes_after > 0,
        "{pruned:?}"
    );
    let retained = held(&shared)?;
    assert_eq!(retained.len(), 6);
    for id in [default, previous, side] {
        assert!(retained.contains_key(&id));
    }
    assert_eq!(fs::read(worktree_state.join("operator-file"))?, b"keep");
    Ok(())
}

/// A project with a linked worktree checked out at the commit before the default
/// branch's head, its complete default-branch history synced into the shared store.
fn older_checkout(
    directory: &Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf, StoreLocation), Box<dyn std::error::Error>> {
    let root = directory.join("project");
    let worktree = directory.join("older");
    fs::create_dir(&root)?;
    fixture(&root)?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            worktree.to_str().expect("fixture path"),
            "HEAD~1",
        ],
    );
    let configuration = ConfigurationState::accept(&root);
    history::sync(
        &crate::storage::WorkspaceIdentity::open(&root)?,
        &configuration,
        (SyncMode::Initial, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;
    let shared =
        StoreLocation::repository(&root.join(".git"), &history::store_revision(&configuration));
    assert_eq!(held(&shared)?.len(), 4);
    Ok((root, worktree, shared))
}

#[test]
fn sync_selects_literal_worktree_names_and_absolute_folders() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    fs::create_dir(&root)?;
    fixture(&root)?;
    for name in ["a&b", "a=b", "a#b", "a%41b"] {
        let linked = directory.path().join(name);
        let path = linked.to_str().expect("fixture path");
        git(&root, &["worktree", "add", "--detach", path, "HEAD"]);
        assert_eq!(super::worktree_folder(&root, name)?, linked.canonicalize()?);
        assert_eq!(
            super::project_worktree_folder(&root, name)?,
            linked.canonicalize()?
        );
        assert_eq!(super::worktree_folder(&root, path)?, linked.canonicalize()?);
        assert_eq!(super::worktree_folder(&linked, ".")?, root.canonicalize()?);
    }
    assert!(super::worktree_folder(&root, "relative/absent").is_err());
    Ok(())
}

/// A worktree is found from every folder of its repository, also from one it does not have.
#[test]
fn a_worktree_is_found_from_a_folder_it_does_not_have() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, _shared) = older_checkout(directory.path())?;
    let started = root.join("packages").join("new");
    fs::create_dir_all(&started)?;
    assert_eq!(
        super::worktree_folder(&started, "older")?,
        worktree.canonicalize()?
    );
    assert_eq!(super::worktree_folder(&started, ".")?, root.canonicalize()?);
    Ok(())
}

/// Explicit project selection refuses a checkout that lacks its folder.
#[test]
fn a_worktree_without_the_project_folder_is_refused() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, _worktree, _shared) = older_checkout(directory.path())?;
    let started = root.join("packages").join("new");
    fs::create_dir_all(&started)?;
    let error = super::project_worktree_folder(&started, "older")
        .expect_err("the older checkout lacks this project");
    assert_eq!(
        error.slug(),
        rift_error::errors::server::context_project_folder_missing::SLUG
    );
    assert_eq!(
        super::project_worktree_folder(&started, ".")?,
        started.canonicalize()?
    );
    Ok(())
}

#[test]
fn prune_keeps_a_live_index_and_releases_only_removed_checkouts() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    drop(rift_index::WorkspaceContentCache::default().for_workspace(&root)?);
    let location = rift_index::repository_generation::Location::new(
        &rift_history::Repository::open(&worktree)?,
    )?;
    let registration = location
        .linked_registration()
        .ok_or("linked registration")?;
    lock_and_remove(&root, &worktree)?;
    let db = rusqlite::Connection::open(shared.database())?;
    db.execute(
        "INSERT INTO repo_scopes VALUES(x'01',?1)",
        [rift_analysis::analyzer_revision().0],
    )?;
    db.execute_batch(
        "INSERT INTO repo_generations(id,scope,revision) VALUES(1,x'01','live');
         INSERT INTO repo_payloads VALUES('held',x'01');
         INSERT INTO repo_paths(generation,path,source,executable) VALUES(1,'held.rs','held',0);",
    )?;
    db.execute(
        "INSERT INTO repo_views(scope,registration,generation) VALUES(x'01',?1,1)",
        [registration],
    )?;
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let version = || db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
    let before = version()?;
    assert_eq!(prune(&root, &|_, _| {})?.revisions, 0);
    assert_eq!(version()?, before, "a no-op leaves the index intact");

    db.execute_batch(
        "INSERT INTO repo_generations(id,scope,revision) VALUES(2,x'01','removed');
         INSERT INTO repo_views(scope,registration,generation) VALUES(x'01',randomblob(16),2);
         INSERT INTO repo_payloads VALUES('removed',zeroblob(4194304));
         INSERT INTO repo_paths(generation,path,source,executable) VALUES(2,'gone.rs','removed',0);",
    )?;
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let size = fs::metadata(shared.database())?.len();
    let result = prune(&root, &|_, _| {})?;
    let remaining: (String, i64, String) = db.query_row(
        "SELECT group_concat(revision), (SELECT count(*) FROM repo_views),
                (SELECT group_concat(source_key) FROM repo_payloads) FROM repo_generations",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(remaining, ("live".to_owned(), 1, "held".to_owned()));
    let freed = size.saturating_sub(fs::metadata(shared.database())?.len());
    assert!(freed > 3 * 1024 * 1024, "{freed} bytes returned");
    assert_eq!(result.bytes_before - result.bytes_after, freed);
    Ok(())
}

#[test]
fn prune_rechecks_a_checkout_registered_after_the_first_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, _, shared) = older_checkout(directory.path())?;
    drop(rift_index::WorkspaceContentCache::default().for_workspace(&root)?);
    let db = rusqlite::Connection::open(shared.database())?;
    db.execute(
        "INSERT INTO repo_scopes VALUES(x'01',?1)",
        [rift_analysis::analyzer_revision().0],
    )?;
    db.execute_batch(
        "INSERT INTO repo_generations(id,scope,revision) VALUES(1,x'01','published');
         INSERT INTO repo_views(scope,registration,generation) VALUES(x'01',zeroblob(16),1);",
    )?;
    let marker = root.join(".git/rift-worktree-id");
    super::PruneRun::default().prune(&root, &|_, _| {}, &|step, _| {
        if step == "removing data from deleted worktrees" {
            fs::write(&marker, [0; 16]).expect("publish the checkout marker");
        }
    })?;
    assert_eq!(fs::read(marker)?, [0; 16]);
    let revision: String = db.query_row(
        "SELECT revision FROM repo_generations JOIN repo_views ON repo_views.generation=repo_generations.id",
        [], |row| row.get(0),
    )?;
    assert_eq!(revision, "published");
    Ok(())
}

#[test]
fn prune_reclaims_an_outdated_view_once_and_reports_its_bytes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, _, shared) = older_checkout(directory.path())?;
    drop(rift_index::WorkspaceContentCache::default().for_workspace(&root)?);
    fs::write(root.join(".git/rift-worktree-id"), [0; 16])?;
    let db = rusqlite::Connection::open(shared.database())?;
    db.execute_batch(
        "INSERT INTO repo_scopes VALUES(x'01','previous');
         INSERT INTO repo_generations(id,scope,revision) VALUES(1,x'01','outdated');
         INSERT INTO repo_views(scope,registration,generation) VALUES(x'01',zeroblob(16),1);
         INSERT INTO repo_payloads VALUES('old',zeroblob(4194304));
         INSERT INTO repo_paths(generation,path,source,executable) VALUES(1,'gone.rs','old',0);",
    )?;
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let size = fs::metadata(shared.database())?.len();
    let mut run = super::PruneRun::default();
    let actions = std::cell::RefCell::new(Vec::new());
    let observe = |step, counts: Option<(usize, usize)>| {
        if counts.is_some() {
            return;
        }
        if step != "selecting Git revisions to keep" {
            actions.borrow_mut().push(step);
        }
    };
    let pruned = run.prune(&root, &|_, _| {}, &observe)?;
    assert_eq!(pruned.revisions, 0);
    let remaining: i64 = db.query_row("SELECT count(*) FROM repo_generations", [], |row| {
        row.get(0)
    })?;
    assert_eq!(
        remaining, 0,
        "registered but obsolete generations are retired"
    );
    let freed = size.saturating_sub(fs::metadata(shared.database())?.len());
    assert!(freed > 3 * 1024 * 1024, "{freed} bytes returned");
    assert_eq!(pruned.bytes_before - pruned.bytes_after, freed);
    run.prune(&root, &|_, _| {}, &observe)?;
    assert_eq!(
        *actions.borrow(),
        ["removing outdated index data", "freeing disk space"]
    );
    let version = || db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
    let clean = version()?;
    prune(&root, &|_, _| {})?;
    assert_eq!(version()?, clean);
    Ok(())
}

#[test]
fn prune_protects_the_window_of_an_offline_checkout() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    fs::write(
        root.join("rift.toml"),
        "[providers.history]\nmax_revisions = 1\n",
    )?;
    fs::write(
        worktree.join("rift.toml"),
        "[providers.history]\nmax_revisions = 4\n",
    )?;
    lock_and_remove(&root, &worktree)?;
    let mut run = super::PruneRun::default();
    let pruned = run.prune(&root, &|_, _| {}, &|_, _| {})?;
    assert_eq!(
        held(&shared)?.len(),
        4,
        "keep the offline checkout's whole window"
    );
    assert_eq!(pruned.revisions, 0);
    assert_eq!(run.skipped().len(), 1);
    Ok(())
}

#[test]
fn prune_reads_the_history_window_beside_an_old_profile_setting() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, _shared) = older_checkout(directory.path())?;
    let profile = "[profiles.docs]\nroot = 'docs'\n";
    for tree in [&root, &worktree] {
        fs::create_dir(tree.join("docs"))?;
    }
    fs::write(root.join("rift.toml"), profile)?;
    let configuration = ConfigurationState::accept(&root);
    let shared =
        StoreLocation::repository(&root.join(".git"), &history::store_revision(&configuration));
    history::sync(
        &crate::storage::WorkspaceIdentity::open(&root)?,
        &configuration,
        (SyncMode::Full, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;
    assert_eq!(held(&shared)?.len(), 4);
    fs::write(
        root.join("rift.toml"),
        format!("{profile}[providers.history]\nmax_revisions = 1\n"),
    )?;
    fs::write(
        worktree.join("rift.toml"),
        format!(
            "{profile}[profiles.docs.execution]\nmax_timeout = '30s'\n[providers.history]\nmax_revisions = 3\n"
        ),
    )?;
    assert!(ConfigurationState::accept(&worktree).accepted.is_err());
    let pruned = prune(&root, &|_, _| {})?;
    assert_eq!(pruned.revisions, 1);
    assert_eq!(held(&shared)?.len(), 3);
    Ok(())
}

#[test]
fn pruning_keeps_checkout_history() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    let head = |at: &Path| -> Result<String, rift_error::RiftError> {
        Ok(rift_history::Repository::open(at)?
            .resolve("HEAD")?
            .commit_id())
    };
    let checkouts: std::collections::BTreeSet<_> =
        [head(&root)?, head(&worktree)?].into_iter().collect();
    assert_eq!(
        checkouts.len(),
        2,
        "the linked worktree sits on an older commit"
    );

    let pruned = prune(&root, &|_, _| {})?;

    assert_eq!(pruned.revisions, 0);
    let retained = held(&shared)?;
    assert_eq!(retained.len(), 4);
    for checkout in checkouts {
        assert!(retained.contains_key(&checkout));
    }
    Ok(())
}

/// A sync goes on past a commit whose object Git lacks, and counts the analyzed ones.
#[test]
fn a_sync_goes_on_past_a_commit_it_cannot_analyze() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fixture(root)?;
    fs::write(root.join("side.rs"), "pub fn side() {}\n")?;
    commit_all(root, "add side");
    fs::remove_file(loose_object(root, &hash_object(root, "side.rs")))?;
    let configuration = ConfigurationState::accept(root);

    let written = history::sync(
        &crate::storage::WorkspaceIdentity::open(root)?,
        &configuration,
        (SyncMode::Initial, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;

    assert_eq!(written, 4);
    let revision = history::store_revision(&configuration);
    let stored = held(&StoreLocation::repository(&root.join(".git"), &revision))?;
    let head = rift_history::Repository::open(root)?
        .resolve("HEAD")?
        .commit_id();
    assert_eq!(stored.len(), 5);
    for (id, commit) in stored {
        assert_eq!(commit.failure.is_some(), id == head, "{commit:?}");
    }
    Ok(())
}

#[test]
fn pruning_refuses_a_worktree_whose_checkout_cannot_be_read_and_keeps_the_store() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, _worktree, shared) = older_checkout(directory.path())?;
    // The linked worktree's HEAD names a commit the repository lacks.
    fs::write(
        root.join(".git/worktrees/older/HEAD"),
        "0123456789012345678901234567890123456789\n",
    )?;

    let error = prune(&root, &|_, _| {}).expect_err("an unreadable checkout refuses");

    assert_eq!(error.slug(), rift_error::errors::history::storage::SLUG);
    assert_eq!(held(&shared)?.len(), 4);
    Ok(())
}

/// A linked worktree widened its window after planning but before the writer turn.
#[test]
fn a_waiting_prune_cannot_trim_a_changed_window() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, linked, shared) = older_checkout(directory.path())?;
    for at in [&root, &linked] {
        fs::write(
            at.join("rift.toml"),
            "[providers.history]\nmax_revisions = 1\n",
        )?;
    }
    let before = held(&shared)?;
    let result = super::PruneRun::default().prune_with(
        &root,
        None,
        &|_, _| {},
        &|_, _| {},
        &tokio_util::sync::CancellationToken::new(),
        &|location, scope| {
            fs::remove_file(linked.join("rift.toml")).expect("restore the wider window");
            let store = HistoryStore::open(&location)?;
            let mut writer = history::prune_writer(&store)?;
            let keep = scope.keep(&writer, &|_| {})?;
            Ok(history::trim_with_writer(keep.as_ref(), &mut writer)?.revisions)
        },
    );
    let error = result.expect_err("the writer refuses the outdated plan");
    assert!(error.to_string().contains("settings changed"), "{error}");
    assert_eq!(held(&shared)?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn prune_revalidation_does_not_wait_for_a_configuration_pipe() -> TestResult {
    use std::sync::mpsc;
    use std::time::Duration;

    let directory = tempfile::tempdir()?;
    let (root, linked, shared) = older_checkout(directory.path())?;
    for at in [&root, &linked] {
        fs::write(
            at.join("rift.toml"),
            "[providers.history]\nmax_revisions = 1\n",
        )?;
    }
    let before = held(&shared)?;
    let result = super::PruneRun::default().prune_with(
        &root,
        None,
        &|_, _| {},
        &|_, _| {},
        &tokio_util::sync::CancellationToken::new(),
        &|location, scope| {
            let path = linked.join("rift.toml");
            fs::remove_file(&path).expect("replace configuration");
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).expect("configuration pipe");
            let store = HistoryStore::open(&location)?;
            let writer = history::prune_writer(&store)?;
            let (done, finished) = mpsc::channel();
            std::thread::scope(|threads| {
                // Unblock a regressed reader so the test cannot strand the writer.
                let rescue = threads.spawn(move || {
                    if finished.recv_timeout(Duration::from_secs(5)).is_err() {
                        drop(fs::File::options().read(true).write(true).open(&path));
                        panic!("prune waited on a FIFO");
                    }
                });
                let result = scope.keep(&writer, &|_| {});
                done.send(()).expect("revalidation finished");
                rescue.join().expect("no reader needed a writer");
                result.map(|_| 0)
            })
        },
    );
    let error = result.expect_err("the linked configuration changed");
    assert!(error.to_string().contains("settings changed"), "{error}");
    assert_eq!(held(&shared)?, before);
    Ok(())
}

/// A prune keeps what any worktree sharing the store selects, and the commit each live
/// worktree has checked out.
#[test]
fn a_prune_keeps_the_widest_configured_window_of_the_worktrees() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    let checkouts = [&root, &worktree].map(|at| -> Result<String, rift_error::RiftError> {
        Ok(rift_history::Repository::open(at)?
            .resolve("HEAD")?
            .commit_id())
    });
    let narrow = |at: &Path| {
        fs::write(
            at.join("rift.toml"),
            "[providers.history]\nmax_revisions = 1\n",
        )
    };
    for narrowed in [&root, &worktree] {
        narrow(narrowed)?;
        assert_eq!(prune(&root, &|_, _| {})?.revisions, 0);
        fs::remove_file(narrowed.join("rift.toml"))?;
    }
    narrow(&root)?;
    narrow(&worktree)?;

    let pruned = prune(&root, &|_, _| {})?;

    assert_eq!(pruned.revisions, 2);
    let retained = held(&shared)?;
    assert_eq!(retained.len(), 2);
    for checkout in checkouts {
        assert!(retained.contains_key(&checkout?));
    }
    Ok(())
}

#[tokio::test]
async fn a_sync_limit_bounds_the_revisions_and_refuses_values_out_of_range() -> TestResult {
    let repository = tempfile::tempdir()?;
    let root = repository.path();
    fixture(root)?;
    let bounded = async |max_revisions| {
        let mode = (SyncMode::Initial, max_revisions);
        sync(root, BuildCheckout::Unversioned, mode, &|_| {}).await
    };
    for refused in [0, 100_001] {
        let error = bounded(Some(refused)).await.expect_err("out of range");
        assert!(
            error
                .to_string()
                .contains("a revision limit from 1 to 100000"),
            "{error}"
        );
    }

    assert_eq!(bounded(Some(2)).await?.revisions_written, 2);

    let revision = history::store_revision(&ConfigurationState::accept(root));
    let store = StoreLocation::repository(&root.join(".git"), &revision);
    assert_eq!(held(&store)?.len(), 2);
    assert_eq!(
        bounded(None).await?.revisions_written,
        2,
        "a sync without a limit fills the configured window"
    );
    assert_eq!(held(&store)?.len(), 4);
    Ok(())
}

fn held(
    location: &StoreLocation,
) -> Result<HashMap<String, rift_history_store::HeldCommit>, rift_error::RiftError> {
    HistoryStore::open(location)?.reader().connect()?.held()
}

fn fixture(root: &Path) -> TestResult {
    init(root);
    fs::write(root.join(".gitignore"), ".rift/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"example\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("README.md"), "# Example\n\nCalls beacon.\n")?;
    for step in 0..4 {
        fs::write(
            root.join("src/lib.rs"),
            format!("pub fn beacon() -> u8 {{ {step} }}\npub fn caller() -> u8 {{ beacon() }}\n"),
        )?;
        commit_all(root, &format!("revision {step}"));
    }
    Ok(())
}

/// A history fill that finds the repository store locked keeps no rows. The sync answers
/// the versions it left in a `HistoryUnfilled` warning, and the next sync fills them.
#[tokio::test]
async fn a_locked_store_leaves_history_unfilled_until_the_next_sync() -> TestResult {
    use super::{SyncRun, SyncWarning, SyncWarningKind, sync_in};

    let repository = tempfile::tempdir()?;
    let root = repository.path();
    fixture(root)?;
    // Fill symbol timelines before the source-history lock probe. Both fills share
    // the database, and contribution analysis also reads its cached source facts.
    let history_root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        super::history::sync(
            &crate::storage::WorkspaceIdentity::open(&history_root)?,
            &crate::validation::ConfigurationState::accept(&history_root),
            (SyncMode::Initial, None),
            &tokio_util::sync::CancellationToken::new(),
        )
    })
    .await??;
    let store =
        rift_index::WorkspaceContentCache::repository_database_path(root)?.ok_or("Git database")?;
    let history = |warnings: &[SyncWarning]| {
        warnings
            .iter()
            .filter(|warning| warning.kind == SyncWarningKind::HistoryUnfilled)
            .cloned()
            .collect::<Vec<_>>()
    };
    let versions = || -> rusqlite::Result<i64> {
        rusqlite::Connection::open(&store)?.query_row(
            "SELECT count(*) FROM repo_history_versions",
            [],
            |row| row.get(0),
        )
    };
    // Another writer takes the store once the publication landed, before the fill runs.
    let holder = std::sync::Mutex::new(None);
    let notices = std::sync::atomic::AtomicUsize::new(0);
    let lock = |event| {
        if event == IndexProgress::SourceIndexed {
            let connection = rusqlite::Connection::open(&store).expect("repository store");
            connection
                .execute_batch("BEGIN IMMEDIATE")
                .expect("the store's write lock");
            *holder.lock().expect("holder") = Some(connection);
        }
        if event == IndexProgress::WaitingForIndexWriter {
            notices.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let run = SyncRun {
        history_wait: std::time::Duration::from_millis(100),
        ..SyncRun::default()
    };
    let locked = sync_in(
        &run,
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &lock,
    )
    .await?;
    drop(holder.lock().expect("holder").take());
    assert_eq!(notices.load(std::sync::atomic::Ordering::Relaxed), 1);
    let unfilled = history(&locked.warnings);
    assert_eq!(unfilled.len(), 1, "{unfilled:?}");
    assert!(unfilled[0].paths.iter().any(|path| path == "src/lib.rs"));
    assert_eq!(versions()?, 0);

    let events = std::sync::Mutex::new(Vec::new());
    let filled = sync(
        root,
        BuildCheckout::Unversioned,
        (SyncMode::Initial, None),
        &|event| {
            lock(event);
            if event == IndexProgress::WaitingForIndexWriter {
                drop(holder.lock().expect("holder").take());
            }
            if matches!(
                event,
                IndexProgress::WaitingForIndexWriter | IndexProgress::IndexWriterWaitEnded
            ) {
                events.lock().expect("progress").push(event);
            }
        },
    )
    .await?;
    let events = events.into_inner().expect("progress");
    assert_eq!(
        events,
        [
            IndexProgress::WaitingForIndexWriter,
            IndexProgress::IndexWriterWaitEnded,
        ]
    );
    assert_eq!(history(&filled.warnings), []);
    assert!(versions()? > 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_source_history_and_workspace_open_the_same_fresh_wal_database() -> TestResult {
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use rift_index::{DatabaseName, DatabasePool, WorkspaceContentCache, WorkspaceDatabase};

    let root = tempfile::tempdir()?;
    init(root.path());
    let db = WorkspaceContentCache::repository_database_path(root.path())?.ok_or("Git database")?;
    std::fs::create_dir_all(db.parent().ok_or("Git state directory")?)?;
    assert!(!db.exists());
    let history = StoreLocation::repository(&root.path().join(".git"), "policy");
    let gate = Arc::new(Barrier::new(3));
    let source_gate = Arc::clone(&gate);
    let root_path = root.path().to_owned();
    let source = tokio::task::spawn_blocking(move || {
        source_gate.wait();
        WorkspaceContentCache::default().for_workspace(&root_path)
    });
    let history_gate = Arc::clone(&gate);
    let history_database = history.database().clone();
    let stored = tokio::task::spawn_blocking(move || {
        history_gate.wait();
        HistoryStore::open(&history)
    });
    gate.wait();
    // The default of `search.timeouts.database`.
    let pooled =
        WorkspaceDatabase::open(&db, DatabaseName::Index, DatabasePool::new(2, 5_000)).await?;
    let _source = source.await??;
    let _history = stored.await??;
    assert_eq!(db.canonicalize()?, history_database.canonicalize()?);
    let connection = rusqlite::Connection::open(db)?;
    assert_eq!(
        connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?,
        "wal"
    );
    let tables: u32 = connection.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name IN (
            'source_syntax', 'repo_generations', 'history_scopes', 'documentation_sources')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 4);
    pooled
        .shutdown(tokio::time::Instant::now() + Duration::from_secs(5))
        .await?;
    Ok(())
}

#[test]
fn current_info_lists_the_project_and_its_registered_projects_by_name_without_worktrees()
-> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let worktree = directory.path().join("linked");
    let registered = directory.path().join("docs");
    fs::create_dir(&root)?;
    fs::create_dir(&registered)?;
    init(&root);
    fs::write(root.join(".gitignore"), ".rift/\n")?;
    fs::write(root.join("rift.toml"), "[projects]\ndocs = \"../docs\"\n")?;
    commit_all(&root, "configuration");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            worktree.to_str().expect("fixture path"),
        ],
    );
    let rows = |info: super::IndexInfo| {
        info.workspaces
            .into_iter()
            .map(|workspace| (workspace.root, workspace.name))
            .collect::<Vec<_>>()
    };
    let root = root.canonicalize()?;
    let registered = registered.canonicalize()?;
    assert_eq!(
        rows(super::current_info(&root, None)?),
        [
            (root.clone(), None),
            (registered.clone(), Some("docs".to_owned()))
        ]
    );
    let all = rows(super::served_info(&root, None)?);
    assert!(all.contains(&(worktree.canonicalize()?, None)), "{all:?}");
    assert!(all.contains(&(registered, None)), "{all:?}");
    Ok(())
}

#[test]
fn current_info_reads_own_sizes_for_projects_and_their_profiles() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    for folder in ["cloud", "oss/dev", "oss/docs"] {
        fs::create_dir_all(root.join(folder))?;
    }
    fs::write(
        root.join("rift.toml"),
        "[projects]\noss = 'oss'\n[profiles.cloud]\nroot = 'cloud'\n",
    )?;
    fs::write(
        root.join("oss/rift.toml"),
        "[profiles.dev]\nroot = 'dev'\n[profiles.docs]\nroot = 'docs'\n",
    )?;
    for (folder, symbols, edges) in [
        ("", 151_711, 2_323),
        ("oss", 300_152, 195_661),
        ("oss/dev", 2_958, 14_167),
    ] {
        let state = state::state_directory(&root.join(folder))?;
        fs::create_dir_all(&state)?;
        fs::write(rift_index::DatabaseName::Index.path(&state), b"index")?;
        state::write_counts(
            &state,
            &super::IndexCounts {
                revision: "fixture".to_owned(),
                symbols,
                edges,
            },
        )?;
    }
    let info = super::current_info(root, None)?;
    let names: Vec<_> = info
        .workspaces
        .iter()
        .map(|row| row.name.as_deref())
        .collect();
    assert_eq!(
        names,
        [
            None,
            Some(":cloud"),
            Some("oss"),
            Some("oss:dev"),
            Some("oss:docs")
        ]
    );
    for row in &info.workspaces {
        let state = row.root.join(".rift");
        assert_eq!(
            row.bytes,
            if state.exists() {
                files_bytes(&state)?
            } else {
                0
            }
        );
    }
    assert_eq!(
        info.workspaces[0].counts,
        Some(super::IndexCounts {
            revision: "fixture".to_owned(),
            symbols: 151_711,
            edges: 2_323
        })
    );
    assert_eq!(
        info.workspaces[2].counts,
        Some(super::IndexCounts {
            revision: "fixture".to_owned(),
            symbols: 300_152,
            edges: 195_661
        })
    );
    assert_eq!(info.workspaces[1].bytes, 0);
    assert_eq!(info.workspaces[4].bytes, 0);
    Ok(())
}

/// Locks the linked worktree at `worktree` and removes its folder, as on a detached disk.
fn lock_and_remove(root: &Path, worktree: &Path) -> TestResult {
    git(
        root,
        &["worktree", "lock", worktree.to_str().expect("fixture path")],
    );
    fs::remove_dir_all(worktree)?;
    Ok(())
}

#[test]
fn pruning_keeps_a_locked_worktrees_checkout_after_its_folder_is_gone() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    let repository = rift_history::Repository::open(&root)?;
    let checkouts: std::collections::BTreeSet<_> = [
        repository.resolve("HEAD")?.commit_id(),
        repository.resolve("HEAD~1")?.commit_id(),
    ]
    .into_iter()
    .collect();
    drop(repository);
    lock_and_remove(&root, &worktree)?;

    let pruned = prune(&root, &|_, _| {})?;

    assert_eq!(pruned.revisions, 0);
    let retained = held(&shared)?;
    assert_eq!(retained.len(), 4);
    for checkout in checkouts {
        assert!(retained.contains_key(&checkout));
    }
    Ok(())
}

#[test]
fn prune_protects_shared_history_when_a_window_is_invalid() -> TestResult {
    prune_older_checkout("[providers.history]\nmax_revisions = 'many'\n", true)
}

#[test]
fn pruning_keeps_both_checkouts_when_a_worktree_has_a_removed_setting() -> TestResult {
    prune_older_checkout("[search.vector]\ndisabled = false\n", false)
}

fn prune_older_checkout(older: &str, invalid_window: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let worktree = directory.path().join("older");
    fs::create_dir(&root)?;
    fixture(&root)?;
    fs::write(root.join("rift.toml"), older)?;
    commit_all(&root, "older configuration");
    fs::write(root.join("rift.toml"), "[telemetry]\ndisabled = true\n")?;
    commit_all(&root, "accepted configuration");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            worktree.to_str().expect("fixture path"),
            "HEAD~1",
        ],
    );
    assert!(
        ConfigurationState::accept(&worktree).accepted.is_err(),
        "the linked worktree checks out the refused configuration"
    );
    let configuration = ConfigurationState::accept(&root);
    assert!(
        configuration.accepted.is_ok(),
        "the default branch's configuration accepts"
    );
    history::sync(
        &crate::storage::WorkspaceIdentity::open(&root)?,
        &configuration,
        (SyncMode::Initial, None),
        &tokio_util::sync::CancellationToken::new(),
    )?;
    let shared =
        StoreLocation::repository(&root.join(".git"), &history::store_revision(&configuration));
    assert_eq!(held(&shared)?.len(), 6);
    let repository = rift_history::Repository::open(&root)?;
    let checkouts: std::collections::BTreeSet<_> = [
        repository.resolve("HEAD")?.commit_id(),
        repository.resolve("HEAD~1")?.commit_id(),
    ]
    .into_iter()
    .collect();
    drop(repository);
    let visits = std::sync::Mutex::new(Vec::new());

    if invalid_window {
        fs::write(
            root.join("rift.toml"),
            "[providers.history]\nmax_revisions = 1\n",
        )?;
    }
    assert_eq!(
        rift_server::load_history_configuration(&worktree).is_err(),
        invalid_window
    );
    let mut run = super::PruneRun::default();
    let pruned = run.prune(
        &root,
        &|visited, total| {
            visits.lock().expect("visits").push((visited, total));
        },
        &|_, _| {},
    )?;
    assert_eq!(run.skipped().len(), usize::from(invalid_window));
    assert_eq!(*visits.lock().expect("visits"), [(1, 2), (2, 2)]);
    assert_eq!(pruned.revisions, 0, "{pruned:?}");
    // A removed search setting still allows the linked worktree's full history window.
    // An invalid history window protects the whole store.
    let retained = held(&shared)?;
    assert_eq!(retained.len(), 6);
    for checkout in checkouts {
        assert!(retained.contains_key(&checkout));
    }
    Ok(())
}

/// Which commits a repository moved to reftable references still uses cannot be read: a
/// prune leaves its history store whole and still drops the state of a removed worktree.
#[test]
fn pruning_keeps_the_history_store_of_a_reftable_repository_and_prunes_the_rest() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, _worktree, shared) = older_checkout(directory.path())?;
    let removed = root.join(".git/.rift/worktree-state/linked-removed.json");
    fs::create_dir_all(removed.parent().ok_or("the records folder")?)?;
    fs::write(&removed, "")?;
    // The settings a migration leaves; the installed Git may be too old to migrate.
    git(&root, &["config", "core.repositoryformatversion", "1"]);
    git(&root, &["config", "extensions.refStorage", "reftable"]);

    let pruned = prune(&root, &|_, _| {})?;

    assert!(pruned.history_kept, "{pruned:?}");
    assert_eq!(pruned.revisions, 0);
    assert_eq!(held(&shared)?.len(), 4);
    assert!(!removed.exists());
    Ok(())
}

#[test]
fn pruning_refuses_a_refused_configuration_at_the_served_root_and_keeps_the_store() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    fs::write(
        root.join("rift.toml"),
        "[execution]\nmax_codes = \"16kb\"\n",
    )?;
    assert!(
        ConfigurationState::accept(&worktree).accepted.is_ok(),
        "the linked worktree's configuration accepts"
    );

    let error = prune(&root, &|_, _| {}).expect_err("the served tree's refusal refuses");

    assert_eq!(
        error.slug(),
        rift_error::errors::core::configuration_malformed::SLUG
    );
    assert_eq!(held(&shared)?.len(), 4);
    Ok(())
}

#[test]
fn pruning_refuses_a_locked_worktree_whose_checkout_cannot_be_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, worktree, shared) = older_checkout(directory.path())?;
    lock_and_remove(&root, &worktree)?;
    fs::write(
        root.join(".git/worktrees/older/HEAD"),
        "0123456789012345678901234567890123456789\n",
    )?;

    let error = prune(&root, &|_, _| {}).expect_err("an unreadable checkout refuses");

    assert_eq!(error.slug(), rift_error::errors::history::storage::SLUG);
    assert_eq!(held(&shared)?.len(), 4);
    Ok(())
}

fn linked_worktree_fixture(
    names: &[&str],
) -> Result<(tempfile::TempDir, std::path::PathBuf), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?.join("main");
    fs::create_dir(&root)?;
    fixture(&root)?;
    for name in names {
        let linked = root.parent().expect("parent").join(name);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                name,
                linked.to_str().expect("utf8"),
            ],
        );
    }
    Ok((directory, root))
}

#[test]
fn worktree_state_without_a_record_is_not_indexed_and_creates_nothing() -> TestResult {
    let (_directory, root) = linked_worktree_fixture(&["agent-a"])?;
    let entries = super::worktree_states(&root)?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, None);
    assert_eq!(entries[1].name.as_deref(), Some("agent-a"));
    assert!(
        entries
            .iter()
            .all(|entry| entry.state == super::WorktreeState::NotIndexed)
    );
    assert!(!root.join(".git/.rift/worktree-state").exists());
    Ok(())
}

#[test]
fn worktree_states_read_back_each_state_newest_first_after_the_main_worktree() -> TestResult {
    use super::{WorktreeRecord, WorktreeState};
    let (_directory, root) = linked_worktree_fixture(&["agent-a", "codex-1", "agent-b"])?;
    let edited = root.join("edited.rs");
    fs::write(&edited, "pub fn edited() {}\n")?;
    let stat = rift_core::FileStat::of(&fs::symlink_metadata(&edited)?);
    let records = [
        (
            None,
            10,
            WorktreeState::Indexed {
                head: "038ba410".to_owned(),
                indexed_at: 9,
                tree: Some(std::collections::BTreeMap::from([
                    ("edited.rs".to_owned(), Some(stat)),
                    ("removed.rs".to_owned(), None),
                ])),
                symbols: 98402,
                edges: 301_870,
            },
        ),
        (Some("agent-a"), 50, WorktreeState::Queued),
        (Some("codex-1"), 70, WorktreeState::Indexing { percent: 40 }),
        (Some("agent-b"), 30, WorktreeState::NotIndexed),
    ];
    let live = super::worktree_states(&root)?;
    for (name, activity, state) in &records {
        let created = live
            .iter()
            .find(|entry| entry.name.as_deref() == *name)
            .and_then(|entry| entry.created);
        super::write_worktree_record(
            &root,
            &WorktreeRecord {
                name: name.map(str::to_owned),
                created,
                activity: *activity,
                state: state.clone(),
                built: None,
            },
        )?;
    }
    let entries = super::worktree_states(&root)?;
    let read: Vec<_> = entries
        .iter()
        .map(|entry| (entry.name.as_deref(), entry.activity, entry.state.clone()))
        .collect();
    assert_eq!(
        read,
        vec![
            (None, 10, records[0].2.clone()),
            (Some("codex-1"), 70, records[2].2.clone()),
            (Some("agent-a"), 50, records[1].2.clone()),
            (Some("agent-b"), 30, records[3].2.clone()),
        ]
    );
    Ok(())
}

#[test]
fn prune_worktree_records_keeps_an_offline_worktree() -> TestResult {
    use super::WorktreeState;
    let (directory, root) = linked_worktree_fixture(&["agent-a"])?;
    let linked = directory.path().join("agent-a");
    let offline = directory.path().join("offline");
    let entry = super::worktree_states(&root)?.remove(1);
    super::set_worktree_state(
        &root,
        (Some("agent-a"), entry.created),
        WorktreeState::Queued,
    )?;

    fs::rename(&linked, &offline)?;
    assert_eq!(super::worktree_states(&root)?.len(), 1);
    let deleted = super::prune_removed_worktrees(&root)?;
    fs::rename(&offline, &linked)?;

    assert_eq!(deleted, 0);
    assert_eq!(
        super::worktree_states(&root)?[1].state,
        WorktreeState::Queued
    );
    Ok(())
}

#[test]
fn prune_worktree_records_keeps_a_worktree_added_after_listing() -> TestResult {
    use super::WorktreeState;
    let (directory, root) = linked_worktree_fixture(&[])?;
    let linked = directory.path().join("agent-a");
    let deleted = super::worktree_state::prune_worktree_records(&root, || {
        git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().expect("utf8"),
            ],
        );
        let entry = super::worktree_states(&root)?.remove(1);
        super::set_worktree_state(
            &root,
            (Some("agent-a"), entry.created),
            WorktreeState::Queued,
        )
    })?;

    assert_eq!(deleted, 0);
    assert_eq!(
        super::worktree_states(&root)?[1].state,
        WorktreeState::Queued
    );
    Ok(())
}

#[test]
fn prune_worktree_records_deletes_a_removed_worktree_record() -> TestResult {
    use super::{WorktreeRecord, WorktreeState};
    let (directory, root) = linked_worktree_fixture(&["agent-a"])?;
    let linked = directory.path().canonicalize()?.join("agent-a");
    super::write_worktree_record(
        &linked,
        &WorktreeRecord {
            name: Some("agent-a".to_owned()),
            created: super::worktree_states(&root)?[1].created,
            activity: 5,
            state: WorktreeState::Queued,
            built: None,
        },
    )?;
    let from_main = super::worktree_states(&root)?;
    assert_eq!(from_main, super::worktree_states(&linked)?);
    assert_eq!(from_main[1].state, WorktreeState::Queued);
    git(
        &root,
        &["worktree", "remove", linked.to_str().expect("utf8")],
    );
    assert_eq!(super::worktree_states(&root)?.len(), 1);
    assert_eq!(super::prune_removed_worktrees(&root)?, 1);
    Ok(())
}

#[test]
fn prune_worktree_records_does_not_pass_state_to_a_recreated_worktree() -> TestResult {
    use super::{WorktreeRecord, WorktreeState};
    let (directory, root) = linked_worktree_fixture(&["agent-a"])?;
    let linked = directory.path().canonicalize()?.join("agent-a");
    let old = super::worktree_states(&root)?[1].clone();
    super::write_worktree_record(
        &root,
        &WorktreeRecord {
            name: Some("agent-a".to_owned()),
            created: old.created,
            activity: 5,
            state: WorktreeState::Queued,
            built: None,
        },
    )?;
    git(
        &root,
        &["worktree", "remove", linked.to_str().expect("utf8")],
    );
    std::thread::sleep(std::time::Duration::from_millis(1100));
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "agent-a-again",
            linked.to_str().expect("utf8"),
        ],
    );
    let new = super::worktree_states(&root)?[1].clone();
    assert_ne!(new.created, old.created);
    assert_eq!(new.state, WorktreeState::NotIndexed);
    assert_eq!(Some(new.activity), new.created);
    assert_eq!(super::prune_removed_worktrees(&root)?, 1);
    assert_eq!(super::worktree_states(&root)?[1], new);
    Ok(())
}

#[test]
fn worktree_record_beyond_its_progress_is_not_written() -> TestResult {
    use super::{WorktreeRecord, WorktreeState};
    let (_directory, root) = linked_worktree_fixture(&[])?;
    let record = WorktreeRecord {
        name: None,
        created: None,
        activity: 1,
        state: WorktreeState::Indexing { percent: 101 },
        built: None,
    };
    assert!(super::write_worktree_record(&root, &record).is_err());
    Ok(())
}

/// A damaged record, or one of another form, leaves its own worktree not indexed until the
/// next state replaces it, and hides no other worktree.
#[test]
fn worktree_record_that_cannot_be_read_leaves_the_other_worktrees() -> TestResult {
    use super::WorktreeState;
    let (_directory, root) = linked_worktree_fixture(&["agent-a", "codex-1"])?;
    let created = |name: &str| -> Result<Option<u64>, Box<dyn std::error::Error>> {
        Ok(super::worktree_states(&root)?
            .into_iter()
            .find(|entry| entry.name.as_deref() == Some(name))
            .ok_or("the worktree is listed")?
            .created)
    };
    let state = |name: Option<&str>| -> Result<WorktreeState, Box<dyn std::error::Error>> {
        let entries = super::worktree_states(&root)?;
        assert_eq!(entries.len(), 3);
        Ok(entries
            .into_iter()
            .find(|entry| entry.name.as_deref() == name)
            .ok_or("the worktree is listed")?
            .state)
    };
    let (agent, codex) = (created("agent-a")?, created("codex-1")?);
    super::set_worktree_state(&root, (None, None), WorktreeState::Queued)?;
    super::set_worktree_state(&root, (Some("codex-1"), codex), WorktreeState::Queued)?;
    let path = root.join(".git/.rift/worktree-state/linked-agent-a.json");
    let written = |state: &str, more: &str| {
        let created = serde_json::to_string(&agent)?;
        Ok::<_, serde_json::Error>(format!(
            r#"{{"name":"agent-a","created":{created},"activity":1,"state":{state},"built":null{more}}}"#
        ))
    };
    for text in [
        String::new(),
        "{\"name\":".to_owned(),
        written(r#"{"state":"queued"}"#, r#","extra":1"#)?,
        written(r#"{"state":"unknown"}"#, "")?,
        written(r#"{"state":"indexing","percent":101}"#, "")?,
        written(
            r#"{"state":"indexed","head":"0","indexed_at":1,"tree":"0","symbols":1,"edges":1}"#,
            "",
        )?,
    ] {
        fs::write(&path, &text)?;
        assert_eq!(state(Some("agent-a"))?, WorktreeState::NotIndexed, "{text}");
        assert_eq!(state(None)?, WorktreeState::Queued, "{text}");
        assert_eq!(state(Some("codex-1"))?, WorktreeState::Queued, "{text}");
    }
    super::set_worktree_state(&root, (Some("agent-a"), agent), WorktreeState::Queued)?;
    assert_eq!(state(Some("agent-a"))?, WorktreeState::Queued);

    fs::write(&path, "")?;
    assert_eq!(super::prune_removed_worktrees(&root)?, 1);
    assert!(!path.exists());
    Ok(())
}

/// A record the disk refuses to read hides no other worktree, and nothing replaces or
/// deletes it: it may hold a finished build.
#[cfg(unix)]
#[test]
fn worktree_record_the_disk_refuses_is_neither_replaced_nor_deleted() -> TestResult {
    use super::WorktreeState;
    let (_directory, root) = linked_worktree_fixture(&["agent-a"])?;
    super::set_worktree_state(&root, (None, None), WorktreeState::Queued)?;
    let path = root.join(".git/.rift/worktree-state/linked-agent-a.json");
    // A link to itself refuses every open, whoever runs the test.
    std::os::unix::fs::symlink(&path, &path)?;
    let entries = super::worktree_states(&root)?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].state, WorktreeState::Queued);
    assert_eq!(entries[1].state, WorktreeState::NotIndexed);
    let identity = (entries[1].name.as_deref(), entries[1].created);
    assert!(super::set_worktree_activity(&root, identity, 5).is_err());
    let removed = path.with_file_name("linked-removed.json");
    fs::write(&removed, "")?;
    assert_eq!(super::prune_removed_worktrees(&root)?, 1);
    assert!(!removed.exists());
    assert!(path.is_symlink());
    Ok(())
}

/// A state stored while a reader holds the record open replaces it, and the reader keeps the
/// bytes it opened.
#[test]
fn worktree_record_is_replaced_while_a_reader_holds_it_open() -> TestResult {
    use std::io::Read as _;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fixture(root)?;
    super::set_worktree_state(root, (None, None), super::WorktreeState::Queued)?;
    let path = root.join(".git/.rift/worktree-state/main.json");
    let before = fs::read_to_string(&path)?;
    let mut reader = fs::File::open(&path)?;

    super::set_worktree_state(
        root,
        (None, None),
        super::WorktreeState::Indexing { percent: 40 },
    )?;

    let entries = super::worktree_states(root)?;
    assert_eq!(
        entries[0].state,
        super::WorktreeState::Indexing { percent: 40 }
    );
    let mut held = String::new();
    reader.read_to_string(&mut held)?;
    assert_eq!(held, before);
    Ok(())
}

#[test]
fn worktree_state_outside_git_lists_nothing() -> TestResult {
    let directory = tempfile::tempdir()?;
    assert!(super::worktree_states(directory.path())?.is_empty());
    Ok(())
}

/// A sync builds the live files of a reftable repository, analyzes no commit, and its
/// worktree is stored as indexed.
#[tokio::test]
async fn a_reftable_repository_syncs_and_is_stored_as_indexed() -> TestResult {
    use super::{MeasuredWorktree, WorktreeState};
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    if !rift_history::fixture::init_reftable(&root) {
        return Ok(());
    }
    fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
    commit_all(&root, "source");
    let measured = MeasuredWorktree::read(&root)?.ok_or("the main worktree is listed")?;
    let mode = (SyncMode::Initial, None);
    let synced = sync(&root, BuildCheckout::Unversioned, mode, &|_| {}).await?;
    assert_eq!(synced.revisions_written, 0);
    assert!(synced.counts.symbols >= 1, "{:?}", synced.counts);
    super::record_worktree_synced(measured, (1, 0), 3)?;
    let entry = super::worktree_states(&root)?.remove(0);
    assert!(matches!(
        entry.state,
        WorktreeState::Indexed { symbols: 1, .. }
    ));
    assert!(
        !super::worktree_current(&entry)?,
        "no commit to compare with"
    );
    Ok(())
}

/// Project indexes in one checkout keep independent receipts and activity.
#[test]
fn project_worktree_receipts_are_independent() -> TestResult {
    use super::{MeasuredWorktree, WorktreeState};
    let (directory, root) = linked_worktree_fixture(&["linked"])?;
    let linked = directory.path().canonicalize()?.join("linked");
    for checkout in [&root, &linked] {
        for project in ["web", "api"] {
            fs::create_dir_all(checkout.join("packages").join(project))?;
            let source = checkout.join("packages").join(project).join("lib.rs");
            fs::write(source, "pub fn beacon() {}")?;
        }
    }
    let web = root.join("packages/web");
    let api = root.join("packages/api");
    for (folder, totals) in [(&root, (10, 20)), (&web, (2, 3)), (&api, (4, 5))] {
        let measured = MeasuredWorktree::read(folder)?.ok_or("project checkout is listed")?;
        super::record_worktree_synced(measured, totals, 3)?;
    }
    let totals = |folder: &Path| -> Result<(u64, u64), Box<dyn std::error::Error>> {
        let entry = super::worktree_states(folder)?.remove(0);
        assert!(super::worktree_current(&entry)?);
        let WorktreeState::Indexed { symbols, edges, .. } = entry.state else {
            return Err("project is indexed".into());
        };
        Ok((symbols, edges))
    };
    assert_eq!(totals(&root)?, (10, 20));
    assert_eq!(totals(&web)?, (2, 3));
    assert_eq!(totals(&api)?, (4, 5));
    super::set_worktree_state(&web, (None, None), WorktreeState::Queued)?;
    assert_eq!(totals(&api)?, (4, 5));
    assert_eq!(totals(&root)?, (10, 20));
    assert_eq!(
        super::worktree_states(&linked.join("packages/api"))?[0].state,
        super::worktree_states(&api)?[0].state
    );
    // Each project writes its own file, including across command processes.
    let records = root.join(".git/.rift/worktree-state/project-packages");
    for (name, totals) in [("web", (2, 3)), ("api", (4, 5))] {
        let file = records.join(format!("project-{name}")).join("main.json");
        let record: super::WorktreeRecord = serde_json::from_slice(&fs::read(file)?)?;
        if name == "api" {
            let WorktreeState::Indexed { symbols, edges, .. } = record.state else {
                return Err("the API project keeps its own completed receipt".into());
            };
            assert_eq!((symbols, edges), totals);
        } else {
            assert_eq!(record.state, WorktreeState::Queued);
        }
    }
    let api_activity = super::worktree_states(&api)?[0].activity;
    super::set_worktree_activity(&root, (None, None), 123)?;
    assert_eq!(super::worktree_states(&api)?[0].activity, api_activity);
    Ok(())
}

/// Selection uses the same subfolder as read contexts, and refuses a missing folder.
#[test]
fn project_worktree_selection_preserves_the_project_folder() -> TestResult {
    let (directory, root) = linked_worktree_fixture(&["linked"])?;
    let linked = directory.path().canonicalize()?.join("linked");
    let project = root.join("packages/web");
    fs::create_dir_all(&project)?;
    fs::create_dir_all(linked.join("packages/web"))?;
    assert_eq!(
        super::project_worktree_folder(&project, "linked")?,
        linked.join("packages/web")
    );
    let entries = super::worktree_states(&project)?;
    assert_eq!(entries[0].root, project);
    assert_eq!(entries[1].root, linked.join("packages/web"));
    fs::create_dir_all(root.join("packages/missing"))?;
    let error = super::project_worktree_folder(&root.join("packages/missing"), "linked")
        .expect_err("the selected checkout has no project folder");
    assert_eq!(
        error.slug(),
        rift_error::errors::server::context_project_folder_missing::SLUG
    );
    Ok(())
}

/// Only worktree selection is accepted; special path characters stay literal.
#[test]
fn worktree_selection_checks_the_value_and_preserves_literal_paths() -> TestResult {
    let (directory, root) = linked_worktree_fixture(&["linked&literal%20"])?;
    let linked = directory.path().canonicalize()?.join("linked&literal%20");
    let value = linked.to_str().ok_or("UTF-8 path")?;
    assert_eq!(super::project_worktree_folder(&root, value)?, linked);
    assert!(super::project_worktree_folder(&root, "linked&revision=HEAD").is_err());
    assert!(super::project_worktree_folder(&root, "linked&profile=docs").is_err());
    Ok(())
}

/// Project record folders can end in `.json` and stay available during cleanup.
#[test]
fn pruning_worktree_records_keeps_a_project_named_web_json() -> TestResult {
    let (_directory, root) = linked_worktree_fixture(&["agent-a"])?;
    fs::create_dir(root.join("web.json"))?;
    let project = root.join("web.json");
    super::set_worktree_state(&project, (None, None), super::WorktreeState::Queued)?;
    assert_eq!(super::prune_removed_worktrees(&root)?, 0);
    let main = super::worktree_states(&project)?
        .into_iter()
        .find(|state| state.name.is_none())
        .ok_or("main worktree")?;
    assert_eq!(main.state, super::WorktreeState::Queued);
    Ok(())
}

/// #2080: two derivation scopes share one measured database and WAL.
#[test]
fn a_prune_counts_each_history_file_once_across_scopes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let linked = directory.path().join("linked");
    fs::create_dir(&root)?;
    fixture(&root)?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("linked path")?,
            "HEAD",
        ],
    );
    fs::write(
        linked.join("rift.toml"),
        "[source]\nexclude = ['other.rs']\n",
    )?;
    let stop = tokio_util::sync::CancellationToken::new();
    for workspace in [&root, &linked] {
        let configuration = ConfigurationState::accept(workspace);
        history::sync(
            &crate::storage::WorkspaceIdentity::open(workspace)?,
            &configuration,
            (SyncMode::Initial, None),
            &stop,
        )?;
    }
    let first = history::store_revision(&ConfigurationState::accept(&root));
    let second = history::store_revision(&ConfigurationState::accept(&linked));
    assert_ne!(first, second);
    let database = StoreLocation::repository(&root.join(".git"), &first).database();
    let mut wal = database.as_os_str().to_owned();
    wal.push("-wal");
    let before = state::file_bytes(&database)?.unwrap_or(0)
        + state::file_bytes(Path::new(&wal))?.unwrap_or(0);
    let result = prune(&root, &|_, _| {})?;
    assert!(before > 0);
    assert_eq!(result.bytes_before, before);
    let after = state::file_bytes(&database)?.unwrap_or(0)
        + state::file_bytes(Path::new(&wal))?.unwrap_or(0);
    assert_eq!(result.bytes_after, after);
    Ok(())
}

#[test]
fn stored_answers_share_one_lock_and_prune_across_worktrees() -> TestResult {
    use crate::stored_answers::Store;
    use rift_protocol::configuration::StoredAnswers;

    let (directory, root) = linked_worktree_fixture(&["agent-a"])?;
    let linked = directory.path().join("agent-a");
    let store = Store::open(&root, StoredAnswers::default()).ok_or("main cache")?;
    let generation = store.generation;
    assert!(Store::open(&linked, StoredAnswers::default()).is_none());
    drop(store);
    let shared = root.join(".git/.rift/cache");
    fs::write(&shared, "old answers")?;
    for tree in [&root, &linked] {
        fs::create_dir_all(tree.join(".rift"))?;
        fs::write(tree.join(".rift/cache"), "kept")?;
    }
    prune(&linked, &|_, _| {})?;
    assert!(!shared.try_exists()?);
    let store = Store::open(&root, StoredAnswers::default()).ok_or("pruned cache")?;
    assert_ne!(generation, store.generation);
    for tree in [&root, &linked] {
        assert_eq!(fs::read_to_string(tree.join(".rift/cache"))?, "kept");
    }
    Ok(())
}
