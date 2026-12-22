//! Candidate-bound occurrence publication, selection and portable grouping.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ContributionReference, ProviderId, ProviderSymbolId};
use rift_protocol::{
    context::{LocalContext, PublicationEvidence},
    identity::{SourceAddress, SourceNamespace, SymbolAddress},
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeKind, EdgeProvider, Pagination, TraversalDirection},
    symbol_read::{
        SYMBOL_MAX_RESULTS, SymbolBinding, SymbolCandidatesParams, SymbolUnavailableReason,
    },
};

use crate::{CandidateContribution, SymbolCandidateCatalog, SymbolCandidateIdentity};

type OriginalRows = BTreeMap<Vec<u8>, StoredOccurrence>;
type CandidateRows = BTreeMap<OccurrenceCandidate, OriginalRows>;

/// Converts stable internal candidate membership to its stored representation.
impl From<&SymbolCandidateIdentity> for OccurrenceCandidate {
    fn from(identity: &SymbolCandidateIdentity) -> Self {
        Self {
            owner: identity.owner().clone(),
            binding: identity.binding().clone(),
            provider: identity.member().provider().as_str().to_owned(),
            member: identity.member().symbol().as_str().to_owned(),
        }
    }
}

/// The candidate of a package or runtime symbol as its release publishes it: the symbol itself.
///
/// # Errors
/// Returns [`rift_error::RiftError`] when `symbol` is not a symbol address.
pub fn release_candidate(
    symbol: &SymbolAddress,
) -> Result<OccurrenceCandidate, rift_error::RiftError> {
    Ok(OccurrenceCandidate {
        owner: symbol.clone(),
        binding: SymbolBinding::default(),
        provider: "global".into(),
        member: ProviderSymbolId::for_symbol(symbol.as_str())?
            .as_str()
            .into(),
    })
}

/// Retains the exact admitted member and contribution selected by the candidate catalog.
impl From<&CandidateContribution> for OccurrenceOwner {
    fn from(contribution: &CandidateContribution) -> Self {
        Self {
            candidate: OccurrenceCandidate::from(contribution.identity()),
            symbol: contribution.address().clone(),
            provider: contribution.member().provider().as_str().to_owned(),
            member: contribution.member().symbol().as_str().to_owned(),
            source: contribution.source().uri.clone(),
        }
    }
}

fn identity(key: &OccurrenceCandidate) -> Result<SymbolCandidateIdentity, SymbolUnavailableReason> {
    let provider =
        ProviderId::new(&key.provider).map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    let member = ProviderSymbolId::new(&key.member)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    Ok(SymbolCandidateIdentity::new(
        key.owner.clone(),
        key.binding.clone(),
        ContributionReference::new(provider, member),
    ))
}

/// Context, provider and direction selection applied before grouping and paging.
#[derive(Clone, Debug)]
pub struct OccurrenceSelection {
    /// Original candidate request, including exact source and complete binding selectors.
    pub symbol: SymbolCandidatesParams,
    /// Direction relative to the selected candidate.
    pub direction: TraversalDirection,
    /// Selected providers. Empty selects every provider covered by the publication.
    pub providers: BTreeSet<EdgeProvider>,
    /// Selected portable kinds. Empty retains every exact claim, including unmapped kinds.
    pub kinds: BTreeSet<EdgeKind>,
}

/// One portable use and the indices of its compatible original provider records.
#[derive(Clone, Debug, PartialEq)]
pub struct PortableOccurrence {
    /// Portable relation established by these records, absent for an unmapped exact kind.
    pub kind: Option<EdgeKind>,
    /// Exact target evidence shared by this compatible group.
    pub target: OccurrenceTarget,
    /// Indices in the candidate's original record list. Disputed claims stay separate.
    pub records: Vec<usize>,
}

/// Adjacency of one selected candidate, including candidates with no edges.
#[derive(Clone, Debug)]
pub struct CandidateOccurrences {
    /// Stable candidate membership retained through selection.
    pub identity: SymbolCandidateIdentity,
    /// Exact selected contributions, before candidate paging.
    pub sources: Vec<SourceAddress>,
    /// Original provider claims, including ownerless incoming search uses.
    pub records: Vec<StoredOccurrence>,
    /// Compatible portable occurrences. Exact provider records remain independently readable.
    pub portable: Vec<PortableOccurrence>,
}

impl CandidateOccurrences {
    /// Groups original records for one admitted candidate and its selected contributions.
    ///
    /// # Errors
    /// Refuses inconsistent target evidence.
    pub fn from_records(
        candidate: &OccurrenceCandidate,
        sources: Vec<SourceAddress>,
        records: Vec<StoredOccurrence>,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let identity = identity(candidate)?;
        for row in &records {
            validate(row)?;
        }
        let portable = group(&records, context, &BTreeSet::new())?;
        Ok(Self {
            identity,
            sources,
            records,
            portable,
        })
    }
}

/// Selected candidate adjacency and its page after context and provider filtering.
#[derive(Clone, Debug)]
pub struct OccurrenceRead {
    /// Candidate page in deterministic identity order.
    pub candidates: Vec<CandidateOccurrences>,
    /// Page counts established after candidate and source selection.
    pub pagination: Pagination,
    /// Whether the selected providers covered every selected kind. Empty adjacency proves
    /// absence only when this holds.
    pub complete: bool,
}

/// Original occurrence records with explicit provider coverage, before any read projection.
/// A publication lives in memory for one read snapshot. Its producer derives it from the
/// analysis of that snapshot, so no stored form outlives the analysis it came from.
#[derive(Clone, Debug)]
pub struct OccurrencePublication {
    records: Vec<StoredOccurrence>,
    coverage: BTreeMap<EdgeProvider, bool>,
    context: LocalContext,
    evidence: PublicationEvidence,
}

impl OccurrencePublication {
    /// Admits every original record and the completeness established by each provider.
    ///
    /// # Errors
    /// Refuses invalid evidence or unrecorded providers.
    pub fn new(
        records: Vec<StoredOccurrence>,
        coverage: BTreeMap<EdgeProvider, bool>,
        context: LocalContext,
        evidence: PublicationEvidence,
    ) -> Result<Self, SymbolUnavailableReason> {
        for row in &records {
            validate(row)?;
            if !coverage.contains_key(&row.provider) {
                return Err(SymbolUnavailableReason::CorruptPublication);
            }
        }
        Ok(Self {
            records,
            coverage,
            context,
            evidence,
        })
    }

    /// Passes every original record through `retarget`, admitting the results.
    ///
    /// # Errors
    /// Refuses a record whose evidence or candidate is invalid after the change.
    pub fn map_records(
        mut self,
        retarget: impl FnMut(StoredOccurrence) -> StoredOccurrence,
    ) -> Result<Self, SymbolUnavailableReason> {
        self.records = self.records.into_iter().map(retarget).collect();
        for row in &self.records {
            validate(row)?;
        }
        Ok(self)
    }

    /// Original claims, without address projection or span deduplication.
    #[must_use]
    pub fn records(&self) -> &[StoredOccurrence] {
        &self.records
    }

    /// Validates the captured context and publication evidence before serving this publication.
    ///
    /// # Errors
    /// Refuses a different context or publication, including for empty results.
    pub fn accept_publication(
        &self,
        context: &LocalContext,
        evidence: &PublicationEvidence,
    ) -> Result<(), SymbolUnavailableReason> {
        if &self.context != context {
            return Err(SymbolUnavailableReason::Selection);
        }
        self.evidence
            .accept(evidence)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)
    }

    /// Selects exact candidate members before grouping and candidate paging.
    ///
    /// Providers outside the publication's coverage leave the read incomplete.
    ///
    /// # Errors
    /// Refuses unavailable candidate or source selection, another publication, and an invalid
    /// page.
    pub fn read(
        &self,
        catalog: &SymbolCandidateCatalog,
        context: &LocalContext,
        evidence: &PublicationEvidence,
        request: &OccurrenceSelection,
    ) -> Result<OccurrenceRead, SymbolUnavailableReason> {
        let page_valid = request.symbol.page > 0
            && (1..=SYMBOL_MAX_RESULTS).contains(&request.symbol.max_results);
        if !page_valid {
            return Err(SymbolUnavailableReason::ResultBound);
        }
        self.accept_publication(context, evidence)?;
        let complete = self.covers(&request.providers);
        let catalog = catalog
            .clone()
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let selected = catalog.selected_contributions(&request.symbol)?;
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        for contribution in selected {
            candidates
                .entry(contribution.identity())
                .or_default()
                .push(contribution);
        }
        let pagination = Pagination::new(
            request.symbol.page,
            request.symbol.max_results,
            candidates.len() as u64,
        );
        let mut rows = self.selected_records(&candidates, context, request)?;
        let page_limit = usize::try_from(request.symbol.max_results)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        let candidates = candidates
            .into_iter()
            .skip(pagination.offset())
            .take(page_limit)
            .map(|(identity, members)| {
                let rows = rows
                    .remove(&OccurrenceCandidate::from(identity))
                    .unwrap_or_default();
                let records = rows.into_values().collect::<Vec<_>>();
                let portable = group(&records, context, &request.kinds)?;
                Ok(CandidateOccurrences {
                    identity: identity.clone(),
                    sources: members
                        .iter()
                        .map(|member| member.source().uri.clone())
                        .collect(),
                    records,
                    portable,
                })
            })
            .collect::<Result<Vec<_>, SymbolUnavailableReason>>()?;
        Ok(OccurrenceRead {
            candidates,
            pagination,
            complete,
        })
    }

    fn selected_records(
        &self,
        candidates: &BTreeMap<&SymbolCandidateIdentity, Vec<&CandidateContribution>>,
        context: &LocalContext,
        request: &OccurrenceSelection,
    ) -> Result<CandidateRows, SymbolUnavailableReason> {
        let mut rows = CandidateRows::new();
        let members = candidates
            .iter()
            .map(|(identity, members)| (OccurrenceCandidate::from(*identity), (*identity, members)))
            .collect::<BTreeMap<_, _>>();
        let applicable = || {
            self.records
                .iter()
                .filter(|row| applicable_row(row, context, request))
        };
        for row in applicable() {
            let endpoint = match request.direction {
                TraversalDirection::In => Some(&row.target.candidate),
                TraversalDirection::Out => row.owner.as_ref().map(|owner| &owner.candidate),
            };
            let Some((identity, members)) = endpoint.and_then(|key| members.get(key)) else {
                continue;
            };
            if selected_row(row, identity, members, request) {
                retain_record(
                    rows.entry(OccurrenceCandidate::from(*identity))
                        .or_default(),
                    row,
                )?;
            }
        }
        // Competing claims at a selected physical occurrence follow its selected records. Claims
        // compare on their complete target evidence: candidate, source and callable scope.
        let mut physical = BTreeMap::<(String, String), BTreeMap<_, BTreeSet<_>>>::new();
        for (candidate, records) in &rows {
            for record in records.values() {
                physical
                    .entry(physical_key(record, context)?)
                    .or_default()
                    .entry(candidate.clone())
                    .or_default()
                    .insert((
                        record.target.candidate.clone(),
                        target_key(&record.target, context)?,
                    ));
            }
        }
        for row in applicable() {
            let Some(selected) = physical.get(&physical_key(row, context)?) else {
                continue;
            };
            let target = (
                row.target.candidate.clone(),
                target_key(&row.target, context)?,
            );
            for (candidate, targets) in selected {
                if !targets.contains(&target) {
                    let records = rows.entry(candidate.clone()).or_default();
                    retain_record(records, row)?;
                }
            }
        }
        Ok(rows)
    }

    fn covers(&self, providers: &BTreeSet<EdgeProvider>) -> bool {
        if providers.is_empty() {
            !self.coverage.is_empty() && self.coverage.values().all(|complete| *complete)
        } else {
            providers
                .iter()
                .all(|provider| self.coverage.get(provider) == Some(&true))
        }
    }
}

fn validate(row: &StoredOccurrence) -> Result<(), SymbolUnavailableReason> {
    if !row.has_valid_evidence() {
        return Err(SymbolUnavailableReason::CorruptPublication);
    }
    identity(&row.target.candidate)?;
    if let Some(owner) = &row.owner {
        identity(&owner.candidate)?;
        ProviderId::new(&owner.provider)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        ProviderSymbolId::new(&owner.member)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    }
    Ok(())
}

fn in_context(source: &SourceAddress, context: &LocalContext) -> bool {
    source.namespace() != SourceNamespace::Local || context.accept_source(source).is_ok()
}

fn physical_key(
    row: &StoredOccurrence,
    context: &LocalContext,
) -> Result<(String, String), SymbolUnavailableReason> {
    Ok((
        qualified(&row.source.without_range(), context)?,
        row.key.clone(),
    ))
}

/// Retains `row` once under its encoded claim.
fn retain_record(
    records: &mut OriginalRows,
    row: &StoredOccurrence,
) -> Result<(), SymbolUnavailableReason> {
    let key = serde_json::to_vec(row).map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    records.entry(key).or_insert_with(|| row.clone());
    Ok(())
}

fn applicable_row(
    row: &StoredOccurrence,
    context: &LocalContext,
    request: &OccurrenceSelection,
) -> bool {
    let provider = request.providers.is_empty() || request.providers.contains(&row.provider);
    let kind =
        request.kinds.is_empty() || row.kinds.iter().any(|kind| request.kinds.contains(kind));
    let source_context = in_context(&row.source, context)
        && row
            .owner
            .as_ref()
            .is_none_or(|owner| in_context(&owner.source, context))
        && row
            .target
            .source
            .as_ref()
            .is_none_or(|source| in_context(source, context))
        && row
            .target
            .scope
            .as_ref()
            .is_none_or(|source| in_context(source, context));
    provider && kind && source_context
}

fn selected_row(
    row: &StoredOccurrence,
    selected: &SymbolCandidateIdentity,
    members: &[&CandidateContribution],
    request: &OccurrenceSelection,
) -> bool {
    let key = OccurrenceCandidate::from(selected);
    match request.direction {
        TraversalDirection::Out => row.owner.as_ref().is_some_and(|owner| {
            owner.candidate == key
                && members.iter().any(|member| {
                    owner.provider == member.member().provider().as_str()
                        && owner.member == member.member().symbol().as_str()
                        && member.matches_source(&owner.source)
                })
        }),
        TraversalDirection::In => {
            row.target.candidate == key
                && row
                    .target
                    .source
                    .as_ref()
                    .is_none_or(|source| members.iter().any(|member| member.matches_source(source)))
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct GroupKey {
    source: String,
    occurrence: String,
    owner: Vec<u8>,
    candidate: OccurrenceCandidate,
    kind: Option<EdgeKind>,
}
type TargetKey = (Option<String>, Option<String>);
fn qualified(
    source: &SourceAddress,
    context: &LocalContext,
) -> Result<String, SymbolUnavailableReason> {
    context
        .qualify_source(source)
        .map(|source| source.to_string())
        .map_err(|_| SymbolUnavailableReason::Selection)
}
fn target_key(
    target: &OccurrenceTarget,
    context: &LocalContext,
) -> Result<TargetKey, SymbolUnavailableReason> {
    Ok((
        target
            .source
            .as_ref()
            .map(|source| qualified(source, context))
            .transpose()?,
        target
            .scope
            .as_ref()
            .map(|source| qualified(source, context))
            .transpose()?,
    ))
}
fn extends(richer: &TargetKey, partial: &TargetKey) -> bool {
    partial
        .0
        .as_ref()
        .is_none_or(|source| richer.0.as_ref() == Some(source))
        && partial
            .1
            .as_ref()
            .is_none_or(|scope| richer.1.as_ref() == Some(scope))
}

fn group(
    records: &[StoredOccurrence],
    context: &LocalContext,
    kinds: &BTreeSet<EdgeKind>,
) -> Result<Vec<PortableOccurrence>, SymbolUnavailableReason> {
    let mut groups = BTreeMap::<GroupKey, Vec<usize>>::new();
    for (index, row) in records.iter().enumerate() {
        let owner = serde_json::to_vec(
            &row.owner
                .as_ref()
                .map(|owner| {
                    qualified(&owner.source, context).map(|source| (&owner.candidate, source))
                })
                .transpose()?,
        )
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        for kind in row
            .kinds
            .iter()
            .copied()
            .map(Some)
            .chain(row.kinds.is_empty().then_some(None))
            .filter(|kind| kinds.is_empty() || kind.is_some_and(|kind| kinds.contains(&kind)))
        {
            groups
                .entry(GroupKey {
                    source: qualified(&row.source.without_range(), context)?,
                    occurrence: row.key.clone(),
                    owner: owner.clone(),
                    candidate: row.target.candidate.clone(),
                    kind,
                })
                .or_default()
                .push(index);
        }
    }
    let mut result = Vec::new();
    for (key, indices) in groups {
        group_targets(records, context, key.kind, &indices, &mut result)?;
    }
    Ok(result)
}

fn group_targets(
    records: &[StoredOccurrence],
    context: &LocalContext,
    kind: Option<EdgeKind>,
    indices: &[usize],
    result: &mut Vec<PortableOccurrence>,
) -> Result<(), SymbolUnavailableReason> {
    let targets = indices
        .iter()
        .map(|index| {
            target_key(&records[*index].target, context).map(|key| (key, &records[*index].target))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let maximal = targets
        .keys()
        .filter(|target| {
            !targets
                .keys()
                .any(|other| other != *target && extends(other, target))
        })
        .collect::<Vec<_>>();
    let mut selected = BTreeMap::<TargetKey, Vec<usize>>::new();
    for index in indices {
        let key = target_key(&records[*index].target, context)?;
        let mut compatible = maximal.iter().filter(|target| extends(target, &key));
        let first = compatible.next();
        let binding = match (first, compatible.next()) {
            (Some(only), None) => (*only).clone(),
            _ => key,
        };
        selected.entry(binding).or_default().push(*index);
    }
    result.extend(
        selected
            .into_iter()
            .map(|(target, records)| PortableOccurrence {
                kind,
                target: targets[&target].clone(),
                records,
            }),
    );
    Ok(())
}

#[cfg(test)]
mod tests;
