//! Candidate assembly from established membership and complete resolver bindings.

use rift_core::{ContributionReference, PortableSymbolFacts};
use rift_protocol::{
    identity::{SourceAddress, SourceTarget, SymbolAddress, SymbolFqdn},
    read::{Pagination, SOURCE_READ_BYTES_MAX},
    symbol_read::{
        CandidateSymbol, SYMBOL_MAX_RESULTS, SYMBOL_SOURCES_MAX, SymbolBinding, SymbolCandidate,
        SymbolCandidatesParams, SymbolCandidatesResult, SymbolSource, SymbolSourceInclude,
        SymbolUnavailableReason,
    },
};
use std::collections::BTreeMap;

/// Stable owner, complete binding and provider-established candidate membership.
/// Public addresses and physical coordinates cannot replace this identity in graph reads.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SymbolCandidateIdentity {
    owner: SymbolFqdn,
    binding: SymbolBinding,
    member: ContributionReference,
}

impl SymbolCandidateIdentity {
    /// Captures an internal owner and the provider's stable representative for an established group.
    #[must_use]
    pub const fn new(
        owner: SymbolFqdn,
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
    pub const fn owner(&self) -> &SymbolFqdn {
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
                signatures: facts.signatures_slice().to_vec(),
                documentation: facts.documentation_blocks().to_vec(),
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
        use rift_protocol::{context::SelectionUnavailable, identity::SourceNamespace};
        for row in &mut self.contributions {
            let uri = &row.source.uri;
            if uri.namespace() != SourceNamespace::Local {
                continue;
            }
            context.accept_source(uri)?;
            let mut selected = SourceAddress::builder(SourceNamespace::Local, uri.target().clone());
            for key in [
                "project",
                "worktree",
                "submodule",
                "profile",
                "revision",
                "cached",
            ] {
                if let Some(value) = context.source().selector(key) {
                    selected = selected.selector(key, value);
                }
            }
            if let Some(range) = uri.range() {
                selected = selected.range(range.clone());
            }
            row.source.uri = selected
                .build()
                .map_err(|_| SelectionUnavailable::Unavailable)?;
        }
        Ok(self)
    }
    /// Pins local source metadata to the commit selected by the source-state reader.
    ///
    /// # Errors
    /// Refuses a source address whose state cannot carry the selected commit.
    pub fn at_local_revision(mut self, revision: &str) -> Result<Self, rift_error::RiftError> {
        use rift_protocol::identity::SourceNamespace;
        for row in &mut self.contributions {
            if row.source.uri.namespace() != SourceNamespace::Local {
                continue;
            }
            let uri = &row.source.uri;
            if uri.selector("cached").is_some()
                || uri
                    .selector("revision")
                    .is_some_and(|selected| selected != revision)
            {
                return rift_error::errors::server::read_unavailable()
                    .operation("symbols")
                    .detail("the source state conflicts with the selected revision")
                    .fail();
            }
            let mut selected = SourceAddress::builder(SourceNamespace::Local, uri.target().clone());
            for key in ["project", "worktree", "submodule", "profile"] {
                if let Some(value) = uri.selector(key) {
                    selected = selected.selector(key, value);
                }
            }
            selected = selected.selector("revision", revision);
            if let Some(range) = uri.range() {
                selected = selected.range(range.clone());
            }
            row.source.uri = selected.build()?;
        }
        Ok(self)
    }
    /// Retained locator metadata. Response cuts never remove entries from this inventory.
    pub fn contributions(&self) -> impl Iterator<Item = &CandidateContribution> {
        self.contributions.iter()
    }
    /// Original provider members belonging to this exact candidate, without address deduplication.
    pub fn candidate_contributions<'catalog>(
        &'catalog self,
        identity: &'catalog SymbolCandidateIdentity,
    ) -> impl Iterator<Item = &'catalog CandidateContribution> {
        self.contributions
            .iter()
            .filter(move |row| &row.identity == identity)
    }
    /// Resolves selected candidate identities for later graph reads.
    ///
    /// # Errors
    /// Refuses a source or complete binding that selects no contribution, or incomplete coverage.
    pub fn identities(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<&SymbolCandidateIdentity>, SymbolUnavailableReason> {
        Ok(self.selected(request, None)?.keys().copied().collect())
    }
    /// Reads selected candidates without dropping retained locator metadata.
    #[must_use]
    pub fn read(&self, request: &SymbolCandidatesParams) -> SymbolCandidatesResult {
        self.read_selected(request)
            .unwrap_or_else(|reason| SymbolCandidatesResult::unavailable(request, reason))
    }
    fn read_selected(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<SymbolCandidatesResult, SymbolUnavailableReason> {
        let valid_page =
            request.page > 0 && (1..=SYMBOL_MAX_RESULTS).contains(&request.max_results);
        if !valid_page {
            return Err(SymbolUnavailableReason::ResultBound);
        }
        let selected = self.selected(request, Some(SYMBOL_SOURCES_MAX))?;
        let pagination = Pagination::new(request.page, request.max_results, selected.len() as u64);
        let mut candidates = Vec::new();
        let byte_limit = usize::try_from(SOURCE_READ_BYTES_MAX)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        let page_limit = usize::try_from(request.max_results)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        let mut remaining = byte_limit;
        for (identity, contributions) in selected
            .into_iter()
            .skip(pagination.offset())
            .take(page_limit)
        {
            let candidate = project(identity, &contributions, request)?;
            let bytes = rift_protocol::message::encode_bounded(&candidate, remaining)
                .map_err(|_| SymbolUnavailableReason::ResultBound)?;
            remaining -= bytes.len();
            candidates.push(candidate);
        }
        let answer = SymbolCandidatesResult::Candidates {
            fqdn: request.fqdn.clone(),
            candidates,
            pagination,
        };
        rift_protocol::message::encode_bounded(&answer, byte_limit)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        Ok(answer)
    }
    fn selected<'catalog>(
        &'catalog self,
        request: &SymbolCandidatesParams,
        max_sources: Option<usize>,
    ) -> Result<
        BTreeMap<&'catalog SymbolCandidateIdentity, Vec<&'catalog CandidateContribution>>,
        SymbolUnavailableReason,
    > {
        let mut selected = BTreeMap::<_, Vec<_>>::new();
        let mut count = 0_usize;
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
            if request
                .source
                .as_ref()
                .is_some_and(|source| !source_matches(source, &contribution.source.uri))
            {
                continue;
            }
            if max_sources.is_some_and(|max| count >= max) {
                return Err(SymbolUnavailableReason::ResultBound);
            }
            count = count.saturating_add(1);
            selected
                .entry(&contribution.identity)
                .or_default()
                .push(contribution);
        }
        let explicit = request.source.is_some() || request.binding.is_some();
        if selected.is_empty() && explicit {
            return Err(SymbolUnavailableReason::Selection);
        }
        if !self.complete {
            return Err(SymbolUnavailableReason::InsufficientCoverage);
        }
        if selected.values().any(|rows| {
            rows.split_first()
                .is_some_and(|(first, rest)| rest.iter().any(|row| row.symbol != first.symbol))
        }) {
            return Err(SymbolUnavailableReason::InsufficientCoverage);
        }
        Ok(selected)
    }
}

fn project(
    identity: &SymbolCandidateIdentity,
    contributions: &[&CandidateContribution],
    request: &SymbolCandidatesParams,
) -> Result<SymbolCandidate, SymbolUnavailableReason> {
    let mut sources = BTreeMap::<(String, String), (SymbolSource, usize)>::new();
    let mut bytes = 0_usize;
    let byte_limit =
        usize::try_from(SOURCE_READ_BYTES_MAX).map_err(|_| SymbolUnavailableReason::ResultBound)?;
    for contribution in contributions {
        let source = &contribution.source;
        let signatures = if request.include.contains(&SymbolSourceInclude::Signatures) {
            source.signatures.as_slice()
        } else {
            &[]
        };
        let documentation = if request
            .include
            .contains(&SymbolSourceInclude::Documentation)
        {
            source.documentation.as_slice()
        } else {
            &[]
        };
        rift_protocol::message::encode_bounded(&(signatures, documentation), byte_limit)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        let (selected, size) = sources
            .entry((source.uri.to_string(), source.language.identity_segment()))
            .or_insert_with(|| {
                (
                    SymbolSource {
                        uri: source.uri.clone(),
                        language: source.language.clone(),
                        origin: source.origin.clone(),
                        signatures: Vec::new(),
                        documentation: Vec::new(),
                    },
                    0,
                )
            });
        if selected.origin != source.origin {
            return Err(SymbolUnavailableReason::InsufficientCoverage);
        }
        if request.include.contains(&SymbolSourceInclude::Signatures) {
            append_unique(&mut selected.signatures, &source.signatures);
        }
        if request
            .include
            .contains(&SymbolSourceInclude::Documentation)
        {
            append_unique(&mut selected.documentation, &source.documentation);
        }
        let encoded = rift_protocol::message::encode_bounded(selected, byte_limit)
            .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        bytes = bytes.saturating_sub(*size).saturating_add(encoded.len());
        *size = encoded.len();
        if bytes > byte_limit {
            return Err(SymbolUnavailableReason::ResultBound);
        }
    }
    Ok(SymbolCandidate {
        symbol: contributions[0].symbol.clone(),
        binding: (!identity.binding.is_empty()).then(|| identity.binding.clone()),
        sources: sources.into_values().map(|(source, _)| source).collect(),
    })
}
fn append_unique<T: Clone + PartialEq>(selected: &mut Vec<T>, values: &[T]) {
    for value in values {
        if !selected.contains(value) {
            selected.push(value.clone());
        }
    }
}
fn source_matches(request: &SourceAddress, source: &SourceAddress) -> bool {
    let same_target = match (request.target(), source.target()) {
        (SourceTarget::Path(left), SourceTarget::Path(right))
        | (SourceTarget::Key(left), SourceTarget::Key(right))
        | (SourceTarget::Url(left), SourceTarget::Url(right)) => left == right,
        _ => false,
    };
    request.namespace() == source.namespace()
        && same_target
        && [
            "project",
            "worktree",
            "submodule",
            "profile",
            "revision",
            "cached",
            "registry",
            "package",
            "artifact",
            "runtime",
            "host",
            "repository",
        ]
        .iter()
        .all(|key| {
            request
                .selector(key)
                .is_none_or(|value| source.selector(key) == Some(value))
        })
        && request
            .range()
            .is_none_or(|range| source.range() == Some(range))
}
#[cfg(test)]
mod tests;
