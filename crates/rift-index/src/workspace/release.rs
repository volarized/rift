//! The release of an index nobody reads any more.
//!
//! The rows of an index that holds every file take seconds to free on a large repository.
//! Whoever lets go of such an index last would spend them: the task that starts each rebuild,
//! a thread that holds a lock, or a read about to answer. An index therefore hands its rows to
//! one thread that nothing waits for.
//!
//! That thread frees one index at a time, and [`WAITING_MAX`] more wait for it. An index that
//! ends while so many wait is freed by the thread that let go of it, so the memory of ended
//! indexes stays bounded however fast they are replaced.

use std::fmt;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock};

use super::WorkspaceIndex;
use super::overlay::IndexLayer;

/// The files an index answers for from which its rows are handed on. The rows of 17,600 files
/// kept a thread for 6 s, so the ones of fewer files than this keep it for about 20 ms.
const HANDED_FILES_MIN: usize = 64;

/// The ended indexes that wait while another one is freed. A checkout that takes a new base
/// lets go of two: its former publication and the index that one lay over.
const WAITING_MAX: usize = 2;

/// The parts of an ended index, freed as they are dropped. An index is shared between threads,
/// and so is the place it keeps them in.
type Rows = Box<dyn Send + Sync>;

/// What an index leaves behind as it ends.
///
/// It is the last field of [`WorkspaceIndex`]: the fields before it are gone when it hands the
/// rows on, so the thread that takes them is their last holder.
#[derive(Default)]
pub(super) struct Leftover(Option<Rows>);

impl Leftover {
    /// Keeps `rows` until the index they are from is gone.
    fn keep(&mut self, rows: Rows) {
        self.0 = Some(rows);
    }
}

impl fmt::Debug for Leftover {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Leftover")
            .field(&self.0.is_some())
            .finish()
    }
}

impl Drop for Leftover {
    fn drop(&mut self) {
        if let Some(rows) = self.0.take() {
            Releaser::shared().release(rows);
        }
    }
}

impl Drop for WorkspaceIndex {
    fn drop(&mut self) {
        if self.own_file_count().max(self.resolved_file_count()) >= HANDED_FILES_MIN {
            let rows = self.take_rows();
            self.leftover.keep(rows);
        }
    }
}

impl WorkspaceIndex {
    /// Takes the parts of this index that grow with its files. The ones it shares are held
    /// here too, until the index itself is gone.
    fn take_rows(&mut self) -> Rows {
        let files = (
            std::mem::take(&mut self.files),
            std::mem::take(&mut self.text_files),
            std::mem::take(&mut self.framework_sources),
            std::mem::take(&mut self.raw_syntax),
            std::mem::take(&mut self.left_out),
            std::mem::take(&mut self.notebooks),
            std::mem::take(&mut self.build_path_requests),
            std::mem::take(&mut self.build_paths),
            std::mem::replace(&mut self.layer, IndexLayer::Whole),
        );
        let reads = (
            self.symbol_view.take(),
            self.symbol_declarations.take(),
            self.documentation_layer.take(),
            std::mem::take(&mut self.documentation_declarations),
            Arc::clone(&self.candidate_reads),
            Arc::clone(&self.documentation),
            Arc::clone(&self.semantics),
            Arc::clone(&self.frameworks),
        );
        Box::new((reads, files))
    }
}

/// The thread that frees what ended indexes leave behind.
struct Releaser {
    /// `None` when the thread could not be started: each index is then freed where it ends.
    waiting: Option<SyncSender<Rows>>,
}

impl Releaser {
    /// The one of this process.
    fn shared() -> &'static Self {
        static SHARED: OnceLock<Releaser> = OnceLock::new();
        SHARED.get_or_init(Self::start)
    }

    fn start() -> Self {
        let (waiting, ended) = sync_channel::<Rows>(WAITING_MAX);
        let started = std::thread::Builder::new()
            .name("rift-release".to_owned())
            .spawn(move || {
                for rows in ended {
                    rift_tracing::traced!(component = "index", operation = "index.release", {
                        drop(rows);
                    });
                }
            });
        Self {
            waiting: started.is_ok().then_some(waiting),
        }
    }

    /// Hands `rows` to the thread, or frees them here while as many wait as may.
    fn release(&self, rows: Rows) {
        let Some(waiting) = &self.waiting else {
            return;
        };
        match waiting.try_send(rows) {
            Ok(()) => {}
            Err(TrySendError::Full(rows) | TrySendError::Disconnected(rows)) => drop(rows),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    use rift_core::{SourceVisibility, TextFileInclusion};

    use super::*;
    use crate::WorkspaceIndexLimits;

    /// The most a test waits for the other thread.
    const WAIT_MAX: Duration = Duration::from_secs(30);

    /// Rows whose release tells which thread it runs on, and waits there for `until` to close.
    struct Told {
        released: Sender<ThreadId>,
        until: Option<Mutex<Receiver<()>>>,
    }

    impl Drop for Told {
        fn drop(&mut self) {
            let _ = self.released.send(std::thread::current().id());
            if let Some(until) = self.until.take().and_then(|until| until.into_inner().ok()) {
                let _ = until.recv();
            }
        }
    }

    /// Keeps the thread of `releaser` busy until the answer is dropped.
    fn occupied(releaser: &Releaser) -> Sender<()> {
        let (sender, begun) = channel();
        let (go_on, until) = channel();
        releaser.release(Box::new(Told {
            released: sender,
            until: Some(Mutex::new(until)),
        }));
        begun
            .recv_timeout(WAIT_MAX)
            .expect("the thread frees the rows");
        go_on
    }

    /// One index is freed at a time. As many as may wait do, and the next one is freed by the
    /// thread that let go of it.
    #[test]
    fn ended_indexes_wait_for_one_thread_up_to_a_bound() {
        let releaser = Releaser::start();
        let go_on = occupied(&releaser);
        let (sender, freed) = channel();
        let told = || {
            Box::new(Told {
                released: sender.clone(),
                until: None,
            })
        };

        for _ in 0..WAITING_MAX {
            releaser.release(told());
        }
        assert!(freed.try_recv().is_err(), "they wait for the thread");

        releaser.release(told());
        assert_eq!(freed.try_recv(), Ok(std::thread::current().id()));

        drop(go_on);
        for _ in 0..WAITING_MAX {
            let thread = freed.recv_timeout(WAIT_MAX).expect("the waiting rows");
            assert_ne!(thread, std::thread::current().id());
        }
    }

    /// An index of `count` files with one function each.
    fn index_of(count: usize) -> (WorkspaceIndex, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("workspace");
        for file in 0..count {
            let source = format!("pub fn cedar{file}() {{}}\n");
            fs::write(root.path().join(format!("f{file}.rs")), source).expect("fixture file");
        }
        let index = WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("the fixture workspace must index");
        index.prepare_reads();
        (index, root)
    }

    /// Whoever lets go of a large index does not wait until its rows are freed; the ones of a
    /// small index are gone at once.
    #[test]
    fn a_large_index_is_freed_behind_the_one_that_lets_go_of_it() {
        let go_on = occupied(Releaser::shared());

        let (small, _small_root) = index_of(1);
        let rows = Arc::downgrade(&small.semantics);
        drop(small);
        assert!(rows.upgrade().is_none(), "a small index is freed in place");

        let (large, _large_root) = index_of(HANDED_FILES_MIN);
        let rows = Arc::downgrade(&large.semantics);
        drop(large);
        assert!(rows.strong_count() > 0, "its rows wait for the thread");

        drop(go_on);
        let until = Instant::now() + WAIT_MAX;
        while rows.strong_count() > 0 {
            assert!(Instant::now() < until, "the thread frees the rows");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The files, the views and the declarations leave an index whose rows are taken, and the
    /// parts it shares stay held with them.
    #[test]
    fn the_rows_of_an_index_are_all_taken() {
        let (mut index, _root) = index_of(2);
        let semantics = Arc::downgrade(&index.semantics);
        let documentation = Arc::downgrade(&index.documentation);

        let rows = index.take_rows();
        assert_eq!(index.own_file_count(), 0);
        assert!(index.symbol_view.get().is_none());
        assert!(index.symbol_declarations.get().is_none());
        drop(index);
        assert!(semantics.strong_count() > 0 && documentation.strong_count() > 0);

        drop(rows);
        assert_eq!(semantics.strong_count(), 0);
        assert_eq!(documentation.strong_count(), 0);
    }
}
