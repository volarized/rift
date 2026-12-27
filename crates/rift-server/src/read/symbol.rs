//! Symbol candidate and presence reads at the revision a service serves.

use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SYMBOL_CLOSEST_MAX, SymbolUnavailableReason};

use rift_index::{PublicationEnd, WorkspaceSymbolView};

use super::ReadService;
use crate::file_lines::FileLines;

/// The most lines of code a source preview holds.
const SYMBOL_PREVIEW_LINES: usize = 100;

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

/// One use in the served project of a symbol outside it.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProjectUse {
    /// The kind of the edge.
    pub kind: rift_protocol::read::EdgeKind,
    /// The project symbol that holds the use.
    pub from: SymbolAddress,
}

impl ReadService {
    /// The local source context of the tree this service serves: the workspace's own
    /// project and worktree, with the submodule and index selectors of the state it serves,
    /// pinned to the served commit when the tree is one, with the resolver observations of
    /// its dependency context.
    ///
    /// # Errors
    /// Returns the revision failure, or `read_corrupt_publication` when the context cannot be captured.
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
        rift_protocol::context::LocalContext::capture(address.build()?, inputs).map_err(|_| {
            SymbolUnavailableReason::CorruptPublication.read_error(
                "symbols",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                    "the served tree has no local source context",
                ),
            )
        })
    }

    /// Retains every candidate contribution selected by the public address before paging.
    ///
    /// # Errors
    /// Returns revision validation or provider metadata failures.
    pub fn symbol_candidate_catalog(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
    ) -> Result<rift_provider::SymbolCandidateCatalog, RiftError> {
        self.accept_revision(request.revision.as_ref())?;
        self.index.symbol_candidates(request)
    }

    /// Reads independent symbol candidates from the selected immutable publication, in the
    /// local source context accepted by the owning router.
    ///
    /// Full bindings and sources select contributions before grouping and source paging.
    /// An address without a candidate names its library, else the closest served symbols.
    ///
    /// # Errors
    /// Returns the captured provider failure when source metadata cannot be assembled, and
    /// `read_revision_unserved` for a `revision` this service does not serve.
    pub fn symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        let mut answer = self.held_symbol_candidates(request, context)?;
        if answer.pagination.total == 0 {
            answer.library = self.unread_library(&request.fqdn)?;
            if answer.library.is_none() {
                answer.closest = self.closest_to_missing(&request.fqdn)?;
            }
        }
        Ok(answer)
    }

    /// Reads candidates like [`Self::symbol_candidates`], and leaves an address without one
    /// unexplained: its library and closest symbols take a pass over every served symbol.
    ///
    /// # Errors
    /// Returns the failures of [`Self::symbol_candidates`].
    pub fn held_symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        request.check_page("symbols")?;
        self.accept_revision(request.revision.as_ref())?;
        let catalog = self.index.symbol_candidates(request)?;
        if request.source.as_ref().is_some_and(|source| {
            source.namespace() == rift_protocol::identity::SourceNamespace::Local
                && context.accept_source(source).is_err()
        }) {
            return Err(symbol_read_error(
                SymbolUnavailableReason::Selection,
                request,
            ));
        }
        let catalog = catalog
            .in_local_context(context)
            .map_err(|reason| symbol_read_error(reason.reason(), request))?;
        let mut answer = catalog
            .read(request)
            .map_err(|reason| symbol_read_error(reason, request))?;
        if !catalog.is_complete() {
            rift_tracing::warn!(
                component = "server",
                operation = "symbols",
                fqdn = request.fqdn.as_str(),
                "declarations of this language lack identity, so other candidates may exist"
            );
        }
        self.place_sources(&mut answer);
        Ok(answer)
    }

    /// Sets the line where each local source of `answer` begins, read from the served file.
    /// A source whose file the index does not hold keeps no line.
    fn place_sources(&self, answer: &mut rift_protocol::symbol_read::SymbolCandidatesResult) {
        let mut lines = FileLines::default();
        for source in answer
            .candidates
            .iter_mut()
            .flat_map(|candidate| candidate.sources.iter_mut())
        {
            let Some(range) = source.uri.range() else {
                continue;
            };
            let Ok(path) = super::source_bytes::publication_path(&source.uri.without_range())
            else {
                continue;
            };
            if let Some(file) = self.index.file(&path) {
                let text = file.source();
                source.line = Some(lines.line(path.as_str(), text, range.start));
                let code = usize::try_from(range.start)
                    .ok()
                    .zip(usize::try_from(range.end).ok())
                    .and_then(|(start, end)| text.get(start..end.min(text.len())));
                if let Some(code) = code {
                    let code = code.trim_end_matches('\n');
                    source.lines =
                        Some(u64::try_from(code.split('\n').count()).unwrap_or(u64::MAX));
                    source.preview = Some(
                        code.split('\n')
                            .take(SYMBOL_PREVIEW_LINES)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            }
        }
    }

    /// The served symbols closest to `id` when the served tree has no symbol at `id`; empty
    /// when it has one that the request's source or binding selection left out.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub(super) fn closest_to_missing(
        &self,
        id: &SymbolAddress,
    ) -> Result<Vec<SymbolAddress>, RiftError> {
        let view = self.index.symbol_view()?;
        if view.established_identity(id).is_some() {
            return Ok(Vec::new());
        }
        Ok(
            closest_symbols(id, ClosestScope::Language, view.established_identities())
                .into_iter()
                .cloned()
                .collect(),
        )
    }

    /// The standard library `id` belongs to when the served tree declares nothing in the
    /// first module of `id`, with the version the dependency context names.
    ///
    /// The static analyzer records a use of such a symbol as an edge to that library with
    /// no source, and the served tree holds no publication of the library, so a read finds
    /// no candidate whether the symbol exists or not.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub(super) fn unread_library(
        &self,
        id: &SymbolAddress,
    ) -> Result<Option<rift_protocol::symbol_read::SymbolLibrary>, RiftError> {
        let Some(library) = rift_analysis::standard_library_of(id) else {
            return Ok(None);
        };
        if self.declares_first_module(id)? {
            return Ok(None);
        }
        let context = self.dependency_context();
        let version = context
            .entries()
            .iter()
            .find(|entry| {
                entry.manager == rift_dependency::STANDARD_LIBRARY_MANAGER
                    && entry.name == library.name()
            })
            .and_then(|entry| match context.declared_version(entry) {
                Some(declared)
                    if declared.kind == rift_dependency::LanguageVersionKind::Minimum =>
                {
                    Some(format!(">={}", declared.value))
                }
                Some(declared) => Some(declared.value.clone()),
                None => entry.version.clone(),
            });
        Ok(Some(rift_protocol::symbol_read::SymbolLibrary {
            name: library.name().to_owned(),
            version,
        }))
    }

    /// Whether the served tree declares the first module of `id` or anything in it.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub(super) fn declares_first_module(&self, id: &SymbolAddress) -> Result<bool, RiftError> {
        let path = id.path();
        let Some(head) = path.module().first() else {
            return Ok(false);
        };
        let module = id.with_path(&rift_protocol::identity::SymbolPath::declaration(
            vec![head.clone()],
            Vec::new(),
        ))?;
        Ok(self
            .index
            .symbol_view()?
            .established_identities()
            .any(|candidate| {
                candidate
                    .as_str()
                    .strip_prefix(module.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
            }))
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
        id: &SymbolAddress,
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

fn covers_exact_identity(index: &WorkspaceSymbolView, identity: &SymbolAddress) -> bool {
    if !index.exact_coverage_complete(identity) {
        return false;
    }
    if ShippedLanguage::of(&identity.language()) != Some(ShippedLanguage::JavaScript) {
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
    index
        .established_identities()
        .any(|candidate| candidate.as_str() == namespace || candidate.as_str().starts_with(&prefix))
}

impl ReadService {
    /// Every captured use of this snapshot as candidate-bound records, in one pass.
    ///
    /// # Errors
    /// Returns the context failure; unavailable candidate metadata remains a typed outcome.
    pub fn occurrence_records(
        &self,
    ) -> Result<
        Result<Vec<rift_protocol::occurrence::StoredOccurrence>, SymbolUnavailableReason>,
        RiftError,
    > {
        self.occurrence_records_cancellable(None, &|| false)
    }

    /// Reads those of [`Self::occurrence_records`] whose use is of one of `kinds`, all of them
    /// without `kinds`, and stops soon after `cancelled` holds.
    ///
    /// # Errors
    /// Returns what [`Self::occurrence_records`] returns, and a cancelled read.
    pub fn occurrence_records_cancellable(
        &self,
        kinds: Option<&[rift_protocol::read::EdgeKind]>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<
        Result<Vec<rift_protocol::occurrence::StoredOccurrence>, SymbolUnavailableReason>,
        RiftError,
    > {
        let context = self.local_context()?;
        let read = self
            .index
            .occurrence_records_cancellable(&context, kinds, cancelled)
            .and_then(|mut records| {
                let owner_of = |target: &SymbolAddress| self.index.external_target_owner(target);
                self.select_runtime_releases(&mut records, &owner_of, cancelled)?;
                Ok(records)
            });
        match read {
            Ok(records) => Ok(Ok(records)),
            Err(PublicationEnd::Unavailable(reason)) => Ok(Err(reason)),
            Err(PublicationEnd::Cancelled) => rift_error::errors::server::read_cancelled().fail(),
        }
    }

    /// Gives each of `records` whose target a runtime owns, by `owner_of`, the release of that
    /// runtime the project selects.
    ///
    /// `owner_of` goes over the uses of a target, so it is asked once for each target, however
    /// many records name it. The read stops before the next target once `cancelled` holds.
    ///
    /// # Errors
    /// Refuses a release the project cannot select, and a cancelled read.
    pub(super) fn select_runtime_releases<'owner>(
        &self,
        records: &mut [rift_protocol::occurrence::StoredOccurrence],
        owner_of: &dyn Fn(
            &SymbolAddress,
        ) -> Option<&'owner rift_protocol::identity::SymbolNamespace>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), PublicationEnd> {
        let mut runtimes = std::collections::BTreeMap::<SymbolAddress, _>::new();
        let mut releases = std::collections::BTreeMap::new();
        for record in records {
            let target = &mut record.target;
            if target.revision.is_some() {
                continue;
            }
            let address = &target.candidate.owner;
            let runtime = if let Some(held) = runtimes.get(address) {
                *held
            } else {
                if cancelled() {
                    return Err(PublicationEnd::Cancelled);
                }
                let runtime = owner_of(address).filter(|owner| {
                    matches!(
                        owner,
                        rift_protocol::identity::SymbolNamespace::Runtime { .. }
                    )
                });
                runtimes.insert(address.clone(), runtime);
                runtime
            };
            let Some(owner) = runtime else {
                continue;
            };
            let selected = match releases.entry(owner.clone()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    self.dependency_context()
                        .select_release(&owner.address_namespace(), None)
                        .map_err(|_| SymbolUnavailableReason::Selection)?,
                ),
            };
            target.revision.clone_from(selected);
        }
        Ok(())
    }

    /// The uses in the served project of `targets`, the addresses of one symbol outside it (the
    /// address a use asked for and the address that defines it): each use names the kind of
    /// the edge and the project symbol that holds it, once per pair, in address order.
    ///
    /// # Errors
    /// Returns the context failure, or the read failure of unavailable candidate metadata.
    pub fn project_uses_of(&self, targets: &[SymbolAddress]) -> Result<Vec<ProjectUse>, RiftError> {
        let records = self.index.target_records(&self.local_context()?, targets);
        let records = records.map_err(|reason| {
            reason.read_error(
                "symbols",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                    "the uses of the served project",
                ),
            )
        })?;
        let uses = records
            .iter()
            .filter_map(|record| {
                let from = record.owner.as_ref()?.symbol.clone();
                Some(record.kinds.iter().map(move |kind| ProjectUse {
                    kind: *kind,
                    from: from.clone(),
                }))
            })
            .flatten()
            .collect::<std::collections::BTreeSet<_>>();
        Ok(uses.into_iter().collect())
    }

    /// Reads the occurrence records of language engine and server `claims`, one list per
    /// claim in order.
    ///
    /// # Errors
    /// Returns the context failure; unavailable candidate metadata remains a typed outcome.
    pub fn claim_records(
        &self,
        claims: &[rift_protocol::index::StoredEdge],
    ) -> Result<
        Result<Vec<Vec<rift_protocol::occurrence::StoredOccurrence>>, SymbolUnavailableReason>,
        RiftError,
    > {
        Ok(self.index.claim_records(&self.local_context()?, claims))
    }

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

fn symbol_read_error(
    reason: SymbolUnavailableReason,
    request: &rift_protocol::symbol_read::SymbolCandidatesParams,
) -> RiftError {
    reason.read_error(
        "symbols",
        &rift_protocol::symbol_read::SymbolReadErrorContext::symbol(request),
    )
}

/// The served symbols a missing address may be a misspelling of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosestScope {
    /// Every symbol of the language: the module of the address may be the misspelled part.
    Language,
    /// The symbols of the language and module of the address alone.
    Module,
}

/// The served symbols in `scope` whose addresses come closest to `symbol`, nearest first: the
/// same module, then the name ranking of `rift-ranking` (identifier match class, then shared
/// trigrams of the name), then the address. Empty when `scope` holds no served symbol.
pub(super) fn closest_symbols<'a>(
    symbol: &rift_protocol::identity::SymbolAddress,
    scope: ClosestScope,
    symbols: impl Iterator<Item = &'a rift_protocol::identity::SymbolAddress>,
) -> Vec<&'a rift_protocol::identity::SymbolAddress> {
    let language = symbol.language();
    let module = symbol.path().module().to_vec();
    let wanted = symbol_name(symbol);
    let matcher = rift_ranking::IdentifierMatcher::new(&wanted);
    let wanted_trigrams = rift_ranking::trigram_set(&wanted);
    let mut closest = Vec::with_capacity(SYMBOL_CLOSEST_MAX);
    for id in symbols.filter(|id| id.language() == language) {
        let same_module = id.path().module() == module;
        if scope == ClosestScope::Module && !same_module {
            continue;
        }
        let name = symbol_name(id);
        let class = matcher
            .matches(&name, &id.qualified_path().join("::"))
            .map(|found| std::cmp::Reverse(found.class()));
        let shared = rift_ranking::trigram_set(&name)
            .intersection(&wanted_trigrams)
            .count();
        let rank = (same_module, class, shared);
        let position = closest
            .iter()
            .position(
                |(other_rank, other): &(_, &rift_protocol::identity::SymbolAddress)| {
                    rank > *other_rank || (rank == *other_rank && id < *other)
                },
            )
            .unwrap_or(closest.len());
        if position < SYMBOL_CLOSEST_MAX {
            closest.insert(position, (rank, id));
            closest.truncate(SYMBOL_CLOSEST_MAX);
        }
    }
    closest.into_iter().map(|(_, id)| id).collect()
}

/// The last path segment of `id`, the name a ranking compares.
fn symbol_name(id: &rift_protocol::identity::SymbolAddress) -> String {
    id.qualified_path().last().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests;
