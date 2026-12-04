//! Index management over the same Git revision plans and fill locks as the server.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_history::Repository;
use rift_history_store::{HistoryStore, StoreFiller, StoreLocation};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_server::HistoryAnalysis;
use tokio_util::sync::CancellationToken;

use super::{SyncMode, state, unavailable};
use crate::validation::ConfigurationState;

pub(super) fn sync(
    root: &Path,
    state: &Path,
    configuration: &ConfigurationState,
    mode: SyncMode,
    max_revisions: u64,
    cancellation: &CancellationToken,
) -> Result<usize, RiftError> {
    let mut history = configuration.history_configuration();
    if !history.enabled {
        return Ok(0);
    }
    history.max_revisions = max_revisions;
    let analysis = match analysis(root, configuration, &history) {
        Ok(analysis) => analysis,
        Err(error) if error.slug() == errors::history::unversioned::SLUG => return Ok(0),
        Err(error) => return Err(error),
    };
    let revision = scoped_revision(root, configuration)?;
    let location =
        StoreLocation::repository(&analysis.common_directory(), &revision).or_worktree(state);
    state::ensure_directory(location.folder())?;
    let store = HistoryStore::open(&location)?;
    let mut writer = filler(&store, "sync index history")?;
    let held = match mode {
        SyncMode::Initial => writer.held()?,
        SyncMode::Full => HashMap::new(),
    };
    let plan = analysis.plan(&held)?;
    let mut written = 0;
    // One commit per transaction keeps a foreground pass within the same parsed-byte
    // bounds as the history lane, including a commit larger than the preferred batch.
    for pending in plan.pending() {
        if cancellation.is_cancelled() {
            break;
        }
        let record = analysis
            .analyze(pending, &|| cancellation.is_cancelled())?
            .ok_or_else(|| {
                unavailable(
                    "sync index history",
                    "analysis stopped before the commit was ready",
                )
            })?
            .into_record();
        writer.write_batch(&[record])?;
        written += 1;
        crate::metrics::HISTORY_REVISIONS.add(1);
    }
    if !cancellation.is_cancelled() && (mode == SyncMode::Full || plan.needs_trim()) {
        writer.trim(plan.keep())?;
    }
    Ok(written)
}

pub(super) fn prune(
    root: &Path,
    only_worktrees: bool,
    revisions: u64,
) -> Result<super::Pruned, RiftError> {
    let repository = Repository::open(root)?;
    let roots = workspace_roots(&repository, !only_worktrees)?;
    let mut selected = BTreeSet::new();
    let mut pruned = super::Pruned::default();
    for root in roots {
        let configuration = ConfigurationState::accept(&root);
        if let Err(error) = &configuration.accepted {
            return Err((**error).clone());
        }
        let state = state::state_directory(&root)?;
        let revision = scoped_revision(&root, &configuration)?;
        let local = StoreLocation::repository_worktree(&state, &revision);
        let shared = StoreLocation::repository(repository.common_directory(), &revision);
        let locations = if only_worktrees {
            vec![local]
        } else {
            vec![local, shared]
        };
        for location in locations {
            state::ensure_directory(location.folder())?;
            let database = location.database();
            if !selected.insert((database.clone(), revision.clone()))
                || !state::regular_file(&database)?
                || !location.has_scope()?
            {
                continue;
            }
            // A repository may have more than one derivation for different configurations.
            // Worktree duplicates of the same shared store are visited once.
            let mut history = configuration.history_configuration();
            history.max_revisions = revisions;
            let analysis = analysis(&root, &configuration, &history)?;
            let store = HistoryStore::open(&location)?;
            let mut writer = filler(&store, "prune index history")?;
            let before = store_bytes();
            let plan = analysis.plan(&HashMap::new())?;
            let removed = writer.trim(plan.keep())?;
            writer.checkpoint()?;
            let after = store_bytes();
            drop(writer);
            drop(store);
            pruned.revisions = pruned.revisions.saturating_add(removed);
            pruned.bytes_before = pruned.bytes_before.saturating_add(before);
            pruned.bytes_after = pruned.bytes_after.saturating_add(after);
            pruned.free_bytes = pruned.free_bytes.saturating_add(
                rift_tracing::PageCounts::read(&database)
                    .map_or(0, rift_tracing::PageCounts::free_bytes),
            );
        }
    }
    Ok(pruned)
}

/// The bytes of the history store's database file and write-ahead log while its filler is
/// open: the filler's `sqlite.file.size` reading through the process's in-process readings,
/// so the CLI line and an OTLP collector read one instrument. `rift index prune` installs
/// the readings; a process that installed none reads no size.
fn store_bytes() -> u64 {
    rift_tracing::process_readings()
        .and_then(|readings| {
            readings
                .collect()
                .sum("sqlite.file.size", &[("db.namespace", HISTORY_NAMESPACE)])
        })
        .unwrap_or(0)
}

/// The `db.namespace` the history store's instruments carry.
const HISTORY_NAMESPACE: &str = "history";

pub(super) fn workspace_roots(
    repository: &Repository,
    include_main: bool,
) -> Result<Vec<PathBuf>, RiftError> {
    let main = (!include_main)
        .then(|| repository.main_worktree_root())
        .flatten();
    let relative = repository
        .root()
        .strip_prefix(repository.worktree_root())
        .expect("repository root is inside its worktree");
    Ok(repository
        .worktree_roots()?
        .into_iter()
        .filter(|worktree| main.as_ref() != Some(worktree))
        .map(|worktree| {
            if relative.as_os_str().is_empty() {
                worktree
            } else {
                worktree.join(relative)
            }
        })
        .filter(|workspace| workspace.is_dir())
        .collect())
}

fn scoped_revision(root: &Path, configuration: &ConfigurationState) -> Result<String, RiftError> {
    crate::history::owner_store_revision(
        root,
        &rift_protocol::identity::SymbolNamespace::Local,
        &rift_analysis::analyzer_digest(),
        configuration,
    )
}

#[cfg(test)]
pub(super) fn store_revision(configuration: &ConfigurationState) -> String {
    crate::history::store_revision(&rift_analysis::analyzer_digest(), configuration)
}

fn analysis(
    root: &Path,
    configuration: &ConfigurationState,
    history: &HistoryConfiguration,
) -> Result<HistoryAnalysis, RiftError> {
    HistoryAnalysis::open(
        root,
        history,
        (
            &configuration.source_visibility(),
            &configuration.text_inclusion(),
            &configuration.language_file_selections(),
        ),
        configuration
            .index_limits(WorkspaceIndexLimits::default())?
            .syntax(),
    )
}

fn filler(store: &HistoryStore, operation: &'static str) -> Result<StoreFiller, RiftError> {
    store
        .filler()?
        .ok_or_else(|| unavailable(operation, "another process holds the history writer"))
}
