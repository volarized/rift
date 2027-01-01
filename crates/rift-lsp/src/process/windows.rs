//! Engines belong to a kill-on-close Job from process creation onwards.
//! Parent pipe ends use IOCP; no blocking pipe workers or queues are needed.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Spawned, locked};
use std::sync::{Arc, Mutex};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::oneshot;
use windows_spawn::{Job, SpawnOptions};

use crate::session::EngineLaunch;

mod batch;

pub(super) struct Owner {
    // Close the Job before releasing the process handle, including on panic.
    job: Job,
    pid: u32,
    exited: Option<oneshot::Receiver<io::Result<ExitStatus>>>,
}

impl Owner {
    pub(super) async fn spawn(launch: &EngineLaunch, root: &Path) -> io::Result<Spawned> {
        let job = Job::create()?;
        job.set_kill_on_close(true)?;
        let (stdin, child_stdin) = pipe(false).await?;
        let (stdout, child_stdout) = pipe(true).await?;
        let (stderr, child_stderr) = pipe(true).await?;
        let mut child = batch::command(launch)?
            .envs(&launch.environment)
            .current_dir(root)
            .stdin(child_stdin)
            .stdout(child_stdout)
            .stderr(child_stderr)
            .spawn_with(SpawnOptions::new().job(&job))?;
        let pid = child.id();
        let (finished, exited) = oneshot::channel();
        let owner = Self {
            job,
            pid,
            exited: Some(exited),
        };
        // One OS wait per engine; runtime shutdown never joins a blocking pool task.
        let _waiter = std::thread::Builder::new()
            .name("engine-exit".to_owned())
            .spawn(move || {
                let _ = finished.send(child.wait());
            })?;
        Ok((owner, Box::new(stdin), Box::new(stdout), Box::new(stderr)))
    }

    pub(super) fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    pub(super) fn terminate(&mut self) {
        if let Err(error) = self.job.terminate(1) {
            rift_tracing::warn!(component = "engine", %error, "engine job termination failed");
        }
    }

    pub(super) async fn wait(owner: Arc<Mutex<Self>>) -> io::Result<ExitStatus> {
        let exited = locked(&owner)
            .exited
            .take()
            .ok_or_else(|| io::Error::other("engine exit receiver is absent"))?;
        let result = exited
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
        locked(&owner).terminate();
        result
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Creates exactly one local pipe instance. The child receives only its File
/// handle through windows-spawn's explicit handle list. Tokio owns the overlapped
/// server end; the child uses ordinary synchronous standard streams.
async fn pipe(parent_reads: bool) -> io::Result<(NamedPipeServer, File)> {
    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT_PIPE
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map_err(|_| io::Error::other("engine pipe identities exhausted"))?;
    let name = format!(r"\\.\pipe\rift-engine-{}-{serial}", std::process::id());
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .max_instances(1)
        .reject_remote_clients(true)
        .access_inbound(parent_reads)
        .access_outbound(!parent_reads)
        .create(&name)?;
    let client = OpenOptions::new()
        .read(!parent_reads)
        .write(parent_reads)
        .open(&name)?;
    // Opening the client completes the connection before process creation.
    // connect() treats ERROR_PIPE_CONNECTED as success; no worker can block here.
    server.connect().await?;
    Ok((server, client))
}
