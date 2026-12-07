//! The recent rate of file preparation, carried from one preparation publication to the next.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back the rate looks.
const WINDOW: Duration = Duration::from_secs(10);
/// Most readings one window keeps; older readings leave first.
const READINGS_MAX: usize = 32;

/// Prepared-file readings of the last [`WINDOW`], oldest first.
///
/// Each preparation publication adds one reading, so a status request reads a rate without
/// polling twice. The rate runs from the oldest kept reading to the time of the request, so
/// a stalled preparation reads a falling rate.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparationRate {
    readings: VecDeque<(Instant, usize)>,
}

/// The rate a status request reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RateReading {
    /// Files prepared per second over the window.
    pub(crate) files_per_second: u64,
    /// Seconds until `total` files are prepared at that rate, when the total is known.
    pub(crate) remaining_seconds: Option<u64>,
}

impl PreparationRate {
    /// The window after `prepared` files were counted at `now`.
    #[must_use]
    pub(crate) fn observed(mut self, now: Instant, prepared: usize) -> Self {
        while self
            .readings
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > WINDOW)
            || self.readings.len() >= READINGS_MAX
        {
            self.readings.pop_front();
        }
        self.readings.push_back((now, prepared));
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{PreparationRate, RateReading};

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
    fn no_rate_without_progress_in_the_window() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(PreparationRate::default().reading(at(0), Some(10)), None);
        let rate = PreparationRate::default().observed(at(0), 5);
        assert_eq!(rate.reading(at(3), Some(10)), None);
        let rate = rate.observed(at(3), 5);
        assert_eq!(rate.reading(at(3), Some(10)), None);
        assert_eq!(rate.reading(at(30), Some(10)), None);
    }
}
