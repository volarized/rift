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
use crate::validation::{ConfigurationFileState, ConfigurationState, configuration_file_state};

pub(super) fn sync(
    workspace: &crate::storage::WorkspaceIdentity,
    configuration: &ConfigurationState,
    (mode, max_revisions): (SyncMode, Option<u64>),
    cancellation: &CancellationToken,
) -> Result<usize, RiftError> {
    let root = &workspace.path;
    let history = configuration.history_configuration();
    if !history.enabled {
        return Ok(0);
    }
    let analysis = match analysis(root, configuration, &history) {
        Ok(analysis) => match max_revisions {
            Some(revisions) => analysis.with_selection_bound(revisions),
            None => analysis,
        },
        Err(error) if rift_history::is_live_only(&error) => return Ok(0),
        Err(error) => return Err(error),
    };
    let revision = scoped_revision(root, configuration)?;
    workspace.check(root)?;
    let Some(repo) = &workspace.repository else {
        return Ok(0);
    };
    let location = StoreLocation::repository(repo.common_directory(), &revision);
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
    memory: super::OfflineMemory,
    configurations: BTreeMap<PathBuf, LinkedConfiguration>,
    skipped: BTreeMap<PathBuf, String>,
    cleaned: BTreeSet<PathBuf>,
}

struct LinkedConfiguration {
    state: ConfigurationFileState,
    loaded: Result<WorkspaceConfiguration, String>,
}

/// A writer can be busy while prune selects the widest window. Check metadata
/// before deleting rows so a checkout or settings change cannot narrow that
/// window without a fresh plan. Never parse an unchanged file again.
struct PruneInputs {
    common: PathBuf,
    registrations: Option<rift_protocol::file_identity::FileStat>,
    settings: BTreeMap<PathBuf, ConfigurationFileState>,
}

impl PruneInputs {
    fn capture(common: &Path) -> Self {
        Self {
            common: common.to_owned(),
            registrations: Self::registrations(common),
            settings: BTreeMap::new(),
        }
    }

    fn registrations(common: &Path) -> Option<rift_protocol::file_identity::FileStat> {
        std::fs::metadata(common.join("worktrees"))
            .ok()
            .map(|metadata| rift_protocol::file_identity::FileStat::of(&metadata))
    }

    fn check(&self, repository: &Repository) -> Result<(), RiftError> {
        if self.common != repository.common_directory()
            || self.registrations != Self::registrations(&self.common)
            || self
                .settings
                .iter()
                .any(|(path, state)| !path.is_dir() || configuration_file_state(path) != *state)
        {
            return Err(unavailable(
                "prune index history",
                "worktrees or history settings changed while waiting for the writer, retry the prune",
            ));
        }
        Ok(())
    }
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
        self.prune_with(
            root,
            None,
            progress,
            action,
            &CancellationToken::new(),
            &|location, scope| {
                let store = HistoryStore::open(&location)?;
                let mut writer = prune_writer(&store)?;
                let keep = scope.keep(&writer, &|step| action(step, None))?;
                Ok(trim_with_writer(keep.as_ref(), &mut writer)?.revisions)
            },
        )
    }

    pub(super) fn prune_with(
        &mut self,
        root: &Path,
        server_memory: Option<u64>,
        progress: &dyn Fn(usize, usize),
        action: &dyn Fn(&'static str, Option<(usize, usize)>),
        stop: &CancellationToken,
        trim: &dyn Fn(StoreLocation, PruneScope) -> Result<usize, RiftError>,
    ) -> Result<super::Pruned, RiftError> {
        self.skipped.clear();
        let repository = match Repository::open(root) {
            Ok(repository) => repository,
            // A project outside Git holds no indexed revision.
            Err(error) if rift_history::is_live_only(&error) => {
                return Ok(super::Pruned::default());
            }
            Err(error) => return Err(error),
        };
        let mut inputs = PruneInputs::capture(repository.common_directory());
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
        let memory =
            server_memory.unwrap_or_else(|| self.memory.for_repository(&repository, &current));
        let mut stores = BTreeMap::<String, ConfigurationState>::new();
        let total = roots.len();
        for (visited, checkout) in roots.into_iter().enumerate() {
            progress(visited + 1, total);
            let worktree = checkout.join(relative);
            let mut configuration = if checkout == repository.worktree_root() {
                inputs.settings.insert(checkout, current.file_state.clone());
                current.clone()
            } else {
                let state = configuration_file_state(&checkout);
                inputs.settings.insert(checkout.clone(), state.clone());
                let Some(configuration) = self.linked(&checkout, &worktree, state) else {
                    continue;
                };
                configuration
            };
            configuration.startup_memory = Some(memory);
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
        let inputs = std::sync::Arc::new(inputs);
        let readable = repository.require_history().is_ok();
        let mut history_kept = false;
        let path = rift_index::WorkspaceContentCache::index_path_in(&repository);
        let before = state::index_file_bytes(&path)?;
        // First-parent windows of different lengths share a scope. An unreadable
        // checkout could need a wider window than the ones we could inspect.
        let mut revisions = 0_usize;
        let mut visited = false;
        if self.skipped.is_empty() || !readable {
            for (revision, configuration) in stores {
                let location = StoreLocation::repository(repository.common_directory(), &revision);
                state::ensure_directory(location.folder())?;
                if !state::regular_file(&location.database())? || !location.has_scope()? {
                    continue;
                }
                visited = true;
                if !readable {
                    history_kept = true;
                    break;
                }
                let scope = PruneScope {
                    inputs: std::sync::Arc::clone(&inputs),
                    root: repository.root().to_owned(),
                    configuration,
                };
                revisions = revisions.saturating_add(trim(location, scope)?);
            }
        }
        if !visited && readable {
            repository.checkouts()?;
        }
        let first = self.clean_repository(&repository, action, stop)?;
        if !first && revisions == 0 {
            return Ok(super::Pruned::default());
        }
        Ok(super::Pruned {
            revisions,
            history_kept,
            bytes_before: before,
            bytes_after: state::index_file_bytes(&path)?,
            free_bytes: rift_tracing::PageCounts::read(&path)
                .map_or(0, rift_tracing::PageCounts::free_bytes),
        })
    }

    /// The records, linked stores and index views are shared by all profiles.
    fn clean_repository(
        &mut self,
        repository: &Repository,
        action: &dyn Fn(&'static str, Option<(usize, usize)>),
        stop: &CancellationToken,
    ) -> Result<bool, RiftError> {
        if stop.is_cancelled() {
            return Err(super::prune_stopped());
        }
        let common = repository.common_directory();
        if self.cleaned.contains(common) {
            return Ok(false);
        }
        super::prune_removed_worktrees(repository.root())?;
        if stop.is_cancelled() {
            return Err(super::prune_stopped());
        }
        crate::storage::linked_logs::prune(common, &|step| action(step, None))
            .map_err(|error| state::disk(common, error))?;
        if stop.is_cancelled() {
            return Err(super::prune_stopped());
        }
        crate::stored_answers::prune(repository.root());
        rift_index::WorkspaceContentCache::prune_checkouts(repository, action)?;
        self.cleaned.insert(common.to_path_buf());
        Ok(true)
    }

    fn linked(
        &mut self,
        root: &Path,
        workspace: &Path,
        state: ConfigurationFileState,
    ) -> Option<ConfigurationState> {
        let load = || LinkedConfiguration {
            state: state.clone(),
            loaded: rift_server::load_history_configuration(root)
                .map_err(|error| error.to_string()),
        };
        let cached = self
            .configurations
            .entry(root.to_owned())
            .or_insert_with(load);
        if cached.state != state {
            *cached = load();
        }
        let configuration = match &cached.loaded {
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
            startup_memory: None,
            path_rules: std::sync::Arc::default(),
            accepted: Ok(selected),
            file_state: state,
        })
    }
}

/// The widest window for one scope. Read HEADs only after the writer is available,
/// since a waiting prune may follow a fill of a newly checked out commit.
pub(super) struct PruneScope {
    inputs: std::sync::Arc<PruneInputs>,
    root: PathBuf,
    configuration: ConfigurationState,
}

pub(crate) type KeptCommits =
    Box<dyn FnOnce(&StoreFiller) -> Result<Option<BTreeSet<String>>, RiftError> + Send>;

impl PruneScope {
    pub(super) fn keep(
        self,
        writer: &StoreFiller,
        action: &dyn Fn(&'static str),
    ) -> Result<Option<BTreeSet<String>>, RiftError> {
        let repository = Repository::open(&self.root)?;
        let mut keep = repository
            .checkouts()?
            .iter()
            .map(rift_history::ResolvedRevision::commit_id)
            .collect::<BTreeSet<_>>();
        let held = writer.held()?;
        if held.keys().all(|id| keep.contains(id)) {
            return Ok(None);
        }
        action("selecting Git revisions to keep");
        let history = self.configuration.history_configuration();
        let plan = analysis(&self.root, &self.configuration, &history)?.plan(&held)?;
        keep.extend(plan.keep().iter().cloned());
        if held.keys().all(|id| keep.contains(id)) {
            return Ok(None);
        }
        self.inputs.check(&repository)?;
        action("trimming old Git revisions");
        Ok(Some(keep))
    }
}

pub(crate) fn trim_with_writer(
    keep: Option<&BTreeSet<String>>,
    writer: &mut StoreFiller,
) -> Result<super::Pruned, RiftError> {
    let Some(keep) = keep else {
        return Ok(super::Pruned::default());
    };
    let revisions = writer.trim(keep)?;
    writer.checkpoint()?;
    Ok(super::Pruned {
        revisions,
        ..super::Pruned::default()
    })
}

fn workspace_prefix(repository: &Repository) -> &Path {
    repository
        .root()
        .strip_prefix(repository.worktree_root())
        .expect("repository root is inside its worktree")
}

pub(super) fn workspace_roots(
    repository: &Repository,
) -> Result<Vec<(PathBuf, PathBuf)>, RiftError> {
    let relative = workspace_prefix(repository);
    Ok(repository
        .worktree_roots()?
        .into_iter()
        .map(|worktree| {
            let path = if relative.as_os_str().is_empty() {
                worktree.clone()
            } else {
                worktree.join(relative)
            };
            (worktree, path)
        })
        .filter(|(_, workspace)| workspace.is_dir())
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

pub(crate) fn prune_writer(store: &HistoryStore) -> Result<StoreFiller, RiftError> {
    store
        .filler()?
        .ok_or_else(|| errors::index::history_writer_held().error())
}

#[cfg(test)]
mod prune_writer_tests {
    use super::*;

    /// #2080: the writer remains held while the server is idle; waiting cannot help.
    #[test]
    fn a_held_prune_writer_names_the_stop_command() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let location = StoreLocation::repository(directory.path(), "fixture");
        std::fs::create_dir_all(location.folder())?;
        let store = HistoryStore::open(&location)?;
        let writer = store.filler()?.ok_or("the first writer")?;
        let error = prune_writer(&store).err().ok_or("the writer is held")?;
        assert_eq!(error.slug(), errors::index::history_writer_held::SLUG);
        assert!(error.action().contains("rift server stop"));
        drop(writer);
        assert!(prune_writer(&store).is_ok());
        Ok(())
    }
}
