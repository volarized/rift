//! Index management over the same Git revision plans and fill locks as the server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_history::Repository;
use rift_history_store::{HistoryStore, StoreFiller, StoreLocation};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::{HistoryConfiguration, WorkspaceConfiguration};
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

/// The linked checkouts and repositories already visited by one prune across profiles.
#[derive(Default)]
pub struct PruneRun {
    configurations: BTreeMap<PathBuf, Result<WorkspaceConfiguration, String>>,
    skipped: BTreeMap<PathBuf, String>,
    cleaned: BTreeSet<PathBuf>,
}

impl PruneRun {
    /// Worktrees whose history window could not be determined for the last index.
    #[must_use]
    pub fn skipped(&self) -> &BTreeMap<PathBuf, String> {
        &self.skipped
    }

    /// Prunes one served index. Reports visits to worktrees and the work that follows.
    ///
    /// # Errors
    /// As [`super::prune`].
    pub fn prune(
        &mut self,
        root: &Path,
        progress: &dyn Fn(usize, usize),
        action: &dyn Fn(&'static str, Option<(usize, usize)>),
    ) -> Result<super::Pruned, RiftError> {
        self.skipped.clear();
        let repository = match Repository::open(root) {
            Ok(repository) => repository,
            // A project outside Git holds no indexed revision.
            Err(error) if error.slug() == errors::history::unversioned::SLUG => {
                return Ok(super::Pruned::default());
            }
            Err(error) => return Err(error),
        };
        let (roots, offline) = repository.registered_worktree_roots()?;
        for path in offline {
            self.skipped
                .insert(path, "the registered worktree is unreachable".to_owned());
        }
        let relative = workspace_prefix(&repository);
        let current = ConfigurationState::accept(root);
        if let Err(error) = &current.accepted {
            return Err((**error).clone());
        }
        let mut stores = BTreeMap::<String, ConfigurationState>::new();
        let total = roots.len();
        for (visited, checkout) in roots.into_iter().enumerate() {
            progress(visited + 1, total);
            let worktree = checkout.join(relative);
            let configuration = if checkout == repository.worktree_root() {
                current.clone()
            } else if let Some(configuration) = self.linked(&checkout, &worktree) {
                configuration
            } else {
                continue;
            };
            // One scope has one strategy and release list. Its widest window includes
            // every narrower window, and the plan already visits all live heads.
            let revision = scoped_revision(&worktree, &configuration)?;
            if stores
                .get(&revision)
                .is_none_or(|held| held.revisions_max() < configuration.revisions_max())
            {
                stores.insert(revision, configuration);
            }
        }
        // A locked checkout must still name a readable commit even when its folder is offline.
        let heads = repository.checkouts()?;
        let path = rift_index::WorkspaceContentCache::index_path_in(&repository);
        let before = state::index_file_bytes(&path)?;
        // A window length is not part of the scope key. An unreadable checkout
        // could share any of these stores, so none of them can be shortened safely.
        let revisions = if self.skipped.is_empty() {
            let checkouts = heads
                .iter()
                .map(rift_history::ResolvedRevision::commit_id)
                .collect();
            trim_stores(&repository, stores, &checkouts, &|step| action(step, None))?
        } else {
            0
        };
        let first = !self.cleaned.contains(repository.common_directory());
        if first {
            super::prune_removed_worktrees(root)?;
            rift_index::WorkspaceContentCache::prune_checkouts(&repository, action)?;
            self.cleaned
                .insert(repository.common_directory().to_path_buf());
        }
        if !first && revisions == 0 {
            return Ok(super::Pruned::default());
        }
        Ok(super::Pruned {
            revisions,
            bytes_before: before,
            bytes_after: state::index_file_bytes(&path)?,
            free_bytes: rift_tracing::PageCounts::read(&path)
                .map_or(0, rift_tracing::PageCounts::free_bytes),
        })
    }

    fn linked(&mut self, root: &Path, workspace: &Path) -> Option<ConfigurationState> {
        let loaded = self
            .configurations
            .entry(root.to_owned())
            .or_insert_with(|| {
                rift_server::load_history_configuration(root).map_err(|error| error.to_string())
            });
        let configuration = match loaded {
            Ok(configuration) => configuration,
            Err(error) => {
                self.skipped.insert(root.to_owned(), error.clone());
                return None;
            }
        };
        let selected = if workspace == root {
            configuration.clone()
        } else {
            let (name, _) = configuration
                .profiles
                .iter()
                .find(|(_, profile)| root.join(&profile.root) == workspace)?;
            if !workspace.is_dir() {
                self.skipped.insert(
                    root.to_owned(),
                    "the profile folder is unreachable".to_owned(),
                );
                return None;
            }
            configuration.for_profile(name)?
        };
        Some(ConfigurationState {
            path_rules: std::sync::Arc::default(),
            accepted: Ok(selected),
            file_state: crate::validation::configuration_file_state(workspace),
        })
    }
}

/// Plan once per stored scope. A store holding only checkouts needs no Git walk.
fn trim_stores(
    repository: &Repository,
    stores: BTreeMap<String, ConfigurationState>,
    checkouts: &BTreeSet<String>,
    action: &dyn Fn(&'static str),
) -> Result<usize, RiftError> {
    let mut revisions = 0_usize;
    for (revision, configuration) in stores {
        let location = StoreLocation::repository(repository.common_directory(), &revision);
        state::ensure_directory(location.folder())?;
        if !state::regular_file(&location.database())? || !location.has_scope()? {
            continue;
        }
        let store = HistoryStore::open(&location)?;
        let mut writer = filler(&store, "prune index history")?;
        let held = writer.held()?;
        if held.keys().any(|id| !checkouts.contains(id)) {
            action("selecting Git revisions to keep");
            let history = configuration.history_configuration();
            let plan = analysis(repository.root(), &configuration, &history)?.plan(&held)?;
            let keep = plan
                .keep()
                .union(checkouts)
                .cloned()
                .collect::<BTreeSet<_>>();
            if held.keys().any(|id| !keep.contains(id)) {
                action("trimming old Git revisions");
                revisions = revisions.saturating_add(writer.trim(&keep)?);
                writer.checkpoint()?;
            }
        }
    }
    Ok(revisions)
}

fn workspace_prefix(repository: &Repository) -> &Path {
    repository
        .root()
        .strip_prefix(repository.worktree_root())
        .expect("repository root is inside its worktree")
}

pub(super) fn workspace_roots(repository: &Repository) -> Result<Vec<PathBuf>, RiftError> {
    let relative = workspace_prefix(repository);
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
