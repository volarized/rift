//! The exact `symbols` read of one project symbol at the revision a service serves.

use rift_error::{RiftError, errors};
use rift_protocol::identity::SymbolFqdn;
use rift_protocol::read::{ReadWarning, SymbolHistory};
use rift_protocol::symbol_read::{
    ExactSymbolParams, ExactSymbolResult, SymbolAlternative, SymbolContribution,
    SymbolMatchContext, SymbolNotFound, SymbolUnavailableReason,
};

use rift_index::{WorkspaceIndex, WorkspaceSymbolView};

use super::ReadService;

impl ReadService {
    /// Builds and attaches canonical calls from this snapshot's admitted static resolver.
    /// The caller supplies the local source context established for this selected workspace.
    /// Candidate edge adapters prepare once, then use [`Self::published_occurrences`] with
    /// the complete binding, source, provider and explicit kind selection. They retain both
    /// original records and compatible groups, including competing claims and empty candidates.
    /// Missing coverage is an unavailable result. A logical-address adjacency cannot replace it.
    ///
    /// # Errors
    /// Refuses unavailable candidate metadata, conflicting context or publication bounds.
    pub fn with_static_call_publication(
        self,
        context: rift_protocol::context::LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let publication = self.index.static_call_publication(&context)?;
        self.with_occurrence_publication(context, publication)
    }

    /// Attaches one occurrence publication to this immutable read snapshot.
    ///
    /// # Errors
    /// Refuses a publication from another context, analyzer or index generation.
    pub fn with_occurrence_publication(
        mut self,
        context: rift_protocol::context::LocalContext,
        publication: rift_provider::OccurrencePublication,
    ) -> Result<Self, SymbolUnavailableReason> {
        let evidence = self.index.occurrence_evidence()?;
        publication.accept_publication(&context, &evidence)?;
        self.occurrence_publication = Some(std::sync::Arc::new(super::OccurrencePublication {
            context,
            records: publication,
        }));
        Ok(self)
    }

    /// Reads the occurrence publication attached to this snapshot.
    ///
    /// # Errors
    /// Returns index and revision failures; missing publication or coverage remains typed.
    pub fn published_occurrences(
        &self,
        request: &rift_provider::OccurrenceSelection,
        ready: bool,
    ) -> Result<Result<rift_provider::OccurrenceRead, SymbolUnavailableReason>, RiftError> {
        let Some(publication) = &self.occurrence_publication else {
            return Ok(Err(if ready {
                SymbolUnavailableReason::InsufficientCoverage
            } else {
                SymbolUnavailableReason::IndexPreparing
            }));
        };
        self.occurrence_read(&publication.records, &publication.context, request, ready)
    }

    /// Reads independent symbol candidates from the selected immutable publication.
    ///
    /// Full bindings and sources select contributions before grouping, bounds and paging.
    /// Locator metadata remains in the index when a response exceeds its bound.
    ///
    /// # Errors
    /// Returns the captured provider failure when source metadata cannot be assembled.
    pub fn symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        ready: bool,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        self.read_symbol_candidates(request, ready, None)
    }

    /// Reads candidates with the local source context accepted by the owning router.
    ///
    /// # Errors
    /// Returns the same provider and revision failures as [`Self::symbol_candidates`].
    pub fn symbol_candidates_in_context(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        ready: bool,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        self.read_symbol_candidates(request, ready, Some(context))
    }

    fn read_symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        ready: bool,
        context: Option<&rift_protocol::context::LocalContext>,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        use rift_protocol::symbol_read::{SymbolCandidatesResult, SymbolUnavailableReason};
        if !ready {
            return Ok(SymbolCandidatesResult::unavailable(
                request,
                SymbolUnavailableReason::IndexPreparing,
            ));
        }
        self.accept_revision(request.revision.as_ref())?;
        let mut catalog = match self.index.symbol_candidates(&request.fqdn) {
            Ok(catalog) => catalog,
            Err(error) if error.slug() == errors::server::read_unavailable::SLUG => {
                return Ok(SymbolCandidatesResult::unavailable(
                    request,
                    SymbolUnavailableReason::InsufficientCoverage,
                ));
            }
            Err(error) => return Err(error),
        };
        if let rift_protocol::revision::RevisionPoint::Commit(commit) =
            self.served_revision()?.point()
        {
            catalog = match catalog.at_local_revision(commit) {
                Ok(catalog) => catalog,
                Err(error) if error.slug() == errors::server::read_unavailable::SLUG => {
                    return Ok(SymbolCandidatesResult::unavailable(
                        request,
                        SymbolUnavailableReason::Selection,
                    ));
                }
                Err(error) => return Err(error),
            };
        }
        if let Some(context) = context {
            if request.source.as_ref().is_some_and(|source| {
                source.namespace() == rift_protocol::identity::SourceNamespace::Local
                    && context.accept_source(source).is_err()
            }) {
                return Ok(SymbolCandidatesResult::unavailable(
                    request,
                    SymbolUnavailableReason::Selection,
                ));
            }
            catalog = match catalog.in_local_context(context) {
                Ok(catalog) => catalog,
                Err(_) => {
                    return Ok(SymbolCandidatesResult::unavailable(
                        request,
                        SymbolUnavailableReason::Selection,
                    ));
                }
            };
        }
        Ok(catalog.read(request))
    }

    /// Reads one project symbol by its canonical identity at the revision this service
    /// serves.
    ///
    /// An unready publication answers `index_preparing`. The caller selects declarations with `page`
    /// and pins the revision for later pages.
    ///
    /// # Errors
    ///
    /// Returns `read_revision_unserved` for a `revision` this service does not serve,
    /// `read_invalid` for a malformed identity, page or `max_results`, and the index or history read failure.
    pub fn exact_symbol(
        &self,
        request: &ExactSymbolParams,
        ready: bool,
    ) -> Result<ExactSymbolResult, RiftError> {
        self.read_exact_symbol(request, ready, false)
    }

    /// Reads one symbol from the complete publication a request accepted as current.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::exact_symbol`].
    pub fn exact_current_symbol(
        &self,
        request: &ExactSymbolParams,
    ) -> Result<ExactSymbolResult, RiftError> {
        self.read_exact_symbol(
            request,
            true,
            self.revision().is_none() && request.include.is_empty(),
        )
    }

    /// Reads an exact symbol and selects alternatives for a complete miss.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::exact_symbol`].
    pub fn exact_symbol_in_publication(
        &self,
        request: &ExactSymbolParams,
        ready: bool,
        verified_current: bool,
    ) -> Result<ExactSymbolResult, RiftError> {
        self.read_exact_symbol(
            request,
            ready,
            ready && verified_current && self.revision().is_none() && !request.include.history,
        )
    }

    /// Borrows the exact declaration range from this snapshot's accepted source bytes.
    #[must_use]
    pub fn declaration_source(&self, declaration: &SymbolContribution) -> Option<&str> {
        let path = rift_core::ProjectPath::new(declaration.path.as_ref()?.0.as_str()).ok()?;
        let start = usize::try_from(declaration.range.start).ok()?;
        let end = usize::try_from(declaration.range.end).ok()?;
        self.index.file(&path)?.source().get(start..end)
    }

    /// Reads the history of a symbol addressed in this snapshot.
    ///
    /// # Errors
    /// Returns a history read refusal.
    pub fn exact_symbol_history(
        &self,
        id: &SymbolFqdn,
    ) -> Result<Option<SymbolHistory>, RiftError> {
        self.exact_history(id)
    }

    fn read_exact_symbol(
        &self,
        request: &ExactSymbolParams,
        ready: bool,
        allow_direct: bool,
    ) -> Result<ExactSymbolResult, RiftError> {
        if request.registry.is_some() {
            return errors::server::read_invalid()
                .field("registry")
                .violation("registry selects a package symbol")
                .fail();
        }
        let key = &request.fqdn;
        let limit = super::accepted_max_results(
            request.max_results,
            rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        )?;
        self.accept_revision(request.revision.as_ref())?;
        let revision = self.served_revision()?;
        let pagination = rift_protocol::read::Pagination::new(request.page, request.max_results, 0);
        super::accept_page(request.page)?;
        let offset = pagination.offset();
        let warnings = self.warnings();
        if !ready {
            return Ok(unavailable(
                request,
                SymbolUnavailableReason::IndexPreparing,
                warnings,
            ));
        }
        let direct = (allow_direct && request.revision.is_none() && offset == 0)
            .then(|| self.index.exact_relative_singleton(key))
            .flatten();
        let (readable, direct_declaration) = match direct {
            Some((readable, declaration)) => {
                rift_tracing::debug!(
                    component = "index",
                    operation = "read.symbol.current_direct",
                    "read exact current symbol from its admitted file"
                );
                (Some(readable), Some(declaration))
            }
            None => (self.index.object_by_identity(key)?, None),
        };
        let Some(readable) = readable else {
            let index = self.index.symbol_view()?;
            if !covers_exact_identity(&index, key) {
                return Ok(unavailable(
                    request,
                    SymbolUnavailableReason::InsufficientCoverage,
                    warnings,
                ));
            }
            let (alternatives, detail) = symbol_alternatives(&index, key)?;
            return Ok(ExactSymbolResult::Missing {
                symbol_not_found: SymbolNotFound {
                    fqdn: request.fqdn.clone(),
                    alternatives,
                    detail,
                },
                revision,
                origin: None,
                warnings,
            });
        };
        let page = DeclarationPage {
            revision,
            page: request.page,
            offset,
            limit,
        };
        self.found_symbol(request, &readable, key, page, warnings, direct_declaration)
    }

    /// The answer for a symbol the index holds: its facts, one page of its declarations, and
    /// the projections the request names.
    fn found_symbol(
        &self,
        request: &ExactSymbolParams,
        readable: &rift_index::ReadableSymbol,
        key: &rift_protocol::identity::SymbolFqdn,
        page: DeclarationPage,
        mut warnings: Vec<ReadWarning>,
        direct_declaration: Option<SymbolContribution>,
    ) -> Result<ExactSymbolResult, RiftError> {
        let symbol = readable.to_protocol_symbol();
        if !symbol.name_is_public() {
            let (bindings, _) = self.index.symbols_by_identity_page(key, 0, 1)?;
            warnings.push(bindings.first().copied().map_or_else(
                || super::object_unavailable_at(readable.facts().qualified_name(), None, None),
                super::object_unavailable,
            ));
            return Ok(unavailable(
                request,
                SymbolUnavailableReason::InsufficientCoverage,
                warnings,
            ));
        }
        let history = if request.include.history {
            let Some(history) = self.exact_history(key)? else {
                return Ok(unavailable(
                    request,
                    SymbolUnavailableReason::InsufficientCoverage,
                    warnings,
                ));
            };
            Some(history)
        } else {
            None
        };
        let (declarations, total) = match direct_declaration {
            Some(declaration) => (vec![declaration], 1),
            None => declarations_page(&self.index, key, page.offset, page.limit)?,
        };
        let documentation = request
            .include
            .documentation
            .then(|| exact_documentation(&self.index, request));
        warnings.extend(super::symbol_disagreement_warning(readable.assembled()));
        Ok(ExactSymbolResult::Found {
            symbol: Box::new(symbol),
            declarations,
            pagination: rift_protocol::read::Pagination::new(
                page.page,
                page.limit as u64,
                total as u64,
            ),
            revision: page.revision,
            history,
            documentation,
            warnings,
        })
    }

    /// The version-control timeline of the symbol `key` binds, absent when no declaration
    /// binds it.
    fn exact_history(&self, id: &SymbolFqdn) -> Result<Option<SymbolHistory>, RiftError> {
        let (bindings, _) = self
            .index
            .symbols_by_identity_page(id, 0, self.index.results_max())?;
        if bindings.is_empty() {
            return Ok(None);
        }
        let mut timelines = self.symbol_timelines()?;
        timelines
            .symbol_timeline(&self.index, &bindings, id.clone())
            .map(Some)
    }
}

fn covers_exact_identity(index: &WorkspaceSymbolView, identity: &SymbolFqdn) -> bool {
    if !index.exact_coverage_complete(identity) {
        return false;
    }
    if identity.language().name != "javascript" || !identity.namespace().is_local() {
        return true;
    }
    if identity.path().is_file() {
        return true;
    }
    let Ok(namespace) = identity.with_path(&identity.path().with_declarations(Vec::new())) else {
        return false;
    };
    let namespace = namespace.as_str().to_owned();
    let prefix = format!("{namespace}#");
    index.objects().any(|(candidate, _)| {
        candidate.as_str() == namespace || candidate.as_str().starts_with(&prefix)
    })
}

/// The bounded documentation that refers to the requested symbol.
fn exact_documentation(
    index: &WorkspaceIndex,
    request: &ExactSymbolParams,
) -> rift_protocol::documentation::DocumentationContext {
    let mut bytes_left = rift_protocol::documentation::DOCUMENTATION_EXCERPT_BYTES_MAX as usize;
    rift_index::documentation_context_with_budget(
        index.documentation(),
        &request.fqdn,
        |source| index.documentation_content(source),
        &mut bytes_left,
    )
}

/// Symbols structurally near a missing identity, or the work bound that stopped the
/// search for them.
fn symbol_alternatives(
    index: &WorkspaceSymbolView,
    identity: &SymbolFqdn,
) -> Result<(Vec<SymbolAlternative>, Option<String>), RiftError> {
    let keys = match crate::alternatives::captured_symbols(index, identity) {
        Ok(keys) => keys,
        Err(error)
            if error.slug() == errors::server::read_symbol_alternatives_unavailable::SLUG =>
        {
            return Ok((Vec::new(), Some(error.to_string())));
        }
        Err(error) => return Err(error),
    };
    let mut alternatives = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(symbol) = index.object_by_identity(&key)? else {
            continue;
        };
        let name = symbol.facts().qualified_name();
        if !rift_protocol::read::symbol_name_is_public(name) {
            continue;
        }
        alternatives.push(SymbolAlternative {
            registry: None,
            fqdn: key,
            name: name.to_owned(),
            match_context: vec![
                SymbolMatchContext::Namespace,
                SymbolMatchContext::Language,
                SymbolMatchContext::Name,
            ],
        });
    }
    Ok((alternatives, None))
}

/// Where one page of a symbol's declarations starts, how many it holds, and the revision the
/// read serves.
struct DeclarationPage {
    revision: rift_protocol::revision::Revision,
    page: u64,
    offset: usize,
    limit: usize,
}

fn unavailable(
    request: &ExactSymbolParams,
    reason: SymbolUnavailableReason,
    warnings: Vec<ReadWarning>,
) -> ExactSymbolResult {
    ExactSymbolResult::Unavailable {
        fqdn: request.fqdn.clone(),
        revision: None,
        reason,
        warnings,
    }
}

impl ReadService {
    /// Reads an admitted occurrence publication through exact selected candidate membership.
    ///
    /// # Errors
    /// Returns revision and provider metadata failures; unavailable selection remains a typed outcome.
    pub fn occurrence_read(
        &self,
        publication: &rift_provider::OccurrencePublication,
        context: &rift_protocol::context::LocalContext,
        request: &rift_provider::OccurrenceSelection,
        ready: bool,
    ) -> Result<Result<rift_provider::OccurrenceRead, SymbolUnavailableReason>, RiftError> {
        if !ready {
            return Ok(Err(SymbolUnavailableReason::IndexPreparing));
        }
        self.accept_revision(request.symbol.revision.as_ref())?;
        let served = self.served_revision()?;
        if let rift_protocol::revision::RevisionPoint::Commit(commit) = served.point()
            && context.source().selector("revision") != Some(commit)
        {
            return Ok(Err(SymbolUnavailableReason::Selection));
        }
        self.index.occurrence_read(publication, context, request)
    }
}

#[cfg(test)]
mod tests;

fn declarations_page(
    index: &WorkspaceIndex,
    key: &rift_protocol::identity::SymbolFqdn,
    offset: usize,
    max_results: usize,
) -> Result<(Vec<rift_protocol::symbol_read::SymbolContribution>, usize), RiftError> {
    let mut declarations = Vec::new();
    let mut total = 0;
    for start in (0..max_results).step_by(index.results_max()) {
        let count = (max_results - start).min(index.results_max());
        let (page, count_total) =
            index.declarations_by_identity_page(key, offset.saturating_add(start), count)?;
        total = count_total;
        let end = page.len() < count;
        declarations.extend(page);
        if end {
            break;
        }
    }
    Ok((declarations, total))
}
