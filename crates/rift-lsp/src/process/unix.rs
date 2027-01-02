//! SIGCHLD observes the leader without releasing its process identity.
use super::{Spawned, locked};
use crate::session::EngineLaunch;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process, kill_process_group, waitid,
};
use std::future::Future;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use tokio::process::{Child, Command};
use tokio::signal::unix::{Signal as ChildEvents, SignalKind, signal};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Group {
    Owned,
    Ended,
    Unobserved,
}
impl Group {
    fn observe(&mut self, result: io::Result<bool>) -> io::Result<bool> {
        result.inspect_err(|error| {
            *self = Self::Unobserved;
            rift_tracing::warn!(component = "engine", %error, "engine leader observation failed");
        })
    }
}
fn signal_failed(error: rustix::io::Errno, exited: bool) -> bool {
    error != rustix::io::Errno::SRCH && !(exited && error == rustix::io::Errno::PERM)
}
pub(super) struct Owner {
    child: Child,
    events: Option<ChildEvents>,
    group: Group,
}
impl Owner {
    pub(super) fn spawn(launch: &EngineLaunch, root: &Path) -> io::Result<Spawned> {
        let events = signal(SignalKind::child())?;
        let child = Command::new(&launch.program)
            .args(&launch.arguments)
            .envs(&launch.environment)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            // A failed observation forbids every signal, including Tokio's drop kill.
            .kill_on_drop(false)
            .spawn()?;
        let mut owner = Self {
            child,
            events: Some(events),
            group: Group::Owned,
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = (
            owner.child.stdin.take(),
            owner.child.stdout.take(),
            owner.child.stderr.take(),
        ) else {
            return Err(io::Error::other("child pipes were not handed over"));
        };
        Ok((owner, Box::new(stdin), Box::new(stdout), Box::new(stderr)))
    }
    pub(super) fn id(&self) -> Option<u32> {
        self.child.id()
    }
    fn leader(&self) -> io::Result<Pid> {
        self.id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .filter(|pid| *pid != Pid::INIT)
            .ok_or_else(|| io::Error::other("engine leader is absent"))
    }
    fn check(&mut self) -> io::Result<bool> {
        let observed = self.leader().and_then(|pid| {
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
            .map(|status| status.is_some())
            .map_err(Into::into)
        });
        self.group.observe(observed)
    }
    pub(super) fn terminate(&mut self) {
        if self.group != Group::Owned {
            return;
        }
        let Ok(mut exited) = self.check() else {
            return;
        };
        let Ok(pid) = self.leader() else {
            self.group = Group::Unobserved;
            return;
        };
        self.group = Group::Ended;
        if let Err(error) = kill_process_group(pid, Signal::KILL) {
            if !exited && error == rustix::io::Errno::PERM {
                let Ok(observed) = self.check() else { return };
                exited = observed;
            }
            if signal_failed(error, exited) {
                rift_tracing::warn!(component = "engine", %error, "engine group kill failed");
            }
        }
        // The unreaped leader may have moved out of the original group.
        if !exited
            && let Err(error) = kill_process(pid, Signal::KILL)
            && error != rustix::io::Errno::SRCH
        {
            rift_tracing::warn!(component = "engine", %error, "engine leader kill failed");
        }
        rift_tracing::info!(component = "engine", "engine group ended");
    }
    fn ready(&mut self) -> io::Result<bool> {
        if self.group == Group::Owned && self.check()? {
            self.terminate();
        }
        match self.group {
            Group::Ended => Ok(true),
            Group::Unobserved => Err(io::Error::other("engine leader could not be observed")),
            Group::Owned => Ok(false),
        }
    }
    pub(super) async fn wait(owner: Arc<Mutex<Self>>) -> io::Result<ExitStatus> {
        let mut events = locked(&owner)
            .events
            .take()
            .ok_or_else(|| io::Error::other("engine exit listener is absent"))?;
        loop {
            let ready = locked(&owner).ready()?;
            if ready {
                break;
            }
            if events.recv().await.is_none() {
                return Err(io::Error::other("engine exit listener closed"));
            }
        }
        std::future::poll_fn(|cx| {
            let mut held = locked(&owner);
            std::pin::pin!(held.child.wait()).poll(cx)
        })
        .await
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.terminate();
    }
}
#[cfg(test)]
mod tests {
    use super::{Group, signal_failed};
    #[test]
    fn failed_observation_disarms_group() {
        for error in [
            rustix::io::Errno::CHILD,
            rustix::io::Errno::INTR,
            rustix::io::Errno::PERM,
        ] {
            let mut group = Group::Owned;
            assert!(group.observe(Err(error.into())).is_err());
            assert_eq!(group, Group::Unobserved);
        }
    }
    #[test]
    fn permission_denied_for_exited_leader_is_quiet() {
        assert!(!signal_failed(rustix::io::Errno::PERM, true));
        assert!(signal_failed(rustix::io::Errno::PERM, false));
    }
}
