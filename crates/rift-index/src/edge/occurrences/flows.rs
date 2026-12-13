//! Static call claims of the visits one flow walk reaches.
//!
//! The evidence groups the captured static calls by unit once per walk, then reads one
//! language's candidate members the first time a visit of that language is reached. Each
//! visit costs the calls of the units its contributions occupy, so a walk touches only the
//! owners it reaches.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    occurrence::{OccurrenceCandidate, OccurrenceOwner, StoredOccurrence},
    read::Language,
    symbol_read::{SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution,
    traversal::{FlowEvidence, FlowVisit, VisitClaims},
};

use super::{Coordinate, call_record, owner_scopes, produces_calls};

/// Candidate members of one language in the walk's context.
struct LanguageMembers {
    contributions: Vec<CandidateContribution>,
    members: BTreeMap<Coordinate, Vec<usize>>,
    owners: super::Owners,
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
        let catalog = index
            .occurrence_candidates(&language.name)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let contributions = catalog
            .contributions()
            .filter(|member| member.member().provider() == &syntax)
            .cloned()
            .collect::<Vec<_>>();
        let mut members = BTreeMap::<Coordinate, Vec<usize>>::new();
        let mut candidates = BTreeMap::<OccurrenceCandidate, Vec<usize>>::new();
        for (position, contribution) in contributions.iter().enumerate() {
            candidates
                .entry(OccurrenceCandidate::from(contribution.identity()))
                .or_default()
                .push(position);
            if let Some(coordinate) = local_coordinate(&contribution.source().uri)? {
                members.entry(coordinate).or_default().push(position);
            }
        }
        let owners = owner_scopes(members.keys());
        let addresses = address_choices(&contributions);
        let complete = produces_calls(language)
            && index
                .identity_coverage_complete(language)
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
        Ok(Self {
            contributions,
            members,
            owners,
            candidates,
            addresses,
            complete,
        })
    }

    /// Positions of the innermost members that own a use at `coordinate`.
    fn owning(&self, coordinate: &Coordinate) -> &[usize] {
        let (unit, start, end) = coordinate;
        self.owners
            .get(unit)
            .and_then(|scopes| scopes.resolve(*start, *end))
            .and_then(|&(start, end)| self.members.get(&(unit.clone(), start, end)))
            .map_or(&[], Vec::as_slice)
    }

    /// The visit of the contribution at `position`.
    fn visit(&self, position: usize, scope: Option<SourceAddress>) -> FlowVisit {
        let contribution = &self.contributions[position];
        FlowVisit {
            candidate: OccurrenceCandidate::from(contribution.identity()),
            symbol: contribution.address().clone(),
            source: Some(contribution.source().uri.clone()),
            scope,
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

/// The local file coordinate of a contribution address; `None` for a fileless origin.
fn local_coordinate(source: &SourceAddress) -> Result<Option<Coordinate>, SymbolUnavailableReason> {
    let (SourceNamespace::Local, SourceTarget::Path(path), Some(range)) =
        (source.namespace(), source.target(), source.range())
    else {
        return Ok(None);
    };
    let path = rift_core::ProjectPath::new(path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    let unit = SourceUnitId::for_project(&path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    Ok(Some((unit, range.start, range.end)))
}

/// Static call claims of reached visits in one read context.
pub struct StaticFlowEvidence<'index> {
    index: &'index crate::WorkspaceIndex,
    context: LocalContext,
    provider_revision: u64,
    calls: BTreeMap<SourceUnitId, Vec<rift_analysis::StaticCall<'index>>>,
    languages: BTreeMap<String, LanguageMembers>,
}

impl<'index> StaticFlowEvidence<'index> {
    /// Groups the captured static calls of `index` by unit for one walk in `context`.
    ///
    /// # Errors
    /// Refuses a context of another owner, and answers nothing found when no static provider
    /// published calls.
    pub fn new(
        index: &'index crate::WorkspaceIndex,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        super::accept_owner(index.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let provider_revision = index
            .normalized_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?
            .revision()
            .get();
        let mut calls = BTreeMap::<SourceUnitId, Vec<_>>::new();
        for call in index.static_calls() {
            calls
                .entry(call.source.unit().clone())
                .or_default()
                .push(call);
        }
        Ok(Self {
            index,
            context: context.clone(),
            provider_revision,
            calls,
            languages: BTreeMap::new(),
        })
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

    /// The visits a symbol endpoint selects: each selected contribution, or the innermost
    /// contribution holding a selected callable scope.
    ///
    /// # Errors
    /// Refuses selectors that disagree, and answers nothing found for a selection that names no
    /// contribution or scope.
    pub fn symbol_visits(
        &mut self,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<FlowVisit>, SymbolUnavailableReason> {
        let catalog = self
            .index
            .symbol_candidates(&request.fqdn)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(&self.context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let selected = match catalog.selected_contributions(request) {
            Err(SymbolUnavailableReason::Selection) if request.source.is_some() => {
                return self.scope_visits(request.source.as_ref(), Some(request));
            }
            selected => selected?,
        };
        Ok(selected
            .into_iter()
            .map(|contribution| FlowVisit {
                candidate: OccurrenceCandidate::from(contribution.identity()),
                symbol: contribution.address().clone(),
                source: Some(contribution.source().uri.clone()),
                scope: None,
            })
            .collect())
    }

    /// The visits of every contribution of the candidates `owner` names in this context, the
    /// starts of a walk from a ranked symbol.
    ///
    /// # Errors
    /// Returns the typed cause when the owner's language members cannot be read.
    pub fn owner_visits(
        &mut self,
        owner: &rift_protocol::identity::SymbolFqdn,
    ) -> Result<Vec<FlowVisit>, SymbolUnavailableReason> {
        let members = self.members(&owner.language())?;
        Ok(members
            .candidates
            .iter()
            .filter(|(candidate, _)| &candidate.owner == owner)
            .flat_map(|(_, positions)| positions.iter())
            .map(|position| members.visit(*position, None))
            .collect())
    }

    /// The visits a source endpoint selects: the contributions at exactly that source, or the
    /// innermost contributions holding it as a callable scope.
    ///
    /// # Errors
    /// Refuses a source outside this context, of an unknown file, or holding no contribution.
    pub fn source_visits(
        &mut self,
        source: &SourceAddress,
    ) -> Result<Vec<FlowVisit>, SymbolUnavailableReason> {
        self.scope_visits(Some(source), None)
    }

    fn scope_visits(
        &mut self,
        source: Option<&SourceAddress>,
        request: Option<&SymbolCandidatesParams>,
    ) -> Result<Vec<FlowVisit>, SymbolUnavailableReason> {
        let source = source.ok_or(SymbolUnavailableReason::Selection)?;
        let source = self
            .context
            .qualify_source(source)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let coordinate = local_coordinate(&source)?.ok_or(SymbolUnavailableReason::Selection)?;
        let language = self.file_language(&source)?;
        let members = self.members(&language)?;
        let exact = members
            .members
            .get(&coordinate)
            .map_or(&[][..], Vec::as_slice);
        let (positions, scope) = if exact.is_empty() {
            (members.owning(&coordinate), Some(source.clone()))
        } else {
            (exact, None)
        };
        let visits = positions
            .iter()
            .filter(|position| {
                request.is_none_or(|request| {
                    let contribution = &members.contributions[**position];
                    contribution.address() == &request.fqdn
                        && request
                            .binding
                            .as_ref()
                            .is_none_or(|binding| binding == contribution.identity().binding())
                })
            })
            .map(|position| members.visit(*position, scope.clone()))
            .collect::<Vec<_>>();
        if visits.is_empty() {
            return Err(SymbolUnavailableReason::NoResultsFound);
        }
        Ok(visits)
    }

    /// How many contributions and bindings share the address of `visit` in its language.
    #[must_use]
    pub fn choices(&self, visit: &FlowVisit) -> AddressChoices {
        self.languages
            .get(&String::from(visit.symbol.language()))
            .and_then(|members| members.addresses.get(&visit.symbol))
            .copied()
            .unwrap_or_default()
    }

    fn file_language(&self, source: &SourceAddress) -> Result<Language, SymbolUnavailableReason> {
        let SourceTarget::Path(path) = source.target() else {
            return Err(SymbolUnavailableReason::Selection);
        };
        let path =
            rift_core::ProjectPath::new(path).map_err(|_| SymbolUnavailableReason::Selection)?;
        let file = self
            .index
            .file(&path)
            .ok_or(SymbolUnavailableReason::Selection)?;
        Ok(file.syntax().language().clone())
    }
}

impl FlowEvidence for StaticFlowEvidence<'_> {
    fn claims(&mut self, visit: &FlowVisit) -> Result<VisitClaims, SymbolUnavailableReason> {
        let language = visit.symbol.language();
        self.members(&language)?;
        let members = &self.languages[&String::from(language)];
        let Some(positions) = members.candidates.get(&visit.candidate) else {
            return Ok(VisitClaims::default());
        };
        let mut claims = VisitClaims {
            records: Vec::new(),
            complete: members.complete,
        };
        for position in positions {
            let contribution = &members.contributions[*position];
            if visit
                .source
                .as_ref()
                .is_some_and(|source| &contribution.source().uri != source)
            {
                continue;
            }
            let Some(coordinate) = local_coordinate(&contribution.source().uri)? else {
                claims.complete = false;
                continue;
            };
            claims.complete &= self.index.static_call_evidence_complete_within(&coordinate);
            let calls = self.calls.get(&coordinate.0).map_or(&[][..], Vec::as_slice);
            for call in calls {
                self.owned_call(members, *position, call, &mut claims)?;
            }
        }
        Ok(claims)
    }
}

impl StaticFlowEvidence<'_> {
    /// Adds the claims of `call` when the member at `position` owns it. A call with no
    /// admitted target leaves the visit incomplete.
    fn owned_call(
        &self,
        members: &LanguageMembers,
        position: usize,
        call: &rift_analysis::StaticCall<'_>,
        claims: &mut VisitClaims,
    ) -> Result<(), SymbolUnavailableReason> {
        let at = super::coordinate(call.source);
        if !members.owning(&at).contains(&position) {
            return Ok(());
        }
        let owner = OccurrenceOwner::from(&members.contributions[position]);
        let targets = call
            .target_source
            .and_then(|target| members.members.get(&super::coordinate(target)))
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|target| &members.contributions[*target])
            .filter(|target| super::targets(call, target))
            .collect::<Vec<_>>();
        if targets.is_empty() {
            claims.complete = false;
        }
        for target in targets {
            let record: StoredOccurrence = call_record(
                call,
                Some(owner.clone()),
                target,
                &self.context,
                self.provider_revision,
            )?;
            claims.records.push(record);
        }
        Ok(())
    }
}
