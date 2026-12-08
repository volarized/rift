//! The index jobs a server runs for a command, a sync or a compaction: the slots that keep
//! their statuses for the routes that start and read them, and the client calls a command
//! makes to those routes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::ServerLock;

use crate::index_sync::SyncRequestFailure;

/// Bound on one job request: connect, send, and read the answer.
const JOB_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Most bytes of one job status answer a client reads.
const JOB_STATUS_BYTES_MAX: usize = 64 * 1024;
/// Most finished jobs a server keeps the status of, beside the one that runs, so a client
/// that polls late still reads its own job's outcome.
const RETAINED_JOBS_MAX: usize = 8;

/// The status document of one kind of job.
pub(crate) trait JobStatus: Clone + serde::Serialize + Send + 'static {
    /// The job's id, counted from 1 within one server process.
    fn id(&self) -> u64;
    /// Whether the job still runs.
    fn running(&self) -> bool;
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
        if recent.jobs.len() > RETAINED_JOBS_MAX {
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

fn client() -> Result<reqwest::Client, SyncRequestFailure> {
    // The server listens on the loopback; a proxy variable must not route the request away.
    reqwest::Client::builder()
        .no_proxy()
        .timeout(JOB_REQUEST_TIMEOUT)
        .build()
        .map_err(SyncRequestFailure::Failed)
}

/// The status a job route answered and the code it answered with; a code other than
/// success or `409 Conflict` is refused.
async fn status_of<Status: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> Result<(reqwest::StatusCode, Status), SyncRequestFailure> {
    let answered = response.status();
    if !answered.is_success() && answered != reqwest::StatusCode::CONFLICT {
        return Err(SyncRequestFailure::Refused(answered));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(SyncRequestFailure::Failed)? {
        if chunk.len() > JOB_STATUS_BYTES_MAX - body.len() {
            return Err(SyncRequestFailure::Unreadable(format!(
                "the status exceeds {JOB_STATUS_BYTES_MAX} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let status = serde_json::from_slice(&body)
        .map_err(|error| SyncRequestFailure::Unreadable(error.to_string()))?;
    Ok((answered, status))
}

/// `POST`s `body` to the job route `path` of the server `lock` records.
pub(crate) async fn start_job<Status: serde::de::DeserializeOwned>(
    lock: &ServerLock,
    path: &str,
    body: Vec<u8>,
) -> Result<(reqwest::StatusCode, Status), SyncRequestFailure> {
    let response = client()?
        .post(format!("http://127.0.0.1:{}{path}", lock.port))
        .bearer_auth(&lock.token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(SyncRequestFailure::Failed)?;
    status_of(response).await
}

/// Reads job `id` below the job route `path` of the server `lock` records.
pub(crate) async fn read_job<Status: serde::de::DeserializeOwned>(
    lock: &ServerLock,
    path: &str,
    id: u64,
) -> Result<Status, SyncRequestFailure> {
    let response = client()?
        .get(format!("http://127.0.0.1:{}{path}/{id}", lock.port))
        .bearer_auth(&lock.token)
        .send()
        .await
        .map_err(SyncRequestFailure::Failed)?;
    match status_of(response).await? {
        (reqwest::StatusCode::CONFLICT, _) => {
            Err(SyncRequestFailure::Refused(reqwest::StatusCode::CONFLICT))
        }
        (_, status) => Ok(status),
    }
}
