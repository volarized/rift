//! The uses and declarations one read of a few symbols needs, found through the
//! publication's directories instead of a pass over the workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use rift_analysis::StaticUse;
use rift_core::{ContributionReference, DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::SymbolAddress,
    index::StoredEdge,
    read::{EdgeKind, EdgeProvider, Language, TextRange},
    symbol_read::SymbolUnavailableReason,
};
use rift_provider::{CandidateContribution, NormalizedEdge, NormalizedTarget};
use rift_syntax::ShippedLanguage;

use super::{
    Coordinate, OccurrenceMembers, PublicationEnd, USES_PER_LOOK, Use, local_coordinate, look,
    span_coordinate,
};

#[cfg(test)]
thread_local! {
    /// Uses this thread bound to members, and contributions it read for them.
    pub(super) static BOUND: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// Static uses this thread held for a read.
    pub(super) static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Files and addresses whose declarations a set of uses binds through.
#[derive(Debug, Default)]
struct Wanted {
    units: BTreeSet<SourceUnitId>,
    addresses: BTreeSet<SymbolAddress>,
}

/// Places of uses by file: the callee of a call, the expression of any other use.
type Places = BTreeMap<SourceUnitId, BTreeSet<(u64, u64)>>;

/// The members of one language read so far. A file is read whole and an address with every
/// declaration of it, so a use whose file, owner and target are read binds as it does
/// through the members of the whole workspace.
pub(super) struct ReachedMembers<'index> {
    index: &'index crate::WorkspaceIndex,
    context: &'index LocalContext,
    language: ShippedLanguage,
    name: String,
    /// Whether nobody waits for the read any more.
    cancelled: &'index (dyn Fn() -> bool + Sync),
    /// When the read stops binding further uses.
    ends_at: Option<Instant>,
    members: OccurrenceMembers,
    units: BTreeSet<SourceUnitId>,
    addresses: BTreeSet<SymbolAddress>,
}

impl<'index> ReachedMembers<'index> {
    pub(super) fn new(
        index: &'index crate::WorkspaceIndex,
        language: &Language,
        context: &'index LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        Ok(Self {
            index,
            context,
            language: ShippedLanguage::of(language)
                .ok_or(SymbolUnavailableReason::NoResultsFound)?,
            name: language.name.clone(),
            cancelled: &|| false,
            ends_at: None,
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

    /// The same members, for a read that ends at `ends_at`.
    pub(super) const fn ending_at(mut self, ends_at: Option<Instant>) -> Self {
        self.ends_at = ends_at;
        self
    }

    /// Ends the read at every [`USES_PER_LOOK`]th use once it is cancelled, or with
    /// [`SymbolUnavailableReason::ResultBound`] once its time is over. The first uses are
    /// bound at any time.
    fn look(&self, position: usize) -> Result<(), PublicationEnd> {
        look(position, self.cancelled)?;
        if position > 0 && position.is_multiple_of(USES_PER_LOOK) {
            within(self.ends_at)?;
        }
        Ok(())
    }

    pub(super) const fn members(&self) -> &OccurrenceMembers {
        &self.members
    }

    /// Reads every declaration of `address`.
    pub(super) fn read_address(
        &mut self,
        address: &SymbolAddress,
    ) -> Result<(), SymbolUnavailableReason> {
        if self.addresses.contains(address) {
            return Ok(());
        }
        self.read(Wanted {
            addresses: BTreeSet::from([address.clone()]),
            ..Wanted::default()
        })
    }

    /// Reads every declaration of the file `unit`.
    pub(super) fn read_unit(&mut self, unit: &SourceUnitId) -> Result<(), SymbolUnavailableReason> {
        if self.units.contains(unit) {
            return Ok(());
        }
        self.read(Wanted {
            units: BTreeSet::from([unit.clone()]),
            ..Wanted::default()
        })
    }

    /// Reads the wanted declarations that are not read yet.
    fn read(&mut self, wanted: Wanted) -> Result<(), SymbolUnavailableReason> {
        let Wanted { units, addresses } = wanted;
        self.read_addresses(addresses)?;
        let unread = units
            .into_iter()
            .filter(|unit| !self.units.contains(unit))
            .collect::<Vec<_>>();
        if !unread.is_empty() {
            let (addresses, declared) = self
                .index
                .unit_candidates(self.language, &unread, &self.addresses)
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
            self.admit(addresses, declared)?;
        }
        // Only a file read whole is asked which declaration holds a place, and no later read
        // adds a declaration to it.
        for unit in unread {
            self.members.link(&unit);
            self.units.insert(unit);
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
        let declared = self
            .index
            .declared_candidates(self.language, addresses.clone())
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        self.admit(addresses, declared)
    }

    fn admit(
        &mut self,
        addresses: BTreeSet<SymbolAddress>,
        declared: rift_provider::SymbolCandidateCatalog,
    ) -> Result<(), SymbolUnavailableReason> {
        let modules = self
            .index
            .named_modules(&self.name, &addresses)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(self.context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let declared = declared
            .in_local_context(self.context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        #[cfg(test)]
        BOUND.with(|bound| {
            let (uses, read) = bound.get();
            bound.set((uses, read + declared.contributions().count()));
        });
        self.members.admit(
            declared.into_contributions(),
            super::MemberRole::Declaration,
        )?;
        self.members
            .admit_modules(self.index, modules.into_contributions())?;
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
                let mut found = self.members.static_use(row, self.context, self.index)?;
                if *repeat > 0 {
                    found.key = format!("{}#{repeat}", found.key);
                }
                Ok(Some(found))
            }
            CapturedRow::Edge(edge, _) => {
                self.members
                    .edge_use(edge, syntax, self.context, self.index)
            }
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

    /// Where the row stands in its file, as its key names it.
    fn place(&self) -> (u64, u64) {
        match self {
            Self::Static(row, _) => key_range(row),
            Self::Edge(_, occurrence) => (occurrence.range().start(), occurrence.range().end()),
        }
    }

    /// The key [`OccurrenceMembers::static_use`] and [`OccurrenceMembers::edge_use`] give.
    fn key(&self, index: &crate::WorkspaceIndex) -> String {
        let (start, end) = self.place();
        let TextRange { start, end } =
            super::original_range(index, self.unit(), TextRange { start, end });
        match self {
            Self::Static(_, repeat) if *repeat > 0 => format!("{start}-{end}#{repeat}"),
            _ => format!("{start}-{end}"),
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
    /// The selected contributions, which a use can name to reach the selection.
    sources: BTreeSet<ContributionReference>,
    /// Addresses a use can name to reach the selection.
    names: BTreeSet<SymbolAddress>,
}

impl Reach {
    /// The reach of `selected`, read into `members`, and of the other `addresses`, which can
    /// own uses that no declaration holds, as a file module does.
    pub(super) fn new<'a>(
        members: &mut ReachedMembers<'_>,
        selected: impl Iterator<Item = &'a CandidateContribution>,
        addresses: impl IntoIterator<Item = SymbolAddress>,
        (outgoing, incoming): (bool, bool),
    ) -> Result<Self, SymbolUnavailableReason> {
        let names = addresses.into_iter().collect::<BTreeSet<_>>();
        let mut reach = Self {
            outgoing,
            incoming,
            spans: BTreeMap::new(),
            owners: if outgoing {
                names.clone()
            } else {
                BTreeSet::new()
            },
            sources: BTreeSet::new(),
            names,
        };
        for contribution in selected {
            if let Some((unit, start, end)) = local_coordinate(&contribution.source().uri)? {
                let span = decoded_place(members.index, &unit, start, end)?;
                reach.spans.entry(unit).or_default().push(span);
            }
            reach.owners.insert(contribution.identity().owner().clone());
            reach.sources.insert(contribution.member().clone());
        }
        members.read(Wanted {
            units: reach.spans.keys().cloned().collect(),
            addresses: reach.owners.clone(),
        })?;
        reach.names.extend(reach.owners.iter().cloned());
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
            NormalizedTarget::Contribution(reference) => self.sources.contains(reference),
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
                for reference in &self.sources {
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
    /// Reserves each input row before retaining it for a flow.
    pub(super) fn read_for_flow(
        index: &'index crate::WorkspaceIndex,
        units: &'index BTreeSet<SourceUnitId>,
        syntax: ProviderId,
        budget: &rift_provider::traversal::FlowBudget,
    ) -> Result<Self, SymbolUnavailableReason> {
        let mut read = Self {
            rows: Vec::new(),
            syntax,
        };
        for unit in units {
            let mut refused = false;
            let mut reserve = || {
                let allowed = budget
                    .charge(std::mem::size_of::<CapturedRow<'_>>() + std::mem::size_of::<Use>())
                    .is_ok();
                refused |= !allowed;
                allowed
            };
            let edges = index
                .unit_edges(unit)
                .filter_map(|edge| Some(CapturedRow::Edge(edge, edge.occurrence()?)))
                .take_while(|_| reserve())
                .collect::<Vec<_>>();
            read.hold(
                index.unit_static_uses(unit).take_while(|_| reserve()),
                edges,
            );
            if refused {
                return Err(SymbolUnavailableReason::ResultBound);
            }
        }
        Ok(read)
    }

    /// Reads the rows of the files in `units`, which [`Reach::units`] named.
    pub(super) fn read(
        index: &'index crate::WorkspaceIndex,
        units: &'index BTreeSet<SourceUnitId>,
        syntax: ProviderId,
    ) -> Self {
        let mut read = Self {
            rows: Vec::new(),
            syntax,
        };
        for unit in units {
            read.hold(index.unit_static_uses(unit), located_edges(index, unit));
        }
        read
    }

    /// Reads the rows of the files in `units`, which [`Reach::units`] named, that stand where
    /// `reach` takes a use, or at one of the `claimed` places. [`Self::taken`] binds the uses
    /// of [`Self::read`], and [`Self::competing`] finds every row beside them: a place keeps
    /// all its rows, with the numbers of its repeats. The other uses of a file, which can be
    /// thousands, are looked at once and not held.
    pub(super) fn read_reached(
        index: &'index crate::WorkspaceIndex,
        units: &'index BTreeSet<SourceUnitId>,
        syntax: ProviderId,
        reach: &Reach,
        claimed: &Places,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, PublicationEnd> {
        let mut read = Self {
            rows: Vec::new(),
            syntax,
        };
        for unit in units {
            look(0, cancelled)?;
            let edges = located_edges(index, unit);
            let mut places = claimed.get(unit).cloned().unwrap_or_default();
            places.extend(
                edges
                    .iter()
                    .filter(|row| reach.takes(row))
                    .map(CapturedRow::place),
            );
            places.extend(
                index
                    .unit_stated_uses(unit)
                    .take_while(|_| !cancelled())
                    .map(|row| CapturedRow::Static(row, 0))
                    .filter(|row| reach.takes(row))
                    .map(|row| row.place()),
            );
            if places.is_empty() {
                read.hold(std::iter::empty(), edges);
                continue;
            }
            // Calls of one callee can have several expression ranges, and repeats are dropped
            // by the latter.
            let ranges = index
                .unit_stated_uses(unit)
                .take_while(|_| !cancelled())
                .filter(|row| places.contains(&key_range(row)))
                .map(|row| (row.source.range().start(), row.source.range().end()))
                .collect();
            read.hold(
                index
                    .unit_static_uses_at(unit, ranges)
                    .take_while(|_| !cancelled()),
                edges,
            );
        }
        look(0, cancelled)?;
        Ok(read)
    }

    /// Holds the `uses` of one file, each with how many equal expansions precede it, and its
    /// located `edges`.
    fn hold(
        &mut self,
        uses: impl Iterator<Item = StaticUse<'index>>,
        edges: Vec<CapturedRow<'index>>,
    ) {
        let mut repeats = BTreeMap::<(u64, u64, (u64, u64), EdgeKind), usize>::new();
        for row in uses {
            let range = row.source.range();
            let repeat = repeats
                .entry((range.start(), range.end(), key_range(&row), row.kind))
                .or_default();
            self.rows.push((CapturedRow::Static(row, *repeat), false));
            *repeat += 1;
            #[cfg(test)]
            HELD.with(|held| held.set(held.get() + 1));
        }
        self.rows.extend(edges.into_iter().map(|row| (row, false)));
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

    /// Binds every row.
    pub(super) fn every(
        &mut self,
        members: &mut ReachedMembers<'_>,
    ) -> Result<Vec<Use>, PublicationEnd> {
        self.bind(members, |_| true)
    }

    /// Binds the rows not bound yet at one of the `reached` places, by file and key.
    pub(super) fn competing(
        &mut self,
        reached: &BTreeMap<SourceUnitId, BTreeSet<String>>,
        members: &mut ReachedMembers<'_>,
    ) -> Result<Vec<Use>, PublicationEnd> {
        let index = members.index;
        self.bind(members, |row| {
            reached
                .get(row.unit())
                .is_some_and(|keys| keys.contains(&row.key(index)))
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
            members.look(position)?;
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
                    wanted.addresses.insert(symbol.clone());
                }
                (None, NormalizedTarget::Contribution(reference)) => {
                    wanted
                        .addresses
                        .extend(members.index.contribution_addresses(reference));
                }
            }
        }
        members.read(wanted)?;
        let mut uses = Vec::with_capacity(positions.len());
        for (bound, position) in positions.into_iter().enumerate() {
            members.look(bound)?;
            uses.extend(members.bind(&self.rows[position].0, &self.syntax)?);
        }
        Ok(uses)
    }
}

/// Refuses to read on once `ends_at` has come.
pub(super) fn within(ends_at: Option<Instant>) -> Result<(), SymbolUnavailableReason> {
    if ends_at.is_some_and(|ends_at| Instant::now() >= ends_at) {
        return Err(SymbolUnavailableReason::ResultBound);
    }
    Ok(())
}

/// The located contribution edges of the file `unit`.
fn located_edges<'index>(
    index: &'index crate::WorkspaceIndex,
    unit: &'index SourceUnitId,
) -> Vec<CapturedRow<'index>> {
    index
        .unit_edges(unit)
        .filter_map(|edge| Some(CapturedRow::Edge(edge, edge.occurrence()?)))
        .collect()
}

/// Captured rows use offsets in the decoded text. Published ranges refer to file bytes.
fn decoded_place(
    index: &crate::WorkspaceIndex,
    unit: &SourceUnitId,
    start: u64,
    end: u64,
) -> Result<(u64, u64), SymbolUnavailableReason> {
    if let Ok(path) = rift_core::ProjectPath::new(unit.key().as_str())
        && let Some(file) = index.file(&path)
    {
        let range = file
            .decoded_range(&TextRange { start, end })
            .ok_or(SymbolUnavailableReason::CorruptPublication)?;
        return Ok((range.start, range.end));
    }
    Ok((start, end))
}

/// Where the engine and server `claims` stand, by file.
pub(super) fn claimed_places(
    index: &crate::WorkspaceIndex,
    claims: &[StoredEdge],
    context: &LocalContext,
) -> Result<Places, SymbolUnavailableReason> {
    let mut places = Places::new();
    for row in claims {
        if row.provider != EdgeProvider::Static
            && let Some(span) = &row.occurrence
            && let Some((unit, start, end)) = span_coordinate(span, context)
        {
            let span = decoded_place(index, &unit, start, end)?;
            places.entry(unit).or_default().insert(span);
        }
    }
    Ok(places)
}

/// Binds the engine and server `claims` through the declarations they name.
pub(super) fn claimed_uses<'a>(
    claims: impl IntoIterator<Item = &'a StoredEdge>,
    members: &mut ReachedMembers<'_>,
) -> Result<Vec<Use>, SymbolUnavailableReason> {
    let claims = claims
        .into_iter()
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
        wanted.addresses.insert(row.to.clone());
    }
    members.read(wanted)?;
    let mut uses = Vec::new();
    for row in claims {
        uses.extend(members.members.claim_use(row, members.context)?);
    }
    Ok(uses)
}
