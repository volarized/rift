//! One shared map build per immutable index, after its first publication.

use crate::resource::CachedMap;
use rift_error::RiftError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::{IndexValidation, PublishedWorkspace};
use crate::blocking::WorkerLanes;
use crate::collection_gate::{READS_WAIT_MAX, ReadsWait};

#[derive(Debug, Default)]
pub(crate) struct PreparedMap {
    structure: OnceLock<CachedMap>,
    prepared: tokio::sync::OnceCell<()>,
    waiting: AtomicUsize,
    #[cfg(test)]
    hold: std::sync::Mutex<Option<Arc<(tokio::sync::Notify, std::sync::Barrier)>>>,
    #[cfg(test)]
    builds: AtomicUsize,
}

impl PreparedMap {
    pub(super) fn prepare(
        &self,
        reads: &rift_server::ReadService,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RiftError> {
        let map = rift_tracing::traced!(component = "index", operation = "index.map", {
            reads.workspace_map_until(cancelled)
        })?;
        let _ = self.structure.set(map.into());
        Ok(())
    }

    pub(super) fn get_or_init(&self, build: impl FnOnce() -> CachedMap) -> &CachedMap {
        self.structure.get_or_init(build)
    }
}

#[cfg(test)]
impl PublishedWorkspace {
    /// Replace the ranking alone. A Git snapshot would discard the checkout's
    /// source policy, making the next folder check report changed rules.
    pub(crate) fn with_test_map(&self, map: CachedMap) -> Self {
        let mut current = self.under(self.configuration.clone(), self.epoch);
        current.map_structure = Arc::new(PreparedMap {
            structure: OnceLock::from(map),
            ..PreparedMap::default()
        });
        current.map = Arc::default();
        current
    }
}

struct Waiting(Arc<PreparedMap>, bool);
impl Drop for Waiting {
    fn drop(&mut self) {
        if self.1 {
            self.0.waiting.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Joins the build already running for this index. Background work gives way between
/// map phases and rows; a waiting map lets that same build continue. A dependency-context
/// publication shares the structure, while an edit owns a different structure.
pub(crate) async fn prepare_workspace_map(
    current: Arc<PublishedWorkspace>,
    lanes: WorkerLanes,
    validation: Arc<IndexValidation>,
    awaited: bool,
) -> Result<(), RiftError> {
    if current.map_structure.structure.get().is_some() {
        return Ok(());
    }
    let _reading = awaited.then(|| lanes.gate.reading());
    if awaited {
        current.map_structure.waiting.fetch_add(1, Ordering::AcqRel);
    }
    let _waiting = Waiting(Arc::clone(&current.map_structure), awaited);
    let cancellation = validation.cancellation.clone();
    let owner = Arc::downgrade(&validation);
    let turn = crate::peers::Yielding {
        gate: lanes.gate.clone(),
        reads: ReadsWait::new(READS_WAIT_MAX),
        cancellation: validation.cancellation.clone(),
        validation: Arc::downgrade(&validation),
        found: super::whole_index_beneath(&current),
    };
    drop(validation);
    current
        .map_structure
        .prepared
        .get_or_try_init(|| async {
            let build = Arc::clone(&current);
            let waiting = Arc::clone(&current.map_structure);
            let readers = Arc::clone(&waiting);
            let parent = rift_tracing::Span::current();
            let reservation = lanes
                .memory
                .admit(rift_search::sparql::COMPUTED_BYTES_MAX as u64, true)
                .await?;
            turn.run_awaited(
                move || waiting.waiting.load(Ordering::Acquire) > 0,
                move |gives_way| {
                    let _reservation = reservation;
                    parent.in_scope(|| {
                        let checkpoint = || {
                            let ended = || {
                                cancellation.is_cancelled()
                                    || (readers.waiting.load(Ordering::Acquire) == 0
                                        && owner
                                            .upgrade()
                                            .and_then(|owner| {
                                                owner.current_publication().as_ref().map(
                                                    |current| Arc::clone(&current.map_structure),
                                                )
                                            })
                                            .is_none_or(|current| !Arc::ptr_eq(&current, &readers)))
                            };
                            let stopped = ended() || gives_way();
                            if ended() || (stopped && readers.waiting.load(Ordering::Acquire) == 0)
                            {
                                return rift_error::errors::server::read_unavailable()
                                    .operation("workspace map")
                                    .detail("the map publication was replaced or stopped")
                                    .fail();
                            }
                            Ok(())
                        };
                        checkpoint()?;
                        if build.map_structure.structure.get().is_none() {
                            #[cfg(test)]
                            {
                                build.map_structure.builds.fetch_add(1, Ordering::AcqRel);
                                let hold =
                                    build.map_structure.hold.lock().expect("map hold").take();
                                if let Some(hold) = hold {
                                    hold.0.notify_one();
                                    hold.1.wait();
                                }
                            }
                            build
                                .map_structure
                                .prepare(&build.reads, &|| checkpoint().is_err())?;
                        }
                        checkpoint()?;
                        Ok(())
                    })
                },
            )
            .await
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation::tests::{pinned_workspace, stable_candidate};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_map_joins_background_preparation_and_an_edit_owns_another_map()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let parent = rift_tracing::info_span!("workspace map test");
        let directory = pinned_workspace()?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = 'beacon'\nversion = '1.0.0'\n[lib]\npath = 'lib.rs'\n",
        )?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let current = stable_candidate(directory.path(), 0)?;
        let hold = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
        *current.map_structure.hold.lock().expect("map hold") = Some(Arc::clone(&hold));
        let lanes = WorkerLanes::for_configuration(
            &rift_protocol::configuration::ServerConfiguration::default(),
            None,
        )?;
        let (validation, _invalidations) =
            IndexValidation::new(rift_index::WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let preparing = tokio::spawn(parent.clone().instrument(prepare_workspace_map(
            Arc::clone(&current),
            lanes.clone(),
            Arc::clone(&validation),
            false,
        )));
        hold.0.notified().await;
        // Reads and a dependency-context publication remain available while the map is held.
        assert!(current.reads.symbol_count() > 0);
        assert!(current.map.get().is_none());
        let twin = Arc::new(
            current
                .with_dependency_context(Arc::new(rift_dependency::DependencyContext::default())),
        );
        assert!(Arc::ptr_eq(&current.map_structure, &twin.map_structure));
        let mut read = Box::pin(prepare_workspace_map(
            Arc::clone(&twin),
            lanes.clone(),
            Arc::clone(&validation),
            true,
        ));
        std::future::poll_fn(|cx| {
            assert!(read.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(current.map_structure.waiting.load(Ordering::Acquire), 1);
        assert!(
            lanes.gate.reads_run(),
            "history gives way while a map is awaited"
        );
        let edit = std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn first() { second(); }\npub fn second() {}\n",
        );
        let edited = stable_candidate(directory.path(), 1);
        hold.1.wait();
        read.await?;
        preparing.await??;
        assert_eq!(current.map_structure.builds.load(Ordering::Acquire), 1);
        edit?;
        let edited = edited?;
        assert!(!Arc::ptr_eq(&current.map_structure, &edited.map_structure));
        assert_eq!(
            current.workspace_map().hubs.len() + 1,
            edited.workspace_map().hubs.len()
        );
        assert_eq!(
            current.workspace_map().modules,
            twin.workspace_map().modules
        );
        drop(parent);
        drop(recorder);
        let records = drain.queued_records();
        assert!(records.iter().any(|record| record.message() == "index.map"));
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_releases_the_task_before_its_build_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let current = stable_candidate(directory.path(), 0)?;
        let hold = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
        *current.map_structure.hold.lock().expect("map hold") = Some(Arc::clone(&hold));
        let lanes = WorkerLanes::for_configuration(
            &rift_protocol::configuration::ServerConfiguration::default(),
            None,
        )?;
        let (validation, _invalidations) =
            IndexValidation::new(rift_index::WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let mut preparing = Box::pin(super::super::prepare_map_until_stopped(
            Arc::clone(&current),
            lanes,
            Arc::clone(&validation),
        ));
        std::future::poll_fn(|cx| {
            assert!(preparing.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        hold.0.notified().await;
        validation.cancellation.cancel();
        let ended = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(preparing.as_mut().poll(cx).is_ready())
        })
        .await;
        let unpublished = current.map_structure.structure.get().is_none();
        hold.1.wait();
        assert!(ended, "the task ends while the build gate stays closed");
        assert!(unpublished);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replaced_map_stops_at_its_next_checkpoint() -> Result<(), Box<dyn std::error::Error>>
    {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("debug")
            .install()?;
        let parent = rift_tracing::info_span!("workspace map test");
        let directory = pinned_workspace()?;
        std::fs::write(directory.path().join("lib.rs"), "pub fn first() {}\n")?;
        let current = stable_candidate(directory.path(), 0)?;
        let hold = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
        *current.map_structure.hold.lock().expect("map hold") = Some(Arc::clone(&hold));
        let lanes = WorkerLanes::for_configuration(
            &rift_protocol::configuration::ServerConfiguration::default(),
            None,
        )?;
        let (validation, _invalidations) =
            IndexValidation::new(rift_index::WorkspaceIndexLimits::default().files_max());
        validation.install_publication(&current);
        let preparing = tokio::spawn(parent.clone().instrument(
            super::super::prepare_map_until_stopped(
                Arc::clone(&current),
                lanes,
                Arc::clone(&validation),
            ),
        ));
        hold.0.notified().await;
        std::fs::write(directory.path().join("lib.rs"), "pub fn second() {}\n")?;
        let edited = stable_candidate(directory.path(), 1)?;
        validation.install_publication(&edited);
        hold.1.wait();
        preparing.await?;
        drop(parent);
        drop(recorder);
        let records = drain.queued_records();
        assert!(
            records
                .iter()
                .any(|record| record.message() == "workspace map preparation stopped")
        );
        assert!(current.map_structure.structure.get().is_none());
        Ok(())
    }
}
