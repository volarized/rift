//! Selects the one server process of a Git repository and its accepted server settings.
//!
//! One process serves the main worktree and every linked worktree of a repository. It
//! holds its election under the common Git directory and takes `[server]` from the main
//! worktree. A folder outside Git is served by its own process.
//!
//! Only the main worktree's `rift.toml` restarts the process, whatever branch it has checked
//! out and whether or not the change is committed: a `rift.toml` in a linked worktree is
//! ignored for restarts.

use std::path::{Path, PathBuf};

use rift_core::constants::RIFT_STATE_DIRECTORY;
use rift_history::Repository;
use rift_protocol::configuration::ServerConfiguration;

use crate::validation::ConfigurationState;

/// The properties of `rift.toml` a server reads once, when it starts, by their leading keys:
/// a change to one of them in the main worktree restarts the server.
///
/// `[server]` and `[logs]` configure the process; the search tier opens once with the
/// workspace, with its index database pool, and the ranking shares and pattern bounds every
/// request reads from it.
pub const SERVER_START_PROPERTIES: &[&[&str]] = &[
    &["server"],
    &["logs"],
    &["search", "pool_slots"],
    &["search", "busy_timeout"],
    &["search", "journal_size_limit"],
    &["search", "lexical"],
    &["search", "ranking"],
    &["search", "pattern_compiled_size"],
];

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

/// The canonical main worktree of the repository when `folder` lies in one of its linked
/// worktrees, and `None` in the main worktree, outside Git, or when the main worktree is
/// gone.
///
/// The server reads `rift.toml` of the main worktree only, so a `rift.toml` in a linked
/// worktree restarts nothing.
#[must_use]
pub fn linked_worktree_main(folder: &Path) -> Option<PathBuf> {
    let repository = Repository::open(folder).ok()?;
    let main = repository.main_worktree_root()?;
    (repository.worktree_root() != main).then_some(main)
}

/// The file in the repository's serving state directory that names the server-start values
/// of the main worktree's `rift.toml` a `rift config set --no-restart` wrote, and the server
/// process asked to keep its settings: that process keeps them while the file holds those
/// values, whatever other table a later edit changes. A replacement process, or an edit that
/// moves a server-start value away from the held ones, ends the hold.
pub const CONFIGURATION_HOLD_FILE_NAME: &str = "configuration-hold.json";

/// The server-start values a `rift config set --no-restart` asked one server process to keep
/// its settings for.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct ConfigurationHold {
    /// Process id of the server asked to keep its settings.
    pub(crate) server: u32,
    /// When the command wrote the hold: two holds of the same values stay distinct.
    pub(crate) written: std::time::SystemTime,
    /// The held values of the [`SERVER_START_PROPERTIES`].
    pub(crate) settings: Vec<serde_json::Value>,
}

/// Asks the server process `server` of the repository holding `folder` to keep its settings
/// while `folder`'s `rift.toml` holds its current values of the [`SERVER_START_PROPERTIES`]:
/// `rift config set --no-restart` calls it once the file is written. Outside a Git repository
/// it writes nothing, since no server there watches the file.
///
/// # Errors
///
/// Returns the failure to read or accept the file, or to write the hold file.
pub fn hold_configuration(folder: &Path, server: u32) -> std::io::Result<()> {
    let Some(common_directory) = discover_common_directory(folder) else {
        return Ok(());
    };
    let settings = ConfigurationState::accept(folder)
        .server_start_settings()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let hold = ConfigurationHold {
        server,
        written: std::time::SystemTime::now(),
        settings,
    };
    let state_directory = common_directory.join(RIFT_STATE_DIRECTORY);
    std::fs::create_dir_all(&state_directory)?;
    std::fs::write(
        state_directory.join(CONFIGURATION_HOLD_FILE_NAME),
        serde_json::to_vec(&hold).map_err(std::io::Error::other)?,
    )
}

/// The hold a `rift config set --no-restart` asked this process, the server of the
/// repository at `common_directory`, to keep its settings for; a hold written for another
/// process is none.
pub(crate) fn held_configuration(common_directory: &Path) -> Option<ConfigurationHold> {
    let bytes = std::fs::read(
        common_directory
            .join(RIFT_STATE_DIRECTORY)
            .join(CONFIGURATION_HOLD_FILE_NAME),
    )
    .ok()?;
    serde_json::from_slice::<ConfigurationHold>(&bytes)
        .ok()
        .filter(|hold| hold.server == std::process::id())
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

    use super::{linked_worktree_main, repository_serving, serving_state_directory};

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
    fn server_settings_come_from_the_main_worktree() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::write(main_root.join("rift.toml"), "[server]\nnum_workers = 3\n")
            .expect("main worktree settings");
        fs::write(linked.join("rift.toml"), "[server]\nnum_workers = 5\n")
            .expect("linked worktree settings");

        let selected = repository_serving(&linked).expect("linked selection");

        assert_eq!(selected.server.num_workers, 3);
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
    fn only_a_linked_worktree_names_the_main_worktree() {
        let (_main, main_root) = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        fs::create_dir(linked.join("nested")).expect("nested folder");

        assert_eq!(linked_worktree_main(&linked), Some(main_root.clone()));
        assert_eq!(
            linked_worktree_main(&linked.join("nested")),
            Some(main_root.clone())
        );
        assert_eq!(linked_worktree_main(&main_root), None);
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
