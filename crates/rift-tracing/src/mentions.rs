//! Records a condition once per subject, however many passes meet it again.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

/// The subjects a process already recorded one condition for.
///
/// It holds at most `subjects_max` subjects. The first subject past them is recorded as one
/// record that says the log names no more, and every later one is passed over.
#[derive(Debug)]
pub struct Mentions {
    operation: &'static str,
    subjects_max: usize,
    met: Mutex<BTreeSet<String>>,
}

impl Mentions {
    /// Holds up to `subjects_max` subjects of the condition that `operation` meets.
    #[must_use]
    pub const fn new(operation: &'static str, subjects_max: usize) -> Self {
        Self {
            operation,
            subjects_max,
            met: Mutex::new(BTreeSet::new()),
        }
    }

    /// Whether the caller records the condition for `subject`: true once per subject.
    #[must_use]
    pub fn first(&self, subject: &str) -> bool {
        let mut met = self.met.lock().unwrap_or_else(PoisonError::into_inner);
        if met.len() > self.subjects_max || met.contains(subject) {
            return false;
        }
        met.insert(subject.to_owned());
        let named = met.len() <= self.subjects_max;
        drop(met);
        if !named {
            crate::warn!(
                component = "log",
                operation = self.operation,
                named = self.subjects_max,
                "the log names no further one of these"
            );
        }
        named
    }
}

#[cfg(test)]
mod tests {
    use super::Mentions;

    #[test]
    fn a_subject_is_recorded_once_and_the_bound_is_recorded_once() {
        let (_recorder, mut drain) = crate::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let mentions = Mentions::new("index.names", 2);
        let answers = ["a", "a", "b", "c", "c", "d", "a"].map(|subject| mentions.first(subject));
        assert_eq!(answers, [true, false, true, false, false, false, false]);
        let cuts = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.message() == "the log names no further one of these")
            .count();
        assert_eq!(cuts, 1);
    }
}
