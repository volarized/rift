//! Candidate-bound occurrence publication, selection and portable grouping.

use std::borrow::Cow;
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

type OriginalRows<'a> = BTreeMap<Vec<u8>, Vec<&'a StoredOccurrence>>;
type CandidateRows<'a> = BTreeMap<&'a OccurrenceCandidate, OriginalRows<'a>>;

#[cfg(test)]
thread_local! {
    static SITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENCODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static QUALIFIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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

    /// Retargets while the caller waits, refusing rather than returning a partial publication.
    ///
    /// # Errors
    /// Refuses cancelled work and invalid records.
    pub fn map_records_cancellable(
        mut self,
        mut retarget: impl FnMut(StoredOccurrence) -> StoredOccurrence,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, SymbolUnavailableReason> {
        let mut records = Vec::with_capacity(self.records.len());
        for row in self.records {
            if cancelled() {
                return Err(SymbolUnavailableReason::ReadFailed);
            }
            let row = retarget(row);
            validate(&row)?;
            records.push(row);
        }
        self.records = records;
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
                let records = ordered_records(rows)?;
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
    ) -> Result<CandidateRows<'_>, SymbolUnavailableReason> {
        let mut rows = CandidateRows::new();
        let members = candidates
            .iter()
            .map(|(identity, members)| (OccurrenceCandidate::from(*identity), members))
            .collect::<BTreeMap<_, _>>();
        let mut physical = BTreeMap::<_, Vec<_>>::new();
        // Keep only the gaps between selected rows. Each gap borrows a slice
        // regardless of how many unrelated calls it contains.
        let mut gaps = Vec::new();
        let mut start = 0;
        for (index, row) in self.records.iter().enumerate() {
            let endpoint = match request.direction {
                TraversalDirection::In => Some(&row.target.candidate),
                TraversalDirection::Out => row.owner.as_ref().map(|owner| &owner.candidate),
            };
            let Some(candidate) = endpoint.filter(|&key| {
                members
                    .get(key)
                    .is_some_and(|held| selected_row(row, held, request))
            }) else {
                continue;
            };
            if !applicable_row(row, context, request) {
                continue;
            }
            if start < index {
                gaps.push(&self.records[start..index]);
            }
            start = index + 1;
            physical
                .entry((unit_key(&row.source, context)?, &row.key))
                .or_default()
                .push((row, Some(candidate)));
        }

        // A competing claim can precede the selected one. Only a selected
        // site can admit it, and each row enters its site at most once.
        if !physical.is_empty() {
            for row in gaps.into_iter().flatten().chain(&self.records[start..]) {
                if applicable_row(row, context, request)
                    && let Some(claims) =
                        physical.get_mut(&(unit_key(&row.source, context)?, &row.key))
                {
                    claims.push((row, None));
                }
            }
        }
        #[cfg(test)]
        SITES.set(physical.len());

        for claims in physical.into_values() {
            // If every claim selects the same candidate, it already has every
            // competing claim, including the other ranges of the same call.
            if let Some(candidate) = claims[0].1
                && claims
                    .iter()
                    .all(|(_, selected)| *selected == Some(candidate))
            {
                let records = rows.entry(candidate).or_default();
                for (row, _) in claims {
                    retain_record(records, row)?;
                }
                continue;
            }
            // Each selected candidate also keeps claims with different target evidence.
            let mut selected = BTreeMap::<_, BTreeSet<_>>::new();
            let mut targets = Vec::new();
            for (row, candidate) in claims {
                let target = (&row.target.candidate, target_key(&row.target, context)?);
                if let Some(candidate) = candidate {
                    retain_record(rows.entry(candidate).or_default(), row)?;
                    selected
                        .entry(candidate)
                        .or_default()
                        .insert(target.clone());
                }
                targets.push((row, target));
            }
            for (candidate, held) in selected {
                let records = rows.entry(candidate).or_default();
                for (row, target) in &targets {
                    if !held.contains(target) {
                        retain_record(records, row)?;
                    }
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
        if owner.provider != owner.candidate.provider {
            ProviderId::new(&owner.provider)
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        }
        if owner.member != owner.candidate.member {
            ProviderSymbolId::new(&owner.member)
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        }
    }
    Ok(())
}

fn in_context(source: &SourceAddress, context: &LocalContext) -> bool {
    source.namespace() != SourceNamespace::Local || context.accept_source(source).is_ok()
}

/// Groups claims by the encoded source, the first field of an encoded record.
fn retain_record<'a>(
    records: &mut OriginalRows<'a>,
    row: &'a StoredOccurrence,
) -> Result<(), SymbolUnavailableReason> {
    let source =
        serde_json::to_vec(&row.source).map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    records.entry(source).or_default().push(row);
    Ok(())
}

/// Claims are ordered by their encoded fields. After the source come the key,
/// owner, target and exact kind. When the endpoints and key agree, the kind
/// sorts as plain text because its alphabet needs no JSON escapes.
fn ordered_records(
    rows: OriginalRows<'_>,
) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
    let mut records = Vec::with_capacity(rows.len());
    for mut claims in rows.into_values() {
        let first = claims[0];
        if claims.len() == 1 {
            records.push(first.clone());
        } else if claims.iter().all(|row| {
            row.key == first.key && row.owner == first.owner && row.target == first.target
        }) {
            claims.sort_by(|left, right| left.kind.0.cmp(&right.kind.0));
            for group in claims.chunk_by(|left, right| left.kind == right.kind) {
                append_distinct(group, &mut records)?;
            }
        } else {
            append_distinct(&claims, &mut records)?;
        }
    }
    Ok(records)
}

/// Keeps the first copy of each claim in encoded order.
fn append_distinct(
    claims: &[&StoredOccurrence],
    records: &mut Vec<StoredOccurrence>,
) -> Result<(), SymbolUnavailableReason> {
    if let [only] = claims {
        records.push((*only).clone());
        return Ok(());
    }
    let mut distinct = BTreeMap::new();
    for &row in claims {
        #[cfg(test)]
        ENCODED.set(ENCODED.get() + 1);
        let key =
            serde_json::to_vec(row).map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        distinct.entry(key).or_insert(row);
    }
    records.extend(distinct.into_values().cloned());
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
    members: &[&CandidateContribution],
    request: &OccurrenceSelection,
) -> bool {
    match request.direction {
        TraversalDirection::Out => row.owner.as_ref().is_some_and(|owner| {
            members.iter().any(|member| {
                owner.provider == member.member().provider().as_str()
                    && owner.member == member.member().symbol().as_str()
                    && member.matches_source(&owner.source)
            })
        }),
        TraversalDirection::In => row
            .target
            .source
            .as_ref()
            .is_none_or(|source| members.iter().any(|member| member.matches_source(source))),
    }
}

type TargetKey<'a> = (Option<Cow<'a, str>>, Option<Cow<'a, str>>);

fn qualified<'a>(
    source: &'a SourceAddress,
    context: &LocalContext,
    spelling: fn(&SourceAddress) -> &str,
) -> Result<Cow<'a, str>, SymbolUnavailableReason> {
    if context.is_qualified(source) {
        return Ok(Cow::Borrowed(spelling(source)));
    }
    #[cfg(test)]
    QUALIFIED.set(QUALIFIED.get() + 1);
    context
        .qualify_source(source)
        .map(|source| Cow::Owned(spelling(&source).to_owned()))
        .map_err(|_| SymbolUnavailableReason::Selection)
}

fn unit_key<'a>(
    source: &'a SourceAddress,
    context: &LocalContext,
) -> Result<Cow<'a, str>, SymbolUnavailableReason> {
    qualified(source, context, SourceAddress::unit_str)
}

fn target_key<'a>(
    target: &'a OccurrenceTarget,
    context: &LocalContext,
) -> Result<TargetKey<'a>, SymbolUnavailableReason> {
    let key = |source| qualified(source, context, SourceAddress::as_str);
    Ok((
        target.source.as_ref().map(key).transpose()?,
        target.scope.as_ref().map(key).transpose()?,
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
    let mut places = BTreeMap::<_, Vec<_>>::new();
    for (index, row) in records.iter().enumerate() {
        let owner = row
            .owner
            .as_ref()
            .map(|owner| {
                qualified(&owner.source, context, SourceAddress::as_str)
                    .map(|source| (&owner.candidate, source))
            })
            .transpose()?;
        let place = (unit_key(&row.source, context)?, &row.key);
        places.entry(place).or_default().push((index, owner));
    }
    let mut result = Vec::new();
    for claims in places.into_values() {
        // Only different owners of the same physical use need an encoded order.
        let shared = claims.iter().any(|(_, owner)| *owner != claims[0].1);
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (index, owner) in claims {
            let owner = if shared {
                serde_json::to_vec(&owner)
                    .map_err(|_| SymbolUnavailableReason::CorruptPublication)?
            } else {
                Vec::new()
            };
            let row = &records[index];
            for kind in row
                .kinds
                .iter()
                .copied()
                .map(Some)
                .chain(row.kinds.is_empty().then_some(None))
                .filter(|kind| kinds.is_empty() || kind.is_some_and(|kind| kinds.contains(&kind)))
            {
                groups
                    .entry((owner.clone(), &row.target.candidate, kind))
                    .or_default()
                    .push(index);
            }
        }
        for ((_, _, kind), indices) in groups {
            group_targets(records, context, kind, indices, &mut result)?;
        }
    }
    Ok(result)
}

fn group_targets(
    records: &[StoredOccurrence],
    context: &LocalContext,
    kind: Option<EdgeKind>,
    indices: Vec<usize>,
    result: &mut Vec<PortableOccurrence>,
) -> Result<(), SymbolUnavailableReason> {
    let mut keys = Vec::with_capacity(indices.len());
    let mut targets = BTreeMap::new();
    for &index in &indices {
        let target = &records[index].target;
        let key = target_key(target, context)?;
        targets.insert(key.clone(), target);
        keys.push(key);
    }
    if targets.len() == 1
        && let Some(&target) = targets.values().next()
    {
        result.push(PortableOccurrence {
            kind,
            target: target.clone(),
            records: indices,
        });
        return Ok(());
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
    for (index, key) in indices.into_iter().zip(keys) {
        let mut compatible = maximal.iter().filter(|target| extends(target, &key));
        let first = compatible.next();
        let binding = match (first, compatible.next()) {
            (Some(only), None) => (*only).clone(),
            _ => key,
        };
        selected.entry(binding).or_default().push(index);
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
