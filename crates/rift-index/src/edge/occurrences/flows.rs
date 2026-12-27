//! Candidate-bound claims of the visits one flow walk reaches.
//!
//! The evidence reads the claims the edge publication builds: the same candidate members and
//! the same record of each captured occurrence, plus the claims of language engines and servers
//! the read supplies. One thing differs: a use of a declaration inside a callable enters that
//! callable at the scope of the declaration. It groups the captured occurrences by unit, and
//! the units that reach each unit, once per walk. It reads one language's candidate members the
//! first time a visit of that language is reached, and builds the claims of one unit the first
//! time a visit owns a use in that unit or is reached from it. A walk therefore builds claims
//! only for the units it reaches, once each.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceTarget, SymbolAddress},
    occurrence::{OccurrenceCandidate, OccurrenceTarget, StoredOccurrence},
    read::{EdgeProvider, Language},
    search::TraversalDirection,
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution,
    traversal::{FlowEvidence, VisitClaims},
};

use super::{Coordinate, OccurrenceMembers, Use, local_coordinate, produces_calls};

/// Candidate members of one language in the walk's context.
struct LanguageMembers {
    shared: OccurrenceMembers,
    candidates: BTreeMap<OccurrenceCandidate, Vec<usize>>,
    addresses: BTreeMap<SymbolAddress, AddressChoices>,
    complete: bool,
}

/// How many contributions and bindings share one symbol address.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AddressChoices {
    /// Distinct contributions at the address.
    pub sources: usize,
    /// Distinct candidate bindings at the address.
    pub bindings: usize,
}

impl LanguageMembers {
    fn new(
        index: &crate::WorkspaceIndex,
        language: &Language,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let shared = OccurrenceMembers::new(index, language, context)?;
        let mut candidates = BTreeMap::<OccurrenceCandidate, Vec<usize>>::new();
        for (position, contribution) in shared.contributions().iter().enumerate() {
            candidates
                .entry(OccurrenceCandidate::from(contribution.identity()))
                .or_default()
                .push(position);
        }
        let addresses = address_choices(shared.contributions());
        let complete = produces_calls(language)
            && index
                .identity_coverage_complete(language)
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        Ok(Self {
            shared,
            candidates,
            addresses,
            complete,
        })
    }

    /// The visit of the contribution at `position`.
    fn visit(&self, position: usize) -> OccurrenceTarget {
        let contribution = &self.shared.contributions()[position];
        OccurrenceTarget {
            revision: None,
            candidate: OccurrenceCandidate::from(contribution.identity()),
            symbol: contribution.address().clone(),
            source: Some(contribution.source().uri.clone()),
            scope: None,
        }
    }
}

/// Contribution and binding counts per symbol address.
fn address_choices(
    contributions: &[CandidateContribution],
) -> BTreeMap<SymbolAddress, AddressChoices> {
    let mut seen = BTreeMap::<&SymbolAddress, (BTreeSet<String>, BTreeSet<&SymbolBinding>)>::new();
    for contribution in contributions {
        let (sources, bindings) = seen.entry(contribution.address()).or_default();
        sources.insert(contribution.source().uri.to_string());
        bindings.insert(contribution.identity().binding());
    }
    seen.into_iter()
        .map(|(address, (sources, bindings))| {
            let choices = AddressChoices {
                sources: sources.len(),
                bindings: bindings.len(),
            };
            (address.clone(), choices)
        })
        .collect()
}

/// The claims of one unit: every candidate-bound record of its captured uses, and the owners
/// of the uses that established no target.
#[derive(Default)]
struct UnitClaims {
    records: Vec<StoredOccurrence>,
    gaps: Vec<usize>,
}

/// One captured use of a unit: a static row or a published contribution edge.
enum Row<'index> {
    Static(rift_analysis::StaticUse<'index>),
    Edge(&'index rift_provider::NormalizedEdge),
}

/// Candidate-bound claims of reached visits in one read context.
pub struct OccurrenceFlowEvidence<'index> {
    index: &'index crate::WorkspaceIndex,
    context: LocalContext,
    provider_revision: u64,
    syntax: ProviderId,
    rows: BTreeMap<SourceUnitId, Vec<Row<'index>>>,
    /// Units holding a use whose target contribution lies in each unit.
    callers: BTreeMap<SourceUnitId, BTreeSet<SourceUnitId>>,
    /// Units holding a use whose target is named by owner alone, placed per language the first
    /// time an incoming visit of that language is read.
    unplaced: BTreeSet<SourceUnitId>,
    placed: BTreeSet<String>,
    /// Uses of language engine and server claims, by language and unit of use.
    claimed: BTreeMap<(String, SourceUnitId), Vec<Use>>,
    languages: BTreeMap<String, LanguageMembers>,
    units: BTreeMap<(String, SourceUnitId), UnitClaims>,
    /// Names the accepted target of a record that the project knows by name only.
    retarget: Option<Retarget<'index>>,
}

/// Rewrites one record as it enters the claims of a walk.
type Retarget<'a> = Box<dyn Fn(StoredOccurrence) -> StoredOccurrence + 'a>;

impl<'index> OccurrenceFlowEvidence<'index> {
    /// Groups the captured occurrences of `index` by unit for one walk in `context`.
    ///
    /// # Errors
    /// Refuses a context of another owner, and answers nothing found when no static provider
    /// published occurrences.
    pub fn new(
        index: &'index crate::WorkspaceIndex,
        context: &LocalContext,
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
        let mut rows = BTreeMap::<SourceUnitId, Vec<Row<'index>>>::new();
        let mut callers = BTreeMap::<SourceUnitId, BTreeSet<SourceUnitId>>::new();
        let mut unplaced = BTreeSet::new();
        let mut place =
            |unit: &SourceUnitId, target: Option<&rift_core::DeclarationBinding>| match target {
                Some(target) => {
                    callers
                        .entry(target.unit().clone())
                        .or_default()
                        .insert(unit.clone());
                }
                None => {
                    unplaced.insert(unit.clone());
                }
            };
        for row in index.static_uses() {
            let unit = row.source.unit().clone();
            place(&unit, row.target_source);
            rows.entry(unit).or_default().push(Row::Static(row));
        }
        for edge in index.occurrence_edges() {
            if let (Some(occurrence), Some(_)) = (edge.occurrence(), edge.derivation()) {
                let unit = occurrence.unit().clone();
                place(&unit, edge.target_source());
                rows.entry(unit).or_default().push(Row::Edge(edge));
            }
        }
        Ok(Self {
            index,
            context: context.clone(),
            provider_revision,
            syntax,
            rows,
            callers,
            unplaced,
            placed: BTreeSet::new(),
            claimed: BTreeMap::new(),
            languages: BTreeMap::new(),
            units: BTreeMap::new(),
            retarget: None,
        })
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
        for row in claims
            .rows
            .iter()
            .filter(|row| row.provider != EdgeProvider::Static)
        {
            let language = row.from.language();
            let key = String::from(language.clone());
            self.members(&language)?;
            let members = &self.languages[&key].shared;
            let Some(mut found) = members.claim_use(row, &self.context)? else {
                continue;
            };
            // An engine names a call by its whole expression or by its callee: both are
            // the one physical occurrence the static claim keys by its callee.
            if let Some(callee) = self.rows.get(&found.unit.0).and_then(|rows| {
                rows.iter().find_map(|row| match row {
                    Row::Static(static_use) => static_use.callee.filter(|_| {
                        static_use.source.range().start() == found.unit.1
                            && static_use.source.range().end() == found.unit.2
                    }),
                    Row::Edge(_) => None,
                })
            }) {
                found.key = format!("{}-{}", callee.start, callee.end);
            }
            for target in &found.targets {
                self.callers
                    .entry(members.coordinates[target.0].0.clone())
                    .or_default()
                    .insert(found.unit.0.clone());
            }
            self.claimed
                .entry((key.clone(), found.unit.0.clone()))
                .or_default()
                .push(found);
        }
        Ok(self)
    }

    fn members(
        &mut self,
        language: &Language,
    ) -> Result<&LanguageMembers, SymbolUnavailableReason> {
        let key = String::from(language.clone());
        if !self.languages.contains_key(&key) {
            let members = LanguageMembers::new(self.index, language, &self.context)?;
            self.languages.insert(key.clone(), members);
        }
        self.languages
            .get(&key)
            .ok_or(SymbolUnavailableReason::ReadFailed)
    }

    /// Builds the claims of `unit` against the members of `language`, once per walk.
    fn unit_claims(
        &mut self,
        language: &str,
        unit: &SourceUnitId,
    ) -> Result<(), SymbolUnavailableReason> {
        let key = (language.to_owned(), unit.clone());
        if self.units.contains_key(&key) {
            return Ok(());
        }
        let members = &self.languages[language].shared;
        let mut uses = Vec::new();
        let mut repeats = BTreeMap::new();
        for row in self.rows.get(unit).map_or(&[][..], Vec::as_slice) {
            match row {
                Row::Static(row) => {
                    let mut found = members.static_use(row, &self.context)?;
                    super::number_use(&mut found, row.kind, &mut repeats);
                    uses.push(found);
                }
                Row::Edge(edge) => {
                    uses.extend(members.edge_use(edge, &self.syntax, &self.context)?);
                }
            }
        }
        let mut claims = UnitClaims::default();
        for found in uses
            .iter()
            .chain(self.claimed.get(&key).into_iter().flatten())
        {
            if found.targets.is_empty() {
                claims.gaps.extend(&found.owners);
            }
            let records = members.records(found, self.provider_revision);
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
        Self::selected_visits(self.index, &self.context, request)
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
        Ok(selected
            .into_iter()
            .map(|contribution| OccurrenceTarget {
                revision: None,
                candidate: OccurrenceCandidate::from(contribution.identity()),
                symbol: contribution.address().clone(),
                source: Some(contribution.source().uri.clone()),
                scope: None,
            })
            .collect())
    }

    /// The visits of every admitted contribution whose candidate owner is `fqdn`.
    ///
    /// # Errors
    /// Refuses unreadable candidate metadata of the language of `fqdn`.
    pub fn fqdn_visits(
        &mut self,
        fqdn: &rift_protocol::identity::SymbolAddress,
    ) -> Result<Vec<OccurrenceTarget>, SymbolUnavailableReason> {
        let language = fqdn.language();
        let members = self.members(&language)?;
        Ok(members
            .shared
            .owned_by(fqdn)
            .iter()
            .map(|position| members.visit(*position))
            .collect())
    }

    /// The visits a source endpoint selects: the contributions at exactly that source.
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
        let source = self
            .context
            .qualify_source(source)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let Some(coordinate) = local_coordinate(&source)? else {
            return Err(SymbolUnavailableReason::NoResultsFound);
        };
        let language = self.file_language(&source)?;
        let members = self.members(&language)?;
        let visits = members
            .shared
            .at(&coordinate)
            .iter()
            .map(|position| members.visit(*position))
            .collect::<Vec<_>>();
        if visits.is_empty() {
            return Err(SymbolUnavailableReason::NoResultsFound);
        }
        Ok(visits)
    }

    /// How many contributions and bindings share the address of `visit` in its language.
    #[must_use]
    pub fn choices(&self, visit: &OccurrenceTarget) -> AddressChoices {
        self.languages
            .get(&String::from(visit.symbol.language()))
            .and_then(|members| members.addresses.get(&visit.symbol))
            .copied()
            .unwrap_or_default()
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

impl FlowEvidence for OccurrenceFlowEvidence<'_> {
    fn claims(
        &mut self,
        visit: &OccurrenceTarget,
        direction: TraversalDirection,
    ) -> Result<VisitClaims, SymbolUnavailableReason> {
        let language = visit.symbol.language();
        let key = String::from(language.clone());
        self.members(&language)?;
        let positions = self.languages[&key]
            .candidates
            .get(&visit.candidate)
            .cloned()
            .unwrap_or_default();
        let mut claims = VisitClaims {
            complete: self.languages[&key].complete,
            ..VisitClaims::default()
        };
        for position in positions {
            let source = self.languages[&key].shared.contributions()[position]
                .source()
                .uri
                .clone();
            if visit.source.as_ref().is_some_and(|visit| visit != &source) {
                continue;
            }
            let Some(coordinate) = local_coordinate(&source)? else {
                claims.complete = false;
                continue;
            };
            match direction {
                TraversalDirection::Out => {
                    self.owned(visit, position, &source, &coordinate, &mut claims)?;
                }
                TraversalDirection::In => {
                    self.entering(visit, &source, &coordinate, &mut claims)?;
                }
            }
        }
        Ok(claims)
    }
}

impl OccurrenceFlowEvidence<'_> {
    /// Places the uses named by owner alone under the units of their targets in `language`,
    /// once per walk.
    fn place(&mut self, language: &str) {
        if !self.placed.insert(language.to_owned()) {
            return;
        }
        let members = &self.languages[language].shared;
        for unit in &self.unplaced {
            for row in self.rows.get(unit).map_or(&[][..], Vec::as_slice) {
                let target = match row {
                    Row::Static(row) if row.target_source.is_none() => &row.target,
                    Row::Edge(edge) if edge.target_source().is_none() => edge.target(),
                    Row::Static(_) | Row::Edge(_) => continue,
                };
                for target in members.target_units(target) {
                    self.callers
                        .entry(target.clone())
                        .or_default()
                        .insert(unit.clone());
                }
            }
        }
    }

    /// Adds the claims the contribution at `position` owns, and the callable scopes recorded
    /// inside it.
    fn owned(
        &mut self,
        visit: &OccurrenceTarget,
        position: usize,
        source: &SourceAddress,
        coordinate: &Coordinate,
        claims: &mut VisitClaims,
    ) -> Result<(), SymbolUnavailableReason> {
        let key = String::from(visit.symbol.language());
        claims.complete &= self.index.static_call_evidence_complete_within(coordinate);
        self.unit_claims(&key, &coordinate.0)?;
        let unit = &self.units[&(key.clone(), coordinate.0.clone())];
        claims.complete &= !unit.gaps.contains(&position);
        for record in &unit.records {
            let owned = record
                .owner
                .as_ref()
                .is_some_and(|owner| owner.candidate == visit.candidate && &owner.source == source);
            if owned {
                claims.records.push(record.clone());
            }
            let scope = record.target.scope.as_ref().filter(|scope| {
                record.target.candidate == visit.candidate
                    && record.target.source.as_ref() == Some(source)
                    && !claims.scopes.contains(scope)
            });
            claims.scopes.extend(scope.cloned());
        }
        Ok(())
    }

    /// Adds every claim at each occurrence that reaches the contribution at `source`, from the
    /// units that hold a use reaching its unit or a use named by owner alone, and the callable
    /// scopes recorded there. A use without a target in one of those units can hide a claim.
    fn entering(
        &mut self,
        visit: &OccurrenceTarget,
        source: &SourceAddress,
        coordinate: &Coordinate,
        claims: &mut VisitClaims,
    ) -> Result<(), SymbolUnavailableReason> {
        let key = String::from(visit.symbol.language());
        self.place(&key);
        let units = self.callers.get(&coordinate.0).cloned().unwrap_or_default();
        for unit in units {
            self.unit_claims(&key, &unit)?;
            let unit = &self.units[&(key.clone(), unit)];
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
                if entering.contains(&record.key) {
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
