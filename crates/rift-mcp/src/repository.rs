//! Selects the one server process of a Git repository and its accepted server settings.
//!
//! One process serves the main worktree and every linked worktree of a repository. It
//! holds its election under the common Git directory and takes `[server]` from the main
//! worktree. A folder outside Git is served by its own process.
//!
//! Only the main worktree's `rift.toml` restarts the process, whatever branch it has checked
//! out and whether or not the change is committed: a `rift.toml` in a linked worktree or in a
//! folder below a worktree's root is ignored for restarts.

use std::path::{Path, PathBuf};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_history::Repository;
use rift_protocol::configuration::ServerConfiguration;

use crate::validation::ConfigurationState;

/// The properties of `rift.toml` a server reads once, when it starts, by their leading keys:
/// a change to one of them in the main worktree restarts the server.
///
/// `cpu` sizes the worker pools, the port keys name the listener, and `[logs]`
/// configures the process; the running server takes over the other `[server]` values. The
/// search tier opens once with the workspace, with its index database pool, and the ranking
/// shares and pattern bounds every request reads from it; the history provider opens once
/// with the workspace.
pub const SERVER_START_PROPERTIES: &[&[&str]] = &[
    &["server", "limits"],
    &["server", "port"],
    &["server", "port_range"],
    &["logs"],
    &["search", "pool_slots"],
    &["search", "timeouts", "database"],
    &["search", "journal_size_limit"],
    &["search", "lexical"],
    &["search", "ranking"],
    &["search", "pattern_compiled_size"],
    &["providers", "history"],
];

/// Whether the server reads the server-start property at `keys` from the `rift.toml` of each
/// worktree, when it opens that worktree: the history provider of a worktree takes that
/// worktree's `[providers.history]` table.
#[must_use]
pub fn set_per_worktree(keys: &[String]) -> bool {
    ["providers", "history"]
        .iter()
        .zip(keys)
        .all(|(name, key)| name == key)
}

/// The process that serves every worktree of one Git repository.
#[derive(Clone, Debug, PartialEq)]
pub struct RepositoryServing {
    /// Canonical root that supplies `[server]`: the main worktree, or the workspace the
    /// selection started from when the repository has no main worktree.
    pub authority_root: PathBuf,
    /// Canonical Git directory shared by the repository's worktrees.
    pub common_directory: PathBuf,
    /// The `[server]` table accepted at `authority_root`, or the default table while its
    /// `rift.toml` is invalid.
    pub server: ServerConfiguration,
}

impl RepositoryServing {
    /// The stable folder the server enters and watches for removal.
    /// A bare repository has no main worktree, so its common Git directory owns the process.
    #[must_use]
    pub fn process_root(&self) -> &Path {
        if Repository::open(&self.authority_root)
            .is_ok_and(|repository| repository.main_worktree_root().is_none())
        {
            &self.common_directory
        } else {
            &self.authority_root
        }
    }
}

/// Selects the repository process for the workspace at `workspace_root`.
///
/// Returns `None` for a folder outside a Git repository Rift can open: its own process
/// serves it.
#[must_use]
pub fn repository_serving(workspace_root: &Path) -> Option<RepositoryServing> {
    let repository = Repository::open(workspace_root).ok()?;
    let common_directory = readable_common_directory(&repository)?;
    let authority_root = match repository.main_worktree_root() {
        Some(main) => main,
        None => std::fs::canonicalize(workspace_root).ok()?,
    };
    let server = ConfigurationState::accept(&authority_root).server_configuration();
    Some(RepositoryServing {
        authority_root,
        common_directory,
        server,
    })
}

/// The canonical main worktree of the repository holding `folder` when `folder` is another
/// folder: a linked worktree or a folder below a worktree's root. `None` at the main
/// worktree's root, outside Git, or when the repository has no main worktree.
///
/// The server reads `rift.toml` of the main worktree's root only, so a `rift.toml` in any
/// other folder of the repository restarts nothing.
#[must_use]
pub fn other_than_main_worktree(folder: &Path) -> Option<PathBuf> {
    let repository = Repository::open(folder).ok()?;
    let main = repository.main_worktree_root()?;
    let folder = std::fs::canonicalize(folder).ok()?;
    (folder != main).then_some(main)
}

/// The canonical root of the worktree holding `folder` when `folder` lies below it. `None` at
/// a worktree's root or outside Git.
#[must_use]
pub fn other_than_worktree_root(folder: &Path) -> Option<PathBuf> {
    let repository = Repository::open(folder).ok()?;
    let root = std::fs::canonicalize(repository.worktree_root()).ok()?;
    let folder = std::fs::canonicalize(folder).ok()?;
    (folder != root).then_some(root)
}

/// The file in the repository's serving state directory that names the server-start values
/// of the main worktree's `rift.toml` a `rift config set` wrote, and the server process asked
/// to keep its settings: that process keeps them while the file holds those values, whatever
/// other table a later edit changes. A replacement process, or an edit that moves a
/// server-start value away from the held ones, ends the hold. The command that restarts the
/// server itself writes one too, so the server's own watch does not restart it first.
pub const CONFIGURATION_HOLD_FILE_NAME: &str = "configuration-hold.json";

/// The writer lock file stays in the state directory after the command ends.
const CONFIGURATION_HOLD_LOCK_FILE_NAME: &str = "configuration-hold.lock";

/// The server-start values a `rift config set` asked one server process to keep
/// its settings for.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct ConfigurationHold {
    /// Process id of the server asked to keep its settings.
    pub(crate) server: u32,
    /// When the command wrote the hold: two holds of the same values stay distinct.
    pub(crate) written: std::time::SystemTime,
    /// The held values of the [`SERVER_START_PROPERTIES`].
    pub(crate) settings: Vec<serde_json::Value>,
    /// Whether the command restarts the server itself: the hold then covers that restart
    /// only, not the time until somebody restarts the server.
    pub(crate) command_restarts: bool,
}

/// The most bytes [`held_configuration`] reads from the hold file: a longer file holds
/// nothing.
const CONFIGURATION_HOLD_BYTES_MAX: u64 = 64 * 1024;

/// A published hold and the file it replaced, with the writer lock held until the
/// configuration write ends. Drop after a successful write, or roll back after a failure.
#[derive(Debug)]
pub struct ConfigurationHoldWrite {
    state_directory: PathBuf,
    written: Vec<u8>,
    previous: Option<Vec<u8>>,
    _lock: ConfigurationHoldLock,
}

impl ConfigurationHoldWrite {
    /// Restores the previous hold after a configuration write fails. A newer hold stays.
    ///
    /// # Errors
    /// Returns the failure to read, restore, or remove the hold file.
    pub fn rollback(self) -> std::io::Result<()> {
        let path = self.state_directory.join(CONFIGURATION_HOLD_FILE_NAME);
        if read_configuration_hold(&path)?.as_ref() != Some(&self.written) {
            return Ok(());
        }
        match self.previous {
            Some(previous) => crate::election::stage_and_rename_in(
                &self.state_directory,
                &path,
                &previous,
                ("stage configuration hold", "restore configuration hold"),
            )
            .map_err(std::io::Error::other),
            None => std::fs::remove_file(path),
        }
    }
}

/// Serializes hold publication through the configuration write or rollback.
#[derive(Debug)]
struct ConfigurationHoldLock(std::fs::File);

impl ConfigurationHoldLock {
    fn acquire(state_directory: &Path) -> std::io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let file = options.open(state_directory.join(CONFIGURATION_HOLD_LOCK_FILE_NAME))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            if metadata.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
        }
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for ConfigurationHoldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn read_configuration_hold(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;

    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_file() => return Ok(None),
        Ok(_) => {}
    }
    let file = crate::election::open_regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(CONFIGURATION_HOLD_BYTES_MAX + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CONFIGURATION_HOLD_BYTES_MAX {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

/// Asks the server process `server` of the repository whose main worktree's root is
/// `main_root` to keep its settings while that root's `rift.toml` holds the values of the
/// [`SERVER_START_PROPERTIES`] that `document` sets: `rift config set` calls it
/// with the rendered file before it writes the file, so the server's watch never sees the
/// new file without its hold. Outside a Git repository it writes nothing, since no server
/// there watches the file.
///
/// The hold file is staged owner-only in the state directory and renamed into place, so a
/// link planted at its path is replaced, never written through, and a reader never sees a
/// partial file.
/// The returned write keeps the writer lock until it is dropped or rolled back, so another
/// command waits until writing `rift.toml` succeeds or the previous hold is restored.
///
/// # Errors
///
/// Returns `InvalidInput` when `main_root` is not the main worktree's root, `InvalidData`
/// when `document` is no valid configuration, or the failure to write the hold file.
pub fn hold_configuration(
    main_root: &Path,
    server: u32,
    document: &str,
) -> std::io::Result<Option<ConfigurationHoldWrite>> {
    write_hold(main_root, server, document, false)
}

/// [`hold_configuration`] for a command that restarts the server itself after the write. The
/// server keeps its settings for the time that restart takes; when the command ended before
/// it, the server restarts by its own watch.
///
/// # Errors
///
/// The failures of [`hold_configuration`].
pub fn hold_configuration_until_restart(
    main_root: &Path,
    server: u32,
    document: &str,
) -> std::io::Result<Option<ConfigurationHoldWrite>> {
    write_hold(main_root, server, document, true)
}

fn write_hold(
    main_root: &Path,
    server: u32,
    document: &str,
    command_restarts: bool,
) -> std::io::Result<Option<ConfigurationHoldWrite>> {
    let Ok(repository) = Repository::open(main_root) else {
        return Ok(None);
    };
    let Some(common_directory) = readable_common_directory(&repository) else {
        return Ok(None);
    };
    let authority_root = repository
        .main_worktree_root()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    if std::fs::canonicalize(main_root)? != authority_root {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let settings = ConfigurationState {
        startup_memory: None,
        path_rules: std::sync::Arc::default(),
        accepted: rift_server::load_configuration_document(&authority_root, document)
            .map_err(std::sync::Arc::new),
        file_state: crate::validation::configuration_file_state(&authority_root),
    }
    .server_start_settings()
    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let hold = ConfigurationHold {
        server,
        written: std::time::SystemTime::now(),
        settings,
        command_restarts,
    };
    let state_directory = common_directory.join(RIFT_STATE_DIRECTORY);
    std::fs::create_dir_all(&state_directory)?;
    let lock = ConfigurationHoldLock::acquire(&state_directory)?;
    let path = state_directory.join(CONFIGURATION_HOLD_FILE_NAME);
    let previous = read_configuration_hold(&path)?;
    let written = serde_json::to_vec(&hold).map_err(std::io::Error::other)?;
    crate::election::stage_and_rename_in(
        &state_directory,
        &path,
        &written,
        ("stage configuration hold", "publish configuration hold"),
    )
    .map_err(std::io::Error::other)?;
    Ok(Some(ConfigurationHoldWrite {
        state_directory,
        written,
        previous,
        _lock: lock,
    }))
}

/// Read the hold between configuration writes. A command replaces the hold
/// before it replaces the file, so a busy writer means the watch must retry.
/// Before the first command there is no lock file and no hold.
pub(crate) fn settled_configuration_hold(
    common_directory: &Path,
) -> std::io::Result<Option<ConfigurationHold>> {
    let path = common_directory
        .join(RIFT_STATE_DIRECTORY)
        .join(CONFIGURATION_HOLD_LOCK_FILE_NAME);
    let lock = crate::election::open_regular_file(&path)?;
    lock.try_lock_shared()?;
    Ok(held_configuration(common_directory))
}

/// The hold a `rift config set` asked this process, the server of the
/// repository at `common_directory`, to keep its settings for; a hold written for another
/// process is none. Only a regular file of at most [`CONFIGURATION_HOLD_BYTES_MAX`] bytes
/// holds: a link or a pipe in its place holds nothing, and the read never waits on one.
fn held_configuration(common_directory: &Path) -> Option<ConfigurationHold> {
    let bytes = read_configuration_hold(
        &common_directory
            .join(RIFT_STATE_DIRECTORY)
            .join(CONFIGURATION_HOLD_FILE_NAME),
    )
    .ok()??;
    serde_json::from_slice::<ConfigurationHold>(&bytes)
        .ok()
        .filter(|hold| hold.server == std::process::id())
}

/// Refuses the nearest `.git` file when its `gitdir:` target is missing, before electing a
/// folder server. Other Git discovery failures keep their ordinary folder behavior.
///
/// # Errors
/// Names the workspace's Git entry and the command that repairs it.
pub fn accept_repository_location(workspace_root: &Path) -> Result<(), rift_error::RiftError> {
    let Ok(absolute) = std::path::absolute(workspace_root) else {
        return Ok(());
    };
    accept_repository_location_at(workspace_root, &absolute)
}

/// Looks up from `absolute`, while retaining the caller's spelling in a refusal.
fn accept_repository_location_at(
    workspace_root: &Path,
    absolute: &Path,
) -> Result<(), rift_error::RiftError> {
    let entry = absolute
        .ancestors()
        .enumerate()
        .map(|(up, folder)| (up, folder.join(".git")))
        .find(|(_, entry)| std::fs::symlink_metadata(entry).is_ok());
    let Some((up, entry)) = entry.filter(|(_, entry)| entry.is_file()) else {
        return Ok(());
    };
    let Some(target) = Repository::git_file_target(&entry) else {
        return Ok(());
    };
    if target.try_exists().is_ok_and(|exists| !exists) {
        let mut supplied = workspace_root.to_path_buf();
        for _ in 0..up {
            supplied.push("..");
        }
        supplied.push(".git");
        return rift_error::errors::server::read_invalid()
            .field("context")
            .violation(format!(
                "the Git folder named by {} does not exist; run `{}`",
                supplied.display(),
                missing_git_directory_repair(&target),
            ))
            .fail();
    }
    Ok(())
}

/// Git stores absorbed submodules below `modules` and linked worktrees below `worktrees`.
/// The last administrative folder also distinguishes a worktree of a submodule.
fn missing_git_directory_repair(target: &Path) -> &'static str {
    for component in target.parent().unwrap_or(target).components().rev() {
        if component.as_os_str() == "worktrees" {
            break;
        }
        if component.as_os_str() == "modules" {
            return "git submodule update --init";
        }
    }
    "git worktree repair"
}

/// Discovers the canonical common Git directory of the repository holding `workspace_root`.
#[must_use]
pub fn discover_common_directory(workspace_root: &Path) -> Option<PathBuf> {
    readable_common_directory(&Repository::open(workspace_root).ok()?)
}

/// The folder holding the election of the server that serves `workspace_root`: the state
/// directory under the common Git directory inside a repository, and the workspace's own
/// state directory outside one.
#[must_use]
pub fn serving_state_directory(workspace_root: &Path) -> PathBuf {
    discover_common_directory(workspace_root)
        .unwrap_or_else(|| workspace_root.to_path_buf())
        .join(RIFT_STATE_DIRECTORY)
}

/// Whether `start` lies in a linked worktree of a Git repository: the checkout that holds
/// it, found upward the way Git finds it, is not the main worktree.
#[must_use]
pub fn in_linked_worktree(start: &Path) -> bool {
    Repository::open(start)
        .is_ok_and(|repository| Repository::is_linked_worktree(repository.worktree_root()))
}

fn readable_common_directory(repository: &Repository) -> Option<PathBuf> {
    std::fs::canonicalize(repository.common_directory())
        .ok()
        .filter(|common| common.is_dir() && std::fs::read_dir(common).is_ok())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use rift_history::fixture::{commit_all, git, init};
    use rift_protocol::configuration::ServerConfiguration;

    use super::{
        CONFIGURATION_HOLD_FILE_NAME, held_configuration, hold_configuration, in_linked_worktree,
        other_than_main_worktree, other_than_worktree_root, repository_serving,
        serving_state_directory, set_per_worktree,
    };

    fn repository_fixture() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("repository fixture");
        init(directory.path());
        fs::write(directory.path().join("src.rs"), "pub fn beacon() {}\n").expect("fixture source");
        commit_all(directory.path(), "add source");
        let main = fs::canonicalize(directory.path()).expect("canonical main root");
        (directory, main)
    }

    fn add_linked_worktree(repository: &Path, parent: &Path) -> PathBuf {
        let linked = parent.join("linked");
        git(
            repository,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        linked
    }

    /// #2084: a bare repository process outlives the checkout that supplied its settings.
    #[test]
    fn a_bare_repository_process_uses_the_common_git_folder() {
        let (_source, source) = repository_fixture();
        let directory = tempfile::tempdir().expect("repository parent");
        let bare = directory.path().join("bare.git");
        git(
            &source,
            &[
                "clone",
                "--bare",
                source.to_str().expect("source path"),
                bare.to_str().expect("bare path"),
            ],
        );
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        for root in [&first, &second] {
            git(
                &bare,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    root.to_str().expect("checkout path"),
                    "HEAD",
                ],
            );
        }
        let serving = repository_serving(&first).expect("bare selection");
        let process = serving.process_root().to_path_buf();
        assert_eq!(process, fs::canonicalize(&bare).expect("common folder"));
        git(
            &bare,
            &["worktree", "remove", first.to_str().expect("checkout path")],
        );
        assert_eq!(
            super::discover_common_directory(&second),
            Some(process.clone())
        );
    }

    #[test]
    fn a_moved_main_worktree_does_not_turn_a_linked_worktree_into_a_folder() {
        let parent = tempfile::tempdir().expect("repository parent");
        let main = parent.path().join("main");
        fs::create_dir(&main).expect("main folder");
        init(&main);
        fs::write(main.join("lib.rs"), "pub fn beacon() {}\n").expect("source");
        commit_all(&main, "add source");
        let linked = add_linked_worktree(&main, parent.path());
        fs::create_dir(linked.join("src")).expect("nested folder");
        super::accept_repository_location(&linked).expect("valid worktree");
        fs::rename(&main, parent.path().join("moved")).expect("move main");
        for root in [&linked, &linked.join("src")] {
            let refusal = super::accept_repository_location(root).expect_err("broken Git entry");
            assert!(refusal.to_string().contains("git worktree repair"));
        }
        super::accept_repository_location(parent.path()).expect("folder outside Git");
    }

    #[test]
    fn only_a_missing_target_of_the_nearest_git_file_is_refused() {
        let parent = tempfile::tempdir().expect("parent");
        init(parent.path());
        let nested = parent.path().join("nested");
        let child = nested.join("src");
        fs::create_dir_all(&child).expect("nested workspace");
        let entry = nested.join(".git");
        fs::write(&entry, "gitdir: ../missing/worktrees/linked\n").expect("Git entry");
        let refusal =
            super::accept_repository_location(&child).expect_err("nearest entry is broken");
        let detail = format!(
            "the Git folder named by {} does not exist; run `git worktree repair`",
            child.join("..").join(".git").display()
        );
        assert!(refusal.to_string().contains(&detail), "{refusal}");
        assert!(refusal.to_string().contains("git worktree repair"));
        // A present target stays accepted even when it cannot be opened as a repository.
        fs::create_dir_all(parent.path().join("missing/worktrees/linked")).expect("present target");
        super::accept_repository_location(&child).expect("transient Git open failure is not final");
        fs::write(&entry, "not a Git file\n").expect("unrecognized entry");
        super::accept_repository_location(&child).expect("ordinary discovery handles this entry");
    }

    #[test]
    fn oversized_git_files_do_not_name_a_missing_target() {
        let directory = tempfile::tempdir().expect("workspace");
        let entry = directory.path().join(".git");
        let padding = " ".repeat(64 * 1024);
        fs::write(entry, format!("gitdir: missing{padding}")).expect("oversized entry");
        super::accept_repository_location(directory.path())
            .expect("discovery rejects the whole file before parsing the path");
    }

    #[test]
    fn unsupported_and_empty_git_directories_keep_folder_serving() {
        let parent = tempfile::tempdir().expect("parent");
        let empty = parent.path().join("empty");
        fs::create_dir_all(empty.join(".git")).expect("empty Git directory");
        super::accept_repository_location(&empty).expect("folder with empty Git directory");
        let sha256 = parent.path().join("sha256");
        fs::create_dir(&sha256).expect("SHA-256 repository folder");
        git(&sha256, &["init", "-q", "--object-format=sha256"]);
        super::accept_repository_location(&sha256).expect("SHA-256 folder is served without Git");
        let bare = parent.path().join("bare");
        fs::create_dir(&bare).expect("bare repository folder");
        git(&bare, &["init", "-q", "--bare"]);
        let linked = parent.path().join("linked");
        fs::create_dir(&linked).expect("workspace folder");
        fs::write(linked.join(".git"), "gitdir: ../bare\n").expect("Git file");
        super::accept_repository_location(&linked).expect("existing bare repository target");
    }

    #[test]
    fn relative_subfolder_preserves_the_git_entry_spelling_and_the_whole_target() {
        let directory = tempfile::tempdir().expect("workspace");
        let child = directory.path().join("src");
        fs::create_dir(&child).expect("subfolder");
        let named = if cfg!(unix) {
            " git\nstate"
        } else {
            " git-state"
        };
        fs::create_dir(directory.path().join(named)).expect("Git folder with a line break");
        fs::write(directory.path().join(".git"), format!("gitdir: {named}\n")).expect("Git entry");
        super::accept_repository_location_at(Path::new("."), &child)
            .expect("existing whole target");
        for (target, command) in [
            ("missing/worktrees/linked", "git worktree repair"),
            ("missing/modules/library", "git submodule update --init"),
            ("missing/worktrees/modules", "git worktree repair"),
            ("missing/modules/worktrees", "git submodule update --init"),
            (
                "missing/modules/library/worktrees/linked",
                "git worktree repair",
            ),
        ] {
            fs::write(directory.path().join(".git"), format!("gitdir: {target}\n"))
                .expect("Git entry");
            let refusal = super::accept_repository_location_at(Path::new("."), &child)
                .expect_err("missing target");
            let expected = format!(
                "the Git folder named by {} does not exist; run `{command}`",
                Path::new(".").join("..").join(".git").display()
            );
            let detail = refusal
                .context()
                .find_map(|(key, value)| (key == "violation").then_some(value));
            assert_eq!(detail, Some(expected));
        }
    }

    #[test]
    fn main_and_linked_worktrees_select_one_process() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());

        let from_linked = repository_serving(&linked).expect("linked selection");
        let from_main = repository_serving(&main_root).expect("main selection");

        assert_eq!(from_main.authority_root, main_root);
        assert_eq!(from_linked, from_main);
        assert_eq!(
            serving_state_directory(&linked),
            main_root.join(".git").join(".rift")
        );
        assert_eq!(
            serving_state_directory(&linked),
            serving_state_directory(&main_root)
        );
    }

    #[test]
    fn a_folder_in_a_nested_linked_worktree_is_linked_and_the_main_worktree_is_not() {
        let (_main, main_root) = repository_fixture();
        let nested = add_linked_worktree(&main_root, &main_root.join(".claude/worktrees"));
        fs::create_dir_all(nested.join("src")).expect("nested folder");

        assert!(in_linked_worktree(&nested.join("src")));
        assert!(in_linked_worktree(&nested));
        assert!(!in_linked_worktree(&main_root));
        assert!(!in_linked_worktree(&main_root.join(".claude")));
        let outside = tempfile::tempdir().expect("folder outside Git");
        assert!(!in_linked_worktree(outside.path()));
    }

    #[test]
    fn server_settings_come_from_the_main_worktree() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::write(main_root.join("rift.toml"), "[server]\nlimits.cpu = 3\n")
            .expect("main worktree settings");
        fs::write(linked.join("rift.toml"), "[server]\nlimits.cpu = 5\n")
            .expect("linked worktree settings");

        let selected = repository_serving(&linked).expect("linked selection");

        assert_eq!(selected.server.limits.cpu, 3);
    }

    #[test]
    fn an_invalid_main_configuration_selects_the_default_server_table() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::write(main_root.join("rift.toml"), "unknown = true\n")
            .expect("invalid main worktree configuration");

        let selected = repository_serving(&linked).expect("linked selection");

        assert_eq!(selected.authority_root, main_root);
        assert_eq!(selected.server, ServerConfiguration::default());
    }

    #[test]
    fn every_folder_but_the_main_worktree_root_names_the_main_worktree() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::create_dir(linked.join("nested")).expect("nested folder");
        fs::create_dir(main_root.join("web")).expect("project folder");

        assert_eq!(other_than_main_worktree(&linked), Some(main_root.clone()));
        assert_eq!(
            other_than_main_worktree(&linked.join("nested")),
            Some(main_root.clone())
        );
        assert_eq!(
            other_than_main_worktree(&main_root.join("web")),
            Some(main_root.clone())
        );
        assert_eq!(other_than_main_worktree(&main_root), None);
        assert_eq!(
            other_than_main_worktree(&main_root.join("web").join("..")),
            None
        );
    }

    #[test]
    fn a_folder_below_a_worktree_names_the_root_of_that_worktree() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::create_dir(linked.join("nested")).expect("nested folder");
        fs::create_dir(main_root.join("web")).expect("project folder");

        assert_eq!(other_than_worktree_root(&main_root), None);
        assert_eq!(other_than_worktree_root(&linked), None);
        assert_eq!(
            other_than_worktree_root(&main_root.join("web")),
            Some(main_root)
        );
        assert_eq!(
            other_than_worktree_root(&linked.join("nested")),
            fs::canonicalize(&linked).ok()
        );
    }

    #[test]
    fn only_the_history_table_is_set_per_worktree() {
        for (property, own) in [
            ("providers.history.max_revisions", true),
            ("providers.history", true),
            ("providers", true),
            ("providers.syntax", false),
            ("server.workspaces", false),
            ("logs", false),
        ] {
            let keys: Vec<String> = property.split('.').map(str::to_owned).collect();
            assert_eq!(set_per_worktree(&keys), own, "{property}");
        }
    }

    #[test]
    fn database_timeout_applies_at_server_start() {
        let (_main, main_root) = repository_fixture();
        let settings = |database: &str, index: &str| {
            let document = format!(
                "[search.timeouts]\ndatabase = '{database}'\n[server.timeouts]\nindex = '{index}'\n"
            );
            fs::write(main_root.join("rift.toml"), document).expect("main worktree settings");
            crate::validation::ConfigurationState::accept(&main_root)
                .server_start_settings()
                .expect("main settings")
        };
        let started = settings("1s", "10s");
        assert_eq!(started, settings("1s", "20s"));
        assert_ne!(started, settings("2s", "10s"));
    }

    /// A hold records the values of the document it is given, the main worktree's next
    /// `rift.toml`, before the file holds them; a folder other than the main worktree's root
    /// holds nothing.
    #[test]
    fn a_hold_records_the_document_before_the_file_holds_it() {
        let (_main, main_root) = repository_fixture();
        fs::write(main_root.join("rift.toml"), "[server]\nlimits.cpu = 3\n").expect("main file");
        fs::create_dir(main_root.join("web")).expect("project folder");
        let document = "[server]\nlimits.cpu = 5\n";

        hold_configuration(&main_root, std::process::id(), document).expect("hold written");

        let hold = held_configuration(&main_root.join(".git")).expect("the hold reads back");
        fs::write(main_root.join("rift.toml"), document).expect("main file written");
        let written = crate::validation::ConfigurationState::accept(&main_root)
            .server_start_settings()
            .expect("main settings");
        assert_eq!(hold.settings, written);
        let error = hold_configuration(&main_root.join("web"), std::process::id(), document)
            .expect_err("a project folder holds nothing");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_failed_write_restores_the_previous_hold() {
        let (_main, main_root) = repository_fixture();
        let path = serving_state_directory(&main_root).join(CONFIGURATION_HOLD_FILE_NAME);
        hold_configuration(
            &main_root,
            std::process::id(),
            "[server]\nlimits.cpu = 19\n",
        )
        .expect("first hold written");
        let previous = fs::read(&path).expect("first hold");
        let write = hold_configuration(
            &main_root,
            std::process::id(),
            "[server]\nlimits.cpu = 20\n",
        )
        .expect("second hold written")
        .expect("repository hold");

        write.rollback().expect("previous hold restored");

        assert_eq!(fs::read(path).expect("restored hold"), previous);
    }

    #[test]
    fn a_failed_first_write_removes_its_hold() {
        let (_main, main_root) = repository_fixture();
        let write = hold_configuration(&main_root, std::process::id(), "")
            .expect("hold written")
            .expect("repository hold");

        write.rollback().expect("hold removed");

        let error =
            fs::read(serving_state_directory(&main_root).join(CONFIGURATION_HOLD_FILE_NAME))
                .expect_err("failed write's hold removed");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_failed_write_keeps_a_newer_hold_of_the_same_values() {
        let (_main, main_root) = repository_fixture();
        let write = hold_configuration(&main_root, std::process::id(), "")
            .expect("hold written")
            .expect("repository hold");
        // A file replacement outside the writer lock still has its own identity.
        let path = serving_state_directory(&main_root).join(CONFIGURATION_HOLD_FILE_NAME);
        let mut replacement: super::ConfigurationHold =
            serde_json::from_slice(&write.written).expect("published hold");
        replacement.written += std::time::Duration::from_secs(1);
        let newer = serde_json::to_vec(&replacement).expect("newer hold");
        crate::election::stage_and_rename_in(
            &serving_state_directory(&main_root),
            &path,
            &newer,
            ("stage configuration hold", "publish configuration hold"),
        )
        .expect("newer hold written");
        assert_ne!(newer, write.written);

        write.rollback().expect("rollback checks identity");

        assert_eq!(fs::read(path).expect("newer hold kept"), newer);
    }

    #[test]
    fn overlapping_failed_writes_restore_the_previous_hold() {
        let (_main, main_root) = repository_fixture();
        hold_configuration(
            &main_root,
            std::process::id(),
            "[server]\nlimits.cpu = 19\n",
        )
        .expect("first hold written");
        let path = serving_state_directory(&main_root).join(CONFIGURATION_HOLD_FILE_NAME);
        let previous = fs::read(&path).expect("first hold");
        let write = hold_configuration(
            &main_root,
            std::process::id(),
            "[server]\nlimits.cpu = 20\n",
        )
        .expect("hold written")
        .expect("repository hold");
        let published = fs::read(&path).expect("published hold");
        let (started_sender, started) = std::sync::mpsc::channel();
        let (acquired_sender, acquired) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            started_sender.send(()).expect("writer started");
            let second = hold_configuration(
                &main_root,
                std::process::id(),
                "[server]\nlimits.cpu = 21\n",
            )
            .expect("waiting writer publishes its hold")
            .expect("repository hold");
            acquired_sender.send(()).expect("writer acquired the lock");
            second.rollback().expect("second failed write rolled back");
        });

        started
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("second writer started");
        assert_eq!(
            acquired.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "second writer waits until the first write ends"
        );
        assert_eq!(fs::read(&path).expect("published hold kept"), published);
        write.rollback().expect("first failed write rolled back");
        acquired
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("second writer proceeds after rollback");
        writer.join().expect("second writer completed");
        assert_eq!(fs::read(path).expect("first hold restored"), previous);
    }

    /// A folder at the hold file's path fails the hold, so the command can say so.
    #[test]
    fn a_hold_that_cannot_be_written_fails() {
        let (_main, main_root) = repository_fixture();
        let state_directory = serving_state_directory(&main_root);
        fs::create_dir_all(state_directory.join(CONFIGURATION_HOLD_FILE_NAME))
            .expect("folder in the hold file's place");

        assert!(hold_configuration(&main_root, std::process::id(), "").is_err());
    }

    /// A link planted at the hold file's path is replaced by the hold, and the file it named
    /// keeps its bytes.
    #[cfg(unix)]
    #[test]
    fn a_hold_replaces_a_linked_hold_file_without_writing_its_target() {
        let (_main, main_root) = repository_fixture();
        let outside = tempfile::tempdir().expect("outside folder");
        let target = outside.path().join("victim");
        fs::write(&target, b"victim").expect("victim");
        let state_directory = serving_state_directory(&main_root);
        fs::create_dir_all(&state_directory).expect("state directory");
        let hold_path = state_directory.join(CONFIGURATION_HOLD_FILE_NAME);
        std::os::unix::fs::symlink(&target, &hold_path).expect("planted link");

        hold_configuration(&main_root, std::process::id(), "").expect("hold written");

        assert_eq!(fs::read(&target).expect("victim reads"), b"victim");
        assert!(
            fs::symlink_metadata(&hold_path)
                .expect("hold file")
                .file_type()
                .is_file()
        );
        assert!(held_configuration(&main_root.join(".git")).is_some());
    }

    /// A link at the hold file's path holds nothing, even when it names a valid hold.
    #[cfg(unix)]
    #[test]
    fn a_linked_hold_file_holds_nothing() {
        let (_main, main_root) = repository_fixture();
        hold_configuration(&main_root, std::process::id(), "").expect("hold written");
        let state_directory = serving_state_directory(&main_root);
        let hold_path = state_directory.join(CONFIGURATION_HOLD_FILE_NAME);
        let moved = state_directory.join("moved-hold.json");
        fs::rename(&hold_path, &moved).expect("hold moved");
        std::os::unix::fs::symlink(&moved, &hold_path).expect("planted link");

        assert!(held_configuration(&main_root.join(".git")).is_none());
    }

    /// A pipe in the hold file's place holds nothing, and the reader does not wait on it.
    #[cfg(unix)]
    #[test]
    fn held_configuration_returns_at_once_for_a_pipe() {
        let (_main, main_root) = repository_fixture();
        let state_directory = serving_state_directory(&main_root);
        fs::create_dir_all(&state_directory).expect("state directory");
        nix::unistd::mkfifo(
            &state_directory.join(CONFIGURATION_HOLD_FILE_NAME),
            nix::sys::stat::Mode::S_IRUSR,
        )
        .expect("pipe");

        let (sender, receiver) = std::sync::mpsc::channel();
        let common_directory = main_root.join(".git");
        std::thread::spawn(move || {
            let _ = sender.send(held_configuration(&common_directory));
        });
        // Nobody writes to the pipe, so a reader that waits on it never answers.
        let hold = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the hold reader blocked on a pipe");
        assert!(hold.is_none());
    }

    #[test]
    fn a_folder_outside_git_keeps_its_own_election() {
        let directory = tempfile::tempdir().expect("plain folder");

        assert!(repository_serving(directory.path()).is_none());
        assert_eq!(
            serving_state_directory(directory.path()),
            directory.path().join(".rift")
        );
    }
}
