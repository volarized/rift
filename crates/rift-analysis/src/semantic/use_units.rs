//! The files that state the uses of a declaration, an address or an owner.

use std::collections::BTreeMap;

use rift_core::{ContributionReference, DeclarationBinding, SourceUnitId};
use rift_protocol::identity::SymbolAddress;
use rift_provider::{NormalizedEdge, NormalizedTarget};

use super::StaticUse;

/// Positions in [`UseUnits::units`] by key, each list ascending without repeats.
type Units<K> = BTreeMap<K, Vec<usize>>;

/// Directory of one immutable publication: which files hold a use that reaches a project
/// file, names a target without a project file, or names its owner. A read of one symbol
/// takes the uses of these files and leaves every other file unread.
#[derive(Debug, Default)]
pub struct UseUnits {
    /// Each file that states a use, held once: the directories name it by position.
    units: Vec<SourceUnitId>,
    reaching: Units<SourceUnitId>,
    symbols: Units<SymbolAddress>,
    contributions: Units<ContributionReference>,
    owners: Units<SymbolAddress>,
    sources: Units<ContributionReference>,
}

/// Whether `binding` lies in a file of the project.
#[must_use]
pub fn in_project(binding: &DeclarationBinding) -> bool {
    binding.unit().resolver().as_str() == "project"
}

fn hold<K: Ord + Clone>(units: &mut Units<K>, key: &K, unit: usize) {
    match units.get_mut(key) {
        Some(held) => {
            if held.last() != Some(&unit) {
                held.push(unit);
            }
        }
        None => {
            units.insert(key.clone(), vec![unit]);
        }
    }
}

/// Orders each list and drops its repeats: a file states uses in several resolution batches.
fn settle<K>(units: &mut Units<K>) {
    for held in units.values_mut() {
        held.sort_unstable();
        held.dedup();
        held.shrink_to_fit();
    }
}

impl UseUnits {
    pub(super) fn of<'a>(
        uses: impl Iterator<Item = StaticUse<'a>>,
        edges: impl Iterator<Item = &'a NormalizedEdge>,
    ) -> Self {
        let mut directory = Self::default();
        let mut positions = BTreeMap::<&'a SourceUnitId, usize>::new();
        for row in uses {
            let unit = directory.position(&mut positions, row.source.unit());
            directory.place(&row.target, row.target_source, unit);
            if let Some(owner) = row.owner {
                hold(&mut directory.owners, owner, unit);
            }
        }
        for edge in edges {
            if let (Some(occurrence), Some(_)) = (edge.occurrence(), edge.derivation()) {
                let unit = directory.position(&mut positions, occurrence.unit());
                directory.place(edge.target(), edge.target_source(), unit);
                hold(&mut directory.sources, edge.source().reference(), unit);
            }
        }
        directory.units.shrink_to_fit();
        settle(&mut directory.reaching);
        settle(&mut directory.symbols);
        settle(&mut directory.contributions);
        settle(&mut directory.owners);
        settle(&mut directory.sources);
        directory
    }

    fn position<'a>(
        &mut self,
        positions: &mut BTreeMap<&'a SourceUnitId, usize>,
        unit: &'a SourceUnitId,
    ) -> usize {
        *positions.entry(unit).or_insert_with(|| {
            self.units.push(unit.clone());
            self.units.len() - 1
        })
    }

    fn place(
        &mut self,
        target: &NormalizedTarget,
        source: Option<&DeclarationBinding>,
        unit: usize,
    ) {
        if let Some(source) = source.filter(|source| in_project(source)) {
            hold(&mut self.reaching, source.unit(), unit);
            return;
        }
        match target {
            NormalizedTarget::Symbol(symbol) => hold(&mut self.symbols, symbol, unit),
            NormalizedTarget::Contribution(reference) => {
                hold(&mut self.contributions, reference, unit);
            }
        }
    }

    fn files<'units, K: Ord>(
        &'units self,
        directory: &'units Units<K>,
        key: &K,
    ) -> impl Iterator<Item = &'units SourceUnitId> + use<'units, K> {
        directory
            .get(key)
            .into_iter()
            .flatten()
            .map(move |position| &self.units[*position])
    }

    /// Files with a use whose target lies in the project file `unit`.
    pub fn reaching(&self, unit: &SourceUnitId) -> impl Iterator<Item = &SourceUnitId> {
        self.files(&self.reaching, unit)
    }

    /// Files with a use that names `target` and no project file that declares it.
    pub fn naming(&self, target: &SymbolAddress) -> impl Iterator<Item = &SourceUnitId> {
        self.files(&self.symbols, target)
    }

    /// Files with a use that names the provider-local `target` and no project file.
    pub fn naming_contribution(
        &self,
        target: &ContributionReference,
    ) -> impl Iterator<Item = &SourceUnitId> {
        self.files(&self.contributions, target)
    }

    /// Files with a use that names `owner` as its owner.
    pub fn owned_by(&self, owner: &SymbolAddress) -> impl Iterator<Item = &SourceUnitId> {
        self.files(&self.owners, owner)
    }

    /// Files with a located contribution edge that `source` supplies.
    pub fn supplied_by(
        &self,
        source: &ContributionReference,
    ) -> impl Iterator<Item = &SourceUnitId> {
        self.files(&self.sources, source)
    }

    /// Every file a directory can name.
    #[cfg(test)]
    pub(super) fn stating(&self) -> &[SourceUnitId] {
        &self.units
    }

    /// Bytes the directories hold, their shared strings left out.
    pub(super) fn retained_bytes(&self) -> usize {
        fn bytes<K>(units: &Units<K>) -> usize {
            units.values().fold(
                rift_protocol::btree_material_bytes::<K, Vec<usize>>(units.len()),
                |bytes, held| {
                    bytes.saturating_add(
                        held.capacity().saturating_mul(std::mem::size_of::<usize>()),
                    )
                },
            )
        }
        self.units
            .capacity()
            .saturating_mul(std::mem::size_of::<SourceUnitId>())
            .saturating_add(bytes(&self.reaching))
            .saturating_add(bytes(&self.symbols))
            .saturating_add(bytes(&self.contributions))
            .saturating_add(bytes(&self.owners))
            .saturating_add(bytes(&self.sources))
    }
}
