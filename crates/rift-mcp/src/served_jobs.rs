//! The index jobs a server runs for a command, a sync or a compaction: the slots that keep
//! their statuses for the routes that start and read them, and the client calls a command
//! makes to those routes.

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use rift_protocol::lock::{IndexJobState, ServerLock};

use crate::http::{WORKSPACE_ROOT_HEADER, WorkspaceRefusal};
use crate::spawn::START_WAIT_MAX;

/// Bound on connecting for one job request, and on one read of a job's status. The request
/// that starts a job is answered within [`START_WAIT_MAX`]: the server opens the worktree
/// first when it does not hold it yet.
const JOB_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Most bytes of one job status answer a client reads.
const JOB_STATUS_BYTES_MAX: usize = 64 * 1024;
/// Most jobs of one kind a server keeps the status of, the running one included, so a
/// client that polls late still reads its own job's outcome.
const RETAINED_JOBS_MAX: usize = 8;

/// How often a job that waits for the collection lane reads its place in the line.
const PLACE_READ_INTERVAL: Duration = Duration::from_millis(100);

/// The status document of one kind of job.
pub(crate) trait JobStatus: Clone + serde::Serialize + Send + 'static {
    /// The job's id, counted from 1 within one server process.
    fn id(&self) -> u64;
    /// Where the job stands.
    fn state(&self) -> IndexJobState;

    /// Whether the job has not ended: it waits for its turn or runs.
    fn running(&self) -> bool {
        !self.state().ended()
    }
}

/// The status document of a job that can wait for the collection lane.
pub(crate) trait LinedJobStatus: JobStatus {
    /// Records the job's `place` in the line for the collection lane, `1` for the next
    /// one: a job with none, or one that passed a step, runs.
    fn place(&mut self, place: Option<u64>);
}

/// Runs `work` and, until it ends, records in `status` the place `place` reads for it in
/// the line for the collection lane at every [`PLACE_READ_INTERVAL`].
pub(crate) async fn run_in_line<
    Status: LinedJobStatus,
    Place: Future<Output = Option<u64>>,
    Output,
>(
    status: &Mutex<Status>,
    place: impl Fn() -> Place,
    work: impl Future<Output = Output>,
) -> Output {
    let mut work = std::pin::pin!(work);
    loop {
        let read = place().await;
        locked(status).place(read);
        tokio::select! {
            output = &mut work => return output,
            () = tokio::time::sleep(PLACE_READ_INTERVAL) => {}
        }
    }
}

/// Why a job request, a sync's or a compaction's, to the serving server did not answer a
/// status.
#[derive(Debug)]
pub enum JobRequestFailure {
    /// The request could not be built or sent, or its answer could not be read.
    Failed(reqwest::Error),
    /// The server answered with something other than a status.
    Refused(reqwest::StatusCode),
    /// A sync of fewer rows than asked for waits or runs in the server.
    Busy(rift_protocol::lock::IndexSyncMode),
    /// The answer was not a status document.
    Unreadable(String),
    /// The repository's server refused the workspace the request names.
    Workspace(WorkspaceRefusal),
}

impl std::fmt::Display for JobRequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => {
                let outcome = if error.is_timeout() {
                    "timed out"
                } else {
                    "failed"
                };
                write!(formatter, "the request {outcome}: {error}")?;
                let mut source = std::error::Error::source(error);
                while let Some(cause) = source {
                    write!(formatter, ": {cause}")?;
                    source = cause.source();
                }
                Ok(())
            }
            Self::Refused(status) => write!(formatter, "the server answered {status}"),
            Self::Busy(mode) => write!(
                formatter,
                "an {} sync waits or runs in the server; retry once it ends",
                match mode {
                    rift_protocol::lock::IndexSyncMode::Initial => "initial",
                    rift_protocol::lock::IndexSyncMode::Full => "full",
                }
            ),
            Self::Unreadable(detail) => write!(formatter, "the answer was unreadable: {detail}"),
            Self::Workspace(refusal) => formatter.write_str(&refusal.remedy()),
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

/// A client whose requests are answered within `answer_max`.
fn client(answer_max: Duration) -> Result<reqwest::Client, JobRequestFailure> {
    // The server listens on the loopback; a proxy variable must not route the request away.
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(JOB_REQUEST_TIMEOUT)
        .timeout(answer_max)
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
        client(START_WAIT_MAX)?.post(format!("http://127.0.0.1:{}{path}", lock.port)),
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
        client(JOB_REQUEST_TIMEOUT)?.get(format!("http://127.0.0.1:{}{path}/{id}", lock.port)),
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
    use std::error::Error;
    use std::future::IntoFuture as _;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::http::StatusCode;
    use rift_protocol::lock::{IndexJobState, ProductIdentity, ServerLock};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::{
        JOB_REQUEST_TIMEOUT, JobSlots, JobStatus, LinedJobStatus, RETAINED_JOBS_MAX, json, locked,
        run_in_line, start_job,
    };
    use crate::collection_gate::{CollectionGate, CollectionPriority};
    use crate::spawn::START_WAIT_MAX;

    type TestResult = Result<(), Box<dyn Error>>;

    /// Failure bound on one step; never a way to order two events.
    const STEP_MAX: Duration = Duration::from_secs(10);

    #[derive(Clone, Debug, serde::Serialize)]
    struct Job {
        id: u64,
        state: IndexJobState,
        position: Option<u64>,
    }

    impl JobStatus for Job {
        fn id(&self) -> u64 {
            self.id
        }

        fn state(&self) -> IndexJobState {
            self.state
        }
    }

    impl LinedJobStatus for Job {
        fn place(&mut self, place: Option<u64>) {
            if self.state.ended() {
                return;
            }
            self.position = place;
            self.state = match place {
                Some(_) => IndexJobState::Queued,
                None => IndexJobState::Running,
            };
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
                .start(|id| Job {
                    id,
                    state: IndexJobState::Running,
                    position: None,
                })
                .unwrap_or_else(|running| panic!("job {} still runs", running.id));
            locked(&started).state = IndexJobState::Succeeded;
        }
        assert!(slots.status(1).is_none(), "the oldest job left");
        for id in 2..=total {
            assert!(slots.status(id).is_some(), "job {id} is retained");
        }
        assert_eq!(locked(&slots.recent).jobs.len(), RETAINED_JOBS_MAX);
    }

    /// The request that starts a job waits past the bound of a status read while the server
    /// opens the worktree. One that outlasts its own bound names the timeout and its cause.
    #[tokio::test]
    async fn a_start_waits_for_the_opening_of_its_worktree() -> TestResult {
        const PATH: &str = "/job";
        let asked = Arc::new(Notify::new());
        let opened = Arc::new(Notify::new());
        let answer = {
            let (asked, opened) = (Arc::clone(&asked), Arc::clone(&opened));
            move || async move {
                asked.notify_one();
                opened.notified().await;
                json(StatusCode::ACCEPTED, &1_u64)
            }
        };
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let lock = ServerLock {
            port: listener.local_addr()?.port(),
            token: "token".to_owned(),
            pid: std::process::id(),
            identity: ProductIdentity {
                version: "0.0.9".to_owned(),
            },
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        };
        let router = axum::Router::new().route(PATH, axum::routing::post(answer));
        let serving = tokio::spawn(axum::serve(listener, router).into_future());
        let start = || {
            let lock = lock.clone();
            tokio::spawn(async move {
                start_job::<u64>((&lock, Path::new("/work/codex-1")), PATH, Vec::new()).await
            })
        };

        let started = start();
        tokio::time::timeout(STEP_MAX, asked.notified()).await?;
        passes(JOB_REQUEST_TIMEOUT * 2).await;
        opened.notify_one();
        let (code, id) = started.await?.map_err(|failure| failure.to_string())?;
        assert_eq!((code, id), (reqwest::StatusCode::ACCEPTED, 1));

        let started = start();
        tokio::time::timeout(STEP_MAX, asked.notified()).await?;
        passes(START_WAIT_MAX * 2).await;
        let failure = started
            .await?
            .expect_err("the server never answers")
            .to_string();
        assert!(
            failure.starts_with("the request timed out: ")
                && failure.ends_with(": operation timed out"),
            "{failure}"
        );
        serving.abort();
        Ok(())
    }

    /// Moves the runtime's clock on by `time`, without waiting for it.
    async fn passes(time: Duration) {
        tokio::time::pause();
        tokio::time::advance(time).await;
        tokio::time::resume();
    }

    /// Waits until the status `job` holds reads `expected`.
    async fn reaches(
        job: &Mutex<Job>,
        expected: (IndexJobState, Option<u64>),
    ) -> Result<(), Box<dyn Error>> {
        tokio::time::timeout(STEP_MAX, async {
            loop {
                let held = locked(job).clone();
                if (held.state, held.position) == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("the job never reached {expected:?}: {:?}", locked(job)))?;
        Ok(())
    }

    /// A job whose worktree's build waits for the collection lane is queued with its
    /// place, moves up as the builds before it take their turns, runs once its build holds
    /// a turn, and ends once its work ends. A waiting job also keeps its slot, so a second
    /// request meets it instead of starting another.
    #[tokio::test]
    async fn a_job_is_queued_with_its_place_then_runs_then_ends() -> TestResult {
        let gate = CollectionGate::new(None);
        let cancellation = CancellationToken::new();
        let busy = gate
            .turn(
                Path::new("/work/example-project"),
                CollectionPriority::Main,
                &cancellation,
            )
            .await
            .ok_or("an idle gate grants a turn")?;
        let root = Path::new("/work/codex-1");
        let own = gate.build(root, CollectionPriority::Asked);
        let own_turn = tokio::spawn(own.turn(&cancellation));
        let other = gate.build(Path::new("/work/agent-a"), CollectionPriority::Asked);
        let other_turn = tokio::spawn(other.turn(&cancellation));

        let slots = JobSlots::new();
        let status = slots
            .start(|id| Job {
                id,
                state: IndexJobState::Running,
                position: None,
            })
            .map_err(|running| format!("job {} still runs", running.id))?;
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let job = tokio::spawn({
            let status = Arc::clone(&status);
            async move {
                let _ = run_in_line(&status, || std::future::ready(own.place()), finished).await;
                locked(&status).state = IndexJobState::Succeeded;
            }
        });

        // The build of agent-a registered last, so it goes first after the busy one.
        reaches(&status, (IndexJobState::Queued, Some(2))).await?;
        assert!(
            slots
                .start(|id| Job {
                    id,
                    state: IndexJobState::Running,
                    position: None,
                })
                .is_err(),
            "a queued job keeps its slot"
        );
        drop(busy);
        let other_held = tokio::time::timeout(STEP_MAX, other_turn)
            .await??
            .ok_or("agent-a takes its turn")?;
        reaches(&status, (IndexJobState::Queued, Some(1))).await?;
        drop(other_held);
        drop(other);
        let own_held = tokio::time::timeout(STEP_MAX, own_turn)
            .await??
            .ok_or("codex-1 takes its turn")?;
        reaches(&status, (IndexJobState::Running, None)).await?;
        finish.send(()).map_err(|()| "the job still runs")?;
        tokio::time::timeout(STEP_MAX, job).await??;
        reaches(&status, (IndexJobState::Succeeded, None)).await?;
        drop(own_held);
        Ok(())
    }
}
