//! The number of checkouts of a repository, counted once for every connection and every
//! `subscriptions/listen` stream of this process, and the one watch of Git's control files.
//!
//! `tools/list` lists `context` as required while the repository has several checkouts, so
//! a client reads the tools again each time the count crosses between one and several.
//!
//! One task per repository looks at the count every [`LOOK_INTERVAL`], because a worktree
//! folder removed without Git changes no control file. In a process that asks for
//! [`CheckoutWatch::control_changes`], a change of a control file wakes the same task.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use notify::{RecursiveMode, Watcher as _};
use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_error::{RiftError, errors};
use rift_history::Repository;
use rmcp::ErrorData;
use rmcp::model::SubscriptionFilter;
use rmcp::service::SubscriptionContext;
use tokio::sync::{Notify, Semaphore, watch};

/// How often a watch counts the checkouts while something waits for a change.
const LOOK_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(2)
};

/// How long the task waits after the first event of a control file before it looks, so one
/// `git commit` or `git worktree add` is read once.
const SETTLE: Duration = Duration::from_millis(100);

/// Most `subscriptions/listen` streams open at once: on one stdio connection, or on one
/// worktree over HTTP, where a request has no session.
pub(crate) const LISTEN_STREAMS_MAX: usize = 32;

/// The checkout count of one repository. Every holder in this process shares one watch.
#[derive(Debug)]
pub(crate) struct CheckoutWatch {
    root: PathBuf,
    /// The folder every worktree of the repository shares, which outlives each linked
    /// worktree; `None` when `root` was outside Git.
    common_directory: Option<PathBuf>,
    /// The last good count.
    count: watch::Sender<usize>,
    /// Whether the last look failed, so one cause is logged once.
    failing: AtomicBool,
    /// Wakes the task on an event of a control file.
    wake: Arc<Notify>,
    /// Tells of settled changes of the control files.
    control_changed: watch::Sender<()>,
    /// The watch of the control files, once a holder asked for their changes.
    control_files: Mutex<Option<ControlFiles>>,
}

impl CheckoutWatch {
    /// The watch of the repository that holds `root`, after a look at its checkouts. The
    /// first holder starts its task, which ends when the last holder is gone.
    pub(crate) async fn of(root: &Path) -> Arc<Self> {
        let start = root.to_path_buf();
        let common_directory = tokio::task::spawn_blocking(move || {
            Repository::open(&start)
                .ok()
                .map(|repository| repository.common_directory().to_path_buf())
        })
        .await
        .ok()
        .flatten();
        let watch = Self::shared(root, common_directory);
        watch.look().await;
        watch
    }

    fn shared(root: &Path, common_directory: Option<PathBuf>) -> Arc<Self> {
        static WATCHES: LazyLock<Mutex<HashMap<PathBuf, Weak<CheckoutWatch>>>> =
            LazyLock::new(Mutex::default);
        let key = common_directory
            .clone()
            .unwrap_or_else(|| root.to_path_buf());
        let mut watches = WATCHES.lock().unwrap_or_else(PoisonError::into_inner);
        watches.retain(|_, watch| watch.strong_count() > 0);
        if let Some(watch) = watches.get(&key).and_then(Weak::upgrade) {
            return watch;
        }
        let watch = Arc::new(Self {
            root: root.to_path_buf(),
            common_directory,
            count: watch::Sender::new(1),
            failing: AtomicBool::new(false),
            wake: Arc::default(),
            control_changed: watch::Sender::new(()),
            control_files: Mutex::default(),
        });
        watches.insert(key, Arc::downgrade(&watch));
        // Detached: it holds the watch weakly and ends with the last holder.
        tokio::spawn(look_while_held(
            Arc::downgrade(&watch),
            Arc::clone(&watch.wake),
        ));
        watch
    }

    /// Counts the checkouts now, tells every receiver a count that changed, and answers it.
    /// A count that fails is logged, and the last good one stays.
    pub(crate) async fn look(&self) -> usize {
        let root = self.root.clone();
        let common_directory = self.common_directory.clone();
        let counted =
            tokio::task::spawn_blocking(move || checkout_count(&root, common_directory.as_deref()))
                .await;
        match counted {
            Ok(Ok(count)) => {
                self.failing.store(false, Ordering::Relaxed);
                self.count.send_if_modified(|last| {
                    let changed = *last != count;
                    *last = count;
                    changed
                });
            }
            Ok(Err(error)) => self.warn_failed(&error),
            Err(error) => self.warn_failed(&error),
        }
        self.last_count()
    }

    /// The count of the last look that did not fail.
    fn last_count(&self) -> usize {
        *self.count.borrow()
    }

    /// Whether the last good count was several checkouts.
    pub(crate) fn several(&self) -> bool {
        self.last_count() > 1
    }

    /// The connections and streams that wait for a change.
    pub(crate) fn waiting(&self) -> usize {
        self.count.receiver_count()
    }

    /// Calls `changed` each time the repository crosses between one checkout and several,
    /// starting from `several`, what the caller's client was told: a crossing since then is
    /// reported at once. Ends when `changed` answers `false`, the client being gone.
    pub(crate) async fn report<Changed, Sent>(&self, mut several: bool, mut changed: Changed)
    where
        Changed: FnMut() -> Sent,
        Sent: Future<Output = bool>,
    {
        let mut counts = self.count.subscribe();
        loop {
            let now = *counts.borrow_and_update() > 1;
            if now != several {
                several = now;
                if !changed().await {
                    return;
                }
            }
            if counts.changed().await.is_err() {
                return;
            }
        }
    }

    /// Changes of Git's control files from now on: the worktree list, the references and the
    /// main `HEAD`. The first call starts the one watch of the files, which every later call
    /// shares and which ends with the last holder. A receiver is told whether or not a
    /// connection waits for the count.
    ///
    /// # Errors
    /// Reports a folder outside Git, a platform that refuses a watcher, or a common directory
    /// that cannot be watched.
    pub(crate) fn control_changes(&self) -> Result<watch::Receiver<()>, RiftError> {
        let refused = |detail: String| {
            errors::server::read_unavailable()
                .operation("watch Git's control files")
                .detail(detail)
                .error()
        };
        let Some(common_directory) = &self.common_directory else {
            return Err(refused(format!("{} is outside Git", self.root.display())));
        };
        let changes = self.control_changed.subscribe();
        let mut control_files = self
            .control_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if control_files.is_none() {
            let started = ControlFiles::watch(common_directory, Arc::clone(&self.wake))
                .map_err(|error| refused(error.to_string()))?;
            *control_files = Some(started);
        }
        drop(control_files);
        Ok(changes)
    }

    /// Watches the control folders made since the last change, then tells the receivers.
    fn control_files_changed(&self) {
        let watched = self
            .control_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .map_or(Ok(()), ControlFiles::watch_present);
        if let Err(error) = watched {
            rift_tracing::warn!(
                component = "mcp",
                operation = "checkout.control_files",
                root = %self.root.display(),
                error = %error,
                "a control folder of Git could not be watched"
            );
        }
        self.control_changed.send_replace(());
    }

    fn warn_failed(&self, error: &dyn std::fmt::Display) {
        if self.failing.swap(true, Ordering::Relaxed) {
            return;
        }
        rift_tracing::warn!(
            component = "mcp",
            operation = "checkout.count",
            root = %self.root.display(),
            error = %error,
            "the checkouts could not be counted"
        );
    }
}

/// Git's control folders of one repository, watched where they exist.
#[derive(Debug)]
struct ControlFiles {
    common_directory: PathBuf,
    watcher: notify::RecommendedWatcher,
    /// Which of [`control_folders`] are watched.
    armed: [bool; 3],
    /// Which of them were reported removed.
    lost: Arc<[AtomicBool; 3]>,
}

impl ControlFiles {
    /// Watches the control folders below `common_directory` and notifies `wake` of each
    /// event but a read and a change of Rift's own folder there.
    fn watch(common_directory: &Path, wake: Arc<Notify>) -> notify::Result<Self> {
        let lost: Arc<[AtomicBool; 3]> = Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));
        let folders = control_folders(common_directory);
        let removed = Arc::clone(&lost);
        let state_directory = common_directory.join(RIFT_STATE_DIRECTORY);
        let watcher =
            notify::recommended_watcher(move |outcome: notify::Result<notify::Event>| {
                if let Ok(event) = &outcome {
                    // Reading a control file reports an access; it never wakes a look, and
                    // neither does Rift's own folder, whose times a capture can set.
                    if matches!(event.kind, notify::EventKind::Access(_))
                        || only_below(event, &state_directory)
                    {
                        return;
                    }
                    if matches!(event.kind, notify::EventKind::Remove(_)) {
                        for ((folder, _), gone) in folders.iter().zip(removed.iter()) {
                            if event.paths.iter().any(|path| path == folder) {
                                gone.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
                wake.notify_one();
            })?;
        let mut files = Self {
            common_directory: common_directory.to_path_buf(),
            watcher,
            armed: [false; 3],
            lost,
        };
        files.watch_present()?;
        Ok(files)
    }

    /// Watches each control folder that exists and is not watched yet; the `worktrees`
    /// folder appears with the first linked worktree and goes with the last one. A folder
    /// reported removed drops its registration, so a folder made again is watched again.
    fn watch_present(&mut self) -> notify::Result<()> {
        for ((slot, gone), (folder, mode)) in self
            .armed
            .iter_mut()
            .zip(self.lost.iter())
            .zip(control_folders(&self.common_directory))
        {
            if gone.swap(false, Ordering::SeqCst) && *slot {
                // The watch may already be gone with the folder.
                let _ = self.watcher.unwatch(&folder);
                *slot = false;
            }
            if !*slot && folder.is_dir() {
                self.watcher.watch(&folder, mode)?;
                *slot = true;
            }
        }
        Ok(())
    }
}

/// Whether `event` names paths, each of them `folder` or below it.
fn only_below(event: &notify::Event, folder: &Path) -> bool {
    !event.paths.is_empty() && event.paths.iter().all(|path| path.starts_with(folder))
}

/// The folders of Git's control files: the main `HEAD`, the worktree list and the references.
fn control_folders(common_directory: &Path) -> [(PathBuf, RecursiveMode); 3] {
    [
        (common_directory.to_path_buf(), RecursiveMode::NonRecursive),
        (common_directory.join("worktrees"), RecursiveMode::Recursive),
        (common_directory.join("refs"), RecursiveMode::Recursive),
    ]
}

/// Looks at the checkouts every [`LOOK_INTERVAL`] and after each change of a control file,
/// while something waits for the count, until the last holder of the watch is gone. A change
/// of a control file is told to its receivers in any case.
async fn look_while_held(watch: Weak<CheckoutWatch>, wake: Arc<Notify>) {
    let mut ticks = tokio::time::interval(LOOK_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        let woken = tokio::select! {
            _ = ticks.tick() => false,
            () = wake.notified() => true,
        };
        if woken {
            tokio::time::sleep(SETTLE).await;
        }
        let Some(watch) = watch.upgrade() else {
            return;
        };
        if woken {
            watch.control_files_changed();
        }
        if watch.waiting() > 0 {
            watch.look().await;
        }
    }
}

/// The checkouts of the repository at `common_directory`, or of the one made at `root`
/// since; a folder outside Git is one checkout.
fn checkout_count(root: &Path, common_directory: Option<&Path>) -> Result<usize, RiftError> {
    if let Some(common_directory) = common_directory {
        return Repository::checkout_count(common_directory);
    }
    match Repository::open(root) {
        Ok(repository) => Repository::checkout_count(repository.common_directory()),
        Err(error) if error.slug() == errors::history::unversioned::SLUG => Ok(1),
        Err(error) => Err(error),
    }
}

/// What a `subscriptions/listen` request gets of what it asks for: changes of the tool
/// list, the one list that changes while a server runs.
pub(crate) fn served_subscription() -> SubscriptionFilter {
    SubscriptionFilter::builder().tools_list_changed().build()
}

/// The `subscriptions/listen` streams of one session, with what a stream opened now starts
/// from.
///
/// rmcp acknowledges a request before it calls `listen`, so the start is taken when the
/// request arrives: a checkout added between the two is still reported.
#[derive(Clone, Debug)]
pub(crate) struct ListenStreams {
    checkouts: Arc<CheckoutWatch>,
    open: Arc<Semaphore>,
    several: bool,
}

impl ListenStreams {
    pub(crate) fn new(checkouts: Arc<CheckoutWatch>) -> Self {
        let several = checkouts.several();
        Self {
            checkouts,
            open: Arc::new(Semaphore::new(LISTEN_STREAMS_MAX)),
            several,
        }
    }

    /// The same streams for a request that arrives now.
    pub(crate) fn for_request(&self) -> Self {
        Self {
            several: self.checkouts.several(),
            ..self.clone()
        }
    }

    pub(crate) fn checkouts(&self) -> &CheckoutWatch {
        &self.checkouts
    }

    /// Serves one acknowledged stream: it carries `notifications/tools/list_changed` for
    /// each crossing [`CheckoutWatch::report`] reports, when the client asked for it. Ends
    /// when the client leaves the stream or the server stops.
    ///
    /// # Errors
    /// Refuses a stream past [`LISTEN_STREAMS_MAX`], which ends it.
    pub(crate) async fn serve(&self, subscription: SubscriptionContext) -> Result<(), ErrorData> {
        let Ok(_open) = self.open.try_acquire() else {
            return Err(ErrorData::invalid_request(
                format!("at most {LISTEN_STREAMS_MAX} `subscriptions/listen` streams can be open"),
                None,
            ));
        };
        if subscription.accepted().tools_list_changed != Some(true) {
            subscription.cancelled().await;
            return Ok(());
        }
        let sink = subscription.sink().clone();
        let reported = self.checkouts.report(self.several, move || {
            let sink = sink.clone();
            async move { sink.notify_tool_list_changed().await.is_ok() }
        });
        tokio::select! {
            () = subscription.cancelled() => {}
            () = reported => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn repository() -> Result<(tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        Ok((directory, main))
    }

    fn add_worktree(main: &Path, agent: &Path) -> TestResult {
        let agent = agent.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(main, &["worktree", "add", "-q", "--detach", agent]);
        Ok(())
    }

    /// Reports the crossings of `watch` from `several` on the returned channel.
    fn reported(
        watch: &Arc<CheckoutWatch>,
        several: bool,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        let (sent, received) = tokio::sync::mpsc::unbounded_channel();
        let watch = Arc::clone(watch);
        let task = tokio::spawn(async move {
            watch
                .report(several, move || {
                    let sent = sent.clone();
                    async move { sent.send(()).is_ok() }
                })
                .await;
        });
        (task, received)
    }

    /// A worktree added is one change and a worktree removed is one more; looks that find
    /// no change send nothing.
    #[tokio::test]
    async fn a_worktree_added_and_removed_are_reported_once_each() -> TestResult {
        let (_directory, main) = repository()?;
        let watch = CheckoutWatch::of(&main).await;
        let (task, mut received) = reported(&watch, watch.several());
        let quiet = tokio::time::timeout(Duration::from_millis(300), received.recv()).await;
        assert!(quiet.is_err(), "one checkout and no change send nothing");

        let linked_parent = tempfile::tempdir()?;
        let agent = linked_parent.path().join("agent-a");
        add_worktree(&main, &agent)?;
        tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await?
            .ok_or("a change after the worktree was added")?;

        // The folder goes without Git being told, as `rm -rf` does it.
        std::fs::remove_dir_all(&agent)?;
        tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await?
            .ok_or("a change after the worktree was removed")?;
        let quiet = tokio::time::timeout(Duration::from_millis(300), received.recv()).await;
        assert!(quiet.is_err(), "one crossing is one change");
        task.abort();
        Ok(())
    }

    /// The order a stream can meet: its request arrives, the worktree is added and counted,
    /// and only then does the stream wait for the first time.
    #[tokio::test]
    async fn a_worktree_added_before_the_first_wait_is_reported() -> TestResult {
        let (_directory, main) = repository()?;
        let streams = ListenStreams::new(CheckoutWatch::of(&main).await);
        let request = streams.for_request();
        let linked_parent = tempfile::tempdir()?;
        add_worktree(&main, &linked_parent.path().join("agent-a"))?;
        assert_eq!(request.checkouts.look().await, 2);

        let (task, mut received) = reported(&request.checkouts, request.several);
        tokio::time::timeout(Duration::from_secs(10), received.recv())
            .await?
            .ok_or("the change before the first wait")?;
        assert!(
            streams.for_request().several,
            "a later request starts there"
        );
        task.abort();
        Ok(())
    }

    /// Connections in the main worktree, in a folder below it and in a linked worktree
    /// share one watch, which goes with the last of them and outlives the worktree it was
    /// opened from.
    #[tokio::test]
    async fn ten_connections_to_one_repository_share_one_watch() -> TestResult {
        let (_directory, main) = repository()?;
        let linked_parent = tempfile::tempdir()?;
        let agent = linked_parent.path().join("agent-a");
        add_worktree(&main, &agent)?;
        let folder = main.join("src");
        std::fs::create_dir(&folder)?;
        let roots = [&agent, &main, &folder];
        let mut opening = tokio::task::JoinSet::new();
        let first = CheckoutWatch::of(&agent).await;
        for root in roots.into_iter().cycle().take(10) {
            let root = root.clone();
            opening.spawn(async move { CheckoutWatch::of(&root).await });
        }
        let watches = opening.join_all().await;
        assert_eq!(watches.len(), 10);
        assert!(watches.iter().all(|watch| Arc::ptr_eq(watch, &first)));

        std::fs::remove_dir_all(&agent)?;
        assert_eq!(first.look().await, 1);
        let held = Arc::downgrade(&first);
        drop((first, watches));
        // A look of the task may hold the watch for its duration.
        tokio::time::timeout(Duration::from_secs(10), async {
            while held.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// A worktree list that cannot be read leaves the last good count.
    #[tokio::test]
    async fn a_count_that_fails_keeps_the_last_good_one() -> TestResult {
        let (_directory, main) = repository()?;
        let linked_parent = tempfile::tempdir()?;
        add_worktree(&main, &linked_parent.path().join("agent-a"))?;
        let watch = CheckoutWatch::of(&main).await;
        assert!(watch.several());

        let listed = main.join(".git/worktrees");
        let aside = main.join(".git/worktrees-aside");
        std::fs::rename(&listed, &aside)?;
        std::fs::write(&listed, "not a folder")?;
        assert_eq!(watch.look().await, 2);
        std::fs::remove_file(&listed)?;
        assert_eq!(watch.look().await, 1);
        std::fs::rename(&aside, &listed)?;
        assert_eq!(watch.look().await, 2);
        Ok(())
    }

    /// Every receiver hears of a worktree added while no connection waits for the count, from
    /// the one watch the first of them started.
    #[tokio::test]
    async fn control_changes_reach_every_receiver_with_no_connection() -> TestResult {
        let (_directory, main) = repository()?;
        let watch = CheckoutWatch::of(&main).await;
        let mut first = watch.control_changes()?;
        let mut second = CheckoutWatch::of(&main).await.control_changes()?;
        assert_eq!(watch.waiting(), 0);

        let linked_parent = tempfile::tempdir()?;
        add_worktree(&main, &linked_parent.path().join("agent-a"))?;
        for changes in [&mut first, &mut second] {
            tokio::time::timeout(Duration::from_secs(10), changes.changed()).await??;
        }
        Ok(())
    }

    /// An event of Rift's own folder tells nothing about Git's control files. One that also
    /// names a control file does, and so does one without a path, as after lost events.
    #[test]
    fn only_events_of_the_state_folder_alone_are_left_out() {
        let common = Path::new("repository/.git");
        let state = common.join(RIFT_STATE_DIRECTORY);
        let event = |paths: &[PathBuf]| {
            paths
                .iter()
                .cloned()
                .fold(notify::Event::default(), notify::Event::add_path)
        };
        let (head, document) = (common.join("HEAD"), state.join("server.json"));
        assert!(only_below(&event(std::slice::from_ref(&state)), &state));
        assert!(only_below(&event(&[state.clone(), document]), &state));
        assert!(!only_below(&event(std::slice::from_ref(&head)), &state));
        assert!(!only_below(&event(&[state.clone(), head]), &state));
        assert!(!only_below(&event(&[]), &state));
    }

    #[tokio::test]
    async fn a_folder_outside_git_is_one_checkout() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let watch = CheckoutWatch::of(&root).await;
        assert_eq!(watch.look().await, 1);
        assert!(watch.control_changes().is_err(), "it has no control files");
        Ok(())
    }
}
