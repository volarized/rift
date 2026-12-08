//! Files a running write has finished, read while it runs.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One step of a sync's write that does work per file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteStep {
    /// Commit generations of the default branch, seeded before the checkout's write.
    Generations,
    /// The static replay facts each written file carries into its row.
    Artifacts,
    /// The file rows themselves: the checkout generation, or the lexical store's parts.
    Rows,
    /// Syntax facts of the files committed on the default branch.
    Syntax,
}

impl WriteStep {
    const ALL: [Self; 4] = [Self::Generations, Self::Artifacts, Self::Rows, Self::Syntax];

    const fn index(self) -> usize {
        match self {
            Self::Generations => 0,
            Self::Artifacts => 1,
            Self::Rows => 2,
            Self::Syntax => 3,
        }
    }
}

/// What one step has counted: whether it started, the files it covers, the files done.
#[derive(Debug, Default)]
struct StepCount {
    started: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
}

/// Files a running write has finished, out of the files the write covers, read without
/// waiting for it.
///
/// The total is fixed when the write starts: the file rows of the snapshot it writes.
/// Every file passes through each [`WriteStep`], and each step carries an equal share of
/// every file. A step counts the files it covers and the files it finished in its own
/// units, since a step can cover another file set, such as the files committed on the
/// default branch; its share is that ratio. A started step that covers no file holds its
/// whole share, and a step not yet started holds none. [`Self::read`] answers the shares
/// in files of the total, never less than an earlier reading, so the count only grows
/// and ends at the total once [`Self::finish`] runs.
///
/// The counts are `Relaxed`: they are read for display, and no other memory is published
/// through them. A step's start is stored with `Release` after its total and loaded with
/// `Acquire`, so a reader never sees a started step without the total it started with.
#[derive(Debug, Default)]
pub struct FileProgress {
    files: AtomicU64,
    steps: [StepCount; 4],
    shown: AtomicU64,
    finished: AtomicBool,
}

/// The fixed-point unit of one step's share.
const SHARE: u128 = 1_000_000;

impl FileProgress {
    /// A count over `files` files, with no step started.
    #[must_use]
    pub fn over(files: usize) -> Self {
        let progress = Self::default();
        progress.files.store(wide(files), Ordering::Relaxed);
        progress
    }

    /// Adds `files` to the files `step` covers, and starts the step.
    pub fn grow(&self, step: WriteStep, files: usize) {
        let count = &self.steps[step.index()];
        count.total.fetch_add(wide(files), Ordering::Relaxed);
        // Release after the add, so a reader that sees the step started sees its total.
        count.started.store(true, Ordering::Release);
    }

    /// Starts `step` over no file: the step had nothing to write, so it holds its share.
    pub fn skip(&self, step: WriteStep) {
        self.grow(step, 0);
    }

    /// Adds `files` to the files `step` finished.
    pub fn advance(&self, step: WriteStep, files: usize) {
        self.steps[step.index()]
            .done
            .fetch_add(wide(files), Ordering::Relaxed);
    }

    /// Ends the write: every file is finished.
    pub fn finish(&self) {
        self.finished.store(true, Ordering::Relaxed);
    }

    /// The files finished and the files the write covers.
    #[must_use]
    pub fn read(&self) -> (u64, u64) {
        let files = self.files.load(Ordering::Relaxed);
        if self.finished.load(Ordering::Relaxed) {
            self.shown.store(files, Ordering::Relaxed);
            return (files, files);
        }
        let shares: u128 = self
            .steps
            .iter()
            .map(|count| {
                if !count.started.load(Ordering::Acquire) {
                    return 0;
                }
                let total = u128::from(count.total.load(Ordering::Relaxed));
                let done = u128::from(count.done.load(Ordering::Relaxed));
                // A started step that covers no file holds its whole share.
                (done.min(total) * SHARE)
                    .checked_div(total)
                    .unwrap_or(SHARE)
            })
            .sum();
        let steps = u128::try_from(WriteStep::ALL.len()).unwrap_or(1);
        let done = u64::try_from(u128::from(files) * shares / (SHARE * steps))
            .unwrap_or(files)
            .min(files);
        let shown = self.shown.fetch_max(done, Ordering::Relaxed).max(done);
        (shown, files)
    }
}

fn wide(files: usize) -> u64 {
    u64::try_from(files).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{FileProgress, WriteStep};

    #[test]
    fn each_step_carries_an_equal_share_of_a_fixed_total() {
        let progress = FileProgress::over(100);
        assert_eq!(progress.read(), (0, 100));
        progress.grow(WriteStep::Generations, 0);
        assert_eq!(progress.read(), (25, 100), "an empty step holds its share");
        progress.grow(WriteStep::Artifacts, 40);
        progress.advance(WriteStep::Artifacts, 20);
        assert_eq!(progress.read(), (37, 100));
        progress.advance(WriteStep::Artifacts, 20);
        progress.grow(WriteStep::Rows, 40);
        assert_eq!(progress.read(), (50, 100));
        progress.grow(WriteStep::Syntax, 10);
        progress.advance(WriteStep::Syntax, 10);
        assert_eq!(progress.read(), (75, 100));
        progress.grow(WriteStep::Syntax, 10);
        assert_eq!(
            progress.read(),
            (75, 100),
            "a step that grows never takes back"
        );
        progress.advance(WriteStep::Rows, 40);
        assert_eq!(progress.read(), (87, 100));
        progress.finish();
        assert_eq!(progress.read(), (100, 100));
    }
}
