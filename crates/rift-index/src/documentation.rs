//! Builds one workspace documentation collection from held file bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use rift_analysis::DocumentationSelection;
use rift_analysis::documentation::notebook::{
    NotebookCellContent, NotebookContent, decode_notebook,
};
use rift_analysis::documentation::{
    DocumentationCollection, DocumentationDeclaration, DocumentationDeclarationDependencies,
    DocumentationInput, DocumentationSourceSet, DocumentationSymbol,
    collect_documentation_incremental, content_chunk_identity,
};
use rift_core::ProjectPath as CoreProjectPath;
use rift_error::{RiftError, errors};
use rift_protocol::documentation::{
    DocumentationChunk, DocumentationContentIdentity, DocumentationSelectionReason,
    DocumentationSource, DocumentationSourceFormat, DocumentationSourceIdentity,
    DocumentationWarningKind,
};
use rift_protocol::read::{
    Language, ProjectPath, SourceKind, SourceLocationKind, SymbolOrigin, TextRange,
};
use rift_ranking::{
    DocumentFields, DocumentIdentity, DocumentKind, IndexDocument, SearchableField as RankingField,
    identifier_terms,
};

use crate::chunk::text_chunks;
use crate::semantic::WorkspaceSemantics;
use crate::workspace::{
    IndexedFile, LeftOut, TextSourceFile, check_cancelled, document, file_name,
};

/// Held notebook cell content, keyed by its canonical owner.
pub(crate) type NotebookFiles = BTreeMap<CoreProjectPath, HeldNotebook>;

#[derive(Clone, Debug)]
pub(crate) struct HeldNotebook {
    file_key: rift_core::FileKey,
    outcome: Arc<NotebookOutcome>,
}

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
#[derive(Clone, Debug, Default)]
pub(crate) struct DeclarationFiles(BTreeMap<CoreProjectPath, Arc<FileDeclarations>>);

impl DeclarationFiles {
    /// The identities the file at `path` offers as examples, in declaration order.
    pub(crate) fn examples(
        &self,
        path: &CoreProjectPath,
    ) -> &[rift_protocol::identity::SymbolAddress] {
        self.0
            .get(path)
            .map_or(&[], |file| file.examples.as_slice())
    }

    /// The identity of every declaration of the file at `path`, and how many of them
    /// `previous` already held.
    #[cfg(test)]
    pub(crate) fn kept_from(
        &self,
        previous: &Self,
        path: &CoreProjectPath,
    ) -> (Vec<Option<rift_protocol::identity::SymbolAddress>>, usize) {
        let before = &previous.0[path].rows;
        let rows = &self.0[path].rows;
        let kept = rows
            .iter()
            .flatten()
            .filter(|row| before.iter().flatten().any(|prior| Arc::ptr_eq(prior, row)))
            .count();
        let stated = rows
            .iter()
            .map(|row| row.as_ref().map(|row| row.canonical.clone()))
            .collect();
        (stated, kept)
    }
}

#[derive(Debug)]
struct FileDeclarations {
    source: Arc<DocumentationContentIdentity>,
    rows: Vec<Option<Arc<ReadableIdentity>>>,
    count: usize,
    examples: Vec<rift_protocol::identity::SymbolAddress>,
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
            let saved = &self.filed.0[path];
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
                let saved = &self.filed.0[path];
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
    Vec<rift_protocol::identity::SymbolAddress>,
) {
    let mut count = 0usize;
    let mut examples = Vec::new();
    // Declarations sharing one identity share one record. Assembling the record once per
    // declaration cost the record's Contribution count each time, plus a scan of every
    // reference and edge in the graph: quadratic in the number of colliding declarations.
    // Each record's readable identity is answered once and reused.
    let mut records = Vec::new();
    records.resize_with(semantics.graph().record_count(), || None);
    let namespace = owner.address_namespace();
    let collect_attachments = matches!(selection, AttachmentSelection::DuringAdmission);
    let mut attachment_sources = collect_attachments.then(Vec::new);
    let mut attachment_candidate_rows = 0_usize;
    let mut by_path = BTreeMap::new();
    let mut carried_files = 0_usize;
    for (path, file) in files {
        let symbols = file.syntax().symbols();
        let prior = previous.and_then(|previous| previous.0.get(path));
        let retained = prior
            .filter(|_| semantics.carries_declaration_identities(path))
            .filter(|prior| prior.rows.len() == symbols.len());
        let cached = if let Some(prior) = retained {
            carried_files += 1;
            Arc::clone(prior)
        } else {
            let language = file.syntax().language().identity_segment();
            let mut last = None;
            let rows = symbols
                .iter()
                .enumerate()
                .map(|(row, symbol)| {
                    let identity = symbol.provider_address(&language, path.as_str());
                    let position = semantics.record_position(&identity)?;
                    records
                        .get_mut(position)?
                        .get_or_insert_with(|| {
                            let prior = prior
                                .into_iter()
                                .flat_map(|prior| prior.identities_near(row, symbols.len()));
                            last = ReadableIdentity::at(
                                semantics,
                                position,
                                &namespace,
                                prior,
                                last.as_deref(),
                            );
                            last.clone()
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
            filed: DeclarationFiles(by_path),
        },
        examples,
    )
}

impl FileDeclarations {
    /// The identities this file had where row `row` of its next `rows` is, counted from the
    /// start and from the end: the names before an edit keep the one place, and the names
    /// after it the other.
    fn identities_near(
        &self,
        row: usize,
        rows: usize,
    ) -> impl Iterator<Item = &Arc<ReadableIdentity>> {
        let from_end = self
            .rows
            .len()
            .checked_add(row)
            .and_then(|place| place.checked_sub(rows));
        [Some(row), from_end]
            .into_iter()
            .flatten()
            .filter_map(move |place| self.rows.get(place)?.as_ref())
    }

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
    canonical: rift_protocol::identity::SymbolAddress,
    symbol: Arc<DocumentationSymbol>,
    language: Arc<Language>,
    /// Whether the identity's owner is the workspace owner.
    owned: bool,
}

impl ReadableIdentity {
    /// The identity of the record at `position`, in a workspace of `owner`: the one of
    /// `prior` that states the same, and a new one otherwise.
    fn at<'prior>(
        semantics: &WorkspaceSemantics,
        position: usize,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        mut prior: impl Iterator<Item = &'prior Arc<Self>>,
        last: Option<&Self>,
    ) -> Option<Arc<Self>> {
        let canonical = semantics.readable_identity_at(position)?;
        let mut member_owners =
            semantics
                .graph()
                .record_member_facts(position)
                .filter_map(|(binding, _)| {
                    binding.map(|binding| binding.unit().source_owner().unwrap_or(owner))
                });
        let identity_owner = member_owners.next()?;
        if member_owners.any(|other| other != identity_owner) {
            return None;
        }
        let in_workspace = identity_owner == owner;
        // The language follows from the canonical identity.
        if let Some(prior) = prior.find(|prior| {
            prior.canonical == *canonical
                && prior.owned == in_workspace
                && prior.symbol.scope().0 == identity_owner
        }) {
            return Some(Arc::clone(prior));
        }
        let symbol = DocumentationSymbol::following(
            canonical.clone(),
            identity_owner.clone(),
            last.map(|row| row.symbol.as_ref()),
        );
        let (_, language) = symbol.scope();
        Some(Arc::new(Self {
            canonical: canonical.clone(),
            language: last
                .filter(|row| row.language.as_ref() == language)
                .map_or_else(
                    || Arc::new(language.clone()),
                    |row| Arc::clone(&row.language),
                ),
            owned: in_workspace,
            symbol: Arc::new(symbol),
        }))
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
        for (path, declarations) in &before.declarations.0 {
            if after
                .declarations
                .0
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
                .zip(after.declarations.0.get(path))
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
/// files `selection` collects as documentation. `cancelled` is asked at each text file and
/// around the step over the attached comments.
pub(crate) fn build<'source>(
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    text_files: &'source BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    declarations: DeclarationInputs<'_, 'source>,
    selection: &DocumentationSelection,
    chunk_bytes_max: usize,
    previous: Option<(&DocumentationCollection, &NotebookFiles)>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(DocumentationCollection, NotebookFiles), RiftError> {
    rift_tracing::traced!(
        component = "documentation",
        operation = "documentation.collect",
        sources = text_files.len(),
        {
            let mut omissions = Vec::new();
            let notebooks = decode_notebooks(
                text_files,
                selection,
                previous.map(|(_, notebooks)| notebooks),
                &mut omissions,
            );
            let mut collected = CollectedInputs {
                inputs: Vec::new(),
                omissions,
                previous: previous.map(|(documentation, _)| documentation),
                chunk_bytes_max,
                reused_inputs: 0,
            };
            for (path, file) in text_files {
                check_cancelled(cancelled)?;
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
                );
            }

            check_cancelled(cancelled)?;
            append_attached_inputs(files, &declarations, &mut collected);
            check_cancelled(cancelled)?;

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
            )?;
            Ok((collection, notebooks))
        }
    )
}

#[derive(Default)]
struct CollectedInputs<'source, 'previous> {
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
    ) -> bool {
        let Some(input) = self.previous.and_then(|previous| {
            previous.reuse_source_input(identity, text, syntax, format, self.chunk_bytes_max)
        }) else {
            return false;
        };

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
        let source = source(&identity, cell, source_format);

        let chunks = content_chunks(&identity, cell.text(), chunk_bytes_max)?;
        match DocumentationInput::new(source, cell.text(), file.file_key().clone())
            .and_then(|input| input.with_chunks(chunks))
        {
            Ok(input) => {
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
) {
    let identity = project_namespace(path, None);
    let text = file.content();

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
    ) {
        return;
    }
    let source = source_text(&identity, text, source_format);
    let chunks = regular_chunks(path, text, collected.chunk_bytes_max);
    let mut input = match DocumentationInput::new(source, text, file.file_key().clone())
        .and_then(|input| input.with_chunks(chunks))
    {
        Ok(input) => input,
        Err(error) => {
            collected.omissions.push((identity, warning_kind(&error)));
            return;
        }
    };
    if let Some(indexed) = indexed {
        match input.with_indexed_syntax(indexed.path(), indexed.syntax_facts()) {
            Ok(validated) => input = validated,
            Err(error) => {
                collected.omissions.push((identity, warning_kind(&error)));
                return;
            }
        }
    }

    collected
        .inputs
        .push(input.with_shared_text(file.shared_content(), collected.chunk_bytes_max));
}

fn finish_collection(
    inputs: Vec<DocumentationInput<'_>>,
    declarations: DeclarationInputs<'_, '_>,
    omissions: Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
    previous: Option<&DocumentationCollection>,
) -> Result<DocumentationCollection, RiftError> {
    let sources = rift_tracing::traced!(
        component = "documentation",
        operation = "documentation.source_set",
        { DocumentationSourceSet::new(inputs) }
    )?;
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

#[rift_tracing::timed("documentation.notebooks", component = "documentation")]
fn decode_notebooks(
    text_files: &BTreeMap<CoreProjectPath, Arc<TextSourceFile>>,
    selection: &DocumentationSelection,
    previous: Option<&NotebookFiles>,
    omissions: &mut Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
) -> NotebookFiles {
    let mut notebooks = NotebookFiles::new();
    for (path, file) in text_files.iter().filter(|(path, _)| {
        selection.format(path.as_str()) == Some(DocumentationSourceFormat::Notebook)
    }) {
        let identity = project_namespace(path, None);
        let file_key = file.file_key();
        if let Some(previous) = previous
            .and_then(|notebooks| notebooks.get(path))
            .filter(|notebook| &notebook.file_key == file_key)
        {
            notebooks.insert(path.clone(), previous.clone());
            if let NotebookOutcome::Omitted(kind) = previous.outcome.as_ref() {
                omissions.push((identity, *kind));
            }
            continue;
        }
        match decode_notebook(file.content(), &identity) {
            Ok(notebook) => {
                notebooks.insert(
                    path.clone(),
                    HeldNotebook {
                        file_key: file_key.clone(),
                        outcome: Arc::new(NotebookOutcome::Decoded(notebook)),
                    },
                );
            }
            Err(error) => {
                let kind = warning_kind(&error);

                omissions.push((identity, kind));
                notebooks.insert(
                    path.clone(),
                    HeldNotebook {
                        file_key: file_key.clone(),
                        outcome: Arc::new(NotebookOutcome::Omitted(kind)),
                    },
                );
            }
        }
    }
    notebooks
}

#[rift_tracing::timed("documentation.attached_inputs", component = "documentation")]
fn append_attached_inputs<'source>(
    files: &'source BTreeMap<CoreProjectPath, Arc<IndexedFile>>,
    declarations: &DeclarationInputs<'_, 'source>,
    collected: &mut CollectedInputs<'source, '_>,
) {
    let facts = match declarations {
        DeclarationInputs::Accepted {
            attachment_sources, ..
        } => {
            for &(path, file) in *attachment_sources {
                append_attached_input(path, file, project_namespace(path, None), collected);
            }
            return;
        }
        DeclarationInputs::Scanned(facts) => facts,
    };
    let attached_symbols = attached_symbols(facts);
    for (path, file) in files {
        let identity = project_namespace(path, None);
        if has_attached_declaration(file, path, &identity, &attached_symbols) {
            append_attached_input(path, file, identity, collected);
        }
    }
}

fn append_attached_input<'source>(
    path: &CoreProjectPath,
    file: &'source IndexedFile,
    identity: DocumentationContentIdentity,
    collected: &mut CollectedInputs<'source, '_>,
) {
    let text = file.source();

    let format = DocumentationSourceFormat::AttachedComment;
    if collected.reuse_input(
        &identity,
        file.source_content(),
        Some(file.syntax_facts()),
        format,
    ) {
        return;
    }
    let mut source = source_text(&identity, text, format);
    source.language = Some(file.syntax().language().clone());
    let chunks = regular_chunks(path, text, collected.chunk_bytes_max);
    let input = DocumentationInput::new(source, text, file.file_key().clone())
        .and_then(|input| input.with_chunks(chunks))
        .and_then(|input| input.with_indexed_syntax(file.path(), file.syntax_facts()));
    match input {
        Ok(input) => {
            collected
                .inputs
                .push(input.with_shared_text(file.source_content(), collected.chunk_bytes_max));
        }
        Err(error) => collected.omissions.push((identity, warning_kind(&error))),
    }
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
                let terms = name
                    .as_deref()
                    .map_or_else(String::new, |name| identifier_terms([name]));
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
pub(crate) fn cell_content<'a>(
    notebook: &'a HeldNotebook,
    identity: &DocumentationContentIdentity,
) -> Option<&'a str> {
    let cell_identity = identity.cell.as_ref()?;
    notebook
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
        identity: rift_protocol::identity::SymbolAddress,
    ) -> Self {
        Self::from_source(
            file.path(),
            symbol,
            Arc::new(DocumentationSymbol::new(
                identity,
                rift_protocol::identity::SymbolNamespace::Local,
            )),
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

/// One whole workspace file as a documentation source, keyed by the file's identity.
fn source_text(
    identity: &DocumentationContentIdentity,
    text: &str,
    format: DocumentationSourceFormat,
) -> DocumentationSource {
    DocumentationSource {
        identity: identity.clone(),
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
) -> DocumentationSource {
    DocumentationSource {
        identity: identity.clone(),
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

/// The ranges `path` is indexed in, each under the identity its ranked document has.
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
                DocumentIdentity::for_file_part(path, index).into_inner()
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
    use super::{NotebookFiles, cell_documents, cell_documents_for, decode_notebooks};
    use crate::workspace::TextSourceFile;
    use crate::{FileRecord, PathChanges, WorkspaceIndex, WorkspaceIndexLimits};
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
        let first = decode_notebooks(&files, &selection, None, &mut first_omissions);
        assert_eq!(first_omissions.len(), 1);
        let mut next_omissions = Vec::new();
        let next = decode_notebooks(&files, &selection, Some(&first), &mut next_omissions);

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
            None,
            &|| false,
        )
        .expect("malformed notebook remains a bounded omission");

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
    ) -> rift_protocol::read::SymbolAddress {
        rift_protocol::identity::SymbolAddress::new(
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
            None,
            &|| false,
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
            serde_json::from_value::<rift_protocol::read::SymbolAddress>(serde_json::json!(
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
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::save_for_attachment_rebuild").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        std::fs::write(root.join(name), content).expect("save source");
        let path = rift_core::ProjectPath::new(name).expect("source path");
        let current = FileRecord::Identity((fixture_file_key_1.clone()).file_state(false));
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

        let reopened = held
            .reuse_source_input(
                &super::project_namespace(&path, None),
                file.source_content(),
                Some(file.syntax_facts()),
                DocumentationSourceFormat::AttachedComment,
                usize::try_from(inclusion.chunk_bytes_max()).expect("chunk bound"),
            )
            .expect("shared input despite independent source edit");
        assert_eq!(reopened.text(), file.source());
    }

    #[test]
    fn a_preparation_reads_its_pages_before_its_sources_and_attaches_them_once_complete() {
        use crate::WorkspaceIndexPreparation;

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

        preparation.read_pages(&|| false).expect("pages read ahead");
        assert_eq!(preparation.prepared(), 1, "the guide alone is read ahead");
        assert_eq!(preparation.progress().pages(), Some(1));

        let complete = preparation
            .advance_to(total, &|| false)
            .expect("complete preparation");
        let attached = complete.documentation().index();
        assert!(attached.sources.len() > 1, "{:?}", attached.sources);
        assert!(
            attached
                .references
                .iter()
                .any(|row| row.authored == "beacon")
        );
    }

    #[test]
    fn declarations_in_one_scope_share_their_language() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        write_attachment_library(root, "pub fn first() {}\npub fn second() {}\n");
        let index = attachment_workspace(root, &TextFileInclusion::default());
        let rows = index
            .documentation_declarations
            .0
            .get(&rift_core::ProjectPath::new("src/lib.rs").expect("library path"))
            .expect("library declarations")
            .rows
            .iter()
            .flatten()
            .collect::<Vec<_>>();
        assert!(rows.len() >= 2);
        for row in &rows[1..] {
            assert!(std::ptr::eq(rows[0].symbol.scope().1, row.symbol.scope().1));
        }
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
        assert_ne!(current.documentation().index().blocks, initial_rows.blocks);

        let input = save_for_attachment_rebuild(&current, root, "src/a.rs", original);
        let restored = current
            .rebuilt(&input)
            .expect("named documentation restore");
        // Restored bytes publish the original blocks and references.
        let restored_rows = restored.documentation().index();
        assert_eq!(restored_rows.blocks, initial_rows.blocks);
        assert_eq!(restored_rows.references, initial_rows.references);
        assert_eq!(held.index(), &initial_rows);
        assert_eq!(
            restored.documentation().index(),
            attachment_workspace(root, &inclusion)
                .documentation()
                .index()
        );
    }

    #[test]
    fn named_attachments_preserve_every_source_after_insertion() {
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
        let named = initial.rebuilt(&input).expect("named rebuild");
        let cold = attachment_workspace(root, &inclusion);
        assert_eq!(named.documentation().index(), cold.documentation().index());
        let paths: std::collections::BTreeSet<_> = named
            .documentation()
            .index()
            .sources
            .iter()
            .map(|source| match &source.identity.source {
                rift_protocol::documentation::DocumentationSourceIdentity::Project { path } => {
                    path.0.as_str()
                }
                rift_protocol::documentation::DocumentationSourceIdentity::Package { .. } => {
                    panic!("workspace source")
                }
            })
            .collect();
        assert_eq!(paths, ["src/a.rs", "src/b.rs", "src/z.rs"].into());
        assert_eq!(held.index(), initial.documentation().index());
    }

    #[test]
    fn named_attachment_changes_keep_complete_output_and_held_content() {
        use rift_protocol::documentation::{
            DocumentationLinkResolution, DocumentationUnresolvedReason,
        };

        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        write_attachment_library(root, "pub mod a;\n");
        let original = "/// Original comment.\npub fn beacon() {}\n";
        std::fs::write(root.join("src/a.rs"), original).expect("attached source");
        std::fs::write(root.join("guide.md"), "[Beacon](src/a.rs#beacon)\n").expect("guide");
        let inclusion = TextFileInclusion::default();
        let initial = Arc::new(attachment_workspace(root, &inclusion));
        let held = initial.documentation_snapshot();
        let before = held.index().clone();
        let path = rift_core::ProjectPath::new("src/a.rs").expect("source path");
        let owner = super::project_namespace(&path, None);
        let mut current = Arc::clone(&initial);
        for content in [
            "/// Modified comment.\npub fn beacon() {}\n",
            "\n\n/// Modified comment.\npub fn beacon() {}\n",
            "\n\n/// Modified comment.\npub struct beacon;\n",
        ] {
            let changes = save_for_attachment_rebuild(&current, root, "src/a.rs", content);
            current = Arc::new(
                current
                    .rebuilt(&changes)
                    .expect("attached source publication"),
            );
            let cold = attachment_workspace(root, &inclusion);
            assert_eq!(
                current.documentation().index(),
                cold.documentation().index()
            );
            assert_eq!(current.documentation_content(&owner), Some(content));
            assert_eq!(initial.documentation_content(&owner), Some(original));
            assert_eq!(held.index(), &before);
            assert_changed_attachment_read(&current, &owner, content);
        }
        std::fs::remove_file(root.join("src/a.rs")).expect("remove attached source");
        let changes = PathChanges::resolve([(path, None)], |path| current.record(path));
        let removed = current.rebuilt(&changes).expect("source removal");
        assert_eq!(
            removed.documentation().index(),
            attachment_workspace(root, &inclusion)
                .documentation()
                .index()
        );
        assert!(removed.documentation().source(&owner).is_none());
        assert!(
            removed
                .documentation()
                .index()
                .links
                .iter()
                .any(|link| matches!(
                    link.resolution,
                    DocumentationLinkResolution::Unresolved {
                        reason: DocumentationUnresolvedReason::Missing
                    }
                ))
        );
        assert_eq!(held.index(), &before);
        assert_eq!(initial.documentation_content(&owner), Some(original));
    }

    fn assert_changed_attachment_read(
        current: &WorkspaceIndex,
        owner: &super::DocumentationContentIdentity,
        content: &str,
    ) {
        let block = current
            .documentation()
            .index()
            .blocks
            .iter()
            .find(|block| &block.source == owner)
            .expect("current attachment");
        let start = usize::try_from(block.range.start).expect("comment start");
        let end = usize::try_from(block.range.end).expect("comment end");
        assert_eq!(&content[start..end], "/// Modified comment.\n");
        let reference = current
            .documentation()
            .index()
            .references
            .first()
            .expect("authored reference");
        let answer = rift_analysis::documentation::documentation_context(
            current.documentation(),
            &reference.target,
            |identity| current.documentation_content(identity),
        );
        assert!(
            answer.references[0]
                .excerpt
                .as_deref()
                .expect("captured guide excerpt")
                .contains("[Beacon](src/a.rs#beacon)")
        );
        assert!(answer.warnings.is_empty());
    }

    #[test]
    fn workspace_build_collects_large_sources_and_reports_malformed_notebooks() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let source_max = 4 << 20;
        let oversized = "x".repeat(source_max + 1);
        std::fs::write(directory.path().join("broken.ipynb"), "{").expect("malformed notebook");
        std::fs::write(directory.path().join("oversized.rst"), &oversized)
            .expect("oversized reStructuredText source");
        std::fs::write(directory.path().join("oversized.ipynb"), &oversized)
            .expect("oversized notebook source");

        let capture_file_max = source_max + 2;
        let limits = WorkspaceIndexLimits::new(8, capture_file_max, capture_file_max * 3, 8)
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
        assert_eq!(
            warning_kind(index, "broken.ipynb"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::MalformedSource,
            ))
        );
        assert_eq!(index.sources.len(), 1);
        assert_eq!(index.blocks.len(), 1);
        assert_eq!(index.sources[0].byte_length, oversized.len() as u64);
        assert_eq!(
            warning_kind(index, "oversized.ipynb"),
            Some((
                rift_protocol::documentation::DocumentationStage::Source,
                rift_protocol::documentation::DocumentationWarningKind::MalformedSource,
            ))
        );
    }

    /// A ranked part leads to its documentation by the identity that both have.
    #[test]
    fn a_split_file_has_the_same_parts_in_documentation_and_in_search() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let path = rift_core::ProjectPath::new("guide.md").expect("valid path");
        let text = "One more line of a long guide.\n".repeat(120);
        std::fs::write(directory.path().join(path.as_str()), &text).expect("long guide");
        let workspace = WorkspaceIndex::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::new(vec!["**".to_owned()], 1_024),
        )
        .expect("workspace index");

        let ranked: Vec<_> = workspace
            .index_documents()
            .iter()
            .filter(|document| document.kind() == rift_ranking::DocumentKind::TextFile)
            .map(|document| {
                let identity = document.identity().as_str().to_owned();
                (identity, document.byte_offset())
            })
            .collect();
        assert!(ranked.len() > 2, "the guide is split: {ranked:?}");
        let documented: Vec<_> = super::regular_chunks(&path, &text, 1_024)
            .into_iter()
            .map(|chunk| (chunk.identity, Some(chunk.range.start)))
            .collect();
        assert_eq!(documented, ranked);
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
