//! The uses and declarations one read of a few symbols needs, found through the
//! publication's directories instead of a pass over the workspace.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::StaticUse;
use rift_core::{ContributionReference, DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::SymbolAddress,
    index::StoredEdge,
    read::{EdgeKind, EdgeProvider, Language},
    symbol_read::SymbolUnavailableReason,
};
use rift_provider::{CandidateContribution, NormalizedEdge, NormalizedTarget};
use rift_syntax::ShippedLanguage;

use super::{
    Coordinate, OccurrenceMembers, PublicationEnd, Use, local_coordinate, look, span_coordinate,
};

#[cfg(test)]
thread_local! {
    /// Uses this thread bound to members, and contributions it read for them.
    pub(super) static BOUND: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Files and addresses whose declarations a set of uses binds through.
#[derive(Debug, Default)]
struct Wanted {
    units: BTreeSet<SourceUnitId>,
    addresses: BTreeSet<SymbolAddress>,
    /// Targets named without a source: the files that declare them are wanted too, because
    /// a declaration inside a callable is reached through that callable.
    targets: BTreeSet<SymbolAddress>,
}

/// The members of one language read so far. A file is read whole and an address with every
/// declaration of it, so a use whose file, owner and target are read binds as it does
/// through the members of the whole workspace.
pub(super) struct ReachedMembers<'index> {
    index: &'index crate::WorkspaceIndex,
    context: &'index LocalContext,
    language: ShippedLanguage,
    name: String,
    /// Whether a local declaration is the target of its own uses, where a candidate read
    /// reaches it through its callable.
    locals_reached: bool,
    /// Whether nobody waits for the read any more.
    cancelled: &'index (dyn Fn() -> bool + Sync),
    members: OccurrenceMembers,
    units: BTreeSet<SourceUnitId>,
    addresses: BTreeSet<SymbolAddress>,
}

impl<'index> ReachedMembers<'index> {
    pub(super) fn new(
        index: &'index crate::WorkspaceIndex,
        language: &Language,
        context: &'index LocalContext,
        locals_reached: bool,
    ) -> Result<Self, SymbolUnavailableReason> {
        Ok(Self {
            index,
            context,
            language: ShippedLanguage::of(language)
                .ok_or(SymbolUnavailableReason::NoResultsFound)?,
            name: language.name.clone(),
            locals_reached,
            cancelled: &|| false,
            members: OccurrenceMembers::empty(),
            units: BTreeSet::new(),
            addresses: BTreeSet::new(),
        })
    }

    /// The same members, for a read that stops once `cancelled` holds.
    pub(super) fn cancelled_by(mut self, cancelled: &'index (dyn Fn() -> bool + Sync)) -> Self {
        self.cancelled = cancelled;
        self
    }

    pub(super) const fn members(&self) -> &OccurrenceMembers {
        &self.members
    }

    /// Reads the wanted declarations that are not read yet.
    fn read(&mut self, wanted: Wanted) -> Result<(), SymbolUnavailableReason> {
        let Wanted {
            units,
            mut addresses,
            targets,
        } = wanted;
        addresses.extend(targets.iter().cloned());
        self.read_addresses(addresses)?;
        let declaring = targets
            .iter()
            .flat_map(|target| self.members.owned_by(target))
            .map(|position| self.members.coordinates[*position].0.clone())
            .collect::<BTreeSet<_>>();
        let mut declared = BTreeSet::new();
        for unit in units.into_iter().chain(declaring) {
            if !self.units.contains(&unit) {
                declared.extend(self.index.unit_addresses(self.language, &unit));
                self.units.insert(unit);
            }
        }
        self.read_addresses(declared)?;
        self.members.link();
        if self.locals_reached {
            self.members.locals.clear();
        }
        Ok(())
    }

    fn read_addresses(
        &mut self,
        mut addresses: BTreeSet<SymbolAddress>,
    ) -> Result<(), SymbolUnavailableReason> {
        addresses.retain(|address| !self.addresses.contains(address));
        if addresses.is_empty() {
            return Ok(());
        }
        let modules = self
            .index
            .named_modules(&self.name, &addresses)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(self.context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let declared = self
            .index
            .declared_candidates(self.language, addresses.clone())
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(self.context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        #[cfg(test)]
        BOUND.with(|bound| {
            let (uses, read) = bound.get();
            bound.set((uses, read + declared.contributions().count()));
        });
        self.members.admit(declared.contributions(), true)?;
        self.members.admit(modules.contributions(), false)?;
        self.addresses.extend(addresses);
        Ok(())
    }

    fn bind(
        &self,
        row: &CapturedRow<'_>,
        syntax: &ProviderId,
    ) -> Result<Option<Use>, SymbolUnavailableReason> {
        #[cfg(test)]
        BOUND.with(|bound| {
            let (uses, read) = bound.get();
            bound.set((uses + 1, read));
        });
        match row {
            CapturedRow::Static(row, repeat) => {
                let mut found = self.members.static_use(row, self.context)?;
                if *repeat > 0 {
                    found.key = format!("{}#{repeat}", found.key);
                }
                Ok(Some(found))
            }
            CapturedRow::Edge(edge, _) => self.members.edge_use(edge, syntax, self.context),
        }
    }
}

/// One captured row of a file: a static use with how many equal expansions precede it, or a
/// located contribution edge.
enum CapturedRow<'index> {
    Static(StaticUse<'index>, usize),
    Edge(&'index NormalizedEdge, &'index DeclarationBinding),
}

impl CapturedRow<'_> {
    const fn unit(&self) -> &SourceUnitId {
        match self {
            Self::Static(row, _) => row.source.unit(),
            Self::Edge(_, occurrence) => occurrence.unit(),
        }
    }

    /// The key [`OccurrenceMembers::static_use`] and [`OccurrenceMembers::edge_use`] give.
    fn key(&self) -> String {
        match self {
            Self::Static(row, repeat) => {
                let (start, end) = key_range(row);
                if *repeat > 0 {
                    format!("{start}-{end}#{repeat}")
                } else {
                    format!("{start}-{end}")
                }
            }
            Self::Edge(_, occurrence) => {
                format!(
                    "{}-{}",
                    occurrence.range().start(),
                    occurrence.range().end()
                )
            }
        }
    }
}

fn key_range(row: &StaticUse<'_>) -> (u64, u64) {
    row.callee.map_or_else(
        || (row.source.range().start(), row.source.range().end()),
        |callee| (callee.start, callee.end),
    )
}

/// What decides, before any declaration is read, whether a use can leave or reach the
/// selected contributions. It never leaves out a use that does.
pub(super) struct Reach {
    outgoing: bool,
    incoming: bool,
    spans: BTreeMap<SourceUnitId, Vec<(u64, u64)>>,
    owners: BTreeSet<SymbolAddress>,
    sources: BTreeSet<ContributionReference>,
    /// Addresses and contributions a use can name to reach the selection: its own, and
    /// those declared inside a selected callable.
    names: BTreeSet<SymbolAddress>,
    contributions: BTreeSet<ContributionReference>,
}

impl Reach {
    /// The reach of `selected`, read into `members`, and of the `named` addresses.
    pub(super) fn new<'a>(
        members: &mut ReachedMembers<'_>,
        selected: impl Iterator<Item = &'a CandidateContribution>,
        named: impl IntoIterator<Item = SymbolAddress>,
        (outgoing, incoming): (bool, bool),
    ) -> Result<Self, SymbolUnavailableReason> {
        let mut reach = Self {
            outgoing,
            incoming,
            spans: BTreeMap::new(),
            owners: BTreeSet::new(),
            sources: BTreeSet::new(),
            names: named.into_iter().collect(),
            contributions: BTreeSet::new(),
        };
        for contribution in selected {
            if let Some((unit, start, end)) = local_coordinate(&contribution.source().uri)? {
                reach.spans.entry(unit).or_default().push((start, end));
            }
            reach.owners.insert(contribution.identity().owner().clone());
            reach.sources.insert(contribution.member().clone());
        }
        members.read(Wanted {
            units: reach.spans.keys().cloned().collect(),
            addresses: reach.owners.clone(),
            targets: BTreeSet::new(),
        })?;
        reach.names.extend(reach.owners.iter().cloned());
        reach.contributions.clone_from(&reach.sources);
        let read = &members.members;
        for (position, coordinate) in read.coordinates.iter().enumerate() {
            let inside = read
                .locals
                .get(coordinate)
                .is_some_and(|(unit, start, end)| {
                    reach
                        .spans
                        .get(unit)
                        .is_some_and(|spans| spans.contains(&(*start, *end)))
                });
            if inside {
                let contribution = &read.contributions[position];
                reach.names.insert(contribution.identity().owner().clone());
                reach.contributions.insert(contribution.member().clone());
            }
        }
        Ok(reach)
    }

    fn encloses(&self, binding: &DeclarationBinding) -> bool {
        self.spans.get(binding.unit()).is_some_and(|spans| {
            spans.iter().any(|(start, end)| {
                *start <= binding.range().start() && binding.range().end() <= *end
            })
        })
    }

    fn reaches(&self, target: &NormalizedTarget, source: Option<&DeclarationBinding>) -> bool {
        if !self.incoming {
            return false;
        }
        if let Some(source) = source.filter(|source| rift_analysis::in_project(source)) {
            return self.encloses(source);
        }
        match target {
            NormalizedTarget::Symbol(symbol) => self.names.contains(symbol),
            NormalizedTarget::Contribution(reference) => self.contributions.contains(reference),
        }
    }

    fn takes(&self, row: &CapturedRow<'_>) -> bool {
        match row {
            CapturedRow::Static(row, _) => {
                let leaves = self.outgoing
                    && row.owner.map_or_else(
                        || self.encloses(row.source),
                        |owner| self.owners.contains(owner),
                    );
                leaves || self.reaches(&row.target, row.target_source)
            }
            CapturedRow::Edge(edge, _) => {
                self.outgoing && self.sources.contains(edge.source().reference())
                    || self.reaches(edge.target(), edge.target_source())
            }
        }
    }

    /// The files that can hold a use this reach takes.
    pub(super) fn units(&self, index: &crate::WorkspaceIndex) -> BTreeSet<SourceUnitId> {
        index.units_of_uses(&|directory, units| {
            if self.outgoing {
                units.extend(self.spans.keys().cloned());
                for owner in &self.owners {
                    units.extend(directory.owned_by(owner).cloned());
                }
                for source in &self.sources {
                    units.extend(directory.supplied_by(source).cloned());
                }
            }
            if self.incoming {
                for unit in self.spans.keys() {
                    units.extend(directory.reaching(unit).cloned());
                }
                for name in &self.names {
                    units.extend(directory.naming(name).cloned());
                }
                for reference in &self.contributions {
                    units.extend(directory.naming_contribution(reference).cloned());
                }
            }
        })
    }
}

/// The captured rows of the files a reach names, and which of them are bound already.
pub(super) struct ReachedUses<'index> {
    rows: Vec<(CapturedRow<'index>, bool)>,
    syntax: ProviderId,
}

impl<'index> ReachedUses<'index> {
    /// Reads the rows of the files in `units`, which [`Reach::units`] named.
    pub(super) fn read(
        index: &'index crate::WorkspaceIndex,
        units: &'index BTreeSet<SourceUnitId>,
        syntax: ProviderId,
    ) -> Self {
        let mut rows = Vec::new();
        for unit in units {
            let mut repeats = BTreeMap::<(u64, u64, (u64, u64), EdgeKind), usize>::new();
            for row in index.unit_static_uses(unit) {
                let range = row.source.range();
                let repeat = repeats
                    .entry((range.start(), range.end(), key_range(&row), row.kind))
                    .or_default();
                rows.push((CapturedRow::Static(row, *repeat), false));
                *repeat += 1;
            }
            rows.extend(
                index
                    .unit_edges(unit)
                    .filter_map(|edge| Some((CapturedRow::Edge(edge, edge.occurrence()?), false))),
            );
        }
        Self { rows, syntax }
    }

    pub(super) const fn syntax(&self) -> &ProviderId {
        &self.syntax
    }

    /// Binds the rows `reach` takes.
    pub(super) fn taken(
        &mut self,
        reach: &Reach,
        members: &mut ReachedMembers<'_>,
    ) -> Result<Vec<Use>, PublicationEnd> {
        self.bind(members, |row| reach.takes(row))
    }

    /// Binds the rows not bound yet at one of the `reached` places, by file and key.
    pub(super) fn competing(
        &mut self,
        reached: &BTreeMap<SourceUnitId, BTreeSet<String>>,
        members: &mut ReachedMembers<'_>,
    ) -> Result<Vec<Use>, PublicationEnd> {
        self.bind(members, |row| {
            reached
                .get(row.unit())
                .is_some_and(|keys| keys.contains(&row.key()))
        })
    }

    fn bind(
        &mut self,
        members: &mut ReachedMembers<'_>,
        takes: impl Fn(&CapturedRow<'_>) -> bool,
    ) -> Result<Vec<Use>, PublicationEnd> {
        let mut positions = Vec::new();
        let mut wanted = Wanted::default();
        for (position, (row, bound)) in self.rows.iter_mut().enumerate() {
            look(position, members.cancelled)?;
            if *bound || !takes(row) {
                continue;
            }
            *bound = true;
            positions.push(position);
            let (target, source) = match row {
                CapturedRow::Static(row, _) => {
                    match row.owner {
                        Some(owner) => {
                            wanted.addresses.insert(owner.clone());
                        }
                        None => {
                            wanted.units.insert(row.source.unit().clone());
                        }
                    }
                    (&row.target, row.target_source)
                }
                CapturedRow::Edge(edge, _) => {
                    wanted.addresses.extend(
                        members
                            .index
                            .contribution_addresses(edge.source().reference()),
                    );
                    (edge.target(), edge.target_source())
                }
            };
            match (source, target) {
                (Some(source), _) => {
                    wanted.units.insert(source.unit().clone());
                }
                (None, NormalizedTarget::Symbol(symbol)) => {
                    wanted.targets.insert(symbol.clone());
                }
                (None, NormalizedTarget::Contribution(reference)) => {
                    wanted
                        .targets
                        .extend(members.index.contribution_addresses(reference));
                }
            }
        }
        members.read(wanted)?;
        let mut uses = Vec::with_capacity(positions.len());
        for (bound, position) in positions.into_iter().enumerate() {
            look(bound, members.cancelled)?;
            uses.extend(members.bind(&self.rows[position].0, &self.syntax)?);
        }
        Ok(uses)
    }
}

/// Binds the engine and server `claims` through the declarations they name.
pub(super) fn claimed_uses(
    claims: &[StoredEdge],
    members: &mut ReachedMembers<'_>,
) -> Result<Vec<Use>, SymbolUnavailableReason> {
    let claims = claims
        .iter()
        .filter(|row| row.provider != EdgeProvider::Static)
        .collect::<Vec<_>>();
    let mut wanted = Wanted::default();
    let unit = |span: &rift_protocol::read::SourceUnitSpan| -> Option<Coordinate> {
        span_coordinate(span, members.context)
    };
    for row in &claims {
        let spans = [row.occurrence.as_ref(), row.target_source.as_ref()];
        wanted
            .units
            .extend(spans.into_iter().flatten().filter_map(unit).map(|at| at.0));
        wanted.addresses.insert(row.from.clone());
        wanted.targets.insert(row.to.clone());
    }
    members.read(wanted)?;
    let mut uses = Vec::new();
    for row in claims {
        uses.extend(members.members.claim_use(row, members.context)?);
    }
    Ok(uses)
}
