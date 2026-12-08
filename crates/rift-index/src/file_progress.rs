//! Files a running write has finished, read while it runs.

use std::sync::atomic::{AtomicU64, Ordering};

/// Files a running write has finished, out of the files it covers, read without waiting
/// for it.
///
/// A write step adds the files it covers to `total` when it starts, and adds each file to
/// `done` once the file's rows are written. Both only grow, so a reader that samples them
/// sees the steps of one sync as one count. Every access is `Relaxed`: the two values are
/// read for display, and no other memory is published through them.
#[derive(Debug, Default)]
pub struct FileProgress {
    done: AtomicU64,
    total: AtomicU64,
}

impl FileProgress {
    /// Adds `files` to the files the running writes cover.
    pub fn grow(&self, files: usize) {
        self.total.fetch_add(wide(files), Ordering::Relaxed);
    }

    /// Adds `files` to the files whose rows are written.
    pub fn advance(&self, files: usize) {
        self.done.fetch_add(wide(files), Ordering::Relaxed);
    }

    /// Starts the count over at no files of none.
    pub fn reset(&self) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
    }

    /// Files whose rows are written.
    #[must_use]
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Files the running writes cover.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

fn wide(files: usize) -> u64 {
    u64::try_from(files).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::FileProgress;

    #[test]
    fn counts_grow_until_reset() {
        let progress = FileProgress::default();
        progress.grow(3);
        progress.advance(1);
        assert_eq!((progress.done(), progress.total()), (1, 3));
        progress.grow(2);
        progress.advance(4);
        assert_eq!((progress.done(), progress.total()), (5, 5));
        progress.reset();
        assert_eq!((progress.done(), progress.total()), (0, 0));
    }
}
