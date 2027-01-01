//! `rift server list`: running rift servers registered in `~/.rift/servers/`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rift_mcp::{
    ElectionRecord, RegisteredServer, SERVER_ELECTION_FILE_NAME, ServerPresence,
    probe_registered_server, read_server_registration,
};
use rift_protocol::lock::{
    SERVER_LOCK_FILE_NAME, SERVER_REGISTRY_DIRECTORY, ServerLock, ServerRegistration, ServerTasks,
};

use crate::style::{Glyph, OutputStyle, Report, Role, StatusLine, Table, table_size};

/// Most entries one disk walk of a server's state folders reads.
const DISK_WALK_ENTRIES_MAX: usize = 1_000_000;

/// Bound on one listing: every server's probe, status request, and disk walk.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// Room for a registration and staged document per port, plus old entries.
const REGISTRY_ENTRIES_MAX: usize = 4 * u16::MAX as usize;
/// Most servers queried together, each with at most one filesystem worker.
const CONCURRENT_QUERIES_MAX: usize = 16;

/// The folder below `.rift` holding the worktrees Rift checks out.
const WORKTREES_FOLDER: &str = "worktrees";

/// The folder holding the registrations, below `home`.
pub(super) fn registry_directory(home: &Path) -> PathBuf {
    home.join(rift_core::constants::RIFT_STATE_DIRECTORY)
        .join(SERVER_REGISTRY_DIRECTORY)
}

/// A serving server's registration, removed when dropped.
#[derive(Debug)]
pub(super) struct Registered {
    path: PathBuf,
}

impl Drop for Registered {
    fn drop(&mut self) {
        // A registration already gone leaves nothing to remove.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Registers the server that published the lock document at `lock` and serves `root`, in
/// the home folder's registry. A machine with no home folder registers nothing, and a
/// registration that cannot be written leaves the server unlisted, never stopped.
pub(super) fn register(root: &Path, lock: &Path, repository: bool) -> Option<Registered> {
    let home = std::env::home_dir().filter(|home| !home.as_os_str().is_empty())?;
    let lock = lock.canonicalize().ok()?;
    let ServerPresence::Serving(document) = rift_mcp::probe_state_directory(lock.parent()?) else {
        return None;
    };
    let root = root.canonicalize().ok()?;
    let registration = ServerRegistration {
        pid: document.pid,
        port: document.port,
        identity: document.identity,
        root: root.clone(),
        repository,
        state_paths: state_paths(&root, &lock),
        lock,
    };
    let directory = registry_directory(&home);
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!("{}.json", registration.pid));
    let mut staged = tempfile::NamedTempFile::new_in(&directory).ok()?;
    serde_json::to_writer(&mut staged, &registration).ok()?;
    staged.persist(&path).ok()?;
    Some(Registered { path })
}

/// The folders holding a server's state: the folder of its lock document, and the
/// repository store under the Git common directory when the root sits in a repository.
fn state_paths(root: &Path, lock: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = lock.parent().map(Path::to_path_buf).into_iter().collect();
    let workspace = root.join(rift_core::constants::RIFT_STATE_DIRECTORY);
    if workspace.is_dir() && !paths.contains(&workspace) {
        paths.push(workspace);
    }
    if let Some(common) = rift_mcp::repository::discover_common_directory(root) {
        let shared = common.join(rift_core::constants::RIFT_STATE_DIRECTORY);
        if shared.is_dir() && !paths.iter().any(|path| path.starts_with(&shared)) {
            paths.push(shared);
        }
    }
    paths
}

/// One listed server.
#[derive(Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ListedServer {
    /// The root the server serves, absolute.
    path: PathBuf,
    /// Whether one process serves the repository's workspaces.
    repository: bool,
    pid: u32,
    port: u16,
    version: String,
    /// The server's work; absent when its status request went unanswered.
    tasks: Option<ServerTasks>,
    /// The server's resident set; absent when unanswered or unreported.
    memory_bytes: Option<u64>,
    /// The summed size of `state_paths`; absent when the walk did not end in time.
    disk_bytes: Option<u64>,
    state_paths: Vec<PathBuf>,
}

/// What `rift server list` found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    /// The servers the registry names that still serve, by path.
    Servers(Vec<ListedServer>),
    /// No home folder holds a registry.
    NoHomeFolder,
}

/// Lists the servers the registry below `home` names that still serve. The scan and
/// queries share [`LIST_TIMEOUT`]. A registration is removed if its process is gone or its
/// lock names another server. An unanswered probe leaves it in place.
pub(super) async fn list(home: Option<&Path>) -> Listing {
    let Some(home) = home.filter(|home| !home.as_os_str().is_empty()) else {
        return Listing::NoHomeFolder;
    };
    let directory = registry_directory(home);
    let deadline = Instant::now() + LIST_TIMEOUT;
    let scan = directory.clone();
    let mut pids = read_before(deadline, move || registration_pids(&scan, deadline))
        .await
        .unwrap_or_default()
        .into_iter();
    let mut queries = tokio::task::JoinSet::new();
    let query = |pid| listed(directory.join(format!("{pid}.json")), pid, deadline);
    for pid in pids.by_ref().take(CONCURRENT_QUERIES_MAX) {
        queries.spawn(query(pid));
    }
    let mut servers = Vec::new();
    while let Some(joined) = queries.join_next().await {
        if let Ok(Some(server)) = joined {
            servers.push(server);
        }
        if Instant::now() < deadline
            && let Some(pid) = pids.next()
        {
            queries.spawn(query(pid));
        }
    }
    servers.sort_by(|left, right| left.path.cmp(&right.path));
    Listing::Servers(servers)
}

/// The server below `home` that registered last for the lock document in `state_directory`,
/// with the time it registered. Its process may have ended.
///
/// A folder deleted and made again at the same path has a new election file, which nothing
/// writes after a claim made it. A registration older than that file names a server of the
/// earlier folder, never the holder here.
pub(super) fn registered_last(home: &Path, state_directory: &Path) -> Option<ElectionRecord> {
    let state_directory = state_directory.canonicalize().ok()?;
    let lock = state_directory.join(SERVER_LOCK_FILE_NAME);
    let claimed = std::fs::metadata(state_directory.join(SERVER_ELECTION_FILE_NAME))
        .ok()?
        .modified()
        .ok()?;
    let directory = registry_directory(home);
    registration_pids(&directory, Instant::now() + LIST_TIMEOUT)
        .into_iter()
        .filter_map(|pid| {
            let path = directory.join(format!("{pid}.json"));
            let registration = read_server_registration(&path)?;
            if registration.pid != pid || registration.lock != lock {
                return None;
            }
            let written = std::fs::metadata(&path).ok()?.modified().ok()?;
            (written >= claimed).then_some(ElectionRecord { pid, written })
        })
        .max_by_key(|registered| registered.written)
}

/// Reads at most [`REGISTRY_ENTRIES_MAX`] directory entries to find candidate registrations.
fn registration_pids(directory: &Path, deadline: Instant) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.take(REGISTRY_ENTRIES_MAX) {
        if Instant::now() >= deadline {
            break;
        }
        if let Ok(entry) = entry
            && let Some(pid) = registration_pid(Path::new(&entry.file_name()))
        {
            pids.push(pid);
        }
    }
    pids
}

/// The pid a registration's file name `<pid>.json` records; `None` for any other file,
/// a staged `.<pid>.json` included.
fn registration_pid(path: &Path) -> Option<u32> {
    if path.extension()? != "json" {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let pid: u32 = stem.parse().ok()?;
    (pid > 0 && stem == pid.to_string()).then_some(pid)
}

/// Runs a filesystem read outside the async runtime. A timed-out read can still be in the
/// OS, so the CLI must be able to leave without joining its thread. The scan uses one
/// worker and the queries use at most [`CONCURRENT_QUERIES_MAX`] at a time.
async fn read_before<T: Send + 'static>(
    deadline: Instant,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = send.send(read());
        })
        .ok()?;
    tokio::time::timeout_at(deadline.into(), receive)
        .await
        .ok()?
        .ok()
}

/// The server the registration at `path` names, while it serves, with its status and disk
/// size as far as they arrive before `deadline`.
async fn listed(path: PathBuf, pid: u32, deadline: Instant) -> Option<ListedServer> {
    let (registration, lock) =
        read_before(deadline, move || current_registration(&path, pid, deadline)).await??;
    let state_paths = registration.state_paths.clone();
    let disk = read_before(deadline, move || {
        state_paths.iter().try_fold(0_u64, |bytes, path| {
            bytes.checked_add(folder_bytes(path, deadline)?)
        })
    });
    let (status, disk) = tokio::join!(
        tokio::time::timeout_at(
            deadline.into(),
            rift_mcp::request_status(&lock, &registration.root)
        ),
        disk,
    );
    let status = status.ok().flatten();
    Some(ListedServer {
        path: registration.root,
        repository: registration.repository,
        pid: registration.pid,
        port: registration.port,
        version: registration.identity.version,
        tasks: status.map(|status| status.tasks),
        memory_bytes: status.and_then(|status| status.memory_bytes),
        disk_bytes: disk.flatten(),
        state_paths: registration.state_paths,
    })
}

/// Reads the registration and its lock, removing the entry when its server is gone.
fn current_registration(
    path: &Path,
    pid: u32,
    deadline: Instant,
) -> Option<(ServerRegistration, Box<ServerLock>)> {
    let registration = read_server_registration(path);
    let presence = registration
        .as_ref()
        .filter(|registration| registration.pid == pid)
        .map_or(RegisteredServer::Unconfirmed, probe_registered_server);
    let stale = match presence {
        RegisteredServer::Serving(lock) => return Some((registration?, lock)),
        RegisteredServer::Changed => true,
        RegisteredServer::Unconfirmed => super::process_gone(pid),
    };
    // The registry can change while the lock is read. Check the record again before removal.
    if stale && Instant::now() < deadline && read_server_registration(path) == registration {
        let _ = std::fs::remove_file(path);
    }
    None
}

/// The summed size of the files below `folder`, symbolic links not followed and the
/// worktrees a `.rift` folder holds left out; `None` when the walk passes `deadline` or
/// [`DISK_WALK_ENTRIES_MAX`] entries before it ends.
fn folder_bytes(folder: &Path, deadline: Instant) -> Option<u64> {
    let mut total = 0_u64;
    let mut pending = vec![folder.to_path_buf()];
    let mut read = 0_usize;
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            read += 1;
            if read > DISK_WALK_ENTRIES_MAX || Instant::now() >= deadline {
                return None;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !worktrees(&entry.path()) {
                    pending.push(entry.path());
                }
            } else if kind.is_file() {
                total = total.saturating_add(entry.metadata().map_or(0, |data| data.len()));
            }
        }
    }
    Some(total)
}

/// Whether `folder` is the `worktrees` folder of a `.rift` folder: checkouts Rift keeps,
/// source rather than state.
fn worktrees(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| name == WORKTREES_FOLDER)
        && folder
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == rift_core::constants::RIFT_STATE_DIRECTORY)
}

/// `path` with the home folder spelled `~` and hidden characters written as escapes.
fn shown(path: &Path, home: Option<&Path>) -> String {
    let path = rift_core::without_verbatim_prefix(path);
    let shown = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    };
    rift_core::visible(&shown).into_owned()
}

impl Listing {
    pub(super) fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        let servers = match self {
            Self::NoHomeFolder => {
                return vec![
                    StatusLine::new(Glyph::Idle)
                        .text("no home folder, so no server registration can be read"),
                ];
            }
            Self::Servers(servers) if servers.is_empty() => {
                return vec![
                    StatusLine::new(Glyph::Idle).text("no registered rift server is running"),
                ];
            }
            Self::Servers(servers) => servers,
        };
        let home = std::env::home_dir();
        let mut lines = vec![
            StatusLine::new(Glyph::Info)
                .value(servers.len().to_string())
                .text(if servers.len() == 1 {
                    " rift server on this machine"
                } else {
                    " rift servers on this machine"
                }),
            StatusLine::bare(),
        ];
        let mut table = Table::new(&[
            ("PATH", false),
            ("PID", true),
            ("PORT", true),
            ("VERSION", false),
            ("TASKS (RUNNING / IDLE)", false),
            ("MEMORY", true),
            ("DISK", true),
        ])
        .with_units(5)
        .with_units(6);
        let unknown = || ("unknown".to_owned(), Some(Role::Muted));
        for server in servers {
            let mut path = shown(&server.path, home.as_deref());
            if server.repository {
                path.push_str("  (repository)");
            }
            table.row(vec![
                (path, None),
                (server.pid.to_string(), None),
                (server.port.to_string(), None),
                (server.version.clone(), None),
                server.tasks.map_or_else(unknown, |tasks| {
                    (format!("{} / {}", tasks.running, tasks.idle), None)
                }),
                server
                    .memory_bytes
                    .map_or_else(unknown, |bytes| (table_size(bytes), None)),
                server
                    .disk_bytes
                    .map_or_else(unknown, |bytes| (table_size(bytes), None)),
            ]);
        }
        lines.extend(table.lines());
        lines.push(StatusLine::bare());
        lines.push(
            StatusLine::new(Glyph::Hint)
                .text("To stop a specific server, use ")
                .command("rift server stop")
                .text(" in the workspace folder."),
        );
        lines
    }
}

/// `rift server list --json`.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum ListDocument<'listing> {
    /// The servers the registry names that still serve.
    Servers { servers: &'listing [ListedServer] },
    /// No home folder holds a registry.
    NoHomeFolder,
}

impl Report for Listing {
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        Self::lines(self, style)
    }

    /// The folders each server keeps its state in, which the disk column sums.
    fn details(&self) -> Vec<StatusLine> {
        let Self::Servers(servers) = self else {
            return Vec::new();
        };
        let home = std::env::home_dir();
        let home = home.as_deref();
        servers
            .iter()
            .flat_map(|server| {
                let root = shown(&server.path, home);
                server.state_paths.iter().map(move |path| {
                    StatusLine::bare()
                        .plain("   ")
                        .styled(Role::Muted, format!("{root} state  "))
                        .plain(shown(path, home))
                })
            })
            .collect()
    }

    fn json(&self) -> serde_json::Value {
        let document = match self {
            Self::Servers(servers) => ListDocument::Servers { servers },
            Self::NoHomeFolder => ListDocument::NoHomeFolder,
        };
        serde_json::to_value(document).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ListedServer, Listing, SERVER_ELECTION_FILE_NAME, folder_bytes, list, read_before,
        registration_pid, shown,
    };
    use crate::style::{OutputStyle, Report as _};
    use rift_protocol::lock::{SERVER_TOKEN_LENGTH, ServerLock, ServerTasks};
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn no_home_folder_lists_nothing_and_says_why() {
        assert_eq!(list(None).await, Listing::NoHomeFolder);
        assert_eq!(list(Some(Path::new(""))).await, Listing::NoHomeFolder);
        let printed =
            Listing::NoHomeFolder.lines(OutputStyle::plain())[0].render(OutputStyle::plain());
        assert!(printed.starts_with("💤 no home folder"), "{printed}");
    }

    /// The pid of a process that ran and exited.
    fn exited_pid() -> u32 {
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("child");
        let pid = child.id();
        child.wait().expect("child exit");
        pid
    }

    fn registration(home: &Path, pid: u32) -> rift_protocol::lock::ServerRegistration {
        rift_protocol::lock::ServerRegistration {
            pid,
            port: 41_873,
            identity: rift_protocol::lock::ProductIdentity {
                version: "0.0.109".to_owned(),
            },
            root: home.join("workspace"),
            repository: false,
            lock: home.join("workspace/.rift/server.json"),
            state_paths: Vec::new(),
        }
    }

    /// The registration written last names the holder, unless it is older than the folder's
    /// election file: the folder was made again since, and that server served the earlier one.
    #[test]
    fn a_registration_older_than_the_election_file_names_no_holder() {
        let home = tempfile::tempdir().expect("home");
        let home = home.path().canonicalize().expect("canonical home");
        let directory = super::registry_directory(&home);
        std::fs::create_dir_all(&directory).expect("registry");
        let state = home.join("workspace/.rift");
        std::fs::create_dir_all(&state).expect("state directory");
        let election =
            std::fs::File::create(state.join(SERVER_ELECTION_FILE_NAME)).expect("election file");
        let start = std::time::SystemTime::now();
        for (pid, seconds) in [(11, 10), (12, 20)] {
            let path = directory.join(format!("{pid}.json"));
            let document = serde_json::to_vec(&registration(&home, pid)).expect("document");
            std::fs::write(&path, document).expect("registration");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(start + Duration::from_secs(seconds)))
                .expect("registration time");
        }
        let named_after = |seconds| {
            election
                .set_modified(start + Duration::from_secs(seconds))
                .expect("election file time");
            super::registered_last(&home, &state).map(|registered| registered.pid)
        };

        assert_eq!(named_after(5), Some(12));
        assert_eq!(named_after(20), Some(12));
        assert_eq!(named_after(21), None);
    }

    #[tokio::test]
    async fn registrations_are_removed_only_once_their_process_is_gone() {
        let home = tempfile::tempdir().expect("home");
        let directory = super::registry_directory(home.path());
        std::fs::create_dir_all(&directory).expect("registry");
        let unreadable = directory.join(format!("{}.json", exited_pid()));
        std::fs::write(&unreadable, "not json").expect("unreadable");
        let gone = exited_pid();
        let stale = directory.join(format!("{gone}.json"));
        let document = serde_json::to_vec(&registration(home.path(), gone)).expect("document");
        std::fs::write(&stale, document).expect("stale");
        let alive = std::process::id();
        let unanswered = directory.join(format!("{alive}.json"));
        let document = serde_json::to_vec(&registration(home.path(), alive)).expect("document");
        std::fs::write(&unanswered, document).expect("unanswered");
        let staged = directory.join(format!(".{alive}.json"));
        std::fs::write(&staged, "staged").expect("staged");

        assert_eq!(list(Some(home.path())).await, Listing::Servers(Vec::new()));
        assert!(
            !unreadable.exists(),
            "an unreadable registration of a gone pid goes"
        );
        assert!(!stale.exists(), "a registration of a gone pid goes");
        assert!(unanswered.exists(), "a live pid keeps its registration");
        assert!(staged.exists(), "a staged registration is never read");
    }

    #[tokio::test]
    async fn a_live_pid_does_not_keep_a_registration_whose_lock_changed() {
        let home = tempfile::tempdir().expect("home");
        let directory = super::registry_directory(home.path());
        std::fs::create_dir_all(&directory).expect("registry");
        let pid = std::process::id();
        let entry = directory.join(format!("{pid}.json"));
        let registration = registration(home.path(), pid);
        std::fs::write(&entry, serde_json::to_vec(&registration).expect("document"))
            .expect("registration");
        let lock = ServerLock {
            pid,
            port: registration.port + 1,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            identity: registration.identity,
            server: rift_protocol::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        };
        std::fs::create_dir_all(registration.lock.parent().expect("lock directory"))
            .expect("state directory");
        std::fs::write(registration.lock, serde_json::to_vec(&lock).expect("lock"))
            .expect("lock document");

        assert_eq!(list(Some(home.path())).await, Listing::Servers(Vec::new()));
        assert!(
            !entry.exists(),
            "a lock that names a different port is stale"
        );
    }

    #[test]
    fn a_timed_out_file_read_does_not_keep_the_runtime_alive() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime");
        let (worker_started, started) = tokio::sync::oneshot::channel();
        let (release, worker_blocked) = std::sync::mpsc::channel();
        let (worker_done, done) = std::sync::mpsc::channel();

        runtime.block_on(async {
            let deadline = Instant::now() + Duration::from_secs(1);
            let read = read_before(deadline, move || {
                worker_started.send(()).expect("started");
                let result = worker_blocked.recv_timeout(Duration::from_secs(5));
                let _ = worker_done.send(result);
            });
            let (answer, started) = tokio::join!(read, started);
            started.expect("the read started");
            assert_eq!(answer, None);
        });
        drop(runtime);

        release
            .send(())
            .expect("runtime left while the read was blocked");
        done.recv_timeout(Duration::from_secs(5))
            .expect("read closed")
            .expect("read released");
    }

    #[test]
    fn only_pid_named_registrations_are_read() {
        assert_eq!(registration_pid(Path::new("/r/42.json")), Some(42));
        assert_eq!(registration_pid(Path::new("/r/.42.json")), None);
        assert_eq!(registration_pid(Path::new("/r/42.tmp")), None);
        assert_eq!(registration_pid(Path::new("/r/042.json")), None);
        assert_eq!(registration_pid(Path::new("/r/0.json")), None);
    }

    #[test]
    fn a_listing_shows_its_table_and_its_units() {
        let listing = Listing::Servers(vec![ListedServer {
            path: "/srv/demo".into(),
            repository: true,
            pid: 52_107,
            port: 53_210,
            version: "0.0.108".to_owned(),
            tasks: Some(ServerTasks {
                running: 1,
                idle: 7,
            }),
            memory_bytes: Some(230_000_000),
            disk_bytes: Some(1_200_000_000),
            state_paths: vec!["/srv/demo/.rift".into()],
        }]);
        let printed: Vec<String> = listing
            .lines(OutputStyle::plain())
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(printed[0], "🔍 1 rift server on this machine");
        assert!(printed[2].starts_with("PATH"), "{printed:?}");
        assert!(
            printed[3].contains("/srv/demo  (repository)"),
            "{printed:?}"
        );
        assert!(printed[3].contains("1 / 7"), "{printed:?}");
        assert!(printed[3].contains("230.0 MB"), "{printed:?}");
        assert!(printed[3].ends_with("1.2 GB"), "{printed:?}");
        let details: Vec<String> = listing
            .details()
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(details, ["   /srv/demo state  /srv/demo/.rift"]);
        let document = listing.json();
        assert_eq!(document["outcome"], "servers");
        assert_eq!(document["servers"][0]["tasks"]["running"], 1);
        assert_eq!(document["servers"][0]["memory_bytes"], 230_000_000);
        assert_eq!(document["servers"][0]["disk_bytes"], 1_200_000_000);
    }

    #[test]
    fn paths_under_home_read_with_a_tilde() {
        let home = Path::new("/Users/me");
        assert_eq!(
            shown(Path::new("/Users/me/projects/rift"), Some(home)),
            "~/projects/rift"
        );
        assert_eq!(shown(Path::new("/srv/demo"), Some(home)), "/srv/demo");
        assert_eq!(shown(Path::new("/srv/a\nb"), Some(home)), "/srv/a\\nb");
    }

    #[test]
    fn a_folder_size_sums_its_files() {
        let folder = tempfile::tempdir().expect("folder");
        std::fs::create_dir(folder.path().join("nested")).expect("nested");
        std::fs::write(folder.path().join("a"), [0_u8; 10]).expect("a");
        std::fs::write(folder.path().join("nested/b"), [0_u8; 5]).expect("b");
        std::fs::create_dir_all(folder.path().join(".rift/worktrees/feature")).expect("worktree");
        std::fs::write(folder.path().join(".rift/worktrees/feature/c"), [0_u8; 7]).expect("c");
        std::fs::write(folder.path().join(".rift/d"), [0_u8; 3]).expect("d");
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(folder_bytes(folder.path(), later), Some(18));
        assert_eq!(folder_bytes(folder.path(), Instant::now()), None);
    }
}
