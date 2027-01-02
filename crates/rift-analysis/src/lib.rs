//! Storage-independent source and semantic analysis for Rift.

#[cfg(feature = "collector")]
mod analyzer;
#[cfg(feature = "collector")]
pub use analyzer::module::{
    BuildPathRequest, build_paths, module_context_paths, python_module_by_place,
};
#[cfg(feature = "archive")]
pub mod archive;
mod chunk;
pub mod documentation;
mod enclosing;
#[cfg(feature = "collector")]
mod framework;
#[cfg(feature = "collector")]
mod glob;
mod input;
#[cfg(feature = "collector")]
mod resolution_budget;
#[cfg(feature = "collector")]
pub use resolution_budget::ResolutionBudget;
mod revision;
#[cfg(feature = "collector")]
mod selection;
#[cfg(feature = "collector")]
mod semantic;
#[cfg(feature = "collector")]
mod source;
#[cfg(feature = "collector")]
mod static_resolution;

#[cfg(feature = "collector")]
pub use analyzer::{
    AnalyzedFile, PackageAnalysis, PackageAnalyzer, PackageLanguage, StubForm,
    public_qualified_names,
};
pub use chunk::{TextChunk, text_chunks};
pub use enclosing::EnclosingDefinitions;
#[cfg(feature = "collector")]
pub use framework::{FrameworkContext, ResolvedFramework};
#[cfg(feature = "collector")]
pub use glob::{ForceIncludeReach, PathMatcher, PathVerdict};
pub use input::{
    ArchiveMemberKind, ExactPackageInput, ExactPackageLimits, PackageImportRoot,
    PackageImportRootOrigin, PackageSource,
};
#[cfg(feature = "collector")]
pub use input::{
    FolderNames, ModuleObservation, ModulePlacementInput, ModuleTree, OverlaidResolution,
    PackageDependency, RequestedSources, RustTarget,
};
pub use revision::{
    ManifestError, analyzer_manifest_path, analyzer_revision, render_analyzer_manifest,
};
#[cfg(feature = "collector")]
pub use selection::{
    BUILD_OUTPUT_FOLDERS, DOCUMENTATION_EXCLUDED_FILES, DOCUMENTATION_EXCLUDED_FOLDERS,
    DocumentationSelection, PackageFileSelection, SelectedFiles, documentation_format,
};
#[cfg(feature = "collector")]
pub use semantic::{
    BuiltSemantics, FileModuleUse, PlacedDocument, PreparedProjectSemantics, PreparedSemantics,
    StaticUsage, StaticUse, UseUnits, WorkspaceSemantics, in_project,
};
#[cfg(feature = "collector")]
pub use source::{
    FileKey, IndexedFile, StaticReplayArtifact, StaticReplayContext, StaticReplaySource,
};

#[cfg(feature = "collector")]
mod package_syntax;
#[cfg(feature = "collector")]
pub use package_syntax::{
    PackageSyntax, PackageSyntaxIdentity, PackageSyntaxSource, PackageSyntaxWork,
};

#[cfg(all(test, feature = "collector"))]
mod test_capture;

#[cfg(feature = "collector")]
pub use static_resolution::{
    edge_kind, python_distributions, rust_standard_definition, standard_library_of,
};
