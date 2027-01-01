//! Pure domain vocabulary and correctness primitives for Rift.

pub mod acceptance;
mod capture;
mod configuration;
mod database_open_lock;
mod file_key;
mod identity;
mod limits;
mod name;
mod path;
mod semantic;
mod shell;
mod write_turn;

pub mod constants;
pub mod line;
pub mod package_records;
pub mod source_text;

pub use capture::{CapturedStream, STREAM_READ_BYTES, STREAM_TOTAL_BYTES_MAX};
pub use configuration::{
    LanguageFileSelection, LanguageFileSelections, SourceVisibility, TextFileInclusion,
    configuration_violation_error, is_absolute_program,
};
pub use database_open_lock::{database_open_lock_path, open_database_lock_file};
pub use file_key::{FileKey, FileState};
pub use identity::{
    CompositionId, CompositionRevision, IndexRevision, ProviderId, ProviderRevision,
    ProviderSymbolId, SourceResolverId, SourceRevision, SourceUnitId, TreeRevision, WorkspaceId,
    declaration_address, encode_path,
};
pub use limits::{BudgetExhausted, LoopBudget};
pub use name::is_canonical_ascii_name;
pub use path::{
    PathKind, PathViolation, ProjectPath, SourcePath, UnservedName, composed, decomposed,
    is_ignored_workspace_name, may_resolve, without_verbatim_prefix,
};
pub use rift_error::shown::{excerpt, visible};
#[cfg(unix)]
pub use rift_protocol::file_identity::UnixStatus;
pub use rift_protocol::file_identity::{FileIdentity, FileStat, GitBlobId};
pub use rift_protocol::identity::{Registry, ReleaseOrigin};
pub use rift_protocol::language::ShippedLanguage;
pub use rift_protocol::revision::Revision;
pub use semantic::{
    CONTRIBUTION_EVIDENCE_MAX, CONTRIBUTION_FACTS_MAX, CONTRIBUTION_NAMESPACE_BYTES_MAX,
    CONTRIBUTION_NAMESPACES_MAX, Contribution, ContributionBuilder, ContributionEdge,
    ContributionKey, ContributionOrigin, ContributionReference, ContributionViolation,
    DeclarationBinding, Documentation, DocumentationFormat, EdgeKind, EquivalenceEvidence,
    ExactKind, ExtensionKey, ExtensionValue, Extensions, Language, PackageIdentity,
    PortableSymbolFacts, ReferenceRole, SemanticReference, Signature, SourceApplicability,
    SourceKind, SourceLocation, SourceRange, SymbolKind, SymbolRecord, SymbolResolution,
    TypeBinding, fact_indices, is_portable_name,
};
pub use shell::{index_sync_command, is_command_word};
pub use write_turn::write_turn;

/// Iterates while charging one unit to a loop budget before each body execution.
///
/// Budget and iterator expressions are each evaluated once. `break`, `continue`,
/// and `return` retain normal `for`-loop behavior inside body.
#[macro_export]
macro_rules! bounded_for {
    ($pattern:pat_param in $iterator:expr, budget = $budget:expr, $body:block) => {{
        let mut __rift_budget = $budget;
        let __rift_iterator = $iterator;
        'rift_bounded: {
            for $pattern in __rift_iterator {
                if let Err(__rift_exhausted) = __rift_budget.consume() {
                    break 'rift_bounded ::core::result::Result::Err(__rift_exhausted);
                }
                $body
            }
            ::core::result::Result::Ok(())
        }
    }};
}
