//! In-memory indexing and retrieval.

mod capture;
mod change_set;
mod chunk;
mod content_cache;
mod database;
mod database_thread;
mod documentation;
mod documentation_store;
mod language;
mod lexical;
mod located_syntax_element;
mod producer;
mod repository_content;
pub mod repository_generation;
pub(crate) mod repository_lexical;
mod semantic;
mod source_bytes;
mod trigram_store;

mod edge;
mod file_progress;
mod revision;
mod workspace;
pub use workspace::WorkspaceSymbolView;

pub use capture::LastCapture;
#[cfg(any(test, feature = "fixtures"))]
pub use capture::{ReadHook, on_capture_read, on_catalog_read};
pub use change_set::{ChangeSet, FileKey, FileRecord, PathChange, PathChanges, WorkspaceFileKeys};
pub use content_cache::WorkspaceContentCache;
pub use database::{
    DatabaseName, DatabasePool, DatabaseReadings, HeldConnection, WorkspaceDatabase,
};
pub use edge::{AddressChoices, OccurrenceFlowEvidence, ProviderClaims};
pub use file_progress::{FileProgress, WriteStep};
pub use language::{EffectiveLanguage, WorkspaceLanguagePolicy};
pub use lexical::{
    LexicalChange, LexicalIndexLimits, LexicalMatch, LexicalRanking, LexicalSearchIndex,
    LexicalStamp, PublishedIndex, RevisionScoped, is_connection_unavailable,
};
pub use located_syntax_element::{LocatedSyntax, SyntaxAddress, whole_range};
pub use producer::{
    ExtractionInput, FactExtractor, PublicationSyntax, accept_extracted_facts,
    accept_producer_facts,
};
pub use revision::{HistoryFill, RevisionPaths};
pub use rift_analysis::documentation::{DocumentationCollection, documentation_context};
pub use rift_analysis::documentation::{
    DocumentationLayer, DocumentationProjection, DocumentationProjectionTarget,
};
pub use rift_analysis::{
    ArchiveMemberKind, ForceIncludeReach, PathMatcher, PathVerdict, module_context_paths,
};
pub use rift_error::RiftError;
pub use trigram_store::{PatternCandidate, PatternCandidates, TrigramBatch, UnindexedRows};
pub use workspace::{
    DocumentationPhase, IndexRead, IndexedFile, IndexedFileSyntax, PreparationProgress,
    ReadableSymbol, SymbolMatch, TextSourceFile, TreeCapture, WorkspaceBase, WorkspaceIndex,
    WorkspaceIndexLimits, WorkspaceIndexPreparation, WorkspaceIndexWarning, WorkspaceRevision,
    WorkspaceSourcePolicy, capture_changes, capture_changes_with_languages,
    capture_changes_with_languages_cancellable, capture_selected_paths_cancellable,
    capture_visible_file_states_retaining_with_languages_cancellable,
    capture_visible_keys_with_languages_cancellable, checkpoint_after, declaration_identity,
    relative_path, source_line_matches, symbol_matches, text_line_matches, validate_project_owner,
};

/// Compile-time marker for index-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLayer;

#[cfg(test)]
#[path = "../tests/support/occurrences.rs"]
mod test_occurrences;

#[cfg(test)]
fn test_capture(text: &str) -> rift_core::FileKey {
    let file = tempfile::NamedTempFile::new().expect("fixture file");
    std::fs::write(file.path(), text).expect("fixture bytes");
    rift_core::FileKey::captured(
        file.path(),
        rift_protocol::file_identity::FileIdentity::Stat(rift_core::FileStat::of(
            &file.as_file().metadata().expect("fixture stat"),
        )),
    )
}
