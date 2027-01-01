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
mod held_tree;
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
mod spelling;
mod static_analysis;
mod text;
mod toml;
mod typescript;
mod web_component;
mod work;
mod yaml;

pub use angular::{AngularComponent, AngularTemplate, angular_components};
pub use codec::SYNTAX_FACTS_BYTES_MAX;
pub use contribution::{
    DocumentPlacement, LogicalDeclaration, PlacedAlias, RustReplacedScopes, SYNTAX_PROVIDER_ID,
    ScopedIdentityAnchors, SyntaxPublicationBuilder, source_unit, source_unit_for_path,
};
pub use css::CssSyntaxProvider;
pub use document::{
    ByteRange, DeclarationEdit, EcmaScriptBodyEdit, EditShift, MacroInvocation, Mapped, ModuleEdit,
    PythonBodyEdit, PythonOverload, RustModulePath, Scope, ScopeRange, SyntaxAttributes,
    SyntaxDocument, SyntaxElement, SyntaxExportBinding, SyntaxExportKind, SyntaxFacts,
    SyntaxHolder, SyntaxMatch, SyntaxOrigin, SyntaxPlace, SyntaxPlaces, SyntaxSymbol,
};
pub use ecmascript::{
    CheckedInlineTypeImport, CheckedKeyofBound, CheckedPropertySelector, EcmaScriptDirective,
    EcmaScriptDocTag, EcmaScriptExtension, EcmaScriptKeyword, EcmaScriptModuleOption,
    EcmaScriptNodeKind, EcmaScriptObjectMember, EcmaScriptPackageCondition,
    EcmaScriptPredefinedType, EcmaScriptSymbolKind, EcmaScriptSyntheticKind, EcmaScriptToken,
    EcmaScriptWellKnownName, ecmascript_property_name, ecmascript_qualified_name,
    syntax_cache_path_mode,
};
pub use held_tree::HeldTree;
pub use html::HtmlSyntaxProvider;
pub use javascript::JavaScriptSyntaxProvider;
pub use json::JsonSyntaxProvider;
pub use jvm::{
    JvmLanguage, JvmOccurrence, JvmOccurrenceKind, JvmOccurrences, JvmPrimitive, JvmReceiver,
    JvmSourceRoot, java_infers, java_infers_kind,
};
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
    RustAttribute, RustGrammarSyntaxKind, RustIteratorMethod, RustKeyword, RustMacroName,
    RustOperator, RustPointerMethod, RustPrimitive, RustQuery, RustQueryCapture, RustSourceModule,
    RustStandardDerive, RustStandardMacro, RustStdName, RustSymbolKind, RustSyntaxProvider,
    RustToolNamespace,
};
pub use spelling::{
    RustRename, RustWords, leading_name, name_places, names_in, placed_names, plain_name,
    rust_macro_calls, rust_renames, rust_words,
};
pub use static_analysis::{
    HeritageEdge, JvmParameter, PythonBranch, PythonClassCheck, PythonDeletion, PythonOperation,
    PythonOperationKind, PythonPosition, PythonResult, PythonReturn, RustPreludeMacros,
    StaticAssignedCall, StaticAssignedObject, StaticBinding, StaticBindingKind, StaticBodyMember,
    StaticCall, StaticCallLookup, StaticCallMatch, StaticCallee, StaticCommonJsExport,
    StaticConditionalItem, StaticDeclaredReturn, StaticFacts, StaticFactsParts,
    StaticFunctionContext, StaticInherentImpl, StaticListKind, StaticMember, StaticMemberAlias,
    StaticMemberCallback, StaticMemberCopy, StaticParameter, StaticPythonInitializer,
    StaticPythonInitializerField, StaticReexport, StaticReference, StaticReturn,
    StaticRustFieldSite, StaticRustGenericReference, StaticRustMacroBarrier, StaticRustMacroCall,
    StaticRustMacroDefinition, StaticRustOperand, StaticRustOperator, StaticRustPatternBinding,
    StaticRustPatternSource, StaticRustPatternStep, StaticRustUse, StaticRustValueRead,
    StaticTypeUnionBranch, StaticValue, StaticValueKind,
};
pub use toml::TomlSyntaxProvider;
pub use typescript::{TypeScriptDialect, TypeScriptSyntaxProvider};
pub use web_component::{
    AngularSyntaxProvider, SvelteSyntaxProvider, VueSyntaxProvider, analyze_angular_included,
    append_angular_templates,
};
pub use work::{SyntaxProgress, with_syntax_work};
pub use yaml::YamlSyntaxProvider;

/// Compile-time marker for syntax-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxLayer;

mod restore;
pub use restore::{MarkdownFactsParts, SyntaxFactsParts, SyntaxNames};

pub use document::rust_macros::tokens;
