//! History edge composition and co-change tallies over captured contribution owners.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::dependencies::PackageContextEntry;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::{HistoryCommit, HistoryEdge, SymbolAddress};
use rift_protocol::revision::Revision;

/// The commit a commit edge names; `None` for a `co_changes` or release edge.
#[must_use]
pub const fn edge_commit(edge: &HistoryEdge) -> Option<&HistoryCommit> {
    match edge {
        HistoryEdge::IntroducedIn { commit }
        | HistoryEdge::ChangedIn { commit, .. }
        | HistoryEdge::RemovedIn { commit }
        | HistoryEdge::RenamedFrom { commit, .. } => Some(commit),
        HistoryEdge::CoChanges { .. }
        | HistoryEdge::IntroducedInRelease { .. }
        | HistoryEdge::ChangedInRelease { .. }
        | HistoryEdge::RemovedInRelease { .. } => None,
    }
}

/// The `co_changes` edges of one symbol, counted commit by commit.
///
/// Each commit counts every captured partner once.
#[derive(Debug)]
pub struct CoChangeTally {
    symbol: SymbolAddress,
    counts: BTreeMap<SymbolAddress, u64>,
}

impl CoChangeTally {
    /// An empty tally for `symbol`.
    #[must_use]
    pub const fn new(symbol: SymbolAddress) -> Self {
        Self {
            symbol,
            counts: BTreeMap::new(),
        }
    }

    /// Counts each captured partner once per commit.
    pub fn count_commit(&mut self, changed: &[SymbolAddress]) {
        let changed = changed.iter().collect::<BTreeSet<_>>();
        for partner in changed
            .into_iter()
            .filter(|partner| **partner != self.symbol)
        {
            let count = self.counts.entry(partner.clone()).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// Every partner, ordered by shared commit count and then symbol.
    #[must_use]
    pub fn into_edges(self) -> Vec<HistoryEdge> {
        let mut ranked: Vec<(SymbolAddress, u64)> = self.counts.into_iter().collect();
        ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        ranked
            .into_iter()
            .map(|(symbol, commits)| HistoryEdge::CoChanges { symbol, commits })
            .collect()
    }
}

/// One `uses` edge: the served workspace revision builds against one package release.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevisionUse {
    /// The served workspace revision.
    pub workspace: Revision,
    /// The package release it uses, as `rift://revision/<authority>/<name>@<version>`.
    pub release: Revision,
}

/// The `uses` edges of the `workspace` revision: one per exact package release its
/// dependency context `packages` pins, in release order, each release once. An entry
/// naming no registry or no exact version, or a version its ecosystem does not spell
/// canonically, pins no release and answers no edge.
#[must_use]
pub fn revision_uses(workspace: &Revision, packages: &[PackageContextEntry]) -> Vec<RevisionUse> {
    let releases: BTreeMap<String, Revision> = packages
        .iter()
        .filter_map(pinned_release)
        .map(|release| (release.to_string(), release))
        .collect();
    releases
        .into_values()
        .map(|release| RevisionUse {
            workspace: workspace.clone(),
            release,
        })
        .collect()
}

/// The release one dependency context entry pins, when it pins one exactly.
fn pinned_release(entry: &PackageContextEntry) -> Option<Revision> {
    let owner = SymbolNamespace::Package {
        manager: entry.manager.clone(),
        registry: entry.registry.clone()?,
        name: entry.name.clone(),
    };
    let release = Revision::release(&owner, entry.version.as_deref()?).ok()?;
    let spelled = Revision::parse(&release.to_string()).ok()?;
    (spelled == release).then_some(release)
}

#[cfg(test)]
mod tests;
