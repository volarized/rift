//! Index management over the same Git revision plans and fill locks as the server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    configuration: &ConfigurationState,
    (mode, max_revisions): (SyncMode, Option<u64>),
    cancellation: &CancellationToken,
) -> Result<usize, RiftError> {
    let history = configuration.history_configuration();
    if !history.enabled {
        return Ok(0);
    }
    let analysis = match analysis(root, configuration, &history) {
        Ok(analysis) => match max_revisions {
            Some(revisions) => analysis.with_selection_bound(revisions),
            None => analysis,
        },
        Err(error) if error.slug() == errors::history::unversioned::SLUG => return Ok(0),
        Err(error) => return Err(error),
    };
    let revision = scoped_revision(root, configuration)?;
    let location = StoreLocation::repository(&analysis.common_directory(), &revision);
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
        let analyzed = match analysis.analyze(pending, &|| cancellation.is_cancelled()) {
            Ok(analyzed) => analyzed,
            Err(error) => {
                crate::history::record_unanalyzed(&mut writer, &analysis, pending, &error)?;
                continue;
            }
        };
        let record = analyzed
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
    progress: &dyn Fn(usize, usize),
) -> Result<super::Pruned, RiftError> {
    let repository = match Repository::open(root) {
        Ok(repository) => repository,
        // A project outside Git holds no indexed revision.
        Err(error) if error.slug() == errors::history::unversioned::SLUG => {
            return Ok(super::Pruned::default());
        }
        Err(error) => return Err(error),
    };
    let roots = workspace_roots(&repository)?;
    // Every live worktree's checked-out commit stays, with or without a count, a locked one
    // whose folder is gone included. A checkout that cannot be read refuses the prune rather
    // than lose its revisions; an unborn branch has nothing checked out yet.
    let checkouts: BTreeSet<String> = repository
        .checkouts()?
        .iter()
        .map(rift_history::ResolvedRevision::commit_id)
        .collect();
    // A refused configuration at `root` itself refuses the prune; only the other worktrees'
    // refusals are skipped below.
    if let Err(error) = ConfigurationState::accept(root).accepted {
        return Err((*error).clone());
    }
    // A repository may have more than one derivation for different configurations. Worktrees
    // sharing one derivation read one store, which keeps what any of them selects.
    let mut stores: BTreeMap<String, (StoreLocation, BTreeSet<String>)> = BTreeMap::new();
    let total = roots.len();
    for (visited, worktree) in roots.into_iter().enumerate() {
        progress(visited + 1, total);
        let configuration = ConfigurationState::accept(&worktree);
        if let Err(error) = &configuration.accepted {
            // A refused configuration names no store; the other worktrees go on, and this
            // worktree's checked-out commit still stays through `checkouts`.
            rift_tracing::warn!(
                component = "history",
                operation = "history.prune",
                worktree = %worktree.display(),
                error = %error,
                "the worktree's configuration is refused, so the prune skips its history store"
            );
            continue;
        }
        let revision = scoped_revision(&worktree, &configuration)?;
        let location = StoreLocation::repository(repository.common_directory(), &revision);
        state::ensure_directory(location.folder())?;
        let database = location.database();
        if !state::regular_file(&database)? || !location.has_scope()? {
            continue;
        }
        let history = configuration.history_configuration();
        let plan = analysis(&worktree, &configuration, &history)?.plan(&HashMap::new())?;
        let (_, keep) = stores
            .entry(revision)
            .or_insert_with(|| (location, checkouts.clone()));
        keep.extend(plan.keep().iter().cloned());
    }
    trim_stores(stores.into_values())
}

/// Removes every commit outside each store's kept set and checkpoints the store.
fn trim_stores(
    stores: impl Iterator<Item = (StoreLocation, BTreeSet<String>)>,
) -> Result<super::Pruned, RiftError> {
    let mut pruned = super::Pruned::default();
    for (location, keep) in stores {
        let store = HistoryStore::open(&location)?;
        let mut writer = filler(&store, "prune index history")?;
        let before = store_bytes();
        let removed = writer.trim(&keep)?;
        writer.checkpoint()?;
        let after = store_bytes();
        drop(writer);
        drop(store);
        pruned.revisions = pruned.revisions.saturating_add(removed);
        pruned.bytes_before = pruned.bytes_before.saturating_add(before);
        pruned.bytes_after = pruned.bytes_after.saturating_add(after);
        pruned.free_bytes = pruned.free_bytes.saturating_add(
            rift_tracing::PageCounts::read(&location.database())
                .map_or(0, rift_tracing::PageCounts::free_bytes),
        );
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

pub(super) fn workspace_roots(repository: &Repository) -> Result<Vec<PathBuf>, RiftError> {
    let relative = repository
        .root()
        .strip_prefix(repository.worktree_root())
        .expect("repository root is inside its worktree");
    Ok(repository
        .worktree_roots()?
        .into_iter()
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
        &rift_analysis::analyzer_revision().0,
        configuration,
    )
}

#[cfg(test)]
pub(super) fn store_revision(configuration: &ConfigurationState) -> String {
    crate::history::store_revision(&rift_analysis::analyzer_revision().0, configuration)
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
        configuration.index_limits(WorkspaceIndexLimits::default())?,
    )
}

fn filler(store: &HistoryStore, operation: &'static str) -> Result<StoreFiller, RiftError> {
    store
        .filler()?
        .ok_or_else(|| unavailable(operation, "another process holds the history writer"))
}
