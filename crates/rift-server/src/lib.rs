//! Long-lived workspace application service.

mod callee;
mod change;
mod configuration;
mod dependency;
mod embedded;
mod engine;
mod engine_read;
mod file_lines;
mod history;
mod history_fill;
mod map;
#[cfg(test)]
mod overlay_comparison;
#[cfg(test)]
mod overlay_fixture;
mod package_manager;
mod process;
mod read;
mod recommendations;
mod search;
mod traversal;

pub use callee::{CalleeDeclaration, CalleePackage, CalleeRoots, PackageCallee};
pub use change::{
    CommitComparison, CommitPage, CommitPair, ComparedCheckout, ComparedReads, comparison_settings,
    local_change, pin_comparison, require_history, search_change,
};
pub use configuration::{
    CONFIGURATION_FILE_BYTES_MAX, ProjectOrigin, accept_root_document, configuration_file,
    home_relative, load_configuration, load_configuration_document, load_configuration_within,
    load_history_configuration, local_source_root, open_configuration_file, profile_roots,
    validate_configuration_file,
};
pub use dependency::{project_site_packages, require_runtime_version};
pub use embedded::serve_python_engine;
pub use engine::{EnginePool, EngineSlot, EngineWalkDeadline, LspProcessKey, PythonMemoryGuard};
pub use engine_read::{
    CallCorroboration, CallDestination, CallProvider, DocumentSources, EngineInventory,
    EngineInventoryAnswer, EngineInventoryFile, EngineInventoryScope, EngineInventorySelection,
    EngineReferences, GraphCalls, GraphReferences, PackageEdge, ReferenceSites,
    captured_graph_calls, captured_graph_references, graph_calls, graph_references, infers_types,
    installed_graph_calls, resolve_engine_references, uses_engine_references,
};
pub use history::{FillCounts, FillProgress, StoredHistory};
pub use history_fill::{
    AnalysisTurn, AnalyzedCommit, FillPlan, HistoryAnalysis, PendingCommit, UnversionedTag,
    release_version,
};
pub use read::{
    AddressEdges, AddressUses, AwaitedCommit, CandidateEdgeProjection, CapturedEdge, CapturedEdges,
    CommitPreparation, ComparisonInProgress, DependencyContextState, DependencyHolders,
    InventoryCoverage, LocalSymbolViewInput, LocalSymbolViews, NamedFacts, ProjectUse, ReadService,
    ReadServiceBuild, RetainedViewLimits, SourceFiles, SourceStateSelection, StagedSourceState,
    SymbolPresence, accept_page, accepted_limit, accepted_max_results, page_candidate_edges,
    source_refusal,
};

pub use recommendations::{LspRecommendation, LspRecommendationInputs, LspRecommendationStatus};
pub use rift_core::CapturedStream;
pub use rift_error::RiftError;
pub use rift_lsp::capabilities::PositionEncoding;
pub use search::{
    PatternBounds, PatternDeclaration, PatternMatches, SearchCandidateInput, SearchCandidateInputs,
    SearchCandidateItem, SearchCandidateMatches, SearchRows, StoreAnswer, accepted_pattern,
    matched_fields, search_page_limit,
};

/// Compile-time marker for server-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerLayer;

#[cfg(test)]
#[path = "../tests/internal_python_engine.rs"]
mod internal_python_engine;
