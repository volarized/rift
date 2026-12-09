//! Builds one workspace documentation collection from held file bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, Weak};

use rift_analysis::DocumentationSelection;
use rift_analysis::documentation::notebook::{
    NotebookCellContent, NotebookContent, decode_notebook_with_limits,
};
use rift_analysis::documentation::{
    DocumentationCollection, DocumentationDeclaration, DocumentationDeclarationDependencies,
    DocumentationInput, DocumentationLimits, DocumentationSourceSet, DocumentationSymbol,
    collect_documentation_incremental, content_chunk_identity, content_digest,
};
use rift_core::ProjectPath as CoreProjectPath;
use rift_error::{RiftError, errors};
use rift_protocol::documentation::{
    DocumentationChunk, DocumentationContentIdentity, DocumentationDigest,
    DocumentationSelectionReason, DocumentationSource, DocumentationSourceFormat,
    DocumentationSourceIdentity, DocumentationWarningKind,
};
use rift_protocol::read::{
    Language, ProjectPath, SourceKind, SourceLocationKind, SymbolFqdn, SymbolOrigin, TextRange,
};
use rift_ranking::{
    DocumentFields, DocumentKind, IDENTIFIER_TERMS_BYTES_MAX, IndexDocument,
    SearchableField as RankingField, identifier_terms,
};

use crate::chunk::text_chunks;
use crate::semantic::WorkspaceSemantics;
use crate::workspace::{IndexedFile, LeftOut, TextSourceFile, document, file_name};

/// Held notebook cell content, keyed by its canonical owner.
pub(crate) type NotebookFiles = BTreeMap<CoreProjectPath, HeldNotebook>;

#[derive(Clone, Debug)]
pub(crate) struct HeldNotebook {
    digest: DocumentationDigest,
    limits: DocumentationLimits,
    outcome: Arc<NotebookOutcome>,
}

mod retained_size;

#[derive(Clone, Debug)]
enum NotebookOutcome {
    Decoded(NotebookContent),
    Omitted(DocumentationWarningKind),
}

impl HeldNotebook {
    fn content(&self) -> Option<&NotebookContent> {
        match self.outcome.as_ref() {
            NotebookOutcome::Decoded(content) => Some(content),
            NotebookOutcome::Omitted(_) => None,
        }
    }
}

/// Where attachment eligibility is checked for this publication.
#[derive(Clone, Copy)]
pub(crate) enum AttachmentSelection {
    Scan,
    DuringAdmission,
}

type AttachmentSource<'source> = (&'source CoreProjectPath, &'source IndexedFile);
type PhysicalDeclaration<'name> = (&'name str, u64, u64);

/// The accepted documentation facts and optional exact ordered attachment sources.
pub(crate) struct AcceptedDeclarations<'source> {
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    facts: OnceLock<Vec<DeclarationFacts<'source>>>,
    count: usize,
    attachment_sources: Option<Vec<AttachmentSource<'source>>>,
    filed: DeclarationFiles,
}

/// Readable declaration identities retained with the source publication that proved them.
///
/// The files are held as a base and an overlay. The base is one immutable map. An index
/// layered over the publication of another checkout shares that publication's base and
/// holds in the overlay only the paths it changes: a replaced or added file, or `None` for
/// a path the base holds and this index does not. A read resolves the overlay first, then
/// the base. An index that is not layered is its own base and holds no overlay.
#[derive(Debug, Default)]
pub(crate) struct DeclarationFiles {
    base: Arc<BTreeMap<CoreProjectPath, Arc<FileDeclarations>>>,
    overlay: BTreeMap<CoreProjectPath, Option<Arc<FileDeclarations>>>,
    /// Whether the base is the one another checkout published.
    layered: bool,
    /// The base of the last publication this index was weighed against and did not take:
    /// its overlay would have reached the share that starts a base of its own.
    declined: Option<Weak<BTreeMap<CoreProjectPath, Arc<FileDeclarations>>>>,
}

/// An overlay that reaches one part in this many of the paths its index holds starts a
/// new base: half of the file count.
pub(crate) const OVERLAY_SHARE_DIVISOR: usize = 2;

impl DeclarationFiles {
    /// The declarations filed at `path`: the overlay's when it names the path, otherwise
    /// the base's.
    fn get(&self, path: &CoreProjectPath) -> Option<&Arc<FileDeclarations>> {
        match self.overlay.get(path) {
            Some(changed) => changed.as_ref(),
            None => self.base.get(path),
        }
    }

    /// `by_path`, the declarations of every file of one index, as its own base.
    fn own(by_path: BTreeMap<CoreProjectPath, Arc<FileDeclarations>>) -> Self {
        Self {
            base: Arc::new(by_path),
            overlay: BTreeMap::new(),
            layered: false,
            declined: None,
        }
    }

    /// Files `by_path`, the declarations of every file of one index rebuilt from
    /// `previous`.
    ///
    /// A rebuild of a layered index stays over the same base. Any other index is its own
    /// base.
    fn over(
        by_path: BTreeMap<CoreProjectPath, Arc<FileDeclarations>>,
        previous: Option<&Self>,
    ) -> Self {
        match previous {
            Some(previous) if previous.layered => Self::layered(by_path, &previous.base),
            Some(previous) => Self {
                declined: previous.declined.clone(),
                ..Self::own(by_path)
            },
            None => Self::own(by_path),
        }
    }

    /// These files over the base `published`, the publication of another checkout, holds.
    pub(crate) fn layered_over(self, published: &Self) -> Self {
        let by_path = self
            .files()
            .into_iter()
            .map(|(path, filed)| (path.clone(), Arc::clone(filed)))
            .collect();
        Self::layered(by_path, &published.base)
    }

    /// Files `by_path` over `base`.
    ///
    /// The overlay keeps the files that are not the very files the base holds at the same
    /// path, and names the base paths `by_path` leaves out. When the overlay would reach
    /// one part in [`OVERLAY_SHARE_DIVISOR`] of the paths `by_path` holds, `by_path`
    /// becomes a base of its own.
    fn layered(
        by_path: BTreeMap<CoreProjectPath, Arc<FileDeclarations>>,
        base: &Arc<BTreeMap<CoreProjectPath, Arc<FileDeclarations>>>,
    ) -> Self {
        let mut overlay = BTreeMap::new();
        for (path, filed) in &by_path {
            if base.get(path).is_none_or(|held| !Arc::ptr_eq(held, filed)) {
                overlay.insert(path.clone(), Some(Arc::clone(filed)));
            }
        }
        for path in base.keys() {
            if !by_path.contains_key(path) {
                overlay.insert(path.clone(), None);
            }
        }
        if overlay.len() >= by_path.len().div_ceil(OVERLAY_SHARE_DIVISOR) {
            return Self {
                declined: Some(Arc::downgrade(base)),
                ..Self::own(by_path)
            };
        }
        Self {
            base: Arc::clone(base),
            overlay,
            layered: true,
            declined: None,
        }
    }

    /// Every filed path with its declarations, in path order.
    fn files(&self) -> Vec<(&CoreProjectPath, &Arc<FileDeclarations>)> {
        let mut files = self
            .base
            .iter()
            .filter(|(path, _)| !self.overlay.contains_key(*path))
            .chain(
                self.overlay
                    .iter()
                    .filter_map(|(path, changed)| Some((path, changed.as_ref()?))),
            )
            .collect::<Vec<_>>();
        if !self.overlay.is_empty() {
            files.sort_unstable_by_key(|(path, _)| *path);
        }
        files
    }

    /// How many paths this index and `other` file under the very same declarations.
    #[cfg(test)]
    pub(crate) fn shared_with(&self, other: &Self) -> usize {
        self.files()
            .into_iter()
            .filter(|(path, filed)| other.get(path).is_some_and(|held| Arc::ptr_eq(held, filed)))
            .count()
    }

    /// A handle that upgrades while any index still reads this base.
    #[cfg(test)]
    pub(crate) fn base_readers(&self) -> std::sync::Weak<impl Sized + use<>> {
        Arc::downgrade(&self.base)
    }

    /// These files as they are, recording that the base `published` holds was declined.
    pub(crate) fn declining(mut self, published: &Self) -> Self {
        self.declined = Some(Arc::downgrade(&published.base));
        self
    }

    /// Whether this index was weighed against the base `published` holds: it is layered
    /// over that base, or it declined that base and became its own.
    pub(crate) fn weighed_against(&self, published: &Self) -> bool {
        self.shares_base_with(published)
            || self.declined.as_ref().is_some_and(|declined| {
                std::ptr::eq(declined.as_ptr(), Arc::as_ptr(&published.base))
            })
    }

    /// Whether this index and `other` read one base.
    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.base, &other.base)
    }

    /// The paths this index holds apart from its base, in path order.
    pub(crate) fn overlay_paths(&self) -> impl Iterator<Item = &CoreProjectPath> {
        self.overlay.keys()
    }
}

#[derive(Debug)]
struct FileDeclarations {
    source: Arc<DocumentationContentIdentity>,
    rows: Vec<Option<Arc<ReadableIdentity>>>,
    count: usize,
    examples: Vec<rift_protocol::identity::SymbolFqdn>,
    attaches: bool,
    attachment_candidate_rows: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum DeclarationInputs<'facts, 'source> {
    Accepted {
        declarations: DeclarationRows<'facts>,
        attachment_sources: &'facts [AttachmentSource<'source>],
    },
    Scanned(&'facts [DeclarationFacts<'source>]),
}

#[derive(Clone, Copy)]
pub(crate) struct DeclarationRows<'files> {
    files: &'files BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    filed: &'files DeclarationFiles,
    count: usize,
}

impl<'files> DeclarationRows<'files> {
    fn validated(self) -> Result<Vec<DocumentationDeclaration<'files>>, RiftError> {
        let mut declarations = Vec::with_capacity(self.count);
        for (path, file) in self.files {
            let saved = self.filed.get(path).expect("every held file is filed");
            for (symbol, readable) in file.syntax().symbols().iter().zip(&saved.rows) {
                let Some(readable) = readable else {
                    continue;
                };
                declarations.push(checked_declaration(path, symbol, readable, &saved.source)?);
            }
        }
        Ok(declarations)
    }
}

impl<'source> AcceptedDeclarations<'source> {
    pub(crate) fn inputs(&self) -> DeclarationInputs<'_, 'source> {
        if let Some(sources) = &self.attachment_sources {
            return DeclarationInputs::Accepted {
                declarations: DeclarationRows {
                    files: self.files,
                    filed: &self.filed,
                    count: self.count,
                },
                attachment_sources: sources,
            };
        }
        let facts = self.facts.get_or_init(|| {
            let mut facts = Vec::with_capacity(self.count);
            for (path, file) in self.files {
                let saved = self.filed.get(path).expect("every held file is filed");
                facts.extend(file.syntax().symbols().iter().zip(&saved.rows).filter_map(
                    |(symbol, readable)| {
                        let readable = readable.as_ref()?;
                        Some(DeclarationFacts::from_source(
                            path,
                            symbol,
                            Arc::clone(&readable.symbol),
                            Arc::clone(&saved.source),
                            Arc::clone(&readable.language),
                        ))
                    },
                ));
            }
            facts
        });
        DeclarationInputs::Scanned(facts)
    }

    pub(crate) fn into_filed(self) -> DeclarationFiles {
        self.filed
    }

    pub(crate) fn filed(&self) -> &DeclarationFiles {
        &self.filed
    }

    pub(crate) const fn accepted_count(&self) -> usize {
        self.count
    }
}

/// Collects declarations the semantic publication accepted.
pub(crate) fn declarations<'source>(
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    semantics: &WorkspaceSemantics,
    owner: &rift_protocol::identity::SymbolNamespace,
    selection: AttachmentSelection,
    previous: Option<&DeclarationFiles>,
) -> (
    AcceptedDeclarations<'source>,
    Vec<rift_protocol::identity::SymbolFqdn>,
) {
    let mut count = 0usize;
    let mut examples = Vec::new();
    // Declarations sharing one identity share one record. Assembling the record once per
    // declaration cost the record's Contribution count each time, plus a scan of every
    // reference and edge in the graph: quadratic in the number of colliding declarations.
    // Each record's readable identity is answered once and reused.
    let mut records = Vec::new();
    records.resize_with(semantics.graph().record_count(), || None);
    let collect_attachments = matches!(selection, AttachmentSelection::DuringAdmission);
    let mut attachment_sources = collect_attachments.then(Vec::new);
    let mut attachment_candidate_rows = 0_usize;
    let mut by_path = BTreeMap::new();
    let mut carried_files = 0_usize;
    for (path, file) in files {
        let symbols = file.syntax().symbols();
        let retained = previous
            .filter(|_| semantics.carries_declaration_identities(path))
            .and_then(|previous| previous.get(path))
            .filter(|prior| prior.rows.len() == symbols.len());
        let cached = if let Some(prior) = retained {
            carried_files += 1;
            Arc::clone(prior)
        } else {
            let language = file.syntax().language().identity_segment();
            let rows = symbols
                .iter()
                .map(|symbol| {
                    let identity = symbol.provider_address(&language, path.as_str());
                    let position = semantics.record_position(&identity)?;
                    records
                        .get_mut(position)?
                        .get_or_insert_with(|| {
                            ReadableIdentity::at(semantics, position, owner).map(Arc::new)
                        })
                        .clone()
                })
                .collect();
            Arc::new(FileDeclarations::new(path, symbols, rows))
        };
        count = count.saturating_add(cached.count);
        for example in &cached.examples {
            if examples.len() == crate::workspace::CANONICAL_EXAMPLES_MAX {
                break;
            }
            if !examples.contains(example) {
                examples.push(example.clone());
            }
        }
        if let Some(sources) = &mut attachment_sources {
            attachment_candidate_rows += cached.attachment_candidate_rows;
            if cached.attaches {
                sources.push((path, file.as_ref()));
            }
        }
        by_path.insert(path.clone(), cached);
    }
    if let Some(sources) = &attachment_sources {
        rift_tracing::debug!(
            component = "documentation",
            operation = "documentation.attachment_admission",
            declaration_rows = count,
            carried_files,
            attachment_sources = sources.len(),
            attachment_candidate_rows,
        );
    }
    examples.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    (
        AcceptedDeclarations {
            files,
            facts: OnceLock::new(),
            count,
            attachment_sources,
            filed: DeclarationFiles::over(by_path, previous),
        },
        examples,
    )
}

impl FileDeclarations {
    fn new(
        path: &CoreProjectPath,
        symbols: &[rift_syntax::SyntaxSymbol],
        rows: Vec<Option<Arc<ReadableIdentity>>>,
    ) -> Self {
        let mut attachment = AttachmentAdmission::default();
        let mut examples = Vec::new();
        let mut count = 0usize;
        for (symbol, readable) in symbols.iter().zip(&rows) {
            if !symbol.documentation_ranges.is_empty() {
                attachment.consider(symbol, readable.is_some());
            }
            if let Some(readable) = readable {
                count += 1;
                if readable.owned
                    && examples.len() < crate::workspace::CANONICAL_EXAMPLES_MAX
                    && !examples.contains(&readable.canonical)
                {
                    examples.push(readable.canonical.clone());
                }
            }
        }
        let accepted = symbols
            .iter()
            .zip(&rows)
            .filter(|(_, readable)| readable.is_some())
            .map(|(symbol, _)| physical_symbol(symbol));
        let mut attachment_candidate_rows = 0;
        let attaches = attachment.applies(accepted, &mut attachment_candidate_rows);
        Self {
            source: Arc::new(project_namespace(path, None)),
            rows,
            count,
            examples,
            attaches,
            attachment_candidate_rows,
        }
    }
}

#[derive(Default)]
struct AttachmentAdmission<'file> {
    confirmed: bool,
    unresolved: BTreeSet<PhysicalDeclaration<'file>>,
}

impl<'file> AttachmentAdmission<'file> {
    fn consider(&mut self, symbol: &'file rift_syntax::SyntaxSymbol, readable: bool) {
        if self.confirmed {
            return;
        }
        if readable {
            self.confirmed = true;
        } else {
            self.unresolved.insert(physical_symbol(symbol));
        }
    }

    fn applies(
        &self,
        mut accepted: impl Iterator<Item = PhysicalDeclaration<'file>>,
        examined: &mut usize,
    ) -> bool {
        // Provider ordinals differ even when two syntax rows share a name and range.
        // The ordinary collector admits the physical tuple if either row was accepted.
        self.confirmed
            || (!self.unresolved.is_empty()
                && accepted.any(|declaration| {
                    *examined += 1;
                    self.unresolved.contains(&declaration)
                }))
    }
}

fn physical_symbol(symbol: &rift_syntax::SyntaxSymbol) -> PhysicalDeclaration<'_> {
    (
        symbol.qualified_name.as_str(),
        symbol.range.start,
        symbol.range.end,
    )
}

/// One record's established identity, parsed once for every declaration the record holds.
#[derive(Debug)]
struct ReadableIdentity {
    canonical: rift_protocol::identity::SymbolFqdn,
    symbol: Arc<DocumentationSymbol>,
    language: Arc<Language>,
    /// Whether the identity's owner is the workspace owner.
    owned: bool,
}

impl ReadableIdentity {
    fn at(
        semantics: &WorkspaceSemantics,
        position: usize,
        owner: &rift_protocol::identity::SymbolNamespace,
    ) -> Option<Self> {
        let canonical = semantics.readable_identity_at(position)?;
        let symbol = DocumentationSymbol::new(
            SymbolFqdn::parse(canonical.as_str()).expect("canonical symbol FQDN"),
        );
        let (identity_owner, language) = symbol.scope();
        Some(Self {
            canonical: canonical.clone(),
            language: Arc::new(language.clone()),
            owned: *identity_owner == owner.address_namespace(),
            symbol: Arc::new(symbol),
        })
    }
}

/// The selected source inputs and admitted declaration rows of one publication.
#[derive(Clone, Copy)]
pub(crate) struct WorkspaceDocumentationInputs<'snapshot> {
    pub(crate) files: &'snapshot BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    pub(crate) text: &'snapshot BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    pub(crate) declarations: &'snapshot DeclarationFiles,
}

/// Whether the existing collection answers a named source rebuild exactly.
pub(crate) fn can_reuse_collection(
    collection: &DocumentationCollection,
    selection: &DocumentationSelection,
    previous: WorkspaceDocumentationInputs<'_>,
    current: WorkspaceDocumentationInputs<'_>,
    declarations: usize,
) -> bool {
    if declarations > rift_protocol::index::PACKAGE_SYMBOLS_CEILING as usize {
        return refuse_collection_reuse("declaration_limit");
    }
    if previous.text.iter().any(|(path, old)| {
        current
            .text
            .get(path)
            .is_none_or(|new| !Arc::ptr_eq(old, new))
            && selection.format(path.as_str()).is_some()
    }) || current
        .text
        .keys()
        .any(|path| !previous.text.contains_key(path) && selection.format(path.as_str()).is_some())
    {
        return refuse_collection_reuse("text_selection");
    }
    let Some(queries) = collection.declaration_dependencies() else {
        return refuse_collection_reuse("dependency_cache");
    };
    // A kept file table proves every one of its accepted rows. For replaced tables, look
    // at both generations so a removed match and a new match each invalidate resolution.
    for (before, after) in [(&previous, &current), (&current, &previous)] {
        for (path, declarations) in before.declarations.files() {
            if after
                .declarations
                .get(path)
                .is_some_and(|after| Arc::ptr_eq(declarations, after))
                && (!declarations.attaches
                    || before
                        .files
                        .get(path)
                        .zip(after.files.get(path))
                        .is_some_and(|(old, new)| {
                            Arc::ptr_eq(old.source_content(), new.source_content())
                        }))
            {
                continue;
            }
            if selection.format(path.as_str()).is_some()
                || collection.source(&declarations.source).is_some()
            {
                return refuse_collection_reuse("documentation_source");
            }
            let counterpart = after
                .files
                .get(path)
                .zip(after.declarations.get(path))
                .map(|(file, declarations)| (file.as_ref(), declarations.as_ref()));
            if before.files.get(path).is_none_or(|file| {
                has_documentation_dependency(path, file, declarations, counterpart, &queries)
            }) {
                return refuse_collection_reuse("declaration_dependency");
            }
        }
    }
    true
}

fn refuse_collection_reuse(reason: &'static str) -> bool {
    rift_tracing::info!(
        component = "documentation",
        operation = "documentation.reuse_refused",
        reason,
        "Rebuilt documentation for a changed collection input"
    );
    false
}

fn has_documentation_dependency(
    path: &CoreProjectPath,
    file: &IndexedFile,
    declarations: &FileDeclarations,
    counterpart: Option<(&IndexedFile, &FileDeclarations)>,
    queries: &DocumentationDeclarationDependencies<'_>,
) -> bool {
    file.syntax()
        .symbols()
        .iter()
        .zip(&declarations.rows)
        .enumerate()
        .any(|(position, (symbol, readable))| {
            if !symbol.documentation_ranges.is_empty() {
                return true;
            }
            readable.as_ref().is_some_and(|readable| {
                // On a path with no collected or attached documentation, the link and
                // inline-name indexes observe spelling and identity. A move changes the
                // declaration's range without changing their answers.
                let unchanged = counterpart.is_some_and(|(file, declarations)| {
                    file.syntax()
                        .symbols()
                        .get(position)
                        .zip(declarations.rows.get(position).and_then(Option::as_deref))
                        .is_some_and(|(other, identity)| {
                            symbol.name == other.name
                                && symbol.qualified_name == other.qualified_name
                                && symbol.range.start <= symbol.range.end
                                && other.range.start <= other.range.end
                                && readable.canonical == identity.canonical
                                && readable.language == identity.language
                        })
                });
                if unchanged {
                    return false;
                }
                readable
                    .symbol
                    .declaration_in_project(
                        &readable.language,
                        &symbol.name,
                        &symbol.qualified_name,
                        &declarations.source,
                        path,
                        TextRange {
                            start: symbol.range.start,
                            end: symbol.range.end,
                        },
                    )
                    .map_or(true, |declaration| queries.contains(&declaration))
            })
        })
}

/// Builds a validated documentation collection and decoded notebook cells from the text
/// files `selection` collects as documentation.
pub(crate) fn build<'source>(
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    text_files: &'source BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    declarations: DeclarationInputs<'_, 'source>,
    selection: &DocumentationSelection,
    chunk_bytes_max: usize,
    limits: &DocumentationLimits,
    previous: Option<(&DocumentationCollection, &NotebookFiles)>,
) -> Result<(DocumentationCollection, NotebookFiles), RiftError> {
    rift_tracing::traced!(
        component = "documentation",
        operation = "documentation.collect",
        sources = text_files.len(),
        {
            check_regular_source_count(text_files, selection, limits)?;
            let mut omissions = Vec::new();
            let notebooks = decode_notebooks(
                text_files,
                selection,
                previous.map(|(_, notebooks)| notebooks),
                &mut omissions,
                limits,
            )?;
            let mut collected = CollectedInputs {
                limits: *limits,
                input_bytes: 0,
                inputs: Vec::new(),
                omissions,
                previous: previous.map(|(documentation, _)| documentation),
                chunk_bytes_max,
                reused_inputs: 0,
            };
            for (path, file) in text_files {
                let Some(source_format) = selection.format(path.as_str()) else {
                    continue;
                };
                if source_format == DocumentationSourceFormat::Notebook {
                    let Some(notebook) = notebooks.get(path).and_then(HeldNotebook::content) else {
                        continue;
                    };
                    append_notebook_inputs(
                        path,
                        file,
                        notebook,
                        source_format,
                        chunk_bytes_max,
                        &mut collected,
                    )?;
                    continue;
                }
                append_regular_input(
                    path,
                    file,
                    files.get(path).map(Arc::as_ref),
                    source_format,
                    &mut collected,
                )?;
            }

            append_attached_inputs(files, &declarations, &mut collected)?;

            rift_tracing::debug!(
                component = "documentation",
                operation = "documentation.prepared_inputs",
                reused = collected.reused_inputs,
                selected = collected.inputs.len(),
            );
            let collection = finish_collection(
                collected.inputs,
                declarations,
                collected.omissions,
                previous.map(|(documentation, _)| documentation),
                limits,
            )?;
            Ok((collection, notebooks))
        }
    )
}

#[derive(Default)]
struct CollectedInputs<'source, 'previous> {
    limits: DocumentationLimits,
    input_bytes: u64,
    inputs: Vec<DocumentationInput<'source>>,
    omissions: Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
    previous: Option<&'previous DocumentationCollection>,
    chunk_bytes_max: usize,
    reused_inputs: usize,
}

impl<'source> CollectedInputs<'source, '_> {
    fn reuse_input(
        &mut self,
        identity: &DocumentationContentIdentity,
        text: &'source Arc<String>,
        syntax: Option<&Arc<rift_syntax::SyntaxFacts>>,
        format: DocumentationSourceFormat,
        source_bytes: u64,
    ) -> bool {
        let Some(input) = self.previous.and_then(|previous| {
            previous.reuse_source_input(
                identity,
                text,
                syntax,
                format,
                self.chunk_bytes_max,
                self.limits,
            )
        }) else {
            return false;
        };
        self.input_bytes = self.input_bytes.saturating_add(source_bytes);
        self.inputs.push(input);
        self.reused_inputs += 1;
        true
    }
}

fn append_notebook_inputs<'source>(
    path: &CoreProjectPath,
    file: &'source TextSourceFile,
    notebook: &'source NotebookContent,
    source_format: DocumentationSourceFormat,
    chunk_bytes_max: usize,
    collected: &mut CollectedInputs<'source, '_>,
) -> Result<(), RiftError> {
    for cell in notebook.cells() {
        let identity = project_namespace(path, Some(cell.cell().clone()));
        let source = source(&identity, cell, source_format, file.content());
        check_next_source_count(
            path,
            collected.inputs.len(),
            collected.omissions.len(),
            &collected.limits,
        )?;
        let source_bytes = u64::try_from(cell.text().len()).unwrap_or(u64::MAX);
        if source_bytes > collected.limits.source_bytes_max()
            || collected.input_bytes.saturating_add(source_bytes)
                > collected.limits.total_bytes_max()
        {
            collected
                .omissions
                .push((identity, DocumentationWarningKind::SourceUnavailable));
            continue;
        }
        let chunks = content_chunks(&identity, cell.text(), chunk_bytes_max)?;
        match DocumentationInput::with_limits(source, cell.text(), &collected.limits)
            .and_then(|input| input.with_chunks(chunks))
        {
            Ok(input) => {
                collected.input_bytes = collected.input_bytes.saturating_add(source_bytes);
                collected.inputs.push(input);
            }
            Err(error) => collected.omissions.push((identity, warning_kind(&error))),
        }
    }
    Ok(())
}

fn append_regular_input<'source>(
    path: &CoreProjectPath,
    file: &'source TextSourceFile,
    indexed: Option<&'source IndexedFile>,
    source_format: DocumentationSourceFormat,
    collected: &mut CollectedInputs<'source, '_>,
) -> Result<(), RiftError> {
    let identity = project_namespace(path, None);
    let text = file.content();
    check_next_source_count(
        path,
        collected.inputs.len(),
        collected.omissions.len(),
        &collected.limits,
    )?;
    let source_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
    if source_bytes > collected.limits.source_bytes_max()
        || collected.input_bytes.saturating_add(source_bytes) > collected.limits.total_bytes_max()
    {
        collected
            .omissions
            .push((identity, DocumentationWarningKind::SourceUnavailable));
        return Ok(());
    }
    let indexed = indexed.filter(|_| {
        matches!(
            source_format,
            DocumentationSourceFormat::Markdown | DocumentationSourceFormat::Mdx
        )
    });
    if collected.reuse_input(
        &identity,
        file.shared_content(),
        indexed.map(IndexedFile::syntax_facts),
        source_format,
        source_bytes,
    ) {
        return Ok(());
    }
    let source = source_text(&identity, text, source_format);
    let chunks = regular_chunks(path, text, collected.chunk_bytes_max);
    let mut input = match DocumentationInput::with_limits(source, text, &collected.limits)
        .and_then(|input| input.with_chunks(chunks))
    {
        Ok(input) => input,
        Err(error) => {
            collected.omissions.push((identity, warning_kind(&error)));
            return Ok(());
        }
    };
    if let Some(indexed) = indexed {
        match input.with_indexed_syntax(indexed.path(), indexed.syntax_facts()) {
            Ok(validated) => input = validated,
            Err(error) => {
                collected.omissions.push((identity, warning_kind(&error)));
                return Ok(());
            }
        }
    }
    collected.input_bytes = collected.input_bytes.saturating_add(source_bytes);
    collected
        .inputs
        .push(input.with_shared_text(file.shared_content(), collected.chunk_bytes_max));
    Ok(())
}

fn finish_collection(
    inputs: Vec<DocumentationInput<'_>>,
    declarations: DeclarationInputs<'_, '_>,
    omissions: Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
    previous: Option<&DocumentationCollection>,
    limits: &DocumentationLimits,
) -> Result<DocumentationCollection, RiftError> {
    let sources = DocumentationSourceSet::with_limits(inputs, limits)?;
    let declarations = rift_tracing::traced!(
        component = "documentation",
        operation = "documentation.checked_declarations",
        {
            match declarations {
                DeclarationInputs::Accepted { declarations, .. } => declarations.validated(),
                DeclarationInputs::Scanned(facts) => {
                    facts.iter().map(DeclarationFacts::validated).collect()
                }
            }
        }
    )?;
    let collection = rift_tracing::traced!(
        component = "documentation",
        operation = "collect_documentation_incremental",
        phase = "collect_documentation_incremental",
        sources = sources.sources().len(),
        declarations = declarations.len(),
        { collect_documentation_incremental(previous, &sources, &declarations)? }
    );
    if omissions.is_empty() {
        return Ok(collection);
    }
    collection.with_source_omissions(omissions)
}

fn decode_notebooks(
    text_files: &BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    selection: &DocumentationSelection,
    previous: Option<&NotebookFiles>,
    omissions: &mut Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
    limits: &DocumentationLimits,
) -> Result<NotebookFiles, RiftError> {
    let mut notebooks = NotebookFiles::new();
    for (path, file) in text_files.iter().filter(|(path, _)| {
        selection.format(path.as_str()) == Some(DocumentationSourceFormat::Notebook)
    }) {
        let identity = project_namespace(path, None);
        let digest = content_digest(file.content().as_bytes());
        if let Some(previous) = previous
            .and_then(|notebooks| notebooks.get(path))
            .filter(|notebook| notebook.digest == digest && notebook.limits == *limits)
        {
            notebooks.insert(path.clone(), previous.clone());
            if let NotebookOutcome::Omitted(kind) = previous.outcome.as_ref() {
                check_next_source_count(path, 0, omissions.len(), limits)?;
                omissions.push((identity, *kind));
            }
            continue;
        }
        match decode_notebook_with_limits(file.content(), &identity, limits) {
            Ok(notebook) => {
                notebooks.insert(
                    path.clone(),
                    HeldNotebook {
                        digest,
                        limits: *limits,
                        outcome: Arc::new(NotebookOutcome::Decoded(notebook)),
                    },
                );
            }
            Err(error) => {
                let kind = warning_kind(&error);
                check_next_source_count(path, 0, omissions.len(), limits)?;
                omissions.push((identity, kind));
                notebooks.insert(
                    path.clone(),
                    HeldNotebook {
                        digest,
                        limits: *limits,
                        outcome: Arc::new(NotebookOutcome::Omitted(kind)),
                    },
                );
            }
        }
    }
    Ok(notebooks)
}

fn append_attached_inputs<'source>(
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    declarations: &DeclarationInputs<'_, 'source>,
    collected: &mut CollectedInputs<'source, '_>,
) -> Result<(), RiftError> {
    let facts = match declarations {
        DeclarationInputs::Accepted {
            attachment_sources, ..
        } => {
            for &(path, file) in *attachment_sources {
                append_attached_input(path, file, project_namespace(path, None), collected)?;
            }
            return Ok(());
        }
        DeclarationInputs::Scanned(facts) => facts,
    };
    let attached_symbols = attached_symbols(facts);
    for (path, file) in files {
        let identity = project_namespace(path, None);
        if has_attached_declaration(file, path, &identity, &attached_symbols) {
            append_attached_input(path, file, identity, collected)?;
        }
    }
    Ok(())
}

fn append_attached_input<'source>(
    path: &CoreProjectPath,
    file: &'source IndexedFile,
    identity: DocumentationContentIdentity,
    collected: &mut CollectedInputs<'source, '_>,
) -> Result<(), RiftError> {
    check_next_source_count(
        path,
        collected.inputs.len(),
        collected.omissions.len(),
        &collected.limits,
    )?;
    let text = file.source();
    let source_bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
    if source_bytes > collected.limits.source_bytes_max()
        || collected.input_bytes.saturating_add(source_bytes) > collected.limits.total_bytes_max()
    {
        collected
            .omissions
            .push((identity, DocumentationWarningKind::SourceUnavailable));
        return Ok(());
    }
    let format = DocumentationSourceFormat::AttachedComment;
    if collected.reuse_input(
        &identity,
        file.source_content(),
        Some(file.syntax_facts()),
        format,
        source_bytes,
    ) {
        return Ok(());
    }
    let mut source = source_text(&identity, text, format);
    source.language = Some(file.syntax().language().clone());
    let chunks = regular_chunks(path, text, collected.chunk_bytes_max);
    let input = DocumentationInput::with_limits(source, text, &collected.limits)
        .and_then(|input| input.with_chunks(chunks))
        .and_then(|input| input.with_indexed_syntax(file.path(), file.syntax_facts()));
    match input {
        Ok(input) => {
            collected.input_bytes = collected.input_bytes.saturating_add(source_bytes);
            collected
                .inputs
                .push(input.with_shared_text(file.source_content(), collected.chunk_bytes_max));
        }
        Err(error) => collected.omissions.push((identity, warning_kind(&error))),
    }
    Ok(())
}

type AttachedSymbols<'declarations> =
    BTreeMap<&'declarations DocumentationContentIdentity, BTreeSet<(&'declarations str, u64, u64)>>;

fn attached_symbols<'a>(declarations: &'a [DeclarationFacts<'_>]) -> AttachedSymbols<'a> {
    let mut by_source = BTreeMap::new();
    for declaration in declarations {
        by_source
            .entry(declaration.source.as_ref())
            .or_insert_with(BTreeSet::new)
            .insert(declaration.physical_key());
    }
    by_source
}

fn has_attached_declaration(
    file: &IndexedFile,
    _path: &CoreProjectPath,
    identity: &DocumentationContentIdentity,
    attached_symbols: &AttachedSymbols<'_>,
) -> bool {
    let Some(accepted_symbols) = attached_symbols.get(identity) else {
        return false;
    };
    file.syntax().symbols().iter().any(|symbol| {
        !symbol.documentation_ranges.is_empty()
            && accepted_symbols.contains(&physical_symbol(symbol))
    })
}

fn check_regular_source_count(
    text_files: &BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    selection: &DocumentationSelection,
    limits: &DocumentationLimits,
) -> Result<(), RiftError> {
    let mut count = 0_usize;
    for path in text_files.keys().filter(|path| {
        selection
            .format(path.as_str())
            .is_some_and(|source_format| source_format != DocumentationSourceFormat::Notebook)
    }) {
        count = count.saturating_add(1);
        limits.check_source_count(count).map_err(|_| {
            errors::index::workspace_documentation_limit()
                .path(path)
                .field("sources")
                .observed(count)
                .maximum(limits.sources_max() as usize)
                .error()
        })?;
    }
    Ok(())
}

fn check_next_source_count(
    path: &CoreProjectPath,
    inputs: usize,
    omissions: usize,
    limits: &DocumentationLimits,
) -> Result<(), RiftError> {
    let count = inputs.saturating_add(omissions).saturating_add(1);
    limits.check_source_count(count).map_err(|_| {
        errors::index::workspace_documentation_limit()
            .path(path)
            .field("sources")
            .observed(count)
            .maximum(limits.sources_max() as usize)
            .error()
    })
}

/// Derives searchable text documents for decoded notebook cells.
pub(crate) fn cell_documents(
    notebooks: &NotebookFiles,
    chunk_bytes_max: usize,
    left_out: &mut LeftOut,
) -> Vec<IndexDocument> {
    cell_documents_from(notebooks.iter(), chunk_bytes_max, left_out)
}

/// Derives notebook cell documents for a bounded set of changed paths.
pub(crate) fn cell_documents_for(
    notebooks: &NotebookFiles,
    chunk_bytes_max: usize,
    paths: &std::collections::BTreeSet<CoreProjectPath>,
    left_out: &mut LeftOut,
) -> Vec<IndexDocument> {
    cell_documents_from(
        paths
            .iter()
            .filter_map(|path| notebooks.get_key_value(path)),
        chunk_bytes_max,
        left_out,
    )
}

fn cell_documents_from<'notebooks>(
    notebooks: impl Iterator<Item = (&'notebooks CoreProjectPath, &'notebooks HeldNotebook)>,
    chunk_bytes_max: usize,
    left_out: &mut LeftOut,
) -> Vec<IndexDocument> {
    let mut documents = Vec::new();
    for (path, notebook) in notebooks {
        let name = file_name(path);
        let Some(content) = notebook.content() else {
            continue;
        };
        for cell in content.cells() {
            let owner = project_namespace(path, Some(cell.cell().clone()));
            let chunks = text_chunks(cell.text(), chunk_bytes_max);
            for (index, chunk) in chunks.iter().enumerate() {
                let ordinal = u32::try_from(index).unwrap_or_else(|_| {
                    unreachable!("one bounded notebook cell cannot have u32 chunks: index={index}")
                });
                let identity = content_chunk_identity(&owner, ordinal).unwrap_or_else(|error| {
                    unreachable!(
                        "validated notebook cell must have a ranking identity: error={error}"
                    )
                });
                let terms = name.as_deref().map_or_else(String::new, |name| {
                    identifier_terms([name], IDENTIFIER_TERMS_BYTES_MAX)
                });
                let fields = DocumentFields::empty()
                    .with_optional(RankingField::Name, name.as_deref())
                    .with(RankingField::IdentifierTerms, terms)
                    .with(RankingField::FileContent, chunk.content());
                if let Some(document) =
                    document(identity, path, DocumentKind::TextFile, fields, left_out)
                {
                    documents.push(document);
                }
            }
        }
    }
    documents
}

/// Returns cell text by content owner, without returning parent notebook JSON.
pub(crate) fn content<'a>(
    notebooks: &'a NotebookFiles,
    identity: &DocumentationContentIdentity,
) -> Option<&'a str> {
    let DocumentationSourceIdentity::Project { path } = &identity.source else {
        return None;
    };
    let cell_identity = identity.cell.as_ref()?;
    let path = CoreProjectPath::new(path.0.as_str()).ok()?;
    notebooks
        .get(&path)?
        .content()?
        .cells()
        .iter()
        .find(|cell| cell.cell() == cell_identity)
        .map(NotebookCellContent::text)
}

/// Exact syntax declarations accepted by workspace semantic publication.
pub(crate) struct DeclarationFacts<'source> {
    path: &'source CoreProjectPath,
    symbol: Arc<DocumentationSymbol>,
    language: Arc<Language>,
    name: &'source str,
    qualified_name: &'source str,
    source: Arc<DocumentationContentIdentity>,
    range: TextRange,
}

impl<'source> DeclarationFacts<'source> {
    #[cfg(test)]
    fn new(
        file: &'source IndexedFile,
        symbol: &'source rift_syntax::SyntaxSymbol,
        identity: SymbolFqdn,
    ) -> Self {
        Self::from_source(
            file.path(),
            symbol,
            Arc::new(DocumentationSymbol::new(identity)),
            Arc::new(project_namespace(file.path(), None)),
            Arc::new(file.syntax().language().clone()),
        )
    }

    fn from_source(
        path: &'source CoreProjectPath,
        symbol: &'source rift_syntax::SyntaxSymbol,
        identity: Arc<DocumentationSymbol>,
        source: Arc<DocumentationContentIdentity>,
        language: Arc<Language>,
    ) -> Self {
        Self {
            path,
            symbol: identity,
            language,
            name: &symbol.name,
            qualified_name: &symbol.qualified_name,
            source,
            range: TextRange {
                start: symbol.range.start,
                end: symbol.range.end,
            },
        }
    }

    fn physical_key(&self) -> PhysicalDeclaration<'_> {
        (self.qualified_name, self.range.start, self.range.end)
    }

    fn validated(&self) -> Result<DocumentationDeclaration<'_>, RiftError> {
        self.symbol.declaration_in_project(
            &self.language,
            self.name,
            self.qualified_name,
            &self.source,
            self.path,
            self.range.clone(),
        )
    }
}

fn checked_declaration<'a>(
    path: &CoreProjectPath,
    symbol: &'a rift_syntax::SyntaxSymbol,
    readable: &'a ReadableIdentity,
    source: &'a DocumentationContentIdentity,
) -> Result<DocumentationDeclaration<'a>, RiftError> {
    readable.symbol.declaration_in_project(
        &readable.language,
        &symbol.name,
        &symbol.qualified_name,
        source,
        path,
        TextRange {
            start: symbol.range.start,
            end: symbol.range.end,
        },
    )
}

fn source_text(
    identity: &DocumentationContentIdentity,
    text: &str,
    format: DocumentationSourceFormat,
) -> DocumentationSource {
    let digest = content_digest(text.as_bytes());
    DocumentationSource {
        identity: identity.clone(),
        revision: digest.clone(),
        content_digest: digest,
        origin: project_origin(),
        format,
        media_type: media_type(format).to_owned(),
        selection: if format == DocumentationSourceFormat::AttachedComment {
            DocumentationSelectionReason::AttachedComment
        } else {
            DocumentationSelectionReason::Workspace
        },
        byte_length: u64::try_from(text.len()).unwrap_or(u64::MAX),
        language: None,
        physical_ranges: Vec::new(),
        license: None,
    }
}

fn source(
    identity: &DocumentationContentIdentity,
    cell: &NotebookCellContent,
    format: DocumentationSourceFormat,
    notebook_text: &str,
) -> DocumentationSource {
    let digest = content_digest(cell.text().as_bytes());
    DocumentationSource {
        identity: identity.clone(),
        revision: content_digest(notebook_text.as_bytes()),
        content_digest: digest,
        origin: project_origin(),
        format,
        media_type: media_type(format).to_owned(),
        selection: DocumentationSelectionReason::Workspace,
        byte_length: u64::try_from(cell.text().len()).unwrap_or(u64::MAX),
        language: cell.declared_language().cloned(),
        physical_ranges: cell.physical_ranges().to_vec(),
        license: None,
    }
}

fn project_namespace(
    path: &CoreProjectPath,
    cell: Option<rift_protocol::documentation::NotebookCell>,
) -> DocumentationContentIdentity {
    DocumentationContentIdentity {
        source: DocumentationSourceIdentity::Project {
            path: ProjectPath(path.to_string()),
        },
        cell,
    }
}

fn project_origin() -> SymbolOrigin {
    SymbolOrigin {
        location: Some(SourceLocationKind::Project),
        package: None,
        runtime: None,
        source_kind: SourceKind::Authored,
    }
}

fn media_type(format: DocumentationSourceFormat) -> &'static str {
    match format {
        DocumentationSourceFormat::Markdown | DocumentationSourceFormat::AttachedComment => {
            "text/markdown"
        }
        DocumentationSourceFormat::Mdx => "text/mdx",
        DocumentationSourceFormat::RestructuredText => "text/x-rst",
        DocumentationSourceFormat::Text => "text/plain",
        DocumentationSourceFormat::Notebook => "application/x-ipynb+json",
    }
}

fn regular_chunks(
    path: &CoreProjectPath,
    text: &str,
    chunk_bytes_max: usize,
) -> Vec<DocumentationChunk> {
    text_chunks(text, chunk_bytes_max)
        .iter()
        .enumerate()
        .map(|(index, chunk)| DocumentationChunk {
            identity: if text.len() <= chunk_bytes_max {
                path.as_str().to_owned()
            } else {
                format!("{}#{index}", path.as_str())
            },
            range: chunk_range(chunk.byte_offset(), chunk.content()),
        })
        .collect()
}

fn content_chunks(
    owner: &DocumentationContentIdentity,
    text: &str,
    chunk_bytes_max: usize,
) -> Result<Vec<DocumentationChunk>, RiftError> {
    text_chunks(text, chunk_bytes_max)
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            let ordinal = u32::try_from(index).unwrap_or_else(|_| {
                unreachable!(
                    "one bounded documentation source cannot have u32 chunks: index={index}"
                )
            });
            let identity = content_chunk_identity(owner, ordinal)?;
            Ok(DocumentationChunk {
                identity,
                range: chunk_range(chunk.byte_offset(), chunk.content()),
            })
        })
        .collect()
}

fn chunk_range(start: u64, content: &str) -> TextRange {
    TextRange {
        start,
        end: start.saturating_add(u64::try_from(content.len()).unwrap_or(u64::MAX)),
    }
}

fn warning_kind(error: &RiftError) -> DocumentationWarningKind {
    match error.slug() {
        errors::analysis::documentation_limit_exceeded::SLUG => {
            DocumentationWarningKind::SourceUnavailable
        }
        _ => DocumentationWarningKind::MalformedSource,
    }
}

#[cfg(test)]
mod tests {
    use super::{NotebookFiles, cell_documents, cell_documents_for, decode_notebooks, errors};
    use crate::workspace::TextSourceFile;
    use crate::{FileDigest, FileRecord, PathChanges, WorkspaceIndex, WorkspaceIndexLimits};
    use rift_core::{SourceVisibility, TextFileInclusion};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn notebook_decode_reuses_success_and_failure_for_unchanged_bytes() {
        let mut files = BTreeMap::new();
        files.insert(
            rift_core::ProjectPath::new("valid.ipynb").expect("valid path"),
            Arc::new(TextSourceFile::from_content(
                rift_core::ProjectPath::new("valid.ipynb").expect("valid path"),
                r#"{"cells":[],"metadata":{},"nbformat":4,"nbformat_minor":5}"#.into(),
            )),
        );
        files.insert(
            rift_core::ProjectPath::new("invalid.ipynb").expect("valid path"),
            Arc::new(TextSourceFile::from_content(
                rift_core::ProjectPath::new("invalid.ipynb").expect("valid path"),
                "{".into(),
            )),
        );

        let selection = default_selection();
        let mut first_omissions = Vec::new();
        let first = decode_notebooks(
            &files,
            &selection,
            None,
            &mut first_omissions,
            &rift_analysis::documentation::DocumentationLimits::default(),
        )
        .expect("first decode");
        assert_eq!(first_omissions.len(), 1);
        let mut next_omissions = Vec::new();
        let next = decode_notebooks(
            &files,
            &selection,
            Some(&first),
            &mut next_omissions,
            &rift_analysis::documentation::DocumentationLimits::default(),
        )
        .expect("cached decode");

        assert_eq!(next_omissions, first_omissions);
        for path in files.keys() {
            assert!(Arc::ptr_eq(&first[path].outcome, &next[path].outcome,));
        }
        assert!(matches!(
            next[&rift_core::ProjectPath::new("invalid.ipynb").expect("valid path")]
                .outcome
                .as_ref(),
            super::NotebookOutcome::Omitted(_)
        ));
        assert!(matches!(
            next[&rift_core::ProjectPath::new("valid.ipynb").expect("valid path")]
                .outcome
                .as_ref(),
            super::NotebookOutcome::Decoded(_)
        ));
        let _: NotebookFiles = next;
    }

    #[test]
    fn documentation_source_count_helper_accepts_exact_bound_and_refuses_one_over() {
        let maximum = rift_protocol::documentation::DOCUMENTATION_SOURCES_MAX as usize;

        assert!(rift_analysis::documentation::check_documentation_source_count(maximum).is_ok());
        let error = rift_analysis::documentation::check_documentation_source_count(maximum + 1)
            .expect_err("one source past the bound refuses");
        assert_eq!(
            error.slug(),
            errors::analysis::documentation_limit_exceeded::SLUG
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "field" && value == "sources")
        );
    }

    fn scanned_declarations<'facts, 'source>(
        facts: &'facts [super::DeclarationFacts<'source>],
    ) -> super::DeclarationInputs<'facts, 'source> {
        super::DeclarationInputs::Scanned(facts)
    }

    fn default_selection() -> rift_analysis::DocumentationSelection {
        rift_analysis::DocumentationSelection::new(
            &rift_protocol::documentation::DocumentationConfiguration::default(),
        )
        .expect("the default selection compiles")
    }

    #[test]
    fn documentation_build_uses_accepted_file_and_notebook_bounds() {
        use rift_analysis::documentation::DocumentationLimits;
        use rift_protocol::configuration::ByteSize;
        use rift_protocol::documentation::DocumentationConfiguration;
        let path = rift_core::ProjectPath::new("guide.md").expect("path");
        let text_files = BTreeMap::from([(
            path.clone(),
            Arc::new(TextSourceFile::from_content(path, "body!".into())),
        )]);
        let lowered = DocumentationConfiguration {
            max_file: ByteSize::from_bytes(4),
            ..Default::default()
        };
        let limits = DocumentationLimits::from_configuration(&lowered).expect("bounds");
        let (collection, _) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &limits,
            None,
        )
        .expect("bounded omission");
        assert_eq!(collection.index().coverage.omitted, 1);
        let raised = DocumentationConfiguration {
            max_file: ByteSize::from_bytes(5),
            ..lowered
        };
        let limits = DocumentationLimits::from_configuration(&raised).expect("bounds");
        let (collection, _) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &limits,
            None,
        )
        .expect("exact byte bound");
        assert_eq!(collection.index().coverage.omitted, 0);

        let path = rift_core::ProjectPath::new("guide.ipynb").expect("path");
        let files = BTreeMap::from([(
            path.clone(),
            Arc::new(TextSourceFile::from_content(
                path.clone(),
                r#"{"cells":[],"metadata":{}}"#.into(),
            )),
        )]);
        let mut omissions = Vec::new();
        let first = decode_notebooks(
            &files,
            &default_selection(),
            None,
            &mut omissions,
            &DocumentationLimits::default(),
        )
        .expect("notebook");
        let lowered = DocumentationConfiguration {
            max_syntax_elements: 1,
            ..Default::default()
        };
        let limits = DocumentationLimits::from_configuration(&lowered).expect("bounds");
        let next = decode_notebooks(
            &files,
            &default_selection(),
            Some(&first),
            &mut omissions,
            &limits,
        )
        .expect("bounded notebook omission");
        assert_eq!(omissions.len(), 1);
        assert!(!Arc::ptr_eq(&first[&path].outcome, &next[&path].outcome));
        assert!(matches!(
            next[&path].outcome.as_ref(),
            super::NotebookOutcome::Omitted(_)
        ));
    }

    #[test]
    fn documentation_build_omits_regular_source_past_chunk_bound() {
        use rift_analysis::documentation::DocumentationLimits;
        use rift_protocol::documentation::DocumentationConfiguration;

        let path = rift_core::ProjectPath::new("guide.txt").expect("path");
        let text = "body\nnext\n";
        assert_eq!(super::regular_chunks(&path, text, 5).len(), 2);
        let text_files = BTreeMap::from([(
            path.clone(),
            Arc::new(TextSourceFile::from_content(path, text.into())),
        )]);
        let exact = DocumentationConfiguration {
            max_blocks: 2,
            ..Default::default()
        };
        let limits = DocumentationLimits::from_configuration(&exact).expect("bounds");
        let (collection, _) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            5,
            &limits,
            None,
        )
        .expect("exact chunk bound");
        assert_eq!(collection.index().coverage.parsed, 1);
        assert_eq!(collection.index().coverage.omitted, 0);
        assert_eq!(collection.index().blocks.len(), 1);

        let lowered = DocumentationConfiguration {
            max_blocks: 1,
            ..exact
        };
        let limits = DocumentationLimits::from_configuration(&lowered).expect("bounds");
        let (collection, _) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            5,
            &limits,
            None,
        )
        .expect("bounded chunk omission");
        assert_eq!(collection.index().coverage.selected, 1);
        assert_eq!(collection.index().coverage.parsed, 0);
        assert_eq!(collection.index().coverage.omitted, 1);
        assert!(collection.index().blocks.is_empty());
        assert_eq!(
            warning_kind(collection.index(), "guide.txt"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::SourceUnavailable,
            ))
        );
    }

    #[test]
    fn documentation_build_counts_regular_sources_and_notebook_cells_together() {
        use rift_analysis::documentation::DocumentationLimits;
        use rift_protocol::documentation::DocumentationConfiguration;

        let text_files = [
            ("guide.md", "body"),
            (
                "notebook.ipynb",
                r#"{"cells":[{"cell_type":"markdown","source":"cell"}],"metadata":{}}"#,
            ),
        ]
        .into_iter()
        .map(|(path, content)| {
            let path = rift_core::ProjectPath::new(path).expect("path");
            (
                path.clone(),
                Arc::new(TextSourceFile::from_content(path, content.into())),
            )
        })
        .collect();
        let exact = DocumentationConfiguration {
            max_sources: 2,
            ..Default::default()
        };
        let limits = DocumentationLimits::from_configuration(&exact).expect("bounds");
        let (collection, notebooks) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &limits,
            None,
        )
        .expect("exact combined source bound");
        assert_eq!(collection.index().coverage.selected, 2);
        assert_eq!(collection.index().coverage.parsed, 2);
        assert_eq!(collection.index().coverage.omitted, 0);
        assert_eq!(notebooks.len(), 1);

        let lowered = DocumentationConfiguration {
            max_sources: 1,
            ..exact
        };
        let limits = DocumentationLimits::from_configuration(&lowered).expect("bounds");
        let error = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &limits,
            None,
        )
        .expect_err("combined source count past bound refuses");
        assert_eq!(
            error.slug(),
            errors::index::workspace_documentation_limit::SLUG
        );
        let context = error.context().collect::<Vec<_>>();
        for (key, expected) in [
            ("field", "sources"),
            ("path", "notebook.ipynb"),
            ("observed", "2"),
            ("maximum", "1"),
        ] {
            assert!(
                context
                    .iter()
                    .any(|(actual, value)| *actual == key && value == expected),
                "{key}={expected}"
            );
        }
    }

    #[test]
    fn malformed_notebook_build_keeps_omission_and_emits_no_cell_documents() {
        let path = rift_core::ProjectPath::new("broken.ipynb").expect("valid path");
        let text_file = Arc::new(TextSourceFile::from_content(path.clone(), "{".into()));
        let text_files = BTreeMap::from([(path.clone(), text_file)]);
        let (collection, notebooks) = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &rift_analysis::documentation::DocumentationLimits::default(),
            None,
        )
        .expect("malformed notebook remains a bounded omission");

        assert_eq!(collection.index().coverage.omitted, 1);
        assert_eq!(
            warning_kind(collection.index(), "broken.ipynb"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::MalformedSource,
            ))
        );
        assert!(
            cell_documents(&notebooks, 1_024, &mut crate::workspace::LeftOut::default()).is_empty()
        );
        assert!(
            cell_documents_for(
                &notebooks,
                1_024,
                &std::collections::BTreeSet::new(),
                &mut crate::workspace::LeftOut::default(),
            )
            .is_empty()
        );
    }

    #[test]
    fn workspace_documentation_build_refuses_past_source_count() {
        let mut text_files = BTreeMap::new();
        for index in 0..=rift_protocol::documentation::DOCUMENTATION_SOURCES_MAX {
            let path =
                rift_core::ProjectPath::new(format!("docs/{index:06}.txt")).expect("valid path");
            text_files.insert(
                path.clone(),
                Arc::new(TextSourceFile::from_content(path, String::new())),
            );
        }

        let error = super::build(
            &BTreeMap::new(),
            &text_files,
            scanned_declarations(&[]),
            &default_selection(),
            1_024,
            &rift_analysis::documentation::DocumentationLimits::default(),
            None,
        )
        .expect_err("source count over bound refuses collection");

        assert_eq!(
            error.slug(),
            errors::index::workspace_documentation_limit::SLUG
        );
        let context = error.context().collect::<Vec<_>>();
        assert!(
            context
                .iter()
                .any(|(key, value)| *key == "field" && value == "sources")
        );
        assert!(context.iter().any(|(key, value)| {
            *key == "observed"
                && value
                    == &(u64::from(rift_protocol::documentation::DOCUMENTATION_SOURCES_MAX) + 1)
                        .to_string()
        }));
        assert!(context.iter().any(|(key, value)| {
            *key == "maximum"
                && value
                    == &u64::from(rift_protocol::documentation::DOCUMENTATION_SOURCES_MAX)
                        .to_string()
        }));
    }

    #[test]
    fn unproved_readable_declaration_keeps_source_without_public_identity() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        std::fs::write(
            directory.path().join("module.py"),
            "def unproved():\n    return 1\n",
        )
        .expect("source file");
        std::fs::write(directory.path().join("README.md"), "See `unproved`.\n")
            .expect("documentation source");
        let workspace = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("unproved declaration does not prevent documentation publication");
        let path = rift_core::ProjectPath::new("module.py").expect("source path");
        let file = workspace.file(&path).expect("retained source");
        assert!(
            file.syntax()
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "unproved")
        );
        let index = workspace.documentation().index();
        assert!(!index.sources.is_empty());
        assert!(index.blocks.iter().all(|block| block.symbol.is_none()));
        serde_json::to_string(index).expect("public documentation serializes canonically");
    }

    fn documentation_symbol(
        language: &rift_protocol::read::Language,
        name: &str,
    ) -> rift_protocol::read::SymbolFqdn {
        rift_protocol::identity::SymbolFqdn::new(
            rift_protocol::identity::SymbolNamespace::Local,
            language,
            &rift_protocol::identity::SymbolPath::from_module(vec![name.to_owned()]),
        )
        .expect("established local fixture identity")
    }

    #[test]
    fn attached_documentation_matches_accepted_source_and_symbol() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        std::fs::create_dir_all(directory.path().join("src")).expect("source directory");
        std::fs::write(
            directory.path().join("src/lib.rs"),
            "/// Accepted comment.\npub fn accepted() {}\nfn plain() {}\n",
        )
        .expect("source file");
        let workspace = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("workspace index");
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("valid source path");
        let file = workspace.file(&path).expect("indexed source");
        let accepted = file
            .syntax()
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == "accepted")
            .expect("accepted declaration");
        let plain = file
            .syntax()
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == "plain")
            .expect("plain declaration");
        let canonical = |name: &str| documentation_symbol(file.syntax().language(), name);
        let accepted_facts = super::DeclarationFacts::new(file, accepted, canonical("accepted"));
        accepted_facts.validated().expect("canonical declaration");
        let mut unrelated_language =
            super::DeclarationFacts::new(file, accepted, canonical("accepted"));
        unrelated_language.language =
            rift_protocol::read::Language::from_identity_segment("javascript")
                .expect("semantic language")
                .into();
        assert!(unrelated_language.validated().is_err());
        serde_json::to_string(accepted_facts.symbol.wire()).expect("canonical public identity");
        let files = BTreeMap::from([(path.clone(), Arc::new(file.clone()))]);
        let (collection, _) = super::build(
            &files,
            &BTreeMap::new(),
            scanned_declarations(std::slice::from_ref(&accepted_facts)),
            &default_selection(),
            1_024,
            &rift_analysis::documentation::DocumentationLimits::default(),
            None,
        )
        .expect("canonical attached documentation");
        let block = collection
            .index()
            .blocks
            .first()
            .expect("retained attached comment");
        assert_eq!(block.symbol.as_ref(), Some(accepted_facts.symbol.wire()));
        assert_eq!(
            file.source().get(
                usize::try_from(block.range.start).expect("bounded comment start")
                    ..usize::try_from(block.range.end).expect("bounded comment end"),
            ),
            Some("/// Accepted comment.\n"),
        );
        serde_json::to_string(collection.index()).expect("canonical documentation publication");
        let attached = super::attached_symbols(std::slice::from_ref(&accepted_facts));
        let owner = super::project_namespace(&path, None);

        assert!(super::has_attached_declaration(
            file, &path, &owner, &attached
        ));

        let other_owner = super::project_namespace(
            &rift_core::ProjectPath::new("src/other.rs").expect("valid source path"),
            None,
        );
        assert!(!super::has_attached_declaration(
            file,
            &path,
            &other_owner,
            &attached,
        ));

        assert!(
            serde_json::from_value::<rift_protocol::read::SymbolFqdn>(serde_json::json!(
                "other-symbol"
            ))
            .is_err(),
            "an invalid symbol FQDN cannot enter attached declarations"
        );

        let plain_facts = super::DeclarationFacts::new(file, plain, canonical("plain"));
        let no_comment = super::attached_symbols(std::slice::from_ref(&plain_facts));
        assert!(!super::has_attached_declaration(
            file,
            &path,
            &owner,
            &no_comment
        ));
        assert_attachment_admission_for_duplicate(accepted, plain);
    }

    fn assert_attachment_admission_for_duplicate(
        documented: &rift_syntax::SyntaxSymbol,
        other: &rift_syntax::SyntaxSymbol,
    ) {
        // The documented row had no accepted identity. Another physical row can
        // supply its tuple despite having a distinct provider declaration ordinal.
        let mut accepted = documented.clone();
        accepted.declaration_ordinal += 1;
        accepted.documentation_ranges.clear();
        let matching = super::physical_symbol(&accepted);
        let different = super::physical_symbol(other);
        let mut admission = super::AttachmentAdmission::default();
        admission.consider(documented, false);
        let mut examined = 0;
        assert!(!admission.applies(std::iter::empty(), &mut examined));
        assert!(!admission.applies(std::iter::once(different), &mut examined));
        assert!(admission.applies([different, matching].into_iter(), &mut examined));
        assert_eq!(examined, 3);
    }

    fn write_attachment_library(root: &std::path::Path, modules: &str) {
        std::fs::create_dir(root.join("src")).expect("Cargo source directory");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )
        .expect("captured Cargo library owner");
        std::fs::write(root.join("src/lib.rs"), modules).expect("declared library modules");
    }

    fn assert_attachment_paths(index: &rift_protocol::documentation::DocumentationIndex) {
        use rift_protocol::documentation::{
            DocumentationSourceFormat, DocumentationSourceIdentity,
        };
        let paths = index
            .sources
            .iter()
            .filter(|source| source.format == DocumentationSourceFormat::AttachedComment)
            .map(|source| match &source.identity.source {
                DocumentationSourceIdentity::Project { path } => path.0.as_str(),
                other @ DocumentationSourceIdentity::Package { .. } => {
                    panic!("unexpected attached owner {other:?}")
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(paths, ["src/a.rs", "src/z.rs"]);
    }

    fn attachment_workspace(
        root: &std::path::Path,
        inclusion: &TextFileInclusion,
    ) -> WorkspaceIndex {
        WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            inclusion,
        )
        .expect("cold attachment workspace")
    }

    fn save_for_attachment_rebuild(
        index: &WorkspaceIndex,
        root: &std::path::Path,
        name: &str,
        content: &str,
    ) -> PathChanges {
        std::fs::write(root.join(name), content).expect("save source");
        let path = rift_core::ProjectPath::new(name).expect("source path");
        let current = FileRecord::Identity(FileDigest::of(content.as_bytes()));
        let changes = PathChanges::resolve([(path, Some(current))], |path| index.record(path));
        assert_eq!(changes.len(), 1);
        changes
    }

    fn assert_reuses_attached_input(
        held: &rift_analysis::documentation::DocumentationCollection,
        index: &WorkspaceIndex,
        name: &str,
        inclusion: &TextFileInclusion,
    ) {
        use rift_protocol::documentation::DocumentationSourceFormat;
        let path = rift_core::ProjectPath::new(name).expect("source path");
        let file = index.file(&path).expect("retained source");
        let limits = super::DocumentationLimits::from_configuration(inclusion.documentation())
            .expect("current documentation bounds");
        let reopened = held
            .reuse_source_input(
                &super::project_namespace(&path, None),
                file.source_content(),
                Some(file.syntax_facts()),
                DocumentationSourceFormat::AttachedComment,
                usize::try_from(inclusion.chunk_bytes_max()).expect("chunk bound"),
                limits,
            )
            .expect("shared input despite independent source edit");
        assert_eq!(reopened.text(), file.source());
    }

    #[test]
    fn a_preparation_publishes_its_pages_before_its_sources_and_attaches_them_once_complete() {
        use crate::{DocumentationPhase, WorkspaceIndexPreparation};

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        write_attachment_library(root, "pub mod a;\n");
        std::fs::write(
            root.join("src/a.rs"),
            "/// The beacon comment.\npub fn beacon() {}\n",
        )
        .expect("documented source");
        std::fs::write(root.join("guide.md"), "# Guide\n\nSee `beacon`.\n").expect("guide");
        let mut preparation = WorkspaceIndexPreparation::new(
            root,
            WorkspaceIndexLimits::default(),
            &TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
        )
        .expect("preparation configuration");
        let total = preparation
            .discover(&SourceVisibility::default(), &|| false)
            .expect("selected paths");

        let pages = preparation.read_pages(&|| false).expect("pages read ahead");
        assert_eq!(pages.documentation_phase(), DocumentationPhase::Pages);
        assert_eq!(preparation.prepared(), 1, "the guide alone is read ahead");
        let held = pages.documentation().index();
        assert_eq!(held.sources.len(), 1, "the guide alone: {:?}", held.sources);
        assert!(held.references.is_empty());
        assert!(
            held.unresolved_references
                .iter()
                .any(|row| row.authored == "beacon")
        );

        let complete = preparation
            .advance_to(total, &|| false)
            .expect("complete preparation");
        assert_eq!(complete.documentation_phase(), DocumentationPhase::Attached);
        let attached = complete.documentation().index();
        assert!(attached.sources.len() > 1, "{:?}", attached.sources);
        assert!(
            attached
                .references
                .iter()
                .any(|row| row.authored == "beacon")
        );

        // A source edit keeps the stored pages; a page edit builds the pages again, still
        // with no declaration.
        let source_edit = save_for_attachment_rebuild(
            &pages,
            root,
            "src/a.rs",
            "/// The beacon comment.\npub fn beacon() -> u8 { 1 }\n",
        );
        let kept = pages.rebuilt(&source_edit).expect("source edit");
        assert_eq!(kept.documentation_phase(), DocumentationPhase::Pages);
        assert!(Arc::ptr_eq(
            &kept.documentation_snapshot(),
            &pages.documentation_snapshot()
        ));
        let page_edit =
            save_for_attachment_rebuild(&kept, root, "guide.md", "# Guide\n\nSee `lantern`.\n");
        let edited = kept.rebuilt(&page_edit).expect("page edit");
        assert_eq!(edited.documentation_phase(), DocumentationPhase::Pages);
        let edited = edited.documentation().index();
        assert_eq!(
            edited.sources.len(),
            1,
            "the guide alone: {:?}",
            edited.sources
        );
        assert!(edited.references.is_empty());
        assert!(
            edited
                .unresolved_references
                .iter()
                .any(|row| row.authored == "lantern")
        );
    }

    #[test]
    fn named_attachments_preserve_full_documentation_and_wake_missing_names() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        write_attachment_library(root, "pub mod a;\npub mod z;\n");
        let original = "/// The original comment.\npub fn original() {}\n";
        let changed = "/// The new comment.\npub fn newly_visible() {}\n";
        std::fs::write(root.join("src/a.rs"), original).expect("first source");
        std::fs::write(
            root.join("src/z.rs"),
            "/// Another comment.\npub fn another() {}\n",
        )
        .expect("other source");
        std::fs::write(root.join("guide.md"), "# Guide\n\nSee `newly_visible`.\n")
            .expect("unchanged guide");
        let inclusion = TextFileInclusion::default();
        let initial = attachment_workspace(root, &inclusion);
        let held = initial.documentation_snapshot();
        let initial_rows = held.index().clone();
        assert!(
            initial_rows
                .unresolved_references
                .iter()
                .any(|row| row.authored == "newly_visible")
        );
        assert_attachment_paths(&initial_rows);
        assert_eq!(initial_rows.sources.len(), 3);

        let input = save_for_attachment_rebuild(&initial, root, "src/a.rs", changed);
        let current = initial.rebuilt(&input).expect("named documentation edit");
        assert_reuses_attached_input(&held, &current, "src/z.rs", &inclusion);
        let cold = attachment_workspace(root, &inclusion);
        assert_eq!(
            current.documentation().index(),
            cold.documentation().index()
        );
        assert_eq!(held.index(), &initial_rows);
        assert_attachment_paths(current.documentation().index());
        assert!(
            current
                .documentation()
                .index()
                .references
                .iter()
                .any(|row| row.authored == "newly_visible")
        );
        assert_ne!(
            current.documentation().index().selection_digest,
            initial_rows.selection_digest
        );

        let input = save_for_attachment_rebuild(&current, root, "src/a.rs", original);
        let restored = current
            .rebuilt(&input)
            .expect("named documentation restore");
        assert_eq!(restored.documentation().index(), &initial_rows);
        assert_eq!(held.index(), &initial_rows);
        assert_eq!(
            restored.documentation().index(),
            attachment_workspace(root, &inclusion)
                .documentation()
                .index()
        );
    }

    #[test]
    fn named_attachments_preserve_the_first_source_over_the_cap() {
        use rift_protocol::documentation::DocumentationConfiguration;
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        write_attachment_library(root, "pub mod a;\npub mod b;\npub mod z;\n");
        std::fs::write(root.join("src/a.rs"), "/// First.\npub fn first() {}\n")
            .expect("first source");
        std::fs::write(root.join("src/z.rs"), "/// Last.\npub fn last() {}\n")
            .expect("last source");
        let inclusion =
            TextFileInclusion::default().with_documentation(DocumentationConfiguration {
                enabled: false,
                max_sources: 2,
                ..Default::default()
            });
        let initial = attachment_workspace(root, &inclusion);
        let held = initial.documentation_snapshot();
        assert_attachment_paths(held.index());
        assert_eq!(held.index().sources.len(), 2);
        let input = save_for_attachment_rebuild(
            &initial,
            root,
            "src/b.rs",
            "/// Middle.\npub fn middle() {}\n",
        );
        let Err(named) = initial.rebuilt(&input) else {
            panic!("named cap refusal");
        };
        let Err(cold) = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &inclusion,
        ) else {
            panic!("cold cap refusal");
        };
        assert_eq!(
            named.slug(),
            errors::index::workspace_documentation_limit::SLUG
        );
        assert_eq!(named.slug(), cold.slug());
        assert_eq!(
            named.context().collect::<Vec<_>>(),
            cold.context().collect::<Vec<_>>()
        );
        assert!(
            named
                .context()
                .any(|(key, value)| key == "path" && value == "src/z.rs")
        );
        assert_eq!(held.index(), initial.documentation().index());
    }

    #[test]
    fn workspace_build_reports_malformed_and_oversized_documentation_sources() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source_max = rift_protocol::documentation::DOCUMENTATION_SOURCE_BYTES_MAX as usize;
        let oversized = "x".repeat(source_max + 1);
        std::fs::write(directory.path().join("broken.ipynb"), "{").expect("malformed notebook");
        std::fs::write(directory.path().join("oversized.rst"), &oversized)
            .expect("oversized reStructuredText source");
        std::fs::write(directory.path().join("oversized.ipynb"), &oversized)
            .expect("oversized notebook source");

        let capture_file_max = source_max + 2;
        let limits = WorkspaceIndexLimits::new(8, capture_file_max, capture_file_max * 3, 8, 32)
            .expect("capture limits above documentation source bound");
        let inclusion = TextFileInclusion::new(vec!["**".to_owned()], 1_024);
        let workspace = WorkspaceIndex::build(
            directory.path(),
            limits,
            &SourceVisibility::default(),
            &inclusion,
        )
        .expect("workspace capture accepts files above documentation bound");

        assert_eq!(workspace.text_file_count(), 3);
        let index = workspace.documentation().index();
        assert_eq!(index.coverage.selected, 3);
        assert_eq!(index.coverage.parsed, 0);
        assert_eq!(index.coverage.omitted, 3);
        assert_eq!(
            warning_kind(index, "broken.ipynb"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::MalformedSource,
            ))
        );
        assert_eq!(
            warning_kind(index, "oversized.rst"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::SourceUnavailable,
            ))
        );
        assert_eq!(
            warning_kind(index, "oversized.ipynb"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::SourceUnavailable,
            ))
        );
    }

    fn warning_kind(
        index: &rift_protocol::documentation::DocumentationIndex,
        path: &str,
    ) -> Option<(
        rift_protocol::documentation::DocumentationStage,
        rift_protocol::documentation::DocumentationWarningKind,
    )> {
        let identity = rift_protocol::documentation::DocumentationContentIdentity {
            source: rift_protocol::documentation::DocumentationSourceIdentity::Project {
                path: rift_protocol::read::ProjectPath(path.to_owned()),
            },
            cell: None,
        };
        index
            .warnings
            .iter()
            .find(|warning| warning.source == identity)
            .map(|warning| (warning.stage, warning.kind))
    }
}
