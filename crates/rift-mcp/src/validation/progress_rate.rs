//! The recent rate of the live preparation file count, sampled by the server.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back the rate looks.
const WINDOW: Duration = Duration::from_secs(10);
/// Most readings one window keeps; older readings leave first.
const READINGS_MAX: usize = 32;
/// Shortest gap between two kept readings, so frequent status requests cannot crowd the
/// window into a moment.
const READING_GAP_MIN: Duration = Duration::from_millis(250);
/// How often the server samples the live count.
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// File-count readings of the last [`WINDOW`], oldest first.
///
/// The rate runs from the oldest kept reading to the time of the request, so a stalled
/// preparation reads a falling rate. A count below the last reading starts the window over.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparationRate {
    readings: VecDeque<(Instant, usize)>,
}

/// The rate a status request reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RateReading {
    /// Files per second over the window, rounded down: zero for a rate below one.
    pub(crate) files_per_second: u64,
    /// Seconds until `total` files are counted at that rate, when the total is known.
    pub(crate) remaining_seconds: Option<u64>,
}

impl PreparationRate {
    /// The window after `count` files were counted at `now`.
    #[must_use]
    pub(crate) fn observed(mut self, now: Instant, count: usize) -> Self {
        if self.readings.back().is_some_and(|(_, last)| count < *last) {
            self.readings.clear();
        }
        if self
            .readings
            .back()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) < READING_GAP_MIN)
        {
            return self;
        }
        while self
            .readings
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > WINDOW)
            || self.readings.len() >= READINGS_MAX
        {
            self.readings.pop_front();
        }
        self.readings.push_back((now, count));
        self
    }

    /// The rate from the oldest reading in the window to `now`, once the window holds
    /// progress; `total` adds the time left.
    pub(crate) fn reading(&self, now: Instant, total: Option<usize>) -> Option<RateReading> {
        let (since, first) = *self
            .readings
            .iter()
            .find(|(at, _)| now.saturating_duration_since(*at) <= WINDOW)?;
        let (_, last) = *self.readings.back()?;
        let progressed = u128::try_from(last.checked_sub(first)?).ok()?;
        let millis = now.saturating_duration_since(since).as_millis();
        if progressed == 0 || millis == 0 {
            return None;
        }
        let files_per_second = u64::try_from(progressed * 1_000 / millis).unwrap_or(u64::MAX);
        let remaining_seconds = total.map(|total| {
            let remaining = u128::try_from(total.saturating_sub(last)).unwrap_or(u128::MAX);
            let seconds = remaining
                .saturating_mul(millis)
                .div_ceil(progressed * 1_000);
            u64::try_from(seconds).unwrap_or(u64::MAX)
        });
        Some(RateReading {
            files_per_second,
            remaining_seconds,
        })
    }
}

/// The server's rate window over the live count, started over when discovery hands the
/// count to preparation.
#[derive(Debug, Default)]
pub(crate) struct PreparationSampler {
    discovering: bool,
    rate: PreparationRate,
}

impl PreparationSampler {
    /// Adds the live `count` read at `now` and answers the rate it gives.
    pub(crate) fn sample(
        &mut self,
        now: Instant,
        discovering: bool,
        count: usize,
        total: Option<usize>,
    ) -> Option<RateReading> {
        if self.discovering != discovering {
            self.discovering = discovering;
            self.rate = PreparationRate::default();
        }
        self.rate = std::mem::take(&mut self.rate).observed(now, count);
        self.rate.reading(now, total)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
    use rift_index::{WorkspaceIndexLimits, WorkspaceIndexPreparation};

    use super::{PreparationRate, PreparationSampler, RateReading};

    #[test]
    fn rate_and_time_left_come_from_the_recent_window() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let rate = PreparationRate::default()
            .observed(at(0), 0)
            .observed(at(2), 100)
            .observed(at(4), 200);
        assert_eq!(
            rate.reading(at(4), Some(1_000)),
            Some(RateReading {
                files_per_second: 50,
                remaining_seconds: Some(16),
            })
        );
        assert_eq!(
            rate.reading(at(4), None),
            Some(RateReading {
                files_per_second: 50,
                remaining_seconds: None,
            })
        );
        // A stall lowers the rate the next request reads.
        assert_eq!(
            rate.reading(at(8), Some(1_000)),
            Some(RateReading {
                files_per_second: 25,
                remaining_seconds: Some(32),
            })
        );
        // Readings older than the window leave it: 30 files in the last 3 seconds.
        let rate = rate.observed(at(13), 230).observed(at(16), 260);
        assert_eq!(
            rate.reading(at(16), Some(260)),
            Some(RateReading {
                files_per_second: 10,
                remaining_seconds: Some(0),
            })
        );
    }

    #[test]
    fn a_rate_below_one_file_per_second_keeps_its_time_left() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let rate = PreparationRate::default()
            .observed(at(0), 10)
            .observed(at(8), 14);
        assert_eq!(
            rate.reading(at(8), Some(20)),
            Some(RateReading {
                files_per_second: 0,
                remaining_seconds: Some(12),
            })
        );
    }

    #[test]
    fn no_rate_without_progress_in_the_window() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(PreparationRate::default().reading(at(0), Some(10)), None);
        let rate = PreparationRate::default().observed(at(0), 5);
        assert_eq!(rate.reading(at(3), Some(10)), None);
        let rate = rate.observed(at(3), 5);
        assert_eq!(rate.reading(at(3), Some(10)), None);
        assert_eq!(rate.reading(at(30), Some(10)), None);
        // A count that falls starts the window over.
        let rate = rate.observed(at(4), 2);
        assert_eq!(rate.reading(at(4), Some(10)), None);
    }

    #[test]
    fn the_sampled_rate_follows_a_preparation_past_its_first_checkpoint_for_longer_than_the_window()
    {
        const FILES: usize = 700;
        let directory = tempfile::tempdir().expect("temporary workspace");
        for file in 0..FILES {
            std::fs::write(
                directory.path().join(format!("file-{file:04}.txt")),
                format!("file {file}\n"),
            )
            .expect("fixture file");
        }
        let mut preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        let progress = preparation.progress();
        let mut sampler = PreparationSampler::default();
        let start = Instant::now();
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        assert_eq!(total, FILES);
        assert_eq!(
            sampler.sample(start, false, progress.files(), Some(total)),
            None
        );
        // 100 files every 3 seconds for 21 seconds: the count moves past the first
        // publication checkpoint (512) and the rate stays present after the first window.
        for (step, target) in (1_u64..).zip((100..=FILES).step_by(100)) {
            preparation.advance_to(target, &|| false).expect("prepared");
            let count = progress.files();
            assert_eq!(count, target);
            let now = start + Duration::from_secs(3 * step);
            let reading = sampler
                .sample(now, false, count, Some(total))
                .expect("a rate while the count moves");
            assert_eq!(reading.files_per_second, 33, "at {step}");
            let left = u64::try_from(FILES - target).expect("files");
            assert_eq!(reading.remaining_seconds, Some((left * 3).div_ceil(100)));
        }
        assert_eq!(preparation.prepared(), FILES);
    }

    #[test]
    fn a_status_read_counts_symbols_and_edges_so_far_and_reads_the_batch_assembly() {
        use rift_protocol::lock::IndexPhase;
        const FILES: usize = 600;
        let directory = tempfile::tempdir().expect("temporary workspace");
        std::fs::create_dir(directory.path().join("src")).expect("source folder");
        for file in 0..FILES {
            std::fs::write(
                directory.path().join(format!("src/f{file:04}.rs")),
                format!("pub fn f{file}() {{ f{}() }}\n", (file + 1) % FILES),
            )
            .expect("fixture file");
        }
        let mut preparation = WorkspaceIndexPreparation::new(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");
        let progress = preparation.progress();
        let published = |prepared: usize| crate::validation::LocalIndexPreparation {
            prepared,
            total: Some(total),
            source_paths: Arc::default(),
            other_paths: Arc::default(),
            map_source_paths: Arc::default(),
            map_text_paths: Arc::default(),
            progress: Arc::clone(&progress),
        };
        let start = Instant::now();
        let mut sampler = PreparationSampler::default();
        let before = published(0).live_status(&mut sampler, start);
        assert_eq!(before.phase, IndexPhase::Preparing);
        assert_eq!(
            (before.files, before.symbols, before.edges),
            (0, None, None)
        );

        preparation.advance_to(100, &|| false).expect("prepared");
        let preparing = published(0).live_status(&mut sampler, start + Duration::from_secs(2));
        assert_eq!(preparing.phase, IndexPhase::Preparing);
        assert_eq!(preparing.files, 100);
        let symbols = preparing.symbols.expect("symbols counted so far");
        assert!(symbols >= 100, "{preparing:?}");
        assert!(preparing.edges.is_some(), "{preparing:?}");
        assert_eq!(
            preparing.rate.map(|rate| rate.files_per_second),
            Some(50),
            "{preparing:?}"
        );

        // Every file of the first publication batch is read: the batch assembles, and the
        // time left does not read as done.
        preparation.advance_to(512, &|| false).expect("prepared");
        let assembling = published(0).live_status(&mut sampler, start + Duration::from_secs(4));
        assert_eq!(assembling.phase, IndexPhase::Assembling);
        assert_eq!(assembling.rate, None);
        assert!(assembling.symbols > Some(symbols), "{assembling:?}");
        // Once that batch is published, the files past it are being prepared again.
        let next = published(512).live_status(&mut sampler, start + Duration::from_secs(5));
        assert_eq!(next.phase, IndexPhase::Preparing);
        assert!(next.rate.is_some(), "{next:?}");
    }
}
