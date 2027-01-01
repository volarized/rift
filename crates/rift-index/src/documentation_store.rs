//! Documentation metadata and reverse references committed with the lexical corpus.
//!
//! Each source row carries its captured file and structural resolution keys. Writes
//! replace changed sources and their reverse references in the lexical transaction.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::documentation::{DocumentationCollection, keyed_changes};
use rift_protocol::documentation::{
    DocumentationBlock, DocumentationContentIdentity, DocumentationIndex, DocumentationLink,
    DocumentationRecordKey, DocumentationReference, DocumentationReferenceCandidate,
    DocumentationSource, DocumentationWarning,
};
use rift_protocol::read::DerivationRevision;
use serde::{Deserialize, Serialize};
use toasty::Executor;

use rift_error::{RiftError, errors};

use crate::lexical::{
    LEXICAL_DELETE_PATHS_MAX, STORE_INSERT_ROWS_MAX, naming, numbered_placeholders,
};

const MANIFEST_ID: i64 = 1;

/// What describes the whole collection: its revisions and warnings.
#[derive(Debug, toasty::Model)]
#[table = "documentation_manifest"]
pub(crate) struct DocumentationManifestRecord {
    #[key]
    id: i64,
    payload: String,
}

/// One source's records under its captured and structural input keys.
#[derive(Debug, toasty::Model)]
#[table = "documentation_sources"]
pub(crate) struct DocumentationSourceRecord {
    #[key]
    identity: String,
    input_key: Option<String>,
    payload: String,
}

/// One exact reference from a documentation block to a declaration, filed under the source
/// whose row holds it.
#[derive(Debug, toasty::Model)]
#[table = "documentation_references"]
pub(crate) struct DocumentationReferenceRecord {
    #[key]
    identity: String,
    #[index]
    source: String,
    target: String,
    block: String,
}

/// The collection-wide fields one manifest row carries, as written.
#[derive(Serialize)]
struct CollectionFields<'index> {
    documentation_revision: &'index DerivationRevision,
    warnings: &'index [DocumentationWarning],
}

/// The collection-wide fields one manifest row carries, as read back.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCollectionFields {
    documentation_revision: DerivationRevision,
    warnings: Vec<DocumentationWarning>,
}

/// One source's records, as written: every record filed under the source directly or
/// through the block it sits in.
#[derive(Serialize)]
struct SourceRecords<'index> {
    source: &'index DocumentationSource,
    blocks: Vec<&'index DocumentationBlock>,
    links: Vec<&'index DocumentationLink>,
    references: Vec<&'index DocumentationReference>,
    unresolved_references: Vec<&'index DocumentationReferenceCandidate>,
}

/// One source's records, as read back.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSourceRecords {
    source: DocumentationSource,
    blocks: Vec<DocumentationBlock>,
    links: Vec<DocumentationLink>,
    references: Vec<DocumentationReference>,
    unresolved_references: Vec<DocumentationReferenceCandidate>,
}

/// One source's encoded row and the reverse references it files.
pub(crate) struct EncodedSource {
    identity: String,
    input_key: Option<String>,
    payload: String,
    references: Vec<(String, String, String)>,
}

/// One collection's metadata, encoded per source.
pub(crate) struct EncodedDocumentation {
    manifest: String,
    sources: Vec<EncodedSource>,
}

impl EncodedDocumentation {
    fn encode(collection: &DocumentationCollection) -> Result<Self, RiftError> {
        let index = collection.index();
        let manifest = serde_json::to_string(&CollectionFields {
            documentation_revision: &index.documentation_revision,
            warnings: &index.warnings,
        })
        .map_err(|error| {
            errors::index::lexical_stored_kind_invalid()
                .source(error)
                .error()
        })?;
        let sources = source_records(index)
            .into_values()
            .map(|records| {
                encode_source(
                    &records,
                    collection.captured_source_identity(&records.source.identity),
                    &index.documentation_revision,
                )
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { manifest, sources })
    }
}

/// Every source's records, keyed by the row identity each source's row takes.
///
/// A block names its source, and a link, a reference, and an unresolved spelling name
/// their block, so every record reaches exactly one source. A collection validated them
/// all against its own blocks before this runs.
fn source_records(
    index: &DocumentationIndex,
) -> BTreeMap<&DocumentationContentIdentity, SourceRecords<'_>> {
    let mut grouped: BTreeMap<&DocumentationContentIdentity, SourceRecords<'_>> = index
        .sources
        .iter()
        .map(|source| {
            let records = SourceRecords {
                source,
                blocks: Vec::new(),
                links: Vec::new(),
                references: Vec::new(),
                unresolved_references: Vec::new(),
            };
            (&source.identity, records)
        })
        .collect();
    let owners: BTreeMap<&DocumentationRecordKey, &DocumentationContentIdentity> = index
        .blocks
        .iter()
        .map(|block| (&block.identity, &block.source))
        .collect();
    for block in &index.blocks {
        if let Some(records) = grouped.get_mut(&block.source) {
            records.blocks.push(block);
        }
    }
    for link in &index.links {
        if let Some(records) = owners
            .get(&link.block)
            .and_then(|owner| grouped.get_mut(owner))
        {
            records.links.push(link);
        }
    }
    for reference in &index.references {
        if let Some(records) = owners
            .get(&reference.block)
            .and_then(|owner| grouped.get_mut(owner))
        {
            records.references.push(reference);
        }
    }
    for candidate in &index.unresolved_references {
        if let Some(records) = owners
            .get(&candidate.block)
            .and_then(|owner| grouped.get_mut(owner))
        {
            records.unresolved_references.push(candidate);
        }
    }
    grouped
}

/// Encodes one source's records into its row and the reverse references it files.
fn encode_source(
    records: &SourceRecords<'_>,
    capture: Option<rift_core::FileKey>,
    revision: &DerivationRevision,
) -> Result<EncodedSource, RiftError> {
    let identity = serde_json::to_string(&records.source.identity).map_err(|error| {
        errors::index::lexical_stored_kind_invalid()
            .source(error)
            .error()
    })?;
    let payload = serde_json::to_string(records).map_err(|error| {
        errors::index::lexical_stored_kind_invalid()
            .source(error)
            .error()
    })?;
    let input_key = capture.map(|capture| {
        let mut owners = BTreeSet::new();
        let mut chunks = BTreeSet::new();
        for block in &records.blocks {
            if let Some(symbol) = &block.symbol {
                owners.insert((block.range.start, block.range.end, symbol));
            }
            chunks.extend(
                block
                    .chunks
                    .iter()
                    .map(|chunk| (&chunk.identity, chunk.range.start, chunk.range.end)),
            );
        }
        serde_json::to_string(&(
            records.source,
            capture,
            revision,
            owners,
            chunks,
            records
                .links
                .iter()
                .map(|link| (&link.block, &link.range, &link.resolution))
                .collect::<Vec<_>>(),
            records
                .references
                .iter()
                .map(|reference| &reference.identity)
                .collect::<Vec<_>>(),
            records
                .unresolved_references
                .iter()
                .map(|candidate| {
                    (
                        &candidate.block,
                        &candidate.range,
                        candidate.reason,
                        &candidate.language,
                    )
                })
                .collect::<Vec<_>>(),
        ))
        .expect("documentation capture and structural keys serialize")
    });
    let references = records
        .references
        .iter()
        .map(|reference| {
            (
                reference.identity.0.clone(),
                reference.target.as_str().to_owned(),
                reference.block.0.clone(),
            )
        })
        .collect();
    Ok(EncodedSource {
        identity,
        input_key,
        payload,
        references,
    })
}

/// Encodes all validated metadata for the lexical transaction.
pub(crate) fn encode(
    documentation: &DocumentationCollection,
) -> Result<EncodedDocumentation, RiftError> {
    EncodedDocumentation::encode(documentation)
}

/// Replaces sources whose captured or structural inputs changed. Sources restored
/// without acquisition inputs are written in full. The manifest is always written.
pub(crate) async fn replace(
    executor: &mut dyn Executor,
    encoded: Option<&EncodedDocumentation>,
) -> Result<(), RiftError> {
    let Some(encoded) = encoded else {
        return clear(executor).await;
    };
    let recorded = recorded_sources(executor).await?;
    let current: BTreeMap<&String, &Option<String>> = encoded
        .sources
        .iter()
        .map(|source| (&source.identity, &source.input_key))
        .collect();
    let stored: BTreeMap<&String, &Option<String>> = recorded.iter().collect();
    let mut changes = keyed_changes(&current, &stored);
    for (identity, key) in &current {
        if key.is_none() && stored.get(identity).is_some_and(|key| key.is_none()) {
            changes.replaced.push((*identity).clone());
        }
    }
    let deleted: Vec<&str> = changes
        .removed
        .iter()
        .chain(&changes.replaced)
        .map(String::as_str)
        .collect();
    delete_sources(executor, &deleted).await?;
    let by_identity: BTreeMap<&String, &EncodedSource> = encoded
        .sources
        .iter()
        .map(|source| (&source.identity, source))
        .collect();
    let inserted: Vec<&EncodedSource> = changes
        .added
        .iter()
        .chain(&changes.replaced)
        .filter_map(|identity| by_identity.get(identity).copied())
        .collect();
    insert_sources(executor, &inserted).await?;
    DocumentationManifestRecord::all()
        .delete()
        .exec(executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    toasty::create!(DocumentationManifestRecord {
        id: MANIFEST_ID,
        payload: encoded.manifest.clone()
    })
    .exec(executor)
    .await
    .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    Ok(())
}

/// Deletes every documentation row.
async fn clear(executor: &mut dyn Executor) -> Result<(), RiftError> {
    DocumentationReferenceRecord::all()
        .delete()
        .exec(&mut *executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    DocumentationSourceRecord::all()
        .delete()
        .exec(&mut *executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    DocumentationManifestRecord::all()
        .delete()
        .exec(executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    Ok(())
}

/// The captured and structural inputs of each stored source.
async fn recorded_sources(
    executor: &mut dyn Executor,
) -> Result<BTreeMap<String, Option<String>>, RiftError> {
    let rows = stored_source_rows(executor).await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.identity, row.input_key))
        .collect())
}

/// Every stored source row.
async fn stored_source_rows(
    executor: &mut dyn Executor,
) -> Result<Vec<DocumentationSourceRecord>, RiftError> {
    let rows = DocumentationSourceRecord::all()
        .exec(executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    Ok(rows)
}

/// Deletes the rows of `identities` and every reverse reference they filed.
///
/// A statement names [`LEXICAL_DELETE_PATHS_MAX`] sources, so the statement count follows
/// the batches and never the sources.
async fn delete_sources(executor: &mut dyn Executor, identities: &[&str]) -> Result<(), RiftError> {
    for identities in identities.chunks(LEXICAL_DELETE_PATHS_MAX) {
        let named = numbered_placeholders(identities.len());
        for statement in [
            format!("DELETE FROM documentation_references WHERE source IN ({named})"),
            format!("DELETE FROM documentation_sources WHERE identity IN ({named})"),
        ] {
            naming(statement, identities.iter().copied())
                .exec(&mut *executor)
                .await
                .map_err(|source| errors::index::lexical_storage().source(source).error())?;
        }
    }
    Ok(())
}

/// Inserts each source's row, then the reverse references the sources file, in batches of
/// [`STORE_INSERT_ROWS_MAX`] rows.
async fn insert_sources(
    executor: &mut dyn Executor,
    sources: &[&EncodedSource],
) -> Result<(), RiftError> {
    for sources in sources.chunks(STORE_INSERT_ROWS_MAX) {
        let mut insert = DocumentationSourceRecord::create_many();
        for source in sources {
            insert = insert.item(toasty::create!(DocumentationSourceRecord {
                identity: source.identity.clone(),
                input_key: source.input_key.clone(),
                payload: source.payload.clone(),
            }));
        }
        insert
            .exec(&mut *executor)
            .await
            .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    }
    let references: Vec<(&EncodedSource, &(String, String, String))> = sources
        .iter()
        .flat_map(|source| source.references.iter().map(move |filed| (*source, filed)))
        .collect();
    for references in references.chunks(STORE_INSERT_ROWS_MAX) {
        let mut insert = DocumentationReferenceRecord::create_many();
        for (source, (identity, target, block)) in references {
            insert = insert.item(toasty::create!(DocumentationReferenceRecord {
                identity: identity.clone(),
                source: source.identity.clone(),
                target: target.clone(),
                block: block.clone(),
            }));
        }
        insert
            .exec(&mut *executor)
            .await
            .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    }
    Ok(())
}

/// Decodes and revalidates metadata within the caller's revision-scoped transaction.
///
/// The collection is assembled from the manifest row and every source row in source order,
/// which keeps sources and blocks in the order a collection holds them. References are
/// ordered again by the key a collection validates them under, and links and unresolved
/// spellings come back grouped by source.
pub(crate) async fn read(
    executor: &mut dyn Executor,
) -> Result<Option<DocumentationCollection>, RiftError> {
    let record = DocumentationManifestRecord::filter_by_id(MANIFEST_ID)
        .first()
        .exec(&mut *executor)
        .await
        .map_err(|source| errors::index::lexical_storage().source(source).error())?;
    let Some(record) = record else {
        return Ok(None);
    };
    let rows = stored_source_rows(executor).await?;
    let fields: StoredCollectionFields =
        serde_json::from_str(&record.payload).map_err(|error| {
            errors::index::lexical_stored_kind_invalid()
                .source(error)
                .error()
        })?;
    let mut sources = rows
        .iter()
        .map(|row| serde_json::from_str::<StoredSourceRecords>(&row.payload))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            errors::index::lexical_stored_kind_invalid()
                .source(error)
                .error()
        })?;
    sources.sort_by(|left, right| left.source.identity.cmp(&right.source.identity));
    DocumentationCollection::new(assembled(fields, sources))
        .map(Some)
        .map_err(|error| {
            errors::index::lexical_stored_kind_invalid()
                .source(error)
                .error()
        })
}

/// One collection's index from its collection-wide fields and its sources' records, in
/// source order.
fn assembled(
    fields: StoredCollectionFields,
    sources: Vec<StoredSourceRecords>,
) -> DocumentationIndex {
    let mut index = DocumentationIndex {
        documentation_revision: fields.documentation_revision,
        sources: Vec::with_capacity(sources.len()),
        blocks: Vec::new(),
        links: Vec::new(),
        references: Vec::new(),
        unresolved_references: Vec::new(),
        warnings: fields.warnings,
    };
    for records in sources {
        index.sources.push(records.source);
        index.blocks.extend(records.blocks);
        index.links.extend(records.links);
        index.references.extend(records.references);
        index
            .unresolved_references
            .extend(records.unresolved_references);
    }
    index.references.sort_by(|left, right| {
        (left.evidence, &left.block, left.range.start, &left.identity).cmp(&(
            right.evidence,
            &right.block,
            right.range.start,
            &right.identity,
        ))
    });
    index
}

#[cfg(test)]
mod tests {
    use super::{DocumentationCollection, DocumentationReferenceRecord, EncodedDocumentation};
    use crate::LexicalStamp;

    /// One reverse reference row: its identity, its source row, its target, and its block.
    type ReferenceRow = (String, String, String, String);

    #[test]
    fn metadata_encoding_retains_large_sources() {
        let text = "Guide.\n\n".repeat(10_000);
        let metadata = collection(&text);
        let encoded = EncodedDocumentation::encode(&metadata).expect("metadata encodes");
        assert_eq!(encoded.sources.len(), metadata.index().sources.len());
        assert_eq!(metadata.index().blocks.len(), 10_000);
        assert!(
            encoded
                .sources
                .iter()
                .map(|source| source.payload.len())
                .sum::<usize>()
                > text.len()
        );
    }

    #[tokio::test]
    async fn metadata_commits_with_lexical_documents() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};
        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let path = rift_core::ProjectPath::new("README.md")?;
        let text = "quartzterm guide\n";
        let metadata = collection(text);
        let document = index_document(&path, text)?;
        let store = LexicalSearchIndex::attached(database, LexicalIndexLimits::default());
        for tree in ["tree1", "tree2"] {
            store
                .replace_all_with_documentation(std::slice::from_ref(&document), tree, &metadata)
                .await?;
            assert!(matches!(
                store.documentation(tree).await?,
                RevisionScoped::Matched(Some(_))
            ));
        }
        store
            .apply_with_documentation(
                &crate::LexicalChange::default(),
                &LexicalStamp::published("tree3", ""),
                &metadata,
            )
            .await?;
        assert!(matches!(
            store.documentation("tree3").await?,
            RevisionScoped::Matched(Some(_))
        ));
        let identity = rift_ranking::DocumentIdentity::new("README.md")?;
        assert_eq!(store.content(&identity).await?.as_deref(), Some(text));
        Ok(())
    }

    fn collection(text: &str) -> rift_analysis::documentation::DocumentationCollection {
        collection_of(&[("README.md".to_owned(), text.to_owned())])
    }

    /// One collection holding one Markdown source per `(path, text)` of `files`.
    fn collection_of(
        files: &[(String, String)],
    ) -> rift_analysis::documentation::DocumentationCollection {
        use rift_analysis::documentation::{
            DocumentationInput, DocumentationSourceSet, collect_documentation,
        };
        use rift_protocol::documentation::{
            DocumentationChunk, DocumentationContentIdentity, DocumentationSelectionReason,
            DocumentationSource, DocumentationSourceFormat, DocumentationSourceIdentity,
        };
        use rift_protocol::read::{
            ProjectPath, SourceKind, SourceLocationKind, SymbolOrigin, TextRange,
        };
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::collection_of").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let inputs = files
            .iter()
            .map(|(path, text)| {
                let source = DocumentationSource {
                    identity: DocumentationContentIdentity {
                        source: DocumentationSourceIdentity::Project {
                            path: ProjectPath(path.clone()),
                        },
                        cell: None,
                    },

                    origin: SymbolOrigin {
                        location: Some(SourceLocationKind::Project),
                        package: None,
                        runtime: None,
                        source_kind: SourceKind::Authored,
                    },
                    format: DocumentationSourceFormat::Markdown,
                    media_type: "text/markdown".into(),
                    selection: DocumentationSelectionReason::Workspace,
                    byte_length: text.len() as u64,
                    language: None,
                    physical_ranges: Vec::new(),
                    license: None,
                };
                let chunks = vec![DocumentationChunk {
                    identity: path.clone(),
                    range: TextRange {
                        start: 0,
                        end: text.len() as u64,
                    },
                }];
                DocumentationInput::new(source, text, fixture_file_key_1.clone())
                    .expect("source")
                    .with_chunks(chunks)
                    .expect("chunks")
            })
            .collect();
        collect_documentation(&DocumentationSourceSet::new(inputs).expect("sources"), &[])
            .expect("metadata")
    }

    /// `count` one-line Markdown notes of one `generation`, as `(path, text)`.
    fn note_files(count: usize, generation: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|index| {
                (
                    format!("docs/note-{index:04}.md"),
                    format!("Note {index} of generation {generation}.\n"),
                )
            })
            .collect()
    }

    /// The change that replaces every file of `files` with one unit and its file key.
    fn note_change(
        files: &[(String, String)],
    ) -> Result<crate::LexicalChange, Box<dyn std::error::Error>> {
        use rift_ranking::{
            DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument,
            SearchableField,
        };
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::note_change").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let mut paths = Vec::with_capacity(files.len());
        let mut documents = Vec::with_capacity(files.len());
        let mut recorded = Vec::with_capacity(files.len());
        for (path, text) in files {
            let project = rift_core::ProjectPath::new(path.as_str())?;
            let fields = DocumentFields::empty().with(SearchableField::FileContent, text);
            documents.push(IndexDocument::new(
                DocumentIdentity::new(path.as_str())?,
                DocumentLocation::Project(project.clone()),
                DocumentKind::TextFile,
                fields,
            ));
            let source = crate::LexicalSource::new(fixture_file_key_1.clone(), "");
            recorded.push((project.clone(), source));
            paths.push(project);
        }
        Ok(crate::LexicalChange::new(paths, documents).with_recorded(recorded))
    }

    /// A write names its files in batches, so the statements its transaction runs follow
    /// the batches and never the files.
    ///
    /// Every statement is one exchange between the writer's task and the database thread.
    /// Batching bounds those exchanges while reads wait for the committed revision.
    #[tokio::test]
    async fn a_write_runs_statements_for_each_batch_of_files_never_for_each_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::lexical::{LEXICAL_DELETE_PATHS_MAX, STORE_INSERT_ROWS_MAX};
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};
        use rift_ranking::DocumentIdentity;
        use std::sync::Arc;

        /// Files one write names: three delete batches and ten insert batches.
        const FILES: usize = 600;
        /// Statements one delete batch runs: the word index, the trigram index, its pending
        /// set, the typed rows, the recorded file keys, and the documentation references and
        /// sources.
        const DELETE_BATCH_STATEMENTS: usize = 7;
        /// Statements one insert batch runs: the typed rows, the recorded file keys, and the
        /// documentation sources.
        const INSERT_BATCH_STATEMENTS: usize = 3;
        /// Statements one write runs whatever it names: the unit count, the last row id,
        /// the word index fill, the trigram pending fill, the stored sources read, the
        /// manifest's delete and insert, and the stamp.
        const WRITE_STATEMENTS: usize = 8;

        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        // The open's own transaction creates the layout of the new file.
        let opened = database.statements_run();
        let store =
            LexicalSearchIndex::attached(Arc::clone(&database), LexicalIndexLimits::default());
        let bound = u64::try_from(
            DELETE_BATCH_STATEMENTS * FILES.div_ceil(LEXICAL_DELETE_PATHS_MAX)
                + INSERT_BATCH_STATEMENTS * FILES.div_ceil(STORE_INSERT_ROWS_MAX)
                + WRITE_STATEMENTS,
        )?;

        let first = note_files(FILES, 1);
        store
            .apply_with_documentation(
                &note_change(&first)?,
                &LexicalStamp::published("tree1", "derivation"),
                &collection_of(&first),
            )
            .await?;
        let written = database.statements_run() - opened;
        assert!(
            (1..=bound).contains(&written),
            "a write of {FILES} files into an empty store ran {written} statements, past its \
             bound of {bound}"
        );

        let other_database = crate::WorkspaceDatabase::open(
            &temp.path().join("other-index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let other_store = LexicalSearchIndex::attached(
            Arc::clone(&other_database),
            LexicalIndexLimits::default(),
        );
        let other_opened = other_database.statements_run();
        other_store
            .apply_with_documentation(
                &note_change(&first)?,
                &LexicalStamp::published("other", "derivation"),
                &collection_of(&first),
            )
            .await?;
        assert_eq!(other_database.statements_run() - other_opened, written);
        assert_eq!(
            database.statements_run(),
            opened + written,
            "another index database adds no statements to this database"
        );

        // The second write replaces every stored row of every file.
        let second = note_files(FILES, 2);
        let metadata = collection_of(&second);
        store
            .apply_with_documentation(
                &note_change(&second)?,
                &LexicalStamp::published("tree2", "derivation"),
                &metadata,
            )
            .await?;
        let replaced = database.statements_run() - opened - written;
        assert!(
            (1..=bound).contains(&replaced),
            "a write replacing {FILES} stored files ran {replaced} statements, past its bound \
             of {bound}"
        );

        let file_keys = store
            .recorded_files("derivation")
            .await?
            .ok_or("the store records the files it wrote")?;
        assert_eq!(file_keys.len(), FILES);
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("the replacing write stores its metadata");
        };
        assert_eq!(loaded.index(), metadata.index());
        assert_eq!(
            store
                .content(&DocumentIdentity::new("docs/note-0599.md")?)
                .await?
                .as_deref(),
            Some("Note 599 of generation 2.\n"),
            "the replacing write leaves the second generation alone"
        );
        Ok(())
    }

    #[tokio::test]
    async fn metadata_read_requires_a_current_corpus_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};

        let directory = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &directory.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(
            std::sync::Arc::clone(&database),
            LexicalIndexLimits::default(),
        );
        assert!(matches!(
            store.documentation("tree").await?,
            RevisionScoped::NoRevision
        ));
        let metadata = collection("Guide.\n");
        store
            .replace_all_with_documentation(&[], "tree", &metadata)
            .await?;
        assert!(matches!(
            store.documentation("tree").await?,
            RevisionScoped::Matched(Some(_))
        ));
        let malformed_payload = "x".repeat(4_097);
        let mut access = database.writing().await?;
        let mut transaction = access.transaction().await?;
        toasty::sql::statement("UPDATE documentation_manifest SET payload = ?1 WHERE id = 1")
            .bind(malformed_payload)
            .exec(&mut transaction)
            .await?;
        transaction.commit().await?;
        drop(access);
        let error = store
            .documentation("tree")
            .await
            .expect_err("malformed stored metadata must be refused");
        assert_eq!(
            error.slug().as_str(),
            "rift.index.lexical_stored_kind_invalid"
        );
        store
            .replace_all_with_documentation(&[], "tree", &metadata)
            .await?;
        let mut access = database.writing().await?;
        let mut transaction = access.transaction().await?;
        toasty::sql::statement("UPDATE lexical_index_state SET corpus_revision = 'older-corpus'")
            .exec(&mut transaction)
            .await?;
        transaction.commit().await?;
        drop(access);
        assert!(matches!(
            store.documentation("tree").await?,
            RevisionScoped::NoRevision
        ));
        Ok(())
    }

    #[tokio::test]
    async fn metadata_and_lexical_revision_replace_atomically()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalChange, LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};
        use rift_ranking::{
            DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument,
            SearchableField,
        };
        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(database, LexicalIndexLimits::default());
        let path = rift_core::ProjectPath::new("README.md")?;
        let text = "# Guide\n\nDocumentation.\n";
        let document = IndexDocument::new(
            DocumentIdentity::new("README.md")?,
            DocumentLocation::Project(path.clone()),
            DocumentKind::TextFile,
            DocumentFields::empty().with(SearchableField::FileContent, text),
        );
        let metadata = collection(text);
        store
            .replace_all_with_documentation(std::slice::from_ref(&document), "tree1", &metadata)
            .await?;
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree1").await? else {
            panic!("same revision metadata must load");
        };
        assert_eq!(loaded.index(), metadata.index());
        assert!(
            matches!(store.documentation("other").await?, RevisionScoped::OtherRevision(revision) if revision == "tree1")
        );
        assert!(
            store
                .replace_all_with_documentation(&[document.clone(), document], "tree2", &metadata)
                .await
                .is_err()
        );
        assert!(matches!(
            store.documentation("tree1").await?,
            RevisionScoped::Matched(Some(_))
        ));
        let empty = rift_analysis::documentation::collect_documentation(
            &rift_analysis::documentation::DocumentationSourceSet::new(Vec::new())?,
            &[],
        )?;
        store
            .apply_with_documentation(
                &LexicalChange::new(vec![path], Vec::new()),
                &LexicalStamp::published("tree2", ""),
                &empty,
            )
            .await?;
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("new metadata must load");
        };
        assert!(loaded.index().blocks.is_empty());
        assert!(
            store
                .content(&DocumentIdentity::new("README.md")?)
                .await?
                .is_none()
        );
        store.replace_all(&[], "legacy").await?;
        assert!(matches!(
            store.documentation("legacy").await?,
            RevisionScoped::Matched(None)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn metadata_write_failure_rolls_back_lexical_rows_and_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};
        use rift_ranking::{DocumentIdentity, ParsedQuery, QueryPhase};

        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(
            std::sync::Arc::clone(&database),
            LexicalIndexLimits::default(),
        );
        let path = rift_core::ProjectPath::new("README.md")?;
        let old_text = "oldquartzterm guide\n";
        let old_document = index_document(&path, old_text)?;
        let old_metadata = reference_collection("api.md", "Use `Compass`, then `Compass`.\n")?;
        store
            .replace_all_with_documentation(&[old_document], "tree-old", &old_metadata)
            .await?;
        let old_reference_rows = read_reference_rows(&database).await?;

        let mut access = database.writing().await?;
        let mut transaction = access.transaction().await?;
        toasty::sql::statement(
            "CREATE TRIGGER reject_documentation_manifest BEFORE INSERT ON documentation_manifest \
             BEGIN SELECT RAISE(ABORT, 'fixture rejection'); END",
        )
        .exec(&mut transaction)
        .await?;
        transaction.commit().await?;
        drop(access);

        let new_text = "newquartzterm guide\n";
        let new_document = index_document(&path, new_text)?;
        let new_metadata = reference_collection("api.md", "Use `Apex`, then `Compass`.\n")?;
        let error = store
            .replace_all_with_documentation(&[new_document], "tree-new", &new_metadata)
            .await
            .expect_err("metadata trigger refuses after lexical writes");
        assert_eq!(error.slug().as_str(), "rift.index.lexical_storage");
        assert_eq!(read_reference_rows(&database).await?, old_reference_rows);

        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree-old").await? else {
            panic!("the prior metadata revision remains readable");
        };
        assert_eq!(loaded.index(), old_metadata.index());
        assert!(matches!(
            store.documentation("tree-new").await?,
            RevisionScoped::OtherRevision(revision) if revision == "tree-old"
        ));
        assert_eq!(
            store
                .content(&DocumentIdentity::new("README.md")?)
                .await?
                .as_deref(),
            Some(old_text)
        );
        let RevisionScoped::Matched(old_rank) = store
            .rank(
                "tree-old",
                &ParsedQuery::parse("oldquartzterm")?,
                QueryPhase::Precise,
            )
            .await?
        else {
            panic!("the prior lexical revision remains searchable");
        };
        assert_eq!(old_rank.order().len(), 1);
        let RevisionScoped::Matched(new_rank) = store
            .rank(
                "tree-old",
                &ParsedQuery::parse("newquartzterm")?,
                QueryPhase::Precise,
            )
            .await?
        else {
            panic!("the prior lexical revision remains searchable");
        };
        assert!(new_rank.order().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_unchanged_source_row_is_not_written_during_a_metadata_change()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};

        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(
            std::sync::Arc::clone(&database),
            LexicalIndexLimits::default(),
        );
        let first =
            reference_collection_of(&[("a.md", "Use `Compass`.\n"), ("b.md", "Other guide.\n")])?;
        let kept = source_key(&first, "a.md")?;
        store
            .replace_all_with_documentation(&[], "tree1", &first)
            .await?;

        let mut access = database.writing().await?;
        let mut transaction = access.transaction().await?;
        for (table, column, event, row) in [
            ("documentation_sources", "identity", "DELETE", "OLD"),
            ("documentation_sources", "identity", "UPDATE", "OLD"),
            ("documentation_sources", "identity", "INSERT", "NEW"),
            ("documentation_references", "source", "DELETE", "OLD"),
            ("documentation_references", "source", "INSERT", "NEW"),
        ] {
            let trigger = format!(
                "CREATE TRIGGER reject_{table}_{event} BEFORE {event} ON {table} \
                 WHEN {row}.{column} = '{kept}' \
                 BEGIN SELECT RAISE(ABORT, 'unchanged source touched'); END"
            );
            toasty::sql::statement(&trigger)
                .exec(&mut transaction)
                .await?;
        }
        transaction.commit().await?;
        drop(access);

        let updated = reference_collection_of(&[
            ("a.md", "Use `Compass`.\n"),
            ("b.md", "Other guide, rewritten.\n"),
        ])?;
        store
            .apply_with_documentation(
                &crate::LexicalChange::default(),
                &LexicalStamp::published("tree2", ""),
                &updated,
            )
            .await?;
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("updated metadata publication must be available");
        };
        assert_eq!(loaded.index(), updated.index());
        Ok(())
    }

    #[tokio::test]
    async fn declaration_changes_refresh_references_for_the_same_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};
        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(database, LexicalIndexLimits::default());
        let sources = [("guide.md", "Use `Compass`.\n")];
        let first = reference_collection_of(&sources)?;
        let second = reference_collection_in(&sources, "other")?;
        let source = &first.index().sources[0].identity;
        assert_eq!(
            first.captured_source_identity(source),
            second.captured_source_identity(source)
        );
        assert_eq!(first.index().blocks, second.index().blocks);
        assert_ne!(first.index().references, second.index().references);
        store
            .replace_all_with_documentation(&[], "tree1", &first)
            .await?;
        store
            .apply_with_documentation(
                &crate::LexicalChange::default(),
                &LexicalStamp::published("tree2", ""),
                &second,
            )
            .await?;
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("the updated reference publication must be available");
        };
        assert_eq!(loaded.index(), second.index());
        Ok(())
    }

    #[tokio::test]
    async fn reference_rows_follow_the_source_that_files_them()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};

        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(
            std::sync::Arc::clone(&database),
            LexicalIndexLimits::default(),
        );
        let prior = reference_collection_of(&[
            ("api.md", "Use `Compass`, then `Compass`.\n"),
            ("gone.md", "Use `Apex`.\n"),
        ])?;
        store
            .replace_all_with_documentation(&[], "tree1", &prior)
            .await?;
        assert_eq!(
            read_reference_rows(&database).await?,
            expected_rows(&prior)?
        );

        let current = reference_collection_of(&[("api.md", "Use `Apex`, then `Compass`.\n")])?;
        store
            .apply_with_documentation(
                &crate::LexicalChange::default(),
                &LexicalStamp::published("tree2", ""),
                &current,
            )
            .await?;
        assert_eq!(
            read_reference_rows(&database).await?,
            expected_rows(&current)?,
            "a source only the store held leaves with every reference it filed"
        );
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("current metadata must load");
        };
        assert_eq!(loaded.index(), current.index());
        Ok(())
    }

    /// The row identity `path`'s source takes in `collection`.
    fn source_key(
        collection: &DocumentationCollection,
        path: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use rift_protocol::documentation::DocumentationSourceIdentity;
        let source = collection
            .index()
            .sources
            .iter()
            .find(|source| {
                matches!(
                    &source.identity.source,
                    DocumentationSourceIdentity::Project { path: held } if held.0 == path
                )
            })
            .ok_or("the fixture holds the source")?;
        Ok(serde_json::to_string(&source.identity)?)
    }

    /// The reference rows `collection` files, as [`read_reference_rows`] reads them back.
    fn expected_rows(
        collection: &DocumentationCollection,
    ) -> Result<Vec<ReferenceRow>, Box<dyn std::error::Error>> {
        let encoded = EncodedDocumentation::encode(collection)?;
        let mut rows: Vec<_> = encoded
            .sources
            .iter()
            .flat_map(|source| {
                source.references.iter().map(|(identity, target, block)| {
                    (
                        identity.clone(),
                        source.identity.clone(),
                        target.clone(),
                        block.clone(),
                    )
                })
            })
            .collect();
        rows.sort();
        Ok(rows)
    }

    async fn read_reference_rows(
        database: &crate::WorkspaceDatabase,
    ) -> Result<Vec<ReferenceRow>, Box<dyn std::error::Error>> {
        let mut connection = database.connection().await?;
        let mut rows: Vec<_> = DocumentationReferenceRecord::all()
            .exec(&mut connection)
            .await?
            .into_iter()
            .map(|row| (row.identity, row.source, row.target, row.block))
            .collect();
        rows.sort();
        Ok(rows)
    }

    #[tokio::test]
    async fn replacement_recovers_from_corrupt_prior_manifest()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{LexicalIndexLimits, LexicalSearchIndex, RevisionScoped};

        let temp = tempfile::tempdir()?;
        let database = crate::WorkspaceDatabase::open(
            &temp.path().join("index.db"),
            crate::DatabaseName::Index,
            crate::DatabasePool::new(2, 1000),
        )
        .await?;
        let store = LexicalSearchIndex::attached(
            std::sync::Arc::clone(&database),
            LexicalIndexLimits::default(),
        );
        let prior = collection("old metadata");
        store
            .replace_all_with_documentation(&[], "tree1", &prior)
            .await?;

        let mut access = database.writing().await?;
        let mut transaction = access.transaction().await?;
        toasty::sql::statement(
            "UPDATE documentation_manifest SET payload = 'corrupt' WHERE id = 1",
        )
        .exec(&mut transaction)
        .await?;
        transaction.commit().await?;
        drop(access);

        let error = store
            .documentation("tree1")
            .await
            .expect_err("read must refuse corrupt prior metadata");
        assert_eq!(
            error.slug().as_str(),
            "rift.index.lexical_stored_kind_invalid"
        );

        let current = collection("current metadata");
        store
            .apply_with_documentation(
                &crate::LexicalChange::default(),
                &LexicalStamp::published("tree2", ""),
                &current,
            )
            .await?;
        let RevisionScoped::Matched(Some(loaded)) = store.documentation("tree2").await? else {
            panic!("replacement must publish validated current metadata");
        };
        assert_eq!(loaded.index(), current.index());
        Ok(())
    }

    fn reference_collection(
        path: &str,
        content: &str,
    ) -> Result<DocumentationCollection, Box<dyn std::error::Error>> {
        reference_collection_of(&[(path, content)])
    }

    /// One collection over Markdown sources at `sources`, resolving references to the
    /// `Compass` and `Apex` declarations of `lib.rs`.
    fn reference_collection_of(
        sources: &[(&str, &str)],
    ) -> Result<DocumentationCollection, Box<dyn std::error::Error>> {
        reference_collection_in(sources, "fixture")
    }

    fn reference_collection_in(
        sources: &[(&str, &str)],
        module: &str,
    ) -> Result<DocumentationCollection, Box<dyn std::error::Error>> {
        use rift_analysis::documentation::{
            DocumentationDeclaration, DocumentationInput, DocumentationSourceSet,
            collect_documentation,
        };
        use rift_protocol::documentation::{
            DocumentationChunk, DocumentationContentIdentity, DocumentationSelectionReason,
            DocumentationSource, DocumentationSourceFormat, DocumentationSourceIdentity,
        };
        use rift_protocol::read::{
            Language, ProjectPath, SourceKind, SourceLocationKind, SymbolAddress, SymbolOrigin,
            TextRange,
        };
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::reference_collection_in").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let identity = DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Project {
                path: ProjectPath("lib.rs".into()),
            },
            cell: None,
        };
        let language = Language::from_identity_segment("rust")?;
        let names = ["Compass", "Apex"];
        let symbols = names.map(|name| {
            let identity = rift_protocol::identity::SymbolAddress::new(
                &language,
                &rift_protocol::identity::SymbolPath::declaration(
                    vec![module.into()],
                    vec![name.into()],
                ),
            )
            .expect("canonical fixture identity");
            SymbolAddress::parse(identity.as_str()).expect("accepted fixture identity")
        });
        let mut declarations = Vec::new();
        for (symbol, name) in symbols.iter().zip(names) {
            declarations.push(DocumentationDeclaration::new(
                symbol,
                &language,
                name,
                name,
                &identity,
                TextRange { start: 0, end: 19 },
            )?);
        }
        let mut inputs = Vec::new();
        for (path, content) in sources {
            let source = DocumentationSource {
                identity: DocumentationContentIdentity {
                    source: DocumentationSourceIdentity::Project {
                        path: ProjectPath((*path).into()),
                    },
                    cell: None,
                },

                origin: SymbolOrigin {
                    location: Some(SourceLocationKind::Project),
                    package: None,
                    runtime: None,
                    source_kind: SourceKind::Authored,
                },
                format: DocumentationSourceFormat::Markdown,
                media_type: "text/markdown".into(),
                selection: DocumentationSelectionReason::Workspace,
                byte_length: content.len() as u64,
                language: None,
                physical_ranges: Vec::new(),
                license: None,
            };
            inputs.push(
                DocumentationInput::new(source, content, fixture_file_key_1.clone())?.with_chunks(
                    vec![DocumentationChunk {
                        identity: (*path).into(),
                        range: TextRange {
                            start: 0,
                            end: content.len() as u64,
                        },
                    }],
                )?,
            );
        }
        Ok(collect_documentation(
            &DocumentationSourceSet::new(inputs)?,
            &declarations,
        )?)
    }

    fn index_document(
        path: &rift_core::ProjectPath,
        text: &str,
    ) -> Result<rift_ranking::IndexDocument, Box<dyn std::error::Error>> {
        use rift_ranking::{
            DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument,
            SearchableField,
        };
        Ok(IndexDocument::new(
            DocumentIdentity::new(path.as_str())?,
            DocumentLocation::Project(path.clone()),
            DocumentKind::TextFile,
            DocumentFields::empty().with(SearchableField::FileContent, text),
        ))
    }
}
