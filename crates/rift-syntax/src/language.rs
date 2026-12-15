//! The languages this build ships: one closed identity, one definition list.
//!
//! A new language is one [`LanguageDefinition`] implementation and one entry
//! in [`definitions`]. The registry, the workspace walk, and the effective
//! language policy all derive from that list, so nothing else names a
//! language twice.

use rift_protocol::read::Language;
use strum::VariantArray;

use crate::javascript::JavaScriptSyntaxProvider;
use crate::json::JsonSyntaxProvider;
use crate::markdown::MarkdownSyntaxProvider;
use crate::provider::SyntaxProvider;
use crate::python::PythonSyntaxProvider;
use crate::rust::RustSyntaxProvider;
use crate::toml::TomlSyntaxProvider;
use crate::typescript::TypeScriptDialect;
use crate::yaml::YamlSyntaxProvider;

/// One language and dialect this build ships, closed at compile time.
///
/// The wire `Language` stays open, since configuration may name languages no
/// build ships; this enum closes over what the build itself serves, so a
/// match on it cannot silently miss a shipped language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, VariantArray)]
pub enum ShippedLanguage {
    /// Rust.
    Rust,
    /// JavaScript, JSX included under the one pinned grammar.
    JavaScript,
    /// Plain TypeScript, where an angle bracket opens a type construct.
    TypeScript,
    /// The TSX dialect of TypeScript, where an angle bracket opens JSX.
    TypeScriptTsx,
    /// Markdown.
    Markdown,
    /// JSON.
    Json,
    /// HTML elements, scripts, and styles.
    Html,
    /// Angular templates selected explicitly by their component context.
    HtmlAngular,
    /// CSS stylesheets.
    Css,
    /// Vue single-file components.
    Vue,
    /// Svelte components.
    Svelte,
    /// C implementation files and default headers.
    C,
    /// C++ implementation files and explicitly selected headers.
    Cpp,
    /// Cython sources, declarations, and includes.
    Cython,
    /// JSON with comments under an independent provider identity.
    Jsonc,
    /// YAML.
    Yaml,
    /// TOML.
    Toml,
    /// Python.
    Python,
    /// Java.
    Java,
    /// Kotlin sources.
    Kotlin,
    /// Kotlin scripts.
    KotlinScript,
}

impl ShippedLanguage {
    /// The closed identity of an exact wire language and dialect this build serves.
    #[must_use]
    pub fn from_language(language: &Language) -> Option<Self> {
        Self::from_parts(&language.name, language.dialect.as_deref())
    }

    /// The closed identity of borrowed wire language and dialect fields.
    #[must_use]
    pub fn from_parts(name: &str, dialect: Option<&str>) -> Option<Self> {
        Self::VARIANTS
            .iter()
            .copied()
            .find(|variant| variant.spelling() == (name, dialect))
    }

    /// The language identity shared by this variant's dialects.
    #[must_use]
    pub const fn without_dialect(self) -> Self {
        match self {
            Self::TypeScriptTsx => Self::TypeScript,
            Self::HtmlAngular => Self::Html,
            Self::KotlinScript => Self::Kotlin,
            language => language,
        }
    }

    /// The wire identity this variant spells.
    #[must_use]
    pub fn language(self) -> Language {
        let (name, dialect) = self.spelling();
        Language {
            name: name.to_owned(),
            dialect: dialect.map(str::to_owned),
        }
    }

    /// The shipped variant `language` spells, if this build ships it.
    #[must_use]
    pub fn of(language: &Language) -> Option<Self> {
        Self::VARIANTS.iter().copied().find(|variant| {
            let (name, dialect) = variant.spelling();
            language.name == name && language.dialect.as_deref() == dialect
        })
    }

    /// Whether the variant is a member of the ECMAScript family: JavaScript (JSX
    /// included), TypeScript, or TSX.
    #[must_use]
    pub const fn is_ecmascript(self) -> bool {
        matches!(
            self,
            Self::JavaScript | Self::TypeScript | Self::TypeScriptTsx
        )
    }

    /// Whether the variant is TypeScript in either dialect.
    #[must_use]
    pub const fn is_typescript(self) -> bool {
        matches!(self, Self::TypeScript | Self::TypeScriptTsx)
    }

    /// The language name this variant spells on the wire, without its dialect.
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.spelling().0
    }

    /// The language name and dialect this variant spells on the wire.
    #[must_use]
    pub const fn spelling(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Rust => ("rust", None),
            Self::JavaScript => ("javascript", None),
            Self::TypeScript => ("typescript", None),
            Self::TypeScriptTsx => ("typescript", Some("tsx")),
            Self::Markdown => ("markdown", None),
            Self::Json => ("json", None),
            Self::Yaml => ("yaml", None),
            Self::Toml => ("toml", None),
            Self::Python => ("python", None),
            Self::Java => ("java", None),
            Self::Kotlin => ("kotlin", None),
            Self::KotlinScript => ("kotlin", Some("kts")),
            Self::Html => ("html", None),
            Self::HtmlAngular => ("html", Some("angular")),
            Self::Css => ("css", None),
            Self::Vue => ("vue", None),
            Self::Svelte => ("svelte", None),
            Self::C => ("c", None),
            Self::Cpp => ("cpp", None),
            Self::Cython => ("cython", None),
            Self::Jsonc => ("jsonc", None),
        }
    }

    /// This build's definition for the language.
    ///
    /// # Panics
    ///
    /// Panics when the definition list carries no entry for the variant: a
    /// programmer error in [`definitions`], pinned by the registry's
    /// assembly and this module's own completeness test.
    #[must_use]
    pub fn definition(self) -> &'static dyn LanguageDefinition {
        definitions()
            .iter()
            .copied()
            .find(|definition| definition.shipped() == self)
            .unwrap_or_else(|| {
                unreachable!("every shipped language has one definition: variant={self:?}")
            })
    }
}

/// One shipped language's build contract: its identity, the file extensions
/// it claims, and the syntax tier parsing them.
pub trait LanguageDefinition: std::fmt::Debug + Send + Sync {
    /// The closed identity this definition serves.
    fn shipped(&self) -> ShippedLanguage;

    /// File extensions this language claims, without their leading dot.
    /// Extensions are unique across [`definitions`]: the workspace walk
    /// includes a file as source exactly when some definition claims its
    /// extension, and a workspace replaces the derived patterns per language
    /// with `[languages.<identity>] include`.
    fn extensions(&self) -> &'static [&'static str];

    /// Whether this definition claims the extension, ignoring ASCII case.
    fn matches_extension(&self, extension: &str) -> bool {
        self.extensions()
            .iter()
            .any(|claimed| claimed.eq_ignore_ascii_case(extension))
    }

    /// The syntax provider parsing this language's sources; each analysis
    /// receives the bounds it parses under.
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider>;
}

/// Every definition this build ships, in registration order: the one list a
/// new language joins.
#[must_use]
pub fn definitions() -> &'static [&'static dyn LanguageDefinition] {
    &[
        &RustDefinition,
        &JavaScriptDefinition,
        &TypeScriptDefinition,
        &TypeScriptTsxDefinition,
        &MarkdownDefinition,
        &JsonDefinition,
        &YamlDefinition,
        &TomlDefinition,
        &PythonDefinition,
        &crate::jvm::JvmLanguage::Java,
        &crate::jvm::JvmLanguage::Kotlin,
        &crate::jvm::KotlinScriptDefinition,
        &HtmlDefinition,
        &AngularDefinition,
        &CssDefinition,
        &VueDefinition,
        &SvelteDefinition,
        &CDefinition,
        &CppDefinition,
        &CythonDefinition,
        &JsoncDefinition,
    ]
}

/// Rust: `rs` files under the pinned tree-sitter-rust grammar.
#[derive(Debug)]
struct RustDefinition;

impl LanguageDefinition for RustDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Rust
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(RustSyntaxProvider::default())
    }
}

/// JavaScript: `js` and `jsx` files, and the `mjs` and `cjs` module builds a
/// package ships beside them; the pinned grammar parses JSX, so `jsx` needs no
/// dialect of its own.
#[derive(Debug)]
struct JavaScriptDefinition;

impl LanguageDefinition for JavaScriptDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::JavaScript
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["js", "jsx", "mjs", "cjs"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(JavaScriptSyntaxProvider::default())
    }
}

/// Plain TypeScript: `ts` files, and the `mts` and `cts` files that declare
/// or build those modules (`index.d.mts` beside `index.mjs`).
#[derive(Debug)]
struct TypeScriptDefinition;

impl LanguageDefinition for TypeScriptDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::TypeScript
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ts", "mts", "cts"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(TypeScriptDialect::TypeScript.provider())
    }
}

/// The TSX dialect: `tsx` files.
#[derive(Debug)]
struct TypeScriptTsxDefinition;

impl LanguageDefinition for TypeScriptTsxDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::TypeScriptTsx
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["tsx"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(TypeScriptDialect::Tsx.provider())
    }
}

/// Markdown: `md` files.
#[derive(Debug)]
struct MarkdownDefinition;

impl LanguageDefinition for MarkdownDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Markdown
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["md", "markdown", "mdx"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(MarkdownSyntaxProvider::default())
    }
}

/// JSON: `json` files.
#[derive(Debug)]
struct JsonDefinition;

impl LanguageDefinition for JsonDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Json
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["json"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(JsonSyntaxProvider::default())
    }
}

/// YAML: both spellings of the extension under one provider.
#[derive(Debug)]
struct YamlDefinition;

impl LanguageDefinition for YamlDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Yaml
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["yaml", "yml"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(YamlSyntaxProvider::default())
    }
}

/// TOML: `toml` files.
#[derive(Debug)]
struct TomlDefinition;

impl LanguageDefinition for TomlDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Toml
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["toml"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(TomlSyntaxProvider::default())
    }
}

/// Python: `py` sources and `pyi` stubs under one grammar.
#[derive(Debug)]
struct PythonDefinition;

impl LanguageDefinition for PythonDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Python
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["py", "pyi"]
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(PythonSyntaxProvider::default())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_variant_reads_back_from_its_wire_identity() {
        for variant in ShippedLanguage::VARIANTS {
            assert_eq!(ShippedLanguage::of(&variant.language()), Some(*variant));
        }
        let unshipped = Language {
            name: "typescript".to_owned(),
            dialect: Some("angular".to_owned()),
        };
        assert_eq!(ShippedLanguage::of(&unshipped), None);
        assert!(ShippedLanguage::TypeScriptTsx.is_ecmascript());
        assert!(!ShippedLanguage::Python.is_ecmascript());
    }

    #[test]
    fn test_definitions_cover_every_shipped_language_exactly_once() {
        let listed: Vec<ShippedLanguage> = definitions()
            .iter()
            .map(|definition| definition.shipped())
            .collect();
        let distinct: BTreeSet<ShippedLanguage> = listed.iter().copied().collect();
        assert_eq!(
            listed.len(),
            distinct.len(),
            "no shipped language appears twice in the definition list"
        );
        assert_eq!(
            distinct,
            ShippedLanguage::VARIANTS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            "the definition list names every shipped language"
        );
    }

    #[test]
    fn test_definition_answers_each_variant_with_its_own_entry() {
        for variant in ShippedLanguage::VARIANTS {
            assert_eq!(variant.definition().shipped(), *variant);
            assert_eq!(
                ShippedLanguage::from_language(&variant.language()),
                Some(*variant)
            );
            assert_eq!(
                ShippedLanguage::from_parts(variant.spelling().0, None),
                Some(variant.without_dialect())
            );
        }
    }

    #[test]
    fn test_extensions_are_distinct_across_definitions() {
        let mut seen = BTreeSet::new();
        for definition in definitions() {
            for extension in definition.extensions() {
                assert!(
                    seen.insert(*extension),
                    "extension {extension} is claimed twice"
                );
            }
        }
    }

    #[test]
    fn test_each_definitions_provider_files_facts_under_its_own_identity() {
        for definition in definitions() {
            let provider = definition.syntax_provider();
            assert_eq!(
                provider.language(),
                &definition.shipped().language(),
                "provider and definition must spell one identity"
            );
        }
    }

    /// A package's `mjs` and `cjs` builds, and the declaration files beside them,
    /// parse under the language that claims their extension.
    #[test]
    fn test_module_builds_parse_under_their_language() {
        for (extension, shipped) in [
            ("mjs", ShippedLanguage::JavaScript),
            ("cjs", ShippedLanguage::JavaScript),
            ("mts", ShippedLanguage::TypeScript),
            ("cts", ShippedLanguage::TypeScript),
            ("kt", ShippedLanguage::Kotlin),
            ("kts", ShippedLanguage::KotlinScript),
        ] {
            let provider = crate::registry::provider_for_extension(extension)
                .unwrap_or_else(|| panic!("a shipped language claims {extension}"));
            assert_eq!(provider.language(), &shipped.language(), "{extension}");
        }
    }

    #[test]
    fn test_language_spells_the_identity_segment_with_its_dialect() {
        assert_eq!(ShippedLanguage::Rust.language().identity_segment(), "rust");
        assert_eq!(
            ShippedLanguage::TypeScriptTsx.language().identity_segment(),
            "typescript:tsx"
        );
        assert_eq!(
            ShippedLanguage::TypeScript.language().identity_segment(),
            "typescript"
        );
    }
}

#[derive(Debug)]
struct HtmlDefinition;
impl LanguageDefinition for HtmlDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Html
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["html", "htm"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::HtmlSyntaxProvider::default())
    }
}

#[derive(Debug)]
struct AngularDefinition;
impl LanguageDefinition for AngularDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::HtmlAngular
    }
    fn extensions(&self) -> &'static [&'static str] {
        &[]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::web_component::AngularSyntaxProvider::default())
    }
}

#[derive(Debug)]
struct CssDefinition;
impl LanguageDefinition for CssDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Css
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["css"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::CssSyntaxProvider::default())
    }
}

#[derive(Debug)]
struct VueDefinition;
impl LanguageDefinition for VueDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Vue
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["vue"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::web_component::VueSyntaxProvider::default())
    }
}

#[derive(Debug)]
struct SvelteDefinition;
impl LanguageDefinition for SvelteDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Svelte
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["svelte"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::web_component::SvelteSyntaxProvider::default())
    }
}

#[derive(Debug)]
struct CDefinition;
impl LanguageDefinition for CDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::C
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["c", "h"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::native::NativeSyntaxProvider::new(ShippedLanguage::C))
    }
}

#[derive(Debug)]
struct CppDefinition;
impl LanguageDefinition for CppDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Cpp
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["cc", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::native::NativeSyntaxProvider::new(
            ShippedLanguage::Cpp,
        ))
    }
}

#[derive(Debug)]
struct CythonDefinition;
impl LanguageDefinition for CythonDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Cython
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["pyx", "pxd", "pxi"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(crate::native::NativeSyntaxProvider::new(
            ShippedLanguage::Cython,
        ))
    }
}

#[derive(Debug)]
struct JsoncDefinition;
impl LanguageDefinition for JsoncDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::Jsonc
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["jsonc"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(JsonSyntaxProvider::with_language(
            ShippedLanguage::Jsonc.language(),
        ))
    }
}
