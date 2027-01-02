//! Two comparisons may continue past their replies. Other callers wait
//! inside the request, joining a running comparison when the key matches.

use super::RiftMcp;
use crate::stored_answers::{Comparison, Store};
use notify::Watcher as _;
use rift_error::{RiftError, errors};
use rift_protocol::change::{ChangeResult, ChangeSelection};
use rift_server::{CommitPage, CommitPair, ComparedCheckout};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const IDLE: Duration = Duration::from_secs(300);
type Answer = Result<Arc<(Comparison, crate::memory::Reservation)>, RiftError>;
type Key = Arc<[u8]>;

tokio::task_local! {
    pub(super) static CLIENT: Client;
}

#[derive(Clone)]
pub(super) enum Client {
    Direct(rmcp::service::Peer<rmcp::RoleServer>),
    Proxy(std::path::PathBuf, String),
}

impl Client {
    pub(super) fn of(
        server: &RiftMcp,
        context: &rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Self {
        match context
            .meta
            .get(crate::proxy::COMPARISON_CLIENT)
            .and_then(serde_json::Value::as_str)
        {
            Some(name) => {
                let root = server
                    .validation
                    .workspace
                    .get()
                    .and_then(|workspace| workspace.repository.as_ref())
                    .map_or(server.root.as_path(), |repo| repo.common_directory());
                Self::Proxy(
                    root.join(rift_core::constants::RIFT_STATE_DIRECTORY),
                    name.to_owned(),
                )
            }
            None => Self::Direct(context.peer.clone()),
        }
    }

    async fn disconnected(&self) {
        while match self {
            Self::Direct(peer) => !peer.is_transport_closed(),
            Self::Proxy(directory, name) => crate::proxy::client_connected(directory, name),
        } {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

struct Job {
    key: Key,
    last: watch::Sender<Instant>,
    answer: watch::Sender<Option<Answer>>,
    stop: CancellationToken,
}

#[derive(Default)]
pub(crate) struct Comparisons {
    // A cancelled job keeps its place until its worker exits. A retry of
    // the same pair can take the other place.
    jobs: Mutex<Vec<Job>>,
    available: Notify,
}

impl Comparisons {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Job>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn watch_other_settings(
    pair: &Arc<CommitPair>,
    root: &std::path::Path,
    stop: &CancellationToken,
) -> Option<notify::RecommendedWatcher> {
    let mut folders = pair
        .configurations
        .iter()
        .filter_map(|(file, _)| file.parent())
        .filter(|folder| *folder != root)
        .peekable();
    folders.peek()?;
    let selected = Arc::clone(pair);
    let cancel = stop.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.as_ref().ok().is_none_or(|event| {
            selected
                .configurations
                .iter()
                .any(|(path, _)| event.paths.contains(path))
        }) && !selected.current()
        {
            cancel.cancel();
        }
    })
    .ok()?;
    for folder in folders {
        watcher
            .watch(folder, notify::RecursiveMode::NonRecursive)
            .ok()?;
    }
    Some(watcher)
}

impl RiftMcp {
    pub(super) async fn commit_answer(
        &self,
        root: std::path::PathBuf,
        selection: ChangeSelection,
        current: ComparedCheckout,
        awaited: &mut Option<rift_server::AwaitedCommit>,
        asked: SystemTime,
    ) -> Result<Option<ChangeResult>, RiftError> {
        let page = CommitPage::change(&selection)?;
        let Some((pair, mut page)) = self
            .commit_page((root, asked), selection, current, awaited, page)
            .await?
        else {
            return Ok(None);
        };
        let children = if page.submodules.iter().any(|links| !links.is_empty()) {
            let recorded = std::mem::take(&mut page.submodules);
            let check = self.workspace_check();
            let selected = Arc::clone(&pair);
            self.lanes
                .read
                .run_while_awaited("comparison submodules", move |token| {
                    check()?;
                    let children = selected.submodules(recorded, &|| token.is_cancelled())?;
                    check()?;
                    Ok(children)
                })
                .await?
        } else {
            Vec::new()
        };
        if !pair.current() || crate::blocking::request_cancelled() {
            return errors::server::read_cancelled().fail();
        }
        Ok(Some(page.finish(children)))
    }

    pub(super) async fn commit_page<P: crate::stored_answers::Page>(
        &self,
        (root, asked): (std::path::PathBuf, SystemTime),
        selection: ChangeSelection,
        current: ComparedCheckout,
        awaited: &mut Option<rift_server::AwaitedCommit>,
        mut page: P,
    ) -> Result<Option<(Arc<CommitPair>, P)>, RiftError> {
        let check = self.workspace_check();
        let settings = self
            .validation
            .server_settings()
            .map_or(current.configuration.server.stored_answers, |server| {
                server.current().stored_answers
            });
        if !settings.enabled {
            return Ok(None);
        }
        let reads = Arc::clone(&current.reads);
        let store_root = self.root.clone();
        let Some((pair, mut page, hit, ticket)) = self
            .lanes
            .read
            .run_while_awaited("comparison lookup", move |token| {
                check()?;
                rift_server::comparison_settings(&root, &selection)?;
                let pair = Arc::new(CommitPair::capture(&root, selection, current, asked)?);
                if !pair.reusable {
                    return Ok(None);
                }
                let ended = || token.is_cancelled();
                let store = Store::open(&store_root, settings);
                let hit = store
                    .as_ref()
                    .is_some_and(|store| store.read(&pair.key, &mut page, &ended));
                check()?;
                if ended() || !pair.current() {
                    return errors::server::read_cancelled().fail();
                }
                Ok(Some((pair, page, hit, store.map(|store| store.generation))))
            })
            .await?
        else {
            return Ok(None);
        };
        if !hit {
            let answer = Box::pin(self.build_comparison(
                Arc::clone(&pair),
                reads,
                awaited.take(),
                settings,
                ticket,
            ))
            .await?;
            let token = crate::blocking::flow_token();
            let _cancel = token.clone().drop_guard();
            page = self
                .lanes
                .comparison_step(token, move |token| {
                    page.select(&answer.0, &|| token.is_cancelled());
                    Ok(page)
                })
                .await?;
        }
        if !pair.current() || crate::blocking::request_cancelled() {
            return errors::server::read_cancelled().fail();
        }
        Ok(Some((pair, page)))
    }

    async fn build_comparison(
        &self,
        selected: Arc<CommitPair>,
        reads: Arc<rift_server::ReadService>,
        awaited: Option<rift_server::AwaitedCommit>,
        settings: rift_protocol::configuration::StoredAnswers,
        ticket: Option<u64>,
    ) -> Answer {
        let lanes = self.lanes.clone();
        let store_root = self.root.clone();
        let changed = Arc::clone(&self.validation.changed);
        let check = self.workspace_check();
        self.comparison(Arc::clone(&selected.key), move |token| async move {
            // The server already watches its own checkout. Other selected
            // worktrees may have no server, so listen at their roots only.
            let _watch = watch_other_settings(&selected, &store_root, &token);
            let work = async {
                let guard = if awaited.is_some() {
                    tokio::select! {
                        () = token.cancelled() => return errors::server::read_cancelled().fail(),
                        guard = reads.comparing() => Some(guard),
                    }
                } else {
                    None
                };
                let inputs = Arc::clone(&selected);
                let reserve = lanes.memory.listing();
                lanes
                    .comparison_step(token.clone(), move |stop| {
                        let _held = (guard, awaited);
                        let ended = || stop.is_cancelled();
                        check()?;
                        let (change, hits) = inputs.build_with_hits(&reserve, &ended)?;
                        let answer = Comparison { change, hits };
                        check()?;
                        if ended() || !inputs.current() {
                            return errors::server::read_cancelled().fail();
                        }
                        if let Some(ticket) = ticket
                            && answer.change.complete
                            && let Some(store) = Store::open(&store_root, settings)
                            && !ended()
                        {
                            store.write(ticket, &inputs.key, &answer, &ended);
                        }
                        Ok(answer)
                    })
                    .await
            };
            tokio::pin!(work);
            loop {
                let notified = changed.notified();
                if !selected.current() {
                    token.cancel();
                }
                tokio::select! {
                    result = &mut work => return result,
                    () = notified => {}
                }
            }
        })
        .await
    }

    pub(super) async fn comparison<F>(
        &self,
        key: Key,
        start: impl FnOnce(CancellationToken) -> F + Send + 'static,
    ) -> Answer
    where
        F: Future<Output = Result<Comparison, RiftError>> + Send + 'static,
    {
        let registry = &self.lanes.comparisons;
        let answer = loop {
            let available = registry.available.notified();
            {
                let mut jobs = registry.lock();
                if self.validation.cancellation.is_cancelled()
                    || crate::blocking::request_cancelled()
                {
                    return errors::server::read_cancelled().fail();
                }
                if let Some(job) = jobs
                    .iter()
                    .find(|job| job.key == key && !job.stop.is_cancelled())
                {
                    job.last.send_replace(Instant::now());
                    break job.answer.subscribe();
                }
                if jobs.len() < 2 {
                    let (send, answer) = watch::channel(None);
                    let (last, mut asked) = watch::channel(Instant::now());
                    let token = self.validation.cancellation.child_token();
                    let registry = Arc::clone(registry);
                    let lanes = self.lanes.clone();
                    let mut settings = self
                        .validation
                        .server_settings()
                        .map(crate::server_settings::ServerSettings::subscribe);
                    let tracked = self.validation.comparisons.token();
                    if token.is_cancelled() {
                        return errors::server::read_cancelled().fail();
                    }
                    jobs.push(Job {
                        key: Arc::clone(&key),
                        last,
                        answer: send.clone(),
                        stop: token.clone(),
                    });
                    tokio::spawn(async move {
                        let _tracked = tracked;
                        let work = async {
                            let memory = lanes.comparison_memory(&token).await?;
                            let answer = start(token.clone()).await?;
                            Ok((answer, memory))
                        };
                        tokio::pin!(work);
                        let result = loop {
                            let deadline = *asked.borrow_and_update() + IDLE;
                            tokio::select! {
                                biased;
                                () = token.cancelled() => {},
                                _ = asked.changed() => continue,
                                () = tokio::time::sleep_until(deadline) => {},
                                () = async {
                                    if let Some(settings) = &mut settings {
                                        let _ = settings.changed().await;
                                    } else {
                                        std::future::pending::<()>().await;
                                    }
                                } => {},
                                result = &mut work => break result.map(Arc::new),
                            }
                            token.cancel();
                            // A dispatched blocking step holds its permit until it exits.
                            let _ = work.await;
                            break errors::server::read_cancelled().fail();
                        };
                        let mut jobs = registry.lock();
                        jobs.retain(|job| !job.answer.same_channel(&send));
                        let _ = send.send(Some(result));
                        registry.available.notify_waiters();
                    });
                    break answer;
                }
            }
            tokio::select! {
                () = available => {},
                () = self.validation.cancellation.cancelled() => return errors::server::read_cancelled().fail(),
                () = crate::blocking::request_ended() => return errors::server::read_cancelled().fail(),
            }
        };
        Self::wait_for_comparison(Arc::clone(registry), answer).await
    }

    async fn wait_for_comparison(
        registry: Arc<Comparisons>,
        mut answer: watch::Receiver<Option<Answer>>,
    ) -> Answer {
        let client = CLIENT.try_with(Clone::clone).ok();
        let ended = crate::blocking::flow_token();
        let (send, receive) = tokio::sync::oneshot::channel();
        // rmcp cancels the request token on sending any reply. Once the
        // reply deadline drops the receiver, only the connection owns this wait.
        tokio::spawn(async move {
            let finished = tokio::select! {
                biased;
                () = async {
                    ended.cancelled().await;
                    if send.is_closed() && let Some(client) = client {
                        client.disconnected().await;
                    }
                } => None,
                result = answer.wait_for(Option::is_some) => result.ok().and_then(|value| value.clone()),
            };
            if finished.is_none() {
                let jobs = registry.lock();
                if let Some(job) = jobs.iter().find(|job| {
                    job.answer.receiver_count() == 1 && answer.same_channel(&job.answer.subscribe())
                }) {
                    job.stop.cancel();
                }
                drop(answer);
            }
            let _ = send.send(finished);
        });
        receive
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| errors::server::read_cancelled().fail())
    }
}
