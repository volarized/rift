//! Who runs a process and from which executable, read through `sysinfo`, so a caller can
//! tell whether a recorded process id still names the program it recorded.

use std::ffi::{OsStr, OsString};
use std::path::Path;

/// The account a process runs as, comparable only with another process's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessUser(sysinfo::Uid);

/// What identifies a running process: when it started, its executable's file name, and the
/// account it runs as. A value the platform does not report is absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    start_time: u64,
    executable: Option<OsString>,
    user: Option<ProcessUser>,
}

impl ProcessIdentity {
    /// When the process started, in whole seconds since the Unix epoch.
    #[must_use]
    pub const fn start_time(&self) -> u64 {
        self.start_time
    }

    /// The file name of the process's executable, as the platform reports it.
    #[must_use]
    pub fn executable(&self) -> Option<&OsStr> {
        self.executable.as_deref()
    }

    /// Whether both processes run as one account; an account either side lacks fails.
    #[must_use]
    pub fn same_user(&self, other: &Self) -> bool {
        matches!((&self.user, &other.user), (Some(theirs), Some(mine)) if theirs == mine)
    }
}

/// The identities of one process and of the current process, read in one refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessIdentities {
    /// The process asked about.
    pub process: ProcessIdentity,
    /// The process that asked.
    pub current: ProcessIdentity,
}

/// Reads the identities of the process `pid` and of the current process in one refresh;
/// `None` when the platform names no current process or either process is not running.
/// The call blocks on the OS.
#[must_use]
pub fn process_identities(pid: u32) -> Option<ProcessIdentities> {
    let ours = sysinfo::get_current_pid().ok()?;
    let pid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid, ours]),
        false,
        sysinfo::ProcessRefreshKind::nothing()
            .with_exe(sysinfo::UpdateKind::OnlyIfNotSet)
            .with_user(sysinfo::UpdateKind::OnlyIfNotSet),
    );
    let identity = |process: &sysinfo::Process| ProcessIdentity {
        start_time: process.start_time(),
        executable: process.exe().and_then(Path::file_name).map(OsStr::to_owned),
        user: process.user_id().cloned().map(ProcessUser),
    };
    Some(ProcessIdentities {
        process: identity(system.process(pid)?),
        current: identity(system.process(ours)?),
    })
}

#[cfg(test)]
mod tests {
    use super::process_identities;

    #[test]
    fn the_current_process_identifies_itself() {
        let identities =
            process_identities(std::process::id()).expect("the current process is running");
        assert_eq!(identities.process, identities.current);
        assert!(identities.process.same_user(&identities.current));
        let expected = std::env::current_exe().expect("the current executable");
        assert_eq!(identities.process.executable(), expected.file_name());
        assert!(identities.process.start_time() > 0);
    }
}
