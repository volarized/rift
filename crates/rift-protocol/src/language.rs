//! Closed identities of the languages this build ships.

use crate::read::Language;
use strum::VariantArray;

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

    /// Recognizes a shipped identity segment from configuration or an engine.
    #[must_use]
    pub fn from_identity_segment(segment: &str) -> Option<Self> {
        Language::from_identity_segment(segment)
            .ok()
            .as_ref()
            .and_then(Self::of)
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

    /// The package manager that publishes packages written in this language, when one does.
    #[must_use]
    pub const fn package_manager(self) -> Option<&'static str> {
        match self {
            Self::Rust => Some("cargo"),
            Self::JavaScript | Self::TypeScript | Self::TypeScriptTsx => Some("npm"),
            Self::Python => Some("pypi"),
            Self::Java | Self::Kotlin | Self::KotlinScript => Some("maven"),
            _ => None,
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_identities_round_trip_with_exact_dialects() {
        for shipped in ShippedLanguage::VARIANTS {
            let language = shipped.language();
            assert_eq!(ShippedLanguage::of(&language), Some(*shipped));
            assert_eq!(
                ShippedLanguage::from_identity_segment(&language.identity_segment()),
                Some(*shipped)
            );
            assert_eq!(
                shipped.is_ecmascript(),
                matches!(
                    shipped,
                    ShippedLanguage::JavaScript
                        | ShippedLanguage::TypeScript
                        | ShippedLanguage::TypeScriptTsx
                )
            );
            assert_eq!(
                shipped.is_typescript(),
                matches!(
                    shipped,
                    ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx
                )
            );
            let unknown = Language {
                name: language.name,
                dialect: Some("unknown".to_owned()),
            };
            assert_eq!(ShippedLanguage::of(&unknown), None);
        }
        for spelling in [
            "unknown",
            "Rust",
            "typescript:unknown",
            "typescript:tsx:extra",
            "",
            "tsx",
        ] {
            assert_eq!(ShippedLanguage::from_identity_segment(spelling), None);
        }
    }
}
