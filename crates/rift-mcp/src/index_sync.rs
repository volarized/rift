//! An index sync handed to the server that serves the workspace: the route that starts one
//! and reads how far it got, and the client calls a command makes.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::{
    IndexJobFailure, IndexJobState, IndexSyncMode, IndexSyncRequest, IndexSyncStatus,
    IndexSyncStep, ServerLock,
};

use crate::RiftMcp;
use crate::http::{INDEX_SYNC_PATH, IdleTracker};
use crate::index_management::{IndexProgress, SyncMode};
use crate::served_jobs::{JobSlots, JobStatus, json, locked, read_job, start_job};

impl JobStatus for IndexSyncStatus {
    fn id(&self) -> u64 {
        self.id
    }

    fn running(&self) -> bool {
        self.state == IndexJobState::Running
    }
}

/// The recent index syncs one server ran, shared by its route handlers.
#[derive(Clone)]
pub(crate) struct ServedSyncs {
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    jobs: JobSlots<IndexSyncStatus>,
}

impl ServedSyncs {
    pub(crate) fn new(server: RiftMcp, idle: Arc<IdleTracker>) -> Self {
        Self {
            server,
            idle,
            jobs: JobSlots::new(),
        }
    }

    /// Starts a sync unless one runs, and answers the status of the sync that serves the
    /// request: the new one, or the running one when it refreshes at least the rows asked
    /// for. A full sync asked for while an initial one runs is refused with the running
    /// sync's status.
    fn start(&self, request: IndexSyncRequest) -> Result<IndexSyncStatus, IndexSyncStatus> {
        let started = self.jobs.start(|id| IndexSyncStatus {
            id,
            mode: request.mode,
            state: IndexJobState::Running,
            reached: Vec::new(),
            symbols: 0,
            edges: 0,
            pages: 0,
            revisions: 0,
            failure: None,
        });
        match started {
            Ok(status) => {
                let first = locked(&status).clone();
                tokio::spawn(run(
                    self.server.clone(),
                    Arc::clone(&self.idle),
                    request,
                    status,
                ));
                Ok(first)
            }
            Err(running)
                if request.mode == IndexSyncMode::Full
                    && running.mode == IndexSyncMode::Initial =>
            {
                Err(running)
            }
            Err(running) => Ok(running),
        }
    }

    /// The running sync, if any, without starting or retaining another one.
    pub(crate) fn running(&self) -> Option<IndexSyncStatus> {
        self.jobs.running()
    }

    /// The status of the retained sync `id`.
    fn status(&self, id: u64) -> Option<IndexSyncStatus> {
        self.jobs.status(id)
    }
}

/// Runs one sync in the server and records each step and its outcome in `status`.
///
/// The sync counts as an active request until it ends, so the idle deadline does not stop
/// the server under it.
async fn run(
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    request: IndexSyncRequest,
    status: Arc<Mutex<IndexSyncStatus>>,
) {
    let _active = idle.begin();
    let mode = match request.mode {
        IndexSyncMode::Initial => SyncMode::Initial,
        IndexSyncMode::Full => SyncMode::Full,
    };
    let record = |progress: IndexProgress| {
        let mut held = locked(&status);
        let step = match progress {
            IndexProgress::SourcePrepared => IndexSyncStep::SourcePrepared,
            IndexProgress::DocumentationWritten { pages } => {
                // A client draws the finished docs line as soon as it reads the step.
                held.pages = pages;
                IndexSyncStep::DocumentationWritten
            }
            IndexProgress::SourceIndexed => IndexSyncStep::SourceIndexed,
        };
        held.reached.push(step);
    };
    let result = server
        .sync_served(mode, request.max_revisions, &record)
        .await;
    let mut held = locked(&status);
    match result {
        Ok(synced) => {
            held.state = IndexJobState::Succeeded;
            held.symbols = synced.counts.symbols;
            held.edges = synced.counts.edges;
            held.pages = synced.pages;
            held.revisions = u64::try_from(synced.revisions_written).unwrap_or(u64::MAX);
        }
        Err(error) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.sync",
                %error,
                "the served index sync failed"
            );
            held.state = IndexJobState::Failed;
            held.failure = Some(IndexJobFailure {
                slug: error.slug().as_str().to_owned(),
                message: error.to_string(),
            });
        }
    }
}

/// `POST /api/index/sync`: starts a sync unless one runs, and answers `202 Accepted` with
/// the status of the sync that serves the request. A full sync asked for while an initial
/// one runs answers `409 Conflict` with the running sync's status. A body that is not a
/// sync request with an accepted revision limit answers `422 Unprocessable Entity`.
pub(crate) async fn start_sync(State(syncs): State<ServedSyncs>, body: Bytes) -> Response {
    let request = match serde_json::from_slice::<IndexSyncRequest>(&body) {
        Ok(request) => request,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    };
    if let Err(error) = crate::index_management::accept_revisions(request.max_revisions) {
        return (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response();
    }
    match syncs.start(request) {
        Ok(status) => json(StatusCode::ACCEPTED, &status),
        Err(running) => json(StatusCode::CONFLICT, &running),
    }
}

/// `GET /api/index/sync/{id}`: the status of sync `id`, `404 Not Found` once the server no
/// longer retains it.
pub(crate) async fn sync_status(State(syncs): State<ServedSyncs>, Path(id): Path<u64>) -> Response {
    match syncs.status(id) {
        Some(status) => json(StatusCode::OK, &status),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Why a sync request to the serving server did not answer a status.
#[derive(Debug)]
pub enum SyncRequestFailure {
    /// The request could not be built or sent, or its answer could not be read.
    Failed(reqwest::Error),
    /// The server answered with something other than a status.
    Refused(reqwest::StatusCode),
    /// A sync of fewer rows than asked for runs in the server.
    Busy(IndexSyncMode),
    /// The answer was not a status document.
    Unreadable(String),
}

impl std::fmt::Display for SyncRequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(formatter, "the request failed: {error}"),
            Self::Refused(status) => write!(formatter, "the server answered {status}"),
            Self::Busy(mode) => write!(
                formatter,
                "an {} sync runs in the server; retry once it ends",
                match mode {
                    IndexSyncMode::Initial => "initial",
                    IndexSyncMode::Full => "full",
                }
            ),
            Self::Unreadable(detail) => write!(formatter, "the answer was unreadable: {detail}"),
        }
    }
}

/// Hands an index sync to the server `lock` records, through its authorized `POST
/// /api/index/sync`, and answers the status of the sync the server runs: the one this
/// request started, or the one already running.
///
/// # Errors
///
/// Returns [`SyncRequestFailure`] when the request fails, the server refuses it, or its
/// answer is not a status.
pub async fn request_index_sync(
    lock: &ServerLock,
    request: IndexSyncRequest,
) -> Result<IndexSyncStatus, SyncRequestFailure> {
    let body = serde_json::to_vec(&request).unwrap_or_default();
    match start_job::<IndexSyncStatus>(lock, INDEX_SYNC_PATH, body).await? {
        (reqwest::StatusCode::CONFLICT, running) => Err(SyncRequestFailure::Busy(running.mode)),
        (_, status) => Ok(status),
    }
}

/// Reads the status of index sync `id` of the server `lock` records.
///
/// # Errors
///
/// Returns [`SyncRequestFailure`] when the request fails, the server no longer retains the
/// sync, or its answer is not a status.
pub async fn read_index_sync(
    lock: &ServerLock,
    id: u64,
) -> Result<IndexSyncStatus, SyncRequestFailure> {
    read_job(lock, INDEX_SYNC_PATH, id).await
}
