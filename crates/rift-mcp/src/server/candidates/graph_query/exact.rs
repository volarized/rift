//! Revision-pinned facts for an explicitly selected package or runtime symbol.

use std::collections::BTreeSet;

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::read::{ReadWarning, Symbol};
use rift_protocol::revision::Revision;
use rift_protocol::search_read::SearchUnavailable;
use rift_protocol::symbol_read::{ExactSymbolParams, ExactSymbolResult, SymbolUnavailableReason};
use rift_search::sparql::{
    GraphDatasetBuilder, GraphFact, GraphLimits, GraphQuery, RevisionIri, SymbolNode,
    SymbolSelection, SyntaxLocation,
};

use super::super::super::ResolvedWorkspace;
use super::{RiftMcp, edges::coverage_failure, unavailable};

const SYNTAX_ELEMENT_PAGES_MAX: usize = 64;

pub(super) struct ExactFacts {
    revision: RevisionIri,
    symbol: Option<Box<Symbol>>,
    history: Option<rift_protocol::read::SymbolHistory>,
    sources: Vec<crate::global::SelectedSource>,
    source: bool,
    partial: bool,
    warnings: Vec<ReadWarning>,
}

impl ExactFacts {
    pub(super) const fn is_partial(&self) -> bool {
        self.partial
    }

    fn cut(&mut self, bound: &'static str) {
        self.partial = true;
        self.warnings.push(ReadWarning::SourceUnavailable {
            unit: None,
            detail: format!(
                "source syntax acquisition reached {bound}; selected syntax is incomplete"
            ),
        });
        record_contribution_cut(bound);
    }

    pub(super) fn take_warnings(&mut self) -> Vec<ReadWarning> {
        std::mem::take(&mut self.warnings)
    }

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
        if let Some(history) = &self.history {
            dataset.insert_history(history)?;
        }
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

impl RiftMcp {
    pub(super) async fn acquire_exact_graph(
        &self,
        resolved: &ResolvedWorkspace,
        query: &GraphQuery,
        limits: GraphLimits,
        selected_owner: &SymbolNamespace,
    ) -> Result<Result<Option<ExactFacts>, SearchUnavailable>, RiftError> {
        let contributions = query.syntax_element_selection();
        let selection = contributions
            .map(|selected| selected.symbols)
            .or_else(|| query.history_selection())
            .or_else(|| query.symbol_selection());
        let Some(SymbolSelection::Identified(id)) = selection else {
            return Ok(Ok(None));
        };
        if selected_owner.is_local() {
            return Ok(Ok(None));
        }
        let configuration = resolved.published.configuration.global_configuration();
        let context = resolved.published.reads.dependency_context();
        let (release, registry) = match selected_owner.address_namespace() {
            ref owner @ SymbolNamespace::Package { ref manager, .. } => {
                let registry = configuration.registries.for_manager(manager);
                (
                    crate::global::workspace_release(context, owner, registry.as_ref()),
                    registry,
                )
            }
            owner => (selected_release(context, &owner), None),
        };
        let Some(revision) =
            release.filter(|_| configuration.enabled && !query.names_local_graph())
        else {
            return Ok(Err(unavailable(SymbolUnavailableReason::NoResultsFound)));
        };
        let id = SymbolAddress::parse(id)?;
        let mut request = exact_request(&id, &revision, registry.clone());
        request.include.history = query.history_selection().is_some();
        if contributions.is_some() {
            request.max_results = rift_protocol::read::SYNTAX_MAX_RESULTS;
        }
        let answer = self.global.exact_symbol(&configuration, &request).await?;
        if answer.revision().is_some_and(|answer| answer != &revision) {
            return Ok(Err(unavailable(SymbolUnavailableReason::ViewContext)));
        }
        let mut result = ExactFacts {
            revision: RevisionIri::parse(&revision.to_string())?,
            symbol: None,
            history: None,
            sources: Vec::new(),
            source: contributions.is_some_and(|selected| selected.source),
            partial: false,
            warnings: Vec::new(),
        };
        let syntax_selection = contributions.is_some().then(|| answer.clone());
        match answer {
            ExactSymbolResult::Found {
                symbol,
                history,
                warnings,
                ..
            } => {
                if request.include.history && history.is_none() {
                    return Err(coverage_failure());
                }
                result.history = history;
                result.symbol = Some(symbol);
                result.warnings = warnings;
            }
            ExactSymbolResult::Missing { warnings, .. } => {
                result.partial = !warnings.is_empty();
                result.warnings = warnings;
                return Ok(Ok(Some(result)));
            }
            ExactSymbolResult::Unavailable {
                reason, warnings, ..
            } => {
                return Ok(Err(SearchUnavailable::Unavailable {
                    reason,
                    view: None,
                    warnings,
                }));
            }
        }
        if contributions.is_some()
            && let Some(reason) = self
                .acquire_remote_contributions(
                    &configuration,
                    request,
                    syntax_selection.ok_or_else(coverage_failure)?,
                    limits,
                    &mut result,
                )
                .await?
        {
            return Ok(Err(reason));
        }
        Ok(Ok(Some(result)))
    }
    async fn acquire_remote_contributions(
        &self,
        configuration: &rift_protocol::configuration::GlobalConfiguration,
        mut request: ExactSymbolParams,
        mut selected: ExactSymbolResult,
        limits: GraphLimits,
        result: &mut ExactFacts,
    ) -> Result<Option<SearchUnavailable>, RiftError> {
        let id = request.fqdn.clone();
        let revision = request.revision.clone().ok_or_else(coverage_failure)?;
        request.max_results = rift_protocol::read::SYNTAX_MAX_RESULTS;
        let client = self.global.client(configuration).await?;
        let mut remaining_bytes = limits.literal_bytes_max();
        for _ in 0..SYNTAX_ELEMENT_PAGES_MAX {
            let ExactSymbolResult::Found {
                symbol,
                revision: answered,
                pagination,
                warnings,
                ..
            } = &selected
            else {
                return errors::server::read_unavailable()
                    .operation("sources")
                    .detail("symbol sources are unavailable")
                    .fail();
            };
            if answered != &revision || symbol.fqdn.as_ref() != Some(&id) {
                return Ok(Some(unavailable(SymbolUnavailableReason::ViewContext)));
            }
            if warnings.iter().any(|warning| {
                matches!(
                    warning,
                    ReadWarning::SourceUnavailable { .. } | ReadWarning::ObjectUnavailable(_)
                )
            }) {
                return Ok(Some(SearchUnavailable::Unavailable {
                    reason: SymbolUnavailableReason::NoResultsFound,
                    view: None,
                    warnings: warnings.clone(),
                }));
            }
            // A producer bound on the contribution page leaves the kinds it returned standing.
            if warnings
                .iter()
                .any(|warning| matches!(warning, ReadWarning::ResultsTruncated { .. }))
            {
                result.partial = true;
                record_contribution_cut("results_max");
            }
            let sources = crate::global::selected_sources(&client, &selected).await?;
            let Ok(encoded) = crate::proxy::encode_bounded(&sources, remaining_bytes) else {
                result.cut("literal_bytes_max");
                return Ok(None);
            };
            remaining_bytes -= encoded.len();
            result.sources.extend(sources);
            for warning in warnings {
                if !result.warnings.contains(warning) {
                    result.warnings.push(warning.clone());
                }
            }
            if request.page >= pagination.pages {
                return Ok(None);
            }
            request.page += 1;
            selected = client.symbol(&request).await?;
        }
        result.cut("syntax_element_pages_max");
        Ok(None)
    }
}

/// Writes the one record naming the bound that ended a package contribution acquisition: the
/// syntax kinds read before it stand with explicit partial coverage.
fn record_contribution_cut(bound: &'static str) {
    rift_tracing::warn!(
        component = "search",
        operation = "search.graph.acquire",
        bound = bound,
        "a package contribution acquisition reached a bound; the answer holds the kinds it read"
    );
}

pub(super) fn exact_request(
    id: &SymbolAddress,
    revision: &Revision,
    registry: Option<rift_protocol::identity::Registry>,
) -> ExactSymbolParams {
    ExactSymbolParams {
        context: revision
            .owner()
            .expect("exact release request has an owner")
            .with_registry(registry.as_ref())
            .expect("exact release request carries its selected registry"),
        registry,
        fqdn: id.clone(),
        include: rift_protocol::read::SymbolInclude::default(),
        revision: Some(revision.clone()),
        max_results: 1,
        page: 1,
    }
}

pub(super) fn selected_release(
    context: &rift_dependency::DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
) -> Option<Revision> {
    let SymbolNamespace::Runtime { runtime } = owner else {
        return crate::global::workspace_release(context, owner, None);
    };
    let versions: BTreeSet<_> = context
        .entries()
        .iter()
        .filter(|entry| {
            entry.manager == rift_dependency::STANDARD_LIBRARY_MANAGER
                && entry.availability == rift_protocol::dependencies::PackageAvailability::Canonical
                && rift_dependency::StandardLibrary::from_name(&entry.name).is_some_and(|library| {
                    library.runtime() == runtime
                        || (library == rift_dependency::StandardLibrary::Rust && runtime == "rust")
                })
        })
        .filter_map(|entry| entry.version.as_deref())
        .collect();
    if versions.len() != 1 {
        return None;
    }
    Revision::release(&owner.with_registry(None).ok()?, versions.first()?).ok()
}

#[cfg(test)]
mod tests {
    use rift_dependency::{DependencyContext, StandardLibraryAnswer};
    use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};

    use super::*;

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
        let release = selected_release(&context, &runtime).expect("exact CPython pin");
        assert_eq!(release.to_string(), "rift://revision/stdlib/cpython@3.12.9");
        let rust = SymbolNamespace::Runtime {
            runtime: "rust".to_owned(),
        };
        assert_eq!(
            selected_release(&context, &rust)
                .expect("Rust source owner")
                .to_string(),
            "rift://revision/stdlib/rust@1.98.1"
        );
        assert!(
            selected_release(
                &context,
                &SymbolNamespace::Runtime {
                    runtime: "node".to_owned()
                }
            )
            .is_none()
        );
        assert!(
            selected_release(
                &context,
                &SymbolNamespace::Runtime {
                    runtime: "python".to_owned()
                }
            )
            .is_none()
        );
    }
}
