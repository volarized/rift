//! An index sync handed to the server that serves the workspace: the route that starts one
//! and reads how far it got, and the client calls a command makes.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest as _, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::{
    IndexJobFailure, IndexJobState, IndexSyncMode, IndexSyncRequest, IndexSyncStatus,
    IndexSyncStep, ServerLock,
};

use crate::RiftMcp;
use crate::collection_gate::CollectionBuild;
use crate::http::{INDEX_SYNC_PATH, IdleTracker};
use crate::index_management::{IndexProgress, SyncMode};
use crate::served_jobs::{
    JobRequestFailure, JobSlots, JobStatus, LinedJobStatus, json, locked, read_job, run_in_line,
    start_job,
};

/// Most body bytes of one sync request. A request with both fields set takes under 100 bytes.
pub(crate) const SYNC_REQUEST_BYTES_MAX: usize = 1024;

impl JobStatus for IndexSyncStatus {
    fn id(&self) -> u64 {
        self.id
    }

    fn state(&self) -> IndexJobState {
        self.state
    }
}

impl LinedJobStatus for IndexSyncStatus {
    fn place(&mut self, place: Option<u64>) {
        // A sync that ran does not queue again.
        if self.state != IndexJobState::Queued {
            return;
        }
        if place.is_some() {
            self.position = place;
        } else {
            self.state = IndexJobState::Running;
            self.position = None;
        }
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

    /// Starts a sync unless one waits or runs, and answers the status of the sync that
    /// serves the request: the new one, queued with its place while another worktree's
    /// build holds the collection lane, or the one that waits or runs when it refreshes at
    /// least the rows asked for. A full sync asked for while an initial one waits or runs
    /// is refused with that sync's status.
    fn start(&self, request: IndexSyncRequest) -> Result<IndexSyncStatus, Box<IndexSyncStatus>> {
        let ticket = self.server.sync_ticket();
        let place = ticket.place();
        let started = self.jobs.start(|id| IndexSyncStatus {
            id,
            mode: request.mode,
            state: if place.is_some() {
                IndexJobState::Queued
            } else {
                IndexJobState::Running
            },
            position: place,
            reached: Vec::new(),
            files: 0,
            files_total: 0,
            symbols: 0,
            edges: 0,
            pages: 0,
            revisions: 0,
            failure: None,
            warnings: Vec::new(),
        });
        match started {
            Ok(status) => {
                let first = locked(&status).clone();
                tokio::spawn(run(
                    self.server.clone(),
                    Arc::clone(&self.idle),
                    request,
                    status,
                    ticket,
                ));
                Ok(first)
            }
            Err(running)
                if request.mode == IndexSyncMode::Full
                    && running.mode == IndexSyncMode::Initial =>
            {
                Err(Box::new(running))
            }
            Err(running) => Ok(running),
        }
    }

    /// The sync that waits or runs, if any, without starting or retaining another one.
    pub(crate) fn running(&self) -> Option<IndexSyncStatus> {
        self.jobs.running()
    }

    /// The status of the retained sync `id`.
    pub(crate) fn status(&self, id: u64) -> Option<IndexSyncStatus> {
        self.jobs.status(id)
    }
}

/// Runs one sync in the server and records its place in the line for the collection
/// lane, each step, and its outcome in `status`.
///
/// The sync counts as an active request until it ends, so the idle deadline does not stop
/// the server under it.
async fn run(
    server: RiftMcp,
    idle: Arc<IdleTracker>,
    request: IndexSyncRequest,
    status: Arc<Mutex<IndexSyncStatus>>,
    ticket: CollectionBuild,
) {
    let _active = idle.begin_background();
    let mode = match request.mode {
        IndexSyncMode::Initial => SyncMode::Initial,
        IndexSyncMode::Full => SyncMode::Full,
    };
    let record = |progress: IndexProgress| record_step(&mut locked(&status), progress);
    let result = run_in_line(
        &status,
        || std::future::ready(ticket.place()),
        server.sync_served((mode, request.max_revisions), &ticket, &record),
    )
    .await;
    let mut held = locked(&status);
    match result {
        Ok(synced) => {
            held.state = IndexJobState::Succeeded;
            held.symbols = synced.counts.symbols;
            held.edges = synced.counts.edges;
            held.pages = synced.pages;
            held.revisions = u64::try_from(synced.revisions_written).unwrap_or(u64::MAX);
            held.warnings = synced.warnings;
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
                configuration: rift_protocol::lock::ConfigurationFailure::read(&error)
                    .map(Box::new),
                slug: error.slug().as_str().to_owned(),
                message: error.to_string(),
            });
        }
    }
}

/// Records `progress` in the running sync's `status`, with the counts it carries, so a
/// client that reads the status while the rows are written shows them.
fn record_step(status: &mut IndexSyncStatus, progress: IndexProgress) {
    let step = match progress {
        IndexProgress::Files { done, total } => {
            status.files = done;
            status.files_total = total;
            status.place(None);
            return;
        }
        IndexProgress::SourcePrepared { symbols, edges } => {
            status.symbols = symbols;
            status.edges = edges;
            // The write counts its own files from none.
            status.files = 0;
            status.files_total = 0;
            IndexSyncStep::SourcePrepared
        }
        IndexProgress::DocumentationWritten { pages } => {
            // A client draws the finished docs line as soon as it reads the step.
            status.pages = pages;
            IndexSyncStep::DocumentationWritten
        }
        IndexProgress::SourceIndexed => IndexSyncStep::SourceIndexed,
        IndexProgress::WaitingForIndexWriter => IndexSyncStep::WaitingForIndexWriter,
        IndexProgress::IndexWriterWaitEnded => IndexSyncStep::IndexWriterWaitEnded,
    };
    status.reached.push(step);
    status.place(None);
}

/// `POST /api/index/sync`: starts a sync unless one waits or runs, and answers `202
/// Accepted` with the status of the sync that serves the request, queued with its place
/// while another worktree's build holds the collection lane. A full sync asked for while
/// an initial one waits or runs answers `409 Conflict` with that sync's status. A body over
/// [`SYNC_REQUEST_BYTES_MAX`] answers `413 Payload Too Large` and is not parsed; one that is
/// not a sync request with an accepted revision limit answers `422 Unprocessable Entity`.
///
/// The body is read here, so the bound holds for every route that starts a sync.
pub(crate) async fn start_sync(State(syncs): State<ServedSyncs>, mut request: Request) -> Response {
    DefaultBodyLimit::max(SYNC_REQUEST_BYTES_MAX).apply(&mut request);
    let body = match Bytes::from_request(request, &()).await {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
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

/// Hands an index sync of the workspace at `root` to the server `lock` records, through
/// its authorized `POST /api/index/sync`, and answers the status of the sync the server runs: the one this
/// request started, or the one already running.
///
/// # Errors
///
/// Returns [`JobRequestFailure`] when the request fails, the server refuses it, or its
/// answer is not a status.
pub async fn request_index_sync(
    lock: &ServerLock,
    root: &std::path::Path,
    request: IndexSyncRequest,
) -> Result<IndexSyncStatus, JobRequestFailure> {
    let body = serde_json::to_vec(&request).unwrap_or_default();
    match start_job::<IndexSyncStatus>((lock, root), INDEX_SYNC_PATH, body).await? {
        (reqwest::StatusCode::CONFLICT, running) => Err(JobRequestFailure::Busy(running.mode)),
        (_, status) => Ok(status),
    }
}

/// Reads the status of index sync `id` of the workspace at `root` from the server `lock`
/// records.
///
/// # Errors
///
/// Returns [`JobRequestFailure`] when the request fails, the server no longer retains the
/// sync, or its answer is not a status.
pub async fn read_index_sync(
    lock: &ServerLock,
    root: &std::path::Path,
    id: u64,
) -> Result<IndexSyncStatus, JobRequestFailure> {
    read_job((lock, root), INDEX_SYNC_PATH, id).await
}

#[cfg(test)]
mod tests {
    use rift_protocol::lock::{IndexJobState, IndexSyncMode, IndexSyncStatus, IndexSyncStep};

    use super::record_step;
    use crate::index_management::IndexProgress;

    fn running() -> IndexSyncStatus {
        IndexSyncStatus {
            id: 1,
            mode: IndexSyncMode::Full,
            state: IndexJobState::Running,
            position: None,
            reached: Vec::new(),
            files: 0,
            files_total: 0,
            symbols: 0,
            edges: 0,
            pages: 0,
            revisions: 0,
            failure: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn a_running_sync_reports_the_files_of_each_source_step() {
        let mut status = running();
        record_step(
            &mut status,
            IndexProgress::Files {
                done: 512,
                total: 2_944,
            },
        );
        assert_eq!((status.files, status.files_total), (512, 2_944));
        assert!(status.reached.is_empty());
        record_step(
            &mut status,
            IndexProgress::SourcePrepared {
                symbols: 9_412,
                edges: 21_880,
            },
        );
        assert_eq!((status.files, status.files_total), (0, 0));
        record_step(
            &mut status,
            IndexProgress::Files {
                done: 1_234,
                total: 2_944,
            },
        );
        assert_eq!(status.state, IndexJobState::Running);
        assert_eq!(status.reached, [IndexSyncStep::SourcePrepared]);
        assert_eq!((status.files, status.files_total), (1_234, 2_944));
        let answered: IndexSyncStatus =
            serde_json::from_value(serde_json::to_value(&status).expect("a status serializes"))
                .expect("a status reads back");
        assert_eq!((answered.files, answered.files_total), (1_234, 2_944));
    }

    #[test]
    fn a_served_sync_reports_why_history_waits() {
        let mut status = running();
        record_step(&mut status, IndexProgress::SourceIndexed);
        record_step(&mut status, IndexProgress::WaitingForIndexWriter);
        let wire = serde_json::to_value(&status).expect("a status serializes");
        let answer: IndexSyncStatus = serde_json::from_value(wire).expect("the client reads it");
        assert_eq!(
            answer.reached,
            [
                IndexSyncStep::SourceIndexed,
                IndexSyncStep::WaitingForIndexWriter
            ]
        );
        let server = rift_protocol::lock::ServerIndexStatus {
            step: answer.reached.last().copied(),
            ..Default::default()
        };
        assert_eq!(
            server.progress_text(|count| count.to_string()),
            "indexing, waiting for another process that writes the index"
        );
        record_step(&mut status, IndexProgress::IndexWriterWaitEnded);
        let resumed = rift_protocol::lock::ServerIndexStatus {
            step: status.reached.last().copied(),
            ..server
        };
        assert_eq!(
            resumed.progress_text(|count| count.to_string()),
            "indexing, index writer wait ended"
        );
    }

    #[test]
    fn a_running_sync_reports_the_prepared_counts_before_it_ends() {
        let mut status = running();
        record_step(
            &mut status,
            IndexProgress::SourcePrepared {
                symbols: 9_412,
                edges: 21_880,
            },
        );
        assert_eq!(status.state, IndexJobState::Running);
        assert_eq!(status.reached, [IndexSyncStep::SourcePrepared]);
        assert_eq!((status.symbols, status.edges), (9_412, 21_880));
        record_step(
            &mut status,
            IndexProgress::DocumentationWritten { pages: 3 },
        );
        assert_eq!(status.pages, 3);
        assert_eq!((status.symbols, status.edges), (9_412, 21_880));
    }
}
