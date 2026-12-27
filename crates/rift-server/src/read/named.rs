//! Captured facts at the symbols of given names, read without the rest of the inventory.

use std::collections::{BTreeMap, BTreeSet};

use rift_error::RiftError;
use rift_protocol::occurrence::{OccurrenceCandidate, StoredOccurrence};
use rift_protocol::read::{SymbolAddress, TraversalDirection};

use super::ReadService;
use super::canonical::symbol_contributions;

/// The symbols that carry given names, every captured use one of them owns or is the target
/// of, and the symbols at the other ends of those uses.
#[derive(Debug)]
pub struct NamedFacts {
    /// The symbols, in address order.
    pub symbols: BTreeSet<SymbolAddress>,
    /// The other symbols the uses leave or reach whose facts the snapshot holds.
    pub ends: BTreeSet<SymbolAddress>,
    /// The uses, each once.
    pub records: Vec<StoredOccurrence>,
}

impl ReadService {
    /// The captured facts at the symbols that carry one of `names`, read from the files that
    /// state them. No symbol carries a name that does not exist, so its facts are empty.
    ///
    /// `None` when these facts alone do not decide what a query over the whole inventory
    /// answers: a declaration without an address carries a name, or an address among the
    /// facts can stand for several candidates, which the uses of other symbols tell apart.
    ///
    /// # Errors
    /// Returns the captured publication failure and a refused record read.
    pub fn named_facts(&self, names: &BTreeSet<String>) -> Result<Option<NamedFacts>, RiftError> {
        let Some(symbols) = self.local_search_view_input()?.named_symbols(self, names)? else {
            return Ok(None);
        };
        let mut records = Vec::new();
        for uses in self
            .adjacent_uses(&symbols, TraversalDirection::Out)?
            .values()
        {
            records.extend_from_slice(uses.records());
        }
        let leaves = |record: &StoredOccurrence| {
            let owner = record.owner.as_ref();
            owner.is_some_and(|owner| symbols.contains(&owner.candidate.owner))
        };
        for uses in self
            .adjacent_uses(&symbols, TraversalDirection::In)?
            .values()
        {
            let reaching = uses.records().iter().filter(|record| !leaves(record));
            records.extend(reaching.cloned());
        }
        if self.has_candidate_choice(&symbols, &records)? {
            return Ok(None);
        }
        let view = self.index.symbol_view()?;
        let ends = records
            .iter()
            .flat_map(|record| {
                let owner = record.owner.iter().map(|owner| &owner.candidate.owner);
                owner.chain([&record.target.candidate.owner])
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            // The inventory holds no facts of a package's symbol.
            .filter(|end| !symbols.contains(*end) && view.established_identity(end).is_some())
            .cloned()
            .collect();
        Ok(Some(NamedFacts {
            symbols,
            ends,
            records,
        }))
    }

    /// Whether an address of `symbols` or `records` can stand for more than one candidate
    /// anywhere in the snapshot.
    fn has_candidate_choice(
        &self,
        symbols: &BTreeSet<SymbolAddress>,
        records: &[StoredOccurrence],
    ) -> Result<bool, RiftError> {
        let mut candidates = symbols
            .iter()
            .map(|symbol| (symbol, BTreeSet::new()))
            .collect::<BTreeMap<_, BTreeSet<OccurrenceCandidate>>>();
        for record in records {
            let owner = record.owner.iter().map(|owner| &owner.candidate);
            for candidate in owner.chain([&record.target.candidate]) {
                let held = candidates.entry(&candidate.owner).or_default();
                if !held.contains(candidate) {
                    held.insert(candidate.clone());
                }
            }
        }
        for (address, mut held) in candidates {
            let declared = symbol_contributions(self, address)?;
            held.extend(
                declared
                    .contributions()
                    .map(|row| OccurrenceCandidate::from(row.identity())),
            );
            let released = rift_provider::release_candidate(address)?;
            // Another use can name a file module at the address of a package's module.
            let module = address.path().declarations().is_empty();
            if module && declared.contributions().next().is_none() && held.contains(&released) {
                return Ok(true);
            }
            if self.external_target_owner(address).is_some() {
                held.insert(released);
            }
            if held.len() > 1 {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
