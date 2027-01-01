//! Symbol candidate and presence reads at the revision a service serves.

use rift_error::RiftError;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{
    SYMBOL_CLOSEST_MAX, SymbolUnavailableReason, UnreadablePlace, UnreadablePlaceKind,
};

use rift_index::{PublicationEnd, WorkspaceSymbolView};

use super::ReadService;
use crate::file_lines::FileLines;

/// The most lines of code a source preview holds.
const SYMBOL_PREVIEW_LINES: usize = 100;

#[cfg(test)]
thread_local! {
    /// How often this thread passed over the served symbols for closest names.
    static CLOSEST_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How often this thread normalized the names of a served symbol for them.
    static NAMES_NORMALIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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

    /// The closest served names in the module of a missing library symbol.
    #[must_use]
    pub fn closest_in_module<'a>(
        symbol: &SymbolAddress,
        names: impl Iterator<Item = &'a SymbolAddress>,
    ) -> Vec<&'a SymbolAddress> {
        closest_symbols(symbol, ClosestScope::Module, names)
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
        self.explain_missing(std::slice::from_mut(&mut answer))?;
        self.place_sources(std::slice::from_mut(&mut answer));
        Ok(answer)
    }

    /// Names, for each of `answers` without a candidate, its library, else the closest served
    /// symbols. The closest symbols of all of them take one pass over the served symbols.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub fn explain_missing(
        &self,
        answers: &mut [rift_protocol::symbol_read::SymbolCandidatesResult],
    ) -> Result<(), RiftError> {
        self.explain_missing_cancellable(answers, &|| false)
    }

    /// Like [`Self::explain_missing`], stopping at cancellation even in a batch
    /// made up entirely of library addresses.
    ///
    /// # Errors
    /// Returns the index read failure or a cancelled read.
    pub fn explain_missing_cancellable(
        &self,
        answers: &mut [rift_protocol::symbol_read::SymbolCandidatesResult],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let missing = answers.iter_mut();
        let missing = missing.filter(|answer| {
            answer.pagination.total == 0 && !answer.undeclared && answer.unreadable.is_none()
        });
        let missing = missing.map(|answer| Unexplained {
            fqdn: &answer.fqdn,
            library: &mut answer.library,
            unreadable: &mut answer.unreadable,
            closest: &mut answer.closest,
        });
        self.explain(missing, cancelled)
    }

    /// Names, for each of `answers` without a candidate, its library, else the closest served
    /// symbols, in one pass as [`Self::explain_missing`] does. The pass stops soon after
    /// `cancelled` holds.
    ///
    /// # Errors
    /// Returns the index read failure, and a cancelled read.
    pub fn explain_missing_edges(
        &self,
        answers: &mut [rift_protocol::mcp_edges::SymbolEdgesResult],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let missing = answers.iter_mut();
        let missing = missing.filter(|answer| answer.pagination.total == 0);
        let missing = missing.map(|answer| Unexplained {
            fqdn: &answer.fqdn,
            library: &mut answer.library,
            unreadable: &mut answer.unreadable,
            closest: &mut answer.closest,
        });
        self.explain(missing, cancelled)
    }

    fn explain<'answer>(
        &self,
        missing: impl Iterator<Item = Unexplained<'answer>>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), RiftError> {
        let mut unknown = Vec::new();
        // An unwatched environment marker can change between requests. All the
        // addresses of one library in this batch share the same observation.
        let mut libraries = std::collections::BTreeMap::new();
        for answer in missing {
            if cancelled() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            *answer.library = self.unread_library(answer.fqdn)?.map(|library| {
                libraries
                    .entry(library)
                    .or_insert_with(|| self.library_details(library, cancelled))
                    .clone()
            });
            // An address the served tree holds was left out by the source or the binding of
            // the request, so it is no misspelling.
            if answer.library.is_some()
                || self
                    .index
                    .symbol_view()?
                    .established_identity(answer.fqdn)
                    .is_some()
            {
                continue;
            }
            *answer.unreadable = self.unreadable_place(answer.fqdn)?;
            if answer.unreadable.is_none() {
                unknown.push(answer);
            }
        }
        if cancelled() {
            return rift_error::errors::server::read_cancelled().fail();
        }
        if unknown.is_empty() {
            return Ok(());
        }
        let wanted = unknown
            .iter()
            .map(|answer| answer.fqdn.clone())
            .collect::<Vec<_>>();
        let view = self.index.symbol_view()?;
        let awaited = |position: usize| !position.is_multiple_of(SYMBOLS_PER_LOOK) || !cancelled();
        let symbols = view.established_identities().enumerate();
        let symbols = symbols.take_while(|(position, _)| awaited(*position));
        let symbols = symbols.map(|(_, symbol)| symbol);
        let closest = closest_to_each(&wanted, ClosestScope::Language, symbols);
        if cancelled() {
            return rift_error::errors::server::read_cancelled().fail();
        }
        for (answer, closest) in unknown.into_iter().zip(closest) {
            *answer.closest = closest.into_iter().cloned().collect();
        }
        Ok(())
    }

    /// Reads candidates like [`Self::symbol_candidates`], and leaves an address without one
    /// unexplained: [`Self::explain_missing`] passes over every served symbol. Its sources have
    /// no line and no preview until [`Self::place_sources`] sets them.
    ///
    /// # Errors
    /// Returns the failures of [`Self::symbol_candidates`].
    pub fn held_symbol_candidates(
        &self,
        request: &rift_protocol::symbol_read::SymbolCandidatesParams,
        context: &rift_protocol::context::LocalContext,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError> {
        request.check_page()?;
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
        let answer = catalog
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
        Ok(answer)
    }

    /// A snapshot of a child checkout indexes paths from the child root. The selector
    /// identifies that checkout and does not form part of the path inside it.
    fn symbol_source_path(
        &self,
        source: &rift_protocol::identity::SourceAddress,
    ) -> Option<rift_core::ProjectPath> {
        use rift_protocol::identity::{SourceNamespace, SourceTarget};
        let Some(child) = self.source_state.submodule.as_deref() else {
            return super::source_bytes::publication_path(source).ok();
        };
        match (source.namespace(), source.target()) {
            (SourceNamespace::Local, SourceTarget::Path(path))
                if source.selector("submodule") == Some(child) =>
            {
                rift_core::ProjectPath::new(path.clone()).ok()
            }
            _ => None,
        }
    }

    /// Sets the line where each local source of `answers` begins, read from the served file,
    /// with its line count and the first lines of its code. A source whose file the index does
    /// not hold keeps none of them.
    ///
    /// `answers` are reads of this service, so all of them name one state of each file, and a
    /// file is scanned once however many of the symbols it holds.
    pub fn place_sources(
        &self,
        answers: &mut [rift_protocol::symbol_read::SymbolCandidatesResult],
    ) {
        let mut lines = FileLines::default();
        for source in answers
            .iter_mut()
            .flat_map(|answer| answer.candidates.iter_mut())
            .flat_map(|candidate| candidate.sources.iter_mut())
        {
            let Some(range) = source.uri.range() else {
                continue;
            };
            let Some(path) = self.symbol_source_path(&source.uri) else {
                continue;
            };
            if let Some(file) = self.index.file(&path) {
                let Some(range) = file.decoded_range(range) else {
                    continue;
                };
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

    /// [`Self::unreadable_place`] of a symbol that the served tree does not hold and that can
    /// belong to a standard library, which then names it.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub(super) fn unreadable_symbol(
        &self,
        id: &SymbolAddress,
    ) -> Result<Option<UnreadablePlace>, RiftError> {
        match self.unread_library(id)? {
            Some(_) => Ok(None),
            None => self.unreadable_place(id),
        }
    }

    /// The file or folder `id` points into when this process may not open it and the served
    /// tree holds nothing there, or the `Cargo.toml` whose syntax error can hide the crate of `id`
    /// when the served tree declares nothing in that crate.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub fn unreadable_place(
        &self,
        id: &SymbolAddress,
    ) -> Result<Option<UnreadablePlace>, RiftError> {
        let denied = self.index.denied_place_of(id)?;
        if denied.is_some() {
            return Ok(denied.and_then(unreadable_entry));
        }
        let Some(manifests) = self.index.unnamed_rust_manifests(id) else {
            return Ok(None);
        };
        // A crate of a binary, an example or a test has its name from no library.
        if self.declares_first_module(id)? {
            return Ok(None);
        }
        let mut places = manifests.iter();
        let Some((path, line)) = places.next() else {
            return Ok(None);
        };
        Ok(Some(UnreadablePlace {
            kind: UnreadablePlaceKind::File,
            path: path.as_str().to_owned(),
            line: line.and_then(|number| u64::try_from(number).ok()),
            other_manifests: places.map(|(file, _)| file.as_str().to_owned()).collect(),
        }))
    }

    /// The standard library `id` belongs to when the served tree declares nothing in the
    /// first module of `id`.
    ///
    /// The static analyzer records a use of such a symbol as an edge to that library with
    /// no source, and the served tree holds no publication of the library, so a read finds
    /// no candidate whether the symbol exists or not.
    ///
    /// # Errors
    /// Returns the index read failure.
    fn unread_library(
        &self,
        id: &SymbolAddress,
    ) -> Result<Option<rift_dependency::StandardLibrary>, RiftError> {
        let Some(library) = rift_analysis::standard_library_of(id) else {
            return Ok(None);
        };
        if self.declares_first_module(id)? {
            return Ok(None);
        }
        let context = self.dependency_context();
        crate::require_runtime_version(context, &library.symbol_namespace().address_namespace())?;
        Ok(Some(library))
    }

    fn library_details(
        &self,
        library: rift_dependency::StandardLibrary,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> rift_protocol::symbol_read::SymbolLibrary {
        let context = self.dependency_context();
        let key = (rift_dependency::STANDARD_LIBRARY_MANAGER, library.name());
        let entries = context.entries();
        let first =
            entries.partition_point(|entry| (entry.manager.as_str(), entry.name.as_str()) < key);
        let version = entries
            .get(first)
            .filter(|entry| (entry.manager.as_str(), entry.name.as_str()) == key)
            .and_then(|entry| match context.declared_version(entry) {
                Some(declared)
                    if library == rift_dependency::StandardLibrary::Python
                        && !declared.python_environment_current(
                            self.index.root(),
                            &mut crate::dependency::FilesystemInputs::cancellable(
                                crate::dependency::ResolutionPolicy::from(
                                    &self.dependency_configuration,
                                ),
                                cancelled,
                            ),
                        ) =>
                {
                    None
                }
                Some(declared)
                    if declared.kind == rift_dependency::LanguageVersionKind::Minimum =>
                {
                    Some(format!(">={}", declared.value))
                }
                Some(declared) => Some(declared.value.clone()),
                None => entry.version.clone(),
            });
        rift_protocol::symbol_read::SymbolLibrary {
            name: library.name().to_owned(),
            version,
        }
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
        Ok(self.index.symbol_view()?.declares_module_tree(&module))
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

/// The place that `warning` names, if permission is what it lacks.
pub(super) fn unreadable_entry(
    warning: &rift_index::WorkspaceIndexWarning,
) -> Option<UnreadablePlace> {
    let kind = match warning {
        rift_index::WorkspaceIndexWarning::UnreadableSource(_) => UnreadablePlaceKind::File,
        rift_index::WorkspaceIndexWarning::UnreadableFolder(_) => UnreadablePlaceKind::Folder,
        _ => return None,
    };
    let path = warning.path().as_str().to_owned();
    Some(UnreadablePlace {
        kind,
        path,
        line: None,
        other_manifests: Vec::new(),
    })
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
    pub fn project_uses_of(
        &self,
        targets: &[SymbolAddress],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<ProjectUse>, RiftError> {
        let records = self.index.adjacent_records_cancellable(
            &self.local_context()?,
            targets,
            rift_protocol::read::TraversalDirection::In,
            cancelled,
        );
        if cancelled() {
            return rift_error::errors::server::read_cancelled().fail();
        }
        let records = records.map_err(|reason| {
            reason.read_error(
                "symbols",
                &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                    "the uses of the served project",
                ),
            )
        })?;
        let mut uses = std::collections::BTreeSet::new();
        for record in records {
            if cancelled() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            if let Some(owner) = record.owner {
                for kind in record.kinds {
                    uses.insert(ProjectUse {
                        kind,
                        from: owner.symbol.clone(),
                    });
                }
            }
        }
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

/// An answer without a candidate, and where it says why.
struct Unexplained<'answer> {
    fqdn: &'answer SymbolAddress,
    library: &'answer mut Option<rift_protocol::symbol_read::SymbolLibrary>,
    unreadable: &'answer mut Option<UnreadablePlace>,
    closest: &'answer mut Vec<SymbolAddress>,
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
pub(super) fn closest_symbols<'symbols>(
    symbol: &SymbolAddress,
    scope: ClosestScope,
    symbols: impl Iterator<Item = &'symbols SymbolAddress>,
) -> Vec<&'symbols SymbolAddress> {
    closest_to_each(std::slice::from_ref(symbol), scope, symbols)
        .pop()
        .unwrap_or_default()
}

/// How many served symbols a pass for closest names compares between two looks at whether
/// anybody still waits for it.
const SYMBOLS_PER_LOOK: usize = 1_024;

/// What [`closest_symbols`] gives for each address of `wanted`, from one pass over `symbols`.
/// The names of a symbol are normalized once and its trigrams looked up once, however many
/// addresses they are compared with.
fn closest_to_each<'symbols>(
    wanted: &[SymbolAddress],
    scope: ClosestScope,
    symbols: impl Iterator<Item = &'symbols SymbolAddress>,
) -> Vec<Vec<&'symbols SymbolAddress>> {
    #[cfg(test)]
    CLOSEST_PASSES.set(CLOSEST_PASSES.get() + 1);
    let paths = wanted.iter().map(SymbolAddress::path).collect::<Vec<_>>();
    let mut searches = paths.iter().map(ClosestSearch::new).collect::<Vec<_>>();
    // The positions of the searches in each language, and of those whose name has a trigram.
    let mut languages = Vec::<(rift_protocol::read::Language, Vec<usize>)>::new();
    let mut sharing = std::collections::HashMap::<String, Vec<usize>>::new();
    for (position, (symbol, path)) in wanted.iter().zip(&paths).enumerate() {
        let language = symbol.language();
        match languages.iter_mut().find(|(each, _)| *each == language) {
            Some((_, positions)) => positions.push(position),
            None => languages.push((language, vec![position])),
        }
        for trigram in rift_ranking::trigram_set(last_component(path)) {
            sharing.entry(trigram).or_default().push(position);
        }
    }
    let mut shared = vec![0; searches.len()];
    for id in symbols {
        let language = id.language();
        let Some((_, positions)) = languages.iter().find(|(each, _)| *each == language) else {
            continue;
        };
        let path = id.path();
        let in_scope = |search: &ClosestSearch<'_, '_>| {
            scope == ClosestScope::Language || path.module() == search.module
        };
        if !positions.iter().any(|&at| in_scope(&searches[at])) {
            continue;
        }
        let name = last_component(&path);
        let qualified_name = path.as_components().join("::");
        let names = declaration_names(name, &qualified_name);
        shared.fill(0);
        for trigram in rift_ranking::trigram_set(name) {
            for &position in sharing.get(&trigram).into_iter().flatten() {
                shared[position] += 1;
            }
        }
        for &position in positions {
            if !in_scope(&searches[position]) {
                continue;
            }
            let search = &mut searches[position];
            let same_module = path.module() == search.module;
            let class = search
                .matcher
                .matches_names(&names)
                .map(|found| std::cmp::Reverse(found.class()));
            search.offer(id, (same_module, class, shared[position]));
        }
    }
    searches
        .into_iter()
        .map(|search| search.closest.into_iter().map(|(_, id)| id).collect())
        .collect()
}

/// The names of one served symbol, normalized for the comparison with every wanted address.
fn declaration_names<'name>(
    name: &'name str,
    qualified_name: &'name str,
) -> rift_ranking::DeclarationNames<'name> {
    #[cfg(test)]
    NAMES_NORMALIZED.set(NAMES_NORMALIZED.get() + 1);
    rift_ranking::DeclarationNames::new(name, qualified_name)
}

/// How close a served symbol comes to a wanted address: whether it is in the same module, how
/// its name matches, and how many trigrams the names share. The greater is the closer.
type ClosestRank = (
    bool,
    Option<std::cmp::Reverse<rift_ranking::IdentifierMatchClass>>,
    usize,
);

/// One wanted address, and the closest symbols a pass has met so far, nearest first.
struct ClosestSearch<'wanted, 'symbols> {
    module: &'wanted [String],
    matcher: rift_ranking::IdentifierMatcher<'wanted>,
    closest: Vec<(ClosestRank, &'symbols SymbolAddress)>,
}

impl<'wanted, 'symbols> ClosestSearch<'wanted, 'symbols> {
    fn new(path: &'wanted rift_protocol::identity::SymbolPath) -> Self {
        Self {
            module: path.module(),
            matcher: rift_ranking::IdentifierMatcher::new(last_component(path)),
            closest: Vec::with_capacity(SYMBOL_CLOSEST_MAX),
        }
    }

    /// Keeps `id` when it comes closer than one of the symbols kept so far. The smaller address
    /// wins between equal ranks.
    fn offer(&mut self, id: &'symbols SymbolAddress, rank: ClosestRank) {
        let position = self
            .closest
            .iter()
            .position(|(other_rank, other)| {
                rank > *other_rank || (rank == *other_rank && id < *other)
            })
            .unwrap_or(self.closest.len());
        if position < SYMBOL_CLOSEST_MAX {
            self.closest.insert(position, (rank, id));
            self.closest.truncate(SYMBOL_CLOSEST_MAX);
        }
    }
}

/// The last component of `path`, the name a ranking compares.
fn last_component(path: &rift_protocol::identity::SymbolPath) -> &str {
    path.as_components().last().map_or("", String::as_str)
}

#[cfg(test)]
mod tests;
