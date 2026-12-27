//! Candidate facts and selected source syntax for remote graph reads.
use super::super::super::ResolvedWorkspace;
use super::{RequestDeadline, RiftMcp, edges::coverage_failure, not_served, unavailable};
use rift_error::RiftError;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::mcp_symbol::SymbolsRequest;
use rift_protocol::read::Symbol;
use rift_protocol::revision::Revision;
use rift_protocol::search_read::SearchUnavailable;
use rift_protocol::symbol_read::SymbolFqdns;
use rift_protocol::symbol_read::{
    SYMBOL_MAX_RESULTS, SymbolCandidate, SymbolCandidatesResult, SymbolUnavailableReason,
};
use rift_search::sparql::{
    GraphDatasetBuilder, GraphFact, GraphQuery, RevisionIri, SymbolNode, SymbolSelection,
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
            address: SymbolNode::Established(id),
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
        selected_owner: &SymbolNamespace,
        deadline: RequestDeadline,
    ) -> Result<Result<Option<ExactFacts>, SearchUnavailable>, RiftError> {
        let Some(id) = selected_symbol(query) else {
            return Ok(Ok(None));
        };
        if selected_owner.is_local() {
            return Ok(Ok(None));
        }
        let configuration = resolved.published.configuration.global_configuration();
        let context = resolved.published.reads.dependency_context();
        let identity = SymbolAddress::parse(id)?;
        let owner = selected_owner;
        let registry = match owner {
            SymbolNamespace::Package { manager, .. } => {
                configuration.registries.for_manager(manager)
            }
            _ => None,
        };
        let release = match context.select_release_origin(
            &selected_owner.address_namespace(),
            registry.as_ref(),
            requested_revision,
        ) {
            Ok(release) => release,
            Err(reason) => return Ok(Err(unavailable(reason.reason()))),
        };
        if !configuration.enabled {
            return Err(not_served(
                "facts of released packages and runtimes ([global] enabled is false)",
            ));
        }
        if query.names_local_graph() {
            return Err(not_served(
                "facts of a released package or runtime in a query that selects its graph with \
                 FROM or GRAPH",
            ));
        }
        if crate::global::served_release(
            context,
            &selected_owner.address_namespace(),
            registry.as_ref(),
            requested_revision,
            &configuration.registries,
        )
        .is_err()
        {
            return Err(not_served(
                "facts of a package that does not come from the registry [global.registries] names \
                 for its manager",
            ));
        }
        let Some((revision, registry)) = release else {
            return Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)));
        };
        let request = candidate_request(&identity, &revision, registry.as_ref());
        let slot = self.global.client(&configuration).await?;
        let client = crate::global::served_client(&slot, context, &configuration.registries)?;
        let mut publication = rift_protocol::context::PublicationAgreement::default();
        let pages = candidate_pages(&client, &request, &mut publication);
        let answer = client.answer_by(deadline.at(), "symbols", pages).await?;
        let mut facts = ExactFacts {
            revision: RevisionIri::of(&revision)?,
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
        {
            let SymbolCandidatesResult {
                candidates,
                pagination,
                ..
            } = entry;
            if candidates.is_empty() && pagination.total == 0 {
                return Ok(Ok(Some(facts)));
            }
            if candidates.len() != 1 {
                return Ok(Err(unavailable(SymbolUnavailableReason::Selection)));
            }
            let candidate = &candidates[0];
            facts.symbol = Some(candidate_symbol(candidate, registry)?);
            if query.syntax_element_selection().is_some() {
                let syntax =
                    crate::global::candidate_syntax(&client, candidate, &mut facts.publication);
                facts.sources = client.answer_by(deadline.at(), "sources", syntax).await?;
            }
        }
        Ok(Ok(Some(facts)))
    }
}

pub(super) fn candidate_request(
    id: &SymbolAddress,
    revision: &Revision,
    _registry: Option<&rift_protocol::identity::Registry>,
) -> SymbolsRequest {
    let address = id.clone();
    SymbolsRequest {
        context: rift_protocol::identity::SymbolNamespace::Local,
        fqdn: SymbolFqdns::one(address),
        revision: Some(revision.clone()),
        source: None,
        binding: None,
        include: std::collections::BTreeSet::new(),
        page: 1,
        max_results: SYMBOL_MAX_RESULTS,
    }
}

/// Every source page of one candidate read at one publication. A candidate whose sources
/// span pages appears on each page with that page's sources; its pages merge into one.
pub(super) async fn candidate_pages(
    client: &rift_cloud_client::GlobalClient,
    request: &SymbolsRequest,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<rift_protocol::mcp_symbol::SymbolCandidateReads, RiftError> {
    let mut answer = client.symbols_with_evidence(request).await?;
    publication
        .observe(&answer.evidence)
        .map_err(crate::global::publication_failure)?;
    let pages = match answer.value.symbols.first() {
        Some(SymbolCandidatesResult { pagination, .. }) => pagination.pages,
        _ => 1,
    };
    for page in 2..=pages {
        let more = client
            .symbols_with_evidence(&SymbolsRequest {
                page,
                ..request.clone()
            })
            .await?;
        publication
            .observe(&more.evidence)
            .map_err(crate::global::publication_failure)?;
        let (
            Some(SymbolCandidatesResult { candidates, .. }),
            Some(SymbolCandidatesResult {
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
    candidate_owner(candidate)?;
    let source = candidate.sources.first().ok_or_else(coverage_failure)?;
    Ok(Symbol {
        fqdn: Some(candidate.symbol.fqdn.clone()),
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
        let id = rift_analysis::PackageAnalyzer::symbol_address(
            &owner,
            &language,
            &rift_protocol::identity::SymbolPath::file("src/Panel.tsx", vec!["Panel".into()]),
        )
        .expect("identity");
        let revision = Revision::parse("pkg:npm/@acme/ui@1.2.0").expect("release");
        let registry =
            rift_protocol::identity::Registry::parse("registry.npmjs.org").expect("registry");
        let request = candidate_request(&id, &revision, Some(&registry));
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
        assert_eq!(release.to_string(), "pkg:stdlib/cpython@3.12.9");
        let rust = SymbolNamespace::Runtime {
            runtime: "rust".to_owned(),
        };
        assert_eq!(
            context
                .select_release(&rust, None)
                .expect("runtime selection")
                .expect("Rust source owner")
                .to_string(),
            "pkg:stdlib/rust@1.98.1"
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
