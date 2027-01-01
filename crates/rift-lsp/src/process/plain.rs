//! Plain-child ownership on platforms without the Unix adapter.

use super::{Spawned, locked};
use std::future::Future;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use tokio::process::{Child, Command};

use crate::session::EngineLaunch;

pub(super) struct Owner {
    child: Child,
}

impl Owner {
    pub(super) fn spawn(launch: &EngineLaunch, root: &Path) -> io::Result<Spawned> {
        let child = Command::new(&launch.program)
            .args(&launch.arguments)
            .envs(&launch.environment)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut owner = Self { child };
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

    pub(super) fn terminate(&mut self) {
        let _ = self.child.start_kill();
    }

    pub(super) async fn wait(owner: Arc<Mutex<Self>>) -> io::Result<ExitStatus> {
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
