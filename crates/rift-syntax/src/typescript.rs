//! TypeScript and TSX syntax facts from the pinned tree-sitter-typescript
//! grammars.
//!
//! The crate ships two grammars: plain TypeScript, where an angle bracket
//! opens a type construct, and TSX, where it opens a JSX element. One
//! provider type serves both as dialects of the `typescript` language;
//! declaration rules live in [`crate::ecmascript`], shared with the
//! JavaScript provider.

use rift_protocol::language::ShippedLanguage;
use std::sync::OnceLock;

use rift_protocol::read::{Language, SyntaxKind};

use crate::document::SyntaxDocument;
use crate::ecmascript::{self, EcmaScriptKinds};
use crate::failure::RiftError;
use crate::provider::{SyntaxLimits, SyntaxProvider, SyntaxSource};

/// Which pinned tree-sitter-typescript grammar a provider instance reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeScriptDialect {
    /// Plain TypeScript: `ts` files.
    TypeScript,
    /// TSX: `tsx` files, where JSX changes how angle brackets parse.
    Tsx,
}

impl TypeScriptDialect {
    /// The provider instance the registry ships for this dialect.
    #[must_use]
    pub fn provider(self) -> TypeScriptSyntaxProvider {
        TypeScriptSyntaxProvider::new(self)
    }

    fn language(self) -> Language {
        match self {
            Self::TypeScript => ShippedLanguage::TypeScript,
            Self::Tsx => ShippedLanguage::TypeScriptTsx,
        }
        .language()
    }

    pub(crate) fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::TypeScript => tree_sitter_typescript::language_typescript(),
            Self::Tsx => tree_sitter_typescript::language_tsx(),
        }
    }

    /// Returns this dialect's process-wide resolved kind table, computing it
    /// once. The two grammars number their kinds independently, so each
    /// dialect resolves its own table.
    pub(crate) fn kinds(self) -> &'static EcmaScriptKinds {
        static TYPESCRIPT_KINDS: OnceLock<EcmaScriptKinds> = OnceLock::new();
        static TSX_KINDS: OnceLock<EcmaScriptKinds> = OnceLock::new();
        let cache = match self {
            Self::TypeScript => &TYPESCRIPT_KINDS,
            Self::Tsx => &TSX_KINDS,
        };
        cache.get_or_init(|| EcmaScriptKinds::resolve_typescript(&self.grammar()))
    }
}

/// Bounded Tree-sitter TypeScript fact provider, one instance per dialect.
#[derive(Debug, Clone)]
pub struct TypeScriptSyntaxProvider {
    dialect: TypeScriptDialect,
    language: Language,
}

impl TypeScriptSyntaxProvider {
    /// Constructs the provider for one dialect.
    #[must_use]
    pub fn new(dialect: TypeScriptDialect) -> Self {
        Self {
            dialect,
            language: dialect.language(),
        }
    }

    /// Checks the written statement and target item of local export selectors using
    /// the same complete retained source that produced the candidates.
    ///
    /// # Errors
    /// Returns the registered syntax refusal if the source, query count or parse
    /// exceeds its accepted bounds.
    pub fn checked_local_export_selectors(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        candidates: &[(&crate::SyntaxExportBinding, &crate::SyntaxSymbol)],
    ) -> Result<std::collections::BTreeSet<crate::ByteRange>, RiftError> {
        ecmascript::checked_local_export_selectors(
            &self.dialect.grammar(),
            source,
            limits,
            candidates,
        )
    }

    /// Checks written relative import qualifiers in TypeScript type declarations.
    ///
    /// # Errors
    /// Returns the registered syntax refusal if the source, candidate count or parse
    /// exceeds its accepted bounds.
    pub fn checked_inline_import_types(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<Vec<crate::CheckedInlineTypeImport>, RiftError> {
        ecmascript::checked_inline_import_types(&self.dialect.grammar(), source, limits)
    }

    /// Checks written property selectors in TypeScript declaration types.
    ///
    /// # Errors
    /// Returns a syntax refusal when the source is outside the accepted bounds or
    /// the parser cannot read it.
    pub fn checked_property_selectors(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<Vec<crate::CheckedPropertySelector>, RiftError> {
        ecmascript::checked_property_selectors(&self.dialect.grammar(), source, limits)
    }

    /// Returns the written members selected across every field of a closed object type.
    ///
    /// # Errors
    ///
    /// Refuses source beyond the syntax limits or an unavailable parse.
    pub fn closed_keyof_members(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        owner: crate::ByteRange,
        member: &str,
    ) -> Result<Option<Vec<crate::ByteRange>>, RiftError> {
        ecmascript::closed_keyof_members(&self.dialect.grammar(), source, limits, owner, member)
    }

    /// Checks captured property ranges against conditional type positions in their aliases.
    ///
    /// Candidates carry the written alias range and the retained member, body and holder
    /// ranges. The result contains the member ranges that match the checked source.
    ///
    /// # Errors
    /// Returns the registered syntax refusal if source or candidate count exceeds its
    /// bounds or the parser cannot read the source.
    pub fn checked_conditional_type_members(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        candidates: &[(crate::ByteRange, crate::StaticBodyMember)],
    ) -> Result<std::collections::BTreeSet<crate::ByteRange>, RiftError> {
        ecmascript::checked_conditional_type_members(
            &self.dialect.grammar(),
            source,
            limits,
            candidates,
        )
    }
}

impl TypeScriptSyntaxProvider {
    /// Analyzes `source`, parsed whole or through the tree `held` keeps.
    fn analyze_with(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        held: Option<&mut crate::HeldTree>,
    ) -> Result<SyntaxDocument, RiftError> {
        ecmascript::analyze(
            &self.language,
            &self.dialect.grammar(),
            self.dialect.kinds(),
            limits,
            source,
            held,
        )
    }
}

impl SyntaxProvider for TypeScriptSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }

    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        self.analyze_with(source, limits, None)
    }

    fn analyze_held(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        held: &mut crate::HeldTree,
    ) -> Result<SyntaxDocument, RiftError> {
        self.analyze_with(source, limits, Some(held))
    }

    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        ecmascript::syntax_element_kinds(kind)
    }
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_protocol::read::SymbolKind;

    use super::*;

    fn path() -> ProjectPath {
        ProjectPath::new("src/app.ts").expect("valid fixture path")
    }

    fn analyze(text: &str) -> SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::analyze").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        analyze_with_key(text, &fixture_file_key_1)
    }

    fn analyze_with_key(text: &str, key: &rift_core::FileKey) -> SyntaxDocument {
        TypeScriptDialect::TypeScript
            .provider()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(key),
                },
                SyntaxLimits::default(),
            )
            .expect("TypeScript fixture must parse")
    }

    #[test]
    fn declaration_file_path_modes_match_provider_facts() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::declaration_file_path_modes_match_provider_facts"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let provider = TypeScriptDialect::TypeScript.provider();
        let alias = "type Public = import('./contract.js').Shape & { readonly width: number };";
        let text = format!(
            "export {alias}\nexport declare function read(value: Public): Public;\nexport type Broken = ;\n"
        );
        for (file, mode) in [
            ("src/types.ts", 0),
            ("src/types.d.ts", 1),
            ("src/types.d.mts", 2),
            ("src/types.d.cts", 2),
        ] {
            let path = ProjectPath::new(file).expect("valid fixture path");
            assert_eq!(
                crate::syntax_cache_path_mode(provider.language(), &path),
                mode
            );
            assert_eq!(
                crate::syntax_cache_path_mode(
                    crate::JavaScriptSyntaxProvider::default().language(),
                    &path
                ),
                0
            );
            let document = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &text,
                        identity: Some(&fixture_file_key_1),
                    },
                    SyntaxLimits::DEFAULT,
                )
                .expect("TypeScript document");
            assert!(document.has_errors());
            let symbols = document.symbols();
            let declaration = symbols
                .iter()
                .find(|symbol| symbol.name == "Public")
                .expect("alias");
            let range = declaration.item_range;
            let spelling = &text[usize::try_from(range.start).expect("alias start")
                ..usize::try_from(range.end).expect("alias end")];
            assert_eq!(spelling, alias, "{file}");
            assert_eq!(
                symbols
                    .iter()
                    .any(|symbol| symbol.qualified_name == "read.value"),
                mode == 1,
                "{file}"
            );
        }
    }

    #[test]
    fn test_providers_declare_language_and_dialect() {
        let typescript = TypeScriptDialect::TypeScript.provider();
        assert_eq!(typescript.language().name, "typescript");
        assert_eq!(typescript.language().dialect, None);

        let tsx = TypeScriptDialect::Tsx.provider();
        assert_eq!(tsx.language().name, "typescript");
        assert_eq!(tsx.language().dialect.as_deref(), Some("tsx"));
    }

    #[test]
    fn test_document_kind_words_cover_every_typescript_declaration_kind() {
        let text = "interface Route { path: string }\nenum Mode { Fast }\ntype Alias = Route;\nnamespace Registry {}\ndeclare function ambient(): void;\nfunction plain(): void {}\nclass Widget { open(): void {} }\nconst limit = 1;\n";
        let document = analyze(text);
        let kinds = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                ("Route", "interface"),
                ("path", "property"),
                ("Mode", "enum"),
                ("Fast", "enum_member"),
                ("Alias", "type_alias"),
                ("Registry", "namespace"),
                ("ambient", "function"),
                ("plain", "function"),
                ("Widget", "class"),
                ("open", "method"),
                ("limit", "variable"),
            ]
        );
        assert!(!document.has_errors());
    }

    /// Method and property signatures declare inside an interface or a class
    /// body, qualified by it, and a bodyless callable renders its own text as
    /// its signature. Runtime annotations do not introduce local declarations.
    #[test]
    fn test_member_signatures_declare_inside_interface_and_class_bodies() {
        let text = "interface Array<T> {\n  length: number;\n  \
                    map<U>(callbackfn: (value: T) => U): U[];\n  \
                    reduce(callbackfn: (a: T, b: T) => T): T;\n  \
                    reduce<U>(callbackfn: (a: U, b: T) => U, initial: U): U;\n}\n\
                    declare class Reader {\n  read(size?: number): string;\n}\n\
                    declare function readFile(path: string): string;\n\
                    declare function readFile(path: string, encoding: null): Uint8Array;\n\
                    function open(options: { flags: string; mode(): number }): void {}\n";
        let document = analyze(text);
        assert!(!document.has_errors());
        assert_callable_type_parameter_rows(document.symbols());
        let symbols = document
            .symbols()
            .iter()
            .filter(|symbol| {
                !symbol.is_ecmascript_overload_parameter()
                    && !symbol.is_typescript_callable_type_parameter()
            })
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.kind,
                    symbol
                        .signatures
                        .first()
                        .map(|signature| signature.display.as_str()),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            symbols,
            [
                ("Array", "interface", None),
                ("Array.T", "typescript_type_parameter", None),
                ("Array.length", "property", None),
                (
                    "Array.map",
                    "method",
                    Some("map<U>(callbackfn: (value: T) => U): U[]")
                ),
                ("Array.map.U", "typescript_method_type_parameter", None),
                ("Array.map.callbackfn", "value_parameter", None),
                (
                    "Array.reduce",
                    "method",
                    Some("reduce(callbackfn: (a: T, b: T) => T): T")
                ),
                (
                    "Array.reduce",
                    "method",
                    Some("reduce<U>(callbackfn: (a: U, b: T) => U, initial: U): U")
                ),
                ("Reader", "class", None),
                ("Reader.read", "method", Some("read(size?: number): string")),
                ("Reader.read.size", "value_parameter", None),
                (
                    "readFile",
                    "function",
                    Some("function readFile(path: string): string")
                ),
                (
                    "readFile",
                    "function",
                    Some("function readFile(path: string, encoding: null): Uint8Array")
                ),
                (
                    "open",
                    "function",
                    Some("function open(options: { flags: string; mode(): number }): void")
                ),
                ("open.options", "value_parameter", None),
                ("open.$type-literal.flags", "property", None),
                ("open.$type-literal.mode", "method", Some("mode(): number")),
            ]
        );
        let options = document
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == "open.options")
            .expect("ordinary value parameter");
        assert_eq!(options.kinds, [SymbolKind::Value, SymbolKind::Parameter]);
        let name =
            u64::try_from(text.find("options:").expect("physical parameter")).expect("offset");
        assert_eq!(
            options.item_range,
            crate::ByteRange {
                start: name,
                end: name + 7
            }
        );
        assert_eq!(options.name_range, Some(options.item_range));
    }

    fn assert_callable_type_parameter_rows(symbols: &[crate::SyntaxSymbol]) {
        let names = symbols
            .iter()
            .filter(|symbol| symbol.is_typescript_callable_type_parameter())
            .map(|symbol| {
                assert!(symbol.signatures.is_empty());
                symbol.qualified_name.as_str()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "Array.map.$signature#0.value",
                "Array.reduce.$signature#0.a",
                "Array.reduce.$signature#0.b",
                "Array.reduce.$signature#1.a",
                "Array.reduce.$signature#1.b",
            ]
        );
    }

    #[test]
    fn test_namespace_bodies_nest_declarations_under_the_namespace_name() {
        let text = "namespace Registry {\n  export function lookup(): void {}\n  export const limit = 1;\n}\n";
        let document = analyze(text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.container.as_deref(),
                    symbol.kinds.contains(&SymbolKind::Public),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                ("Registry", None, false),
                ("Registry.lookup", Some("Registry"), true),
                ("Registry.limit", Some("Registry"), true),
            ]
        );
    }

    /// The `visibility` field carries only an authored
    /// `accessibility_modifier`; a method without one stays `None`, and
    /// `export` never spells visibility.
    #[test]
    fn test_method_visibility_is_the_authored_accessibility_modifier() {
        let text = "export class Widget {\n  private hidden(): void {}\n  protected shared(): void {}\n  public open(): void {}\n  plain(): void {}\n}\n";
        let document = analyze(text);
        let spellings = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.visibility.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            spellings,
            [
                ("Widget", None),
                ("hidden", Some("private")),
                ("shared", Some("protected")),
                ("open", Some("public")),
                ("plain", None),
            ]
        );
    }

    #[test]
    fn test_document_kinds_render_kind_categories_and_exported_public() {
        let text = "export interface Route { path: string }\nexport enum Mode { Fast }\nexport type Alias = Route;\nexport namespace Registry {}\ninterface Hidden {}\n";
        let document = analyze(text);
        let kinds = document
            .symbols()
            .iter()
            .map(|symbol| symbol.kinds.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                vec![SymbolKind::Type, SymbolKind::Public],
                vec![SymbolKind::Value],
                vec![SymbolKind::Type, SymbolKind::Public],
                vec![SymbolKind::Variant],
                vec![SymbolKind::Type, SymbolKind::Alias, SymbolKind::Public],
                vec![SymbolKind::Namespace, SymbolKind::Public],
                vec![SymbolKind::Type],
            ]
        );
    }

    /// The TypeScript grammars share the export rules: a type-only clause
    /// and a plain clause mark the interface, alias, and enum they name.
    #[test]
    fn test_an_export_clause_marks_typescript_declarations() {
        let text = "interface Route { path: string }\ntype Alias = Route;\nenum Mode { Fast }\ninterface Hidden {}\nexport type { Route };\nexport { Alias, Mode };\n";
        let document = analyze(text);
        let facts = document
            .symbols()
            .iter()
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.kinds.contains(&SymbolKind::Public),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            facts,
            [
                ("Route", true),
                ("Route.path", false),
                ("Alias", true),
                ("Mode", true),
                ("Mode.Fast", false),
                ("Hidden", false),
            ]
        );
    }

    /// `export = X` marks the module-scope declaration `X`, and an object
    /// literal behind it the declarations its properties name; `export as
    /// namespace` exports nothing by name.
    #[test]
    fn test_an_export_assignment_marks_the_declaration_it_names() {
        let public = |text: &str| {
            analyze(text)
                .symbols()
                .iter()
                .map(|symbol| {
                    (
                        symbol.qualified_name.clone(),
                        symbol.kinds.contains(&SymbolKind::Public),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            public(
                "class Runner {\n  run(): void {}\n}\nfunction helper(): void {}\nexport = Runner;\n"
            ),
            [
                ("Runner".to_owned(), true),
                ("Runner.run".to_owned(), false),
                ("helper".to_owned(), false),
            ]
        );
        assert_eq!(
            public("function parse(): void {}\nfunction hidden(): void {}\nexport = { parse };\n"),
            [
                ("parse".to_owned(), true),
                ("hidden".to_owned(), false),
                ("default".to_owned(), true),
                ("default.parse".to_owned(), true)
            ]
        );
        assert_eq!(
            public("function helper(): void {}\nexport as namespace helper;\n"),
            [("helper".to_owned(), false)]
        );
    }

    /// Body ranges span the interface, enum, namespace, and class bodies,
    /// the type alias value, and stay absent on bodyless signatures and
    /// ambient declarations.
    #[test]
    fn test_body_range_present_exactly_where_the_syntax_element_declares_one() {
        let text = "interface Route { path: string }\nenum Mode { Fast }\ntype Alias = Route;\nnamespace Registry { export const limit = 1; }\ndeclare function ambient(): void;\ndeclare const bare: number;\nclass Widget { open(): void {} }\n";
        let document = analyze(text);
        let spans = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.body_range.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            [
                ("Route", true),
                ("path", false),
                ("Mode", true),
                ("Fast", false),
                ("Alias", true),
                ("Registry", true),
                ("limit", true),
                ("ambient", false),
                ("bare", false),
                ("Widget", true),
                ("open", true),
            ]
        );
        let alias = &document.symbols()[4];
        let value = alias.body_range.expect("the alias holds a value");
        let start = usize::try_from(value.start).expect("fixture span fits usize");
        let end = usize::try_from(value.end).expect("fixture span fits usize");
        assert_eq!(&text[start..end], "Route");
    }

    /// The tsx dialect extracts the same declaration vocabulary as plain
    /// typescript, JSX values included.
    #[test]
    fn test_tsx_documents_extract_the_typescript_declaration_kinds() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_tsx_documents_extract_the_typescript_declaration_kinds"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "export interface BannerProps { label: string }\nconst render = <T,>(value: T) => <div>{value}</div>;\nexport class Banner {\n  private draw(): void {}\n}\n";
        let tsx_path = ProjectPath::new("src/Banner.tsx").expect("valid fixture path");
        let document = TypeScriptDialect::Tsx
            .provider()
            .analyze(
                SyntaxSource {
                    path: &tsx_path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("TSX fixture must parse");
        assert!(!document.has_errors());
        let facts = document
            .symbols()
            .iter()
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.kind,
                    symbol.kinds.contains(&SymbolKind::Public),
                    symbol.visibility.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            facts,
            [
                ("BannerProps", "interface", true, None),
                ("BannerProps.label", "property", false, None),
                ("render", "variable", false, None),
                (
                    "render.value",
                    crate::EcmaScriptSyntheticKind::Parameter.as_str(),
                    false,
                    None
                ),
                ("Banner", "class", true, None),
                ("Banner.draw", "method", false, Some("private")),
            ]
        );
    }

    /// The dialect split is real: TSX bytes parse clean through the `tsx`
    /// dialect and break through plain `typescript`, where an angle bracket
    /// opens a type construct.
    #[test]
    fn test_tsx_bytes_split_the_dialects() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::test_tsx_bytes_split_the_dialects").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "const render = <T,>(value: T) => <div>{value}</div>;\nexport function App(): unknown {\n  return <main>{render(\"beacon\")}</main>;\n}\n";
        let tsx_path = ProjectPath::new("src/App.tsx").expect("valid fixture path");
        let through_tsx = TypeScriptDialect::Tsx
            .provider()
            .analyze(
                SyntaxSource {
                    path: &tsx_path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("TSX fixture must parse through the tsx dialect");
        assert!(!through_tsx.has_errors());
        assert_eq!(through_tsx.language().dialect.as_deref(), Some("tsx"));
        assert!(
            through_tsx
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "App"),
            "the component declaration must extract through the tsx dialect"
        );

        let through_typescript = TypeScriptDialect::TypeScript
            .provider()
            .analyze(
                SyntaxSource {
                    path: &tsx_path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the parse itself completes; the tree carries the errors");
        assert!(
            through_typescript.has_errors(),
            "the same bytes must break through plain typescript"
        );
    }

    #[test]
    fn test_provider_reports_malformed_tree_without_dropping_facts() {
        let document = analyze("interface Broken {\n");
        assert!(document.has_errors());
        assert!(!document.syntax_elements().is_empty());
    }

    #[test]
    fn test_provider_enforces_source_syntax_element_and_depth_limits() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_provider_enforces_source_syntax_element_and_depth_limits"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let bounded = |limits: SyntaxLimits, text: &str| {
            TypeScriptSyntaxProvider::new(TypeScriptDialect::TypeScript).analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                limits,
            )
        };
        let source_error = bounded(
            SyntaxLimits::new(3, 10, 10).expect("positive limits"),
            "let x = 1;",
        )
        .expect_err("source bound");
        assert_eq!(
            source_error.slug(),
            rift_error::errors::syntax::source_too_large::SLUG
        );

        let syntax_element_error = bounded(
            SyntaxLimits::new(100, 1, 10).expect("positive limits"),
            "let x = 1;",
        )
        .expect_err("syntax element bound");
        assert_eq!(
            syntax_element_error.slug(),
            rift_error::errors::syntax::too_many_syntax_elements::SLUG
        );

        let depth_error = bounded(
            SyntaxLimits::new(100, 50, 1).expect("positive limits"),
            "function f() { if (x) { y(); } }",
        )
        .expect_err("depth bound");
        assert_eq!(
            depth_error.slug(),
            rift_error::errors::syntax::too_deep::SLUG
        );
    }

    #[test]
    fn test_empty_source_parses_with_no_symbols() {
        let document = analyze("");
        assert!(document.symbols().is_empty());
        assert!(!document.has_errors());
    }

    /// A long interface name retains its declaration alongside the following type alias.
    #[test]
    fn test_a_long_declaration_retains_its_symbol() {
        let name = "i".repeat(8_192 + 1);
        let text = format!("interface {name} {{}}\ntype Kept = string;\n");
        let document = analyze(&text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, [name.as_str(), "Kept"]);
        assert_eq!(document.left_out_declaration_count(), 0);
    }

    /// A member signature carries the `JSDoc` written above it inside the
    /// interface or class body: the block becomes its documentation and
    /// joins its span, while its signature stays the member's own text.
    #[test]
    fn test_member_signatures_carry_the_jsdoc_above_them() {
        let text = "/** A list. */\nexport interface Array<T> {\n  length: number;\n  \
                    /** Maps each value. */\n  map<U>(callbackfn: (value: T) => U): U[];\n}\n\
                    declare class Reader {\n  /**\n   * Reads bytes.\n   */\n  \
                    read(size?: number): string;\n}\n";
        let document = analyze(text);
        assert!(!document.has_errors());
        let symbol = |qualified_name: &str| {
            document
                .symbols()
                .iter()
                .find(|symbol| symbol.qualified_name == qualified_name)
                .unwrap_or_else(|| panic!("fixture declares {qualified_name}"))
        };
        let documentation = |qualified_name: &str| {
            symbol(qualified_name)
                .documentation
                .first()
                .map(|documentation| documentation.text.clone())
        };
        let spanned = |range: crate::document::ByteRange| {
            let start = usize::try_from(range.start).expect("fixture span fits usize");
            let end = usize::try_from(range.end).expect("fixture span fits usize");
            &text[start..end]
        };

        assert_eq!(documentation("Array").as_deref(), Some("A list."));
        assert_eq!(documentation("Array.length"), None);
        assert_eq!(
            documentation("Array.map").as_deref(),
            Some("Maps each value.")
        );
        assert_eq!(
            documentation("Reader.read").as_deref(),
            Some("Reads bytes.")
        );

        let map = symbol("Array.map");
        assert!(
            spanned(map.range).starts_with("/** Maps each value. */\n  map<U>"),
            "the member's span covers its JSDoc: {:?}",
            spanned(map.range)
        );
        assert!(spanned(map.item_range).starts_with("map<U>"));
        assert_eq!(map.documentation_ranges.len(), 1);
        assert_eq!(
            map.signatures
                .first()
                .map(|signature| signature.display.as_str()),
            Some("map<U>(callbackfn: (value: T) => U): U[]"),
            "the JSDoc stays out of the signature"
        );
        assert_eq!(
            symbol("Reader.read")
                .signatures
                .first()
                .map(|signature| signature.display.as_str()),
            Some("read(size?: number): string")
        );
    }
    #[test]
    fn test_original_ambient_global_keeps_source_ranges_and_global_scope() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_original_ambient_global_keeps_source_ranges_and_global_scope"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = include_str!("../../rift-analysis/tests/fixtures/types-node-buffer.d.ts");
        let document = analyze_with_key(text, &fixture_file_key_1);
        assert!(!document.has_errors());
        assert_eq!(document.source_identity(), Some(&fixture_file_key_1));
        let declaration = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "isUtf8")
            .expect("original isUtf8 declaration remains");
        let statement = "function isUtf8(input: ArrayBuffer | NodeJS.TypedArray): boolean;";
        let start = text.find(statement).expect("original callable source");
        let end = start + statement.len();
        let documentation = text.find("/**").expect("original documentation");
        assert_eq!(
            declaration.item_range,
            crate::ByteRange {
                start: u64::try_from(start).expect("fixture offset fits"),
                end: u64::try_from(end).expect("fixture offset fits")
            }
        );
        assert_eq!(
            declaration.range,
            crate::ByteRange {
                start: u64::try_from(documentation).expect("fixture offset fits"),
                end: u64::try_from(end).expect("fixture offset fits")
            }
        );
        assert_eq!(text.get(start..end), Some(statement));
        assert_eq!(declaration.container.as_deref(), Some("\"node:buffer\""));
        assert!(
            document
                .syntax_elements()
                .iter()
                .any(|syntax_element| syntax_element.kind
                    == crate::EcmaScriptNodeKind::GlobalNamespace.as_str())
        );
        let globals = document
            .symbols()
            .iter()
            .filter(|symbol| {
                symbol.container.as_deref().is_some_and(|container| {
                    container == crate::EcmaScriptWellKnownName::Global.as_str()
                        || container
                            .strip_prefix(crate::EcmaScriptWellKnownName::Global.as_str())
                            .is_some_and(|tail| tail.starts_with('.'))
                })
            })
            .collect::<Vec<_>>();
        assert!(!globals.is_empty());
        for symbol in globals {
            assert!(!symbol.qualified_name.starts_with("\"node:buffer\"."));
            let start = usize::try_from(symbol.range.start).expect("source range fits");
            let end = usize::try_from(symbol.range.end).expect("source range fits");
            assert!(text.get(start..end).is_some());
        }
    }

    #[test]
    fn test_ambient_global_keeps_malformed_declarations_and_blocks_unknown() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_ambient_global_keeps_malformed_declarations_and_blocks_unknown"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for text in [
            "declare module \"node:buffer\" { global { interface Broken { field: } } }",
            "declare module \"node:buffer\" { global { function broken(: void; } }",
            "declare module \"node:buffer\" { global { interface Broken {}",
            "declare module \"node:buffer\" { function broken(: void; global { interface Valid {} } }",
        ] {
            let document = analyze_with_key(text, &fixture_file_key_1);
            assert!(
                document.has_errors(),
                "malformed source remains unknown: {text}"
            );
            assert_eq!(document.source_identity(), Some(&fixture_file_key_1));
        }
    }

    #[test]
    fn test_global_scope_does_not_inherit_ambient_module_or_namespace() {
        let text = "declare module \"node:buffer\" { global { interface Buffer {} }\n function local(): void; } declare global { interface Window {} } namespace outer { namespace inner { interface Member {} } }";
        let document = analyze(text);
        assert!(!document.has_errors());
        for (name, container) in [
            ("Buffer", "global"),
            ("Window", "global"),
            ("local", "\"node:buffer\""),
            ("Member", "outer.inner"),
        ] {
            let symbol = document
                .symbols()
                .iter()
                .find(|symbol| symbol.name == name)
                .expect("original declaration");
            assert_eq!(symbol.container.as_deref(), Some(container), "{name}");
        }
    }
}
