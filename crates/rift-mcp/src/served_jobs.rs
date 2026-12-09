//! The index jobs a server runs for a command, a sync or a compaction: the slots that keep
//! their statuses for the routes that start and read them, and the client calls a command
//! makes to those routes.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::ServerLock;

use crate::http::{WORKSPACE_ROOT_HEADER, WorkspaceRefusal};

/// Bound on one job request: connect, send, and read the answer.
const JOB_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Most bytes of one job status answer a client reads.
const JOB_STATUS_BYTES_MAX: usize = 64 * 1024;
/// Most jobs of one kind a server keeps the status of, the running one included, so a
/// client that polls late still reads its own job's outcome.
const RETAINED_JOBS_MAX: usize = 8;

/// The status document of one kind of job.
pub(crate) trait JobStatus: Clone + serde::Serialize + Send + 'static {
    /// The job's id, counted from 1 within one server process.
    fn id(&self) -> u64;
    /// Whether the job still runs.
    fn running(&self) -> bool;
}

/// Why a job request, a sync's or a compaction's, to the serving server did not answer a
/// status.
#[derive(Debug)]
pub enum JobRequestFailure {
    /// The request could not be built or sent, or its answer could not be read.
    Failed(reqwest::Error),
    /// The server answered with something other than a status.
    Refused(reqwest::StatusCode),
    /// A sync of fewer rows than asked for runs in the server.
    Busy(rift_protocol::lock::IndexSyncMode),
    /// The answer was not a status document.
    Unreadable(String),
    /// The repository's server refused the workspace the request names.
    Workspace(WorkspaceRefusal),
}

impl std::fmt::Display for JobRequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(formatter, "the request failed: {error}"),
            Self::Refused(status) => write!(formatter, "the server answered {status}"),
            Self::Busy(mode) => write!(
                formatter,
                "an {} sync runs in the server; retry once it ends",
                match mode {
                    rift_protocol::lock::IndexSyncMode::Initial => "initial",
                    rift_protocol::lock::IndexSyncMode::Full => "full",
                }
            ),
            Self::Unreadable(detail) => write!(formatter, "the answer was unreadable: {detail}"),
            Self::Workspace(refusal) => formatter.write_str(refusal.remedy()),
        }
    }
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The recent jobs of one kind a server ran, newest last, shared by its route handlers.
pub(crate) struct JobSlots<Status> {
    recent: Arc<Mutex<RecentJobs<Status>>>,
}

impl<Status> Clone for JobSlots<Status> {
    fn clone(&self) -> Self {
        Self {
            recent: Arc::clone(&self.recent),
        }
    }
}

struct RecentJobs<Status> {
    next_id: u64,
    jobs: VecDeque<Arc<Mutex<Status>>>,
}

impl<Status: JobStatus> JobSlots<Status> {
    pub(crate) fn new() -> Self {
        Self {
            recent: Arc::new(Mutex::new(RecentJobs {
                next_id: 0,
                jobs: VecDeque::new(),
            })),
        }
    }

    /// Retains a new job whose first status `status` builds from its id, unless one runs:
    /// answers the new job's shared status, or the running job's status.
    pub(crate) fn start(
        &self,
        status: impl FnOnce(u64) -> Status,
    ) -> Result<Arc<Mutex<Status>>, Status> {
        let mut recent = locked(&self.recent);
        if let Some(running) = recent.jobs.back() {
            let running = locked(running).clone();
            if running.running() {
                return Err(running);
            }
        }
        recent.next_id = recent.next_id.saturating_add(1);
        let started = Arc::new(Mutex::new(status(recent.next_id)));
        if recent.jobs.len() >= RETAINED_JOBS_MAX {
            recent.jobs.pop_front();
        }
        recent.jobs.push_back(Arc::clone(&started));
        Ok(started)
    }

    /// The running job, if any.
    pub(crate) fn running(&self) -> Option<Status> {
        locked(&self.recent)
            .jobs
            .back()
            .map(|status| locked(status).clone())
            .filter(JobStatus::running)
    }

    /// The status of the retained job `id`.
    pub(crate) fn status(&self, id: u64) -> Option<Status> {
        locked(&self.recent)
            .jobs
            .iter()
            .map(|status| locked(status).clone())
            .find(|status| status.id() == id)
    }
}

/// A status document as the answer `status` carries.
pub(crate) fn json<Status: serde::Serialize>(status: StatusCode, document: &Status) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        serde_json::to_string(document).unwrap_or_default(),
    )
        .into_response()
}

fn client() -> Result<reqwest::Client, JobRequestFailure> {
    // The server listens on the loopback; a proxy variable must not route the request away.
    reqwest::Client::builder()
        .no_proxy()
        .timeout(JOB_REQUEST_TIMEOUT)
        .build()
        .map_err(JobRequestFailure::Failed)
}

/// The status a job route answered and the code it answered with; a code other than
/// success or `409 Conflict` is refused, and so is a `409 Conflict` that names a refused
/// workspace instead of a running job.
async fn status_of<Status: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> Result<(reqwest::StatusCode, Status), JobRequestFailure> {
    let answered = response.status();
    if !answered.is_success() && answered != reqwest::StatusCode::CONFLICT {
        return Err(JobRequestFailure::Refused(answered));
    }
    if let Some(refusal) = WorkspaceRefusal::named_by(response.headers()) {
        return Err(JobRequestFailure::Workspace(refusal));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(JobRequestFailure::Failed)? {
        if chunk.len() > JOB_STATUS_BYTES_MAX - body.len() {
            return Err(JobRequestFailure::Unreadable(format!(
                "the status exceeds {JOB_STATUS_BYTES_MAX} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let status = serde_json::from_slice(&body)
        .map_err(|error| JobRequestFailure::Unreadable(error.to_string()))?;
    Ok((answered, status))
}

/// Names the workspace at `root` on a request to the server that serves it: a server of
/// a repository reads the header to select the worktree, and any other server ignores it.
/// A root that cannot be resolved or spelled as a header value names no workspace.
pub(crate) fn for_workspace(
    request: reqwest::RequestBuilder,
    root: &Path,
) -> reqwest::RequestBuilder {
    let value = std::fs::canonicalize(root)
        .ok()
        .and_then(|root| HeaderValue::from_str(&root.to_string_lossy()).ok());
    match value {
        Some(value) => request.header(WORKSPACE_ROOT_HEADER, value),
        None => request,
    }
}

/// `POST`s `body` to the job route `path` of the server `lock` records, for the workspace
/// at `root`.
pub(crate) async fn start_job<Status: serde::de::DeserializeOwned>(
    (lock, root): (&ServerLock, &Path),
    path: &str,
    body: Vec<u8>,
) -> Result<(reqwest::StatusCode, Status), JobRequestFailure> {
    let response = for_workspace(
        client()?.post(format!("http://127.0.0.1:{}{path}", lock.port)),
        root,
    )
    .bearer_auth(&lock.token)
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .body(body)
    .send()
    .await
    .map_err(JobRequestFailure::Failed)?;
    status_of(response).await
}

/// Reads job `id` below the job route `path` of the server `lock` records, for the
/// workspace at `root`.
pub(crate) async fn read_job<Status: serde::de::DeserializeOwned>(
    (lock, root): (&ServerLock, &Path),
    path: &str,
    id: u64,
) -> Result<Status, JobRequestFailure> {
    let response = for_workspace(
        client()?.get(format!("http://127.0.0.1:{}{path}/{id}", lock.port)),
        root,
    )
    .bearer_auth(&lock.token)
    .send()
    .await
    .map_err(JobRequestFailure::Failed)?;
    match status_of(response).await? {
        (reqwest::StatusCode::CONFLICT, _) => {
            Err(JobRequestFailure::Refused(reqwest::StatusCode::CONFLICT))
        }
        (_, status) => Ok(status),
    }
}

#[cfg(test)]
mod tests {
    use super::{JobSlots, JobStatus, RETAINED_JOBS_MAX, locked};

    #[derive(Clone, Debug, serde::Serialize)]
    struct Job {
        id: u64,
        running: bool,
    }

    impl JobStatus for Job {
        fn id(&self) -> u64 {
            self.id
        }

        fn running(&self) -> bool {
            self.running
        }
    }

    /// At the cap, a new job drops the oldest status, so the slots keep the cap, not one
    /// more.
    #[test]
    fn the_slots_keep_at_most_the_cap_of_jobs() {
        let slots = JobSlots::new();
        let total = u64::try_from(RETAINED_JOBS_MAX).unwrap_or(u64::MAX) + 1;
        for _ in 0..total {
            let started = slots
                .start(|id| Job { id, running: true })
                .unwrap_or_else(|running| panic!("job {} still runs", running.id));
            locked(&started).running = false;
        }
        assert!(slots.status(1).is_none(), "the oldest job left");
        for id in 2..=total {
            assert!(slots.status(id).is_some(), "job {id} is retained");
        }
        assert_eq!(locked(&slots.recent).jobs.len(), RETAINED_JOBS_MAX);
    }
}
