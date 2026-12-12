//! Candidate-bound occurrence publication, selection and portable grouping.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ContributionReference, ProviderId, ProviderSymbolId};
use rift_protocol::{
    context::{LocalContext, PublicationEvidence},
    identity::{SourceAddress, SourceNamespace},
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeKind, EdgeProvider, Pagination, TraversalDirection},
    symbol_read::{SYMBOL_MAX_RESULTS, SymbolCandidatesParams, SymbolUnavailableReason},
};

use crate::{
    CandidateContribution, PublicationLimits, SymbolCandidateCatalog, SymbolCandidateIdentity,
};

/// Maximum encoded occurrence publication, including original provider records.
pub const OCCURRENCE_PUBLICATION_BYTES_MAX: usize = 64 * 1024 * 1024;
/// Most competing exact target coordinates retained for one portable occurrence.
pub const OCCURRENCE_TARGETS_MAX: usize = 256;
const FORMAT: &[u8] = b"rift-occurrences\x02";
type OriginalRows = BTreeMap<Vec<u8>, (StoredOccurrence, bool)>;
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

/// Retains the exact admitted member and contribution selected by the candidate catalog.
impl From<&CandidateContribution> for OccurrenceOwner {
    fn from(contribution: &CandidateContribution) -> Self {
        Self {
            candidate: OccurrenceCandidate::from(contribution.identity()),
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
    /// Portable relation established by these records.
    pub kind: EdgeKind,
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
    /// Indices of records matching this candidate and source selection. Other records retain competing candidates for the same physical use.
    pub selected: Vec<usize>,
    /// Compatible portable occurrences. Exact provider records remain independently readable.
    pub portable: Vec<PortableOccurrence>,
}

/// Selected candidate adjacency and its page after context and provider filtering.
#[derive(Clone, Debug)]
pub struct OccurrenceRead {
    /// Candidate page in deterministic identity order.
    pub candidates: Vec<CandidateOccurrences>,
    /// Page counts established after candidate and source selection.
    pub pagination: Pagination,
}

/// Original occurrence records with explicit provider coverage, before any read projection.
#[derive(Clone, Debug)]
pub struct OccurrencePublication {
    records: Vec<StoredOccurrence>,
    coverage: BTreeMap<EdgeProvider, bool>,
    context: LocalContext,
    evidence: PublicationEvidence,
    kinds: BTreeSet<EdgeKind>,
}

impl OccurrencePublication {
    /// Admits bounded original records and the completeness established by each provider.
    ///
    /// # Errors
    /// Refuses invalid evidence, unrecorded providers or publication count and byte bounds.
    pub fn new(
        records: Vec<StoredOccurrence>,
        coverage: BTreeMap<EdgeProvider, bool>,
        context: LocalContext,
        evidence: PublicationEvidence,
        limits: PublicationLimits,
    ) -> Result<Self, SymbolUnavailableReason> {
        Self::new_for_kinds(
            records,
            coverage,
            context,
            evidence,
            limits,
            BTreeSet::new(),
        )
    }

    /// Admits a publication restricted to explicitly requested portable kinds.
    /// An empty kind set retains the unrestricted provider contract.
    ///
    /// # Errors
    /// Returns the same admission failures as [`Self::new`].
    pub fn new_for_kinds(
        records: Vec<StoredOccurrence>,
        coverage: BTreeMap<EdgeProvider, bool>,
        context: LocalContext,
        evidence: PublicationEvidence,
        limits: PublicationLimits,
        kinds: BTreeSet<EdgeKind>,
    ) -> Result<Self, SymbolUnavailableReason> {
        if records.len() > limits.contributions_per_provider_max() {
            return Err(SymbolUnavailableReason::ResultBound);
        }
        for row in &records {
            validate(row)?;
            if !coverage.contains_key(&row.provider) {
                return Err(SymbolUnavailableReason::InsufficientCoverage);
            }
        }
        let publication = Self {
            records,
            coverage,
            context,
            evidence,
            kinds,
        };
        publication.encode()?;
        Ok(publication)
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
            .map_err(|_| SymbolUnavailableReason::InsufficientCoverage)
    }

    /// Encodes this exact storage format. No earlier format is accepted by the reader.
    ///
    /// # Errors
    /// Refuses a publication beyond the encoded byte bound.
    pub fn encode(&self) -> Result<Vec<u8>, SymbolUnavailableReason> {
        let payload = rift_protocol::message::encode_bounded(
            &(
                self.context.source(),
                self.context.inputs(),
                &self.evidence,
                &self.coverage,
                &self.kinds,
                &self.records,
            ),
            OCCURRENCE_PUBLICATION_BYTES_MAX - FORMAT.len(),
        )
        .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        let mut bytes = Vec::with_capacity(FORMAT.len() + payload.len());
        bytes.extend_from_slice(FORMAT);
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }

    /// Restores original records only under this exact format identity and current admission limits.
    ///
    /// # Errors
    /// Refuses old formats, malformed records and admission bounds without reconstructing rows.
    pub fn decode(
        bytes: &[u8],
        limits: PublicationLimits,
    ) -> Result<Self, SymbolUnavailableReason> {
        if bytes.len() > OCCURRENCE_PUBLICATION_BYTES_MAX {
            return Err(SymbolUnavailableReason::ResultBound);
        }
        let payload = bytes
            .strip_prefix(FORMAT)
            .ok_or(SymbolUnavailableReason::CorruptPublication)?;
        let (source, inputs, evidence, coverage, kinds, records) = serde_json::from_slice(payload)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let context = LocalContext::capture(source, inputs)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        Self::new_for_kinds(records, coverage, context, evidence, limits, kinds)
    }

    /// Selects exact candidate members before grouping, bounds and candidate paging.
    ///
    /// # Errors
    /// Refuses unavailable candidate/source selection, incomplete provider coverage or result bounds.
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
        if !self.kinds.is_empty()
            && (request.kinds.is_empty() || !request.kinds.is_subset(&self.kinds))
        {
            return Err(SymbolUnavailableReason::InsufficientCoverage);
        }
        self.accept_coverage(&request.providers)?;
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
                let selected = rows
                    .values()
                    .enumerate()
                    .filter_map(|(index, (_, selected))| selected.then_some(index))
                    .collect();
                let records = rows.into_values().map(|(row, _)| row).collect::<Vec<_>>();
                let portable = group(&records, context, &request.kinds)?;
                Ok(CandidateOccurrences {
                    identity: identity.clone(),
                    sources: members
                        .iter()
                        .map(|member| member.source().uri.clone())
                        .collect(),
                    records,
                    portable,
                    selected,
                })
            })
            .collect::<Result<Vec<_>, SymbolUnavailableReason>>()?;
        Ok(OccurrenceRead {
            candidates,
            pagination,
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
        let mut claims = BTreeMap::<(String, String), BTreeMap<Vec<u8>, &StoredOccurrence>>::new();
        let mut remaining = OCCURRENCE_PUBLICATION_BYTES_MAX;
        for row in self
            .records
            .iter()
            .filter(|row| applicable_row(row, context, request))
        {
            let encoded =
                rift_protocol::message::encode_bounded(row, OCCURRENCE_PUBLICATION_BYTES_MAX)
                    .map_err(|_| SymbolUnavailableReason::ResultBound)?;
            claims
                .entry(physical_key(row, context)?)
                .or_default()
                .insert(encoded.clone(), row);
            let endpoint = match request.direction {
                TraversalDirection::In => Some(&row.target.candidate),
                TraversalDirection::Out => row.owner.as_ref().map(|owner| &owner.candidate),
            };
            let Some((identity, members)) = endpoint.and_then(|key| members.get(key)) else {
                continue;
            };
            if request.direction == TraversalDirection::In
                && request.symbol.source.is_some()
                && row.target.source.is_none()
            {
                return Err(SymbolUnavailableReason::InsufficientCoverage);
            }
            if selected_row(row, identity, members, request) {
                retain_record(
                    rows.entry(OccurrenceCandidate::from(*identity))
                        .or_default(),
                    &encoded,
                    row,
                    true,
                    &mut remaining,
                )?;
            }
        }
        for records in rows.values_mut() {
            let mut selected = BTreeMap::<(String, String), BTreeSet<OccurrenceCandidate>>::new();
            for (record, _) in records.values() {
                selected
                    .entry(physical_key(record, context)?)
                    .or_default()
                    .insert(record.target.candidate.clone());
            }
            for (key, targets) in selected {
                for (encoded, row) in &claims[&key] {
                    if !targets.contains(&row.target.candidate) {
                        retain_record(records, encoded, row, false, &mut remaining)?;
                    }
                }
            }
        }
        Ok(rows)
    }

    fn accept_coverage(
        &self,
        providers: &BTreeSet<EdgeProvider>,
    ) -> Result<(), SymbolUnavailableReason> {
        let complete = if providers.is_empty() {
            !self.coverage.is_empty() && self.coverage.values().all(|complete| *complete)
        } else {
            providers
                .iter()
                .all(|provider| self.coverage.get(provider) == Some(&true))
        };
        if complete {
            Ok(())
        } else {
            Err(SymbolUnavailableReason::InsufficientCoverage)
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

fn retain_record(
    records: &mut OriginalRows,
    key: &[u8],
    row: &StoredOccurrence,
    selected: bool,
    remaining: &mut usize,
) -> Result<(), SymbolUnavailableReason> {
    if let Some((_, retained)) = records.get_mut(key) {
        *retained |= selected;
        return Ok(());
    }
    *remaining = remaining
        .checked_sub(key.len())
        .ok_or(SymbolUnavailableReason::ResultBound)?;
    records.insert(key.to_vec(), (row.clone(), selected));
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
    kind: EdgeKind,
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
        let owner = rift_protocol::message::encode_bounded(
            &row.owner
                .as_ref()
                .map(|owner| {
                    qualified(&owner.source, context).map(|source| (&owner.candidate, source))
                })
                .transpose()?,
            OCCURRENCE_PUBLICATION_BYTES_MAX,
        )
        .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        for kind in row
            .kinds
            .iter()
            .filter(|kind| kinds.is_empty() || kinds.contains(kind))
        {
            groups
                .entry(GroupKey {
                    source: qualified(&row.source.without_range(), context)?,
                    occurrence: row.key.clone(),
                    owner: owner.clone(),
                    candidate: row.target.candidate.clone(),
                    kind: *kind,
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
    kind: EdgeKind,
    indices: &[usize],
    result: &mut Vec<PortableOccurrence>,
) -> Result<(), SymbolUnavailableReason> {
    let targets = indices
        .iter()
        .map(|index| {
            target_key(&records[*index].target, context).map(|key| (key, &records[*index].target))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    if targets.len() > OCCURRENCE_TARGETS_MAX {
        return Err(SymbolUnavailableReason::ResultBound);
    }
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
