//! History edge composition and co-change tallies over captured contribution owners.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::dependencies::PackageContextEntry;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::{
    CO_CHANGE_COMMIT_DECLARATIONS_MAX, CO_CHANGE_SYMBOLS_MAX, HistoryCommit, HistoryEdge,
    SymbolFqdn,
};
use rift_protocol::revision::Revision;

/// The co-change edges a symbol history left out, counted per bound.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CoChangeTruncation {
    /// Listed commits that changed too many declarations to count toward any co-change
    /// edge.
    pub commits_past_bound: u64,
    /// Co-changed symbols past the most `co_changes` edges one history answers.
    pub symbols_past_bound: u64,
}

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
/// Each counted commit adds one to every other symbol it changed. A commit changing more
/// than [`CO_CHANGE_COMMIT_DECLARATIONS_MAX`] declarations counts toward none, so one
/// sweeping commit cannot tie the symbol to everything it touched; the answer keeps the
/// [`CO_CHANGE_SYMBOLS_MAX`] symbols sharing the most commits. Both cuts are counted in
/// the [`CoChangeTruncation`] the tally answers.
#[derive(Debug)]
pub struct CoChangeTally {
    symbol: SymbolFqdn,
    counts: BTreeMap<SymbolFqdn, u64>,
    commits_past_bound: u64,
}

impl CoChangeTally {
    /// An empty tally for `symbol`.
    #[must_use]
    pub const fn new(symbol: SymbolFqdn) -> Self {
        Self {
            symbol,
            counts: BTreeMap::new(),
            commits_past_bound: 0,
        }
    }

    /// Counts each captured partner once per commit, excluding sweeping commits.
    pub fn count_commit(&mut self, changed: &[SymbolFqdn]) {
        let changed = changed.iter().collect::<BTreeSet<_>>();
        if changed.len() > CO_CHANGE_COMMIT_DECLARATIONS_MAX {
            self.commits_past_bound = self.commits_past_bound.saturating_add(1);
            return;
        }
        for partner in changed
            .into_iter()
            .filter(|partner| **partner != self.symbol)
        {
            let count = self.counts.entry(partner.clone()).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// The `co_changes` edges, most shared commits first and then by symbol, and what the
    /// bounds left out; the truncation is `None` when they left out nothing.
    #[must_use]
    pub fn into_edges(self) -> (Vec<HistoryEdge>, Option<CoChangeTruncation>) {
        let mut ranked: Vec<(SymbolFqdn, u64)> = self.counts.into_iter().collect();
        ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        let symbols_past_bound = ranked.len().saturating_sub(CO_CHANGE_SYMBOLS_MAX);
        ranked.truncate(CO_CHANGE_SYMBOLS_MAX);
        let edges = ranked
            .into_iter()
            .map(|(symbol, commits)| HistoryEdge::CoChanges { symbol, commits })
            .collect();
        let truncation = CoChangeTruncation {
            commits_past_bound: self.commits_past_bound,
            symbols_past_bound: u64::try_from(symbols_past_bound).unwrap_or(u64::MAX),
        };
        let truncated = truncation != CoChangeTruncation::default();
        (edges, truncated.then_some(truncation))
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
