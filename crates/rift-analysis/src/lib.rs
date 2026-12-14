//! Storage-independent source and semantic analysis for Rift.

#[cfg(feature = "collector")]
mod analyzer;
#[cfg(feature = "collector")]
pub use analyzer::module::build_paths;
#[cfg(feature = "archive")]
pub mod archive;
mod chunk;
pub mod documentation;
#[cfg(feature = "collector")]
mod edge;
mod enclosing;
#[cfg(feature = "collector")]
mod framework;
#[cfg(feature = "collector")]
mod glob;
mod input;
mod revision;
#[cfg(feature = "collector")]
mod selection;
#[cfg(feature = "collector")]
mod semantic;
#[cfg(feature = "collector")]
mod source;
#[cfg(feature = "collector")]
mod static_resolution;
mod traversal;

#[cfg(feature = "collector")]
pub use analyzer::{
    AnalyzedFile, PackageAnalysis, PackageAnalyzer, PackageLanguage, RustLspDeclaration,
    RustLspDeclarationAdmission, RustLspDeclarationFile, RustLspForeignDeclarationFile,
    RustLspForeignDeclarationRole, RustLspMacroAdmission, RustLspMacroConstantFile,
    RustLspMacroDefinition, RustLspMacroDependency, RustLspMacroFile, RustLspMacroItems,
    RustLspMacroReference, RustLspMacroReferenceEdges, RustLspMacroSite, RustLspOperatorDefinition,
    RustLspOperatorEdges, RustLspOperatorSite, RustLspTraitMethodFile, StubForm, edge_kind,
    public_qualified_names,
};
pub use chunk::{TextChunk, text_chunks};
#[cfg(feature = "collector")]
pub use edge::{EDGES_MAX, Edge, EdgeStore};
pub use enclosing::EnclosingDefinitions;
#[cfg(feature = "collector")]
pub use framework::{FrameworkContext, ResolvedFramework};
#[cfg(feature = "collector")]
pub use glob::{ForceIncludeReach, PathMatcher, PathVerdict};
pub use input::{
    ArchiveMemberKind, ExactPackageInput, ExactPackageLimits, PACKAGE_IMPORT_BYTES_MAX,
    PACKAGE_IMPORT_ENTRIES_MAX, PackageImportRoot, PackageImportRootOrigin, PackageSource,
};
#[cfg(feature = "collector")]
pub use input::{ModuleObservation, ModulePlacementInput, PackageDependency, RustTarget};
pub use revision::{
    ManifestError, analyzer_digest, analyzer_manifest_path, analyzer_revision,
    render_analyzer_manifest,
};
#[cfg(feature = "collector")]
pub use selection::{
    BUILD_OUTPUT_FOLDERS, DOCUMENTATION_EXCLUDED_FILES, DOCUMENTATION_EXCLUDED_FOLDERS,
    DocumentationSelection, PackageFileSelection, SelectedFiles, documentation_format,
};
#[cfg(feature = "collector")]
pub use semantic::{
    BuiltSemantics, PlacedDocument, PreparedProjectSemantics, PreparedSemantics, StaticUsage,
    StaticUse, WorkspaceSemantics,
};
#[cfg(feature = "collector")]
pub use source::{FileDigest, IndexedFile};
pub use traversal::{TraversalWalk, walk_traversal_capped, walk_traversal_capped_async};

#[cfg(feature = "collector")]
mod package_syntax;
#[cfg(feature = "collector")]
pub use package_syntax::{
    PackageSyntax, PackageSyntaxIdentity, PackageSyntaxSource, PackageSyntaxWork,
};

#[cfg(all(test, feature = "collector"))]
mod test_capture;
