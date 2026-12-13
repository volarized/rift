//! Syntax fact extraction.

mod angular;
mod codec;
mod contribution;
mod css;
mod document;
mod ecmascript;
mod embedded;
mod extract;
mod failure;
mod html;
mod javascript;
mod json;
mod jvm;
pub mod language;
mod markdown;
mod native;
mod parse;
mod parse_errors;
mod provider;
mod python;
pub mod registry;
mod rust;
mod static_analysis;
mod tailwind;
mod text;
mod toml;
mod typescript;
mod web_component;
mod yaml;

pub use angular::{AngularComponent, AngularTemplate, angular_components};
pub use codec::SYNTAX_FACTS_BYTES_MAX;
pub use contribution::{
    DocumentPlacement, LogicalDeclaration, PackageBindingSlots, PlacedAlias, RustReplacedScopes,
    SYNTAX_PROVIDER_ID, ScopedIdentityAnchors, SyntaxPublicationBuilder, source_unit,
    source_unit_for_path,
};
pub use css::CssSyntaxProvider;
pub use document::{
    ByteRange, EditShift, MacroInvocation, Mapped, PythonOverload, RustModulePath, Scope,
    ScopeRange, SyntaxDocument, SyntaxElement, SyntaxExportBinding, SyntaxExportKind, SyntaxFacts,
    SyntaxHolder, SyntaxMatch, SyntaxOrigin, SyntaxPlace, SyntaxSymbol,
};
pub use ecmascript::{
    CheckedInlineTypeImport, CheckedKeyofBound, CheckedPropertySelector, EcmaScriptDirective,
    EcmaScriptDocTag, EcmaScriptExtension, EcmaScriptKeyword, EcmaScriptLanguage,
    EcmaScriptNodeKind, EcmaScriptPackageCondition, EcmaScriptSymbolKind, EcmaScriptSyntheticKind,
    EcmaScriptToken, EcmaScriptWellKnownName, syntax_cache_path_mode,
};
pub use html::HtmlSyntaxProvider;
pub use javascript::JavaScriptSyntaxProvider;
pub use json::JsonSyntaxProvider;
pub use jvm::{JvmLanguage, JvmOccurrence, JvmOccurrenceKind, JvmOccurrences};
pub use language::{LanguageDefinition, ShippedLanguage, definitions};
pub use markdown::{
    MARKDOWN_INLINE_RANGES_MAX, MARKDOWN_PROGRESS_CALLBACKS_MAX, MarkdownBlockFact,
    MarkdownBlockKind, MarkdownBlockStructure, MarkdownFacts, MarkdownHeadingFact,
    MarkdownLinkFact, MarkdownLinkKind, MarkdownReferenceCandidate, MarkdownSyntaxProvider,
};
pub use provider::{SyntaxBound, SyntaxLimits, SyntaxProvider, SyntaxSource};
pub use python::{
    PythonBuiltin, PythonExtension, PythonKeyword, PythonModule, PythonName, PythonNodeKind,
    PythonSyntaxProvider,
};
pub use rust::{
    RustAttribute, RustGrammarSyntaxKind, RustKeyword, RustMacroName, RustQuery, RustQueryCapture,
    RustSourceModule, RustStandardDerive, RustStdName, RustSymbolKind, RustSyntaxProvider,
    RustToolNamespace,
};
pub use static_analysis::{
    HeritageEdge, PythonDeletion, PythonPosition, RustPreludeMacros, StaticAssignedCall,
    StaticAssignedObject, StaticBinding, StaticBindingKind, StaticBodyMember, StaticCall,
    StaticCallLookup, StaticCallMatch, StaticCallee, StaticCommonJsExport, StaticConditionalItem,
    StaticDeclaredReturn, StaticFacts, StaticFactsParts, StaticFunctionContext, StaticInherentImpl,
    StaticMember, StaticMemberAlias, StaticMemberCallback, StaticMemberCopy, StaticParameter,
    StaticPythonInitializer, StaticPythonInitializerField, StaticReexport, StaticReference,
    StaticRustFieldSite, StaticRustGenericReference, StaticRustMacroBarrier, StaticRustMacroCall,
    StaticRustMacroDefinition, StaticRustUse, StaticRustValueRead, StaticTypeUnionBranch,
};
pub use toml::TomlSyntaxProvider;
pub use typescript::{TypeScriptDialect, TypeScriptSyntaxProvider};
pub use web_component::{
    AngularSyntaxProvider, SvelteSyntaxProvider, VueSyntaxProvider, analyze_angular_included,
    append_angular_templates,
};
pub use yaml::YamlSyntaxProvider;

/// Compile-time marker for syntax-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxLayer;

mod restore;
pub use restore::{MarkdownFactsParts, SyntaxFactsParts, SyntaxNames};

pub use tailwind::{TailwindFacts, append_framework_symbols, tailwind_symbols};

pub use document::rust_macros::tokens;
