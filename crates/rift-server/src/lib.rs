//! Long-lived workspace application service.

mod alternatives;
mod callee;
mod change;
mod configuration;
mod dependency;
mod embedded;
mod engine;
mod engine_read;
mod history;
mod history_fill;
mod map;
mod package_manager;
mod process;
mod read;
mod recommendations;
mod search;
mod traversal;

pub use callee::{CalleeDeclaration, CalleePackage, CalleeRoots, PackageCallee};
pub use change::search_change;
pub use configuration::{
    CONFIGURATION_FILE_BYTES_MAX, ProjectOrigin, accept_root_document, configuration_file,
    home_relative, load_configuration, load_configuration_within, profile_roots,
};
pub use engine::{EnginePool, EngineSlot, EngineWalkDeadline, LspProcessKey};
pub use engine_read::{
    CallCorroboration, CallDestination, CallProvider, DocumentSources, EngineInventory,
    EngineInventoryAnswer, EngineInventoryFile, EngineInventorySelection, EngineReferences,
    GraphCalls, GraphReferences, PackageEdge, captured_graph_calls, captured_graph_references,
    graph_calls, graph_heritage_edges, graph_heritage_inventory, graph_references, graph_type_uses,
    installed_graph_calls, outgoing_reference_edges, resolve_engine_references,
    uses_engine_references,
};
pub use history::{FillCounts, FillProgress, StoredHistory};
pub use history_fill::{
    AnalyzedCommit, FillPlan, HistoryAnalysis, PendingCommit, RELEASE_TAGS_MAX, UnversionedTag,
    release_version,
};
pub use read::{
    DependencyContextState, InventoryCoverage, LocalSymbolViewInput, LocalSymbolViews, ReadService,
    ReadServiceBuild, RetainedViewLimits, SourceStateSelection, SymbolPresence, accept_page,
    accepted_limit, accepted_max_results, selected_source_syntax, wire_digest,
};
pub use recommendations::{
    LspRecommendation, LspRecommendationBatch, LspRecommendationInputs, LspRecommendationStatus,
};
pub use rift_core::CapturedStream;
pub use rift_error::RiftError;
pub use rift_lsp::capabilities::PositionEncoding;
pub use search::{
    PatternBounds, PatternDeclaration, SearchCandidateInput, SearchCandidateInputs,
    SearchCandidateItem, StoreAnswer, accepted_pattern, matched_fields, search_page_limit,
};

/// Compile-time marker for server-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerLayer;
