use std::ops::Bound;

use rift_protocol::identity::SymbolPath;

use super::overlay::Ascending;
use super::{
    Arc, BTreeMap, BTreeSet, DocumentationCollection, DocumentationContentIdentity,
    DocumentationSourceIdentity, IdentifierMatcher, IndexedFile, Language, NormalizedGraph,
    NotebookFiles, Path, PathBuf, PortableSymbolFacts, ProjectPath, ReadableSymbol, RiftError,
    SymbolAddress, SymbolDeclarations, SymbolMatch, SymbolNamespace, TextSourceFile,
    WorkspaceIndex, WorkspaceIndexLimits, WorkspaceSemantics, errors, symbol_rank,
};

pub(in crate::workspace) mod candidates;
pub(crate) use candidates::module_identity;

pub(super) use candidates::CandidateReads;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    static ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Symbol rows visited by graph projections on the calling thread.
#[cfg(any(test, feature = "fixtures"))]
#[must_use]
pub fn symbol_rows_read() -> usize {
    ROWS.get()
}

/// Immutable source and semantic material from one admitted workspace publication.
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
    documentation: Arc<DocumentationCollection>,
    limits: WorkspaceIndexLimits,
    memory: crate::syntax_memory::SyntaxMemory,
    identity_complete: bool,
    /// The base's view an overlay reads for every path it does not shadow. The maps above
    /// then hold the overlay's own files alone.
    under: Option<ViewUnder>,
}

/// The base side of an overlay's view: the base's own view, shared and never rebuilt, and
/// the paths never read from it.
#[derive(Clone, Debug)]
struct ViewUnder {
    base: Arc<WorkspaceSymbolView>,
    shadowed: Arc<BTreeSet<ProjectPath>>,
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

    #[rift_tracing::timed("index.symbol_view", component = "index")]
    fn build_symbol_view(&self) -> Result<WorkspaceSymbolView, RiftError> {
        let declarations = self.declarations()?;
        let under = match self.under() {
            Some((base, shadowed)) => Some(ViewUnder {
                base: base.index().symbol_view()?,
                shadowed: Arc::clone(shadowed),
            }),
            None => None,
        };
        Ok(WorkspaceSymbolView {
            root: self.root.clone(),
            owner: self.owner.clone(),
            files: self.files.own().clone(),
            frameworks: self
                .files
                .own()
                .keys()
                .filter_map(|path| {
                    self.frameworks
                        .for_source(path, self.text_files.get(path).map(|file| file.file_key()))
                        .map(|context| (path.clone(), context.clone()))
                })
                .collect(),
            text_files: self.text_files.own().clone(),
            notebooks: self.notebooks.own().clone(),
            semantics: Arc::clone(&self.semantics),
            declarations: Arc::clone(declarations),
            documentation: Arc::clone(&self.documentation),
            limits: self.limits,
            memory: self.content_cache.syntax_memory.clone(),
            identity_complete: !self.inventory_partial(),
            under,
        })
    }

    /// Visits possible matches in visible address order. The second argument is true
    /// when the address has exactly one validated declaration and no file module.
    /// Other addresses still need candidate grouping to establish their names.
    ///
    /// # Errors
    /// Returns a declaration, source, cancellation or visitor failure.
    pub fn visit_symbol_names(
        &self,
        name: &str,
        descending: bool,
        select: impl Fn(&SymbolAddress, &str) -> bool,
        check: impl Fn() -> Result<(), RiftError>,
        mut visit: impl FnMut(&SymbolAddress, bool) -> Result<(), RiftError>,
    ) -> Result<(), RiftError> {
        check()?;
        let modules = self.undeclared_file_modules_named(name);
        let declarations = self.declarations()?;
        let mut modules = Vec::from_iter(modules);
        if !descending {
            modules.reverse();
        }
        for (address, object) in declarations.ordered_objects(Bound::Unbounded, descending) {
            check()?;
            if !object.may_state(|facts| select(address, facts.name())) {
                continue;
            }
            while modules.last().is_some_and(|module| {
                if descending {
                    module > address
                } else {
                    module < address
                }
            }) {
                if let Some(module) = modules.pop() {
                    visit(&module, false)?;
                }
            }
            if address.as_str().contains('#')
                && let Some((binding, origin)) = object.sole_source()
            {
                candidates::source_address(binding, origin, &self.files)?;
                visit(address, true)?;
            } else {
                object.read(address).as_ref().map_err(Clone::clone)?;
                visit(address, false)?;
            }
        }
        for module in modules.into_iter().rev() {
            visit(&module, false)?;
        }
        Ok(())
    }
}

impl SymbolDeclarations {
    pub(super) fn page(
        &self,
        identity: &SymbolAddress,
        offset: usize,
        limit: usize,
    ) -> (impl Iterator<Item = &super::Binding>, usize) {
        let total = self.bindings(identity).count();
        let page = self.bindings(identity).skip(offset).take(limit);
        (page, total)
    }
}

impl WorkspaceSymbolView {
    /// Paths of the files this view holds itself, without those it reads from a base's view.
    #[cfg(test)]
    pub(super) fn own_files(&self) -> Vec<&ProjectPath> {
        self.files.keys().chain(self.text_files.keys()).collect()
    }

    /// Retains already captured source bytes without adding semantic facts.
    ///
    /// # Errors
    /// Refuses a different root, owner or captured file identity.
    pub fn with_sources(&self, sources: &WorkspaceIndex) -> Result<Self, RiftError> {
        if self.root != sources.root || self.owner != sources.owner {
            return errors::analysis::package_input_identity_invalid().fail();
        }
        for (path, file) in &sources.text_files {
            let conflict = self.held_text(path).is_some_and(|held| {
                held.file_key() != file.file_key() || held.executable() != file.executable()
            }) || self.held_file(path).is_some_and(|held| {
                held.file_key() != file.file_key() || held.executable() != file.executable()
            });
            if conflict {
                return errors::analysis::package_input_identity_invalid().fail();
            }
        }
        let mut view = self.clone();
        for (path, file) in &sources.text_files {
            if self.held_text(path).is_none() {
                view.text_files.insert(path.clone(), Arc::clone(file));
            }
        }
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

    /// Iterates captured source files in their original path order.
    pub fn files(&self) -> impl Iterator<Item = &IndexedFile> {
        self.held_files().map(|(_, file)| file.as_ref())
    }

    /// The source files of both layers in path order: this view's own, and the base's
    /// unshadowed ones.
    fn held_files(&self) -> Box<dyn Iterator<Item = (&ProjectPath, &Arc<IndexedFile>)> + '_> {
        let own = self.files.iter();
        match &self.under {
            Some(under) => Box::new(Ascending::new(
                own,
                under
                    .base
                    .held_files()
                    .filter(|(path, _)| !under.shadowed.contains(*path)),
            )),
            None => Box::new(own),
        }
    }

    /// The view that holds `path`: this one for its own files, else the base's unless the
    /// path is shadowed.
    fn below(&self, path: &ProjectPath) -> Option<&Self> {
        let under = self.under.as_ref()?;
        (!under.shadowed.contains(path)).then_some(under.base.as_ref())
    }

    fn holding(&self, path: &ProjectPath) -> Option<&Self> {
        if self.files.contains_key(path) {
            return Some(self);
        }
        self.below(path)?.holding(path)
    }

    fn held_file(&self, path: &ProjectPath) -> Option<&Arc<IndexedFile>> {
        self.holding(path)?.files.get(path)
    }

    fn held_text(&self, path: &ProjectPath) -> Option<&Arc<TextSourceFile>> {
        self.text_files
            .get(path)
            .or_else(|| self.below(path)?.held_text(path))
    }

    /// The framework context of one source file, from the layer that holds the file.
    fn framework(&self, path: &ProjectPath) -> Option<&rift_analysis::ResolvedFramework> {
        if self.files.contains_key(path) {
            return self.frameworks.get(path);
        }
        self.below(path)?.framework(path)
    }

    /// Returns the established identity at one captured declaration position.
    #[must_use]
    pub fn symbol_fqdn_at(&self, path: &ProjectPath, position: usize) -> Option<&SymbolAddress> {
        self.declarations.address(path, position)
    }

    /// Captured source file, without any filesystem read or path selection.
    #[must_use]
    pub fn file(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.held_file(path).map(Arc::as_ref)
    }

    /// Returns the established object for one captured declaration or item range.
    /// Raw syntax without an established identity remains unaddressed.
    #[must_use]
    pub fn symbol_identity(
        &self,
        path: &ProjectPath,
        range: rift_syntax::ByteRange,
    ) -> Option<&SymbolAddress> {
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
        self.held_file(path)
            .map(|file| file.source())
            .or_else(|| self.held_text(path).map(|file| file.content()))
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
        let source = rift_syntax::SyntaxSource {
            path,
            text: file.source(),
            identity: Some(file.file_key()),
        };
        let mut syntax = super::analyze_source(
            source,
            &absolute,
            provider,
            self.limits.syntax(),
            &self.memory,
            &|| false,
        )?;
        if let Some(context) = self.framework(path) {
            let (interpreted, _, _) = context
                .apply(source, self.limits.syntax(), syntax)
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
            return match self.notebooks.get(&path) {
                Some(notebook) => crate::documentation::cell_content(notebook, identity),
                None => self.below(&path)?.documentation_content(identity),
            };
        }
        self.source(&path)
    }

    /// Resolves an established captured object, including one without source bindings.
    ///
    /// # Errors
    /// Returns the original provider failure when the object could not be assembled.
    pub fn object_by_identity(
        &self,
        identity: &SymbolAddress,
    ) -> Result<Option<ReadableSymbol>, RiftError> {
        if self.declarations.ambiguous(identity) {
            return errors::server::read_unavailable()
                .operation("symbols")
                .detail("independent candidates require source and complete binding selection")
                .fail();
        }
        self.declarations
            .object(identity)
            .map(|(identity, object)| object.read(identity).clone())
            .transpose()
    }

    /// The view's own key for an established identity, borrowed for the view's lifetime.
    #[must_use]
    pub fn established_identity(&self, identity: &SymbolAddress) -> Option<&SymbolAddress> {
        self.declarations
            .object(identity)
            .map(|(identity, _)| identity)
    }

    /// The address of every established object in address order. No object is assembled.
    pub fn established_identities(&self) -> impl Iterator<Item = &SymbolAddress> {
        self.declarations
            .held_objects()
            .map(|(identity, _)| identity)
    }

    /// Whether an established object has the whole module of `address`, which a folder above
    /// or below it does not. Only the objects of that module are looked at.
    ///
    /// # Errors
    /// Refuses a module that has no address of its own.
    pub fn declares_module(&self, address: &SymbolAddress) -> Result<bool, RiftError> {
        let module = SymbolPath::from_module(address.path().module().to_vec());
        let module = address.with_path(&module)?;
        // The members of a module follow it, and `#`, which begins them, comes before the `/`
        // of the modules below it.
        Ok(self
            .module_suffixes(&module)
            .take_while(|rest| rest.bytes().next() <= Some(b'#'))
            .any(|rest| rest.is_empty() || rest.starts_with('#')))
    }

    /// Whether this module or any module below it holds an established object.
    #[must_use]
    pub fn declares_module_tree(&self, module: &SymbolAddress) -> bool {
        self.module_suffixes(module)
            .take_while(|rest| rest.bytes().next() <= Some(b'/'))
            .any(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
    }

    fn module_suffixes<'a>(&'a self, module: &'a SymbolAddress) -> impl Iterator<Item = &'a str> {
        self.declarations
            .held_objects_from(Bound::Included(module))
            .map_while(move |(identity, _)| identity.as_str().strip_prefix(module.as_str()))
    }

    /// Every established object in address order, without cloning its captured
    /// presentation. One no read asked for before is assembled as the iterator reaches it.
    pub fn objects(
        &self,
    ) -> impl Iterator<Item = (&SymbolAddress, Result<&ReadableSymbol, RiftError>)> {
        self.objects_matching(|_, _| true)
    }

    /// The established objects of which one declaration has facts `select` accepts, in
    /// address order. The others are not assembled.
    ///
    /// An object takes its name, language and kind from one of its declarations, so a caller
    /// that looks for one of them asks here and compares the object itself: others can be
    /// among them. An object that cannot be assembled always is, with its failure.
    pub fn objects_matching<'view>(
        &'view self,
        select: impl Fn(&SymbolAddress, &PortableSymbolFacts) -> bool + 'view,
    ) -> impl Iterator<
        Item = (
            &'view SymbolAddress,
            Result<&'view ReadableSymbol, RiftError>,
        ),
    > + 'view {
        self.declarations
            .held_objects()
            .filter(move |(identity, object)| {
                #[cfg(any(test, feature = "fixtures"))]
                ROWS.set(ROWS.get() + 1);
                object.may_state(|facts| select(identity, facts))
            })
            .map(|(identity, object)| {
                let object = object.read(identity).as_ref();
                (identity, object.map_err(Clone::clone))
            })
    }

    /// Applies `select` to candidates for the given declaration names and module
    /// specifiers, retaining the ordering and errors of [`Self::objects_matching`].
    pub fn objects_matching_names<'view, F>(
        &'view self,
        names: &[&str],
        language: Option<&str>,
        select: F,
    ) -> impl Iterator<
        Item = (
            &'view SymbolAddress,
            Result<&'view ReadableSymbol, RiftError>,
        ),
    > + use<'view, F>
    where
        F: Fn(&SymbolAddress, &PortableSymbolFacts) -> bool + 'view,
    {
        let mut candidates = BTreeSet::new();
        let accepts = |id: &SymbolAddress, graph: &NormalizedGraph, pos| {
            language.is_none_or(|value| {
                // A declaration can type a value in another language. Read the
                // language of each source, including the module's own file.
                (!id.as_str().contains('#') && id.language().identity_segment() == value)
                    || graph.record_member_facts(pos).any(|(binding, facts)| {
                        binding
                            .and_then(|source| self.source_language(source.unit().key().as_str()))
                            .or_else(|| facts.map(PortableSymbolFacts::language))
                            .is_some_and(|source| source.identity_segment() == value)
                    })
                    // A recovered object's other layer may supply the language.
                    || self.declarations.recovered(id).is_some()
            })
        };
        self.declarations.named(names, &accepts, &mut candidates);
        candidates
            .into_iter()
            .filter_map(|id| self.declarations.object(id))
            .filter(move |(identity, object)| object.may_state(|facts| select(identity, facts)))
            .map(|(id, object)| (id, object.read(id).as_ref().map_err(Clone::clone)))
    }

    fn source_language(&self, path: &str) -> Option<&Language> {
        self.files
            .get(path)
            .map(|file| file.syntax().language())
            .or_else(|| {
                let under = self.under.as_ref()?;
                if under.shadowed.contains(path) {
                    return None;
                }
                under.base.source_language(path)
            })
    }

    /// Whether the captured object inventory covers all sources selected for indexing.
    #[must_use]
    pub fn objects_complete(&self) -> bool {
        self.identity_complete && self.declarations.all_established()
    }

    /// Declaration facts of unestablished objects in provider order. A symbol
    /// projection needs neither the references nor the edges of these records.
    ///
    /// # Errors
    /// Returns the original provider failure when captured facts cannot be assembled.
    pub fn unestablished_declarations<'view>(
        &'view self,
        names: Option<&[&'view str]>,
        language: Option<&str>,
    ) -> impl Iterator<Item = Result<ReadableSymbol, RiftError>> + use<'view> {
        self.unestablished(Vec::new(), names, language)
    }

    /// The unestablished objects of this view's own files, then the base's. A declaration
    /// in a path one of the `hidden` sets names belongs to a layer above and is left out.
    fn unestablished<'view>(
        &'view self,
        hidden: Vec<&'view BTreeSet<ProjectPath>>,
        names: Option<&[&'view str]>,
        language: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<ReadableSymbol, RiftError>> + 'view> {
        let below = self.under.as_ref().map(|under| {
            let mut hidden = hidden.clone();
            hidden.push(under.shadowed.as_ref());
            under.base.unestablished(hidden, names, language)
        });
        let ranges = &self.declarations.unidentified;
        let selected: Box<dyn Iterator<Item = _> + 'view> = match names {
            // A single common name may cover every run. Stream the runs in
            // provider order without materializing the matching positions.
            Some(&[name]) if language.is_none() => Box::new(ranges.iter().filter(move |range| {
                let key = &self.declarations.provider[range.start].0;
                let Some(pos) = self.semantics.record_position(key.as_str()) else {
                    return false;
                };
                let graph = self.semantics.graph();
                matches!(graph.record_state(pos), Some((_, None)))
                    && self.declarations.records.as_ref().is_some_and(|records| {
                        !records.readable(pos)
                            || graph
                                .record_member_facts(pos)
                                .any(|(_, facts)| facts.is_some_and(|facts| facts.name() == name))
                    })
            })),
            Some(names) => Box::new(
                self.declarations
                    .named_unidentified(names, language)
                    .into_iter()
                    .map(|i| &ranges[i]),
            ),
            None => Box::new(ranges.iter()),
        };
        let own = selected
            .map(|range| &self.declarations.provider[range.clone()])
            .filter(move |rows| {
                !rows
                    .iter()
                    .any(|(_, (path, _))| hidden.iter().any(|paths| paths.contains(path.as_ref())))
            })
            .map(|rows| {
                self.semantics
                    .record_position(rows[0].0.as_str())
                    .and_then(|pos| self.semantics.graph().record_at(pos))
                    .and_then(|record| self.semantics.assembled_declaration_facts(&record))
                    .and_then(ReadableSymbol::new)
                    .ok_or_else(|| errors::index::workspace_provider().error())
            });
        Box::new(own.chain(below.into_iter().flatten()))
    }

    /// Whether the captured facts establish exact absence for this language.
    #[must_use]
    pub fn identity_coverage_complete(&self, language: &Language) -> bool {
        self.identity_complete && self.declarations.language_complete(language)
    }

    /// Whether the captured facts establish exact absence for this one identity: its
    /// language is whole, or only packages other than the identity's own are incomplete.
    #[must_use]
    pub fn exact_coverage_complete(&self, identity: &SymbolAddress) -> bool {
        self.identity_complete && self.declarations.exact_complete(identity)
    }

    /// Selects physical facts from the same immutable binding page.
    ///
    /// # Errors
    /// Returns the existing result-limit refusal.
    pub fn symbols_by_identity_page(
        &self,
        identity: &SymbolAddress,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        WorkspaceIndexLimits::validate_result_limit(limit)?;
        let (bindings, total) = self.declarations.page(identity, offset, limit);
        let page = bindings
            .filter_map(|(path, index)| {
                let view = self.holding(path)?;
                let file = view.file(path)?;
                let symbol = view.semantics.placed_syntax(file).symbols().get(*index)?;
                let rank = symbol_rank(symbol, &IdentifierMatcher::new(&symbol.qualified_name))?;
                Some(SymbolMatch { file, symbol, rank })
            })
            .collect();
        Ok((page, total))
    }
}
