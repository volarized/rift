//! The program file captured when an MCP client connects.

use std::path::{Path, PathBuf};

use rift_core::FileStat;
use rift_error::{RiftError, errors};

/// The executable's path and the stat record of its content, retained for this client's
/// lifetime.
#[derive(Debug)]
pub(crate) struct ClientExecutable {
    path: PathBuf,
    stat: FileStat,
}

impl ClientExecutable {
    pub(crate) fn current() -> Result<Self, RiftError> {
        let path = std::env::current_exe().map_err(unreadable)?;
        Self::at(path)
    }

    pub(crate) fn at(path: PathBuf) -> Result<Self, RiftError> {
        let stat = read_stat(&path)?;
        Ok(Self { path, stat })
    }

    /// Reads one stat record, never the program's bytes. Refuses before spawning.
    pub(crate) fn checked(&self) -> Result<&Path, RiftError> {
        if read_stat(&self.path)? != self.stat {
            return errors::mcp::client_executable_changed()
                .path(&self.path)
                .fail();
        }
        Ok(&self.path)
    }
}

/// The stat record without the fields that move while the program stays the same: another
/// hard link, a new mode or an extended attribute moves the status change time.
fn read_stat(path: &Path) -> Result<FileStat, RiftError> {
    let mut stat = FileStat::of(&std::fs::metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            errors::mcp::client_executable_missing().path(path).error()
        } else {
            unreadable(error)
        }
    })?);
    stat.readonly = false;
    #[cfg(unix)]
    {
        stat.status.changed_seconds = 0;
        stat.status.changed_nanoseconds = 0;
        stat.status.mode = 0;
    }
    Ok(stat)
}

fn unreadable(error: std::io::Error) -> RiftError {
    errors::cli::server_spawn_failed()
        .operation("read client program file")
        .source(error)
        .error()
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn an_unchanged_program_keeps_the_captured_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rift");
        std::fs::write(&path, b"program")?;
        let executable = ClientExecutable::at(path.clone())?;
        assert_eq!(executable.checked()?, path);
        assert_eq!(executable.checked()?, path);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn another_link_or_mode_keeps_the_program() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rift");
        std::fs::write(&path, b"program")?;
        let executable = ClientExecutable::at(path.clone())?;
        std::fs::hard_link(&path, directory.path().join("linked"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))?;
        assert_eq!(executable.checked()?, path);
        Ok(())
    }

    #[test]
    fn a_replaced_program_refuses_before_launch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rift");
        std::fs::write(&path, b"program")?;
        let executable = ClientExecutable::at(path.clone())?;
        // Rename first: Windows does not replace an existing destination.
        std::fs::rename(&path, directory.path().join("previous"))?;
        std::fs::write(&path, b"updated program")?;
        let mut launched = false;
        let outcome = executable.checked().map(|_| launched = true);
        let error = outcome.expect_err("a replacement cannot launch for the old client");
        assert_eq!(error.slug(), errors::mcp::client_executable_changed::SLUG);
        assert_eq!(
            error.action(),
            "reconnect the MCP client (restart `rift mcp`)"
        );
        assert!(error.message().contains(&path.display().to_string()));
        assert!(!launched);
        Ok(())
    }

    #[test]
    fn a_missing_program_refuses_before_launch() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rift");
        std::fs::write(&path, b"program")?;
        let executable = ClientExecutable::at(path.clone())?;
        std::fs::remove_file(&path)?;
        let mut launched = false;
        let outcome = executable.checked().map(|_| launched = true);
        let error = outcome.expect_err("a missing program cannot launch");
        assert_eq!(error.slug(), errors::mcp::client_executable_missing::SLUG);
        assert_eq!(
            error.message(),
            format!(
                "the Rift program file {} for this connected client is gone",
                path.display()
            )
        );
        assert!(error.message().contains(&path.display().to_string()));
        assert!(!launched);
        Ok(())
    }
}
