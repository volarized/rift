//! The server's memory of what the global index answered for one address at one release.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::time::Duration;

use rift_protocol::identity::{Registry, SourceAddress, SymbolAddress};
use rift_protocol::revision::Revision;
use tokio::time::Instant;

/// Most accepted answers one server keeps.
pub(crate) const ACCEPTED_ANSWERS_MAX: usize = 4096;

/// The declaration the global index names for one use that the static analyzer matched by
/// name only.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StandardTarget {
    /// The address the use asked for.
    pub(crate) asked: SymbolAddress,
    /// The defining address the index returned.
    pub(crate) id: SymbolAddress,
    pub(crate) source: SourceAddress,
    /// The line where the declaration begins, when the index serves its bytes.
    pub(crate) line: Option<u64>,
    pub(crate) revision: Revision,
    /// The registry of the package release the answer came from; absent for a runtime.
    pub(crate) registry: Option<Registry>,
}

/// Accepted declarations by asked address, release and the release's registry.
type StandardKey = (SymbolAddress, Revision, Option<Registry>);

/// The standard library answers of one client generation. A read holds the generation of
/// the client it asked; once a replaced endpoint or credential starts a new generation,
/// answers still in flight from the old client are neither kept nor served.
#[derive(Debug, Default)]
pub(crate) struct StandardAnswers {
    generation: u64,
    answers: Answers<StandardKey, StandardTarget>,
}

impl StandardAnswers {
    /// Starts `generation`, forgetting everything the earlier one held.
    pub(crate) fn begin(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.answers.clear();
        }
    }

    /// What is known about `key` at `generation`; nothing when `generation` is not current.
    pub(crate) fn known(
        &mut self,
        generation: u64,
        key: &StandardKey,
        now: Instant,
    ) -> Known<StandardTarget> {
        if generation == self.generation {
            self.answers.known(key, now)
        } else {
            Known::Unknown
        }
    }

    /// Keeps an accepted answer when `generation` is current.
    pub(crate) fn accept(&mut self, generation: u64, key: StandardKey, value: StandardTarget) {
        if generation == self.generation {
            self.answers.accept(key, value);
        }
    }

    /// Keeps a miss when `generation` is current.
    pub(crate) fn miss(
        &mut self,
        generation: u64,
        key: StandardKey,
        miss: Miss,
        now: Instant,
        ttl: Duration,
    ) {
        if generation == self.generation {
            self.answers.miss(key, miss, now, ttl);
        }
    }

    /// The accepted answers of the current generation.
    pub(crate) fn accepted_values(&self) -> impl Iterator<Item = &StandardTarget> {
        self.answers.accepted_values()
    }
}

/// Why the index's answer for a key was not kept as an accepted one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Miss {
    /// The index answered that it holds no candidate.
    Absent,
    /// The index answered without a candidate that could be accepted.
    Refused,
}

/// What the cache knows about one key.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Known<V> {
    /// The index answered and the answer was accepted.
    Accepted(V),
    /// The index gave no accepted answer, and the failure lifetime has not passed.
    Missing(Miss),
    /// Nothing is held: ask the index.
    Unknown,
}

/// Accepted answers for the server's life, at most [`ACCEPTED_ANSWERS_MAX`], and keys the
/// index gave no accepted answer for until their failure lifetime passes.
///
/// A release never changes, so an accepted answer cannot go stale. When the bound is
/// reached the oldest answer leaves first. Nothing hashes content.
#[derive(Debug)]
pub(crate) struct Answers<K, V> {
    accepted: HashMap<K, V>,
    order: VecDeque<K>,
    missing: HashMap<K, (Instant, Miss)>,
    bound: usize,
}

impl<K, V> Default for Answers<K, V> {
    fn default() -> Self {
        Self::bounded(ACCEPTED_ANSWERS_MAX)
    }
}

impl<K, V> Answers<K, V> {
    fn bounded(bound: usize) -> Self {
        Self {
            accepted: HashMap::new(),
            order: VecDeque::new(),
            missing: HashMap::new(),
            bound,
        }
    }

    /// Forgets every answer and miss, as when the index they came from is replaced.
    pub(crate) fn clear(&mut self) {
        self.accepted.clear();
        self.order.clear();
        self.missing.clear();
    }

    /// The accepted answers held.
    pub(crate) fn accepted_values(&self) -> impl Iterator<Item = &V> {
        self.accepted.values()
    }

    /// The number of accepted answers held.
    #[cfg(test)]
    fn accepted_len(&self) -> usize {
        self.accepted.len()
    }
}

impl<K: Clone + Eq + Hash, V: Clone> Answers<K, V> {
    /// What is known about `key` at `now`.
    pub(crate) fn known(&mut self, key: &K, now: Instant) -> Known<V> {
        if let Some(value) = self.accepted.get(key) {
            return Known::Accepted(value.clone());
        }
        match self.missing.get(key) {
            Some((until, miss)) if *until > now => Known::Missing(*miss),
            Some(_) => {
                self.missing.remove(key);
                Known::Unknown
            }
            None => Known::Unknown,
        }
    }

    /// Keeps an accepted answer, dropping the oldest at the bound.
    pub(crate) fn accept(&mut self, key: K, value: V) {
        self.missing.remove(&key);
        if self.accepted.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
        }
        while self.accepted.len() > self.bound {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.accepted.remove(&oldest);
        }
    }

    /// Keeps that the index gave no accepted answer for `key`, until `ttl` after `now`.
    pub(crate) fn miss(&mut self, key: K, miss: Miss, now: Instant, ttl: Duration) {
        if self.accepted.contains_key(&key) {
            return;
        }
        if self.missing.len() >= self.bound {
            self.missing.retain(|_, (until, _)| *until > now);
        }
        if self.missing.len() >= self.bound {
            return;
        }
        self.missing.insert(key, (now + ttl, miss));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn an_accepted_answer_stays_for_the_servers_life() {
        let mut answers = Answers::<u32, &str>::default();
        answers.accept(1, "one");
        tokio::time::advance(Duration::from_hours(24)).await;
        assert_eq!(answers.known(&1, Instant::now()), Known::Accepted("one"));
        assert_eq!(answers.known(&2, Instant::now()), Known::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn clearing_forgets_answers_and_misses() {
        let mut answers = Answers::<u32, &str>::default();
        answers.accept(1, "one");
        answers.miss(2, Miss::Refused, Instant::now(), TTL);
        answers.clear();
        assert_eq!(answers.known(&1, Instant::now()), Known::Unknown);
        assert_eq!(answers.known(&2, Instant::now()), Known::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_key_is_kept_for_the_failure_lifetime() {
        let mut answers = Answers::<u32, &str>::default();
        answers.miss(1, Miss::Absent, Instant::now(), TTL);
        answers.miss(2, Miss::Refused, Instant::now(), TTL);
        for advanced in [Duration::ZERO, Duration::from_millis(29_999)] {
            tokio::time::advance(advanced).await;
            assert_eq!(
                answers.known(&1, Instant::now()),
                Known::Missing(Miss::Absent)
            );
            assert_eq!(
                answers.known(&2, Instant::now()),
                Known::Missing(Miss::Refused)
            );
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(answers.known(&1, Instant::now()), Known::Unknown);
        assert_eq!(answers.known(&2, Instant::now()), Known::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_replaces_a_miss_and_a_miss_never_replaces_an_answer() {
        let mut answers = Answers::<u32, &str>::default();
        answers.miss(1, Miss::Refused, Instant::now(), TTL);
        answers.accept(1, "one");
        assert_eq!(answers.known(&1, Instant::now()), Known::Accepted("one"));
        answers.miss(1, Miss::Refused, Instant::now(), TTL);
        assert_eq!(answers.known(&1, Instant::now()), Known::Accepted("one"));
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_answers_stop_at_the_bound_and_drop_the_oldest() {
        let mut answers = Answers::<usize, usize>::default();
        for key in 0..ACCEPTED_ANSWERS_MAX + 10 {
            answers.accept(key, key);
        }
        assert_eq!(answers.accepted_len(), ACCEPTED_ANSWERS_MAX);
        assert_eq!(answers.known(&0, Instant::now()), Known::Unknown);
        assert_eq!(answers.known(&9, Instant::now()), Known::Unknown);
        assert_eq!(answers.known(&10, Instant::now()), Known::Accepted(10));
        let last = ACCEPTED_ANSWERS_MAX + 9;
        assert_eq!(answers.known(&last, Instant::now()), Known::Accepted(last));
    }

    #[tokio::test(start_paused = true)]
    async fn missing_keys_stop_at_the_bound() {
        let mut answers = Answers::<usize, usize>::default();
        for key in 0..ACCEPTED_ANSWERS_MAX + 10 {
            answers.miss(key, Miss::Refused, Instant::now(), TTL);
        }
        assert_eq!(answers.missing.len(), ACCEPTED_ANSWERS_MAX);
        tokio::time::advance(TTL).await;
        answers.miss(usize::MAX, Miss::Refused, Instant::now(), TTL);
        assert_eq!(answers.missing.len(), 1);
    }
}
