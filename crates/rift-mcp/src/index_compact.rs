//! An index compaction handed to the server that serves the workspace: the route that
//! starts one and reads how far it got, and the client calls a command makes.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::{
    IndexCompactStatus, IndexCompactStep, IndexSyncFailure, IndexSyncState, ServerLock,
};

use crate::RiftMcp;
use crate::http::{INDEX_COMPACT_PATH, IdleTracker};
use crate::index_sync::{SyncRequestFailure, client, read_bounded};

/// The latest index compaction one server ran, shared by its route handlers.
#[derive(Clone)]
pub(crate) struct ServedCompactions {
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    latest: Arc<Mutex<Option<Arc<Mutex<IndexCompactStatus>>>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ServedCompactions {
    pub(crate) fn new(server: RiftMcp, idle: Arc<IdleTracker>) -> Self {
        Self {
            server,
            idle,
            latest: Arc::new(Mutex::new(None)),
        }
    }

    /// Starts a compaction unless one runs, and answers the status of the compaction that
    /// serves the request: the new one or the running one.
    fn start(&self) -> IndexCompactStatus {
        let mut latest = locked(&self.latest);
        let id = match latest.as_ref() {
            Some(status) => {
                let status = locked(status).clone();
                if status.state == IndexSyncState::Running {
                    return status;
                }
                status.id.saturating_add(1)
            }
            None => 1,
        };
        let status = Arc::new(Mutex::new(IndexCompactStatus {
            id,
            state: IndexSyncState::Running,
            step: None,
            repository: false,
            failure: None,
        }));
        *latest = Some(Arc::clone(&status));
        drop(latest);
        let started = locked(&status).clone();
        tokio::spawn(run(self.server.clone(), Arc::clone(&self.idle), status));
        started
    }

    fn status(&self, id: u64) -> Option<IndexCompactStatus> {
        locked(&self.latest)
            .as_ref()
            .map(|status| locked(status).clone())
            .filter(|status| status.id == id)
    }
}

/// Runs one compaction in the server and records each step and its outcome in `status`.
/// The compaction counts as an active request until it ends.
async fn run(server: RiftMcp, idle: Arc<IdleTracker>, status: Arc<Mutex<IndexCompactStatus>>) {
    let _active = idle.begin();
    let record = |step: IndexCompactStep| locked(&status).step = Some(step);
    let result = server.compact_served(&record).await;
    let mut held = locked(&status);
    match result {
        Ok(repository) => {
            held.state = IndexSyncState::Succeeded;
            held.repository = repository;
        }
        Err(error) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.compact",
                %error,
                "the served index compaction failed"
            );
            held.state = IndexSyncState::Failed;
            held.failure = Some(IndexSyncFailure {
                slug: error.slug().as_str().to_owned(),
                message: error.to_string(),
            });
        }
    }
}

/// `POST /api/index/compact`: starts a compaction unless one runs, and answers `202
/// Accepted` with the status of the compaction that serves the request.
pub(crate) async fn start_compact(State(compactions): State<ServedCompactions>) -> Response {
    json(StatusCode::ACCEPTED, &compactions.start())
}

/// `GET /api/index/compact/{id}`: the status of compaction `id`, `404 Not Found` once a
/// later one replaced it.
pub(crate) async fn compact_status(
    State(compactions): State<ServedCompactions>,
    Path(id): Path<u64>,
) -> Response {
    match compactions.status(id) {
        Some(status) => json(StatusCode::OK, &status),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn json(status: StatusCode, document: &IndexCompactStatus) -> Response {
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

async fn status_of(response: reqwest::Response) -> Result<IndexCompactStatus, SyncRequestFailure> {
    let answered = response.status();
    if !answered.is_success() {
        return Err(SyncRequestFailure::Refused(answered));
    }
    let body = read_bounded(response).await?;
    serde_json::from_slice(&body).map_err(|error| SyncRequestFailure::Unreadable(error.to_string()))
}

/// Hands an index compaction to the server `lock` records, through its authorized `POST
/// /api/index/compact`, and answers the status of the compaction the server runs.
///
/// # Errors
///
/// Returns [`SyncRequestFailure`] when the request fails, the server refuses it, or its
/// answer is not a status.
pub async fn request_index_compact(
    lock: &ServerLock,
) -> Result<IndexCompactStatus, SyncRequestFailure> {
    let response = client()?
        .post(format!(
            "http://127.0.0.1:{}{INDEX_COMPACT_PATH}",
            lock.port
        ))
        .bearer_auth(&lock.token)
        .send()
        .await
        .map_err(SyncRequestFailure::Failed)?;
    status_of(response).await
}

/// Reads the status of index compaction `id` of the server `lock` records.
///
/// # Errors
///
/// Returns [`SyncRequestFailure`] when the request fails, the server no longer retains the
/// compaction, or its answer is not a status.
pub async fn read_index_compact(
    lock: &ServerLock,
    id: u64,
) -> Result<IndexCompactStatus, SyncRequestFailure> {
    let response = client()?
        .get(format!(
            "http://127.0.0.1:{}{INDEX_COMPACT_PATH}/{id}",
            lock.port
        ))
        .bearer_auth(&lock.token)
        .send()
        .await
        .map_err(SyncRequestFailure::Failed)?;
    status_of(response).await
}
