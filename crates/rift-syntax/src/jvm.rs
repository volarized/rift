//! Java and Kotlin declarations and source occurrences.

mod declarations;
mod grammar;
mod occurrences;

use rift_error::RiftError;
use rift_protocol::read::{Language, SyntaxKind};
use tree_sitter::Language as Grammar;

use crate::{
    LanguageDefinition, ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource,
};

use declarations::{DeclarationKind, Rules};
use grammar::{Keyword, Kinds, NodeKind};

pub use occurrences::{JvmOccurrence, JvmOccurrenceKind, JvmOccurrences};

/// A Java or Kotlin source grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JvmLanguage {
    /// Java sources.
    Java,
    /// Kotlin sources and scripts.
    Kotlin,
}

impl JvmLanguage {
    /// Whether this Kotlin declaration belongs to its source file's private scope.
    #[must_use]
    pub fn file_private(self, symbol: &crate::SyntaxSymbol) -> bool {
        self == Self::Kotlin
            && !symbol
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Member)
            && symbol.visibility.as_deref() == Some(<&str>::from(grammar::Keyword::Private))
    }

    /// The grammar that claims `extension`, without its leading dot.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        let language = crate::registry::provider_for_extension(extension)?.language();
        if language == &ShippedLanguage::Java.language() {
            Some(Self::Java)
        } else if language == &ShippedLanguage::Kotlin.language()
            || language == &ShippedLanguage::KotlinScript.language()
        {
            Some(Self::Kotlin)
        } else {
            None
        }
    }

    /// The grammar that claims a parser filename, including either path separator.
    #[must_use]
    pub fn from_filename(filename: &str) -> Option<Self> {
        let filename = filename.rsplit(['/', '\\']).next()?;
        let extension = std::path::Path::new(filename).extension()?.to_str()?;
        Self::from_extension(extension)
    }

    pub(crate) fn grammar(self) -> &'static Grammar {
        Kinds::for_language(self).grammar()
    }

    /// Collects exact source positions for one category of authored occurrences.
    ///
    /// # Errors
    ///
    /// Returns a syntax refusal when the source cannot be parsed within the syntax limits.
    pub fn occurrences(
        self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        kind: JvmOccurrenceKind,
    ) -> Result<JvmOccurrences, RiftError> {
        occurrences::collect(&Rules::new(self), source, limits, kind)
    }
}

/// Whether the Java text `source` can leave the type of a variable or a parameter to be
/// inferred, as `var`, a lambda and the `val` of a common library do.
#[must_use]
pub fn java_infers(source: &str) -> bool {
    source.contains("->")
        || [Keyword::Var, Keyword::Val].into_iter().any(|keyword| {
            crate::name_places(source, <&str>::from(keyword))
                .next()
                .is_some()
        })
}

/// Whether a Java declaration of the kind `name` can be one whose type is inferred.
#[must_use]
pub fn java_infers_kind(name: &str) -> bool {
    [DeclarationKind::Variable, DeclarationKind::Parameter]
        .into_iter()
        .any(|kind| <&str>::from(kind) == name)
}

impl LanguageDefinition for JvmLanguage {
    fn shipped(&self) -> ShippedLanguage {
        match self {
            Self::Java => ShippedLanguage::Java,
            Self::Kotlin => ShippedLanguage::Kotlin,
        }
    }

    fn extensions(&self) -> &'static [&'static str] {
        match self {
            Self::Java => &["java"],
            Self::Kotlin => &["kt"],
        }
    }

    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(JvmSyntaxProvider {
            jvm: *self,
            language: self.shipped().language(),
        })
    }
}

pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    DeclarationKind::restore(name)
}

#[derive(Debug)]
struct JvmSyntaxProvider {
    jvm: JvmLanguage,
    language: Language,
}

impl JvmSyntaxProvider {
    /// Analyzes `source`, parsed whole or through the tree `held` keeps.
    fn analyze_with(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        held: Option<&mut crate::HeldTree>,
    ) -> Result<SyntaxDocument, RiftError> {
        crate::parse::document_held(
            source,
            limits,
            &self.language,
            self.jvm.grammar(),
            &Rules::new(self.jvm),
            held,
        )
    }
}

impl SyntaxProvider for JvmSyntaxProvider {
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
        use NodeKind as Node;
        use SyntaxKind as Syntax;
        match Kinds::for_language(self.jvm).classify(kind) {
            Some(
                Node::Package
                | Node::Class
                | Node::Interface
                | Node::AnnotationType
                | Node::Record
                | Node::Enum
                | Node::EnumConstant
                | Node::Module
                | Node::Method
                | Node::Function
                | Node::Constructor
                | Node::PrimaryConstructor
                | Node::Object
                | Node::Companion
                | Node::TypeAlias
                | Node::Field
                | Node::Property
                | Node::Accessor
                | Node::Variable
                | Node::TypeParameter,
            ) => {
                vec![Syntax::Declaration]
            }
            Some(Node::Parameter | Node::ClassParameter | Node::SpreadParameter | Node::Catch) => {
                vec![Syntax::Declaration, Syntax::Parameter]
            }
            Some(Node::ClassBody | Node::EnumBody | Node::Body) => vec![Syntax::Body],
            Some(Node::Block) => vec![Syntax::Block],
            Some(Node::Import) => vec![Syntax::Import],
            Some(Node::Type | Node::GenericType) => vec![Syntax::TypeExpression],
            Some(Node::Identifier | Node::QualifiedName) => vec![Syntax::Identifier],
            Some(Node::TypeIdentifier) => vec![Syntax::TypeExpression, Syntax::Identifier],
            Some(Node::BlockComment | Node::LineComment) => vec![Syntax::Comment],
            Some(Node::Annotation) => vec![Syntax::Annotation],
            Some(Node::Arguments) => vec![Syntax::Argument],
            Some(Node::PatternVariable) => vec![Syntax::Pattern],
            Some(Node::Call | Node::ConstructorCall | Node::MemberAccess | Node::InstanceOf) => {
                vec![Syntax::Expression]
            }
            _ => Vec::new(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct KotlinScriptDefinition;

impl LanguageDefinition for KotlinScriptDefinition {
    fn shipped(&self) -> ShippedLanguage {
        ShippedLanguage::KotlinScript
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["kts"]
    }
    fn syntax_provider(&self) -> Box<dyn SyntaxProvider> {
        Box::new(JvmSyntaxProvider {
            jvm: JvmLanguage::Kotlin,
            language: self.shipped().language(),
        })
    }
}
