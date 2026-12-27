//! Selects a bounded share of small ECMAScript passes by replay merit.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::ProjectPath;

use super::{Entry, Pass, Rank};

const ENTRY_BYTES_MAX: usize = 4 * 1024;
const TIER_BYTES_MAX: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct EcmascriptTier {
    candidates: BTreeMap<Rank, Candidate>,
    bytes: usize,
}

struct Candidate {
    entry: Arc<Entry>,
    bytes: usize,
}

impl EcmascriptTier {
    pub(super) fn offer(&mut self, path: &ProjectPath, entry: &Arc<Entry>) {
        if entry.used == 0 || entry.bytes > ENTRY_BYTES_MAX {
            return;
        }
        // Charge every probe to this candidate here. The main budget still
        // shares the graph allocations between admitted entries.
        let bytes = entry
            .targets
            .iter()
            .fold(entry.direct_bytes, |bytes, probe| {
                bytes.saturating_add(probe.allocation_bytes())
            });
        let bytes = entry.units.iter().fold(bytes, |bytes, claim| {
            bytes.saturating_add(claim.shared_bytes())
        });
        let rank = Rank::new(path, Pass::Primary, entry.used, entry.bytes, true);
        if self.candidates.contains_key(&rank) {
            return;
        }
        let reclaim = self
            .bytes
            .saturating_add(bytes)
            .saturating_sub(TIER_BYTES_MAX);
        if reclaim != 0 {
            let mut released = 0_usize;
            let mut count = 0;
            for (_, candidate) in self.candidates.range(..&rank) {
                released = released.saturating_add(candidate.bytes);
                count += 1;
                if released >= reclaim {
                    break;
                }
            }
            if released < reclaim {
                return;
            }
            for _ in 0..count {
                self.candidates
                    .pop_first()
                    .expect("counted weaker candidate");
            }
            self.bytes -= released;
        }
        self.bytes += bytes;
        self.candidates.insert(
            rank,
            Candidate {
                entry: Arc::clone(entry),
                bytes,
            },
        );
    }

    #[cfg(test)]
    pub(super) const fn charged_bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn ranks(&self) -> impl Iterator<Item = &Rank> {
        self.candidates.keys()
    }

    pub(super) fn into_ranked(self) -> impl Iterator<Item = (Rank, Arc<Entry>, usize)> {
        self.candidates
            .into_iter()
            .rev()
            .map(|(rank, candidate)| (rank, candidate.entry, candidate.bytes))
    }
}
