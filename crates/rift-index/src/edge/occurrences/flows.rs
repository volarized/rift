//! Candidate-bound claims of the visits one flow walk reaches.
//!
//! The evidence reads the claims the edge publication builds: the same candidate members and
//! the same record of each captured occurrence, plus the claims of language engines and servers
//! the read supplies. It reads the uses of one file the first time a visit owns a use there or
//! is reached from it, and the declarations those uses bind through, each once per walk. The
//! work follows the files a walk reaches, not the size of the project, and ends at the time the
//! caller sets.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::time::Instant;

use rift_core::{ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceTarget, SymbolAddress, SymbolPath},
    occurrence::{OccurrenceCandidate, OccurrenceTarget, StoredOccurrence},
    read::{EdgeProvider, Language},
    search::TraversalDirection,
    symbol_read::{SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution,
    traversal::{FlowBudget, FlowEvidence, VisitClaims},
};
use rift_syntax::ShippedLanguage;

use super::{
    Coordinate, PublicationEnd, USES_PER_LOOK, Use, local_coordinate, produces_calls,
    reached::{ReachedMembers, ReachedUses, claimed_uses, within},
};

/// What the read of one more file counts for among the records a walk passes between two looks
/// at the clock, [`USES_PER_LOOK`].
const FILE_WORK: usize = 128;

/// How many contributions and bindings share one symbol address.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AddressChoices {
    /// Distinct contributions at the address.
    pub sources: usize,
    /// Distinct candidate bindings at the address.
    pub bindings: usize,
}

/// The visit of `contribution`.
fn visit(contribution: &CandidateContribution) -> OccurrenceTarget {
    OccurrenceTarget {
        revision: None,
        candidate: OccurrenceCandidate::from(contribution.identity()),
        symbol: contribution.address().clone(),
        source: Some(contribution.source().uri.clone()),
        scope: None,
    }
}

/// The claims of one unit: every candidate-bound record of its captured uses, and the owners
/// of the uses that established no target.
#[derive(Default)]
struct UnitClaims {
    records: Vec<StoredOccurrence>,
    gaps: Vec<usize>,
}

/// A file, read through the members of one language family.
type FamilyUnit = (String, SourceUnitId);

/// Candidate-bound claims of reached visits in one read context.
pub struct OccurrenceFlowEvidence<'index> {
    index: &'index crate::WorkspaceIndex,
    context: &'index LocalContext,
    provider_revision: u64,
    syntax: ProviderId,
    /// When the evidence stops answering claims.
    ends_at: Option<Instant>,
    /// Records passed since the last look at the clock.
    unlooked: usize,
    budget: FlowBudget,
    cancelled: &'index (dyn Fn() -> bool + Sync),
    /// Declarations read so far, by language family.
    members: BTreeMap<String, ReachedMembers<'index>>,
    /// Uses of language engine and server claims by the file that holds them.
    claimed: BTreeMap<FamilyUnit, Vec<Use>>,
    /// Files with a claimed use that reaches a declaration in each file.
    claimants: BTreeMap<SourceUnitId, BTreeSet<SourceUnitId>>,
    units: BTreeMap<FamilyUnit, UnitClaims>,
    /// Names the accepted target of a record that the project knows by name only.
    retarget: Option<Retarget<'index>>,
    written: Option<SymbolAddress>,
}

/// Rewrites one record as it enters the claims of a walk.
type Retarget<'a> = Box<dyn Fn(StoredOccurrence) -> StoredOccurrence + 'a>;

impl<'index> OccurrenceFlowEvidence<'index> {
    /// The evidence of one walk over `index` in `context`. It reads nothing until a visit
    /// asks for its claims.
    ///
    /// # Errors
    /// Refuses a context of another owner, and answers nothing found when no static provider
    /// published occurrences.
    pub fn new(
        index: &'index crate::WorkspaceIndex,
        context: &'index LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        super::accept_owner(index.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let provider_revision = index
            .own_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?
            .revision()
            .get();
        Ok(Self {
            index,
            context,
            provider_revision,
            syntax,
            ends_at: None,
            unlooked: 0,
            budget: FlowBudget::default(),
            cancelled: &|| false,
            members: BTreeMap::new(),
            claimed: BTreeMap::new(),
            claimants: BTreeMap::new(),
            units: BTreeMap::new(),
            retarget: None,
            written: None,
        })
    }

    /// Ends the walk with [`SymbolUnavailableReason::ResultBound`] at its first look at the
    /// clock after `ends_at`. A walk too small for a look is answered at any time. Call it
    /// before anything is read.
    #[must_use]
    pub const fn ending_at(mut self, ends_at: Option<Instant>) -> Self {
        self.ends_at = ends_at;
        self
    }

    /// Checks the caller while reading a file and shares its allowance with traversal.
    #[must_use]
    pub fn guarded(
        mut self,
        budget: FlowBudget,
        cancelled: &'index (dyn Fn() -> bool + Sync),
    ) -> Self {
        self.budget = budget;
        self.cancelled = cancelled;
        self
    }

    /// Includes uses of the selected outside name when the defining
    /// declaration belongs to a different module.
    #[must_use]
    pub fn with_outside_name(mut self, written: Option<SymbolAddress>) -> Self {
        self.written = written;
        self
    }

    /// Passes every record through `retarget` as it enters the claims of a unit. Call it before
    /// the walk reads claims.
    #[must_use]
    pub fn with_retarget(
        mut self,
        retarget: impl Fn(StoredOccurrence) -> StoredOccurrence + 'index,
    ) -> Self {
        self.retarget = Some(Box::new(retarget));
        self
    }

    /// Adds the language engine and server `claims` read for this walk to the claims of the
    /// units that hold their uses. Call it before the walk reads claims.
    ///
    /// # Errors
    /// Refuses a claim whose candidate members or sources cannot be read in this context.
    pub fn with_claims(
        mut self,
        claims: &crate::ProviderClaims,
    ) -> Result<Self, SymbolUnavailableReason> {
        let mut families = BTreeMap::<String, (Language, Vec<_>)>::new();
        for row in &claims.rows {
            self.budget.charge(std::mem::size_of::<Use>())?;
            if row.provider != EdgeProvider::Static {
                let language = row.from.language();
                let (_, rows) = families
                    .entry(family(&language))
                    .or_insert_with(|| (language, Vec::new()));
                rows.push(row);
            }
        }
        for (family, (language, rows)) in families {
            let members = self.members(&language)?;
            let uses = claimed_uses(rows, members)?;
            let mut units = BTreeMap::<SourceUnitId, Vec<Use>>::new();
            for found in uses {
                for (target, _) in &found.targets {
                    let (unit, ..) = &self.members[&family].members().coordinates[*target];
                    self.claimants
                        .entry(unit.clone())
                        .or_default()
                        .insert(found.unit.0.clone());
                }
                units.entry(found.unit.0.clone()).or_default().push(found);
            }
            for (unit, mut uses) in units {
                self.key_by_callee(&unit, &mut uses);
                self.claimed.insert((family.clone(), unit), uses);
            }
        }
        Ok(self)
    }

    /// Keys each of `uses` in `unit` that spans a whole call by the callee of that call. An
    /// engine names a call by its whole expression or by its callee: both are the one physical
    /// occurrence the static claim keys by its callee.
    fn key_by_callee(&self, unit: &SourceUnitId, uses: &mut [Use]) {
        let ranges = uses.iter().map(|found| (found.unit.1, found.unit.2));
        let mut callees = BTreeMap::new();
        for row in self.index.unit_static_uses_at(unit, ranges.collect()) {
            if let Some(callee) = row.callee {
                let range = row.source.range();
                callees
                    .entry((range.start(), range.end()))
                    .or_insert(callee);
            }
        }
        for found in uses {
            if let Some(callee) = callees.get(&(found.unit.1, found.unit.2)) {
                found.key = format!("{}-{}", callee.start, callee.end);
            }
        }
    }

    /// The members read so far for the family of `language`.
    fn members(
        &mut self,
        language: &Language,
    ) -> Result<&mut ReachedMembers<'index>, SymbolUnavailableReason> {
        match self.members.entry(family(language)) {
            Entry::Occupied(held) => Ok(held.into_mut()),
            Entry::Vacant(free) => {
                let language = crate::WorkspaceIndex::occurrence_language(language);
                let members = ReachedMembers::new(self.index, &language, self.context)?;
                Ok(free.insert(members.cancelled_by(self.cancelled).ending_at(self.ends_at)))
            }
        }
    }

    /// Counts `records` the walk passes, and looks at the clock after every
    /// [`USES_PER_LOOK`] of them.
    fn pass(&mut self, records: usize) -> Result<(), SymbolUnavailableReason> {
        self.budget.charge(0)?;
        self.unlooked = self.unlooked.saturating_add(records);
        if self.unlooked < USES_PER_LOOK {
            return Ok(());
        }
        self.unlooked = 0;
        within(self.ends_at)
    }

    /// The claims of `unit` for one visit, which passes every record of them.
    fn unit_records(
        &mut self,
        family: &str,
        unit: &SourceUnitId,
    ) -> Result<&UnitClaims, SymbolUnavailableReason> {
        self.unit_claims(family, unit)?;
        let key = (family.to_owned(), unit.clone());
        self.pass(self.units[&key].records.len())?;
        Ok(&self.units[&key])
    }

    /// Builds the claims of `unit` against the members of `family`, once per walk.
    fn unit_claims(
        &mut self,
        family: &str,
        unit: &SourceUnitId,
    ) -> Result<(), SymbolUnavailableReason> {
        let key = (family.to_owned(), unit.clone());
        if self.units.contains_key(&key) {
            return Ok(());
        }
        self.pass(FILE_WORK)?;
        let budget = self.budget.clone();
        budget.charge(std::mem::size_of::<UnitClaims>())?;
        let members = self
            .members
            .get_mut(family)
            .ok_or(SymbolUnavailableReason::ReadFailed)?;
        let read = BTreeSet::from([unit.clone()]);
        let uses = ReachedUses::read_for_flow(self.index, &read, self.syntax.clone(), &budget)?
            .every(members)
            .map_err(PublicationEnd::reason)?;
        let mut claims = UnitClaims::default();
        for found in uses
            .iter()
            .chain(self.claimed.get(&key).into_iter().flatten())
        {
            if found.targets.is_empty() {
                claims.gaps.extend(&found.owners);
            }
            budget.charge(
                found
                    .owners
                    .len()
                    .max(1)
                    .saturating_mul(found.targets.len().max(1))
                    .saturating_mul(std::mem::size_of::<StoredOccurrence>()),
            )?;
            let records = members.members().records(found, self.provider_revision);
            for row in &records {
                budget.record(row)?;
            }
            claims.records.extend(match &self.retarget {
                Some(retarget) => records.into_iter().map(retarget).collect(),
                None => records,
            });
        }
        self.units.insert(key, claims);
        Ok(())
    }

    /// The visits a symbol endpoint selects: each selected contribution, or the innermost
    /// contribution holding a selected callable scope.
    ///
    /// # Errors
    /// Refuses selectors that disagree, and answers nothing found for a selection that names no
    /// contribution or scope.
    pub fn symbol_visits(
        &mut self,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        // An installed source selects an engine claim. It cannot select a project member.
        if request.source.as_ref().is_none_or(|source| {
            source.namespace() == rift_protocol::identity::SourceNamespace::Local
        }) {
            let declared = Self::selected_visits(self.index, self.context, request)?;
            if !declared.is_empty() {
                return Ok(declared);
            }
        }
        let mut visits = Vec::new();
        for target in self.claimed_targets() {
            if target.symbol != request.fqdn
                || request
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding != &target.candidate.binding)
                || request.source.as_ref().is_some_and(|source| {
                    target.source.as_ref().is_none_or(|found| {
                        !SymbolCandidatesParams::accepts_selected_source(source, found)
                    })
                })
                || request
                    .revision
                    .as_ref()
                    .is_some_and(|revision| target.revision.as_ref() != Some(revision))
            {
                continue;
            }
            if !visits.contains(&target) {
                visits.push(target);
            }
        }
        Ok(visits)
    }

    /// Targets retain the provider's source and release even without a project member.
    fn claimed_targets(&self) -> impl Iterator<Item = OccurrenceTarget> + '_ {
        self.claimed.iter().flat_map(move |((family, _), uses)| {
            let members = self.members[family].members();
            uses.iter().flat_map(move |found| {
                members
                    .records(found, self.provider_revision)
                    .into_iter()
                    .map(|record| record.target)
            })
        })
    }

    /// The visits [`Self::symbol_visits`] answers, read from `index` before any evidence is
    /// built.
    ///
    /// # Errors
    /// Refuses what [`Self::symbol_visits`] refuses.
    pub fn selected_visits(
        index: &crate::WorkspaceIndex,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        let catalog = index
            .symbol_candidates(request)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let selected = catalog.selected_contributions(request)?;
        Ok(selected.into_iter().map(visit).collect())
    }

    /// Outside targets reached by uses of this address, even without a local declaration.
    ///
    /// # Errors
    /// Returns unreadable evidence or the request bound.
    pub fn outside_visits(
        &mut self,
        symbol: &SymbolAddress,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        let claims = self.outside_claims(symbol)?;
        let mut visits = Vec::new();
        let mut seen = BTreeSet::new();
        for row in claims.records {
            self.budget.charge(0)?;
            if row.target.symbol == *symbol
                && seen.insert((
                    row.target.candidate.clone(),
                    row.target.source.as_ref().map(ToString::to_string),
                    row.target.scope.as_ref().map(ToString::to_string),
                    row.target.revision.clone(),
                ))
            {
                visits.push(row.target);
            }
        }
        Ok(visits)
    }

    fn outside_claims(
        &mut self,
        symbol: &SymbolAddress,
    ) -> Result<VisitClaims, SymbolUnavailableReason> {
        let language = symbol.language();
        self.members(&language)?;
        let family = family(&language);
        let mut units = self.index.units_of_uses(&|directory, units| {
            units.extend(directory.naming(symbol).cloned());
            if let Some(written) = &self.written {
                units.extend(directory.naming(written).cloned());
            }
        });
        units.extend(
            self.claimed
                .keys()
                .filter(|(name, _)| name == &family)
                .map(|(_, unit)| unit.clone()),
        );
        let mut claims = VisitClaims {
            complete: true,
            ..VisitClaims::default()
        };
        let budget = self.budget.clone();
        for unit in units {
            let records = &self.unit_records(&family, &unit)?.records;
            let keys = records
                .iter()
                .filter(|row| row.target.symbol == *symbol)
                .map(|row| &row.key)
                .collect::<BTreeSet<_>>();
            for row in records {
                budget.charge(0)?;
                if keys.contains(&row.key) {
                    budget.record(row)?;
                    claims.records.push(row.clone());
                }
            }
        }
        Ok(claims)
    }

    /// The visits of every admitted contribution whose candidate owner is `fqdn`.
    ///
    /// # Errors
    /// Refuses unreadable candidate metadata of the language of `fqdn`.
    pub fn fqdn_visits(
        &mut self,
        fqdn: &SymbolAddress,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        let members = self.members(&fqdn.language())?;
        members.read_address(fqdn)?;
        Ok(members.members().declared_at(fqdn).map(visit).collect())
    }

    /// The visits a source endpoint selects: the contributions at exactly that source, or the
    /// module of a TypeScript or JavaScript file the source spans whole.
    ///
    /// A source that holds no published contribution selects nothing. The static publication
    /// records no callable scope inside a contribution and no fileless contribution, so a range
    /// inside a contribution or a fileless key answers nothing found.
    ///
    /// # Errors
    /// Refuses a source outside this context, and answers nothing found for a source that
    /// holds no contribution.
    pub fn source_visits(
        &mut self,
        source: &SourceAddress,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        if source.namespace() != rift_protocol::identity::SourceNamespace::Local {
            let mut visits = Vec::new();
            for target in self.claimed_targets().filter(|target| {
                target.source.as_ref().is_some_and(|found| {
                    SymbolCandidatesParams::accepts_selected_source(source, found)
                })
            }) {
                if !visits.contains(&target) {
                    visits.push(target);
                }
            }
            return Ok(visits);
        }
        let source = self
            .context
            .qualify_source(source)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let Some(coordinate) = local_coordinate(&source)? else {
            return Err(SymbolUnavailableReason::NoResultsFound);
        };
        let language = self.file_language(&source)?;
        let members = self.members(&language)?;
        members.read_unit(&coordinate.0)?;
        let members = members.members();
        let visits = members
            .at(&coordinate)
            .iter()
            .map(|position| visit(&members.contributions()[*position]))
            .collect::<Vec<_>>();
        if visits.is_empty() {
            return self.file_module_visits(&language, &coordinate);
        }
        Ok(visits)
    }

    /// The visit of the module of a TypeScript or JavaScript file that spans `coordinate`. No
    /// record declares such a module, so no contribution at a coordinate is one.
    fn file_module_visits(
        &self,
        language: &Language,
        coordinate: &Coordinate,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        if !ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript) {
            return Err(SymbolUnavailableReason::NoResultsFound);
        }
        let path = SymbolPath::file(coordinate.0.key().as_str(), Vec::new());
        let module =
            rift_analysis::PackageAnalyzer::symbol_address(self.index.namespace(), language, &path)
                .map_err(|_| SymbolUnavailableReason::NoResultsFound)?;
        let request = SymbolCandidatesParams {
            fqdn: module,
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            page: 1,
            max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        };
        let mut spanning = Vec::new();
        for visit in Self::selected_visits(self.index, self.context, &request)? {
            let source = visit.source.as_ref().map(local_coordinate).transpose()?;
            if source.flatten().as_ref() == Some(coordinate) {
                spanning.push(visit);
            }
        }
        if spanning.is_empty() {
            return Err(SymbolUnavailableReason::NoResultsFound);
        }
        Ok(spanning)
    }

    /// How many contributions and bindings share the address of `visit`, which the walk
    /// reached.
    #[must_use]
    pub fn choices(&self, visit: &OccurrenceTarget) -> AddressChoices {
        let Some(members) = self.members.get(&family(&visit.symbol.language())) else {
            return AddressChoices::default();
        };
        let mut sources = BTreeSet::new();
        let mut bindings = BTreeSet::new();
        for contribution in members.members().declared_at(&visit.symbol) {
            sources.insert(contribution.source().uri.to_string());
            bindings.insert(contribution.identity().binding());
        }
        AddressChoices {
            sources: sources.len(),
            bindings: bindings.len(),
        }
    }

    fn file_language(&self, source: &SourceAddress) -> Result<Language, SymbolUnavailableReason> {
        let SourceTarget::Path(path) = source.target() else {
            return Err(SymbolUnavailableReason::NoResultsFound);
        };
        let path =
            rift_core::ProjectPath::new(path).map_err(|_| SymbolUnavailableReason::Selection)?;
        let file = self
            .index
            .file(&path)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        Ok(file.syntax().language().clone())
    }
}

/// The key of the languages whose declarations can bind the uses of `language`.
fn family(language: &Language) -> String {
    crate::WorkspaceIndex::occurrence_language(language).identity_segment()
}

impl FlowEvidence for OccurrenceFlowEvidence<'_> {
    fn budget(&self) -> FlowBudget {
        self.budget.clone()
    }
    fn outside(&self, address: &SymbolAddress) -> bool {
        self.index.external_target_owner(address).is_some()
    }

    fn claims(
        &mut self,
        visit: &OccurrenceTarget,
        direction: TraversalDirection,
    ) -> Result<VisitClaims, SymbolUnavailableReason> {
        self.budget.charge(0)?;
        let language = visit.symbol.language();
        let owner = &visit.candidate.owner;
        let members = self.members(&language)?;
        members.read_address(owner)?;
        let members = members.members();
        let positions = members
            .owned_by(owner)
            .iter()
            .filter(|position| {
                let identity = members.contributions()[**position].identity();
                OccurrenceCandidate::from(identity) == visit.candidate
            })
            .copied()
            .collect::<Vec<_>>();
        if positions.is_empty() && direction == TraversalDirection::In {
            return self.outside_claims(&visit.symbol);
        }
        let family = family(&language);
        let mut claims = VisitClaims {
            complete: produces_calls(&language)
                && self
                    .index
                    .identity_coverage_complete(&language)
                    .map_err(|_| SymbolUnavailableReason::ReadFailed)?,
            ..VisitClaims::default()
        };
        for position in positions {
            let contribution = &self.members[&family].members().contributions()[position];
            let source = contribution.source().uri.clone();
            if visit.source.as_ref().is_some_and(|visit| visit != &source) {
                continue;
            }
            let Some(coordinate) = local_coordinate(&source)? else {
                claims.complete = false;
                continue;
            };
            match direction {
                TraversalDirection::Out => {
                    self.owned(
                        visit,
                        (&family, position),
                        &source,
                        &coordinate,
                        &mut claims,
                    )?;
                }
                TraversalDirection::In => {
                    self.entering(
                        visit,
                        (&family, position),
                        &source,
                        &coordinate,
                        &mut claims,
                    )?;
                }
            }
        }
        Ok(claims)
    }
}

impl OccurrenceFlowEvidence<'_> {
    /// Adds the claims the contribution at `position` owns, and the callable scopes recorded
    /// inside it.
    fn owned(
        &mut self,
        visit: &OccurrenceTarget,
        (family, position): (&str, usize),
        source: &SourceAddress,
        coordinate: &Coordinate,
        claims: &mut VisitClaims,
    ) -> Result<(), SymbolUnavailableReason> {
        claims.complete &= self.index.static_call_evidence_complete_within(coordinate);
        // A module can own uses in a file other than the one declaring it.
        let member = self.members[family].members().contributions()[position].member();
        let mut units = self.index.units_of_uses(&|directory, units| {
            units.extend(directory.owned_by(&visit.candidate.owner).cloned());
            units.extend(directory.supplied_by(member).cloned());
        });
        units.insert(coordinate.0.clone());
        let budget = self.budget.clone();
        for unit in units {
            let unit = self.unit_records(family, &unit)?;
            claims.complete &= !unit.gaps.contains(&position);
            for record in &unit.records {
                budget.charge(0)?;
                let owned = record.owner.as_ref().is_some_and(|owner| {
                    owner.candidate == visit.candidate && &owner.source == source
                });
                if owned {
                    budget.record(record)?;
                    claims.records.push(record.clone());
                }
                let scope = record.target.scope.as_ref().filter(|scope| {
                    record.target.candidate == visit.candidate
                        && record.target.source.as_ref() == Some(source)
                        && !claims.scopes.contains(scope)
                });
                claims.scopes.extend(scope.cloned());
            }
        }
        Ok(())
    }

    /// Adds every claim at each occurrence that reaches the contribution at `position`, from
    /// the files with a use that names it or has a target in its file, and the callable scopes
    /// recorded there. A use without a target in one of those files can hide a claim.
    fn entering(
        &mut self,
        visit: &OccurrenceTarget,
        (family, position): (&str, usize),
        source: &SourceAddress,
        coordinate: &Coordinate,
        claims: &mut VisitClaims,
    ) -> Result<(), SymbolUnavailableReason> {
        let member = self.members[family].members().contributions()[position].member();
        let mut units = self.index.units_of_uses(&|directory, units| {
            units.extend(directory.reaching(&coordinate.0).cloned());
            units.extend(directory.naming(&visit.candidate.owner).cloned());
            units.extend(directory.naming_contribution(member).cloned());
        });
        units.extend(
            self.claimants
                .get(&coordinate.0)
                .into_iter()
                .flatten()
                .cloned(),
        );
        let budget = self.budget.clone();
        for unit in units {
            let unit = self.unit_records(family, &unit)?;
            claims.complete &= unit.gaps.is_empty();
            let entering = unit
                .records
                .iter()
                .filter(|record| {
                    record.target.candidate == visit.candidate
                        && record.target.source.as_ref() == Some(source)
                })
                .map(|record| &record.key)
                .collect::<BTreeSet<_>>();
            for record in &unit.records {
                budget.charge(0)?;
                if entering.contains(&record.key) {
                    budget.record(record)?;
                    claims.records.push(record.clone());
                }
                let scope = record
                    .target
                    .scope
                    .as_ref()
                    .filter(|scope| !claims.scopes.contains(scope));
                claims.scopes.extend(scope.cloned());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
