//! Symbol candidate and presence reads at the revision a service serves.

use rift_error::{RiftError, errors};
use rift_protocol::identity::SymbolFqdn;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::SymbolUnavailableReason;

use rift_index::WorkspaceSymbolView;

use super::ReadService;

/// Whether the project tree a service serves holds one owner-qualified symbol.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SymbolPresence {
    /// The served tree holds the symbol.
    Found(Revision),
    /// The served tree completely covers the symbol's identity and holds no such symbol.
    Missing(Revision),
    /// Presence cannot be established.
    Unavailable(SymbolUnavailableReason),
}

impl ReadService {
    /// The local source context of the tree this service serves: the workspace's own
    /// project and worktree, with the submodule and index selectors of the state it serves,
    /// pinned to the served commit when the tree is one, with the resolver observations of
    /// its dependency context.
    ///
    /// # Errors
    /// Returns the revision failure, or `read_unavailable` when the context cannot be captured.
    pub fn local_context(&self) -> Result<rift_protocol::context::LocalContext, RiftError> {
        use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
        let mut address = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Key("workspace".into()),
        )
        .selector("project", "local")
        .selector("worktree", "local");
        if let Some(submodule) = &self.source_state.submodule {
            address = address.selector("submodule", submodule.as_str());
        }
        if self.source_state.cached {
            address = address.selector("cached", "true");
        }
        if let rift_protocol::revision::RevisionPoint::Commit(commit) =
            self.served_revision()?.point()
        {
            address = address.selector("revision", commit);
        }
        let inputs = self
            .dependency_context()
            .resolver_inputs()
            .cloned()
            .unwrap_or_default();
        rift_protocol::context::LocalContext::capture(address.build()?, inputs).or_else(|_| {
            errors::server::read_unavailable()
                .operation("symbols")
                .detail("the served tree has no local source context")
                .fail()
        })
    }

    /// Reads independent symbol candidates from the selected immutable publication, in the
    /// local source context accepted by the owning router.
    ///
    /// Full bindings and sources select contributions before grouping and source paging.
    ///
    /// # Errors
    /// Returns the captured provider failure when source metadata cannot be assembled, and
    /// `read_revision_unserved` for a `revision` this service does not serve.
    pub fn symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        use rift_protocol::symbol_read::{SymbolCandidatesResult, SymbolUnavailableReason};
        self.accept_revision(request.revision.as_ref())?;
        let catalog = match self.index.symbol_candidates(request) {
            Ok(catalog) => catalog,
            Err(error) if error.slug() == errors::server::read_unavailable::SLUG => {
                rift_tracing::warn!(component = "read", operation = "read.symbol", error = %error, "selected source evidence cannot establish the requested candidates");
                return Ok(SymbolCandidatesResult::unavailable(
                    request,
                    SymbolUnavailableReason::NoResultsFound,
                ));
            }
            Err(error) => return Err(error),
        };
        if request.source.as_ref().is_some_and(|source| {
            source.namespace() == rift_protocol::identity::SourceNamespace::Local
                && context.accept_source(source).is_err()
        }) {
            return Ok(SymbolCandidatesResult::unavailable(
                request,
                SymbolUnavailableReason::Selection,
            ));
        }
        let Ok(catalog) = catalog.in_local_context(context) else {
            return Ok(SymbolCandidatesResult::unavailable(
                request,
                SymbolUnavailableReason::Selection,
            ));
        };
        let answer = catalog.read(request);
        if catalog.is_complete() {
            return Ok(answer);
        }
        // The coverage gap is an operator condition: found candidates answer, and an empty
        // selection is no answer rather than a definite miss.
        rift_tracing::warn!(
            component = "server",
            operation = "symbols",
            fqdn = request.fqdn.as_str(),
            "declarations of this language lack identity, so other candidates may exist"
        );
        Ok(match answer {
            SymbolCandidatesResult::Candidates { pagination, .. } if pagination.total == 0 => {
                SymbolCandidatesResult::unavailable(
                    request,
                    SymbolUnavailableReason::NoResultsFound,
                )
            }
            answer => answer,
        })
    }

    /// Establishes whether the served project tree holds `id`, at `revision` when named.
    ///
    /// A miss is definite only where the index completely covers the identity.
    ///
    /// # Errors
    /// Returns `read_revision_unserved` for a `revision` this service does not serve, and the
    /// index read failure.
    pub fn symbol_presence(
        &self,
        id: &SymbolFqdn,
        revision: Option<&Revision>,
    ) -> Result<SymbolPresence, RiftError> {
        self.accept_revision(revision)?;
        let served = self.served_revision()?;
        let found = match self.index.object_by_identity(id)? {
            Some(_) => true,
            None if covers_exact_identity(&*self.index.symbol_view()?, id) => {
                return Ok(SymbolPresence::Missing(served));
            }
            None => false,
        };
        Ok(if found {
            SymbolPresence::Found(served)
        } else {
            SymbolPresence::Unavailable(SymbolUnavailableReason::NoResultsFound)
        })
    }
}

fn covers_exact_identity(index: &WorkspaceSymbolView, identity: &SymbolFqdn) -> bool {
    if !index.exact_coverage_complete(identity) {
        return false;
    }
    if ShippedLanguage::of(&identity.language()) != Some(ShippedLanguage::JavaScript)
        || !identity.namespace().is_local()
    {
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
    ) -> Result<Result<rift_provider::OccurrenceRead, SymbolUnavailableReason>, RiftError> {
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
