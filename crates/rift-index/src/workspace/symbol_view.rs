use super::{
    Arc, BTreeMap, DocumentationCollection, DocumentationContentIdentity,
    DocumentationSourceIdentity, EdgeStore, IdentifierMatcher, IndexDocument, IndexedFile,
    Language, NormalizedGraph, NotebookFiles, Path, PathBuf, ProjectPath, ReadableSymbol,
    RiftError, SymbolDeclarations, SymbolFqdn, SymbolMatch, SymbolNamespace, TextSourceFile,
    WorkspaceIndex, WorkspaceIndexLimits, WorkspaceSemantics, errors, symbol_rank,
};

mod candidates;
mod retained_size;

pub(super) use candidates::CandidateReads;

#[cfg(test)]
mod tests;

/// Immutable source, semantic and ranking material from one admitted workspace publication.
///
/// Build-only path matchers, weak rebuild caches and operation observations are not retained.
#[derive(Clone, Debug)]
pub struct WorkspaceSymbolView {
    root: PathBuf,
    owner: SymbolNamespace,
    files: BTreeMap<ProjectPath, Arc<IndexedFile>>,
    frameworks: BTreeMap<ProjectPath, rift_analysis::ResolvedFramework>,
    text_files: BTreeMap<ProjectPath, Arc<TextSourceFile>>,
    notebooks: NotebookFiles,
    semantics: Arc<WorkspaceSemantics>,
    declarations: Arc<SymbolDeclarations>,
    candidate_reads: Arc<CandidateReads>,
    documentation: Arc<DocumentationCollection>,
    documents: Arc<[IndexDocument]>,
    limits: WorkspaceIndexLimits,
    identity_complete: bool,
    retained_bytes: usize,
}

impl WorkspaceIndex {
    /// Retains the immutable material required by reads of this captured publication.
    ///
    /// # Errors
    /// Returns the captured failure when the canonical directory cannot be built.
    pub fn symbol_view(&self) -> Result<Arc<WorkspaceSymbolView>, RiftError> {
        self.symbol_view
            .get_or_init(|| self.build_symbol_view().map(Arc::new))
            .as_ref()
            .cloned()
            .map_err(Clone::clone)
    }

    fn build_symbol_view(&self) -> Result<WorkspaceSymbolView, RiftError> {
        let declarations = self
            .symbol_declarations
            .get_or_init(|| self.build_symbol_declarations().map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)?;
        let mut view = WorkspaceSymbolView {
            root: self.root.clone(),
            owner: self.owner.clone(),
            files: self.files.clone(),
            frameworks: self
                .files
                .iter()
                .filter_map(|(path, file)| {
                    self.frameworks
                        .for_source(path, file.syntax().source_digest()?)
                        .map(|context| (path.clone(), context.clone()))
                })
                .collect(),
            text_files: self.text_files.clone(),
            notebooks: self.notebooks.clone(),
            semantics: Arc::clone(&self.semantics),
            declarations: Arc::clone(declarations),
            candidate_reads: Arc::clone(&self.candidate_reads),
            documentation: Arc::clone(&self.documentation),
            documents: Arc::from(self.index_documents()),
            limits: self.limits,
            identity_complete: !self.inventory_partial(),
            retained_bytes: 0,
        };
        view.retained_bytes = retained_size::measure(&view);
        Ok(view)
    }
}

impl SymbolDeclarations {
    pub(super) fn page(
        &self,
        identity: &SymbolFqdn,
        offset: usize,
        limit: usize,
        source_order: bool,
    ) -> (impl Iterator<Item = &(ProjectPath, usize)>, usize) {
        let bindings = self.canonical.get(identity).map_or(&[][..], Vec::as_slice);
        let total = bindings.len();
        let start = offset.min(total);
        let end = start.saturating_add(limit).min(total);
        let order = self
            .contribution_order
            .get(identity)
            .filter(|_| source_order);
        let page = (start..end)
            .map(move |position| &bindings[order.map_or(position, |order| order[position])]);
        (page, total)
    }
}

impl WorkspaceSymbolView {
    /// Retains already captured source bytes without adding semantic facts.
    ///
    /// # Errors
    /// Refuses a different root, owner or captured file identity.
    pub fn with_sources(&self, sources: &WorkspaceIndex) -> Result<Self, RiftError> {
        if self.root != sources.root || self.owner != sources.owner {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        for (path, file) in &sources.text_files {
            let conflict = self.text_files.get(path).is_some_and(|held| {
                held.digest() != file.digest() || held.executable() != file.executable()
            }) || self.files.get(path).is_some_and(|held| {
                held.digest() != file.digest() || held.executable() != file.executable()
            });
            if conflict {
                return errors::analysis::package_input_identity_invalid().fail();
            }
        }
        let mut view = self.clone();
        for (path, file) in &sources.text_files {
            view.text_files
                .entry(path.clone())
                .or_insert_with(|| Arc::clone(file));
        }
        view.retained_bytes = retained_size::measure(&view);
        Ok(view)
    }

    /// Root of the captured workspace, independent of the caller's current directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fixed local owner established before normalization.
    #[must_use]
    pub const fn namespace(&self) -> &SymbolNamespace {
        &self.owner
    }

    /// Bounds applied to the captured source and facts.
    #[must_use]
    pub const fn limits(&self) -> WorkspaceIndexLimits {
        self.limits
    }

    /// Maximum result count admitted by this publication.
    #[must_use]
    pub const fn results_max(&self) -> usize {
        self.limits.results_max()
    }

    /// Iterates captured source files in their original path order.
    pub fn files(&self) -> impl Iterator<Item = &IndexedFile> {
        self.files.values().map(Arc::as_ref)
    }

    /// Returns the established identity at one captured declaration position.
    #[must_use]
    pub fn symbol_fqdn_at(&self, path: &ProjectPath, position: usize) -> Option<&SymbolFqdn> {
        self.declarations.address(path, position)
    }

    /// Captured source file, without any filesystem read or path selection.
    #[must_use]
    pub fn file(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.files.get(path).map(Arc::as_ref)
    }

    /// Returns the established object for one captured declaration or item range.
    /// Raw syntax without an established identity remains unaddressed.
    #[must_use]
    pub fn symbol_identity(
        &self,
        path: &ProjectPath,
        range: rift_syntax::ByteRange,
    ) -> Option<&SymbolFqdn> {
        let position = self
            .file(path)?
            .syntax()
            .symbols()
            .iter()
            .position(|symbol| symbol.range == range || symbol.item_range == range)?;
        self.declarations.address(path, position)
    }

    /// Returns accepted source bytes from the captured syntax or text catalog.
    #[must_use]
    pub fn source(&self, path: &ProjectPath) -> Option<&str> {
        self.files
            .get(path)
            .map(|file| file.source())
            .or_else(|| self.text_files.get(path).map(|file| file.content()))
    }

    /// Parses captured bytes with their admitted language, framework context and bounds, and
    /// returns the document with its complete syntax element table.
    ///
    /// No path matcher or filesystem read selects the provider. Temporary syntax element material
    /// remains bounded by the captured syntax limits and is not stored after the read.
    ///
    /// # Errors
    /// Returns the captured source or syntax refusal when syntax element reconstruction fails.
    pub fn syntax(
        &self,
        path: &ProjectPath,
    ) -> Result<Option<rift_syntax::SyntaxDocument>, RiftError> {
        let Some(file) = self.file(path) else {
            return Ok(None);
        };
        let absolute = self.root.join(path.as_str());
        let provider = rift_syntax::registry::provider_for_language(file.syntax().language())
            .ok_or_else(|| {
                rift_error::errors::index::workspace_syntax()
                    .path(&absolute)
                    .error()
            })?;
        let mut syntax = super::analyze_source(
            path,
            file.source(),
            &absolute,
            provider,
            self.limits.syntax(),
        )?;
        if let Some(context) = self.frameworks.get(path) {
            let (interpreted, _, _) = context
                .apply(
                    rift_syntax::SyntaxSource {
                        path,
                        text: file.source(),
                    },
                    self.limits.syntax(),
                    syntax,
                )
                .map_err(|error| {
                    rift_error::errors::index::workspace_syntax()
                        .path(&absolute)
                        .cause(error)
                        .error()
                })?;
            syntax = interpreted;
        }
        Ok(Some(syntax))
    }

    /// Captured normalized graph, shared with the original publication.
    #[must_use]
    pub fn normalized_graph(&self) -> &NormalizedGraph {
        self.semantics.graph()
    }

    /// Captured reference adjacency, shared with the original publication.
    #[must_use]
    pub fn edges(&self) -> &EdgeStore {
        self.semantics.edges()
    }

    /// Ranking documents derived from the captured source and declaration facts.
    #[must_use]
    pub fn index_documents(&self) -> &[IndexDocument] {
        &self.documents
    }

    /// Captured documentation facts, including original source ownership.
    #[must_use]
    pub fn documentation(&self) -> &DocumentationCollection {
        &self.documentation
    }

    /// Returns bytes addressed by one captured documentation source or notebook cell.
    #[must_use]
    pub fn documentation_content(&self, identity: &DocumentationContentIdentity) -> Option<&str> {
        let DocumentationSourceIdentity::Project { path } = &identity.source else {
            return None;
        };
        let path = rift_core::ProjectPath::new(path.0.as_str()).ok()?;
        if identity.cell.is_some() {
            return crate::documentation::content(&self.notebooks, identity);
        }
        self.files
            .get(&path)
            .map(|file| file.source())
            .or_else(|| self.text_files.get(&path).map(|file| file.content()))
    }

    /// Resolves an established captured object, including one without source bindings.
    ///
    /// # Errors
    /// Returns the original provider failure when the object could not be assembled.
    pub fn object_by_identity(
        &self,
        identity: &SymbolFqdn,
    ) -> Result<Option<ReadableSymbol>, RiftError> {
        if self.declarations.objects.get(identity) == Some(&None) {
            return errors::server::read_unavailable()
                .operation("symbols")
                .detail("independent candidates require source and complete binding selection")
                .fail();
        }
        self.declarations
            .assembled
            .get(identity)
            .map(|object| object.as_ref().cloned().map_err(Clone::clone))
            .transpose()
    }

    /// Iterates established objects without cloning their captured presentation.
    pub fn objects(
        &self,
    ) -> impl Iterator<Item = (&SymbolFqdn, Result<&ReadableSymbol, RiftError>)> {
        self.declarations
            .assembled
            .iter()
            .map(|(identity, object)| (identity, object.as_ref().map_err(Clone::clone)))
    }

    /// Whether the captured object inventory covers all sources selected for indexing.
    #[must_use]
    pub fn objects_complete(&self) -> bool {
        self.identity_complete && self.declarations.objects.values().all(Option::is_some)
    }

    /// Iterates captured objects with a declaration whose canonical identity is unestablished.
    ///
    /// # Errors
    /// Returns the original provider failure when captured facts cannot be assembled.
    pub fn unestablished_objects(&self) -> impl Iterator<Item = Result<ReadableSymbol, RiftError>> {
        self.declarations
            .provider
            .iter()
            .filter(|(_, bindings)| {
                bindings
                    .iter()
                    .any(|(path, position)| self.declarations.address(path, *position).is_none())
            })
            .map(|(provider, _)| {
                ReadableSymbol::assembled_by(&self.semantics, provider)
                    .ok_or_else(|| errors::index::workspace_provider().error())
            })
    }

    /// Whether the captured facts establish exact absence for this language.
    #[must_use]
    pub fn identity_coverage_complete(&self, language: &Language) -> bool {
        self.identity_complete && self.declarations.language_complete(language)
    }

    /// Whether the captured facts establish exact absence for this one identity: its
    /// language is whole, or only packages other than the identity's own are incomplete.
    #[must_use]
    pub fn exact_coverage_complete(&self, identity: &SymbolFqdn) -> bool {
        self.identity_complete && self.declarations.exact_complete(identity)
    }

    /// Selects one page from immutable binding order and returns the complete binding count.
    ///
    /// # Errors
    /// Returns the existing result-limit refusal or missing captured binding failure.
    pub fn declarations_by_identity_page(
        &self,
        identity: &SymbolFqdn,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<rift_protocol::symbol_read::SymbolContribution>, usize), RiftError> {
        self.validate_result_limit(limit)?;
        let (bindings, total) = self.declarations.page(identity, offset, limit, true);
        let page = bindings
            .map(|binding| {
                self.declarations
                    .facts
                    .get(binding)
                    .cloned()
                    .ok_or_else(|| errors::index::workspace_provider().error())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((page, total))
    }

    /// Selects physical facts from the same immutable binding page.
    ///
    /// # Errors
    /// Returns the existing result-limit refusal.
    pub fn symbols_by_identity_page(
        &self,
        identity: &SymbolFqdn,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        self.symbol_matches_page(identity, offset, limit, false)
    }

    /// Selects one page of contributions in source unit and byte range order.
    ///
    /// # Errors
    /// Returns the existing result-limit refusal.
    pub fn contributions_by_identity_page(
        &self,
        identity: &SymbolFqdn,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        self.symbol_matches_page(identity, offset, limit, true)
    }

    fn symbol_matches_page(
        &self,
        identity: &SymbolFqdn,
        offset: usize,
        limit: usize,
        source_order: bool,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        self.validate_result_limit(limit)?;
        let (bindings, total) = self
            .declarations
            .page(identity, offset, limit, source_order);
        let page = bindings
            .filter_map(|(path, index)| {
                let file = self.file(path)?;
                let symbol = file.syntax().symbols().get(*index)?;
                let rank = symbol_rank(symbol, &IdentifierMatcher::new(&symbol.qualified_name))?;
                Some(SymbolMatch { file, symbol, rank })
            })
            .collect();
        Ok((page, total))
    }

    fn validate_result_limit(&self, limit: usize) -> Result<(), RiftError> {
        self.limits.validate_result_limit(limit)
    }
}
