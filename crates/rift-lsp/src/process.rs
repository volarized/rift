//! Owns engine descendants until termination, then reaps the leader.
use crate::session::{EngineLaunch, EngineReader, EngineWriter};
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::task::JoinHandle;
#[cfg(any(windows, test))]
mod batch_path;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::Owner;
#[cfg(not(any(unix, windows)))]
mod plain;
#[cfg(not(any(unix, windows)))]
use plain::Owner;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Owner;
type Spawned = (Owner, EngineWriter, EngineReader, EngineReader);
pub(crate) struct ProcessTree {
    owner: Arc<Mutex<Owner>>,
    monitor: Option<JoinHandle<io::Result<ExitStatus>>>,
}
fn locked(owner: &Mutex<Owner>) -> MutexGuard<'_, Owner> {
    owner.lock().unwrap_or_else(PoisonError::into_inner)
}
impl ProcessTree {
    #[cfg(not(windows))]
    pub(crate) fn spawn(
        launch: &EngineLaunch,
        root: &Path,
    ) -> io::Result<(Self, EngineWriter, EngineReader, EngineReader)> {
        Ok(Self::observe(Owner::spawn(launch, root)?))
    }
    #[cfg(windows)]
    pub(crate) async fn spawn(
        launch: &EngineLaunch,
        root: &Path,
    ) -> io::Result<(Self, EngineWriter, EngineReader, EngineReader)> {
        Ok(Self::observe(Owner::spawn(launch, root).await?))
    }
    fn observe(
        (owner, stdin, stdout, stderr): Spawned,
    ) -> (Self, EngineWriter, EngineReader, EngineReader) {
        let owner = Arc::new(Mutex::new(owner));
        let monitor = tokio::spawn(Owner::wait(Arc::clone(&owner)));
        (
            Self {
                owner,
                monitor: Some(monitor),
            },
            stdin,
            stdout,
            stderr,
        )
    }
    /// Keep a child's reservation alive through exit. Sampling and guard
    /// destruction can block and must never run on the reply reader.
    pub(crate) fn watch_memory(
        &self,
        guard: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> io::Result<()> {
        let weak = Arc::downgrade(&self.owner);
        let process = self.id().map(rift_tracing::EngineProcess::register);
        std::thread::Builder::new()
            .name("python-memory".into())
            .spawn(move || {
                let _process = process;
                let mut stopped = false;
                while let Some(owner) = weak.upgrade() {
                    if locked(&owner).id().is_none() {
                        break;
                    }
                    if !stopped {
                        rift_tracing::forget_memory_sample();
                        if !guard() {
                            locked(&owner).terminate();
                            stopped = true;
                        }
                    }
                    drop(owner);
                    std::thread::sleep(Duration::from_millis(100));
                }
            })?;
        Ok(())
    }

    pub(crate) fn id(&self) -> Option<u32> {
        locked(&self.owner).id()
    }
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let monitor = self
            .monitor
            .as_mut()
            .ok_or_else(|| io::Error::other("engine exit result was already consumed"))?;
        let result = monitor.await.map_err(io::Error::other);
        self.monitor = None;
        result?
    }
    pub(crate) async fn kill(&mut self) -> io::Result<()> {
        locked(&self.owner).terminate();
        tokio::time::timeout(Duration::from_secs(5), self.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "engine reap timed out"))??;
        Ok(())
    }
}
impl Drop for ProcessTree {
    fn drop(&mut self) {
        locked(&self.owner).terminate();
        // Dropping the handle detaches the existing owner task. It retains
        // the process identity and reaps the leader outside the session lock.
        drop(self.monitor.take());
    }
}
