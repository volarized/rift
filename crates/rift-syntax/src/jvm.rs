//! Java and Kotlin declarations and source occurrences.

mod declarations;
mod grammar;
mod occurrences;
mod source_root;
pub(crate) mod static_facts;
pub use source_root::JvmSourceRoot;

use rift_error::RiftError;
use rift_protocol::read::{Language, SyntaxKind};
use tree_sitter::Language as Grammar;

use crate::{
    LanguageDefinition, ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource,
};

use declarations::{DeclarationKind, Rules};
use grammar::{Keyword, Kinds, NodeKind};

pub use occurrences::{JvmOccurrence, JvmOccurrenceKind, JvmOccurrences};

/// A receiver keyword that names the current instance or its base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr, strum::VariantArray)]
#[strum(serialize_all = "snake_case")]
pub enum JvmReceiver {
    /// The current instance.
    This,
    /// The current instance viewed through a base type.
    Super,
}

impl JvmReceiver {
    /// Parses an authored receiver keyword.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|keyword| <&str>::from(*keyword) == text)
    }
}

/// Built-in written parameter types used to reject contradictory arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr, strum::VariantArray)]
pub enum JvmPrimitive {
    /// A byte value.
    Byte,
    /// A short integer.
    Short,
    /// An integer.
    Int,
    /// A long integer.
    Long,
    /// A single precision number.
    Float,
    /// A double precision number.
    Double,
    /// A character.
    Char,
    /// A boolean value.
    Boolean,
    /// A string value.
    String,
}

impl JvmPrimitive {
    /// Reads a built-in type in Java or Kotlin spelling.
    #[must_use]
    pub fn parse(text: &str, language: JvmLanguage) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|kind| {
                let name = <&str>::from(*kind);
                if language == JvmLanguage::Java && *kind != Self::String {
                    name.to_ascii_lowercase() == text.trim()
                } else {
                    name == text.trim()
                }
            })
    }

    /// Reads a literal whose built-in type is explicit in its spelling.
    #[must_use]
    pub fn literal(text: &str) -> Option<Self> {
        let text = text.trim();
        match text.chars().next()? {
            '"' => Some(Self::String),
            '\'' => Some(Self::Char),
            _ if text.parse::<bool>().is_ok() => Some(Self::Boolean),
            _ => {
                let number = text.trim_start_matches(['-', '+']);
                if !number.starts_with(|c: char| c.is_ascii_digit())
                    || !number.chars().all(|c| {
                        c.is_ascii_hexdigit() || matches!(c, '.' | '_' | 'x' | 'X' | 'l' | 'L')
                    })
                {
                    return None;
                }
                if number.starts_with("0x") || number.starts_with("0X") {
                    return Some(if number.ends_with(['l', 'L']) {
                        Self::Long
                    } else {
                        Self::Int
                    });
                }
                match number.chars().last()? {
                    'l' | 'L' => Some(Self::Long),
                    'f' | 'F' => Some(Self::Float),
                    'd' | 'D' => Some(Self::Double),
                    _ if number.contains('.') => Some(Self::Double),
                    _ => Some(Self::Int),
                }
            }
        }
    }

    /// Whether a built-in argument can fit this written parameter.
    #[must_use]
    pub fn accepts(self, actual: Self, language: JvmLanguage, literal: bool) -> bool {
        if self == actual {
            return true;
        }
        if language == JvmLanguage::Kotlin {
            return literal
                && actual == Self::Int
                && matches!(self, Self::Byte | Self::Short | Self::Long);
        }
        matches!(
            (actual, self),
            (
                Self::Byte,
                Self::Short | Self::Int | Self::Long | Self::Float | Self::Double
            ) | (
                Self::Short | Self::Char,
                Self::Int | Self::Long | Self::Float | Self::Double
            ) | (Self::Int, Self::Long | Self::Float | Self::Double)
                | (Self::Long, Self::Float | Self::Double)
                | (Self::Float, Self::Double)
        )
    }
}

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

    /// Whether this declaration is written `private`.
    #[must_use]
    pub fn is_private(symbol: &crate::SyntaxSymbol) -> bool {
        symbol.visibility.as_deref() == Some(<&str>::from(grammar::Keyword::Private))
    }

    /// Whether this declaration introduces a Kotlin companion object.
    #[must_use]
    pub fn is_companion(self, symbol: &crate::SyntaxSymbol) -> bool {
        self == Self::Kotlin
            && symbol
                .syntax_element_kind
                .and_then(|kind| Kinds::for_language(self).classify(kind))
                == Some(NodeKind::Companion)
    }

    /// Whether this declaration introduces an anonymous class body.
    #[must_use]
    pub fn is_anonymous(self, symbol: &crate::SyntaxSymbol) -> bool {
        matches!(
            symbol
                .syntax_element_kind
                .and_then(|kind| Kinds::for_language(self).classify(kind)),
            Some(NodeKind::AnonymousClass | NodeKind::ConstructorCall)
        )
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
        let mut held = held;
        let mut parser = crate::parse::parser(source, limits, self.jvm.grammar(), &[])?;
        let tree = crate::held_tree::parse(&mut parser, source.text, limits, held.as_deref_mut())
            .ok_or_else(|| {
            rift_error::errors::syntax::parse_cancelled()
                .path(source.path)
                .error()
        })?;
        let rules = Rules::new(self.jvm);
        let walk = crate::extract::Walk {
            root: tree.root_node(),
            source,
            limits,
            language: &self.language,
            rules: &rules,
        };
        let capture = || crate::static_analysis::Capture::for_jvm(source.text, self.jvm);
        let ((elements, symbols, _), capture) = crate::extract::extract_held(walk, capture, held)?;
        Ok(SyntaxDocument::new(
            self.language.clone(),
            source.path.clone(),
            elements,
            symbols,
            tree.root_node().has_error(),
        )
        .with_source_witness(source)
        .with_syntax_limits(limits)
        .with_static_facts(Some(capture.finish()))
        .with_invalid_declarations(tree.root_node(), source, limits))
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
