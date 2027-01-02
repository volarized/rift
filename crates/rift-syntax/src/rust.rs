//! Rust syntax facts from the pinned tree-sitter-rust grammar.

mod attachment;
mod blanking;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use rift_error::errors;
use rift_protocol::read::{Language, SymbolKind, SyntaxKind};
use strum::VariantArray;
use tree_sitter::{Node, Parser, Query as TreeSitterQuery, QueryCursor, StreamingIterator};

use crate::document::{ByteRange, SyntaxDocument};
use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::failure::{RiftError, invalid_query};
use crate::provider::{SOURCE_BYTES_MAX_DEFAULT, SyntaxLimits, SyntaxProvider, SyntaxSource};

mod generics;
mod item_methods;
mod keywords;
pub(crate) mod local_bindings;
mod outside_body;
pub use keywords::{
    RustAttribute, RustIteratorMethod, RustKeyword, RustMacroName, RustOperator, RustPointerMethod,
    RustPrimitive, RustStandardDerive, RustStandardMacro, RustStdName, RustToolNamespace,
};
pub(crate) use outside_body::is_same_outside_body;

/// Rust declaration kind emitted by the Tree-sitter provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::VariantArray)]
pub enum RustSymbolKind {
    /// Function or method.
    Function,
    /// Structure.
    Struct,
    /// Enumeration.
    Enum,
    /// Trait.
    Trait,
    /// Type alias.
    TypeAlias,
    /// Opaque type declared in a foreign block.
    ExternType,
    /// Constant.
    Constant,
    /// Static item.
    Static,
    /// Module.
    Module,
    /// Declarative macro.
    Macro,
    /// Enum variant.
    Variant,
    /// Named field of a struct, a union, or a struct-like variant.
    Field,
    /// Union.
    Union,
    /// Associated type a trait declares.
    AssociatedType,
    /// Implementation of a named type.
    Impl,
    /// A local binding whose value is a closure.
    Closure,
    /// A value bound by an ordinary let statement.
    LocalBinding,
    /// A local binding with an explicit modifier.
    ExplicitLocalBinding,
    /// A declaration at an authored shorthand field pattern.
    ShorthandBinding,
    /// A value parameter named in a function's signature.
    ParameterBinding,
    /// A declared generic type.
    TypeParameter,
    /// A declared generic lifetime.
    LifetimeParameter,
    /// A declared generic constant.
    ConstParameter,
}

impl RustSymbolKind {
    /// Authored symbol-kind spelling for patterns.
    pub const MACRO: &'static str = Self::Macro.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const MODULE: &'static str = Self::Module.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const FUNCTION: &'static str = Self::Function.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const STRUCT: &'static str = Self::Struct.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const ENUM: &'static str = Self::Enum.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const UNION: &'static str = Self::Union.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const FIELD: &'static str = Self::Field.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const EXTERN_TYPE: &'static str = Self::ExternType.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const CONSTANT: &'static str = Self::Constant.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const IMPL: &'static str = Self::Impl.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const VARIANT: &'static str = Self::Variant.as_str();
    /// Authored symbol-kind spelling for patterns.
    pub const PARAMETER_BINDING: &'static str = Self::ParameterBinding.as_str();

    /// The kind word this declaration kind carries on the wire.
    #[must_use]
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::TypeAlias => "type_alias",
            Self::ExternType => "extern_type",
            Self::Constant => "constant",
            Self::Static => "static",
            Self::Module => "module",
            Self::Macro => "macro",
            Self::Variant => "variant",
            Self::Field => "field_declaration",
            Self::Union => "union_item",
            Self::AssociatedType => "associated_type",
            Self::Impl => "impl_item",
            Self::Closure => "let_declaration",
            Self::LocalBinding => "local_binding",
            Self::ExplicitLocalBinding => "explicit_local_binding",
            Self::ShorthandBinding => "shorthand_binding",
            Self::ParameterBinding => "parameter_binding",
            Self::TypeParameter => "type_parameter",
            Self::LifetimeParameter => "lifetime_parameter",
            Self::ConstParameter => "const_parameter",
        }
    }

    /// Parses a declaration kind carried on the wire.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        const TABLE: [(&str, RustSymbolKind); RustSymbolKind::VARIANTS.len()] = {
            let mut table = [("", RustSymbolKind::Function); RustSymbolKind::VARIANTS.len()];
            let mut index = 0;
            while index < table.len() {
                let kind = RustSymbolKind::VARIANTS[index];
                table[index] = (kind.as_str(), kind);
                index += 1;
            }
            crate::text::sorted_text_table(table)
        };
        TABLE
            .binary_search_by_key(&text, |&(spelling, _)| spelling)
            .ok()
            .map(|index| TABLE[index].1)
    }

    /// Compares one declaration kind without classifying unrelated text.
    #[must_use]
    #[inline]
    pub fn matches(self, text: &str) -> bool {
        self.as_str() == text
    }

    /// Whether `text` is the kind word of a nominal type, one an inherent `impl` names.
    #[must_use]
    pub fn nominal(text: &str) -> bool {
        [Self::Struct, Self::Enum, Self::Union, Self::ExternType]
            .iter()
            .any(|kind| kind.matches(text))
    }

    /// Portable kinds for this kind, before visibility adds `Public`.
    fn kinds(self) -> Vec<SymbolKind> {
        match self {
            Self::Function | Self::Closure => vec![SymbolKind::Value, SymbolKind::Callable],
            Self::Struct | Self::Enum | Self::Union | Self::ExternType => vec![SymbolKind::Type],
            Self::Trait => vec![
                SymbolKind::Type,
                SymbolKind::Implementable,
                SymbolKind::MemberContainer,
            ],
            Self::Field => vec![SymbolKind::Value, SymbolKind::Member],
            Self::Impl => vec![SymbolKind::MemberContainer],
            Self::AssociatedType => vec![SymbolKind::Type, SymbolKind::Member],
            Self::TypeAlias => vec![SymbolKind::Type, SymbolKind::Alias],
            Self::Module => vec![SymbolKind::Namespace, SymbolKind::Module],
            Self::Macro => vec![SymbolKind::Macro],
            Self::Constant
            | Self::Static
            | Self::LocalBinding
            | Self::ExplicitLocalBinding
            | Self::ShorthandBinding => {
                vec![SymbolKind::Value]
            }
            Self::ParameterBinding | Self::ConstParameter => {
                vec![SymbolKind::Value, SymbolKind::Parameter]
            }
            Self::TypeParameter => vec![SymbolKind::Type, SymbolKind::TypeParameter],
            Self::LifetimeParameter => vec![SymbolKind::TypeParameter],
            Self::Variant => vec![SymbolKind::Variant],
        }
    }

    /// The grammar field spanning this kind's implementation part; `None`
    /// for a kind whose grammar declares no body or value field.
    const fn body_field(self) -> Option<RustGrammarField> {
        match self {
            Self::Function
            | Self::Struct
            | Self::Enum
            | Self::Trait
            | Self::Module
            | Self::Variant
            | Self::Union
            | Self::Impl => Some(RustGrammarField::Body),
            Self::Constant | Self::Static => Some(RustGrammarField::Value),
            Self::TypeAlias
            | Self::ExternType
            | Self::Macro
            | Self::Field
            | Self::AssociatedType
            | Self::Closure
            | Self::LocalBinding
            | Self::ExplicitLocalBinding
            | Self::ShorthandBinding
            | Self::ParameterBinding
            | Self::TypeParameter
            | Self::LifetimeParameter
            | Self::ConstParameter => None,
        }
    }
}

/// Qualified name of a whole-file Rust module declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray)]
pub enum RustSourceModule {
    /// The source root of a selected Cargo library.
    LibraryRoot,
    /// The checked source file of an out-of-line module.
    ModuleSource,
}

impl RustSourceModule {
    /// The qualified name this declaration carries.
    #[must_use]
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LibraryRoot => ".",
            Self::ModuleSource => "..",
        }
    }

    /// Parses the qualified name of a whole-file module declaration.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::VARIANTS
            .iter()
            .copied()
            .find(|module| module.matches(text))
    }

    /// Compares one qualified name without classifying unrelated text.
    #[must_use]
    #[inline]
    pub fn matches(self, text: &str) -> bool {
        self.as_str() == text
    }
}

/// Tree-sitter grammar syntax element kind interpreted by this module.
///
/// Vocabulary comes from the `node-types.json` of the pinned
/// tree-sitter-rust 0.24.2 grammar. The grammar defines many more kinds;
/// only the ones this module reads are listed, so conversion from an
/// arbitrary kind string is fallible.
macro_rules! grammar_kinds {
    ($($(#[$doc:meta])* $variant:ident $(($constant:ident))? => $text:literal),+ $(,)?) => {
        /// Tree-sitter Rust node kinds interpreted during resolution.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, VariantArray)]
        pub enum RustGrammarSyntaxKind {
            $($(#[$doc])* $variant),+
        }

        impl RustGrammarSyntaxKind {
            $($(
                /// Pinned spelling for token and node-kind patterns.
                pub const $constant: &'static str = Self::$variant.as_str();
            )?)+

            /// Returns the pinned grammar spelling.
            #[must_use]
            #[inline]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            /// Parses a recognized node kind.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                const TABLE: &[(&str, RustGrammarSyntaxKind)] = &crate::text::sorted_text_table([$(($text, RustGrammarSyntaxKind::$variant),)+]);
                TABLE.binary_search_by_key(&text, |&(spelling, _)| spelling).ok().map(|index| TABLE[index].1)
            }

            /// Compares one kind without classifying unrelated text.
            #[must_use]
            #[inline]
            pub fn matches(self, text: &str) -> bool {
                self.as_str() == text
            }
        }
    };
}

grammar_kinds! {
    /// A wildcard pattern.
    Wildcard => "_",
    /// A binding by reference.
    RefToken => "ref",
    /// Fields omitted by a pattern.
    RemainingFieldPattern => "remaining_field_pattern",
    /// A pattern with an authored binding name.
    CapturedPattern(CAPTURED_PATTERN) => "captured_pattern",
    /// A destructuring slice pattern.
    SlicePattern(SLICE_PATTERN) => "slice_pattern",
    /// A loop label.
    Label(LABEL) => "label",
    /// Tree-sitter error sentinel.
    Error(ERROR) => "ERROR",
    /// A pattern that destructures a reference.
    ReferencePattern(REFERENCE_PATTERN) => "reference_pattern",
    /// A pattern bound by reference.
    RefPattern(REF_PATTERN) => "ref_pattern",
    /// A mutable binding pattern.
    MutPattern(MUT_PATTERN) => "mut_pattern",
    /// A loop whose condition can introduce pattern bindings.
    WhileExpression => "while_expression",
    /// A tuple destructuring pattern.
    TuplePattern(TUPLE_PATTERN) => "tuple_pattern",
    /// `let_declaration` binding.
    LetDeclaration(LET_DECLARATION) => "let_declaration",
    /// `parameter` in a function's parameter list.
    Parameter(PARAMETER) => "parameter",
    /// Receiver parameter, including reference and lifetime forms.
    SelfParameter(SELF_PARAMETER) => "self_parameter",
    /// Name the author wrote in a shorthand field of a struct pattern.
    ShorthandFieldIdentifier(SHORTHAND_FIELD_IDENTIFIER) => "shorthand_field_identifier",
    /// Generic type parameter.
    TypeParameter => "type_parameter",
    /// Generic lifetime parameter.
    LifetimeParameter => "lifetime_parameter",
    /// Generic const parameter.
    ConstParameter => "const_parameter",
    /// `closure_expression` value.
    ClosureExpression(CLOSURE_EXPRESSION) => "closure_expression",
    /// `const_item` declaration.
    ConstItem(CONST_ITEM) => "const_item",
    /// `enum_item` declaration.
    EnumItem(ENUM_ITEM) => "enum_item",
    /// `enum_variant` inside an enum's variant list.
    EnumVariant(ENUM_VARIANT) => "enum_variant",
    /// `function_item` declaration.
    FunctionItem(FUNCTION_ITEM) => "function_item",
    /// `function_signature_item`: a function without a body, in a trait or
    /// an `extern` block.
    FunctionSignatureItem(FUNCTION_SIGNATURE_ITEM) => "function_signature_item",
    /// `impl_item` block.
    ImplItem(IMPL_ITEM) => "impl_item",
    /// `macro_definition` declaration.
    MacroDefinition(MACRO_DEFINITION) => "macro_definition",
    /// `mod_item` declaration.
    ModItem(MOD_ITEM) => "mod_item",
    /// `static_item` declaration.
    StaticItem => "static_item",
    /// `struct_item` declaration.
    StructItem(STRUCT_ITEM) => "struct_item",
    /// `trait_item` declaration.
    TraitItem(TRAIT_ITEM) => "trait_item",
    /// `type_item` declaration.
    TypeItem => "type_item",
    /// Opaque type under an extern block.
    ExternTypeItem(EXTERN_TYPE_ITEM) => "extern_type_item",
    /// `visibility_modifier` marker on one declaration.
    VisibilityModifier => "visibility_modifier",
    /// `field_declaration`: one named field.
    FieldDeclaration(FIELD_DECLARATION) => "field_declaration",
    /// `union_item` declaration.
    UnionItem(UNION_ITEM) => "union_item",
    /// `associated_type`: `type Unit;` inside a trait.
    AssociatedType => "associated_type",
    /// `declaration_list`: the item list of a trait, an impl, or a module.
    DeclarationList(DECLARATION_LIST) => "declaration_list",
    /// `field_declaration_list`: the named fields of a struct, union, or
    /// variant.
    FieldDeclarationList(FIELD_DECLARATION_LIST) => "field_declaration_list",
    /// `enum_variant_list`: the variants of an enum.
    EnumVariantList(ENUM_VARIANT_LIST) => "enum_variant_list",
    /// Grammar node `arguments`.
    Arguments => "arguments",
    /// Grammar node `assignment_expression`.
    AssignmentExpression => "assignment_expression",
    /// Grammar node `async_block`.
    AsyncBlock => "async_block",
    /// Grammar node `attribute_item`.
    AttributeItem(ATTRIBUTE_ITEM) => "attribute_item",
    /// Grammar node `block`.
    Block => "block",
    /// Grammar node `call_expression`.
    CallExpression => "call_expression",
    /// Grammar node `closure_parameters`.
    ClosureParameters(CLOSURE_PARAMETERS) => "closure_parameters",
    /// Grammar node `compound_assignment_expr`.
    CompoundAssignmentExpr => "compound_assignment_expr",
    /// Grammar node `const_block`.
    ConstBlock => "const_block",
    /// Grammar node `unsafe_block`.
    UnsafeBlock => "unsafe_block",
    /// Grammar node `crate`.
    Crate => "crate",
    /// Grammar node `expression_statement`.
    ExpressionStatement(EXPRESSION_STATEMENT) => "expression_statement",
    /// Grammar node `extern_crate_declaration`.
    ExternCrateDeclaration => "extern_crate_declaration",
    /// Grammar node `field_expression`.
    FieldExpression => "field_expression",
    /// Grammar node `field_identifier`.
    FieldIdentifier(FIELD_IDENTIFIER) => "field_identifier",
    /// Grammar node `field_initializer`.
    FieldInitializer => "field_initializer",
    /// Grammar node `field_pattern`.
    FieldPattern(FIELD_PATTERN) => "field_pattern",
    /// Grammar node `for_expression`.
    ForExpression(FOR_EXPRESSION) => "for_expression",
    /// Grammar node `foreign_mod_item`.
    ForeignModItem => "foreign_mod_item",
    /// Grammar node `function_type`.
    FunctionType => "function_type",
    /// Grammar node `generic_function`.
    GenericFunction => "generic_function",
    /// Grammar node `generic_pattern`.
    GenericPattern => "generic_pattern",
    /// Grammar node `generic_type`.
    GenericType => "generic_type",
    /// Grammar node `identifier`.
    Identifier(IDENTIFIER) => "identifier",
    /// Grammar node `if_expression`.
    IfExpression => "if_expression",
    /// Grammar node `inner_attribute_item`.
    InnerAttributeItem(INNER_ATTRIBUTE_ITEM) => "inner_attribute_item",
    /// Grammar node `let_condition`.
    LetCondition(LET_CONDITION) => "let_condition",
    /// Grammar node `lifetime`.
    Lifetime => "lifetime",
    /// Grammar node `macro_invocation`.
    MacroInvocation(MACRO_INVOCATION) => "macro_invocation",
    /// Grammar node `match_arm`.
    MatchArm => "match_arm",
    /// Grammar node `match_pattern`.
    MatchPattern(MATCH_PATTERN) => "match_pattern",
    /// Grammar node `mutable_specifier`.
    MutableSpecifier(MUTABLE_SPECIFIER) => "mutable_specifier",
    /// Grammar node `or_pattern`.
    OrPattern(OR_PATTERN) => "or_pattern",
    /// Grammar node `ordered_field_declaration_list`.
    OrderedFieldDeclarationList => "ordered_field_declaration_list",
    /// Grammar node `parameters`.
    Parameters => "parameters",
    /// Grammar node `reference_type`.
    ReferenceType => "reference_type",
    /// Grammar node `pointer_type`.
    PointerType => "pointer_type",
    /// Grammar node `removed_trait_bound`.
    RemovedTraitBound => "removed_trait_bound",
    /// Grammar node `return_expression`.
    ReturnExpression => "return_expression",
    /// Grammar node `scoped_identifier`.
    ScopedIdentifier => "scoped_identifier",
    /// Grammar node `scoped_type_identifier`.
    ScopedTypeIdentifier => "scoped_type_identifier",
    /// Grammar node `scoped_use_list`.
    ScopedUseList => "scoped_use_list",
    /// Grammar node `self`.
    SelfValue(SELF_VALUE) => "self",
    /// Grammar node `shorthand_field_initializer`.
    ShorthandFieldInitializer => "shorthand_field_initializer",
    /// Grammar node `source_file`.
    SourceFile(SOURCE_FILE) => "source_file",
    /// Grammar node `struct_expression`.
    StructExpression => "struct_expression",
    /// Grammar node `struct_pattern`.
    StructPattern(STRUCT_PATTERN) => "struct_pattern",
    /// Grammar node `super`.
    Super => "super",
    /// Grammar node `tuple_struct_pattern`.
    TupleStructPattern(TUPLE_STRUCT_PATTERN) => "tuple_struct_pattern",
    /// Grammar node `tuple_type`.
    TupleType => "tuple_type",
    /// Grammar node `primitive_type`.
    PrimitiveType => "primitive_type",
    /// Grammar node `type_identifier`.
    TypeIdentifier(TYPE_IDENTIFIER) => "type_identifier",
    /// Grammar node `type_parameters`.
    TypeParameters => "type_parameters",
    /// Grammar node `unit_type`.
    UnitType => "unit_type",
    /// Grammar node `use_as_clause`.
    UseAsClause => "use_as_clause",
    /// Grammar node `use_declaration`.
    UseDeclaration => "use_declaration",
    /// Grammar node `use_list`.
    UseList => "use_list",
    /// Grammar node `use_wildcard`.
    UseWildcard => "use_wildcard",
    /// Grammar node `where_clause`.
    WhereClause => "where_clause",
    /// Grammar node `where_predicate`.
    WherePredicate => "where_predicate",
    /// Grammar node `binary_expression`.
    BinaryExpression => "binary_expression",
    /// Grammar node `unary_expression`.
    UnaryExpression => "unary_expression",
    /// Grammar node `reference_expression`.
    ReferenceExpression => "reference_expression",
    /// Grammar node `parenthesized_expression`.
    ParenthesizedExpression => "parenthesized_expression",
    /// A cast using the `as` operator.
    TypeCastExpression => "type_cast_expression",
    /// Grammar node `tuple_expression`.
    TupleExpression => "tuple_expression",
    /// Grammar node `array_expression`.
    ArrayExpression => "array_expression",
    /// Grammar node `index_expression`.
    IndexExpression => "index_expression",
    /// Grammar node `try_expression`.
    TryExpression => "try_expression",
    /// Grammar node `await_expression`.
    AwaitExpression => "await_expression",
    /// Grammar node `match_expression`.
    MatchExpression => "match_expression",
    /// A pattern bounded by constant expressions.
    RangePattern(RANGE_PATTERN) => "range_pattern",
    /// Grammar node `range_expression`.
    RangeExpression => "range_expression",
    /// Grammar node `break_expression`.
    BreakExpression => "break_expression",
    /// Grammar node `continue_expression`.
    ContinueExpression => "continue_expression",
    /// Grammar node `yield_expression`.
    YieldExpression => "yield_expression",
    /// Grammar node `let_chain`.
    LetChain => "let_chain",
    /// Grammar node `base_field_initializer`.
    BaseFieldInitializer => "base_field_initializer",
    /// An array type.
    ArrayType => "array_type",
    /// Grammar node `type_arguments`.
    TypeArguments => "type_arguments",
    /// Grammar node `trait_bounds`.
    TraitBounds => "trait_bounds",
    /// Grammar node `bounded_type`.
    BoundedType => "bounded_type",
    /// A type declared through trait bounds.
    AbstractType => "abstract_type",
    /// A trait object type.
    DynamicType => "dynamic_type",
    /// Grammar node `for_lifetimes`.
    ForLifetimes => "for_lifetimes",
    /// Grammar node `higher_ranked_trait_bound`.
    HigherRankedTraitBound => "higher_ranked_trait_bound",
    /// Grammar node `attribute`.
    Attribute => "attribute",
    /// Grammar node `token_tree`.
    TokenTree(TOKEN_TREE) => "token_tree",
    /// Grammar node `string_literal`.
    StringLiteral => "string_literal",
    /// Grammar node `raw_string_literal`.
    RawStringLiteral => "raw_string_literal",
    /// Grammar node `integer_literal`.
    IntegerLiteral => "integer_literal",
    /// Grammar node `float_literal`.
    FloatLiteral => "float_literal",
    /// Grammar node `char_literal`.
    CharLiteral => "char_literal",
    /// Grammar node `boolean_literal`.
    BooleanLiteral => "boolean_literal",
    /// Grammar node `string_content`.
    StringContent => "string_content",
    /// Grammar node `metavariable`.
    Metavariable => "metavariable",
    /// Grammar node `token_repetition`.
    TokenRepetition => "token_repetition",
    /// Grammar node `line_comment`.
    LineComment(LINE_COMMENT) => "line_comment",
    /// Grammar node `block_comment`.
    BlockComment(BLOCK_COMMENT) => "block_comment",
    /// Grammar node `(`.
    OpenParen => "(",
    /// Grammar node `)`.
    CloseParen => ")",
    /// Grammar token `{`.
    OpenBrace => "{",
    /// Grammar token `}`.
    CloseBrace => "}",
    /// Grammar token `[`.
    OpenBracket => "[",
    /// Grammar token `]`.
    CloseBracket => "]",
    /// Grammar node `:`.
    Colon => ":",
    /// A separator between path segments.
    PathSeparator => "::",
    /// An assignment token.
    Equals => "=",
    /// A statement terminator.
    Semicolon => ";",
    /// The `macro_rules!` token that opens a macro definition.
    MacroRules => "macro_rules!",
    /// A separator in a tuple type.
    Comma => ",",
}

impl RustGrammarSyntaxKind {
    /// The pinned grammar's numeric ID for this node kind.
    #[must_use]
    pub fn id(self) -> u16 {
        grammar_kind_ids().0[self as usize]
    }

    /// Classifies a numeric kind ID without inspecting node text.
    #[must_use]
    pub fn from_id(id: u16) -> Option<Self> {
        if id == u16::MAX {
            return Some(Self::Error);
        }
        grammar_kind_ids().1.get(usize::from(id)).copied().flatten()
    }

    const fn symbol_kind(self) -> Option<RustSymbolKind> {
        match self {
            Self::Identifier => Some(RustSymbolKind::LocalBinding),
            Self::LetDeclaration => Some(RustSymbolKind::Closure),
            Self::ShorthandFieldIdentifier => Some(RustSymbolKind::ShorthandBinding),
            Self::Parameter | Self::SelfParameter => Some(RustSymbolKind::ParameterBinding),
            Self::TypeParameter => Some(RustSymbolKind::TypeParameter),
            Self::LifetimeParameter => Some(RustSymbolKind::LifetimeParameter),
            Self::ConstParameter => Some(RustSymbolKind::ConstParameter),
            Self::ImplItem => Some(RustSymbolKind::Impl),
            Self::FunctionItem | Self::FunctionSignatureItem => Some(RustSymbolKind::Function),
            Self::StructItem => Some(RustSymbolKind::Struct),
            Self::EnumItem => Some(RustSymbolKind::Enum),
            Self::EnumVariant => Some(RustSymbolKind::Variant),
            Self::TraitItem => Some(RustSymbolKind::Trait),
            Self::TypeItem => Some(RustSymbolKind::TypeAlias),
            Self::ExternTypeItem => Some(RustSymbolKind::ExternType),
            Self::ConstItem => Some(RustSymbolKind::Constant),
            Self::StaticItem => Some(RustSymbolKind::Static),
            Self::ModItem => Some(RustSymbolKind::Module),
            Self::MacroDefinition => Some(RustSymbolKind::Macro),
            Self::FieldDeclaration => Some(RustSymbolKind::Field),
            Self::UnionItem => Some(RustSymbolKind::Union),
            Self::AssociatedType => Some(RustSymbolKind::AssociatedType),
            _ => None,
        }
    }
}

fn grammar_kind_ids() -> &'static (Vec<u16>, Vec<Option<RustGrammarSyntaxKind>>) {
    static IDS: OnceLock<(Vec<u16>, Vec<Option<RustGrammarSyntaxKind>>)> = OnceLock::new();
    IDS.get_or_init(|| {
        let grammar = rust_grammar();
        let mut by_id = vec![None; grammar.node_kind_count()];
        let ids = RustGrammarSyntaxKind::VARIANTS
            .iter()
            .map(|kind| {
                if *kind == RustGrammarSyntaxKind::Error {
                    return u16::MAX;
                }
                let id = grammar.id_for_node_kind(
                    kind.as_str(),
                    !matches!(
                        kind,
                        RustGrammarSyntaxKind::Equals
                            | RustGrammarSyntaxKind::Wildcard
                            | RustGrammarSyntaxKind::RefToken
                            | RustGrammarSyntaxKind::Semicolon
                            | RustGrammarSyntaxKind::Comma
                            | RustGrammarSyntaxKind::OpenParen
                            | RustGrammarSyntaxKind::CloseParen
                            | RustGrammarSyntaxKind::OpenBrace
                            | RustGrammarSyntaxKind::CloseBrace
                            | RustGrammarSyntaxKind::OpenBracket
                            | RustGrammarSyntaxKind::CloseBracket
                            | RustGrammarSyntaxKind::Colon
                            | RustGrammarSyntaxKind::PathSeparator
                            | RustGrammarSyntaxKind::MacroRules
                    ),
                );
                assert_ne!(id, 0, "unknown Rust grammar kind: {}", kind.as_str());
                by_id[usize::from(id)] = Some(*kind);
                id
            })
            .collect();
        (ids, by_id)
    })
}

impl std::str::FromStr for RustGrammarSyntaxKind {
    type Err = RiftError;

    fn from_str(kind: &str) -> Result<Self, Self::Err> {
        Self::parse(kind).ok_or_else(|| {
            errors::syntax::unknown_syntax_element_kind()
                .syntax_element_kind(kind)
                .error()
        })
    }
}

/// Grammar field name this module reads, from tree-sitter-rust 0.24.2
/// `node-types.json`.
#[derive(Debug, Clone, Copy)]
enum RustGrammarField {
    /// `name` field on declaration items.
    Name,
    /// `type` field on `impl_item`, and on the `generic_type` an `impl_item`
    /// carries when it implements a generic type.
    Type,
    /// `body` field on block-bodied declaration items.
    Body,
    /// `value` field on `const_item` and `static_item`.
    Value,
    /// `trait` field on an `impl_item` that implements a trait.
    Trait,
    /// `pattern` field on a local binding.
    Pattern,
}

impl RustGrammarField {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Type => "type",
            Self::Body => "body",
            Self::Value => "value",
            Self::Trait => "trait",
            Self::Pattern => "pattern",
        }
    }
}

/// Authored visibility of one Rust declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RustVisibility {
    /// Declaration has no visibility modifier.
    Private,
    /// Declaration uses `pub`.
    Public,
    /// Declaration uses exact restricted visibility spelling such as `pub(crate)`.
    Restricted(String),
}

impl RustVisibility {
    /// Classifies authored `visibility_modifier` text from tree-sitter-rust grammar.
    ///
    /// Bare `pub` is [`RustVisibility::Public`]; any other authored spelling
    /// such as `pub(crate)` or `pub(in path)` stays verbatim in
    /// [`RustVisibility::Restricted`]. Declarations without a modifier never
    /// reach this conversion and stay [`RustVisibility::Private`].
    fn from_authored(text: &str) -> Self {
        match text {
            text if RustKeyword::Pub.matches(text) => Self::Public,
            restricted => Self::Restricted(restricted.into()),
        }
    }

    /// The authored spelling served on the wire: `private`, `pub`, or the
    /// restricted form verbatim.
    fn authored(&self) -> String {
        match self {
            Self::Private => RustKeyword::Private.as_str().into(),
            Self::Public => RustKeyword::Pub.as_str().into(),
            Self::Restricted(authored) => authored.clone(),
        }
    }
}

/// One bounded match produced by a Rift-owned Rust query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustQueryCapture {
    /// Query capture name.
    pub name: String,
    /// Captured syntax range.
    pub range: ByteRange,
}

/// Rift-owned adapter around Tree-sitter Rust queries.
#[derive(Debug)]
pub struct RustQuery {
    inner: TreeSitterQuery,
}

impl RustQuery {
    /// Compiles one query against pinned Rust grammar.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when query cannot compile.
    pub fn new(source: &str) -> Result<Self, RiftError> {
        let language = rust_grammar();
        let inner = TreeSitterQuery::new(&language, source)
            .map_err(|error| invalid_query(source, error))?;
        Ok(Self { inner })
    }

    /// Returns query capture vocabulary.
    #[must_use]
    pub fn capture_names(&self) -> &[&str] {
        self.inner.capture_names()
    }

    /// Reports whether query declares capture name.
    #[must_use]
    pub fn has_capture(&self, name: &str) -> bool {
        self.capture_names().contains(&name)
    }

    /// Executes query with explicit source and capture bounds.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for zero bound, incompatible grammar,
    /// cancellation, oversized source, or capture overflow.
    pub fn captures(
        &self,
        source: &str,
        captures_max: usize,
    ) -> Result<Vec<RustQueryCapture>, RiftError> {
        admit_query(source, captures_max)?;
        let mut parser = rust_parser()?;
        let tree = parse_tree(&mut parser, source, SyntaxLimits::DEFAULT, None)
            .ok_or_else(|| errors::syntax::parse_cancelled().error())?;
        self.captures_in(&tree, source, captures_max)
    }

    /// Executes the query on an already admitted tree, counting its captures.
    ///
    /// The answer equals the one [`Self::captures`] gives when `tree` is the tree it parses.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for zero bound or capture overflow.
    pub(crate) fn captures_in(
        &self,
        tree: &tree_sitter::Tree,
        source: &str,
        captures_max: usize,
    ) -> Result<Vec<RustQueryCapture>, RiftError> {
        if captures_max == 0 {
            return errors::syntax::zero_limit().bound("captures_max").fail();
        }
        let mut cursor = QueryCursor::new();
        let mut query_captures = cursor.captures(&self.inner, tree.root_node(), source.as_bytes());
        let mut captures = Vec::new();
        while let Some((query_match, capture_index)) = query_captures.next() {
            if captures.len() >= captures_max {
                return errors::syntax::too_many_captures()
                    .captures_max(captures_max)
                    .fail();
            }
            let capture = query_match.captures()[*capture_index];
            captures.push(RustQueryCapture {
                name: self.inner.capture_names()[capture.index as usize].into(),
                range: extract::byte_range(capture.node)?,
            });
        }
        Ok(captures)
    }
}

/// Bounded Tree-sitter Rust fact provider.
#[derive(Debug, Clone)]
pub struct RustSyntaxProvider {
    language: Language,
}

impl RustSyntaxProvider {
    /// Finds requested Rust declaration items with errors anywhere inside them.
    ///
    /// The caller supplies ranges matched by the parser. Errors in a disjoint sibling
    /// do not invalidate an admitted item.
    /// # Errors
    /// Returns the syntax refusal when the source or range walk exceeds its bounds.
    pub fn incomplete_items(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        declarations: &[crate::ByteRange],
    ) -> Result<std::collections::BTreeSet<crate::ByteRange>, RiftError> {
        crate::parse_errors::incomplete_declarations(&self.language, source, limits, declarations)
    }
}

impl Default for RustSyntaxProvider {
    fn default() -> Self {
        Self {
            language: Language {
                name: "rust".to_owned(),
                dialect: None,
            },
        }
    }
}

impl RustSyntaxProvider {
    /// Analyzes `source`, parsed whole or through the tree `held` keeps.
    fn analyze_with(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
        mut held: Option<&mut crate::HeldTree>,
    ) -> Result<SyntaxDocument, RiftError> {
        limits.admit_source(source)?;
        let mut parser = rust_parser()?;
        let tree = parse_tree(&mut parser, source.text, limits, held.as_deref_mut())
            .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
        let rules = RustGrammarRules {
            traits: file_traits(tree.root_node(), source.text),
            binding_macro: crate::static_analysis::holds_binding_macro(
                tree.root_node(),
                source.text,
            ),
        };
        let walk = extract::Walk {
            root: tree.root_node(),
            source,
            limits,
            language: &self.language,
            rules: &rules,
        };
        let capture = || crate::static_analysis::Capture::for_rust(source.text, limits);
        let ((syntax_elements, mut symbols, _), capture) =
            extract::extract_held(walk, capture, held)?;
        let mut facts = capture.finish();
        let _ = item_methods::capture(
            source,
            limits,
            &rules,
            &syntax_elements,
            &mut symbols,
            &mut facts,
        );
        local_bindings::prepare(
            source.text,
            &syntax_elements,
            &mut symbols,
            &mut facts,
            tree.root_node().has_error(),
        );
        let generic_references =
            generics::references(source.text, &syntax_elements, &symbols, &facts);
        facts.set_rust_generic_references(generic_references);
        let invocations = macro_invocation_ranges(source.text, Some(&tree), usize::MAX);
        let attributes = inner_attribute_ranges(source.text, Some(&tree));
        Ok(SyntaxDocument::new_rust(
            self.language.clone(),
            source,
            limits,
            syntax_elements,
            symbols,
            tree.root_node().has_error(),
        )
        .with_static_facts(Some(facts))
        .with_invalid_declarations(tree.root_node(), source, limits)
        .with_rust_macro_invocation_ranges(invocations)
        .with_rust_inner_attribute_ranges(attributes))
    }
}

impl SyntaxProvider for RustSyntaxProvider {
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
        let mut kinds = Vec::new();
        if RustGrammarSyntaxKind::AttributeItem.matches(kind)
            || RustGrammarSyntaxKind::InnerAttributeItem.matches(kind)
        {
            return vec![SyntaxKind::Annotation];
        }
        if kind.ends_with("_item") || kind.ends_with("_declaration") {
            kinds.extend([SyntaxKind::Declaration, SyntaxKind::Definition]);
        }
        if kind.ends_with("_expression") {
            kinds.push(SyntaxKind::Expression);
        }
        if kind.ends_with("_statement") {
            kinds.push(SyntaxKind::Statement);
        }
        if kind.contains("comment") {
            kinds.push(SyntaxKind::Comment);
        }
        kinds
    }
}

/// tree-sitter-rust's decisions for the shared bounded walk.
#[derive(Debug)]
struct RustGrammarRules {
    traits: FileTraits,
    /// Whether a macro the file defines can add bindings to the functions behind it.
    binding_macro: bool,
}

/// The visibility of every trait the file declares, by name; `None` for a name two traits
/// share with different visibilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileTraits {
    visibility: BTreeMap<String, Option<RustVisibility>>,
    /// Implementations sharing a written owner without a nominal declaration
    /// in this module. Retained walks must see the same collisions.
    distinct: BTreeSet<usize>,
}

impl FileTraits {
    /// Whether the impls in the texts `kept` find the same here and in `old`: none of the
    /// texts holds the name of a trait that differs.
    pub(crate) fn agree(&self, old: &Self, kept: [&str; 2]) -> bool {
        let changed = |traits: &Self, others: &Self| {
            let traits = traits.visibility.iter();
            let changed = traits
                .filter(|(name, visibility)| others.visibility.get(*name) != Some(*visibility));
            changed.map(|(name, _)| name.clone()).collect::<Vec<_>>()
        };
        self.distinct == old.distinct
            && extract::unwritten(&[changed(self, old), changed(old, self)].concat(), kept)
    }
}

/// Where a declaration's visibility comes from.
#[derive(Debug, PartialEq, Eq)]
enum VisibilityOwner {
    /// The declaration's own `visibility_modifier`, `private` without one.
    Own,
    /// The trait, trait impl, or enum holding it, since the language
    /// spells no visibility on its items.
    Inherited(RustVisibility),
    /// An item of an impl whose trait the file does not declare: the
    /// language spells no visibility, and the trait's is not in the file.
    Unknown,
}

fn structural_impl(syntax_element: Node<'_>) -> bool {
    syntax_element.kind_id() == RustGrammarSyntaxKind::ImplItem.id()
        && syntax_element
            .child_by_field_name(RustGrammarField::Type.as_str())
            .is_some_and(|self_type| {
                !matches!(
                    RustGrammarSyntaxKind::from_id(implemented_type(self_type).kind_id()),
                    Some(
                        RustGrammarSyntaxKind::TypeIdentifier
                            | RustGrammarSyntaxKind::ScopedTypeIdentifier
                    )
                )
            })
}

/// The visibility of each trait declared at module scope in the file -
/// the source root and the bodies of inline `mod` items, never function
/// bodies - by trait name. Each syntax element is read once, so the work is linear in
/// the parsed tree.
fn file_traits(root: Node<'_>, text: &str) -> FileTraits {
    use RustGrammarSyntaxKind as K;
    let mut traits: BTreeMap<String, Option<RustVisibility>> = BTreeMap::new();
    let mut distinct = BTreeSet::new();
    let mut pending = vec![root];
    let mut cursor = root.walk();
    while let Some(scope) = pending.pop() {
        let mut local = BTreeSet::new();
        let mut blocks = BTreeMap::<String, Vec<usize>>::new();
        for item in scope.named_children(&mut cursor) {
            match RustGrammarSyntaxKind::from_id(item.kind_id()) {
                Some(K::StructItem | K::EnumItem | K::UnionItem | K::TypeItem) => {
                    local.extend(declaration_name(item, text));
                }
                Some(K::ImplItem)
                    if item
                        .child_by_field_name(RustGrammarField::Trait.as_str())
                        .is_some() =>
                {
                    // Methods on an array, tuple or reference share the written
                    // receiver even when several traits provide them.
                    if !structural_impl(item)
                        && let Some(name) = declaration_name(item, text)
                    {
                        blocks.entry(name).or_default().push(item.start_byte());
                    }
                }
                Some(RustGrammarSyntaxKind::TraitItem) => {
                    let Some(name) = declaration_name(item, text) else {
                        continue;
                    };
                    let visibility = declaration_visibility(item, text);
                    traits
                        .entry(name)
                        .and_modify(|known| {
                            if known.as_ref() != Some(&visibility) {
                                *known = None;
                            }
                        })
                        .or_insert_with(|| Some(visibility.clone()));
                }
                Some(RustGrammarSyntaxKind::ModItem) => {
                    pending.extend(item.child_by_field_name(RustGrammarField::Body.as_str()));
                }
                _ => {}
            }
        }
        for (name, starts) in blocks {
            if starts.len() > 1 && !local.contains(&name) {
                distinct.extend(starts);
            }
        }
    }
    FileTraits {
        visibility: traits,
        distinct,
    }
}

/// The trait path an impl's `trait` field spells, without generic arguments.
/// Qualified paths stay qualified, so an external trait cannot take the
/// visibility of a local trait sharing its last name.
fn implemented_trait_name<'text>(implementation: Node<'_>, text: &'text str) -> Option<&'text str> {
    let mut name = implementation.child_by_field_name(RustGrammarField::Trait.as_str())?;
    if name.kind_id() == RustGrammarSyntaxKind::GenericType.id() {
        name = name.child_by_field_name(RustGrammarField::Type.as_str())?;
    }
    text.get(name.byte_range())
}

impl RustGrammarRules {
    fn item_name(&self, item: Node<'_>, text: &str) -> Option<String> {
        if item.kind_id() == RustGrammarSyntaxKind::ImplItem.id()
            && self.traits.distinct.contains(&item.start_byte())
        {
            let ty = item.child_by_field_name(RustGrammarField::Type.as_str())?;
            return implementation_header(item, ty, text);
        }
        declaration_name(item, text)
    }

    /// Where the visited declaration's visibility comes from: a trait item
    /// takes its trait's, an item of a trait impl takes the visibility of the
    /// trait the file declares under that name, and a variant and its fields
    /// take their enum's.
    fn visibility_owner(&self, visited: Visited<'_, '_>, text: &str) -> VisibilityOwner {
        let kind = |visited: Option<Visited<'_, '_>>| {
            visited.and_then(|visited| {
                RustGrammarSyntaxKind::from_id(visited.syntax_element().kind_id())
            })
        };
        let parent = visited.parent();
        let holder = parent.and_then(Visited::parent);
        match (kind(parent), kind(holder)) {
            (
                Some(RustGrammarSyntaxKind::DeclarationList),
                Some(RustGrammarSyntaxKind::TraitItem),
            ) => {
                let trait_item = holder.map(Visited::syntax_element);
                VisibilityOwner::Inherited(
                    trait_item.map_or(RustVisibility::Private, |syntax_element| {
                        declaration_visibility(syntax_element, text)
                    }),
                )
            }
            (
                Some(RustGrammarSyntaxKind::DeclarationList),
                Some(RustGrammarSyntaxKind::ImplItem),
            ) => {
                let Some(implementation) = holder.map(Visited::syntax_element) else {
                    return VisibilityOwner::Own;
                };
                if implementation
                    .child_by_field_name(RustGrammarField::Trait.as_str())
                    .is_none()
                {
                    return VisibilityOwner::Own;
                }
                implemented_trait_name(implementation, text)
                    .and_then(|name| self.traits.visibility.get(name).cloned().flatten())
                    .map_or(VisibilityOwner::Unknown, VisibilityOwner::Inherited)
            }
            (
                Some(RustGrammarSyntaxKind::EnumVariantList),
                Some(RustGrammarSyntaxKind::EnumItem),
            ) => {
                VisibilityOwner::Inherited(holder.map_or(RustVisibility::Private, |enumeration| {
                    declaration_visibility(enumeration.syntax_element(), text)
                }))
            }
            (
                Some(RustGrammarSyntaxKind::FieldDeclarationList),
                Some(RustGrammarSyntaxKind::EnumVariant),
            ) => holder.map_or(VisibilityOwner::Own, |variant| {
                self.visibility_owner(variant, text)
            }),
            _ => VisibilityOwner::Own,
        }
    }
}

impl GrammarRules for RustGrammarRules {
    fn name_range(&self, syntax_element: Node<'_>) -> Result<Option<crate::ByteRange>, RiftError> {
        syntax_element
            .child_by_field_name(RustGrammarField::Name.as_str())
            .or_else(|| local_bindings::receiver(syntax_element))
            .or_else(|| {
                (syntax_element.kind_id() == RustGrammarSyntaxKind::ShorthandFieldIdentifier.id()
                    || syntax_element.kind_id() == RustGrammarSyntaxKind::Identifier.id())
                .then_some(syntax_element)
            })
            .or_else(|| {
                matches!(
                    RustGrammarSyntaxKind::from_id(syntax_element.kind_id()),
                    Some(RustGrammarSyntaxKind::LetDeclaration | RustGrammarSyntaxKind::Parameter)
                )
                .then(|| syntax_element.child_by_field_name(RustGrammarField::Pattern.as_str()))
                .flatten()
            })
            .or_else(|| {
                (syntax_element.kind_id() == RustGrammarSyntaxKind::ImplItem.id())
                    .then(|| syntax_element.child_by_field_name(RustGrammarField::Type.as_str()))
                    .flatten()
                    .map(implemented_type)
            })
            .map(extract::byte_range)
            .transpose()
    }

    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(mut kind) = RustGrammarSyntaxKind::from_id(syntax_element.kind_id())
            .and_then(RustGrammarSyntaxKind::symbol_kind)
        else {
            return Ok(None);
        };
        let name = if kind == RustSymbolKind::LocalBinding {
            local_bindings::pattern_name(visited, text).map(str::to_owned)
        } else if kind == RustSymbolKind::ParameterBinding {
            local_bindings::parameter_name(visited, text).map(str::to_owned)
        } else if kind == RustSymbolKind::ShorthandBinding {
            local_bindings::shorthand_name(visited, text).map(str::to_owned)
        } else if matches!(
            kind,
            RustSymbolKind::TypeParameter
                | RustSymbolKind::LifetimeParameter
                | RustSymbolKind::ConstParameter
        ) {
            local_bindings::generic_name(visited, text).map(str::to_owned)
        } else {
            self.item_name(syntax_element, text).or_else(|| {
                if kind != RustSymbolKind::Closure {
                    return None;
                }
                let name = local_bindings::name(visited, text)?;
                kind = RustSymbolKind::LocalBinding;
                Some(name.to_owned())
            })
        };
        let Some(name) = name else {
            return Ok(None);
        };
        let visibility = match self.visibility_owner(visited, text) {
            VisibilityOwner::Own => Some(declared_visibility(visited, kind, text)),
            VisibilityOwner::Inherited(visibility) => Some(visibility),
            VisibilityOwner::Unknown => None,
        };
        let mut kinds = kind.kinds();
        if visibility == Some(RustVisibility::Public) {
            kinds.push(SymbolKind::Public);
        }
        if is_entrypoint(visited, kind, &name) {
            kinds.push(SymbolKind::Entrypoint);
        }
        let (documentation, documentation_ranges) =
            attachment::attached_documentation(visited, text)?;
        Ok(Some(Declaration {
            name,
            kind: if kind == RustSymbolKind::LocalBinding
                && local_bindings::explicit_mut(syntax_element)
            {
                RustSymbolKind::ExplicitLocalBinding.as_str()
            } else {
                kind.as_str()
            },
            kinds,
            visibility: visibility.as_ref().map(RustVisibility::authored),
            body_range: body_range(syntax_element, kind)?,
            documentation,
            documentation_ranges,
        }))
    }

    fn rust_structural_impl(&self, syntax_element: Node<'_>) -> bool {
        structural_impl(syntax_element)
    }

    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        match RustGrammarSyntaxKind::from_id(syntax_element.kind_id())? {
            RustGrammarSyntaxKind::ModItem
            | RustGrammarSyntaxKind::StructItem
            | RustGrammarSyntaxKind::EnumItem
            | RustGrammarSyntaxKind::TraitItem
            | RustGrammarSyntaxKind::TypeItem
            | RustGrammarSyntaxKind::AssociatedType
            | RustGrammarSyntaxKind::UnionItem
            | RustGrammarSyntaxKind::EnumVariant
            | RustGrammarSyntaxKind::FunctionItem
            | RustGrammarSyntaxKind::FunctionSignatureItem => {
                let name = syntax_element.child_by_field_name(RustGrammarField::Name.as_str())?;
                text.get(name.byte_range()).map(Into::into)
            }
            RustGrammarSyntaxKind::Block => {
                // Initializer blocks have their own item scope. In particular two
                // anonymous constants in one module do not share their local types.
                let mut ancestor = syntax_element.parent();
                while let Some(node) = ancestor {
                    match RustGrammarSyntaxKind::from_id(node.kind_id()) {
                        Some(
                            RustGrammarSyntaxKind::ConstItem
                            | RustGrammarSyntaxKind::StaticItem
                            | RustGrammarSyntaxKind::EnumVariant
                            | RustGrammarSyntaxKind::ArrayType
                            | RustGrammarSyntaxKind::ConstBlock,
                        ) => return Some(format!("@block{}", syntax_element.start_byte())),
                        Some(
                            RustGrammarSyntaxKind::FunctionItem
                            | RustGrammarSyntaxKind::ModItem
                            | RustGrammarSyntaxKind::ImplItem,
                        ) => break,
                        _ => ancestor = node.parent(),
                    }
                }
                None
            }
            RustGrammarSyntaxKind::LetDeclaration | RustGrammarSyntaxKind::ImplItem => {
                self.item_name(syntax_element, text)
            }
            _ => None,
        }
    }

    /// A declaration's start, extended over its attached outer attributes
    /// and outer doc comments so the whole declaration - not just the item
    /// syntax element - is what the symbol read returns.
    fn declaration_start(&self, visited: Visited<'_, '_>, text: &str) -> usize {
        local_bindings::pattern(visited.syntax_element()).map_or_else(
            || attachment::declaration_start(visited, text),
            |name| name.start_byte(),
        )
    }

    fn declaration_syntax_element<'tree>(&self, visited: Visited<'_, 'tree>) -> Node<'tree> {
        let item = visited.syntax_element();
        local_bindings::pattern(item).unwrap_or(item)
    }

    fn signature_start(&self, visited: Visited<'_, '_>, text: &str) -> usize {
        blanking::authored_start(text, self.declaration_syntax_element(visited).start_byte())
    }

    fn qualification_separator(&self) -> &'static str {
        "::"
    }

    fn walk_context(&self) -> Option<extract::WalkContext> {
        (!self.binding_macro).then(|| extract::WalkContext::Rust(self.traits.clone()))
    }

    /// An attribute and a comment belong to an item after them, wherever it stands.
    fn closes_block(&self, statement: Node<'_>) -> bool {
        !statement.is_extra()
            && !statement.is_error()
            && !matches!(
                RustGrammarSyntaxKind::from_id(statement.kind_id()),
                Some(
                    RustGrammarSyntaxKind::AttributeItem
                        | RustGrammarSyntaxKind::InnerAttributeItem
                )
            )
    }

    /// A macro the module defines can add bindings to the functions behind it.
    fn member_context(
        &self,
        owner: Node<'_>,
        body: Node<'_>,
        text: &str,
    ) -> Option<extract::MemberContext> {
        let divided = matches!(
            RustGrammarSyntaxKind::from_id(owner.kind_id()),
            Some(RustGrammarSyntaxKind::ModItem | RustGrammarSyntaxKind::ImplItem)
        ) && owner.child_by_field_name(RustGrammarField::Body.as_str()) == Some(body)
            && !crate::static_analysis::holds_binding_macro(body, text);
        divided.then(extract::MemberContext::default)
    }

    fn module_path(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<crate::RustModulePath>, RiftError> {
        if visited.syntax_element().kind_id() != RustGrammarSyntaxKind::ModItem.id() {
            return Ok(None);
        }
        attachment::module_path(visited, text).map(Some)
    }
}

pub(crate) fn rust_grammar() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}

pub(crate) fn parse_tree(
    parser: &mut Parser,
    text: &str,
    limits: SyntaxLimits,
    mut held: Option<&mut crate::HeldTree>,
) -> Option<tree_sitter::Tree> {
    let prepared = blanking::blank_unknown_keywords(text);
    let tree = crate::held_tree::parse(parser, prepared.as_ref(), limits, held.as_deref_mut())?;
    if matches!(prepared, std::borrow::Cow::Owned(_))
        && let Some(held) = held
    {
        held.leave_walk();
    }
    Some(tree)
}

pub(crate) fn rust_parser() -> Result<Parser, RiftError> {
    let language = rust_grammar();
    let mut parser = Parser::new();
    parser.set_language(&language).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(language.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    Ok(parser)
}

/// Refuses a query run [`RustQuery::captures`] refuses before it reads a tree.
fn admit_query(source: &str, captures_max: usize) -> Result<(), RiftError> {
    if captures_max == 0 {
        return errors::syntax::zero_limit().bound("captures_max").fail();
    }
    if source.len() > SOURCE_BYTES_MAX_DEFAULT {
        return errors::syntax::source_too_large()
            .source_bytes(source.len())
            .source_bytes_max(SOURCE_BYTES_MAX_DEFAULT)
            .fail();
    }
    Ok(())
}

/// Query that captures every Rust macro invocation, nested ones included.
const MACRO_INVOCATIONS: &str = "(macro_invocation) @invocation";

/// Ranges of every Rust macro invocation in `source`, in source order.
///
/// Uses the tree from extraction or reads the indexed source again after restoration.
pub(crate) fn macro_invocation_ranges(
    source: &str,
    tree: Option<&tree_sitter::Tree>,
    ranges_max: usize,
) -> Option<std::sync::Arc<[ByteRange]>> {
    static QUERY: OnceLock<Option<RustQuery>> = OnceLock::new();
    if ranges_max == 0 {
        return None;
    }
    if !source.contains('!') && tree.is_some_and(|tree| !tree.root_node().has_error()) {
        return Some(std::sync::Arc::from([]));
    }
    let query = QUERY
        .get_or_init(|| RustQuery::new(MACRO_INVOCATIONS).ok())
        .as_ref()?;
    let parsed;
    let tree = if let Some(tree) = tree {
        tree
    } else {
        parsed = parse_tree(
            &mut rust_parser().ok()?,
            source,
            SyntaxLimits::DEFAULT.for_index(),
            None,
        )?;
        &parsed
    };
    query
        .captures_in(tree, source, ranges_max)
        .ok()
        .map(|captures| captures.into_iter().map(|capture| capture.range).collect())
}

/// Ranges of the inner attributes `source` writes for its own module, in source order.
///
/// Uses the tree from extraction or reads the indexed source again after restoration.
pub(crate) fn inner_attribute_ranges(
    source: &str,
    tree: Option<&tree_sitter::Tree>,
) -> Option<Box<[ByteRange]>> {
    let parsed;
    let tree = if let Some(tree) = tree {
        tree
    } else {
        parsed = parse_tree(
            &mut rust_parser().ok()?,
            source,
            SyntaxLimits::DEFAULT.for_index(),
            None,
        )?;
        &parsed
    };
    let root = tree.root_node();
    root.children(&mut root.walk())
        .filter(|node| node.kind_id() == RustGrammarSyntaxKind::InnerAttributeItem.id())
        .map(|node| extract::byte_range(node).ok())
        .collect()
}

fn declaration_name(syntax_element: Node<'_>, text: &str) -> Option<String> {
    if syntax_element.kind_id() == RustGrammarSyntaxKind::ImplItem.id() {
        let ty = syntax_element.child_by_field_name(RustGrammarField::Type.as_str())?;
        return bounded_implementation(syntax_element, ty, text)
            .or_else(|| implemented_type_name(ty, text));
    }
    if syntax_element.kind_id() == RustGrammarSyntaxKind::LetDeclaration.id() {
        let value = syntax_element.child_by_field_name(RustGrammarField::Value.as_str())?;
        if value.kind_id() != RustGrammarSyntaxKind::ClosureExpression.id() {
            return None;
        }
        let name = syntax_element.child_by_field_name(RustGrammarField::Pattern.as_str())?;
        return text
            .get(name.byte_range())
            .filter(|name| {
                !RustKeyword::Placeholder.matches(name)
                    && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            })
            .map(str::to_owned);
    }
    let name = syntax_element
        .child_by_field_name(RustGrammarField::Name.as_str())
        .or_else(|| {
            (syntax_element.kind_id() == RustGrammarSyntaxKind::ImplItem.id())
                .then(|| syntax_element.child_by_field_name(RustGrammarField::Type.as_str()))
                .flatten()
                .map(implemented_type)
        })?;
    text.get(name.byte_range()).map(Into::into)
}

/// A bounded blanket implementation has no nominal declaration to share.
/// Keep the parameters and where clause with the trait so two blocks for
/// the same parameter have separate member names in one module.
fn bounded_implementation(item: Node<'_>, ty: Node<'_>, text: &str) -> Option<String> {
    use RustGrammarSyntaxKind as K;
    if ty.kind_id() != K::TypeIdentifier.id() {
        return None;
    }
    let name = text.get(ty.byte_range())?;
    let parameters = item.child_by_field_name("type_parameters")?;
    let parameter = parameters
        .named_children(&mut parameters.walk())
        .find(|parameter| {
            parameter.kind_id() == K::TypeParameter.id()
                && parameter
                    .child_by_field_name(RustGrammarField::Name.as_str())
                    .and_then(|node| text.get(node.byte_range()))
                    == Some(name)
        })?;
    if parameter.child_by_field_name("bounds").is_none()
        && !item
            .named_children(&mut item.walk())
            .any(|child| child.kind_id() == K::WhereClause.id())
    {
        return None;
    }
    implementation_header(item, ty, text)
}

/// Keep token spellings (including literal contents), dropping comments and
/// spacing between tokens. Use the same name for the item and its container.
fn implementation_header(item: Node<'_>, ty: Node<'_>, text: &str) -> Option<String> {
    let parameters = item.child_by_field_name("type_parameters");
    let implemented = item.child_by_field_name(RustGrammarField::Trait.as_str())?;
    let clause = item
        .named_children(&mut item.walk())
        .find(|child| child.kind_id() == RustGrammarSyntaxKind::WhereClause.id());
    let mut owner = String::from(RustKeyword::Impl.as_str());
    for part in [parameters, Some(implemented), Some(ty), clause]
        .into_iter()
        .flatten()
    {
        if part == ty {
            owner.push_str(" for ");
        } else if Some(part) != parameters {
            owner.push(' ');
        }
        let mut pending = vec![part];
        while let Some(node) = pending.pop() {
            if node.is_extra() {
                continue;
            }
            if node.child_count() == 0 {
                owner.push_str(text.get(node.byte_range())?);
            } else {
                let start = pending.len();
                pending.extend(node.children(&mut node.walk()));
                pending[start..].reverse();
            }
        }
    }
    Some(owner)
}

/// The type an `impl` block implements, without the generic arguments the
/// block applies to it: methods of `impl<T> Holder<T>` qualify through
/// `Holder`, the name the `struct` itself declares. Grouping parentheses keep
/// the wrapped type's owner, while a comma keeps a tuple distinct.
pub(crate) fn implemented_type(mut element: Node<'_>) -> Node<'_> {
    // Each step removes one type wrapper from the admitted syntax tree.
    loop {
        if element.kind_id() == RustGrammarSyntaxKind::GenericType.id() {
            let Some(inner) = element.child_by_field_name(RustGrammarField::Type.as_str()) else {
                return element;
            };
            element = inner;
        } else if element.kind_id() == RustGrammarSyntaxKind::TupleType.id() {
            let mut cursor = element.walk();
            if element
                .children(&mut cursor)
                .any(|child| child.kind_id() == RustGrammarSyntaxKind::Comma.id())
            {
                return element;
            }
            let mut children = element
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra());
            let Some(inner) = children.next() else {
                return element;
            };
            if children.next().is_some() {
                return element;
            }
            element = inner;
        } else {
            return element;
        }
    }
}

/// Structural owners retain reference mutability, array lengths and tuple element order.
/// Lifetimes and generic arguments do not change the declaration's logical owner name.
fn implemented_type_name(element: Node<'_>, text: &str) -> Option<String> {
    enum Part<'tree> {
        Type(Node<'tree>),
        ArrayEnd(Option<Node<'tree>>),
        Token(&'static str),
    }
    static KINDS: OnceLock<([u16; 6], [u16; 3])> = OnceLock::new();
    let (kinds, fields) = KINDS.get_or_init(|| {
        let grammar = rust_grammar();
        (
            [
                RustGrammarSyntaxKind::GenericType,
                RustGrammarSyntaxKind::ReferenceType,
                RustGrammarSyntaxKind::MutableSpecifier,
                RustGrammarSyntaxKind::ArrayType,
                RustGrammarSyntaxKind::TupleType,
                RustGrammarSyntaxKind::PointerType,
            ]
            .map(RustGrammarSyntaxKind::id),
            ["type", "length", "element"].map(|field| {
                grammar
                    .field_id_for_name(field)
                    .expect("pinned type field")
                    .get()
            }),
        )
    });
    let mut pending = vec![Part::Type(element)];
    let mut name = String::new();
    // Each part visits one type child or closes it, bounded by syntax depth.
    while let Some(part) = pending.pop() {
        match part {
            Part::Token(token) => name.push_str(token),
            Part::ArrayEnd(length) => {
                if let Some(length) = length {
                    name.push(';');
                    name.extend(text.get(length.byte_range())?.split_whitespace());
                }
                name.push(']');
            }
            Part::Type(element) => {
                let element = implemented_type(element);
                match element.kind_id() {
                    kind if kind == kinds[0] => {
                        pending.push(Part::Type(element.child_by_field_id(fields[0])?));
                    }
                    kind if kind == kinds[1] => {
                        name.push('&');
                        let mut cursor = element.walk();
                        if element
                            .named_children(&mut cursor)
                            .any(|child| child.kind_id() == kinds[2])
                        {
                            name.push_str("mut ");
                        }
                        pending.push(Part::Type(element.child_by_field_id(fields[0])?));
                    }
                    kind if kind == kinds[3] => {
                        name.push('[');
                        pending.push(Part::ArrayEnd(element.child_by_field_id(fields[1])));
                        pending.push(Part::Type(element.child_by_field_id(fields[2])?));
                    }
                    kind if kind == kinds[4] => {
                        let mut cursor = element.walk();
                        let elements = element
                            .named_children(&mut cursor)
                            .filter(|child| !child.is_extra())
                            .collect::<Vec<_>>();
                        name.push('(');
                        pending.push(Part::Token(")"));
                        if elements.len() == 1 {
                            pending.push(Part::Token(","));
                        }
                        for index in (0..elements.len()).rev() {
                            pending.push(Part::Type(elements[index]));
                            if index != 0 {
                                pending.push(Part::Token(","));
                            }
                        }
                    }
                    kind if kind == kinds[5] => {
                        // Raw pointers keep their published owner names, `*constT` and `*mutT`.
                        let mut cursor = element.walk();
                        let mut children = element.named_children(&mut cursor);
                        let mutable = children.any(|child| child.kind_id() == kinds[2]);
                        name.push_str(if mutable { "*mut" } else { "*const" });
                        pending.push(Part::Type(element.child_by_field_id(fields[0])?));
                    }
                    _ => name.extend(text.get(element.byte_range())?.split_whitespace()),
                }
            }
        }
    }
    Some(name)
}

/// A declaration's visibility: its `visibility_modifier`, or, for a `macro_rules!`
/// macro that carries no modifier, `pub` when `#[macro_export]` is attached.
fn declared_visibility(
    visited: Visited<'_, '_>,
    kind: RustSymbolKind,
    text: &str,
) -> RustVisibility {
    let authored = declaration_visibility(visited.syntax_element(), text);
    if kind == RustSymbolKind::Macro
        && authored == RustVisibility::Private
        && attachment::exports_macro(visited, text)
    {
        return RustVisibility::Public;
    }
    authored
}

fn declaration_visibility(syntax_element: Node<'_>, text: &str) -> RustVisibility {
    let mut cursor = syntax_element.walk();
    syntax_element
        .named_children(&mut cursor)
        .find(|child| child.kind_id() == RustGrammarSyntaxKind::VisibilityModifier.id())
        .and_then(|child| text.get(child.byte_range()))
        .map_or(RustVisibility::Private, RustVisibility::from_authored)
}

fn declaration_kinds(kind: RustSymbolKind, visibility: &RustVisibility) -> Vec<SymbolKind> {
    let mut kinds = kind.kinds();
    if visibility == &RustVisibility::Public {
        kinds.push(SymbolKind::Public);
    }
    kinds
}

/// Numeric grammar ids for the ancestor kinds [`is_file_scope`] checks,
/// resolved once from the pinned Tree-sitter Rust language so each
/// classification compares integers instead of syntax element-kind strings.
struct RustEnclosureKinds {
    module: u16,
    implementation: u16,
    trait_definition: u16,
    function: u16,
}

impl RustEnclosureKinds {
    /// Resolves every kind id this module reads from `language`.
    ///
    /// # Panics
    ///
    /// Panics when the pinned grammar has no syntax element kind by one of the named
    /// spellings: `id_for_node_kind` returning `0` means the grammar the
    /// runtime loaded no longer defines a kind this module depends on, a
    /// programmer/grammar-version error rather than a reachable runtime
    /// state.
    fn resolve(language: &tree_sitter::Language) -> Self {
        let mod_item = language.id_for_node_kind(RustGrammarSyntaxKind::ModItem.as_str(), true);
        let impl_item = language.id_for_node_kind(RustGrammarSyntaxKind::ImplItem.as_str(), true);
        let trait_item = language.id_for_node_kind(RustGrammarSyntaxKind::TraitItem.as_str(), true);
        let function_item =
            language.id_for_node_kind(RustGrammarSyntaxKind::FunctionItem.as_str(), true);
        assert!(
            mod_item != 0,
            "pinned Rust grammar must define syntax element kind: kind=mod_item"
        );
        assert!(
            impl_item != 0,
            "pinned Rust grammar must define syntax element kind: kind=impl_item"
        );
        assert!(
            trait_item != 0,
            "pinned Rust grammar must define syntax element kind: kind=trait_item"
        );
        assert!(
            function_item != 0,
            "pinned Rust grammar must define syntax element kind: kind=function_item"
        );
        Self {
            module: mod_item,
            implementation: impl_item,
            trait_definition: trait_item,
            function: function_item,
        }
    }
}

/// Returns the process-wide resolved [`RustEnclosureKinds`], computing it once.
fn rust_enclosure_kinds() -> &'static RustEnclosureKinds {
    static KINDS: OnceLock<RustEnclosureKinds> = OnceLock::new();
    KINDS.get_or_init(|| RustEnclosureKinds::resolve(&rust_grammar()))
}

/// Reports whether `syntax element` is a direct child of the source file's root scope:
/// no ancestor is a `mod_item`, `impl_item`, `trait_item`, or
/// `function_item`. Bounded by the parsed tree's depth, which
/// [`SyntaxLimits`] caps during extraction.
fn is_file_scope(visited: Visited<'_, '_>) -> bool {
    let kinds = rust_enclosure_kinds();
    let mut ancestor = visited.parent();
    while let Some(current) = ancestor {
        let kind_id = current.syntax_element().kind_id();
        if kind_id == kinds.module
            || kind_id == kinds.implementation
            || kind_id == kinds.trait_definition
            || kind_id == kinds.function
        {
            return false;
        }
        ancestor = current.parent();
    }
    true
}

/// Reports whether `syntax element` is a file-scope `fn main` - the binary
/// entrypoint - so [`SymbolKind::Entrypoint`] applies. A `main` nested in
/// a `mod`, an `impl`, a `trait`, or another `fn` never qualifies.
fn is_entrypoint(visited: Visited<'_, '_>, kind: RustSymbolKind, name: &str) -> bool {
    kind == RustSymbolKind::Function && RustStdName::Main.matches(name) && is_file_scope(visited)
}

/// The implementation part of one declaration: its grammar `body` or `value`
/// field's span. `None` when the kind declares no such field, or when this
/// syntax element omits it - a unit struct, a `mod name;`, a valueless trait constant.
fn body_range(
    syntax_element: Node<'_>,
    kind: RustSymbolKind,
) -> Result<Option<ByteRange>, RiftError> {
    if kind == RustSymbolKind::Closure {
        return syntax_element
            .child_by_field_name(RustGrammarField::Value.as_str())
            .and_then(|value| value.child_by_field_name(RustGrammarField::Body.as_str()))
            .map(extract::byte_range)
            .transpose();
    }
    let Some(field) = kind.body_field() else {
        return Ok(None);
    };
    let Some(body) = syntax_element.child_by_field_name(field.as_str()) else {
        return Ok(None);
    };
    extract::byte_range(body).map(Some)
}

pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    RustSymbolKind::parse(name).map(RustSymbolKind::as_str)
}

pub(crate) fn literal_function(
    source: &str,
    language: &Language,
    name_range: ByteRange,
    item_range: ByteRange,
    body_range: ByteRange,
    public: bool,
) -> Option<crate::SyntaxSymbol> {
    let name = source
        .get(usize::try_from(name_range.start).ok()?..usize::try_from(name_range.end).ok()?)?
        .to_owned();
    let visibility = if public {
        RustVisibility::Public
    } else {
        RustVisibility::Private
    };
    let declaration = extract::Declaration {
        name: name.clone(),
        kind: RustSymbolKind::Function.as_str(),
        kinds: declaration_kinds(RustSymbolKind::Function, &visibility),
        visibility: Some(visibility.authored()),
        body_range: Some(body_range),
        documentation: Vec::new(),
        documentation_ranges: Vec::new(),
    };
    let signatures = extract::callable_signature(&declaration, item_range, source, language)?;
    Some(crate::SyntaxSymbol {
        declaration_ordinal: 0,
        name: name.clone(),
        qualified_name: name,
        container: None,
        range: item_range,
        item_range,
        name_range: None,
        body_range: Some(body_range),
        attributes: std::sync::Arc::new(crate::SyntaxAttributes {
            kind: declaration.kind,
            syntax_element_kind: None,
            kinds: declaration.kinds,
            visibility: declaration.visibility,
            signatures: std::sync::Arc::from([signatures]),
            documentation: std::sync::Arc::from([]),
            documentation_ranges: Vec::new(),
            module_path: None,
            python_overload: None,
            rust_structural_impl: false,
            ecmascript_implicit_export: false,
        }),
    })
}

#[cfg(test)]
mod declaration_tests;
#[cfg(test)]
mod error_tests;

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_error::errors;

    use super::*;
    use crate::failure::position_overflow;

    fn text_at(text: &str, range: ByteRange) -> &str {
        let start = usize::try_from(range.start).expect("range starts within source");
        let end = usize::try_from(range.end).expect("range ends within source");
        &text[start..end]
    }

    fn path() -> ProjectPath {
        ProjectPath::new("src/lib.rs").expect("valid fixture path")
    }

    fn analyze(text: &str) -> SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::analyze").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("Rust fixture must parse")
    }

    #[test]
    fn empty_supertrait_bound_preserves_original_rust_source() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::empty_supertrait_bound_preserves_original_rust_source"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::empty_supertrait_bound_preserves_original_rust_source"
            )
            .to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("src/payload.rs").expect("Rust source path");
        let source = "pub trait Café: where for<'a> &'a Self: IntoIterator { fn open(&self); }";
        let provider = RustSyntaxProvider::default();
        let parsed = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::DEFAULT,
            )
            .expect("complete authored trait");
        assert!(!parsed.has_errors());
        assert_eq!(parsed.facts().source_identity(), Some(&fixture_file_key_1));
        let trait_symbol = parsed
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Café")
            .expect("authored trait");
        assert_eq!(trait_symbol.item_range.start, 0);
        assert_eq!(
            trait_symbol.item_range.end,
            u64::try_from(source.len()).expect("source bytes")
        );
        assert!(
            parsed
                .symbols()
                .iter()
                .any(|symbol| symbol.qualified_name == "Café::open")
        );
        let query =
            RustQuery::new("(trait_item name: (type_identifier) @name)").expect("trait query");
        let captures = query.captures(source, 2).expect("one trait name capture");
        assert_eq!(captures.len(), 1);
        let name = source.find("Café").expect("written name");
        let from = u64::try_from(name).expect("name offset");
        let to = u64::try_from(name + "Café".len()).expect("name end");
        assert_eq!(
            captures[0].range,
            crate::ByteRange {
                start: from,
                end: to
            }
        );

        let malformed = "pub trait Broken: where for<'a> &'a Self: { fn open(&self); }";
        let parsed = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: malformed,
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::DEFAULT,
            )
            .expect("retains a typed parse error");
        assert!(parsed.has_errors());
    }

    #[test]
    fn test_provider_extracts_nested_rust_declarations_and_byte_syntax_elements() {
        let text = "pub mod café {\r\npub(crate) struct Item;\r\nimpl Item { fn load() {} }\r\n}";
        let document = analyze(text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["café", "café::Item", "café::Item", "café::Item::load"]
        );
        assert_eq!(document.symbols()[0].visibility.as_deref(), Some("pub"));
        assert_eq!(
            document.symbols()[1].visibility.as_deref(),
            Some("pub(crate)")
        );
        assert_eq!(document.symbols()[3].visibility.as_deref(), Some("private"));
        assert_eq!(document.path(), &path());
        assert_eq!(document.language().name, "rust");
        let load = text.find("load").expect("fixture contains method") as u64;
        assert!(document.syntax_elements_at(load).len() >= 3);
        assert!(!document.has_errors());
    }

    #[test]
    fn test_legacy_try_macros_and_foreign_types_keep_authored_ranges() {
        let text = "unsafe extern \"C\" { pub type Opaque; fn f(); }\nfn run() { try!(f()); try { leaf(); } }";
        let document = analyze(text);
        assert!(!document.has_errors());
        let opaque = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Opaque")
            .expect("opaque type");
        let function = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "f")
            .expect("foreign function");
        assert_eq!(opaque.kind, "extern_type");
        assert_eq!(opaque.visibility.as_deref(), Some("pub"));
        assert_eq!(function.visibility.as_deref(), Some("private"));
        assert_eq!(
            text_at(text, function.name_range.expect("function range")),
            "f"
        );
        let static_facts = document.facts().static_facts().expect("Rust static facts");
        assert_eq!(
            static_facts
                .unsupported_bindings()
                .iter()
                .map(|range| text_at(text, *range))
                .collect::<Vec<_>>(),
            ["try!(f())"]
        );
        let query =
            RustQuery::new("(try_block) @block (macro_invocation macro: (identifier) @macro)")
                .expect("Rust query");
        assert_eq!(
            query
                .captures(text, 8)
                .expect("grammar captures")
                .iter()
                .map(|capture| (capture.name.as_str(), text_at(text, capture.range)))
                .collect::<Vec<_>>(),
            [("macro", "try"), ("block", "try { leaf(); }")]
        );
        assert!(analyze("fn broken() { try!(leaf() }").has_errors());
    }

    #[test]
    fn test_module_path_absence_is_recorded_only_for_module_declarations() {
        let document = analyze("mod ordinary; pub fn run() {} mod inline {} ");
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Absent)
        );
        assert_eq!(document.symbols()[1].module_path, None);
        assert_eq!(
            document.symbols()[2].module_path,
            Some(crate::RustModulePath::Absent)
        );
    }

    #[test]
    fn test_module_path_literal_keeps_original_content_across_blank_lines() {
        for (attribute, written) in [
            ("#[path = \"mapped.rs\"]", "mapped.rs"),
            ("#[path = r#\"mapped.rs\"#]", "mapped.rs"),
            ("#[path = \"../mapped.rs\"]", "../mapped.rs"),
            ("#[path = \"./mapped.rs\"]", "./mapped.rs"),
        ] {
            let text = format!("{attribute}\n\n// ordinary comment\npub mod child;");
            let document = analyze(&text);
            let symbol = &document.symbols()[0];
            let Some(crate::RustModulePath::Literal { path, range }) = &symbol.module_path else {
                panic!("actual module path literal must be captured");
            };
            assert_eq!(path, written);
            assert_eq!(text_at(&text, *range), written);
            assert!(range.end <= symbol.item_range.start);
            assert!(range.end <= symbol.range.start);
            assert_eq!(text_at(&text, symbol.item_range), "pub mod child;");
            assert_eq!(document.path(), &self::path());
        }
    }

    #[test]
    fn test_module_path_source_file_applies_each_dot_segment() {
        for (folder, written, expected) in [
            ("src/bin", "../tool.rs", Some("src/tool.rs")),
            ("src/bin", "./tool.rs", Some("src/bin/tool.rs")),
            ("src/bin/", "a/../../tool.rs", Some("src/tool.rs")),
            ("", "tool.rs", Some("tool.rs")),
            ("src", "../../tool.rs", None),
        ] {
            let file = crate::RustModulePath::source_file(folder, written);
            assert_eq!(
                file.as_ref().map(rift_core::ProjectPath::as_str),
                expected,
                "{folder} {written}"
            );
        }
    }

    #[test]
    fn test_module_path_unsupported_or_conflicting_attributes_stay_unknown() {
        for attribute in [
            "#[path = \"\"]",
            "#[path = \"..\"]",
            "#[path = \"below//shared.rs\"]",
            "#[path = \"/shared.rs\"]",
            "#[path = \"mapped\\u{2e}rs\"]",
            "#[path = \"one.rs\"]\n#[path = \"two.rs\"]",
            "#[path = \"same.rs\"]\n#[path = \"same.rs\"]",
            "#[custom_module]",
        ] {
            let text = format!("{attribute}\n\nmod child;");
            let document = analyze(&text);
            assert!(!document.has_errors(), "{attribute}");
            let symbol = &document.symbols()[0];
            assert_eq!(
                symbol.module_path,
                Some(crate::RustModulePath::Unknown),
                "{attribute}"
            );
            assert_eq!(text_at(&text, symbol.item_range), "mod child;");
            assert_eq!(document.path(), &self::path());
        }
    }

    #[test]
    fn test_module_path_known_builtin_attributes_do_not_create_a_path() {
        let document = analyze("#[cfg(feature = \"present\")]\n\n#[allow(dead_code)]\nmod child;");
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Absent)
        );
    }

    #[test]
    fn test_module_path_rustfmt_skip_keeps_only_bare_outer_attribute() {
        let text = "#[rustfmt :: skip]\nmod child;";
        let document = analyze(text);
        let symbol = &document.symbols()[0];
        assert_eq!(symbol.module_path, Some(crate::RustModulePath::Absent));
        assert_eq!(text_at(text, symbol.item_range), "mod child;");

        for attribute in [
            "other::skip",
            "rustfmt::transform",
            "rustfmt::skip()",
            "rustfmt::skip = \"value\"",
            "cfg_attr(active, rustfmt::skip)",
        ] {
            let document = analyze(&format!("#[{attribute}]\nmod child;"));
            assert_eq!(
                document.symbols()[0].module_path,
                Some(crate::RustModulePath::Unknown),
                "{attribute}"
            );
        }
    }

    #[test]
    fn test_module_path_accepts_only_the_checked_test_deprecation_note() {
        let document = analyze(
            r#"#[cfg_attr(not(test), deprecated(note = "Use the other path."))] mod child;"#,
        );
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Absent)
        );
        for attribute in [
            r#"cfg_attr(feature = "alternate", deprecated(note = "message"))"#,
            r#"cfg_attr(not(test), tool::deprecated(note = "message"))"#,
            r#"cfg_attr(not(test), deprecated(note = concat!("message")))"#,
            r#"cfg_attr(not(test), deprecated(note = "message"), transform)"#,
        ] {
            let document = analyze(&format!("#[{attribute}] mod child;"));
            assert_eq!(
                document.symbols()[0].module_path,
                Some(crate::RustModulePath::Unknown),
                "{attribute}"
            );
        }
    }

    #[test]
    fn test_module_path_conditional_lints_do_not_create_a_path() {
        for attribute in [
            "cfg_attr(test, allow(dead_code))",
            "cfg_attr(not(test), expect(dead_code, reason = \"kept\"))",
            "cfg_attr(all(unix, feature = \"on\"), warn(unused), deny(path_statements),)",
            "cfg_attr(test, allow(dead_code), doc = \"The path of a child.\")",
            "cfg_attr(test, cfg_attr(unix, allow(dead_code)), deny(unused))",
            "cfg_attr(test, cfg_attr(unix, cfg_attr(docsrs, doc = r\"Child.\")))",
        ] {
            for text in [
                format!("#[{attribute}]\nmod child;"),
                format!("mod inline {{ #![{attribute}] mod child; }}"),
            ] {
                assert_eq!(
                    analyze(&text).symbols()[0].module_path,
                    Some(crate::RustModulePath::Absent),
                    "{text}"
                );
            }
        }
        for attribute in [
            "cfg_attr(test, allow(dead_code), macro_use)",
            "cfg_attr(test, cfg_attr(unix, macro_use))",
            "cfg_attr(test, cfg_attr(unix, allow(dead_code)), custom)",
            "cfg_attr(test, cfg_attr[unix, allow(dead_code)])",
            "cfg_attr(test, cfg_attr(unix))",
            "cfg_attr(test, doc = concat!(\"a\", \"b\"))",
            "cfg_attr(test, allow(dead_code), custom)",
            "cfg_attr(test, custom::allow(dead_code))",
            "cfg_attr(test, allow[dead_code])",
            "cfg_attr(allow(dead_code))",
        ] {
            assert_eq!(
                analyze(&format!("#[{attribute}]\nmod child;")).symbols()[0].module_path,
                Some(crate::RustModulePath::Unknown),
                "{attribute}"
            );
        }
    }

    #[test]
    fn test_module_path_inner_attributes_preserve_unknown_path_state() {
        for text in [
            "mod outer { #![path = \"custom\"] mod child; }",
            "mod outer { #![cfg_attr(feature = \"other\", path = \"custom\")] mod child; }",
            "mod outer { #![custom] mod child; }",
        ] {
            let document = analyze(text);
            assert!(!document.has_errors(), "{text}");
            let outer = document
                .symbols()
                .iter()
                .find(|symbol| symbol.name == "outer")
                .expect("retained inline module");
            assert_eq!(outer.module_path, Some(crate::RustModulePath::Unknown));
            assert!(outer.body_range.is_some());
            let start = usize::try_from(outer.item_range.start).expect("fixture start");
            let end = usize::try_from(outer.item_range.end).expect("fixture end");
            assert_eq!(&text[start..end], text);
            assert!(
                document
                    .symbols()
                    .iter()
                    .any(|symbol| symbol.qualified_name == "outer::child")
            );
        }
        let document = analyze("mod outer { #![allow(dead_code)] mod child; }");
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Absent)
        );
    }

    #[test]
    fn test_module_path_literal_refuses_owning_path_byte_bound() {
        let path = "a".repeat(rift_core::constants::PROJECT_PATH_BYTES_MAX + 1);
        let document = analyze(&format!("#[path = \"{path}\"]\nmod child;"));
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Unknown)
        );
    }

    #[test]
    fn test_document_container_names_the_containing_scope_or_none_at_top_level() {
        let text = "pub mod café {\npub struct Item;\nimpl Item { fn load() {} }\n}";
        let document = analyze(text);
        let containers = document
            .symbols()
            .iter()
            .map(|symbol| symbol.container.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            containers,
            [None, Some("café"), Some("café"), Some("café::Item")]
        );
    }

    /// The qualified name the index holds for a method of a generic `impl`
    /// block, beside the one it holds for a method of a plain block: both
    /// qualify through the implemented type's own name, so the generic
    /// arguments the block applies never reach a method's address, and each
    /// method's container names the `struct` that declares the type.
    #[test]
    fn test_a_generic_impl_qualifies_its_methods_through_the_implemented_type() {
        let text = "pub struct Holder<Store> {\n    store: Store,\n}\n\n\
                    pub struct Plain;\n\n\
                    impl<Store: Clone> Holder<Store> {\n    pub fn run(&self) {}\n}\n\n\
                    impl Plain {\n    pub fn run(&self) {}\n}\n";
        let document = analyze(text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "Holder",
                "Holder::Store#generic0",
                "Holder::store",
                "Plain",
                "Holder",
                "Holder::Store#generic1",
                "Holder::run",
                "Holder::run::self#parameter0",
                "Plain",
                "Plain::run",
                "Plain::run::self#parameter0"
            ]
        );
        let containers = document
            .symbols()
            .iter()
            .map(|symbol| symbol.container.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            containers,
            [
                None,
                Some("Holder"),
                Some("Holder"),
                None,
                None,
                Some("Holder"),
                Some("Holder"),
                Some("Holder::run"),
                None,
                Some("Plain"),
                Some("Plain::run")
            ]
        );
    }

    #[test]
    fn implemented_type_syntax_marks_structural_owners_and_survives_restore() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::implemented_type_syntax_marks_structural_owners_and_survives_restore"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for (parameters, self_type, structural) in [
            ("", "Task", false),
            ("<T>", "Task<T>", false),
            ("<T>", "module::Task<T>", false),
            ("<T>", "(module::Task<T>)", false),
            ("<T>", "&T", true),
            ("<T>", "&mut T", true),
            ("<T>", "(T,)", true),
            ("<T>", "[T]", true),
            ("<T>", "[T; 2]", true),
            ("<T>", "fn() -> T", true),
            ("<T>", "for<'a> fn(&'a T)", true),
            ("<T>", "*const T", true),
            ("<T>", "*mut T", true),
            ("", "dyn A + B", true),
            ("", "!", true),
        ] {
            let source = format!("impl{parameters} Out for {self_type} {{}}");
            let document = analyze(&source);
            assert!(!document.has_errors(), "{self_type}: grammar accepts impl");
            let facts = document.into_facts();
            let encoded = facts.encode().expect("encoded impl facts");
            let restored = crate::SyntaxFacts::decode(
                &source,
                fixture_file_key_1.clone(),
                SyntaxLimits::default(),
                &encoded,
            )
            .expect("restored impl facts");
            for symbols in [facts.symbols(), restored.symbols()] {
                let implementation = symbols
                    .iter()
                    .find(|symbol| symbol.kind == "impl_item")
                    .expect("impl symbol");
                assert_eq!(
                    implementation.is_rust_structural_impl(),
                    structural,
                    "{self_type}"
                );
            }
        }
    }

    #[test]
    fn test_document_kind_words_cover_every_declaration_kind() {
        let text = "fn f() {}\nstruct S;\nenum E { V }\ntrait T {}\ntype A = u8;\n\
                    const C: u8 = 0;\nstatic G: u8 = 0;\nmod m {}\nmacro_rules! q { () => {}; }";
        let document = analyze(text);
        let kinds = document
            .symbols()
            .iter()
            .map(|symbol| symbol.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "function",
                "struct",
                "enum",
                "variant",
                "trait",
                "type_alias",
                "constant",
                "static",
                "module",
                "macro",
            ]
        );
    }

    /// A callable declaration with a body renders one signature whose `display` is the
    /// header text - the source from the item's own start to where the body begins, trimmed
    /// of trailing whitespace - and carries the document's language.
    #[test]
    fn test_a_function_with_a_body_renders_one_signature_from_its_header() {
        let document = analyze("pub fn compute(x: i32) -> i32 {\n    x\n}\n");
        let function = &document.symbols()[0];
        assert_eq!(function.signatures.len(), 1);
        assert_eq!(
            function.signatures[0].display,
            "pub fn compute(x: i32) -> i32"
        );
        assert_eq!(function.signatures[0].language.name, "rust");
    }

    /// A kind the grammar declares no `Callable` kind for never renders a signature, even
    /// when it carries a `body_range` - a struct's braces are not a callable implementation.
    #[test]
    fn test_a_non_callable_declaration_with_a_body_range_renders_no_signature() {
        let document = analyze("pub struct Beacon { field: u8 }\n");
        assert!(document.symbols()[0].signatures.is_empty());
    }

    /// Every function in a file renders its own signature; nothing bleeds between them.
    #[test]
    fn test_every_function_in_a_document_renders_its_own_signature() {
        let document = analyze("pub fn one() {}\npub fn two(x: u8) -> u8 { x }\n");
        let signatures: Vec<&str> = document
            .symbols()
            .iter()
            .filter(|symbol| symbol.kinds.contains(&SymbolKind::Callable))
            .map(|symbol| symbol.signatures[0].display.as_str())
            .collect();
        assert_eq!(signatures, ["pub fn one()", "pub fn two(x: u8) -> u8"]);
    }

    /// A trait method without a body and a function in an `extern` block are
    /// declarations: each qualifies through its trait or the file, and renders
    /// its signature from its own text without the closing `;`.
    #[test]
    fn test_a_bodyless_function_declares_and_renders_its_own_text_as_signature() {
        let document = analyze(
            "pub trait Iterator {\n    type Item;\n    \
             fn next(&mut self) -> Option<Self::Item>;\n    \
             fn count(self) -> usize { 0 }\n}\n\
             unsafe extern \"C\" {\n    fn abs(x: i32) -> i32;\n}\n",
        );
        let functions = document
            .symbols()
            .iter()
            .filter(|symbol| symbol.kind == "function")
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.body_range.is_some(),
                    symbol.signatures[0].display.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            functions,
            [
                (
                    "Iterator::next",
                    false,
                    "fn next(&mut self) -> Option<Self::Item>"
                ),
                ("Iterator::count", true, "fn count(self) -> usize"),
                ("abs", false, "fn abs(x: i32) -> i32"),
            ]
        );
    }

    /// Each enum variant declares a `variant` qualified by its enum, with the
    /// documentation attached to it and no signature.
    #[test]
    fn test_an_enum_variant_qualifies_through_its_enum() {
        let document = analyze(
            "pub enum Option<T> {\n    /// No value.\n    None,\n    \
             #[stable]\n    Some(T),\n    Pair { left: T, right: T },\n}\n",
        );
        let variants = document
            .symbols()
            .iter()
            .filter(|symbol| symbol.kind == "variant")
            .collect::<Vec<_>>();
        let names = variants
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Option::None", "Option::Some", "Option::Pair"]);
        assert_eq!(variants[0].documentation[0].text, "No value.");
        assert!(variants.iter().all(|symbol| symbol.signatures.is_empty()));
        assert_eq!(variants[0].kinds, [SymbolKind::Variant, SymbolKind::Public]);
        assert_eq!(variants[0].visibility.as_deref(), Some("pub"));
    }

    /// The const-trait forms the pinned grammar lacks parse without an error
    /// once blanked, the methods inside them keep their container, and a
    /// signature still shows the authored `[const]`.
    #[test]
    fn test_const_trait_forms_parse_and_keep_their_containers() {
        let text = "pub struct Plain;\n\
                    const impl Default for Plain {\n    fn default() -> Self { Plain }\n}\n\
                    impl const Clone for Plain {\n    fn clone(&self) -> Self { Plain }\n}\n\
                    const unsafe impl Send for Plain {}\n\
                    pub const trait Measure {\n    fn size(&self) -> usize;\n}\n\
                    pub fn call<F: [const] FnOnce() -> u8>(f: F) -> u8 { f() }\n\
                    pub fn old<F: ~const FnOnce() -> u8>(f: F) -> u8 { f() }\n\
                    pub fn closure() -> u8 { let f = const || 1; f() }\n";
        let unblanked = rust_parser()
            .expect("grammar loads")
            .parse(text, None)
            .expect("a tree");
        assert!(unblanked.root_node().has_error());
        let document = analyze(text);
        assert!(!document.has_errors());
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "Plain",
                "Plain",
                "Plain::default",
                "Plain",
                "Plain::clone",
                "Plain::clone::self#parameter0",
                "Plain",
                "Measure",
                "Measure::size",
                "Measure::size::self#parameter0",
                "call",
                "call::F#generic0",
                "call::f#parameter0",
                "old",
                "old::F#generic0",
                "old::f#parameter0",
                "closure",
                "closure::f",
            ]
        );
        let call = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "call")
            .expect("call declaration");
        assert_eq!(
            call.signatures[0].display,
            "pub fn call<F: [const] FnOnce() -> u8>(f: F) -> u8"
        );
    }

    /// Each item of a foreign block may be `safe`, which the pinned grammar lacks. What a
    /// reader is shown of it has the keyword, and its documentation stays attached.
    #[test]
    fn safe_items_of_a_foreign_block_parse() {
        let text = "unsafe extern \"C\" {\n    pub safe fn outside(value: u8) -> u8;\n    \
                    /// Shown.\n    safe fn inner();\n    pub safe static LIMIT: u8;\n    \
                    safe static LOW: u8;\n    unsafe fn raw();\n}\n\
                    pub fn after() {\n    let safe = 1;\n}\n";
        let document = analyze(text);
        assert!(!document.has_errors());
        let declared = |name: &str| {
            let mut symbols = document.symbols().iter();
            symbols
                .find(|symbol| symbol.qualified_name == name)
                .unwrap_or_else(|| panic!("{name} is declared"))
        };
        for name in ["raw", "after", "after::safe#0"] {
            declared(name);
        }
        for (name, authored) in [
            ("outside", "pub safe fn outside(value: u8) -> u8;"),
            ("inner", "/// Shown.\n    safe fn inner();"),
            ("LIMIT", "pub safe static LIMIT: u8;"),
            ("LOW", "safe static LOW: u8;"),
        ] {
            assert_eq!(text_at(text, declared(name).range), authored);
        }
        assert_eq!(declared("inner").signatures[0].display, "safe fn inner()");
        assert_eq!(declared("inner").documentation.len(), 1);
        let outside = declared("outside");
        assert_eq!(outside.visibility.as_deref(), Some("pub"));
        assert_eq!(
            outside.signatures[0].display,
            "pub safe fn outside(value: u8) -> u8"
        );
    }

    #[test]
    fn attached_documentation_ranges_name_original_comment_bytes() {
        let text = "/// First line.\n/// Second line.\n#[inline]\npub fn serve() {}\n";
        let document = analyze(text);
        let ranges = &document.symbols()[0].documentation_ranges;
        assert_eq!(
            ranges
                .iter()
                .map(|range| text_at(text, *range))
                .collect::<Vec<_>>(),
            ["/// First line.\n", "/// Second line.\n"]
        );
        assert!(ranges[1].end < document.symbols()[0].item_range.start);
    }

    #[test]
    fn test_document_exported_macro_is_public_and_a_bare_macro_is_private() {
        let document = analyze(
            "#[macro_export]\nmacro_rules! shown { () => {}; }\n\
             #[macro_export(local_inner_macros)]\nmacro_rules! local { () => {}; }\n\
             #[macro_export (/* comment */ local_inner_macros, )]\n\n\
             // comment\nmacro_rules! across_comment { () => {}; }\n\
             #[cfg_attr(any(), macro_export(local_inner_macros))]\n\
             macro_rules! conditional { () => {}; }\n\
             macro_rules! hidden { () => {}; }\n",
        );
        let visibilities = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.visibility.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            visibilities,
            [
                ("shown", Some("pub")),
                ("local", Some("pub")),
                ("across_comment", Some("pub")),
                ("conditional", Some("private")),
                ("hidden", Some("private")),
            ]
        );
        assert!(
            document.symbols()[..3]
                .iter()
                .all(|symbol| symbol.kinds.contains(&SymbolKind::Public))
        );
        assert!(
            document.symbols()[3..]
                .iter()
                .all(|symbol| !symbol.kinds.contains(&SymbolKind::Public))
        );
    }

    #[test]
    fn test_document_kinds_render_kind_categories_and_public_visibility() {
        let document =
            analyze("pub fn f() {}\ntype A = u8;\nmod m {}\nmacro_rules! q { () => {}; }");
        let kinds = document
            .symbols()
            .iter()
            .map(|symbol| symbol.kinds.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                vec![SymbolKind::Value, SymbolKind::Callable, SymbolKind::Public],
                vec![SymbolKind::Type, SymbolKind::Alias],
                vec![SymbolKind::Namespace, SymbolKind::Module],
                vec![SymbolKind::Macro],
            ]
        );
    }

    /// Every declaration kind whose grammar declares a body or value field
    /// carries `body_range`; a kind or syntax element without one carries `None`.
    #[test]
    fn test_document_body_range_present_exactly_where_the_grammar_declares_one() {
        let text = "fn f() { 1; }\nstruct S { x: u8 }\nstruct Unit;\nenum E { A }\n\
                    trait T { fn t(&self); }\nmod m { fn inner() {} }\nmod declared;\n\
                    const C: u8 = 7;\nstatic G: u8 = 9;\ntype A = u8;\n\
                    macro_rules! q { () => {}; }";
        let document = analyze(text);
        let spans = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.body_range.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            [
                ("f", true),
                ("S", true),
                ("x", false),
                ("Unit", false),
                ("E", true),
                ("A", false),
                ("T", true),
                ("t", false),
                ("self", false),
                ("m", true),
                ("inner", true),
                ("declared", false),
                ("C", true),
                ("G", true),
                ("A", false),
                ("q", false),
            ]
        );
        let function = &document.symbols()[0];
        let body = function.body_range.expect("fn f owns a body");
        let start = usize::try_from(body.start).expect("fixture span fits usize");
        let end = usize::try_from(body.end).expect("fixture span fits usize");
        assert_eq!(&text[start..end], "{ 1; }");
    }

    #[test]
    fn test_provider_syntax_element_kinds_classify_declaration_expression_statement_and_comment() {
        let provider = RustSyntaxProvider::default();
        assert_eq!(
            provider.syntax_element_kinds("function_item"),
            [SyntaxKind::Declaration, SyntaxKind::Definition]
        );
        assert_eq!(
            provider.syntax_element_kinds("binary_expression"),
            [SyntaxKind::Expression]
        );
        assert_eq!(
            provider.syntax_element_kinds("expression_statement"),
            [SyntaxKind::Statement]
        );
        assert_eq!(
            provider.syntax_element_kinds("line_comment"),
            [SyntaxKind::Comment]
        );
        assert_eq!(
            provider.syntax_element_kinds("attribute_item"),
            [SyntaxKind::Annotation]
        );
        assert_eq!(
            provider.syntax_element_kinds("inner_attribute_item"),
            [SyntaxKind::Annotation]
        );
        assert_eq!(provider.syntax_element_kinds("identifier"), []);
    }

    #[test]
    fn test_provider_declares_language() {
        let provider = RustSyntaxProvider::default();
        assert_eq!(provider.language().name, "rust");
        assert_eq!(provider.language().dialect, None);
    }

    #[test]
    fn test_query_adapter_owns_capture_vocabulary_and_bounds() {
        let query = RustQuery::new("(function_item name: (identifier) @rift.name)")
            .expect("valid Rust query");
        assert_eq!(query.capture_names(), &["rift.name"]);
        assert!(query.has_capture("rift.name"));
        assert!(!query.has_capture("rift.missing"));
        let captures = query
            .captures("fn first() {} fn second() {}", 2)
            .expect("capture bound accepts both functions");
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0].name, "rift.name");
        assert_eq!(
            query
                .captures("fn first() {} fn second() {}", 1)
                .expect_err("capture overflow must fail")
                .slug(),
            rift_error::errors::syntax::too_many_captures::SLUG
        );
        assert_eq!(
            RustQuery::new("(missing_syntax_element) @rift.name")
                .expect_err("invalid syntax element kind must fail")
                .slug(),
            rift_error::errors::syntax::invalid_query::SLUG
        );
    }

    #[test]
    fn test_provider_reports_malformed_tree_without_dropping_facts() {
        let document = analyze("fn broken( {");
        assert!(document.has_errors());
        assert!(!document.syntax_elements().is_empty());
    }

    #[test]
    fn test_provider_enforces_source_syntax_element_depth_and_positive_limits() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_provider_enforces_source_syntax_element_depth_and_positive_limits"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_provider_enforces_source_syntax_element_depth_and_positive_limits"
            )
            .to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        assert_eq!(
            SyntaxLimits::new(0, 1, 1).expect_err("zero limit").slug(),
            rift_error::errors::syntax::zero_limit::SLUG,
        );
        let source_error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() {}",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::new(3, 10, 10).expect("positive limits"),
            )
            .expect_err("source bound");
        assert_eq!(
            source_error.slug(),
            rift_error::errors::syntax::source_too_large::SLUG
        );

        let syntax_element_error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() {}",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::new(100, 1, 10).expect("positive limits"),
            )
            .expect_err("syntax element bound");
        assert_eq!(
            syntax_element_error.slug(),
            rift_error::errors::syntax::too_many_syntax_elements::SLUG
        );

        let depth_error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() { { 1 } }",
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::new(100, 20, 1).expect("positive limits"),
            )
            .expect_err("depth bound");
        assert_eq!(
            depth_error.slug(),
            rift_error::errors::syntax::too_deep::SLUG
        );
    }

    #[test]
    fn rust_symbol_kinds_round_trip_and_reject_unknown() {
        for kind in RustSymbolKind::VARIANTS {
            assert_eq!(RustSymbolKind::parse(kind.as_str()), Some(*kind));
            assert!(kind.matches(kind.as_str()));
            assert!(!kind.matches("unknown Rust symbol kind"));
        }
        assert_eq!(RustSymbolKind::parse("unknown Rust symbol kind"), None);
    }

    #[test]
    fn rust_grammar_kinds_round_trip_text_and_ids_and_reject_unknown() {
        let grammar = rust_grammar();
        for kind in RustGrammarSyntaxKind::VARIANTS {
            assert_eq!(RustGrammarSyntaxKind::parse(kind.as_str()), Some(*kind));
            assert_eq!(grammar.node_kind_for_id(kind.id()), Some(kind.as_str()));
            assert_eq!(RustGrammarSyntaxKind::from_id(kind.id()), Some(*kind));
        }
        assert_eq!(RustGrammarSyntaxKind::parse("unknown Rust node kind"), None);
        let unknown_id = u16::try_from(grammar.node_kind_count()).expect("grammar fits kind IDs");
        assert_eq!(RustGrammarSyntaxKind::from_id(unknown_id), None);
    }

    #[test]
    fn test_grammar_syntax_element_kind_round_trips_and_rejects_unknown() {
        for kind in RustGrammarSyntaxKind::VARIANTS.iter().copied() {
            assert_eq!(
                kind.as_str()
                    .parse::<RustGrammarSyntaxKind>()
                    .expect("known kind"),
                kind
            );
        }
        let error = "flumph_item"
            .parse::<RustGrammarSyntaxKind>()
            .expect_err("unknown kind");
        assert_eq!(
            error.slug(),
            errors::syntax::unknown_syntax_element_kind::SLUG
        );
        assert_eq!(
            error.context().collect::<Vec<_>>(),
            vec![("syntax_element_kind", "flumph_item".to_owned())]
        );
    }

    #[test]
    fn test_visibility_from_authored_distinguishes_public_and_restricted() {
        assert_eq!(RustVisibility::from_authored("pub"), RustVisibility::Public);
        assert_eq!(
            RustVisibility::from_authored("pub(super)"),
            RustVisibility::Restricted("pub(super)".into())
        );
    }

    #[test]
    fn test_zero_limit_error_names_offending_bound_and_configuration_site() {
        let cases = [
            (SyntaxLimits::new(0, 1, 1), "source_bytes_max"),
            (SyntaxLimits::new(1, 0, 1), "syntax_elements_max"),
            (SyntaxLimits::new(1, 1, 0), "syntax_depth_max"),
        ];
        for (result, bound) in cases {
            let error = result.expect_err("zero bound");
            assert_eq!(error.slug(), errors::syntax::zero_limit::SLUG);
            assert_eq!(
                error.context().collect::<Vec<_>>(),
                vec![("bound", bound.to_owned())]
            );
        }
        let query = RustQuery::new("(function_item) @rift.item").expect("valid Rust query");
        let error = query
            .captures("fn a() {}", 0)
            .expect_err("zero captures_max");
        assert_eq!(error.slug(), errors::syntax::zero_limit::SLUG);
        assert_eq!(
            error.context().collect::<Vec<_>>(),
            vec![("bound", "captures_max".to_owned())]
        );
    }

    #[test]
    fn test_source_too_large_error_reports_sizes_path_and_limit_origin() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_source_too_large_error_reports_sizes_path_and_limit_origin"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() {}",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::new(3, 10, 10).expect("positive limits"),
            )
            .expect_err("source bound");
        assert_eq!(error.slug(), errors::syntax::source_too_large::SLUG);
        assert_eq!(
            error.context().collect::<Vec<_>>(),
            vec![
                ("path", "src/lib.rs".to_owned()),
                ("source_bytes", "9".to_owned()),
                ("source_bytes_max", "3".to_owned()),
            ]
        );
        let query = RustQuery::new("(function_item) @rift.item").expect("valid Rust query");
        let oversized = "a".repeat(SOURCE_BYTES_MAX_DEFAULT + 1);
        let error = query.captures(&oversized, 1).expect_err("oversized source");
        assert_eq!(error.slug(), errors::syntax::source_too_large::SLUG);
        assert_eq!(
            error.context().collect::<Vec<_>>(),
            vec![
                ("source_bytes", (SOURCE_BYTES_MAX_DEFAULT + 1).to_string()),
                ("source_bytes_max", SOURCE_BYTES_MAX_DEFAULT.to_string()),
            ]
        );
    }

    #[test]
    fn test_tree_bound_errors_report_path_and_configured_limit() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_tree_bound_errors_report_path_and_configured_limit"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_tree_bound_errors_report_path_and_configured_limit"
            )
            .to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        let syntax_element_error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() {}",
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::new(100, 1, 10).expect("positive limits"),
            )
            .expect_err("syntax element bound");
        assert_eq!(
            syntax_element_error.slug(),
            errors::syntax::too_many_syntax_elements::SLUG
        );
        assert!(
            syntax_element_error
                .context()
                .any(|(key, value)| key == "path" && value == "src/lib.rs")
        );
        assert!(
            syntax_element_error
                .context()
                .any(|(key, value)| key == "syntax_elements_max" && value == "1")
        );
        assert!(syntax_element_error.to_string().contains("src/lib.rs"));

        let depth_error = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text: "fn x() { { 1 } }",
                    identity: Some(&fixture_file_key_2),
                },
                SyntaxLimits::new(100, 20, 1).expect("positive limits"),
            )
            .expect_err("depth bound");
        assert_eq!(depth_error.slug(), errors::syntax::too_deep::SLUG);
        assert!(
            depth_error
                .context()
                .any(|(key, value)| key == "path" && value == "src/lib.rs")
        );
        assert!(
            depth_error
                .context()
                .any(|(key, value)| key == "syntax_depth_max" && value == "1")
        );
        assert!(depth_error.to_string().contains("src/lib.rs"));
    }

    #[test]
    fn test_query_errors_report_line_reason_and_capture_limit() {
        let error = RustQuery::new("(missing_syntax_element) @rift.name")
            .expect_err("invalid syntax element kind");
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(error.slug(), errors::syntax::invalid_query::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "line_number" && value == "1")
        );
        let query = RustQuery::new("(function_item name: (identifier) @rift.name)")
            .expect("valid Rust query");
        let error = query
            .captures("fn first() {} fn second() {}", 1)
            .expect_err("capture overflow");
        assert_eq!(error.slug(), errors::syntax::too_many_captures::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "captures_max" && value == "1")
        );
    }

    #[test]
    fn test_invalid_query_reason_covers_every_tree_sitter_error_kind() {
        use tree_sitter::QueryErrorKind;
        let cases = [
            ("(((", QueryErrorKind::Syntax),
            (
                "(function_item flumph: (identifier) @x)",
                QueryErrorKind::Field,
            ),
            ("((function_item) @x (#eq? @y @y))", QueryErrorKind::Capture),
            ("((function_item) @x (#eq?))", QueryErrorKind::Predicate),
            ("(identifier (identifier))", QueryErrorKind::Structure),
        ];
        for (query, kind) in cases {
            let error = RustQuery::new(query).expect_err("query must be rejected");
            assert_eq!(error.slug(), errors::syntax::invalid_query::SLUG);
            assert_eq!(
                std::error::Error::source(&error)
                    .expect("invalid query carries tree-sitter source")
                    .downcast_ref::<tree_sitter::QueryError>()
                    .expect("query source is tree-sitter QueryError")
                    .kind,
                kind,
                "classifies {query}"
            );
        }
    }

    #[test]
    fn test_runtime_only_errors_render_full_context() {
        let language = rust_grammar();
        let grammar = errors::syntax::incompatible_grammar()
            .grammar_abi_version(language.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error();
        assert_eq!(grammar.slug(), errors::syntax::incompatible_grammar::SLUG);
        assert!(
            grammar
                .context()
                .any(|(key, _)| key == "grammar_abi_version")
        );
        let cancelled = errors::syntax::parse_cancelled().path(path()).error();
        assert_eq!(cancelled.slug(), errors::syntax::parse_cancelled::SLUG);
        assert_eq!(
            cancelled.context().collect::<Vec<_>>(),
            vec![("path", "src/lib.rs".to_owned())]
        );
        let cancelled_query = errors::syntax::parse_cancelled().error();
        assert_eq!(
            cancelled_query.slug(),
            errors::syntax::parse_cancelled::SLUG
        );
        assert_eq!(cancelled_query.context().count(), 0);
        let mut parser = rust_parser().expect("pinned grammar loads");
        let tree = parser.parse("fn x() {}", None).expect("fixture parses");
        let overflow = position_overflow(
            tree.root_node(),
            u32::try_from(u64::MAX).expect_err("u64::MAX exceeds u32"),
        );
        assert_eq!(overflow.slug(), errors::syntax::position_overflow::SLUG);
        assert!(std::error::Error::source(&overflow).is_some());
        assert!(
            overflow
                .context()
                .any(|(key, _)| key == "syntax_element_kind")
        );
    }

    #[test]
    fn test_unknown_syntax_element_kind_and_zero_limit_report_code_and_context() {
        let unknown = "bogus"
            .parse::<RustGrammarSyntaxKind>()
            .expect_err("unregistered kind");
        assert_eq!(
            unknown.slug(),
            errors::syntax::unknown_syntax_element_kind::SLUG
        );
        assert_eq!(
            unknown.context().collect::<Vec<_>>(),
            vec![("syntax_element_kind", "bogus".to_owned())]
        );
        let zero = SyntaxLimits::new(0, 1, 1).expect_err("zero source bound");
        assert_eq!(zero.slug(), errors::syntax::zero_limit::SLUG);
        assert_eq!(
            zero.context().collect::<Vec<_>>(),
            vec![("bound", "source_bytes_max".to_owned())]
        );
    }

    #[test]
    fn test_file_scope_main_carries_the_entrypoint_kind() {
        let document = analyze("fn main() {}\n");
        let main = &document.symbols()[0];
        assert_eq!(main.name, "main");
        assert!(main.kinds.contains(&SymbolKind::Entrypoint));
    }

    #[test]
    fn test_main_nested_in_a_module_does_not_carry_the_entrypoint_kind() {
        let document = analyze("mod tests {\n    fn main() {}\n}\n");
        let main = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "main");
        let main = main.expect("fixture declares a nested main");
        assert!(!main.kinds.contains(&SymbolKind::Entrypoint));
    }

    #[test]
    fn test_a_method_named_main_does_not_carry_the_entrypoint_kind() {
        let document = analyze("struct S;\nimpl S {\n    fn main(&self) {}\n}\n");
        let main = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "main");
        let main = main.expect("fixture declares a method named main");
        assert!(!main.kinds.contains(&SymbolKind::Entrypoint));
    }

    #[test]
    fn test_a_trait_default_main_does_not_carry_the_entrypoint_kind() {
        let document = analyze("trait Runs {\n    fn main() {}\n}\n");
        let main = document
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "main");
        let main = main.expect("fixture declares a trait default method named main");
        assert!(!main.kinds.contains(&SymbolKind::Entrypoint));
    }

    #[test]
    fn test_documentation_cfg_attributes_keep_original_module_path_facts() {
        for (prefix, body) in [
            (
                "#[cfg_attr(docsrs, doc(cfg(feature = \"rt\")))]\n",
                "pub mod task;",
            ),
            ("#[cfg_attr(docsrs, doc(hidden))]\r\n", "mod child;"),
            (
                "",
                "mod inline { #![cfg_attr(docsrs, doc(hidden))] mod child; }",
            ),
        ] {
            let text = format!("{prefix}{body}");
            let document = analyze(&text);
            assert!(!document.has_errors());
            let symbol = &document.symbols()[0];
            assert_eq!(symbol.module_path, Some(crate::RustModulePath::Absent));
            assert_eq!(text_at(&text, symbol.item_range), body);
        }
        let text = "#[path = \"mapped.rs\"]\n#[cfg_attr(docsrs, doc(hidden))]\nmod child;";
        let document = analyze(text);
        let Some(crate::RustModulePath::Literal { path, range }) =
            &document.symbols()[0].module_path
        else {
            panic!("original literal path survives documentation attribute");
        };
        assert_eq!(path.as_str(), "mapped.rs");
        assert_eq!(text_at(text, *range), "mapped.rs");
    }

    #[test]
    fn test_documentation_cfg_attributes_keep_conditional_path_evidence_separate() {
        for attribute in [
            "cfg_attr(docsrs, doc(hidden), path = \"other.rs\")",
            "cfg_attr(docsrs, doc(hidden), macro_use)",
            "cfg_attr(docsrs, doc(hidden), custom)",
            "cfg_attr(docsrs, path = \"other.rs\")",
            "cfg_attr(feature = \"rt\", doc(hidden))",
            "cfg_attr(docsrs, doc(include_str!(\"other.rs\")))",
            "cfg_attr(docsrs, doc[hidden])",
            "cfg_attr(docsrs, doc(hidden);)",
            "cfg_attr(docsrs, doc(hidden),)",
        ] {
            for text in [
                format!("#[{attribute}]\nmod child;"),
                format!("mod inline {{ #![{attribute}] mod child; }}"),
            ] {
                let document = analyze(&text);
                let state = &document.symbols()[0].module_path;
                if text.starts_with("#[") && attribute.contains("path =") {
                    let Some(crate::RustModulePath::Conditional { attributes }) = state else {
                        panic!("expected conditional path metadata: {text}");
                    };
                    assert_eq!(attributes.len(), 1, "{text}");
                    assert_eq!(text_at(&text, attributes[0]), format!("#[{attribute}]"));
                } else {
                    assert_eq!(state, &Some(crate::RustModulePath::Unknown), "{text}");
                }
            }
        }
        let attribute = format!(
            "#[cfg_attr(docsrs, doc({}))]",
            "hidden,".repeat(rift_core::constants::PROJECT_PATH_BYTES_MAX)
        );
        let document = analyze(&format!("{attribute}\nmod child;"));
        assert_eq!(
            document.symbols()[0].module_path,
            Some(crate::RustModulePath::Unknown)
        );
    }
}
