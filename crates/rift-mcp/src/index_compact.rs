//! An index compaction handed to the server that serves the workspace: the route that
//! starts one and reads how far it got, and the client calls a command makes.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::{
    IndexCompactStatus, IndexCompactStep, IndexJobFailure, IndexJobState, ServerLock,
};

use crate::RiftMcp;
use crate::http::{INDEX_COMPACT_PATH, IdleTracker};
use crate::served_jobs::{
    JobRequestFailure, JobSlots, JobStatus, json, locked, read_job, start_job,
};

impl JobStatus for IndexCompactStatus {
    fn id(&self) -> u64 {
        self.id
    }

    fn state(&self) -> IndexJobState {
        self.state
    }
}

/// The recent index compactions one server ran, shared by its route handlers.
#[derive(Clone)]
pub(crate) struct ServedCompactions {
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    jobs: JobSlots<IndexCompactStatus>,
}

impl ServedCompactions {
    pub(crate) fn new(server: RiftMcp, idle: Arc<IdleTracker>) -> Self {
        Self {
            server,
            idle,
            jobs: JobSlots::new(),
        }
    }

    /// Starts a compaction unless one runs, and answers the status of the compaction that
    /// serves the request: the new one or the running one.
    fn start(&self) -> IndexCompactStatus {
        let started = self.jobs.start(|id| IndexCompactStatus {
            id,
            state: IndexJobState::Running,
            step: None,
            tables_done: 0,
            tables_total: 0,
            repository: false,
            failure: None,
        });
        match started {
            Ok(status) => {
                let first = locked(&status).clone();
                tokio::spawn(run(self.server.clone(), Arc::clone(&self.idle), status));
                first
            }
            Err(running) => running,
        }
    }
}

/// Runs one compaction in the server and records each step and its outcome in `status`.
/// The compaction counts as an active request until it ends.
async fn run(server: RiftMcp, idle: Arc<IdleTracker>, status: Arc<Mutex<IndexCompactStatus>>) {
    let _active = idle.begin_background();
    let record = |step: IndexCompactStep| {
        let mut status = locked(&status);
        status.step = Some(step);
        if let IndexCompactStep::Tables { done, total } = step {
            status.tables_done = done;
            status.tables_total = total;
        }
    };
    let result = server.compact_served(&record).await;
    let mut held = locked(&status);
    match result {
        Ok(repository) => {
            held.state = IndexJobState::Succeeded;
            held.repository = repository;
        }
        Err(error) => {
            rift_tracing::warn!(
                component = "index",
                operation = "index.compact",
                %error,
                "the served index compaction failed"
            );
            held.state = IndexJobState::Failed;
            held.failure = Some(IndexJobFailure {
                configuration: rift_protocol::lock::ConfigurationFailure::read(&error)
                    .map(Box::new),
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

/// `GET /api/index/compact/{id}`: the status of compaction `id`, `404 Not Found` once the
/// server no longer retains it.
pub(crate) async fn compact_status(
    State(compactions): State<ServedCompactions>,
    Path(id): Path<u64>,
) -> Response {
    match compactions.jobs.status(id) {
        Some(status) => json(StatusCode::OK, &status),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Hands an index compaction of the workspace at `root` to the server `lock` records,
/// through its authorized `POST /api/index/compact`, and answers the status of the compaction the server runs.
///
/// # Errors
///
/// Returns [`JobRequestFailure`] when the request fails, the server refuses it, or its
/// answer is not a status.
pub async fn request_index_compact(
    lock: &ServerLock,
    root: &std::path::Path,
) -> Result<IndexCompactStatus, JobRequestFailure> {
    start_job((lock, root), INDEX_COMPACT_PATH, Vec::new())
        .await
        .map(|(_, status)| status)
}

/// Reads the status of index compaction `id` of the workspace at `root` from the server
/// `lock` records.
///
/// # Errors
///
/// Returns [`JobRequestFailure`] when the request fails, the server no longer retains the
/// compaction, or its answer is not a status.
pub async fn read_index_compact(
    lock: &ServerLock,
    root: &std::path::Path,
    id: u64,
) -> Result<IndexCompactStatus, JobRequestFailure> {
    read_job((lock, root), INDEX_COMPACT_PATH, id).await
}
