//! A prune requested through the authenticated workspace routes.
//! A served prune continues when its client leaves, as sync and compaction do.
pub(crate) use crate::http::{INDEX_PRUNE_PATH as PATH, INDEX_PRUNE_STATUS_PATH as STATUS};
use crate::index_management::PruneRun;
use crate::{
    RiftMcp,
    http::IdleTracker,
    index_management::Pruned,
    served_jobs::{JobRequestFailure, JobSlots, JobStatus, json, locked, read_job, start_job},
};
use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    routing::{get, post},
};
use rift_error::RiftError;
use rift_protocol::lock::{IndexJobFailure, IndexJobState, ServerLock};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type Progress = (String, Option<(usize, usize)>);

/// One retained prune job and its result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PruneStatus {
    /// Job identity within the serving process.
    pub id: u64,
    /// Whether this job still runs or has ended.
    pub state: IndexJobState,
    /// Retained revisions and database sizes after a successful prune.
    pub result: Option<Pruned>,
    /// Latest action and optional counts, kept while the client polls.
    pub progress: Option<Progress>,
    /// Number of skipped checkouts across the project's profiles and one example.
    pub skipped: Option<(usize, String)>,
    /// The project folder the command asked to prune.
    target: Option<PathBuf>,
    /// The failure of a job that ended without its result.
    pub failure: Option<IndexJobFailure>,
}

impl PruneStatus {
    fn running(id: u64, target: Option<PathBuf>) -> Self {
        Self {
            id,
            state: IndexJobState::Running,
            result: None,
            progress: None,
            skipped: None,
            target,
            failure: None,
        }
    }
}

impl JobStatus for PruneStatus {
    fn id(&self) -> u64 {
        self.id
    }
    fn state(&self) -> IndexJobState {
        self.state
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Selection {
    target: Option<PathBuf>,
    previous: Option<u64>,
}

#[derive(Default)]
struct Project {
    run: PruneRun,
    logged: BTreeSet<PathBuf>,
}

pub(crate) struct PruneJob {
    pub(crate) status: Arc<Mutex<PruneStatus>>,
    pub(crate) run: PruneRun,
    target: Option<PathBuf>,
    log_root: PathBuf,
}

impl PruneJob {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            status: Arc::new(Mutex::new(PruneStatus::running(1, None))),
            run: PruneRun::default(),
            target: None,
            log_root: PathBuf::new(),
        }
    }

    /// A profile can use the main worktree's writer without opening a second workspace.
    pub(crate) fn target(&mut self, root: &std::path::Path) -> Result<PathBuf, RiftError> {
        root.clone_into(&mut self.log_root);
        let Some(target) = self.target.take() else {
            return Ok(root.to_owned());
        };
        let repository = rift_history::Repository::open(&target)?;
        if repository.common_directory() != rift_history::Repository::open(root)?.common_directory()
        {
            return Err(crate::index_management::unavailable(
                "prune index",
                "the project belongs to another repository",
            ));
        }
        repository.worktree_root().clone_into(&mut self.log_root);
        Ok(repository.root().to_owned())
    }
}

#[derive(Clone)]
pub(crate) struct ServedPrunes {
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    jobs: JobSlots<PruneStatus>,
    // Only the next profile of the same command can take this job's cached settings.
    previous: Arc<Mutex<Option<(u64, Project)>>>,
}

impl ServedPrunes {
    pub(crate) fn new(server: RiftMcp, idle: Arc<IdleTracker>) -> Self {
        Self {
            server,
            idle,
            jobs: JobSlots::new(),
            previous: Arc::default(),
        }
    }

    async fn run(
        &self,
        status: Arc<Mutex<PruneStatus>>,
        selection: Selection,
    ) -> Result<Pruned, RiftError> {
        let _active = self.idle.begin_background();
        let Project { run, mut logged } = locked(&self.previous)
            .take()
            .filter(|(id, _)| Some(*id) == selection.previous)
            .map(|(_, project)| project)
            .unwrap_or_default();
        let job = PruneJob {
            status: Arc::clone(&status),
            run,
            target: selection.target,
            log_root: PathBuf::new(),
        };
        let (result, job) = self.server.prune_served(job).await?;
        // A job response is bounded. Keep individual reasons in the project log.
        let new = job
            .run
            .skipped()
            .iter()
            .filter(|(path, _)| logged.insert((*path).clone()))
            .map(|(path, reason)| (path.clone(), reason.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        if !new.is_empty() {
            crate::index_management::log_prune_skips(&job.log_root, &new).await?;
        }
        let mut status = locked(&status);
        status.skipped = logged.first().map(|path| {
            (
                logged.len(),
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            )
        });
        *locked(&self.previous) = Some((
            status.id,
            Project {
                run: job.run,
                logged,
            },
        ));
        Ok(result)
    }
}

pub(crate) fn router(prunes: ServedPrunes) -> Router {
    Router::new()
        .route(PATH, post(start))
        .route(STATUS, get(status))
        .with_state(prunes)
}
pub(crate) async fn start(State(prunes): State<ServedPrunes>) -> Response {
    start_selected(prunes, Selection::default())
}

pub(crate) async fn start_repository(
    prunes: ServedPrunes,
    request: axum::extract::Request,
) -> Response {
    use axum::response::IntoResponse as _;
    let Ok(body) = axum::body::to_bytes(request.into_body(), 16 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if body.is_empty() {
        return start(State(prunes)).await;
    }
    let Ok(selection) = serde_json::from_slice(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    start_selected(prunes, selection)
}

fn start_selected(prunes: ServedPrunes, selection: Selection) -> Response {
    use axum::response::IntoResponse as _;
    let started = prunes
        .jobs
        .start(|id| PruneStatus::running(id, selection.target.clone()));
    let first = match started {
        Err(running) if running.target != selection.target => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(running) => running,
        Ok(status) => {
            let first = locked(&status).clone();
            tokio::spawn(async move {
                let result = prunes.run(Arc::clone(&status), selection).await;
                let mut status = locked(&status);
                match result {
                    Ok(result) => {
                        status.result = Some(result);
                        status.state = IndexJobState::Succeeded;
                    }
                    Err(error) => {
                        status.state = IndexJobState::Failed;
                        status.failure = Some(IndexJobFailure {
                            configuration: rift_protocol::lock::ConfigurationFailure::read(&error)
                                .map(Box::new),
                            slug: error.slug().as_str().to_owned(),
                            message: error.to_string(),
                        });
                    }
                }
            });
            first
        }
    };
    json(StatusCode::ACCEPTED, &first)
}
pub(crate) async fn status(State(prunes): State<ServedPrunes>, Path(id): Path<u64>) -> Response {
    use axum::response::IntoResponse as _;
    prunes.jobs.status(id).map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |status| json(StatusCode::OK, &status),
    )
}
/// Starts a prune in the server that serves the selected workspace.
///
/// # Errors
/// Returns a request failure when the server cannot be reached or refuses the workspace.
pub async fn request_index_prune(
    lock: &ServerLock,
    root: &std::path::Path,
) -> Result<PruneStatus, JobRequestFailure> {
    request_project_prune(lock, root, None, None).await
}

/// Runs a project or profile prune through a repository workspace. The previous
/// job id lets sequential profiles share the linked settings and cleanup pass.
///
/// # Errors
/// Returns a request failure if the server refuses or cannot answer the request.
pub async fn request_project_prune(
    lock: &ServerLock,
    root: &std::path::Path,
    target: Option<PathBuf>,
    previous: Option<u64>,
) -> Result<PruneStatus, JobRequestFailure> {
    let body = serde_json::to_vec(&Selection { target, previous })
        .map_err(|error| JobRequestFailure::Unreadable(error.to_string()))?;
    start_job((lock, root), PATH, body)
        .await
        .map(|(_, status)| status)
}
/// Reads a retained prune status from the serving process.
///
/// # Errors
/// Returns a request failure when the server or the retained job is unavailable.
pub async fn read_index_prune(
    lock: &ServerLock,
    root: &std::path::Path,
    id: u64,
) -> Result<PruneStatus, JobRequestFailure> {
    read_job((lock, root), PATH, id).await
}
#[cfg(test)]
mod tests {
    /// #2080: the authenticated routes start a prune and retain its completed result.
    #[tokio::test]
    async fn a_served_prune_keeps_its_result() -> Result<(), Box<dyn std::error::Error>> {
        served_prune(false).await
    }

    #[tokio::test]
    async fn a_served_prune_reports_skips_once_across_profiles()
    -> Result<(), Box<dyn std::error::Error>> {
        served_prune(true).await
    }

    async fn served_prune(profiles: bool) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut settings = "[global]\nenabled = false\n".to_owned();
        if profiles {
            std::fs::create_dir(directory.path().join("dev"))?;
            std::fs::write(directory.path().join("dev/lib.rs"), "pub fn example() {}\n")?;
            settings.push_str("[profiles.dev]\nroot = 'dev'\n");
        }
        crate::server::hermetic_workspace(directory.path(), &settings)?;
        rift_history::fixture::init(directory.path());
        std::fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(directory.path(), "source");
        let parent = tempfile::tempdir()?;
        if profiles {
            let linked = parent.path().join("agent-a");
            rift_history::fixture::git(
                directory.path(),
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    linked.to_str().ok_or("linked path")?,
                ],
            );
            std::fs::write(linked.join("rift.toml"), "[broken\n")?;
        }
        let stop = tokio_util::sync::CancellationToken::new();
        let root = directory.path().canonicalize()?;
        let serving = crate::repository::repository_serving(&root).ok_or("repository")?;
        let server = crate::serve_repository_elected(
            serving,
            stop.clone(),
            rift_index::WorkspaceIndexLimits::default(),
            crate::TokenCheck::Required,
            crate::BuildCheckout::Unversioned,
        )
        .await?;
        let lock = crate::read_serving(&root).ok_or("serving lock")?;
        let mut status = super::request_index_prune(&lock, &root)
            .await
            .map_err(|failure| failure.to_string())?;
        let id = status.id;
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !status.state.ended() {
                status = super::read_index_prune(&lock, &root, id).await?;
            }
            Ok::<_, crate::served_jobs::JobRequestFailure>(status)
        })
        .await?
        .map_err(|failure| failure.to_string())?;
        if profiles {
            let mut profile =
                super::request_project_prune(&lock, &root, Some(root.join("dev")), Some(id))
                    .await
                    .map_err(|error| error.to_string())?;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !profile.state.ended() {
                    profile = super::read_index_prune(&lock, &root, profile.id)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Ok::<_, String>(())
            })
            .await??;
            assert_eq!(result.skipped, Some((1, "agent-a".to_owned())));
            assert_eq!(profile.skipped, result.skipped);
            assert_eq!(
                profile.state,
                rift_protocol::lock::IndexJobState::Succeeded,
                "{profile:?}"
            );
            assert_eq!(profile.result.ok_or("profile result")?.bytes_before, 0);
            assert!(profile.progress.is_some());
        }
        stop.cancel();
        let (guard, _, ended) = server.stopped(std::time::Duration::from_secs(10)).await;
        ended?;
        drop(guard);
        assert_eq!(result.state, rift_protocol::lock::IndexJobState::Succeeded);
        assert_eq!(result.result.ok_or("prune result")?.revisions, 0);
        Ok(())
    }
}
