//! In-memory indexing and retrieval.

mod capture;
mod change_set;
mod chunk;
mod compaction;
mod content_cache;
mod database;
mod database_thread;
mod documentation;
mod documentation_store;
mod held_trees;
mod language;
mod lexical;
mod located_syntax_element;
mod producer;
mod repository_content;
pub mod repository_generation;
pub(crate) mod repository_lexical;
mod semantic;
mod source_bytes;
mod syntax_memory;
mod trigram_store;

mod edge;
mod file_progress;
mod revision;
mod workspace;
pub use workspace::WorkspaceSymbolView;

pub use capture::{LastCapture, closed_folder};
#[cfg(any(test, feature = "fixtures"))]
pub use capture::{ReadHook, on_capture_read, on_catalog_read};
pub use change_set::{ChangeSet, FileKey, FileRecord, PathChange, PathChanges, WorkspaceFileKeys};
pub use content_cache::{WorkspaceContentCache, WorkspaceWorkers, read_turn, with_read_turns};
pub use database::{
    DatabaseName, DatabasePool, DatabaseReadings, HeldConnection, LAYOUT_OBJECTS,
    WorkspaceDatabase, stale_layout_drops,
};
pub use edge::{
    AddressChoices, OccurrenceFlowEvidence, ProviderClaims, PublicationEnd, produces_calls,
};
pub use file_progress::{FileProgress, WriteStep};
pub use language::{EffectiveLanguage, WorkspaceLanguagePolicy};
pub use lexical::{
    LexicalChange, LexicalIndexLimits, LexicalMatch, LexicalRanking, LexicalSearchIndex,
    LexicalSource, LexicalStamp, PublishedIndex, RevisionScoped, is_connection_unavailable,
};
pub use located_syntax_element::{LocatedSyntax, SyntaxAddress, whole_range};
pub use producer::{
    ExtractionInput, FactExtractor, PublicationSyntax, accept_extracted_facts,
    accept_producer_facts,
};
pub use revision::{BuildSignals, HistoryFill, HistoryFillWait, RevisionPaths};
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
    EarlierTree, GraphLayer, IndexedFile, PreparationProgress, ReadableSymbol,
    SnapshotDocumentation, StoredNames, SymbolMatch, TextSourceFile, TreeCapture, WorkspaceBase,
    WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexPreparation, WorkspaceIndexWarning,
    WorkspacePathRules, WorkspaceRevision, WorkspaceSourcePolicy, capture_changes,
    capture_changes_with_languages, capture_changes_with_languages_cancellable,
    capture_selected_paths_cancellable,
    capture_visible_file_states_retaining_with_languages_cancellable,
    capture_visible_keys_with_languages_cancellable, composed_below, declaration_identity,
    relative_path, source_line_matches, symbol_matches, text_line_matches, validate_project_owner,
};
#[cfg(any(test, feature = "fixtures"))]
pub use workspace::{advance_capture_clock, objects_assembled, symbol_rows_read};

/// Compile-time marker for index-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLayer;

#[cfg(test)]
#[path = "../tests/support/occurrences.rs"]
mod test_occurrences;

#[cfg(test)]
#[path = "../../rift-analysis/src/test_capture/key.rs"]
mod fixture_key;
#[cfg(test)]
use fixture_key::captured_key as test_capture;
