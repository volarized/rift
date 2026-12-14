//! Candidate facts and selected source syntax for remote graph reads.
use super::super::super::ResolvedWorkspace;
use super::{RiftMcp, edges::coverage_failure, unavailable};
use rift_error::RiftError;
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::mcp_symbol::SymbolsParams;
use rift_protocol::read::Symbol;
use rift_protocol::revision::Revision;
use rift_protocol::search_read::SearchUnavailable;
use rift_protocol::symbol_read::SymbolAddresses;
use rift_protocol::symbol_read::{
    SYMBOL_MAX_RESULTS, SymbolCandidate, SymbolCandidatesResult, SymbolUnavailableReason,
};
use rift_search::sparql::{
    GraphDatasetBuilder, GraphFact, GraphQuery, RevisionIri, SymbolAddress, SymbolSelection,
    SyntaxLocation,
};

pub(super) struct ExactFacts {
    revision: RevisionIri,
    symbol: Option<Symbol>,
    sources: Vec<crate::global::SelectedSource>,
    source: bool,
    pub(super) publication: rift_protocol::context::PublicationAgreement,
}
impl ExactFacts {
    pub(super) fn project(&self, dataset: &mut GraphDatasetBuilder) -> Result<(), RiftError> {
        let Some(symbol) = &self.symbol else {
            return Ok(());
        };
        let id = symbol.fqdn.as_ref().ok_or_else(coverage_failure)?;
        dataset.insert(GraphFact::SymbolDetails {
            address: SymbolAddress::Established(id),
            name: &symbol.name,
            kind: &symbol.kind.0,
            language: &symbol.language,
            revision: &self.revision,
        })?;
        for selected in &self.sources {
            for span in &selected.spans {
                dataset.insert_contribution_syntax(
                    id,
                    &self.revision,
                    SyntaxLocation {
                        unit: &span.unit,
                        range: &span.range,
                    },
                    &selected.read,
                    self.source,
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn selected_symbol(query: &GraphQuery) -> Option<&str> {
    let selection = query
        .syntax_element_selection()
        .map(|selected| selected.symbols)
        .or_else(|| query.history_selection())
        .or_else(|| query.symbol_selection());
    match selection {
        Some(SymbolSelection::Identified(id)) => Some(id),
        _ => None,
    }
}

impl RiftMcp {
    pub(super) async fn acquire_exact_graph(
        &self,
        resolved: &ResolvedWorkspace,
        query: &GraphQuery,
        requested_revision: Option<&Revision>,
    ) -> Result<Result<Option<ExactFacts>, SearchUnavailable>, RiftError> {
        let Some(id) = selected_symbol(query) else {
            return Ok(Ok(None));
        };
        let identity = SymbolFqdn::parse(id)?;
        if identity.namespace().is_local() {
            return Ok(Ok(None));
        }
        if query.history_selection().is_some() {
            return Ok(Err(SearchUnavailable::Unavailable {
                reason: SymbolUnavailableReason::NoResultsFound,
                view: None,
                warnings: vec![rift_protocol::read::ReadWarning::GlobalPageWarning {
                    warning_code: rift_protocol::read::GlobalPageWarningCode::FeatureUnavailable,
                    detail: Some(
                        "history for released packages and runtimes is unavailable".to_owned(),
                    ),
                }],
            }));
        }
        let configuration = resolved.published.configuration.global_configuration();
        let context = resolved.published.reads.dependency_context();
        let registry = match identity.namespace() {
            SymbolNamespace::Package { manager, .. } => {
                configuration.registries.for_manager(&manager)
            }
            _ => None,
        };
        let release = match context.select_release_origin(
            &identity.namespace(),
            registry.as_ref(),
            requested_revision,
        ) {
            Ok(release) => release,
            Err(reason) => return Ok(Err(unavailable(reason.reason()))),
        };
        let Some((revision, registry)) =
            release.filter(|_| configuration.enabled && !query.names_local_graph())
        else {
            return Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)));
        };
        let request = candidate_request(&identity, &revision, registry.as_ref())?;
        let client = self
            .global
            .client(&configuration)
            .await?
            .with_read_context(crate::global::importer_context(context)?)?;
        let mut publication = rift_protocol::context::PublicationAgreement::default();
        let answer = candidate_pages(&client, &request, &mut publication).await?;
        let mut facts = ExactFacts {
            revision: RevisionIri::parse(&revision.to_string())?,
            symbol: None,
            sources: Vec::new(),
            source: query
                .syntax_element_selection()
                .is_some_and(|selected| selected.source),
            publication,
        };
        let Some(entry) = answer.symbols.into_iter().next() else {
            return Err(coverage_failure());
        };
        match entry {
            SymbolCandidatesResult::Unavailable { reason, .. } => {
                return Ok(Err(unavailable(reason)));
            }
            SymbolCandidatesResult::Candidates {
                candidates,
                pagination,
                ..
            } => {
                if candidates.is_empty() && pagination.total == 0 {
                    return Ok(Ok(Some(facts)));
                }
                if candidates.len() != 1 {
                    return Ok(Err(unavailable(SymbolUnavailableReason::Selection)));
                }
                let candidate = &candidates[0];
                facts.symbol = Some(candidate_symbol(candidate, registry)?);
                if query.syntax_element_selection().is_some() {
                    facts.sources =
                        crate::global::selected_sources(&client, candidate, &mut facts.publication)
                            .await?;
                }
            }
        }
        Ok(Ok(Some(facts)))
    }
}

pub(super) fn candidate_request(
    id: &SymbolFqdn,
    revision: &Revision,
    registry: Option<&rift_protocol::identity::Registry>,
) -> Result<SymbolsParams, RiftError> {
    let address = rift_analysis::PackageAnalyzer::symbol_address(
        &id.namespace().with_registry(registry)?,
        &id.language(),
        &id.path(),
    )?;
    Ok(SymbolsParams {
        fqdn: SymbolAddresses::one(address),
        revision: Some(revision.clone()),
        source: None,
        binding: None,
        include: std::collections::BTreeSet::new(),
        page: 1,
        max_results: SYMBOL_MAX_RESULTS,
    })
}

/// Every source page of one candidate read at one publication. A candidate whose sources
/// span pages appears on each page with that page's sources; its pages merge into one.
pub(super) async fn candidate_pages(
    client: &rift_cloud_client::GlobalClient,
    request: &SymbolsParams,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<rift_protocol::mcp_symbol::SymbolsResult, RiftError> {
    let mut answer = client.symbols_with_evidence(request).await?;
    publication
        .observe(&answer.evidence)
        .map_err(crate::global::publication_failure)?;
    let pages = match answer.value.symbols.first() {
        Some(SymbolCandidatesResult::Candidates { pagination, .. }) => pagination.pages,
        _ => 1,
    };
    for page in 2..=pages {
        let more = client
            .symbols_with_evidence(&SymbolsParams {
                page,
                ..request.clone()
            })
            .await?;
        publication
            .observe(&more.evidence)
            .map_err(crate::global::publication_failure)?;
        let (
            Some(SymbolCandidatesResult::Candidates { candidates, .. }),
            Some(SymbolCandidatesResult::Candidates {
                candidates: next, ..
            }),
        ) = (
            answer.value.symbols.first_mut(),
            more.value.symbols.into_iter().next(),
        )
        else {
            return Err(coverage_failure());
        };
        for candidate in next {
            match candidates
                .iter_mut()
                .find(|held| held.symbol == candidate.symbol && held.binding == candidate.binding)
            {
                Some(held) => held.sources.extend(candidate.sources),
                None => candidates.push(candidate),
            }
        }
    }
    Ok(answer.value)
}

pub(super) fn candidate_owner(candidate: &SymbolCandidate) -> Result<SymbolNamespace, RiftError> {
    let source = candidate.sources.first().ok_or_else(coverage_failure)?;
    if let Some(package) = &source.origin.package {
        return package.namespace();
    }
    if let Some(runtime) = &source.origin.runtime {
        return runtime.namespace();
    }
    Err(coverage_failure())
}

pub(super) fn candidate_symbol(
    candidate: &SymbolCandidate,
    registry: Option<rift_protocol::identity::Registry>,
) -> Result<Symbol, RiftError> {
    let source = candidate.sources.first().ok_or_else(coverage_failure)?;
    Ok(Symbol {
        fqdn: Some(SymbolFqdn::new(
            candidate_owner(candidate)?,
            &candidate.symbol.fqdn.language(),
            &candidate.symbol.fqdn.path(),
        )?),
        registry,
        language: source.language.clone(),
        name: candidate.symbol.name.clone(),
        kind: candidate.symbol.kind.clone(),
        kinds: candidate.symbol.kinds.clone(),
        origin: source.origin.clone(),
        container: None,
        modifiers: Vec::new(),
        visibility: None,
        types: Vec::new(),
        signatures: Vec::new(),
        documentation: Vec::new(),
        extensions: rift_protocol::read::Extensions::default(),
        document_local: false,
    })
}

#[cfg(test)]
mod tests {
    use rift_dependency::{DependencyContext, StandardLibraryAnswer};
    use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};

    use super::*;

    #[test]
    fn candidate_requests_use_producer_module_names_and_selected_release() {
        let owner = SymbolNamespace::registry_package("npm", "registry.npmjs.org", "@acme/ui")
            .expect("owner");
        let language = rift_protocol::read::Language::from_identity_segment("typescript:tsx")
            .expect("language");
        let id = SymbolFqdn::new(
            owner,
            &language,
            &rift_protocol::identity::SymbolPath::file("src/Panel.tsx", vec!["Panel".into()]),
        )
        .expect("identity");
        let revision = Revision::parse("rift://revision/npm/@acme/ui@1.2.0").expect("release");
        let registry =
            rift_protocol::identity::Registry::parse("registry.npmjs.org").expect("registry");
        let request =
            candidate_request(&id, &revision, Some(&registry)).expect("candidate selection");
        assert_eq!(
            request.fqdn.as_slice()[0].as_str(),
            "rift://symbol/typescript/@acme/ui/src/Panel#Panel"
        );
        assert_eq!(request.revision, Some(revision));
        assert_eq!(request.max_results, SYMBOL_MAX_RESULTS);
    }

    #[test]
    fn runtime_owner_reads_only_an_exact_standard_library_version() {
        let runtime = SymbolNamespace::Runtime {
            runtime: "cpython".to_owned(),
        };
        let mut context = DependencyContext::default();
        let entry = |name, selector| {
            PackageContextEntry::new(
                rift_dependency::STANDARD_LIBRARY_MANAGER,
                name,
                selector,
                PackageAvailability::Canonical,
            )
        };
        context.add_standard_libraries(StandardLibraryAnswer {
            entries: vec![
                entry("python", PackageSelector::Version("3.12.9".to_owned())),
                entry("rust", PackageSelector::Version("1.98.1".to_owned())),
                entry("node", PackageSelector::Requirement(">=0".to_owned())),
            ],
            ..StandardLibraryAnswer::default()
        });
        let release = context
            .select_release(&runtime, None)
            .expect("runtime selection")
            .expect("exact CPython pin");
        assert_eq!(release.to_string(), "rift://revision/stdlib/cpython@3.12.9");
        let rust = SymbolNamespace::Runtime {
            runtime: "rust".to_owned(),
        };
        assert_eq!(
            context
                .select_release(&rust, None)
                .expect("runtime selection")
                .expect("Rust source owner")
                .to_string(),
            "rift://revision/stdlib/rust@1.98.1"
        );
        assert!(
            context
                .select_release(
                    &SymbolNamespace::Runtime {
                        runtime: "node".to_owned()
                    },
                    None
                )
                .expect("unversioned runtime")
                .is_none()
        );
        assert!(
            context
                .select_release(
                    &SymbolNamespace::Runtime {
                        runtime: "python".to_owned()
                    },
                    None
                )
                .expect("unobserved runtime")
                .is_none()
        );
    }
}
