//! Candidate assembly from established membership and complete resolver bindings.

use rift_core::{ContributionReference, PortableSymbolFacts};
use rift_protocol::{
    identity::{SourceAddress, SymbolAddress},
    symbol_read::{
        CandidateSymbol, SYMBOL_MAX_RESULTS, SymbolBinding, SymbolCandidate,
        SymbolCandidatesParams, SymbolCandidatesResult, SymbolSource, SymbolSourceInclude,
        SymbolUnavailableReason,
    },
};
use std::collections::BTreeMap;

/// Stable owner, complete binding and provider-established candidate membership.
/// Public addresses and physical coordinates cannot replace this identity in graph reads.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SymbolCandidateIdentity {
    owner: SymbolAddress,
    binding: SymbolBinding,
    member: ContributionReference,
}

impl SymbolCandidateIdentity {
    /// Captures an internal owner and the provider's stable representative for an established group.
    #[must_use]
    pub const fn new(
        owner: SymbolAddress,
        binding: SymbolBinding,
        member: ContributionReference,
    ) -> Self {
        Self {
            owner,
            binding,
            member,
        }
    }
    /// Internal owner-qualified identity, independent of the public address.
    #[must_use]
    pub const fn owner(&self) -> &SymbolAddress {
        &self.owner
    }
    /// Complete resolver facts under which this candidate applies.
    #[must_use]
    pub const fn binding(&self) -> &SymbolBinding {
        &self.binding
    }
    /// Provider-established candidate membership, independent of publication ordinals.
    #[must_use]
    pub const fn member(&self) -> &ContributionReference {
        &self.member
    }
}

/// One admitted contribution and the candidate its provider established.
#[derive(Clone, Debug)]
pub struct CandidateContribution {
    identity: SymbolCandidateIdentity,
    member: ContributionReference,
    symbol: CandidateSymbol,
    source: SymbolSource,
}

impl CandidateContribution {
    /// Projects admitted facts with their exact candidate and source association.
    #[must_use]
    pub fn new(
        identity: SymbolCandidateIdentity,
        address: SymbolAddress,
        uri: SourceAddress,
        facts: &PortableSymbolFacts,
        origin: &rift_core::ContributionOrigin,
    ) -> Self {
        Self {
            member: identity.member().clone(),
            identity,
            symbol: CandidateSymbol {
                fqdn: address,
                name: facts.name().to_owned(),
                kind: facts.kind().clone(),
                kinds: facts.symbol_kinds().to_vec(),
            },
            source: SymbolSource {
                uri,
                language: facts.language().clone(),
                origin: super::AssembledSymbol::wire_origin(origin),
                line: None,
                visibility: facts.visibility_spelling().map(str::to_owned),
                signatures: facts.signatures_slice().to_vec(),
                documentation: facts.documentation_blocks().to_vec(),
                preview: None,
                lines: None,
            },
        }
    }
    /// Retains this source's provider member within the established candidate.
    #[must_use]
    pub fn with_member(mut self, member: ContributionReference) -> Self {
        self.member = member;
        self
    }
    /// Original provider member for source and graph reads within this candidate.
    #[must_use]
    pub const fn member(&self) -> &ContributionReference {
        &self.member
    }
    /// Uses the presentation facts established for the whole candidate.
    #[must_use]
    pub fn with_symbol(mut self, facts: &PortableSymbolFacts) -> Self {
        facts.name().clone_into(&mut self.symbol.name);
        self.symbol.kind = facts.kind().clone();
        self.symbol.kinds = facts.symbol_kinds().to_vec();
        self
    }
    /// Retains the captured source's syntax language independently of its logical owner.
    #[must_use]
    pub fn with_language(mut self, language: rift_protocol::read::Language) -> Self {
        self.source.language = language;
        self
    }
    /// Stable candidate identity used by graph continuation.
    #[must_use]
    pub const fn identity(&self) -> &SymbolCandidateIdentity {
        &self.identity
    }
    /// Retained locator metadata, including contributions outside a response bound.
    #[must_use]
    pub const fn source(&self) -> &SymbolSource {
        &self.source
    }
    /// Matches retained source metadata using the same selectors as candidate reads.
    #[must_use]
    pub fn matches_source(&self, source: &SourceAddress) -> bool {
        SymbolCandidatesParams::accepts_selected_source(source, &self.source.uri)
    }
    /// Portable categories of the candidate this contribution belongs to.
    #[must_use]
    pub fn source_kinds(&self) -> &[rift_protocol::read::SymbolKind] {
        &self.symbol.kinds
    }
    /// Portable symbol facts established for this candidate.
    #[must_use]
    pub const fn symbol(&self) -> &CandidateSymbol {
        &self.symbol
    }
    /// Public symbol address established by the language provider.
    #[must_use]
    pub const fn address(&self) -> &SymbolAddress {
        &self.symbol.fqdn
    }
}

/// Immutable admitted contribution inventory for one context.
/// Reads filter metadata before grouping, bounds, paging and projection.
#[derive(Clone, Debug)]
pub struct SymbolCandidateCatalog {
    contributions: Vec<CandidateContribution>,
    complete: bool,
}

impl SymbolCandidateCatalog {
    /// Takes an already bounded provider inventory and its exact-selection coverage.
    #[must_use]
    pub const fn new(contributions: Vec<CandidateContribution>, complete: bool) -> Self {
        Self {
            contributions,
            complete,
        }
    }
    /// Applies replay selectors established by the local source-state reader.
    ///
    /// # Errors
    /// Refuses a contribution whose explicit owner, resolver profile or state conflicts.
    pub fn in_local_context(
        mut self,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<Self, rift_protocol::context::SelectionUnavailable> {
        let mut files = BTreeMap::<String, SourceAddress>::new();
        for row in &mut self.contributions {
            let source = &row.source.uri;
            // Only an unqualified local path has no explicit selectors to check.
            if let (Some(path), Some(range)) = (source.local_path(), source.range()) {
                let file = if let Some(file) = files.get(path) {
                    file
                } else {
                    let qualified = context.qualify_source(source)?;
                    files.entry(path.to_owned()).or_insert(qualified)
                };
                row.source.uri = file
                    .with_range(range.clone())
                    .map_err(|_| rift_protocol::context::SelectionUnavailable::Unavailable)?;
            } else {
                row.source.uri = context.qualify_source(source)?;
            }
        }
        Ok(self)
    }
    /// Whether every declaration of the address's language has identity, so the
    /// candidates found are all of them. Reads answer the candidates found either way.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.complete
    }
    /// Every retained contribution, before selection.
    pub fn contributions(&self) -> impl Iterator<Item = &CandidateContribution> {
        self.contributions.iter()
    }
    /// Takes the contributions in catalog order.
    pub fn into_contributions(self) -> impl Iterator<Item = CandidateContribution> {
        self.contributions.into_iter()
    }

    /// Retains selected original members before candidate paging, under the symbol source bound.
    ///
    /// # Errors
    /// Refuses the same source, binding and source-count failures as candidate reads.
    pub fn selected_contributions(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<&CandidateContribution>, SymbolUnavailableReason> {
        Ok(self.selected(request)?.into_values().flatten().collect())
    }
    /// Reads selected candidates without dropping retained locator metadata.
    ///
    /// # Errors
    /// Refuses invalid selections, incomplete publications and invalid page bounds.
    pub fn read(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<SymbolCandidatesResult, SymbolUnavailableReason> {
        self.read_selected(request, project)
    }
    fn read_selected(
        &self,
        request: &SymbolCandidatesParams,
        mut project: impl FnMut(
            &SymbolCandidateIdentity,
            &[Vec<&CandidateContribution>],
            &SymbolCandidatesParams,
        ) -> Result<SymbolCandidate, SymbolUnavailableReason>,
    ) -> Result<SymbolCandidatesResult, SymbolUnavailableReason> {
        let valid_page =
            request.page > 0 && (1..=SYMBOL_MAX_RESULTS).contains(&request.max_results);
        if !valid_page {
            return Err(SymbolUnavailableReason::ResultBound);
        }
        let candidates = self
            .selected(request)?
            .into_iter()
            .map(|(identity, contributions)| (identity, source_groups(contributions)))
            .collect::<Vec<_>>();
        let total = candidates
            .iter()
            .map(|(_, sources)| sources.len())
            .sum::<usize>();
        let pagination =
            rift_protocol::read::Pagination::new(request.page, request.max_results, total as u64);
        let mut skipped = pagination.offset();
        let mut remaining = usize::try_from(request.max_results).unwrap_or(usize::MAX);
        let mut page = Vec::new();
        for (identity, sources) in candidates {
            if skipped >= sources.len() {
                skipped -= sources.len();
                continue;
            }
            if remaining == 0 {
                break;
            }
            let taken = (sources.len() - skipped).min(remaining);
            page.push(project(
                identity,
                &sources[skipped..skipped + taken],
                request,
            )?);
            skipped = 0;
            remaining -= taken;
        }
        Ok(SymbolCandidatesResult {
            fqdn: request.fqdn.clone(),
            candidates: page,
            pagination,
            undeclared: false,
            library: None,
            unreadable: None,
            closest: Vec::new(),
        })
    }
    fn selected<'catalog>(
        &'catalog self,
        request: &SymbolCandidatesParams,
    ) -> Result<
        BTreeMap<&'catalog SymbolCandidateIdentity, Vec<&'catalog CandidateContribution>>,
        SymbolUnavailableReason,
    > {
        let mut selected = BTreeMap::<_, Vec<_>>::new();
        for contribution in &self.contributions {
            if contribution.symbol.fqdn != request.fqdn {
                continue;
            }
            if request
                .binding
                .as_ref()
                .is_some_and(|binding| binding != contribution.identity.binding())
            {
                continue;
            }
            if !request.accepts_source(&contribution.source.uri) {
                continue;
            }
            selected
                .entry(&contribution.identity)
                .or_default()
                .push(contribution);
        }
        let explicit = request.source.is_some() || request.binding.is_some();
        if selected.is_empty() && explicit {
            return Err(SymbolUnavailableReason::Selection);
        }
        if selected.values().any(|rows| {
            rows.split_first()
                .is_some_and(|(first, rest)| rest.iter().any(|row| row.symbol != first.symbol))
        }) {
            return Err(SymbolUnavailableReason::NoResultsFound);
        }
        Ok(selected)
    }
}

fn source_groups(contributions: Vec<&CandidateContribution>) -> Vec<Vec<&CandidateContribution>> {
    let mut sources = BTreeMap::<_, Vec<_>>::new();
    for contribution in contributions {
        let source = &contribution.source;
        sources
            .entry((
                source.uri.without_range().to_string(),
                source.uri.range().map(|range| (range.start, range.end)),
                source.language.identity_segment(),
            ))
            .or_default()
            .push(contribution);
    }
    sources.into_values().collect()
}

fn project(
    identity: &SymbolCandidateIdentity,
    sources: &[Vec<&CandidateContribution>],
    request: &SymbolCandidatesParams,
) -> Result<SymbolCandidate, SymbolUnavailableReason> {
    let signatures = request.include.contains(&SymbolSourceInclude::Signatures);
    let documentation = request
        .include
        .contains(&SymbolSourceInclude::Documentation);
    let mut projected = Vec::with_capacity(sources.len());
    for contributions in sources {
        let source = &contributions[0].source;
        let mut selected = SymbolSource {
            uri: source.uri.clone(),
            language: source.language.clone(),
            origin: source.origin.clone(),
            line: source.line,
            visibility: source.visibility.clone(),
            signatures: Vec::new(),
            documentation: Vec::new(),
            preview: None,
            lines: None,
        };
        for contribution in contributions {
            let source = &contribution.source;
            if selected.origin != source.origin {
                return Err(SymbolUnavailableReason::NoResultsFound);
            }
            if signatures {
                append_unique(&mut selected.signatures, &source.signatures);
            }
            if documentation {
                append_unique(&mut selected.documentation, &source.documentation);
            }
        }
        projected.push(selected);
    }
    Ok(SymbolCandidate {
        symbol: sources[0][0].symbol.clone(),
        binding: (!identity.binding.is_empty()).then(|| identity.binding.clone()),
        sources: projected,
    })
}
fn append_unique<T: Clone + PartialEq>(selected: &mut Vec<T>, values: &[T]) {
    for value in values {
        if !selected.contains(value) {
            selected.push(value.clone());
        }
    }
}
#[cfg(test)]
mod tests;
