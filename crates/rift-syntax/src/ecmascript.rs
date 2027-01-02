//! The ECMAScript declaration rules the JavaScript and TypeScript providers share.
//!
//! tree-sitter-typescript extends tree-sitter-javascript, so one rules
//! module reads all three pinned grammars: the JavaScript grammar resolves
//! the core declaration kinds, and the two TypeScript grammars extend that
//! table with their own. Kind and field ids are resolved once per grammar
//! ([`EcmaScriptKinds`]); the walk compares integers.
//!
//! Decisions this module fixes for the family:
//! - Qualified names join with `.`, the member access spelling
//!   (`Router.route`), the way `rust` joins with `::`.
//! - The `Public` kind marks a declaration the module exports. An `export`
//!   statement wrapping a declaration adds it, and so does an export naming a
//!   module-scope declaration: `a` and `b` in `export { a, b as c }`, `a` in
//!   `export default a` and the TypeScript `export = a`, and the declarations
//!   a `module.exports = a`, `module.exports = { a, b: c }`,
//!   `module.exports.name = a`, or `exports.name = a` assignment names. The
//!   declaration keeps its own name. A method written in an object literal
//!   the module exports whole (`export default { .. }`, `export = { .. }`,
//!   `module.exports = { .. }`) is exported too.
//! - Exports are read from the module's top-level statements: an assignment
//!   nested in a block or a function marks nothing. A re-export
//!   (`export { x } from './y'`, `export * from './y'`) names another
//!   module's declarations, so it marks none here. A function in a
//!   literal property assignment (`exports.run = function () {}`) retains the
//!   property binding and the original function source. A class or any other
//!   value but `void 0` declares the property it is assigned to
//!   (`exports.limit = 10`), under `exports` when a declaration at module scope
//!   has that name (`exports.limit`). A recorded top-level binding carries `Public` in a file without
//!   ECMAScript module syntax. A named function expression keeps its local name
//!   inside its own body. An anonymous `module.exports` function or class has
//!   the export name `default`.
//! - A module-scope name bound to the exported object
//!   (`var app = exports = module.exports = {}`) is the module's default
//!   export, and a function assigned to its member is exported with it.
//! - `export` is not a visibility spelling: the `visibility` field carries
//!   only an authored `accessibility_modifier` (`public`, `private`,
//!   `protected`), and stays `None` everywhere else.
//! - A `variable_declarator` under a `lexical_declaration` or
//!   `variable_declaration` declares a `variable`; an arrow function
//!   assigned to one is that variable, named by the declarator, and carries
//!   the `Callable` contribution. A destructuring declarator declares one
//!   `variable` per name its pattern binds, each spanning its own name.
//! - A function, a method, and a variable named by an identifier open a
//!   scope, as a class does: a local or a method of an object literal
//!   qualifies under the declaration holding it (`outer.local`,
//!   `options.open`), never at module scope.
//! - A function assigned to a literal member declares a method when its
//!   receiver uniquely resolves to a local variable, function, or class.
//!   A prototype method belongs to its local function or class. Declarations
//!   in the method body keep that method's qualified name as their owner.
//! - A class field and a constructor parameter property declare a
//!   `property` of the class; an enum member declares an `enum_member` of
//!   the enum. The anonymous class `export default class { .. }` declares a
//!   class named `default`, the name the module exports it under.
//! - A computed member key names its method by the key expression's own
//!   bytes, so a name can run to any length.
//! - A declaration's complete span starts at the statement carrying it - the
//!   `export_statement`, or the `lexical_declaration` or `variable_declaration`
//!   holding it as its first declarator - and extends over the `JSDoc`
//!   comments directly attached before that statement. A decorator belongs
//!   to the declaration it qualifies: a child of the declared syntax element, or, for a
//!   TypeScript method, a sibling written before it that starts its span.
//! - A `method_signature` or `property_signature` declares a `method` or a
//!   `property` inside an interface, class, or type literal, qualified by the
//!   declaration containing it (`Array.map`, `Options.size`).
//! - `documentation` carries those attached `JSDoc` blocks, nearest last,
//!   joined by a line break, with the `/**`, `*/`, and leading `*` markers
//!   stripped and `@` tags kept as written. A `//` or `/* */` comment is not
//!   documentation, and it stops the walk, as a blank line does. A
//!   `Signature` renders for a callable declaration from `body_range` and the
//!   `Callable` kind, and a bodyless one, an overload or a member signature,
//!   renders its own text.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use rift_core::ProjectPath;
use rift_core::line::{LINE_FEED, LineEnding, lines_inclusive, without_ending};
use rift_error::errors;
use rift_protocol::read::{Documentation, DocumentationFormat, Language, SymbolKind, SyntaxKind};

mod callback_parameters;
mod checked_parameters;
mod commonjs;
pub(crate) use commonjs::commonjs_class_export_initializations;
mod conditional_type_members;
mod inline_import_types;
pub(crate) use inline_import_types::{documented_type_parser, parse_documented_type};
mod keys;
mod members;
mod overload_parameters;
mod property_selectors;
pub(crate) mod recovery;
mod returned_functions;
mod scoped_function_parameters;
mod shorthand_parameters;
mod text;
pub(crate) mod type_parameters;
mod type_signature_parameters;
mod variance;
mod wrapped_parameters;

pub(crate) use conditional_type_members::check as checked_conditional_type_members;
pub use inline_import_types::CheckedInlineTypeImport;
pub(crate) use inline_import_types::check as checked_inline_import_types;
pub use keys::{ecmascript_property_name, ecmascript_qualified_name};
pub use property_selectors::{CheckedKeyofBound, CheckedPropertySelector};
pub(crate) use property_selectors::{check as checked_property_selectors, closed_keyof_members};
pub use text::{
    EcmaScriptDirective, EcmaScriptDocTag, EcmaScriptExtension, EcmaScriptKeyword,
    EcmaScriptModuleOption, EcmaScriptNodeKind, EcmaScriptObjectMember, EcmaScriptPackageCondition,
    EcmaScriptPredefinedType, EcmaScriptSyntheticKind, EcmaScriptToken, EcmaScriptWellKnownName,
};
pub(crate) use wrapped_parameters::arrow_body_with_wrapped_parameters;

use crate::ShippedLanguage;
use tree_sitter::{Node, Parser};

use crate::document::{ByteRange, SyntaxDocument, SyntaxExportBinding, SyntaxExportKind};
use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::failure::RiftError;
use crate::provider::{SyntaxLimits, SyntaxSource};

/// Binding patterns a destructuring declarator holds its names through:
/// every name inside one is bound.
const BINDING_PATTERN_KINDS: &[EcmaScriptNodeKind] = &[
    EcmaScriptNodeKind::ObjectPattern,
    EcmaScriptNodeKind::ArrayPattern,
    EcmaScriptNodeKind::RestPattern,
];
/// Patterns with a default, `a = b`; only their left side binds.
const DEFAULT_PATTERN_KINDS: &[EcmaScriptNodeKind] = &[
    EcmaScriptNodeKind::AssignmentPattern,
    EcmaScriptNodeKind::ObjectAssignmentPattern,
];
/// The method name a class constructor carries.
const CONSTRUCTOR_NAME: &str = EcmaScriptWellKnownName::Constructor.as_str();
/// The name a module exports its default export under, which an anonymous
/// default class declares as.
const DEFAULT_EXPORT_NAME: &str = EcmaScriptKeyword::Default.as_str();
/// Qualification of declarations in an authored augmentation of the global scope.
pub(crate) const GLOBAL_AUGMENTATION_NAME: &str = EcmaScriptWellKnownName::Global.as_str();
/// Grammar spelling of the anonymous `=` token, the one direct token that
/// separates the TypeScript `export = value` form from every other `export`.
const EQUALS_TOKEN: &str = EcmaScriptToken::Equals.as_str();
/// The variable naming the running module, `module` in `module.exports`.
const MODULE_VARIABLE: &str = EcmaScriptWellKnownName::Module.as_str();
/// The property of `module`, and the variable, holding a module's exports:
/// `module.exports`, `exports.name`.
const EXPORTS_NAME: &str = EcmaScriptWellKnownName::Exports.as_str();
/// Opens a `JSDoc` block: a block comment whose first delimiter carries a second `*`.
const JSDOC_OPEN: &str = EcmaScriptToken::JsDocOpen.as_str();
/// Closes every block comment, a `JSDoc` block included.
const BLOCK_COMMENT_CLOSE: &str = EcmaScriptToken::BlockCommentClose.as_str();
/// Leads each continuation line inside a `JSDoc` block.
const JSDOC_LINE_MARKER: char = '*';

/// ECMAScript declaration kind emitted by the JavaScript and TypeScript
/// providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcmaScriptSymbolKind {
    /// Function declaration, generator, or bodyless signature.
    Function,
    /// Object value declared by resolution.
    Object,
    /// Class.
    Class,
    /// Method inside a class body, or a method signature inside an interface
    /// or class body (TypeScript).
    Method,
    /// Named variable declarator.
    Variable,
    /// Interface (TypeScript).
    Interface,
    /// Enumeration (TypeScript).
    Enum,
    /// Type alias (TypeScript).
    TypeAlias,
    /// Namespace (TypeScript).
    Namespace,
    /// Property signature inside an interface or class body (TypeScript).
    Property,
    /// Class field, or a constructor parameter property (TypeScript). It
    /// carries the `property` kind word, the same declaration a property
    /// signature names, and belongs to its class.
    ClassProperty,
    /// Field kind carried by external ECMAScript symbol facts.
    Field,
    /// Member of an enumeration (TypeScript).
    EnumMember,
}

impl EcmaScriptSymbolKind {
    /// The kind word this declaration kind carries on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Function => "function",
            Self::Class => "class",
            Self::Method => "method",
            Self::Variable => "variable",
            Self::Interface => "interface",
            Self::Enum => "enum",
            Self::TypeAlias => "type_alias",
            Self::Namespace => "namespace",
            Self::Property | Self::ClassProperty => "property",
            Self::Field => "field",
            Self::EnumMember => "enum_member",
        }
    }

    /// Recognizes the declaration kind word carried by syntax facts.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            text if Self::Field.matches(text) => Some(Self::Field),
            text if Self::Function.matches(text) => Some(Self::Function),
            text if Self::Class.matches(text) => Some(Self::Class),
            text if Self::Variable.matches(text) => Some(Self::Variable),
            text if Self::Method.matches(text) => Some(Self::Method),
            text if Self::Interface.matches(text) => Some(Self::Interface),
            text if Self::TypeAlias.matches(text) => Some(Self::TypeAlias),
            text if Self::Object.matches(text) => Some(Self::Object),
            text if Self::Enum.matches(text) => Some(Self::Enum),
            text if Self::EnumMember.matches(text) => Some(Self::EnumMember),
            text if Self::Namespace.matches(text) => Some(Self::Namespace),
            text if Self::Property.matches(text) => Some(Self::Property),
            _ => None,
        }
    }

    /// Whether `text` is this declaration kind word.
    #[inline]
    #[must_use]
    pub fn matches(self, text: &str) -> bool {
        text == self.as_str()
    }

    /// Portable kinds for this kind, before an export adds `Public`.
    fn kinds(self) -> Vec<SymbolKind> {
        match self {
            Self::Function | Self::Method => vec![SymbolKind::Value, SymbolKind::Callable],
            Self::Class | Self::Interface | Self::Enum => vec![SymbolKind::Type],
            Self::TypeAlias => vec![SymbolKind::Type, SymbolKind::Alias],
            Self::Variable | Self::Property | Self::Object => vec![SymbolKind::Value],
            Self::ClassProperty | Self::Field => vec![SymbolKind::Value, SymbolKind::Member],
            Self::EnumMember => vec![SymbolKind::Variant],
            Self::Namespace => vec![SymbolKind::Namespace],
        }
    }

    /// The grammar field spanning this kind's implementation part. Every
    /// kind declares one; a syntax element that omits it - a bodyless signature, a
    /// valueless declarator - carries no body range.
    const fn body_field(self) -> EcmaScriptGrammarField {
        match self {
            Self::Function
            | Self::Class
            | Self::Method
            | Self::Interface
            | Self::Enum
            | Self::Namespace => EcmaScriptGrammarField::Body,
            Self::Variable
            | Self::TypeAlias
            | Self::Property
            | Self::ClassProperty
            | Self::Field
            | Self::EnumMember
            | Self::Object => EcmaScriptGrammarField::Value,
        }
    }

    /// Whether declarations inside this kind qualify under its name. A
    /// callable and a variable open one too, so a local or a method of an
    /// object literal files under the declaration holding it, never at
    /// module scope.
    const fn opens_scope(self) -> bool {
        matches!(
            self,
            Self::Class
                | Self::Namespace
                | Self::Interface
                | Self::Enum
                | Self::Function
                | Self::Method
                | Self::Variable
                | Self::Property
                | Self::ClassProperty
                | Self::Field
                | Self::TypeAlias
        )
    }
}

/// Grammar field this module reads, common to all three pinned grammars.
#[derive(Debug, Clone, Copy)]
enum EcmaScriptGrammarField {
    /// `name` field on declaration syntax elements.
    Name,
    /// `body` field on block-bodied declaration syntax elements.
    Body,
    /// `value` field on `variable_declarator`, `type_alias_declaration`,
    /// `pair`, and a default `export_statement`.
    Value,
    /// `source` field on an `export_statement` that re-exports another module.
    Source,
    /// Exported name of an aliased export specifier.
    Alias,
    /// `left` field on an `assignment_expression`, and on a pattern with a
    /// default.
    Left,
    /// `right` field on an `assignment_expression`.
    Right,
    /// `object` field on a `member_expression`, `module` in `module.exports`.
    Object,
    /// `property` field on a `member_expression`, `exports` in `module.exports`,
    /// and the name of a JavaScript `field_definition`.
    Property,
}

/// What an assignment's left side exports, ordered so an assignment chain
/// keeps the widest target it passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ExportTarget {
    /// `module.exports.name` or `exports.name`: one export, taken from a
    /// declaration the value names.
    Property,
    /// `module.exports`: the module's whole export, a declaration name or an
    /// object literal.
    Module,
}

/// TypeScript namespace and module grammar ids.
#[derive(Debug)]
struct ModuleScopeKinds {
    /// `internal_module` and `module`: the declarations whose bodies scope their members.
    declarations: [u16; 2],
    /// `declaration` field on an `export_statement` that wraps a declaration.
    declaration: NonZeroU16,
}

/// Numeric grammar ids for every kind and field this module reads, resolved
/// once per pinned grammar so each walk decision compares integers.
#[derive(Debug)]
pub(crate) struct EcmaScriptKinds {
    /// Public grammar ids include aliases. Several ids can have the same spelling.
    nodes: Box<[Option<EcmaScriptNodeKind>]>,
    /// Declaration table: the grammar kind id beside the symbol kind it
    /// declares. The two TypeScript grammars extend the JavaScript core.
    declarations: Vec<(u16, EcmaScriptSymbolKind)>,
    lexical_declaration: u16,
    variable_declaration: u16,
    export_statement: u16,
    identifier: u16,
    literal_property: [u16; 2],
    comment: u16,
    decorator: u16,
    /// `Some` on the TypeScript grammars; the JavaScript grammar spells no
    /// accessibility.
    accessibility_modifier: Option<u16>,
    ambient_declaration: Option<u16>,
    /// `Some` on the TypeScript grammars, which declare namespaces and modules.
    module_scopes: Option<ModuleScopeKinds>,
    global_namespace: Option<u16>,
    global_token: Option<u16>,
    function_type: Option<u16>,
    type_annotation: Option<u16>,
    /// Type positions inside executable code besides annotations: generic parameters,
    /// type arguments and value assertions such as `as` and `satisfies`.
    value_type_positions: Vec<u16>,
    declaration_type: Option<NonZeroU16>,
    /// Member signature kinds: declarations only inside an interface or a
    /// class body, since a type literal spells them too. Empty on the
    /// JavaScript grammar.
    member_signatures: Vec<u16>,
    /// The bodies a member signature declares in: `interface_body` and
    /// `class_body`. Empty on the JavaScript grammar.
    member_bodies: Vec<u16>,
    program: u16,
    export_clause: u16,
    export_specifier: u16,
    namespace_export: u16,
    default_token: u16,
    star_token: u16,
    type_tokens: Vec<u16>,
    equals_token: u16,
    namespace_token: Option<u16>,
    expression_statement: u16,
    assignment_expression: u16,
    member_expression: u16,
    object_literal: u16,
    shorthand_property_identifier: u16,
    pair: u16,
    key: NonZeroU16,
    static_token: u16,
    catch_clause: u16,
    for_in: u16,
    loop_kind: NonZeroU16,
    parameter: NonZeroU16,
    parenthesized: u16,
    name: NonZeroU16,
    body: NonZeroU16,
    value: NonZeroU16,
    source: NonZeroU16,
    alias: NonZeroU16,
    left: NonZeroU16,
    right: NonZeroU16,
    object: NonZeroU16,
    property: NonZeroU16,
    /// `abstract_class_declaration` and `abstract_method_signature`; empty on
    /// the JavaScript grammar.
    abstract_declarations: Vec<u16>,
    /// The class expression an anonymous `export default class` holds.
    class_expression: u16,
    /// Function expressions that make the variable holding one callable.
    function_values: Vec<u16>,
    /// Expressions that hold the same value as their operand: a type assertion first,
    /// then `as`, `satisfies` and a non-null mark. Empty on the JavaScript grammar.
    value_assertions: Vec<u16>,
    /// `Some` on the TypeScript grammars.
    enum_body: Option<u16>,
    property_identifier: u16,
    method_definition: u16,
    /// The body a class member sits in.
    class_body: u16,
    /// A class `static { ... }` block, where `this` is the class.
    class_static_block: u16,
    /// A function declaration, where `this` is an instance of the function.
    function_declaration: u16,
    /// Non-arrow function expressions and generator declarations: each binds its own
    /// `this`.
    receiver_resets: Vec<u16>,
    /// Constructor parameters that can declare a property; empty on the
    /// JavaScript grammar.
    formal_parameter_kinds: Vec<u16>,
    /// The `readonly` token a parameter property can carry.
    readonly_token: Option<u16>,
    /// `pattern` field on a parameter; `None` on the JavaScript grammar.
    pattern: Option<NonZeroU16>,
    /// `...name`, a rest parameter's pattern.
    rest_pattern: u16,
    /// A function's parameter list.
    formal_parameters: u16,
    variable_declarator: u16,
    binding_patterns: Vec<u16>,
    pair_pattern: u16,
    default_patterns: Vec<u16>,
    shorthand_property_identifier_pattern: u16,
}

impl EcmaScriptKinds {
    /// Resolves the JavaScript grammar's declaration vocabulary.
    ///
    /// # Panics
    ///
    /// Panics when the pinned grammar no longer defines a kind or field this
    /// module depends on - a grammar-version error, not a reachable
    /// operating state.
    pub(crate) fn resolve_javascript(language: &tree_sitter::Language) -> Self {
        use EcmaScriptNodeKind as Kind;

        let mut kinds = Self::resolve_core(language);
        kinds.declarations.push((
            kind_id(language, Kind::FieldDefinition.as_str()),
            EcmaScriptSymbolKind::ClassProperty,
        ));
        kinds
    }

    fn core_declarations(language: &tree_sitter::Language) -> Vec<(u16, EcmaScriptSymbolKind)> {
        vec![
            (
                kind_id(language, EcmaScriptNodeKind::FunctionDeclaration.as_str()),
                EcmaScriptSymbolKind::Function,
            ),
            (
                kind_id(
                    language,
                    EcmaScriptNodeKind::GeneratorFunctionDeclaration.as_str(),
                ),
                EcmaScriptSymbolKind::Function,
            ),
            (
                kind_id(language, EcmaScriptNodeKind::ClassDeclaration.as_str()),
                EcmaScriptSymbolKind::Class,
            ),
            (
                kind_id(language, EcmaScriptNodeKind::MethodDefinition.as_str()),
                EcmaScriptSymbolKind::Method,
            ),
            (
                kind_id(language, EcmaScriptNodeKind::VariableDeclarator.as_str()),
                EcmaScriptSymbolKind::Variable,
            ),
            (
                kind_id(language, EcmaScriptNodeKind::Pair.as_str()),
                EcmaScriptSymbolKind::Property,
            ),
            (
                kind_id(
                    language,
                    EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str(),
                ),
                EcmaScriptSymbolKind::Property,
            ),
        ]
    }

    fn node_kinds(language: &tree_sitter::Language) -> Box<[Option<EcmaScriptNodeKind>]> {
        (0..language.node_kind_count())
            .map(|index| {
                let id = u16::try_from(index).expect("grammar ids fit in u16");
                language
                    .node_kind_for_id(id)
                    .and_then(EcmaScriptNodeKind::parse)
            })
            .collect()
    }

    /// Resolves the vocabulary every pinned ECMAScript grammar shares.
    fn resolve_core(language: &tree_sitter::Language) -> Self {
        use EcmaScriptNodeKind as Kind;
        let node_id = |kind: Kind| kind_id(language, kind.as_str());
        Self {
            nodes: Self::node_kinds(language),
            declarations: Self::core_declarations(language),
            lexical_declaration: node_id(Kind::LexicalDeclaration),
            variable_declaration: node_id(Kind::VariableDeclaration),
            export_statement: node_id(Kind::ExportStatement),
            identifier: node_id(Kind::Identifier),
            literal_property: [node_id(Kind::String), node_id(Kind::StringFragment)],
            comment: node_id(Kind::Comment),
            decorator: node_id(Kind::Decorator),
            accessibility_modifier: None,
            ambient_declaration: None,
            module_scopes: None,
            global_namespace: None,
            global_token: None,
            function_type: None,
            type_annotation: None,
            value_type_positions: Vec::new(),
            declaration_type: None,
            member_signatures: Vec::new(),
            member_bodies: Vec::new(),
            program: node_id(Kind::Program),
            export_clause: node_id(Kind::ExportClause),
            export_specifier: node_id(Kind::ExportSpecifier),
            namespace_export: node_id(Kind::NamespaceExport),
            default_token: token_id(language, EcmaScriptKeyword::Default.as_str()),
            star_token: token_id(language, EcmaScriptToken::Star.as_str()),
            type_tokens: Vec::new(),
            equals_token: token_id(language, EQUALS_TOKEN),
            namespace_token: None,
            expression_statement: node_id(Kind::ExpressionStatement),
            assignment_expression: node_id(Kind::AssignmentExpression),
            member_expression: node_id(Kind::MemberExpression),
            object_literal: node_id(Kind::Object),
            shorthand_property_identifier: node_id(Kind::ShorthandPropertyIdentifier),
            pair: node_id(Kind::Pair),
            key: field_id(language, "key"),
            static_token: token_id(language, EcmaScriptKeyword::Static.as_str()),
            catch_clause: kind_id(language, EcmaScriptNodeKind::CatchClause.as_str()),
            for_in: kind_id(language, EcmaScriptNodeKind::ForInStatement.as_str()),
            loop_kind: field_id(language, "kind"),
            parameter: field_id(language, "parameter"),
            parenthesized: node_id(Kind::ParenthesizedExpression),
            name: field_id(language, "name"),
            body: field_id(language, "body"),
            value: field_id(language, "value"),
            source: field_id(language, "source"),
            alias: field_id(language, "alias"),
            left: field_id(language, "left"),
            right: field_id(language, "right"),
            object: field_id(language, "object"),
            property: field_id(language, "property"),
            abstract_declarations: Vec::new(),
            class_expression: node_id(Kind::Class),
            function_values: [
                Kind::ArrowFunction.as_str(),
                Kind::FunctionExpression.as_str(),
                Kind::GeneratorFunction.as_str(),
            ]
            .map(|kind| kind_id(language, kind))
            .to_vec(),
            value_assertions: [
                EcmaScriptNodeKind::TypeAssertion.as_str(),
                EcmaScriptNodeKind::AsExpression.as_str(),
                EcmaScriptNodeKind::SatisfiesExpression.as_str(),
                EcmaScriptNodeKind::NonNullExpression.as_str(),
            ]
            .into_iter()
            .map(|kind| language.id_for_node_kind(kind, true))
            .filter(|id| *id != 0)
            .collect(),
            enum_body: None,
            property_identifier: node_id(Kind::PropertyIdentifier),
            method_definition: node_id(Kind::MethodDefinition),
            class_body: node_id(Kind::ClassBody),
            class_static_block: node_id(Kind::ClassStaticBlock),
            function_declaration: node_id(Kind::FunctionDeclaration),
            receiver_resets: [
                Kind::FunctionExpression.as_str(),
                Kind::GeneratorFunction.as_str(),
                Kind::GeneratorFunctionDeclaration.as_str(),
            ]
            .map(|kind| kind_id(language, kind))
            .to_vec(),
            formal_parameter_kinds: Vec::new(),
            readonly_token: None,
            pattern: None,
            rest_pattern: node_id(Kind::RestPattern),
            formal_parameters: node_id(Kind::FormalParameters),
            variable_declarator: node_id(Kind::VariableDeclarator),
            binding_patterns: BINDING_PATTERN_KINDS.iter().copied().map(node_id).collect(),
            pair_pattern: node_id(Kind::PairPattern),
            default_patterns: DEFAULT_PATTERN_KINDS.iter().copied().map(node_id).collect(),
            shorthand_property_identifier_pattern: node_id(
                Kind::ShorthandPropertyIdentifierPattern,
            ),
        }
    }

    /// Resolves one TypeScript grammar's declaration vocabulary: the
    /// JavaScript core extended with the TypeScript-only kinds.
    ///
    /// # Panics
    ///
    /// Panics when the pinned grammar no longer defines a kind or field this
    /// module depends on - a grammar-version error, not a reachable
    /// operating state.
    pub(crate) fn resolve_typescript(language: &tree_sitter::Language) -> Self {
        use EcmaScriptNodeKind as Kind;

        let mut kinds = Self::resolve_core(language);
        kinds.declarations.extend([
            (
                kind_id(language, Kind::InterfaceDeclaration.as_str()),
                EcmaScriptSymbolKind::Interface,
            ),
            (
                kind_id(language, Kind::EnumDeclaration.as_str()),
                EcmaScriptSymbolKind::Enum,
            ),
            (
                kind_id(language, Kind::TypeAliasDeclaration.as_str()),
                EcmaScriptSymbolKind::TypeAlias,
            ),
            (
                kind_id(language, Kind::InternalModule.as_str()),
                EcmaScriptSymbolKind::Namespace,
            ),
            (
                kind_id(language, Kind::Module.as_str()),
                EcmaScriptSymbolKind::Namespace,
            ),
            (
                kind_id(language, Kind::FunctionSignature.as_str()),
                EcmaScriptSymbolKind::Function,
            ),
            (
                kind_id(language, Kind::PublicFieldDefinition.as_str()),
                EcmaScriptSymbolKind::ClassProperty,
            ),
            (
                kind_id(language, Kind::AbstractClassDeclaration.as_str()),
                EcmaScriptSymbolKind::Class,
            ),
            (
                kind_id(language, Kind::EnumAssignment.as_str()),
                EcmaScriptSymbolKind::EnumMember,
            ),
        ]);
        let member_signatures = [
            (Kind::MethodSignature.as_str(), EcmaScriptSymbolKind::Method),
            (
                Kind::PropertySignature.as_str(),
                EcmaScriptSymbolKind::Property,
            ),
        ]
        .map(|(kind, symbol)| (kind_id(language, kind), symbol));
        kinds.declarations.extend(member_signatures);
        kinds.member_signatures = member_signatures.map(|(kind, _)| kind).to_vec();
        let abstract_method = kind_id(language, Kind::AbstractMethodSignature.as_str());
        kinds
            .declarations
            .push((abstract_method, EcmaScriptSymbolKind::Method));
        kinds.abstract_declarations = vec![
            kind_id(language, Kind::AbstractClassDeclaration.as_str()),
            abstract_method,
        ];
        kinds.enum_body = Some(kind_id(language, Kind::EnumBody.as_str()));
        kinds.formal_parameter_kinds = [
            Kind::RequiredParameter.as_str(),
            Kind::OptionalParameter.as_str(),
        ]
        .map(|kind| kind_id(language, kind))
        .to_vec();
        kinds.readonly_token = Some(token_id(language, EcmaScriptNodeKind::Readonly.as_str()));
        kinds.pattern = Some(field_id(language, "pattern"));
        kinds.member_bodies = vec![
            kind_id(language, Kind::InterfaceBody.as_str()),
            kind_id(language, Kind::ClassBody.as_str()),
            kind_id(language, EcmaScriptNodeKind::ObjectType.as_str()),
        ];
        kinds.accessibility_modifier =
            Some(kind_id(language, Kind::AccessibilityModifier.as_str()));
        kinds.ambient_declaration = Some(kind_id(language, Kind::AmbientDeclaration.as_str()));
        kinds.namespace_token = Some(token_id(language, EcmaScriptKeyword::Namespace.as_str()));
        kinds.module_scopes = Some(ModuleScopeKinds {
            declarations: [
                kind_id(language, Kind::InternalModule.as_str()),
                kind_id(language, Kind::Module.as_str()),
            ],
            declaration: field_id(language, "declaration"),
        });
        kinds.global_namespace = Some(kind_id(language, Kind::GlobalNamespace.as_str()));
        kinds.global_token = Some(token_id(language, EcmaScriptWellKnownName::Global.as_str()));
        kinds.function_type = Some(kind_id(language, Kind::FunctionType.as_str()));
        kinds.type_annotation = Some(kind_id(language, Kind::TypeAnnotation.as_str()));
        kinds.value_type_positions = [Kind::TypeParameter.as_str(), Kind::TypeArguments.as_str()]
            .map(|kind| kind_id(language, kind))
            .into_iter()
            .chain(kinds.value_assertions.iter().copied())
            .collect();
        kinds.declaration_type = Some(field_id(language, "type"));
        kinds.type_tokens = vec![
            token_id(language, EcmaScriptNodeKind::Type.as_str()),
            token_id(language, EcmaScriptNodeKind::Typeof.as_str()),
        ];
        kinds
    }

    fn is_global_augmentation(&self, syntax_element: Node<'_>) -> bool {
        self.global_namespace == Some(syntax_element.kind_id())
            || (self.ambient_declaration == Some(syntax_element.kind_id())
                && self
                    .global_token
                    .is_some_and(|token| EcmaScriptRules::has_token(syntax_element, &[token])))
    }

    /// A named interface or alias starts its own type scope. A type annotation
    /// inside executable code belongs to its value instead.
    fn child_type_scope(&self, node: Node<'_>, parent: TypeScope) -> TypeScope {
        if matches!(
            self.symbol_kind(node),
            Some(EcmaScriptSymbolKind::Interface | EcmaScriptSymbolKind::TypeAlias)
        ) {
            return TypeScope::Named;
        }
        let id = node.kind_id();
        if parent == TypeScope::Literal
            || parent == TypeScope::Value
                && (self.type_annotation == Some(id) || self.value_type_positions.contains(&id))
        {
            TypeScope::Literal
        } else if id == self.variable_declarator
            || id == self.function_declaration
            || id == self.method_definition
            || self.function_values.contains(&id)
            || self.receiver_resets.contains(&id)
        {
            TypeScope::Value
        } else {
            parent
        }
    }

    pub(crate) fn node_kind(&self, node: Node<'_>) -> Option<EcmaScriptNodeKind> {
        let id = node.kind_id();
        if id == u16::MAX {
            return Some(EcmaScriptNodeKind::Error);
        }
        self.nodes.get(usize::from(id)).copied().flatten()
    }

    /// The symbol kind `syntax element` declares; `None` for a kind outside the table.
    fn symbol_kind(&self, syntax_element: Node<'_>) -> Option<EcmaScriptSymbolKind> {
        let id = syntax_element.kind_id();
        self.declarations
            .iter()
            .find(|(kind, _)| *kind == id)
            .map(|(_, symbol)| *symbol)
    }

    const fn field(&self, field: EcmaScriptGrammarField) -> NonZeroU16 {
        match field {
            EcmaScriptGrammarField::Name => self.name,
            EcmaScriptGrammarField::Body => self.body,
            EcmaScriptGrammarField::Value => self.value,
            EcmaScriptGrammarField::Source => self.source,
            EcmaScriptGrammarField::Alias => self.alias,
            EcmaScriptGrammarField::Left => self.left,
            EcmaScriptGrammarField::Right => self.right,
            EcmaScriptGrammarField::Object => self.object,
            EcmaScriptGrammarField::Property => self.property,
        }
    }

    /// `syntax element`'s child in `field`; `None` when the syntax element omits it.
    fn child<'tree>(
        &self,
        syntax_element: Node<'tree>,
        field: EcmaScriptGrammarField,
    ) -> Option<Node<'tree>> {
        syntax_element.child_by_field_id(self.field(field).get())
    }

    /// Whether `syntax element` is a `let`, `const`, or `var` statement holding
    /// declarators.
    fn is_declaration_statement(&self, syntax_element: Node<'_>) -> bool {
        syntax_element.kind_id() == self.lexical_declaration
            || syntax_element.kind_id() == self.variable_declaration
    }

    /// The value inside expression parentheses. Syntax admission bounds the depth.
    fn expression_value<'tree>(&self, mut value: Node<'tree>) -> Node<'tree> {
        while value.kind_id() == self.parenthesized {
            let Some(child) = value.named_child(0) else {
                break;
            };
            value = child;
        }
        value
    }

    /// The value an initializer holds once parentheses and assertions are read through.
    ///
    /// `<T>value`, `value as T`, `value satisfies T` and `value!` hold `value` itself. The
    /// grammar also reads a generic arrow function after a parse error as a type assertion
    /// over the arrow. Syntax admission bounds the depth.
    fn asserted_value<'tree>(&self, value: Node<'tree>) -> Node<'tree> {
        let mut value = self.expression_value(value);
        while self.value_assertions.contains(&value.kind_id()) {
            // A type assertion, listed first, writes its type before the value; the
            // other forms write the value first.
            let cast = self.value_assertions.first() == Some(&value.kind_id());
            let operand = if cast {
                u32::try_from(value.named_child_count())
                    .ok()
                    .and_then(|count| count.checked_sub(1))
                    .and_then(|last| value.named_child(last))
            } else {
                value.named_child(0)
            };
            let Some(operand) = operand else {
                break;
            };
            value = self.expression_value(operand);
        }
        value
    }

    /// Whether `syntax element` is the plain identifier `spelling`.
    fn is_identifier(&self, syntax_element: Node<'_>, text: &str, spelling: &str) -> bool {
        syntax_element.kind_id() == self.identifier
            && text.get(syntax_element.byte_range()) == Some(spelling)
    }

    /// The syntax elements one top-level statement exports without wrapping a
    /// declaration: an identifier naming a local declaration, or an object
    /// literal the module exports whole.
    fn statement_exports<'tree>(&self, statement: Node<'tree>, text: &str) -> Vec<Node<'tree>> {
        if statement.kind_id() == self.export_statement {
            return self.export_statement_exports(statement);
        }
        self.assignment_export(statement, text)
            .into_iter()
            .collect()
    }

    /// The local names an `export` statement's clause names (`a` in
    /// `export { a as b }`), its default value (`a` in `export default a`),
    /// and the value a TypeScript `export = a` exports whole. A re-export
    /// (`export { x } from './y'`, `export * from './y'`) carries a `source`
    /// and names another module's declarations, so it yields none.
    fn export_statement_exports<'tree>(&self, statement: Node<'tree>) -> Vec<Node<'tree>> {
        if self
            .child(statement, EcmaScriptGrammarField::Source)
            .is_some()
        {
            return Vec::new();
        }
        let clauses =
            named_children(statement).filter(|child| child.kind_id() == self.export_clause);
        let specifiers = clauses.flat_map(named_children);
        specifiers
            .filter_map(|specifier| self.child(specifier, EcmaScriptGrammarField::Name))
            .chain(self.child(statement, EcmaScriptGrammarField::Value))
            .chain(self.export_assignment_value(statement))
            .collect()
    }

    /// The value of a TypeScript `export = value` statement: the first named
    /// child after its `=` token. The grammar gives the value no field, and
    /// `export as namespace name` places an identifier in the same child
    /// position, so the token decides; `None` for any other `export`.
    fn export_assignment_value<'tree>(&self, statement: Node<'tree>) -> Option<Node<'tree>> {
        let mut cursor = statement.walk();
        let mut children = statement.children(&mut cursor);
        children.find(|child| child.kind_id() == self.equals_token)?;
        children.find(Node::is_named)
    }

    /// The value an assignment statement exports: `module.exports = value`,
    /// `module.exports.name = value`, or `exports.name = value`, following a
    /// chain such as `exports = module.exports = value` to its value. A
    /// property export yields a declaration name alone; `None` for any other
    /// statement.
    ///
    /// The chain walk descends one child per step, so it ends within the
    /// tree's depth.
    fn assignment_export<'tree>(&self, statement: Node<'tree>, text: &str) -> Option<Node<'tree>> {
        if statement.kind_id() != self.expression_statement {
            return None;
        }
        let mut value = statement.named_child(0)?;
        let mut target = None;
        while value.kind_id() == self.assignment_expression {
            let left = self.child(value, EcmaScriptGrammarField::Left)?;
            target = target.max(self.export_target(left, text));
            value = self.child(value, EcmaScriptGrammarField::Right)?;
        }
        match target? {
            ExportTarget::Module => Some(value),
            ExportTarget::Property => (value.kind_id() == self.identifier).then_some(value),
        }
    }

    /// The original property token and the function or class assigned to one literal
    /// export.
    fn export_definition<'tree>(
        &self,
        syntax_element: Node<'tree>,
        text: &str,
    ) -> Option<(Node<'tree>, Node<'tree>)> {
        if syntax_element.kind_id() != self.assignment_expression {
            return None;
        }
        let left = self.child(syntax_element, EcmaScriptGrammarField::Left)?;
        self.export_target(left, text)?;
        let value =
            self.expression_value(self.child(syntax_element, EcmaScriptGrammarField::Right)?);
        if !self.function_values.contains(&value.kind_id())
            && value.kind_id() != self.class_expression
        {
            return None;
        }
        let property = self.child(left, EcmaScriptGrammarField::Property)?;
        Some((property, value))
    }

    /// The innermost assignment of a chain and the value it assigns: `b = value` and
    /// `value` in `a = b = value`. Each step descends one admitted syntax element.
    fn assignment_chain<'tree>(
        &self,
        assignment: Node<'tree>,
    ) -> Option<(Node<'tree>, Node<'tree>)> {
        let mut inner = assignment;
        loop {
            let value = self.expression_value(self.child(inner, EcmaScriptGrammarField::Right)?);
            if value.kind_id() != self.assignment_expression {
                return Some((inner, value));
            }
            inner = value;
        }
    }

    /// The value an assignment or a chain of assignments ends in.
    fn assigned_value<'tree>(&self, assignment: Node<'tree>) -> Option<Node<'tree>> {
        self.assignment_chain(assignment).map(|(_, value)| value)
    }

    fn export_function_name<'text>(
        &self,
        assignment: Node<'_>,
        text: &'text str,
    ) -> Option<&'text str> {
        let (property, _) = self.export_definition(assignment, text)?;
        let left = self.child(assignment, EcmaScriptGrammarField::Left)?;
        if self.export_target(left, text) == Some(ExportTarget::Module) {
            Some(DEFAULT_EXPORT_NAME)
        } else {
            text.get(property.byte_range())
        }
    }

    /// The export an assignment's left side addresses; `None` for any other
    /// target.
    fn export_target(&self, left: Node<'_>, text: &str) -> Option<ExportTarget> {
        if self.is_module_exports(left, text) {
            return Some(ExportTarget::Module);
        }
        let object = self.member_object(left)?;
        let exports_variable = self.is_identifier(object, text, EXPORTS_NAME);
        let module_exports = self.is_module_exports(object, text);
        (exports_variable || module_exports).then_some(ExportTarget::Property)
    }

    /// Whether `syntax element` spells `module.exports`.
    fn is_module_exports(&self, syntax_element: Node<'_>, text: &str) -> bool {
        let Some(object) = self.member_object(syntax_element) else {
            return false;
        };
        let module_variable = self.is_identifier(object, text, MODULE_VARIABLE);
        let exports_property = self
            .child(syntax_element, EcmaScriptGrammarField::Property)
            .and_then(|property| text.get(property.byte_range()))
            == Some(EXPORTS_NAME);
        module_variable && exports_property
    }

    /// The declaration syntax element's name: its `name` field, or the `property` field
    /// a JavaScript `field_definition` spells it in.
    fn name_syntax_element<'tree>(&self, syntax_element: Node<'tree>) -> Option<Node<'tree>> {
        if syntax_element.kind_id() == self.pair {
            return syntax_element.child_by_field_id(self.key.get());
        }
        if syntax_element.kind_id() == self.shorthand_property_identifier {
            return Some(syntax_element);
        }
        self.child(syntax_element, EcmaScriptGrammarField::Name)
            .or_else(|| {
                (self.symbol_kind(syntax_element) == Some(EcmaScriptSymbolKind::ClassProperty))
                    .then(|| self.child(syntax_element, EcmaScriptGrammarField::Property))
                    .flatten()
            })
    }

    /// The declaration binding a name through a destructuring pattern, a loop
    /// binding, or a catch parameter. Keys and default values bind no names.
    fn pattern_declaration<'walk, 'tree>(
        &self,
        visited: Visited<'walk, 'tree>,
    ) -> Option<Visited<'walk, 'tree>> {
        let id = visited.syntax_element().kind_id();
        if id != self.identifier && id != self.shorthand_property_identifier_pattern {
            return None;
        }
        let child = visited.outer().unwrap_or(visited);
        let parent = child.parent()?;
        let node = parent.syntax_element();
        let id = node.kind_id();
        let binds = if id == self.for_in {
            node.child_by_field_id(self.loop_kind.get()).is_some()
                && self.child(node, EcmaScriptGrammarField::Left) == Some(child.syntax_element())
        } else if id == self.catch_clause {
            node.child_by_field_id(self.parameter.get()) == Some(child.syntax_element())
        } else {
            id == self.variable_declarator
                && visited.outer().is_some()
                && self.child(node, EcmaScriptGrammarField::Name) == Some(child.syntax_element())
        };
        binds.then_some(parent)
    }

    /// The pattern a TypeScript formal parameter writes, through a rest
    /// pattern to the name it gathers: `value` in `...value: number[]`.
    fn formal_parameter_name<'tree>(&self, parameter: Node<'tree>) -> Option<Node<'tree>> {
        if !self.formal_parameter_kinds.contains(&parameter.kind_id()) {
            return None;
        }
        let pattern = parameter.child_by_field_id(self.pattern?.get())?;
        if pattern.kind_id() == self.rest_pattern {
            return pattern.named_child(0);
        }
        Some(pattern)
    }

    /// A simple or rest parameter of a named function or method, with its JavaScript method
    /// class.
    fn ordinary_parameter<'tree>(
        &self,
        visited: Visited<'_, 'tree>,
    ) -> Option<(Node<'tree>, &'static str)> {
        let parameter = visited.syntax_element();
        let name = if parameter.kind_id() == self.identifier {
            parameter
        } else {
            self.formal_parameter_name(parameter)?
        };
        if parameter.has_error() || name.kind_id() != self.identifier || name.is_missing() {
            return None;
        }
        let list = visited.parent()?;
        let function =
            if list.syntax_element().kind() == EcmaScriptNodeKind::FormalParameters.as_str() {
                list.parent()?.syntax_element()
            } else if self
                .function_values
                .contains(&list.syntax_element().kind_id())
                && list
                    .syntax_element()
                    .child_by_field_id(self.parameter.get())
                    == Some(parameter)
            {
                list.syntax_element()
            } else {
                return None;
            };
        let direct = function.kind_id() == self.function_declaration;
        let generator = self.receiver_resets.contains(&function.kind_id())
            && !self.function_values.contains(&function.kind_id());
        let method = function.kind_id() == self.method_definition
            && !self.parameter_property_marked(parameter);
        let signature = matches!(
            EcmaScriptNodeKind::parse(function.kind()),
            Some(
                EcmaScriptNodeKind::FunctionSignature
                    | EcmaScriptNodeKind::MethodSignature
                    | EcmaScriptNodeKind::AbstractMethodSignature
            )
        );
        let value = self.function_values.contains(&function.kind_id());
        let held = value
            && function.parent().is_some_and(|parent| {
                (parent.kind_id() == self.variable_declarator
                    && self.child(parent, EcmaScriptGrammarField::Value) == Some(function))
                    || parent.kind_id() == self.export_statement
            });
        if !(direct || generator || method || signature || held) {
            return None;
        }
        if !held && self.child(function, EcmaScriptGrammarField::Name).is_none() {
            return None;
        }
        if !signature {
            self.child(function, EcmaScriptGrammarField::Body)?;
        }
        let kind = if self.formal_parameter_kinds.is_empty() && held {
            EcmaScriptSyntheticKind::CallbackParameter
        } else if method && self.formal_parameter_kinds.is_empty() {
            EcmaScriptSyntheticKind::MethodParameter
        } else {
            EcmaScriptSyntheticKind::Parameter
        };
        Some((name, kind.as_str()))
    }

    /// The name a constructor parameter property declares: `name` in
    /// `constructor(public readonly name: string)`. Only a parameter carrying
    /// an accessibility modifier or `readonly` declares one.
    fn parameter_property<'tree>(
        &self,
        visited: Visited<'_, 'tree>,
        text: &str,
    ) -> Option<Node<'tree>> {
        let syntax_element = visited.syntax_element();
        if !self
            .formal_parameter_kinds
            .contains(&syntax_element.kind_id())
        {
            return None;
        }
        if !self.parameter_property_marked(syntax_element) {
            return None;
        }
        let method = visited.parent()?.parent()?.syntax_element();
        let constructor = method.kind_id() == self.method_definition
            && self
                .child(method, EcmaScriptGrammarField::Name)
                .and_then(|name| text.get(name.byte_range()))
                == Some(CONSTRUCTOR_NAME);
        if !constructor {
            return None;
        }
        let name = syntax_element.child_by_field_id(self.pattern?.get())?;
        (name.kind_id() == self.identifier).then_some(name)
    }

    fn parameter_property_marked(&self, parameter: Node<'_>) -> bool {
        named_children(parameter).any(|child| Some(child.kind_id()) == self.accessibility_modifier)
            || self
                .readonly_token
                .is_some_and(|token| EcmaScriptRules::has_token(parameter, &[token]))
    }

    /// Whether `syntax_element` is an enum member written without a value, `B` in
    /// `enum Kind { A = 1, B }`.
    fn is_bare_enum_member(&self, syntax_element: Node<'_>, parent: Option<Node<'_>>) -> bool {
        syntax_element.kind_id() == self.property_identifier
            && self.enum_body.is_some()
            && parent.map(|parent| parent.kind_id()) == self.enum_body
    }

    /// The `object` of a `member_expression`; `None` for any other syntax element.
    fn member_object<'tree>(&self, syntax_element: Node<'tree>) -> Option<Node<'tree>> {
        if syntax_element.kind_id() != self.member_expression {
            return None;
        }
        self.child(syntax_element, EcmaScriptGrammarField::Object)
    }

    /// The identifier one property of an exported object literal names: `a`
    /// in `{ a }` and `c` in `{ b: c }`; `None` for a method, a spread, or a
    /// value that is no identifier.
    fn property_export<'tree>(&self, property: Node<'tree>) -> Option<Node<'tree>> {
        if property.kind_id() == self.shorthand_property_identifier {
            return Some(property);
        }
        if property.kind_id() != self.pair {
            return None;
        }
        self.child(property, EcmaScriptGrammarField::Value)
            .filter(|value| value.kind_id() == self.identifier)
    }
}

/// Every named child of `syntax element`, in order, read in one cursor walk.
fn named_children(syntax_element: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = syntax_element.walk();
    let children: Vec<_> = syntax_element.named_children(&mut cursor).collect();
    children.into_iter()
}

/// What a file or namespace body exports without an `export` wrapping the declaration.
///
/// The read visits the program's statements and namespace bodies, their export clauses
/// and top-level assignment chains, and the properties of an object literal exported
/// whole, so its work is linear in the source `source_bytes_max` admits. An assignment
/// nested in a block or a function is not read.
#[derive(Debug, Default)]
struct ModuleExports<'text> {
    /// Id of the file's body.
    program: usize,
    /// What the `CommonJS` writes decide, by value, for a walk that is kept.
    commonjs: commonjs::CommonJsState,
    /// Names an export gives to declarations, keyed by their file or namespace body.
    names: BTreeSet<(usize, &'text str)>,
    /// File or namespace body ids whose export lists or assignments disable implicit exports.
    closed_bodies: BTreeSet<usize>,
    /// Ids of the object literals the module exports whole; a method written
    /// in one is exported.
    objects: BTreeSet<usize>,
    /// Anonymous functions and classes exported under the default name.
    default_values: BTreeSet<usize>,
    /// Exact named bindings from top-level `CommonJS` object exports.
    bindings: BTreeMap<usize, SyntaxExportBinding>,
    /// Ids of the `CommonJS` assignments whose own declaration the module exports.
    declared: BTreeSet<usize>,
    /// Ids of the `CommonJS` assignments whose declaration qualifies under `exports`, since
    /// a declaration at module scope takes its name.
    shadowing: BTreeSet<usize>,
    /// Ids of the object literals a `CommonJS` export holds under a declaration of its
    /// own: their members are exported.
    members: BTreeSet<usize>,
}

impl<'text> ModuleExports<'text> {
    /// Reads what the file and its namespace bodies export by name or as a whole object
    /// literal.
    fn read(
        program: Node<'_>,
        text: &'text str,
        kinds: &EcmaScriptKinds,
    ) -> Result<Self, RiftError> {
        let mut exports = Self {
            program: program.id(),
            ..Self::default()
        };
        // Every statement read below spells `export` or `exports`.
        if !program.has_error() && !text.contains(EcmaScriptKeyword::Export.as_str()) {
            return Ok(exports);
        }
        for statement in named_children(program) {
            exports.record_default(statement, kinds);
            for exported in kinds.statement_exports(statement, text) {
                exports.add(program.id(), exported, text, kinds);
            }
            if let Some(object) = kinds
                .assignment_export(statement, text)
                .filter(|syntax_element| syntax_element.kind_id() == kinds.object_literal)
            {
                exports.record_bindings(statement, object, text, kinds)?;
            }
        }
        if let Some(modules) = &kinds.module_scopes {
            let mut pending = vec![(program, true)];
            let mut cursor = program.walk();
            while let Some((node, is_body)) = pending.pop() {
                if is_body {
                    for statement in node.named_children(&mut cursor) {
                        if statement.kind_id() == kinds.export_statement {
                            if statement
                                .child_by_field_id(modules.declaration.get())
                                .is_none()
                                && !kinds.namespace_token.is_some_and(|token| {
                                    EcmaScriptRules::has_token(statement, &[token])
                                })
                            {
                                exports.closed_bodies.insert(node.id());
                            }
                            if node != program {
                                for exported in kinds.export_statement_exports(statement) {
                                    exports.add(node.id(), exported, text, kinds);
                                }
                            }
                        }
                        pending.push((statement, false));
                    }
                } else if modules.declarations.contains(&node.kind_id()) {
                    if let Some(body) = kinds.child(node, EcmaScriptGrammarField::Body) {
                        pending.push((body, true));
                    }
                } else if node.kind_id() == kinds.export_statement
                    || kinds.ambient_declaration == Some(node.kind_id())
                    || node.kind_id() == kinds.expression_statement
                {
                    pending.extend(node.named_children(&mut cursor).map(|child| (child, false)));
                }
            }
        }
        Ok(exports)
    }

    fn record_default(&mut self, statement: Node<'_>, kinds: &EcmaScriptKinds) {
        if statement.kind_id() != kinds.export_statement
            || !EcmaScriptRules::has_token(statement, &[kinds.default_token])
        {
            return;
        }
        let mut value = kinds
            .child(statement, EcmaScriptGrammarField::Value)
            .or_else(|| {
                named_children(statement).find(|child| {
                    child.kind_id() == kinds.class_expression
                        || kinds.function_values.contains(&child.kind_id())
                })
            });
        while value.is_some_and(|value| value.kind_id() == kinds.parenthesized) {
            value = value.and_then(|value| value.named_child(0));
        }
        if let Some(value) = value.filter(|value| {
            kinds.child(*value, EcmaScriptGrammarField::Name).is_none()
                && (value.kind_id() == kinds.class_expression
                    || kinds.function_values.contains(&value.kind_id()))
        }) {
            self.default_values.insert(value.id());
        }
    }

    /// Records the settled properties of an exported object literal: a shorthand name, and
    /// a `name: value` pair no later property of the literal can replace.
    fn record_bindings(
        &mut self,
        statement: Node<'_>,
        object: Node<'_>,
        text: &str,
        kinds: &EcmaScriptKinds,
    ) -> Result<(), RiftError> {
        let range = extract::byte_range(statement)?;
        let properties = named_children(object).collect::<Vec<_>>();
        let mut later = BTreeSet::new();
        let mut settled = true;
        for property in properties.into_iter().rev() {
            if property.kind_id() == kinds.shorthand_property_identifier {
                later.extend(text.get(property.byte_range()));
                let name = extract::byte_range(property)?;
                self.bindings.insert(
                    property.id(),
                    SyntaxExportBinding {
                        kind: SyntaxExportKind::Named,
                        range,
                        local: Some(name),
                        exported: Some(name),
                        source: None,
                        container: None,
                        type_only: false,
                    },
                );
                continue;
            }
            let key = match property.kind_id() {
                id if id == kinds.comment => continue,
                id if id == kinds.method_definition => {
                    kinds.child(property, EcmaScriptGrammarField::Name)
                }
                _ if property.kind_id() == kinds.pair => {
                    property.child_by_field_id(kinds.key.get())
                }
                _ => None,
            };
            // A spread or a computed key can replace every property written before it.
            let Some(key) =
                key.filter(|key| key.kind() != EcmaScriptNodeKind::ComputedPropertyName.as_str())
            else {
                settled = false;
                continue;
            };
            let name = text.get(key.byte_range()).unwrap_or_default();
            let unquoted = name.trim_matches(['"', '\'']);
            settled &= !name.contains('\\');
            let last = later.insert(unquoted) && settled;
            if property.kind_id() != kinds.pair
                || key.kind_id() != kinds.property_identifier
                || name == EcmaScriptWellKnownName::Proto.as_str()
                || !last
            {
                continue;
            }
            let exported = extract::byte_range(key)?;
            let local = kinds
                .property_export(property)
                .map_or(Ok(exported), extract::byte_range)?;
            self.bindings.insert(
                property.id(),
                SyntaxExportBinding {
                    kind: SyntaxExportKind::Named,
                    range,
                    local: Some(local),
                    exported: Some(exported),
                    source: None,
                    container: None,
                    type_only: false,
                },
            );
        }
        Ok(())
    }

    /// Adds what the `CommonJS` assignments of the module body export.
    fn add_commonjs(
        &mut self,
        program: Node<'_>,
        exports: &commonjs::CommonJsExports<'_>,
        text: &'text str,
    ) {
        self.names.extend(
            exports
                .named
                .iter()
                .filter_map(|name| text.get(name.byte_range()))
                .map(|name| (program.id(), name)),
        );
        self.declared.extend(exports.declared.iter().map(Node::id));
        self.members.extend(exports.objects.iter().map(Node::id));
        self.shadowing
            .extend(exports.shadowing.iter().map(Node::id));
    }

    /// Records one exported syntax element: an identifier's name, or an object literal
    /// with the names its properties give.
    fn add(&mut self, scope: usize, exported: Node<'_>, text: &'text str, kinds: &EcmaScriptKinds) {
        if exported.kind_id() == kinds.identifier {
            self.names
                .extend(text.get(exported.byte_range()).map(|name| (scope, name)));
            return;
        }
        if exported.kind_id() != kinds.object_literal {
            return;
        }
        self.objects.insert(exported.id());
        let named = named_children(exported).filter_map(|property| kinds.property_export(property));
        self.names.extend(
            named
                .filter_map(|name| text.get(name.byte_range()))
                .map(|name| (scope, name)),
        );
    }
}

/// What a top-level statement reads from the rest of its file, by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleContext {
    /// Names an export gives to declarations of the file.
    names: BTreeSet<String>,
    /// Whether a declaration file states what it exports; `None` for any other file, whose
    /// declarations are exported by an export only.
    closed: Option<bool>,
    commonjs: commonjs::CommonJsState,
}

impl ModuleContext {
    /// Whether the statements `place` keeps of `text` read the same here and in `old`.
    pub(crate) fn agrees(&self, old: &Self, place: extract::Place, text: &str) -> bool {
        let changed = self.names.symmetric_difference(&old.names);
        let changed = changed.cloned().collect::<Vec<_>>();
        self.closed == old.closed
            && self.commonjs.agrees(&old.commonjs, place)
            && place
                .kept(text)
                .is_some_and(|kept| extract::unwritten(&changed, kept))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.names.iter().map(String::len).sum::<usize>() + self.commonjs.retained_bytes()
    }
}

/// Resolves one syntax element kind id, proving the pinned grammar defines it.
fn kind_id(language: &tree_sitter::Language, kind: &str) -> u16 {
    let id = language.id_for_node_kind(kind, true);
    assert!(
        id != 0,
        "pinned ECMAScript grammar must define syntax_element kind used by symbol \
         extraction: kind={kind}"
    );
    id
}

/// Resolves one anonymous token's kind id, proving the pinned grammar defines
/// it.
fn token_id(language: &tree_sitter::Language, token: &str) -> u16 {
    let id = language.id_for_node_kind(token, false);
    assert!(
        id != 0,
        "pinned ECMAScript grammar must define token used by symbol \
         extraction: token={token}"
    );
    id
}

/// Resolves one grammar field id, proving the pinned grammar defines it.
fn field_id(language: &tree_sitter::Language, field: &str) -> NonZeroU16 {
    language.field_id_for_name(field).unwrap_or_else(|| {
        panic!(
            "pinned ECMAScript grammar must define field used by symbol \
             extraction: field={field}"
        )
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TypeScope {
    #[default]
    Named,
    Value,
    Literal,
}

/// Keep one entry per enclosing node. Members of a long union share the
/// enclosing type and module without walking back up the union each time.
#[derive(Debug, Clone, Copy, Default)]
struct DeclarationScope {
    types: TypeScope,
    ambient: bool,
    implicit_export: bool,
    in_parameters: bool,
}

/// One pinned grammar's decisions for the shared bounded walk over one
/// source.
#[derive(Debug)]
pub(crate) struct EcmaScriptRules<'text> {
    kinds: &'static EcmaScriptKinds,
    text: &'text str,
    declaration_file: bool,
    exports: ModuleExports<'text>,
    scopes: std::cell::RefCell<Vec<DeclarationScope>>,
    limits: SyntaxLimits,
}

/// A literal key, retaining its wrapper when decoding changes its spelling or it has a dot.
pub(crate) fn literal_property_fragment<'tree>(
    key: Node<'tree>,
    [string, fragment]: [u16; 2],
    source: &str,
) -> Option<Node<'tree>> {
    if key.kind_id() != string || key.has_error() {
        return None;
    }
    let written = source.get(key.byte_range())?;
    ecmascript_property_name(written)?;
    // A plain identifier fragment is also used by call and binding lookups.
    // Keep the entire token whenever another decode could change the key.
    let inner = written.get(1..written.len().checked_sub(1)?)?;
    if !inner.contains(['\\', '.', '\'', '"'])
        && !inner.starts_with(|c: char| c.is_ascii_digit())
        && key.named_child_count() == 1
    {
        return key.named_child(0).filter(|node| node.kind_id() == fragment);
    }
    Some(key)
}

impl EcmaScriptRules<'_> {
    fn enclosing_scope(&self) -> DeclarationScope {
        self.scopes
            .borrow()
            .iter()
            .rev()
            .nth(1)
            .copied()
            .unwrap_or_default()
    }

    /// Whether no documentation comment in or before `statement` can describe a function after
    /// it: the statement ends with a character that parts the two.
    fn parts_documentation(&self, statement: Node<'_>) -> bool {
        let mut cursor = statement.walk();
        while cursor.goto_last_child() {
            if cursor.node().is_extra() {
                return false;
            }
        }
        let written = self.text.get(statement.byte_range());
        written
            .and_then(|written| written.chars().next_back())
            .is_some_and(|last| !crate::static_analysis::keeps_documentation(last))
    }

    /// The name range of a named function a module-scope assignment gives to
    /// `module.exports`: the function is declared under the name it is written with.
    fn default_function_name(&self, assignment: Node<'_>) -> Option<crate::ByteRange> {
        let binding = self.exports.bindings.get(&assignment.id())?;
        let function = self.kinds.expression_value(
            self.kinds
                .child(assignment, EcmaScriptGrammarField::Right)?,
        );
        let written = self.kinds.child(function, EcmaScriptGrammarField::Name)?;
        let written = extract::byte_range(written).ok()?;
        (binding.kind == SyntaxExportKind::Default && binding.local == Some(written))
            .then_some(written)
    }

    /// The name an exported function assignment declares: the written name of a named
    /// function given to `module.exports`, else the export name.
    fn export_function_name<'text>(
        &self,
        assignment: Node<'_>,
        text: &'text str,
    ) -> Option<&'text str> {
        let name = self.kinds.export_function_name(assignment, text)?;
        let written = self.default_function_name(assignment).and_then(|range| {
            text.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
        });
        Some(written.unwrap_or(name))
    }

    /// The declaration an export assignment renders, exported when its assignment is.
    fn assigned_declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let assignment = visited.syntax_element();
        let Some((name, kind, value)) = self.assigned_export(assignment, text) else {
            return Ok(None);
        };
        let body = if kind == EcmaScriptSymbolKind::Variable {
            Some(value)
        } else {
            self.kinds.child(value, EcmaScriptGrammarField::Body)
        };
        let mut kinds = kind.kinds();
        if self.exports.declared.contains(&assignment.id()) {
            kinds.push(SymbolKind::Public);
        }
        let statement = visited
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.kinds.expression_statement)
            .unwrap_or(visited);
        let (documentation, documentation_ranges) = self.attached_jsdoc(statement, text)?;
        Ok(Some(Declaration {
            name: name.to_owned(),
            kind: kind.as_str(),
            kinds,
            visibility: None,
            body_range: body.map(extract::byte_range).transpose()?,
            documentation,
            documentation_ranges,
        }))
    }

    /// The declaration an export assignment makes: its name, its kind and the value that
    /// declares it. A function is declared wherever it is written. A class or any other
    /// value is declared by a recorded export of the module alone.
    fn assigned_export<'tree, 'source>(
        &self,
        assignment: Node<'tree>,
        text: &'source str,
    ) -> Option<(&'source str, EcmaScriptSymbolKind, Node<'tree>)> {
        if assignment.kind_id() != self.kinds.assignment_expression {
            return None;
        }
        let binding = self.exports.bindings.get(&assignment.id());
        if let Some((_, value)) = self.kinds.export_definition(assignment, text) {
            let class = value.kind_id() == self.kinds.class_expression;
            if class && binding.is_none() {
                return None;
            }
            let kind = if class {
                EcmaScriptSymbolKind::Class
            } else {
                EcmaScriptSymbolKind::Function
            };
            return Some((self.export_function_name(assignment, text)?, kind, value));
        }
        let binding = binding.filter(|binding| {
            binding.kind == SyntaxExportKind::Named && binding.local == binding.exported
        })?;
        let left = self.kinds.child(assignment, EcmaScriptGrammarField::Left)?;
        // A write through an alias declares the member it writes, never a module name.
        self.kinds.export_target(left, text)?;
        let property = self.kinds.child(left, EcmaScriptGrammarField::Property)?;
        (binding.exported == extract::byte_range(property).ok()).then_some(())?;
        Some((
            text.get(property.byte_range())?,
            EcmaScriptSymbolKind::Variable,
            self.kinds.assigned_value(assignment)?,
        ))
    }

    /// The export statement directly carrying this declaration.
    fn declaration_export<'tree>(&self, visited: Visited<'_, 'tree>) -> Option<Node<'tree>> {
        let mut parent = visited.parent()?;
        if self.kinds.is_declaration_statement(parent.syntax_element()) {
            parent = parent.parent()?;
        }
        if self.kinds.ambient_declaration == Some(parent.syntax_element().kind_id()) {
            parent = parent.parent()?;
        }
        (parent.syntax_element().kind_id() == self.kinds.export_statement)
            .then(|| parent.syntax_element())
    }

    /// Whether a direct grammar token marks this export form.
    fn has_token(syntax_element: Node<'_>, tokens: &[u16]) -> bool {
        let mut cursor = syntax_element.walk();
        syntax_element
            .children(&mut cursor)
            .any(|child| tokens.contains(&child.kind_id()))
    }

    /// One clause's exact local and exported tokens, including a module source.
    fn specifier_binding(
        &self,
        visited: Visited<'_, '_>,
        qualification: &str,
    ) -> Result<Option<SyntaxExportBinding>, RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(statement) = visited
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.kinds.export_clause)
            .and_then(Visited::parent)
            .filter(|parent| parent.syntax_element().kind_id() == self.kinds.export_statement)
            .map(Visited::syntax_element)
        else {
            return Ok(None);
        };
        let Some(local) = self
            .kinds
            .child(syntax_element, EcmaScriptGrammarField::Name)
        else {
            return Ok(None);
        };
        let exported = self
            .kinds
            .child(syntax_element, EcmaScriptGrammarField::Alias)
            .unwrap_or(local);
        Ok(Some(SyntaxExportBinding {
            kind: SyntaxExportKind::Named,
            range: extract::byte_range(statement)?,
            local: Some(extract::byte_range(local)?),
            exported: Some(extract::byte_range(exported)?),
            source: self
                .kinds
                .child(statement, EcmaScriptGrammarField::Source)
                .map(extract::byte_range)
                .transpose()?,
            container: (!qualification.is_empty()).then(|| qualification.to_owned()),
            type_only: Self::has_token(syntax_element, &self.kinds.type_tokens)
                || Self::has_token(statement, &self.kinds.type_tokens),
        }))
    }

    fn anonymous_signature(&self, node: Node<'_>) -> Option<ByteRange> {
        if !self.declaration_file
            || !EcmaScriptNodeKind::FunctionSignature.matches(node.kind())
            || !self
                .text
                .get(node.byte_range())?
                .starts_with(DEFAULT_EXPORT_NAME)
        {
            return None;
        }
        let start = extract::byte_range(node).ok()?.start;
        Some(ByteRange {
            start,
            end: start + DEFAULT_EXPORT_NAME.len() as u64,
        })
    }

    /// One declaration's export, without dropping later variable declarators.
    fn declaration_binding(
        &self,
        visited: Visited<'_, '_>,
        qualification: &str,
    ) -> Result<Option<SyntaxExportBinding>, RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(kind) = self.kinds.symbol_kind(syntax_element) else {
            return Ok(None);
        };
        let Some(statement) = self.declaration_export(visited) else {
            return Ok(None);
        };
        let local = self
            .kinds
            .child(syntax_element, EcmaScriptGrammarField::Name)
            .filter(|name| {
                kind != EcmaScriptSymbolKind::Variable || name.kind_id() == self.kinds.identifier
            })
            .map(extract::byte_range)
            .transpose()?;
        let anonymous = self.anonymous_signature(syntax_element);
        let local = anonymous.or(local);
        let is_default = anonymous.is_some()
            || (kind != EcmaScriptSymbolKind::Variable
                && Self::has_token(statement, &[self.kinds.default_token]));
        if local.is_none() && !is_default {
            return Ok(None);
        }
        Ok(Some(SyntaxExportBinding {
            kind: if is_default {
                SyntaxExportKind::Default
            } else {
                SyntaxExportKind::Named
            },
            range: extract::byte_range(statement)?,
            local: local.or(if is_default {
                Some(extract::byte_range(syntax_element)?)
            } else {
                None
            }),
            exported: (!is_default).then_some(local).flatten(),
            source: None,
            container: (!qualification.is_empty()).then(|| qualification.to_owned()),
            type_only: matches!(
                kind,
                EcmaScriptSymbolKind::Interface | EcmaScriptSymbolKind::TypeAlias
            ),
        }))
    }

    /// Statement forms without a named clause or a direct declaration.
    fn statement_binding(
        &self,
        syntax_element: Node<'_>,
        qualification: &str,
    ) -> Result<Option<SyntaxExportBinding>, RiftError> {
        let source = self
            .kinds
            .child(syntax_element, EcmaScriptGrammarField::Source);
        let namespace = named_children(syntax_element)
            .find(|child| child.kind_id() == self.kinds.namespace_export);
        let is_default = Self::has_token(syntax_element, &[self.kinds.default_token]);
        let kind = if source.is_some() && namespace.is_some() {
            SyntaxExportKind::Namespace
        } else if source.is_some() && Self::has_token(syntax_element, &[self.kinds.star_token]) {
            SyntaxExportKind::All
        } else if is_default
            && !named_children(syntax_element).any(|child| self.kinds.symbol_kind(child).is_some())
        {
            SyntaxExportKind::Default
        } else {
            return Ok(None);
        };
        let local = (kind == SyntaxExportKind::Default)
            .then(|| {
                self.kinds
                    .child(syntax_element, EcmaScriptGrammarField::Value)
            })
            .flatten()
            .map(|value| self.kinds.expression_value(value));
        let exported = namespace.and_then(|namespace| namespace.named_child(0));
        Ok(Some(SyntaxExportBinding {
            kind,
            range: extract::byte_range(syntax_element)?,
            local: local.map(extract::byte_range).transpose()?,
            exported: exported.map(extract::byte_range).transpose()?,
            source: source.map(extract::byte_range).transpose()?,
            container: (!qualification.is_empty()).then(|| qualification.to_owned()),
            type_only: Self::has_token(syntax_element, &self.kinds.type_tokens),
        }))
    }

    /// The declared name's text: the grammar `name` field. A `variable`
    /// requires a plain identifier name; a destructuring pattern declares no
    /// single name.
    fn declaration_name(
        &self,
        syntax_element: Node<'_>,
        kind: EcmaScriptSymbolKind,
        text: &str,
    ) -> Option<String> {
        if self.anonymous_signature(syntax_element).is_some() {
            return Some(DEFAULT_EXPORT_NAME.to_owned());
        }
        let name = self.kinds.name_syntax_element(syntax_element)?;
        if kind == EcmaScriptSymbolKind::Variable && name.kind_id() != self.kinds.identifier {
            return None;
        }
        let written = text.get(name.byte_range())?;
        if (name.kind_id() == self.kinds.literal_property[0]
            || EcmaScriptNodeKind::Number.matches(name.kind()))
            && matches!(
                kind,
                EcmaScriptSymbolKind::ClassProperty
                    | EcmaScriptSymbolKind::Method
                    | EcmaScriptSymbolKind::Property
                    | EcmaScriptSymbolKind::EnumMember
            )
        {
            return Some(
                ecmascript_property_name(written)
                    .filter(|key| rift_core::is_portable_name(key))
                    .map_or_else(|| written.to_owned(), std::borrow::Cow::into_owned),
            );
        }
        Some(written.to_owned())
    }

    fn parameter_syntax<'tree>(
        &self,
        visited: Visited<'_, 'tree>,
    ) -> Option<(Node<'tree>, &'static str)> {
        use EcmaScriptNodeKind as NodeKind;
        use EcmaScriptSyntheticKind as Kind;

        let node = visited.syntax_element();
        let typed = !self.kinds.formal_parameter_kinds.is_empty();
        match self.kinds.node_kind(node)? {
            NodeKind::TypeParameter => type_parameters::declared_name(visited)
                .map(|name| (name, Kind::TypeParameter.as_str()))
                .or_else(|| {
                    type_parameters::named_owner(visited, type_parameters::function)
                        .map(|name| (name, Kind::FunctionTypeParameter.as_str()))
                })
                .or_else(|| {
                    type_parameters::named_owner(visited, type_parameters::method)
                        .map(|name| (name, Kind::MethodTypeParameter.as_str()))
                })
                .or_else(|| {
                    type_parameters::named_owner(
                        visited,
                        type_signature_parameters::callable_signature,
                    )
                    .map(|name| (name, Kind::SignatureTypeParameter.as_str()))
                })
                .or_else(|| {
                    type_parameters::named_owner(visited, type_parameters::declared_signature)
                        .map(|name| (name, Kind::DeclaredSignatureTypeParameter.as_str()))
                }),
            NodeKind::MappedTypeClause => type_signature_parameters::mapped_parameter_name(node)
                .map(|name| (name, Kind::MappedTypeParameter.as_str())),
            NodeKind::InferType => type_parameters::inferred_name_and_branch(node)
                .map(|(name, _)| (name, Kind::InferenceParameter.as_str())),
            NodeKind::IndexSignature => type_signature_parameters::index_parameter_name(visited)
                .map(|name| (name, Kind::IndexSignatureParameter.as_str())),
            NodeKind::RequiredParameter | NodeKind::OptionalParameter => {
                type_signature_parameters::callable_parameter_name(visited)
                    .map(|name| (name, Kind::CallableTypeParameter.as_str()))
                    .or_else(|| self.kinds.ordinary_parameter(visited))
            }
            NodeKind::AssignmentPattern | NodeKind::RestPattern if !typed => {
                wrapped_parameters::declared_name(node)
                    .map(|name| (name, Kind::WrappedParameter.as_str()))
                    .or_else(|| {
                        wrapped_parameters::arrow_parameter_name(node)
                            .map(|name| (name, Kind::ArrowWrappedParameter.as_str()))
                    })
            }
            NodeKind::Identifier | NodeKind::ShorthandPropertyIdentifierPattern => {
                if typed {
                    if let Some(name) =
                        type_signature_parameters::callable_rest_parameter_name(visited)
                    {
                        return Some((name, Kind::CallableTypeRestParameter.as_str()));
                    }
                    if let Some(name) =
                        type_signature_parameters::callable_pattern_parameter_name(visited)
                    {
                        return Some((name, Kind::CallableTypePatternParameter.as_str()));
                    }
                }
                let kind = if typed {
                    Kind::TypedDestructuredParameter
                } else {
                    Kind::DestructuredParameter
                };
                wrapped_parameters::destructured_name(visited, typed)
                    .map(|name| (name, kind.as_str()))
                    .or_else(|| self.kinds.ordinary_parameter(visited))
            }
            _ => None,
        }
    }

    fn parameter_declaration(&self, visited: Visited<'_, '_>, text: &str) -> Option<Declaration> {
        let (name, kind) = self.parameter_syntax(visited)?;
        let name = text.get(name.byte_range())?;
        let type_parameter = matches!(
            EcmaScriptSyntheticKind::parse(kind),
            Some(
                EcmaScriptSyntheticKind::TypeParameter
                    | EcmaScriptSyntheticKind::MappedTypeParameter
                    | EcmaScriptSyntheticKind::MethodTypeParameter
                    | EcmaScriptSyntheticKind::FunctionTypeParameter
                    | EcmaScriptSyntheticKind::SignatureTypeParameter
                    | EcmaScriptSyntheticKind::DeclaredSignatureTypeParameter
                    | EcmaScriptSyntheticKind::InferenceParameter
            )
        );
        if !name.is_ascii()
            || name.contains('\\')
            || (!type_parameter && name == EcmaScriptKeyword::This.as_str())
        {
            return None;
        }
        let kinds = if type_parameter {
            vec![SymbolKind::Type, SymbolKind::TypeParameter]
        } else {
            vec![SymbolKind::Value, SymbolKind::Parameter]
        };
        Some(Declaration {
            name: name.to_owned(),
            kind,
            kinds,
            visibility: None,
            body_range: None,
            documentation: Vec::new(),
            documentation_ranges: Vec::new(),
        })
    }

    /// One declaration the walk reaches through a syntax element outside the kind
    /// table: a name a destructuring pattern binds, a constructor parameter
    /// property, an enum member without a value, or the anonymous class a
    /// module exports by default. `None` for every other syntax element.
    fn bound_declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let syntax_element = visited.syntax_element();
        if let Some(parameter) = self.parameter_declaration(visited, text) {
            return Ok(Some(parameter));
        }
        let parent = visited.parent().map(Visited::syntax_element);
        let (name, kind, kinds) = if let Some(declarator) = self.kinds.pattern_declaration(visited)
        {
            let name = text.get(syntax_element.byte_range()).unwrap_or_default();
            let mut kinds = EcmaScriptSymbolKind::Variable.kinds();
            let named = self.named_export(declarator, name);
            if self.wrapped_by_export(declarator) || named {
                kinds.push(SymbolKind::Public);
            }
            (name, EcmaScriptSymbolKind::Variable, kinds)
        } else if let Some(name) = self.kinds.parameter_property(visited, text) {
            let name = text.get(name.byte_range()).unwrap_or_default();
            (
                name,
                EcmaScriptSymbolKind::ClassProperty,
                EcmaScriptSymbolKind::ClassProperty.kinds(),
            )
        } else if self.kinds.is_bare_enum_member(syntax_element, parent) {
            let name = text.get(syntax_element.byte_range()).unwrap_or_default();
            let kind = EcmaScriptSymbolKind::EnumMember;
            (name, kind, kind.kinds())
        } else if self.exports.default_values.contains(&syntax_element.id()) {
            let kind = if syntax_element.kind_id() == self.kinds.class_expression {
                EcmaScriptSymbolKind::Class
            } else {
                EcmaScriptSymbolKind::Function
            };
            let mut kinds = kind.kinds();
            kinds.push(SymbolKind::Public);
            (DEFAULT_EXPORT_NAME, kind, kinds)
        } else {
            return Ok(None);
        };
        if name.is_empty() {
            return Ok(None);
        }
        let (documentation, documentation_ranges) =
            self.attached_jsdoc(self.statement(visited), text)?;
        let body_range = if matches!(
            kind,
            EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Function
        ) {
            self.body_range(syntax_element, kind)?
        } else {
            None
        };
        Ok(Some(Declaration {
            name: name.to_owned(),
            kind: kind.as_str(),
            kinds,
            visibility: self.accessibility(syntax_element, text),
            body_range,
            documentation,
            documentation_ranges,
        }))
    }

    /// Whether the module exports the declaration `syntax_element` names `name`: an
    /// `export_statement` wraps it, an export names it in its own body, or it
    /// is a method of an object literal the module exports whole.
    fn exported(&self, visited: Visited<'_, '_>, name: &str) -> bool {
        let wrapped = self.wrapped_by_export(visited);
        let named = self.named_export(visited, name);
        let in_exported_object = visited.parent().is_some_and(|parent| {
            let object = parent.syntax_element().id();
            self.exports.objects.contains(&object) || self.exports.members.contains(&object)
        });
        wrapped || named || in_exported_object
    }

    /// The statement carrying `syntax element`: the declaration itself, the
    /// `lexical_declaration` or `variable_declaration` holding it as its
    /// first declarator, its TypeScript `ambient_declaration`, the
    /// `export_statement` wrapping them, and the decorators the TypeScript
    /// grammar writes as siblings before a method. A
    /// `JSDoc` block written above `export` or `const` stands before this
    /// syntax element, since the grammar makes `export` the declaration's previous
    /// sibling.
    fn statement<'walk, 'tree>(&self, visited: Visited<'walk, 'tree>) -> Visited<'walk, 'tree> {
        let mut front = visited;
        if let Some(parent) = front.parent().filter(|parent| {
            self.kinds.is_declaration_statement(parent.syntax_element())
                && parent.syntax_element().named_child(0) == Some(front.syntax_element())
        }) {
            front = parent;
        }
        if let Some(parent) = front.parent().filter(|parent| {
            self.kinds.ambient_declaration == Some(parent.syntax_element().kind_id())
        }) {
            front = parent;
        }
        if let Some(parent) = front
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.kinds.export_statement)
        {
            front = parent;
        }
        while let Some(previous) = front
            .previous_sibling()
            .filter(|previous| previous.syntax_element().kind_id() == self.kinds.decorator)
        {
            front = previous;
        }
        front
    }

    /// The `JSDoc` comments directly attached before `front`, nearest first:
    /// a run of `/**` comment siblings, each separated from the next by
    /// whitespace holding at most one line break. Each step reads the previous
    /// sibling the shared walk recorded, so the walk costs the run's length.
    fn jsdoc_run<'tree>(&self, front: Visited<'_, 'tree>, text: &str) -> Vec<Node<'tree>> {
        let mut run = Vec::new();
        let mut front = front;
        while let Some(previous) = front.previous_sibling() {
            if !self.attaches(previous.syntax_element(), front.syntax_element(), text) {
                break;
            }
            run.push(previous.syntax_element());
            front = previous;
        }
        run
    }

    /// Whether `previous` is a `JSDoc` comment attached to `front`: a `/**`
    /// block separated from it by whitespace holding at most one line break.
    fn attaches(&self, previous: Node<'_>, front: Node<'_>, text: &str) -> bool {
        let is_jsdoc = previous.kind_id() == self.kinds.comment
            && text
                .get(previous.byte_range())
                .is_some_and(|comment| comment.trim_start().starts_with(JSDOC_OPEN));
        let adjacent = text
            .get(previous.end_byte()..front.start_byte())
            .is_some_and(|gap| {
                gap.chars().all(char::is_whitespace)
                    && gap.bytes().filter(|byte| *byte == LINE_FEED).count() <= 1
            });
        is_jsdoc && adjacent
    }

    /// The attached `JSDoc` before `statement` as one documentation block, and
    /// each comment's range; empty when nothing attaches or every block is
    /// empty once its markers are stripped.
    fn attached_jsdoc(
        &self,
        statement: Visited<'_, '_>,
        text: &str,
    ) -> Result<(Vec<Documentation>, Vec<ByteRange>), RiftError> {
        let mut run = self.jsdoc_run(statement, text);
        run.reverse();
        let mut blocks = Vec::with_capacity(run.len());
        let mut ranges = Vec::with_capacity(run.len());
        for comment in run {
            let written = text
                .get(comment.byte_range())
                .map(jsdoc_text)
                .unwrap_or_default();
            if !written.is_empty() {
                blocks.push(written);
            }
            ranges.push(extract::byte_range(comment)?);
        }
        if blocks.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let documentation = Documentation {
            format: DocumentationFormat::Markdown,
            text: blocks.join(LineEnding::Lf.as_str()),
        };
        Ok((vec![documentation], ranges))
    }

    /// Whether an `export_statement` wraps the declaration: its direct
    /// parent, or the declaration and TypeScript `declare` wrappers
    /// directly carrying it.
    fn wrapped_by_export(&self, visited: Visited<'_, '_>) -> bool {
        self.declaration_export(visited).is_some()
    }

    /// Whether the declaration's own file, namespace or module body exports its name.
    fn named_export(&self, visited: Visited<'_, '_>, name: &str) -> bool {
        if self.exports.names.is_empty() {
            return false;
        }
        let mut statement = visited;
        while let Some(parent) = statement.parent().filter(|parent| {
            let node = parent.syntax_element();
            self.kinds.is_declaration_statement(node)
                || self.kinds.ambient_declaration == Some(node.kind_id())
                || node.kind_id() == self.kinds.expression_statement
                || node.kind_id() == self.kinds.export_statement
        }) {
            statement = parent;
        }
        statement.parent().is_some_and(|scope| {
            self.exports
                .names
                .contains(&(scope.syntax_element().id(), name))
        })
    }

    /// The authored `accessibility_modifier` text on `syntax element`; `None` when the
    /// grammar spells none or the declaration carries none.
    fn accessibility(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        let modifier = self.kinds.accessibility_modifier?;
        let mut cursor = syntax_element.walk();
        syntax_element
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == modifier)
            .and_then(|child| text.get(child.byte_range()))
            .map(Into::into)
    }

    /// The kind's body or value field span; `None` when this syntax element omits the
    /// field - a bodyless signature, a valueless declarator.
    fn body_range(
        &self,
        syntax_element: Node<'_>,
        kind: EcmaScriptSymbolKind,
    ) -> Result<Option<ByteRange>, RiftError> {
        let Some(body) =
            syntax_element.child_by_field_id(self.kinds.field(kind.body_field()).get())
        else {
            return Ok(None);
        };
        extract::byte_range(body).map(Some)
    }
}

const TYPE_LITERAL: &str = "$type-literal";
const OBJECT_LITERAL: &str = "$object-literal";
const BODY_LITERAL: &str = "$body-literal";

impl crate::SyntaxSymbol {
    /// The extra path component that keeps a literal member apart from a
    /// local binding of the same name in the enclosing declaration.
    #[must_use]
    pub fn ecmascript_literal_scope(&self) -> Option<&'static str> {
        if !matches!(
            EcmaScriptSymbolKind::parse(self.kind),
            Some(EcmaScriptSymbolKind::Property | EcmaScriptSymbolKind::Method)
        ) {
            return None;
        }
        let parent = self.container.as_deref().unwrap_or_default();
        let suffix = self.qualified_name.strip_prefix(parent)?;
        let suffix = if parent.is_empty() {
            suffix
        } else {
            suffix.strip_prefix('.')?
        };
        let (scope, _) = suffix.split_once('.')?;
        let label = match scope {
            TYPE_LITERAL => TYPE_LITERAL,
            OBJECT_LITERAL => OBJECT_LITERAL,
            BODY_LITERAL => BODY_LITERAL,
            _ => return None,
        };
        (suffix == ecmascript_qualified_name(label, &self.name)).then_some(label)
    }
}

impl GrammarRules for EcmaScriptRules<'_> {
    fn continues_binding(&self, parent: Node<'_>, child: Node<'_>) -> bool {
        let id = parent.kind_id();
        self.kinds.binding_patterns.contains(&id)
            || (id == self.kinds.pair_pattern
                && self.kinds.child(parent, EcmaScriptGrammarField::Value) == Some(child))
            || (self.kinds.default_patterns.contains(&id)
                && self.kinds.child(parent, EcmaScriptGrammarField::Left) == Some(child))
    }

    fn enter(&self, visited: Visited<'_, '_>, depth: usize) {
        let mut scopes = self.scopes.borrow_mut();
        scopes.truncate(depth);
        let mut scope = scopes.last().copied().unwrap_or_default();
        let node = visited.syntax_element();
        let id = node.kind_id();
        if id == self.kinds.formal_parameters {
            scope.in_parameters = true;
        } else if scope.in_parameters
            && (self.kinds.function_values.contains(&id)
                || self.kinds.receiver_resets.contains(&id)
                || id == self.kinds.expression_statement
                || self
                    .kinds
                    .symbol_kind(node)
                    .is_some_and(|kind| kind != EcmaScriptSymbolKind::Property))
        {
            scope.in_parameters = false;
        }
        let Some(modules) = &self.kinds.module_scopes else {
            scopes.push(scope);
            return;
        };
        scope.types = self.kinds.child_type_scope(node, scope.types);
        scope.ambient |= self.kinds.ambient_declaration == Some(node.kind_id());
        if node.kind_id() == self.kinds.program
            || visited.parent().is_some_and(|parent| {
                let owner = parent.syntax_element();
                modules.declarations.contains(&owner.kind_id())
                    && self.kinds.child(owner, EcmaScriptGrammarField::Body) == Some(node)
            })
        {
            scope.implicit_export = (self.declaration_file || scope.ambient)
                && !self.exports.closed_bodies.contains(&node.id());
        }
        scopes.push(scope);
    }

    fn ecmascript_implicit_export(&self, _visited: Visited<'_, '_>) -> bool {
        self.enclosing_scope().implicit_export
    }

    fn export_binding(
        &self,
        visited: Visited<'_, '_>,
        _text: &str,
        qualification: &str,
    ) -> Result<Option<SyntaxExportBinding>, RiftError> {
        let syntax_element = visited.syntax_element();
        if let Some(binding) = self.exports.bindings.get(&syntax_element.id()) {
            Ok(Some(binding.clone()))
        } else if syntax_element.kind_id() == self.kinds.export_specifier {
            self.specifier_binding(visited, qualification)
        } else if syntax_element.kind_id() == self.kinds.export_statement {
            self.statement_binding(syntax_element, qualification)
        } else {
            self.declaration_binding(visited, qualification)
        }
    }

    fn name_range(&self, syntax_element: Node<'_>) -> Result<Option<crate::ByteRange>, RiftError> {
        if self.exports.objects.contains(&syntax_element.id()) {
            return extract::byte_range(syntax_element).map(Some);
        }
        if let Some(name) = self.anonymous_signature(syntax_element) {
            return Ok(Some(name));
        }
        if let Some(written) = self.default_function_name(syntax_element) {
            return Ok(Some(written));
        }
        let named_by_itself = syntax_element.kind_id() == self.kinds.identifier
            || syntax_element.kind_id() == self.kinds.shorthand_property_identifier_pattern
            || syntax_element.kind_id() == self.kinds.property_identifier;
        if let Some((name, _)) = type_parameters::inferred_name_and_branch(syntax_element) {
            return extract::byte_range(name).map(Some);
        }
        if named_by_itself {
            return extract::byte_range(syntax_element).map(Some);
        }
        let parameter_name = self.kinds.formal_parameter_name(syntax_element);
        let wrapped_parameter = self
            .kinds
            .formal_parameter_kinds
            .is_empty()
            .then(|| {
                wrapped_parameters::declared_name(syntax_element)
                    .or_else(|| wrapped_parameters::arrow_parameter_name(syntax_element))
            })
            .flatten();
        let name = self
            .kinds
            .name_syntax_element(syntax_element)
            .or(parameter_name)
            .or(wrapped_parameter)
            .or_else(|| {
                (syntax_element.kind_id() == self.kinds.assignment_expression)
                    .then(|| {
                        self.kinds
                            .child(syntax_element, EcmaScriptGrammarField::Left)
                    })
                    .flatten()
                    .and_then(|left| self.kinds.child(left, EcmaScriptGrammarField::Property))
            });
        name.map(extract::byte_range).transpose()
    }

    fn renders_signature(&self, visited: Visited<'_, '_>) -> bool {
        self.kinds.symbol_kind(visited.syntax_element()) != Some(EcmaScriptSymbolKind::Variable)
    }

    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let syntax_element = visited.syntax_element();
        if self.exports.objects.contains(&syntax_element.id()) {
            return Ok(Some(Declaration {
                name: DEFAULT_EXPORT_NAME.to_owned(),
                kind: EcmaScriptSymbolKind::Object.as_str(),
                kinds: vec![
                    SymbolKind::Value,
                    SymbolKind::MemberContainer,
                    SymbolKind::Public,
                ],
                visibility: None,
                body_range: Some(extract::byte_range(syntax_element)?),
                documentation: Vec::new(),
                documentation_ranges: Vec::new(),
            }));
        }
        if let Some(declaration) = self.assigned_declaration(visited, text)? {
            return Ok(Some(declaration));
        }
        let Some(kind) = self.kinds.symbol_kind(syntax_element) else {
            return self.bound_declaration(visited, text);
        };
        if self
            .kinds
            .member_signatures
            .contains(&syntax_element.kind_id())
            && !visited.parent().is_some_and(|parent| {
                self.kinds
                    .member_bodies
                    .contains(&parent.syntax_element().kind_id())
            })
        {
            return Ok(None);
        }
        let Some(name) = self.declaration_name(syntax_element, kind, text) else {
            return Ok(None);
        };
        let mut kinds = kind.kinds();
        if matches!(
            kind,
            EcmaScriptSymbolKind::Variable
                | EcmaScriptSymbolKind::ClassProperty
                | EcmaScriptSymbolKind::Property
        ) && self.kinds.declaration_type.is_some_and(|field| {
            syntax_element
                .child_by_field_id(field.get())
                .is_some_and(|annotation| {
                    Some(annotation.kind_id()) == self.kinds.type_annotation
                        && annotation.named_child(0).is_some_and(|declared| {
                            Some(declared.kind_id()) == self.kinds.function_type
                        })
                })
        }) {
            kinds.push(SymbolKind::Callable);
        }
        if matches!(
            kind,
            EcmaScriptSymbolKind::Variable
                | EcmaScriptSymbolKind::ClassProperty
                | EcmaScriptSymbolKind::Property
        ) && !kinds.contains(&SymbolKind::Callable)
            && self
                .kinds
                .child(syntax_element, EcmaScriptGrammarField::Value)
                .is_some_and(|value| {
                    self.kinds
                        .function_values
                        .contains(&self.kinds.asserted_value(value).kind_id())
                })
        {
            kinds.push(SymbolKind::Callable);
        }
        if Self::has_token(syntax_element, &[self.kinds.static_token]) {
            kinds.push(SymbolKind::Static);
        }
        if self
            .kinds
            .abstract_declarations
            .contains(&syntax_element.kind_id())
        {
            kinds.push(SymbolKind::Abstract);
        }
        if self.exported(visited, &name) {
            kinds.push(SymbolKind::Public);
        }
        let (documentation, documentation_ranges) =
            self.attached_jsdoc(self.statement(visited), text)?;
        Ok(Some(Declaration {
            name,
            kind: kind.as_str(),
            kinds,
            visibility: self.accessibility(syntax_element, text),
            body_range: self.body_range(syntax_element, kind)?,
            documentation,
            documentation_ranges,
        }))
    }

    fn child_qualification(
        &self,
        syntax_element: Node<'_>,
        text: &str,
        parent: &str,
    ) -> Option<String> {
        if self.kinds.is_global_augmentation(syntax_element) {
            return Some(GLOBAL_AUGMENTATION_NAME.to_owned());
        }
        let name = self.container_name(syntax_element, text)?;
        if self.exports.shadowing.contains(&syntax_element.id()) {
            let exports = self.qualified_name(parent, EXPORTS_NAME);
            return Some(self.qualified_name(&exports, &name));
        }
        Some(self.declaration_qualified_name(syntax_element, text, parent, &name))
    }

    // An inline annotation or a parameter default can have named members.
    // They belong to the literal and introduce no bindings in the function.
    fn declaration_qualified_name(
        &self,
        element: Node<'_>,
        _text: &str,
        parent: &str,
        name: &str,
    ) -> String {
        let scope = self.enclosing_scope();
        let id = element.kind_id();
        let label =
            if scope.types == TypeScope::Literal && self.kinds.member_signatures.contains(&id) {
                TYPE_LITERAL
            } else if scope.in_parameters
                && [
                    self.kinds.pair,
                    self.kinds.shorthand_property_identifier,
                    self.kinds.method_definition,
                ]
                .contains(&id)
            {
                OBJECT_LITERAL
            } else {
                return self.qualified_name(parent, name);
            };
        self.qualified_name(&self.qualified_name(parent, label), name)
    }

    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        if let Some((name, _, _)) = self.assigned_export(syntax_element, text) {
            return Some(name.to_owned());
        }
        if self.exports.objects.contains(&syntax_element.id()) {
            return Some(DEFAULT_EXPORT_NAME.to_owned());
        }
        if self.exports.default_values.contains(&syntax_element.id()) {
            return Some(DEFAULT_EXPORT_NAME.to_owned());
        }
        let kind = self.kinds.symbol_kind(syntax_element)?;
        if !kind.opens_scope() {
            return None;
        }
        self.declaration_name(syntax_element, kind, text)
    }

    /// A constructor parameter property belongs to the class: it drops the
    /// `constructor` scope its parameter list sits in. An export assignment whose name a
    /// declaration at module scope takes belongs to `exports`.
    fn declaration_qualification(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
        qualification: &str,
    ) -> Option<String> {
        if self
            .exports
            .shadowing
            .contains(&visited.syntax_element().id())
        {
            return Some(extract::qualify(
                self.qualification_separator(),
                qualification,
                EXPORTS_NAME,
            ));
        }
        self.kinds.parameter_property(visited, text)?;
        let class = qualification
            .strip_suffix(CONSTRUCTOR_NAME)?
            .strip_suffix(self.qualification_separator())?;
        Some(class.to_owned())
    }

    fn declaration_syntax_element<'tree>(&self, visited: Visited<'_, 'tree>) -> Node<'tree> {
        self.parameter_syntax(visited)
            .map_or_else(|| visited.syntax_element(), |(name, _)| name)
    }

    /// Starts the declaration at the statement carrying it, extended over the
    /// `JSDoc` comments attached before that statement.
    fn declaration_start(&self, visited: Visited<'_, '_>, text: &str) -> usize {
        if let Some((name, _)) = self.parameter_syntax(visited) {
            return name.start_byte();
        }
        let statement = self.statement(visited);
        self.jsdoc_run(statement, text)
            .last()
            .map_or(statement.syntax_element().start_byte(), Node::start_byte)
    }

    fn qualified_name(&self, parent: &str, name: &str) -> String {
        ecmascript_qualified_name(parent, name)
    }

    fn qualification_separator(&self) -> &'static str {
        "."
    }

    fn walk_context(&self) -> Option<extract::WalkContext> {
        let exports = &self.exports;
        let names = exports.names.iter();
        Some(extract::WalkContext::EcmaScript(ModuleContext {
            names: names
                .filter(|(scope, _)| *scope == exports.program)
                .map(|(_, name)| (*name).to_owned())
                .collect(),
            closed: self
                .declaration_file
                .then(|| exports.closed_bodies.contains(&exports.program)),
            commonjs: exports.commonjs.clone(),
        }))
    }

    /// A comment and the decorator of a member belong to what follows them. Only JavaScript
    /// reads types from a comment.
    fn closes_block(&self, statement: Node<'_>) -> bool {
        let typed = !self.kinds.formal_parameter_kinds.is_empty();
        !statement.is_extra()
            && !statement.has_error()
            && statement.kind_id() != self.kinds.decorator
            && (typed || self.parts_documentation(statement))
    }

    /// The name of a class expression comes from the statement around it, which can change
    /// with a member.
    fn member_context(
        &self,
        owner: Node<'_>,
        body: Node<'_>,
        _text: &str,
    ) -> Option<extract::MemberContext> {
        if self.kinds.child(owner, EcmaScriptGrammarField::Body) != Some(body) {
            return None;
        }
        let modules = self.kinds.module_scopes.as_ref();
        if modules.is_some_and(|modules| modules.declarations.contains(&owner.kind_id())) {
            let names = self.exports.names.iter();
            return Some(extract::MemberContext {
                exported: names
                    .filter(|(scope, _)| *scope == body.id())
                    .map(|(_, name)| (*name).to_owned())
                    .collect(),
                closed: self.exports.closed_bodies.contains(&body.id()),
            });
        }
        matches!(
            EcmaScriptNodeKind::parse(owner.kind()),
            Some(
                EcmaScriptNodeKind::ClassDeclaration | EcmaScriptNodeKind::AbstractClassDeclaration
            )
        )
        .then(extract::MemberContext::default)
    }
}

/// Reads the export statements whose owner is an authored global augmentation.
/// The global scope has no retained declaration to stand in for the source witness.
pub(crate) fn global_export_ranges(
    dialect: crate::TypeScriptDialect,
    source: &str,
    limits: SyntaxLimits,
) -> Result<BTreeSet<ByteRange>, RiftError> {
    let grammar = dialect.grammar();
    let kinds = dialect.kinds();
    let mut parser = Parser::new();
    parser
        .set_language(&grammar)
        .map_err(|_| errors::syntax::facts_kind_invalid().error())?;
    let (tree, _) = recovery::parse(&mut parser, source, limits, None)
        .ok_or_else(|| errors::syntax::facts_structure_invalid().error())?;
    let root = tree.root_node();
    let mut ranges = BTreeSet::new();
    let mut pending = vec![(root, 0_usize, false, false)];
    let mut cursor = root.walk();
    let mut visited = 0;
    while let Some((syntax_element, depth, parent_is_global, parent_is_global_body)) = pending.pop()
    {
        visited += 1;
        if !limits.accepts_depth(depth) {
            return errors::syntax::facts_depth_exceeded().fail();
        }
        if !limits.accepts_rows(visited + pending.len() + syntax_element.named_child_count()) {
            return errors::syntax::facts_count_exceeded().fail();
        }
        if parent_is_global_body && syntax_element.kind_id() == kinds.export_statement {
            ranges.insert(extract::byte_range(syntax_element)?);
        }
        let global = kinds.is_global_augmentation(syntax_element);
        let global_body = parent_is_global
            && syntax_element.kind() == EcmaScriptNodeKind::StatementBlock.as_str();
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| {
            (child, depth + 1, global, global_body)
        });
    }
    Ok(ranges)
}

/// One `/** ... */` comment's written text: the delimiters, each line's
/// leading whitespace and `*`, and one space after it stripped, and blank
/// edge lines dropped. `@` tags stay as written.
fn jsdoc_text(comment: &str) -> String {
    let inner = comment
        .trim()
        .strip_prefix(JSDOC_OPEN)
        .and_then(|rest| rest.strip_suffix(BLOCK_COMMENT_CLOSE))
        .unwrap_or_default();
    let lines: Vec<&str> = lines_inclusive(inner)
        .map(|line| {
            let line = without_ending(line).trim_start();
            let line = line.strip_prefix(JSDOC_LINE_MARKER).unwrap_or(line);
            line.strip_prefix(' ').unwrap_or(line).trim_end()
        })
        .collect();
    let first = lines.iter().position(|line| !line.is_empty());
    let last = lines.iter().rposition(|line| !line.is_empty());
    match (first, last) {
        (Some(first), Some(last)) => lines[first..=last].join(LineEnding::Lf.as_str()),
        _ => String::new(),
    }
}

/// Parses one source through a pinned ECMAScript grammar and extracts its
/// named syntax elements and declarations, the shared `analyze` behind all three
/// providers.
///
/// # Errors
///
/// Returns [`RiftError`] for an oversized source, an incompatible
/// grammar, cancellation, or an exceeded tree bound.
pub(crate) fn analyze(
    language: &Language,
    grammar: &tree_sitter::Language,
    kinds: &'static EcmaScriptKinds,
    limits: SyntaxLimits,
    source: SyntaxSource<'_>,
    held: Option<&mut crate::HeldTree>,
) -> Result<SyntaxDocument, RiftError> {
    analyze_ranges(language, grammar, kinds, limits, source, &[], held)
}

/// Parses original source bytes within ordered ranges supplied by the host grammar.
pub(crate) fn analyze_included(
    language: &Language,
    grammar: &tree_sitter::Language,
    kinds: &'static EcmaScriptKinds,
    limits: SyntaxLimits,
    source: SyntaxSource<'_>,
    ranges: &[tree_sitter::Range],
) -> Result<SyntaxDocument, RiftError> {
    analyze_ranges(language, grammar, kinds, limits, source, ranges, None)
}

fn merge_default_signatures(
    symbols: &mut Vec<crate::SyntaxSymbol>,
    export_bindings: &mut Vec<SyntaxExportBinding>,
) {
    let mut signatures = Vec::new();
    let mut redundant = BTreeSet::new();
    symbols.retain(|symbol| {
        if symbol.qualified_name != DEFAULT_EXPORT_NAME
            || symbol.syntax_element_kind != Some(EcmaScriptNodeKind::FunctionSignature.as_str())
        {
            return true;
        }
        let first = signatures.is_empty();
        signatures.extend(symbol.signatures.iter().cloned());
        if !first {
            redundant.extend(symbol.name_range);
        }
        first
    });
    export_bindings.retain(|binding| {
        !binding
            .local
            .is_some_and(|range| redundant.contains(&range))
    });
    if let Some(symbol) = symbols.iter_mut().find(|symbol| {
        symbol.qualified_name == DEFAULT_EXPORT_NAME
            && symbol.syntax_element_kind == Some(EcmaScriptNodeKind::FunctionSignature.as_str())
    }) {
        symbol.signatures = signatures.into();
    }
}

fn analyze_ranges(
    language: &Language,
    grammar: &tree_sitter::Language,
    kinds: &'static EcmaScriptKinds,
    limits: SyntaxLimits,
    source: SyntaxSource<'_>,
    ranges: &[tree_sitter::Range],
    mut held: Option<&mut crate::HeldTree>,
) -> Result<SyntaxDocument, RiftError> {
    limits.admit_source(source)?;
    let mut parser = parser_for_ranges(grammar, ranges)?;
    let parsed = parse(
        &mut parser,
        language,
        limits,
        source.text,
        ranges,
        held.as_deref_mut(),
    );
    let (tree, recovered) =
        parsed.ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    let declaration_file = syntax_cache_path_mode(language, source.path) != 0;
    let repaired = if declaration_file && ranges.is_empty() && tree.root_node().has_error() {
        recovery::anonymous_defaults(&mut parser, tree.root_node(), source.text, limits)
    } else {
        None
    };
    let anonymous = repaired.is_some();
    if anonymous && let Some(held) = held.as_deref_mut() {
        held.leave_walk();
    }
    let tree = repaired.unwrap_or(tree);
    let mut rules = EcmaScriptRules {
        kinds,
        text: source.text,
        declaration_file,
        exports: ModuleExports::read(tree.root_node(), source.text, kinds)?,
        scopes: std::cell::RefCell::default(),
        limits,
    };
    let commonjs = commonjs::record(
        tree.root_node(),
        source,
        limits,
        kinds,
        is_javascript(language) && ranges.is_empty() && !recovered && !tree.root_node().has_error(),
        &mut rules.exports.bindings,
    )?;
    rules
        .exports
        .add_commonjs(tree.root_node(), &commonjs, source.text);
    if held.is_some() {
        rules.exports.commonjs = commonjs.state(&rules.exports.bindings)?;
    }
    let walk = extract::Walk {
        root: tree.root_node(),
        source,
        limits,
        language,
        rules: &rules,
    };
    let ((syntax_elements, mut symbols, mut export_bindings), mut capture, visits) =
        collect(walk, ranges.is_empty(), held)?;
    if let Some(capture) = &mut capture
        && !recovered
        && !tree.root_node().has_error()
    {
        capture.record_commonjs_exports(commonjs.closed_export, commonjs.expression_export);
    }
    let parameters = take_parameters(&mut symbols);
    let mut static_facts = capture.map(crate::static_analysis::Capture::finish);
    if let Some(facts) = &mut static_facts {
        facts.set_javascript_default_properties(checked_parameters::default_properties(&symbols));
        let aliases = members::record(&rules, source.text, language, facts, &visits, &mut symbols)?;
        facts.set_member_aliases(aliases);
        if !recovered {
            append_package_declarations(walk, &mut symbols, parameters, facts, &visits)?;
        }
    }
    let variance_errors_only = finish_package_type_recovery(
        language,
        &mut parser,
        tree.root_node(),
        source,
        limits,
        ranges.is_empty() && !recovered,
        &mut symbols,
    );
    symbols.sort_by_key(|symbol| symbol.range.start);
    if anonymous {
        merge_default_signatures(&mut symbols, &mut export_bindings);
    }
    let document = SyntaxDocument::new(
        language.clone(),
        source.path.clone(),
        syntax_elements,
        symbols,
        // Leaving out a body does not make the original source complete.
        recovered || tree.root_node().has_error(),
    )
    .with_source_witness(source)
    .with_variance_errors_only(variance_errors_only)
    .with_export_bindings(export_bindings)
    .with_static_facts(static_facts)
    .with_syntax_limits(limits);
    // Validation reads a whole source. Ranges of a host file are only a part of it.
    Ok(if ranges.is_empty() {
        document.with_invalid_declarations(tree.root_node(), source, limits)
    } else {
        document
    })
}

/// Parses one source. Returns the tree and whether recovery left bodies out of it.
fn parse(
    parser: &mut Parser,
    language: &Language,
    limits: SyntaxLimits,
    text: &str,
    ranges: &[tree_sitter::Range],
    held: Option<&mut crate::HeldTree>,
) -> Option<(tree_sitter::Tree, bool)> {
    if !ranges.is_empty() {
        // A host grammar's ranges already select what this parser reads.
        return crate::held_tree::parse(parser, text, limits, None).map(|tree| (tree, false));
    }
    if ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript) {
        return recovery::parse_typescript(parser, text, limits, held);
    }
    recovery::parse(parser, text, limits, held)
}

/// Walks one source and links its syntax elements for the passes after the walk. Only a source
/// parsed `whole` has facts, and can follow the walk `held` keeps.
fn collect<'source, 'tree>(
    walk: extract::Walk<'source, 'tree>,
    whole: bool,
    held: Option<&mut crate::HeldTree>,
) -> Result<
    (
        extract::Extraction,
        Option<crate::static_analysis::Capture<'source>>,
        extract::Visits<'tree>,
    ),
    RiftError,
> {
    let extract::Walk {
        root,
        source,
        limits,
        language,
        rules,
    } = walk;
    if !whole {
        let (extraction, visits) =
            extract::extract_with_visits(root, source, limits, language, rules, None)?;
        return Ok((extraction, None, visits));
    }
    let capture = || package_capture(language, source.text);
    let (extraction, capture) = extract::extract_held(walk, capture, held)?;
    let visits = if is_javascript(language) || members::written(root, source.text, capture.facts())
    {
        extract::Visits::of(root)?
    } else {
        extract::Visits::default()
    };
    Ok((extraction, Some(capture), visits))
}

fn package_capture<'source>(
    language: &Language,
    text: &'source str,
) -> crate::static_analysis::Capture<'source> {
    if ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript) {
        crate::static_analysis::Capture::for_edge_typescript(
            text,
            match ShippedLanguage::of(language) {
                Some(ShippedLanguage::TypeScriptTsx) => crate::typescript::TypeScriptDialect::Tsx,
                _ => crate::typescript::TypeScriptDialect::TypeScript,
            },
        )
    } else {
        crate::static_analysis::Capture::for_javascript(text)
    }
}

const DECLARATION_TS: u8 = 1;
const DECLARATION_MTS_CTS: u8 = 2;

/// Classifies the path-dependent facts produced by a shipped syntax provider.
/// Equal source bytes may share facts within the same language, bounds and mode.
/// TypeScript recovers parameters in `.d.ts` and inline import types in all three
/// declaration file extensions. Other source paths use mode zero.
#[must_use]
pub fn syntax_cache_path_mode(language: &Language, path: &ProjectPath) -> u8 {
    if !ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript) {
        return 0;
    }
    let path = path.as_str();
    if path.ends_with(".d.ts") {
        DECLARATION_TS
    } else if path.ends_with(".d.mts") || path.ends_with(".d.cts") {
        DECLARATION_MTS_CTS
    } else {
        0
    }
}

fn finish_package_type_recovery(
    language: &Language,
    parser: &mut Parser,
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    original_unit: bool,
    symbols: &mut [crate::SyntaxSymbol],
) -> bool {
    if !original_unit
        || !ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript)
        || !root.has_error()
    {
        return false;
    }
    if matches!(
        syntax_cache_path_mode(language, source.path),
        DECLARATION_TS | DECLARATION_MTS_CTS
    ) {
        let _ = inline_import_types::recover_type_aliases(parser, root, source, limits, symbols);
    }
    variance::accounts_for_parse_errors(parser, root, source.text, limits)
}

fn parser_for_ranges(
    grammar: &tree_sitter::Language,
    ranges: &[tree_sitter::Range],
) -> Result<Parser, RiftError> {
    let mut parser = Parser::new();
    parser.set_language(grammar).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(grammar.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    assert!(
        parser.set_included_ranges(ranges).is_ok(),
        "host grammar ranges must be ordered and non-overlapping: ranges={ranges:?}",
    );
    Ok(parser)
}

pub(crate) fn checked_local_export_selectors(
    grammar: &tree_sitter::Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    candidates: &[(&SyntaxExportBinding, &crate::SyntaxSymbol)],
) -> Result<BTreeSet<ByteRange>, RiftError> {
    limits.admit_source(source)?;
    if !limits.accepts_rows(candidates.len()) {
        return errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .fail();
    }
    let mut parser = parser_for_ranges(grammar, &[])?;
    let tree = crate::held_tree::parse(&mut parser, source.text, limits, None)
        .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    let root = tree.root_node();
    if root.kind() != EcmaScriptNodeKind::Program.as_str() || root.is_error() {
        return Ok(BTreeSet::new());
    }
    Ok(candidates
        .iter()
        .filter_map(|(binding, target)| complete_local_selector(root, binding, target))
        .collect())
}

fn complete_local_selector(
    root: Node<'_>,
    binding: &SyntaxExportBinding,
    target: &crate::SyntaxSymbol,
) -> Option<ByteRange> {
    let range = binding.local?;
    let local = complete_region(root, range)?;
    let specifier = local.parent()?;
    if specifier.kind() != EcmaScriptNodeKind::ExportSpecifier.as_str()
        || specifier.child_by_field_name("name") != Some(local)
    {
        return None;
    }
    let clause = specifier.parent()?;
    let statement = clause.parent()?;
    if clause.kind() != EcmaScriptNodeKind::ExportClause.as_str()
        || statement.kind() != EcmaScriptNodeKind::ExportStatement.as_str()
        || statement.parent() != Some(root)
        || statement.has_error()
        || statement.child_by_field_name("source").is_some()
        || extract::byte_range(statement).ok()? != binding.range
    {
        return None;
    }
    let declaration = complete_region(root, target.item_range)?;
    if Some(declaration.kind()) != target.syntax_element_kind {
        return None;
    }
    let mut parent = declaration.parent()?;
    while matches!(
        EcmaScriptNodeKind::parse(parent.kind()),
        Some(
            EcmaScriptNodeKind::AmbientDeclaration
                | EcmaScriptNodeKind::ExportStatement
                | EcmaScriptNodeKind::LexicalDeclaration
                | EcmaScriptNodeKind::VariableDeclaration
        )
    ) {
        if parent.has_error() {
            return None;
        }
        parent = parent.parent()?;
    }
    (parent == root).then_some(range)
}

fn complete_region(root: Node<'_>, range: ByteRange) -> Option<Node<'_>> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    let node = root.named_descendant_for_byte_range(start, end)?;
    (start < end && node.byte_range() == (start..end) && !node.has_error()).then_some(node)
}

/// Whether `language` names the JavaScript grammar.
fn is_javascript(language: &Language) -> bool {
    ShippedLanguage::of(language) == Some(ShippedLanguage::JavaScript)
}

fn append_package_declarations(
    walk: extract::Walk<'_, '_>,
    symbols: &mut Vec<crate::SyntaxSymbol>,
    candidates: ParameterDeclarations,
    facts: &crate::StaticFacts,
    visits: &extract::Visits<'_>,
) -> Result<(), RiftError> {
    let (root, language) = (walk.root, walk.language);
    if root.has_error() {
        if syntax_cache_path_mode(language, walk.source.path) == DECLARATION_TS {
            let keys = append_parameters(symbols, candidates.values, facts, Some(root), language);
            checked_parameters::qualify_literal_keys(symbols, &keys);
        }
        return Ok(());
    }
    let source = walk.source.text;
    let ParameterDeclarations {
        values: mut parameters,
        types: type_parameters,
        callable_types,
        index_signatures,
        wrapped,
        arrow_wrapped,
        destructured,
        method_types,
        function_types,
        signature_types,
        declared_signature_types,
        inferred_types,
        mapped_types,
        typed_patterns,
    } = candidates;
    let scoped = if ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript) {
        overload_parameters::capture(symbols, &parameters, facts, root)
    } else {
        scoped_function_parameters::capture(symbols, &parameters, facts)
    };
    let shorthand = if is_javascript(language) {
        shorthand_parameters::capture(symbols, &mut parameters, facts)
    } else {
        Vec::new()
    };
    let keys = append_parameters(symbols, parameters, facts, None, language);
    symbols.extend(scoped);
    symbols.extend(shorthand);
    callback_parameters::append(symbols, facts, source, is_javascript(language));
    checked_parameters::append_under_named_owner(
        symbols,
        type_parameters,
        facts,
        type_parameters::structured,
    );
    type_signature_parameters::append_callable_types(root, symbols, callable_types, facts);
    type_signature_parameters::append_indexes(root, symbols, index_signatures);
    checked_parameters::append_under_named_owner(
        symbols,
        wrapped,
        facts,
        wrapped_parameters::accepted_owner,
    );
    checked_parameters::append_under_named_owner(
        symbols,
        destructured,
        facts,
        wrapped_parameters::accepted_owner,
    );
    checked_parameters::append_under_named_owner(
        symbols,
        method_types,
        facts,
        type_parameters::method,
    );
    checked_parameters::append_under_named_owner(
        symbols,
        function_types,
        facts,
        type_parameters::function,
    );
    type_signature_parameters::append_generic_parameters(
        root,
        symbols,
        signature_types,
        facts,
        "$type-signature",
        type_signature_parameters::callable_signature,
    );
    type_signature_parameters::append_generic_parameters(
        root,
        symbols,
        declared_signature_types,
        facts,
        "$declared-signature",
        type_parameters::declared_signature,
    );
    type_signature_parameters::append_inferred_parameters(symbols, &inferred_types, facts);
    checked_parameters::append_under_named_owner(
        symbols,
        typed_patterns,
        facts,
        wrapped_parameters::accepted_owner,
    );
    type_signature_parameters::append_mapped_types(root, symbols, mapped_types);
    checked_parameters::append_under_checked_owner(symbols, arrow_wrapped, facts, |owner, name| {
        wrapped_parameters::arrow_binding_scope(root, owner, name)
    });
    checked_parameters::qualify_literal_keys(symbols, &keys);
    returned_functions::append(walk, facts, visits, symbols)
}

#[derive(Default)]
struct ParameterDeclarations {
    values: Vec<crate::SyntaxSymbol>,
    types: Vec<crate::SyntaxSymbol>,
    callable_types: Vec<crate::SyntaxSymbol>,
    index_signatures: Vec<crate::SyntaxSymbol>,
    wrapped: Vec<crate::SyntaxSymbol>,
    arrow_wrapped: Vec<crate::SyntaxSymbol>,
    destructured: Vec<crate::SyntaxSymbol>,
    function_types: Vec<crate::SyntaxSymbol>,
    signature_types: Vec<crate::SyntaxSymbol>,
    declared_signature_types: Vec<crate::SyntaxSymbol>,
    inferred_types: Vec<crate::SyntaxSymbol>,
    mapped_types: Vec<crate::SyntaxSymbol>,
    typed_patterns: Vec<crate::SyntaxSymbol>,
    method_types: Vec<crate::SyntaxSymbol>,
}

/// Holds optional parameters aside while existing member facts are resolved.
fn take_parameters(symbols: &mut Vec<crate::SyntaxSymbol>) -> ParameterDeclarations {
    let mut candidates = ParameterDeclarations::default();
    for symbol in symbols.extract_if(.., |symbol| symbol.is_ecmascript_package_binding()) {
        let class = if symbol.is_typescript_type_parameter() {
            &mut candidates.types
        } else if symbol.is_typescript_callable_type_parameter() {
            &mut candidates.callable_types
        } else if symbol.is_typescript_index_signature_parameter() {
            &mut candidates.index_signatures
        } else if symbol.is_javascript_wrapped_parameter() {
            &mut candidates.wrapped
        } else if symbol.is_javascript_arrow_wrapped_parameter() {
            &mut candidates.arrow_wrapped
        } else if symbol.is_javascript_destructured_parameter() {
            &mut candidates.destructured
        } else if symbol.is_typescript_method_type_parameter() {
            &mut candidates.method_types
        } else if symbol.is_typescript_function_type_parameter() {
            &mut candidates.function_types
        } else if symbol.is_typescript_signature_type_parameter() {
            &mut candidates.signature_types
        } else if symbol.is_typescript_declared_signature_type_parameter() {
            &mut candidates.declared_signature_types
        } else if symbol.is_typescript_inference_parameter() {
            &mut candidates.inferred_types
        } else if symbol.is_typescript_mapped_type_parameter() {
            &mut candidates.mapped_types
        } else if symbol.is_typescript_destructured_parameter() {
            &mut candidates.typed_patterns
        } else {
            &mut candidates.values
        };
        class.push(symbol);
    }
    candidates
}

/// Keeps local bindings distinct from keys of object literals in their scope.
fn append_parameters(
    symbols: &mut Vec<crate::SyntaxSymbol>,
    parameters: Vec<crate::SyntaxSymbol>,
    facts: &crate::StaticFacts,
    incomplete_declaration: Option<Node<'_>>,
    language: &Language,
) -> checked_parameters::LiteralKeys {
    let typescript = incomplete_declaration.is_none()
        && ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_typescript);
    let is_local = |symbol: &crate::SyntaxSymbol| {
        typescript
            && symbol.container.is_some()
            && EcmaScriptSymbolKind::Variable.matches(symbol.kind)
    };
    if parameters.is_empty() && (!typescript || !symbols.iter().any(is_local)) {
        return checked_parameters::LiteralKeys::default();
    }
    // Declarations of each qualified name, and how many of them are parameters.
    let mut counts = BTreeMap::<&str, (usize, usize)>::new();
    for symbol in symbols.iter() {
        counts.entry(symbol.qualified_name.as_str()).or_default().0 += 1;
    }
    for parameter in &parameters {
        let count = counts.entry(parameter.qualified_name.as_str()).or_default();
        count.0 += 1;
        count.1 += 1;
    }
    let signatures = symbols
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::FunctionSignature.as_str())
        })
        .filter_map(|symbol| symbol.name_range)
        .collect::<BTreeSet<_>>();
    let anchors = facts
        .parameters()
        .iter()
        .map(|parameter| {
            (
                parameter.name,
                parameter.owner.unwrap_or(parameter.function),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let retained = parameters
        .iter()
        .filter(|symbol| {
            let count = counts.get(symbol.qualified_name.as_str()).copied();
            count.is_some_and(|(_, parameter_count)| parameter_count == 1)
                && (count.is_some_and(|(declarations, _)| declarations == 1)
                    || checked_parameters::distinct_binding(symbols, facts, symbol))
                && symbol
                    .container
                    .as_deref()
                    .and_then(|owner| counts.get(owner))
                    .is_some_and(|&(declarations, _)| declarations == 1)
        })
        .filter(|symbol| rift_core::is_portable_name(&symbol.qualified_name))
        .filter(|symbol| {
            symbol.name_range.is_some_and(|name| {
                anchors.get(&name).is_some_and(|&owner| {
                    incomplete_declaration.is_none_or(|root| {
                        complete_declaration_parameter(root, name, owner).is_some()
                    })
                })
            })
        })
        .filter(|symbol| rift_core::is_portable_name(&symbol.name))
        .map(|symbol| symbol.name_range)
        .collect::<BTreeSet<_>>();
    // A shorthand such as `return { d }` declares a key and reads the local
    // binding. Keep the binding's address and move the key with its members.
    let locals = symbols
        .iter()
        .filter(|symbol| is_local(symbol) && counts[symbol.qualified_name.as_str()].0 > 1)
        .filter_map(|symbol| Some((symbol.name_range?, symbol.qualified_name.as_str())))
        .collect::<BTreeMap<_, _>>();
    let held = parameters
        .iter()
        .filter(|symbol| {
            retained.contains(&symbol.name_range)
                && counts
                    .get(symbol.qualified_name.as_str())
                    .is_some_and(|&(declarations, _)| declarations > 1)
        })
        .map(|symbol| symbol.qualified_name.clone())
        .collect::<BTreeSet<_>>();
    let locals = checked_parameters::local_scopes(facts, &locals);
    symbols.extend(parameters.into_iter().filter_map(|mut symbol| {
        if !retained.contains(&symbol.name_range) {
            return None;
        }
        if signatures.contains(anchors.get(&symbol.name_range?)?) {
            symbol.kind = EcmaScriptSyntheticKind::SignatureParameter.as_str();
        }
        Some(symbol)
    }));
    checked_parameters::LiteralKeys {
        parameters: held,
        locals,
    }
}

/// A declaration file may have an unrelated parse error. Only a complete named
/// signature can own one of its ordinary parameters in that case.
fn complete_declaration_parameter(
    root: Node<'_>,
    name: ByteRange,
    expected_owner: ByteRange,
) -> Option<()> {
    let start = usize::try_from(name.start).ok()?;
    let end = usize::try_from(name.end).ok()?;
    let identifier = root.named_descendant_for_byte_range(start, end)?;
    if start >= end
        || identifier.kind() != EcmaScriptNodeKind::Identifier.as_str()
        || identifier.byte_range() != (start..end)
    {
        return None;
    }
    let parameter = identifier.parent()?;
    if !matches!(
        EcmaScriptNodeKind::parse(parameter.kind()),
        Some(EcmaScriptNodeKind::RequiredParameter | EcmaScriptNodeKind::OptionalParameter)
    ) || parameter.child_by_field_name("pattern") != Some(identifier)
        || parameter.has_error()
    {
        return None;
    }
    let list = parameter.parent()?;
    let signature = list.parent()?;
    if list.kind() != EcmaScriptNodeKind::FormalParameters.as_str()
        || signature.has_error()
        || extract::byte_range(signature.child_by_field_name("name")?).ok()? != expected_owner
    {
        return None;
    }
    let mut container = signature.parent()?;
    match EcmaScriptNodeKind::parse(signature.kind()) {
        Some(EcmaScriptNodeKind::FunctionSignature) => {
            while matches!(
                EcmaScriptNodeKind::parse(container.kind()),
                Some(EcmaScriptNodeKind::AmbientDeclaration | EcmaScriptNodeKind::ExportStatement)
            ) {
                container = container.parent()?;
            }
            (container == root).then_some(())
        }
        Some(EcmaScriptNodeKind::MethodSignature | EcmaScriptNodeKind::AbstractMethodSignature)
            if container.kind() == EcmaScriptNodeKind::ClassBody.as_str() =>
        {
            let class = container.parent()?;
            (matches!(
                EcmaScriptNodeKind::parse(class.kind()),
                Some(
                    EcmaScriptNodeKind::ClassDeclaration
                        | EcmaScriptNodeKind::AbstractClassDeclaration
                )
            ) && class
                .child_by_field_name("name")
                .is_some_and(|name| !name.is_missing()))
            .then_some(())
        }
        _ => None,
    }
}

/// Portable structural kinds for one ECMAScript grammar syntax element kind, shared
/// by all three providers: every declaration kind the rules interpret maps
/// to `Declaration`, and the grammar's suffix conventions classify the rest.
pub(crate) fn syntax_element_kinds(kind: &str) -> Vec<SyntaxKind> {
    match EcmaScriptNodeKind::parse(kind) {
        Some(
            EcmaScriptNodeKind::FunctionDeclaration
            | EcmaScriptNodeKind::GeneratorFunctionDeclaration
            | EcmaScriptNodeKind::ClassDeclaration
            | EcmaScriptNodeKind::MethodDefinition
            | EcmaScriptNodeKind::VariableDeclarator
            | EcmaScriptNodeKind::InterfaceDeclaration
            | EcmaScriptNodeKind::EnumDeclaration
            | EcmaScriptNodeKind::TypeAliasDeclaration
            | EcmaScriptNodeKind::InternalModule
            | EcmaScriptNodeKind::Module
            | EcmaScriptNodeKind::FieldDefinition
            | EcmaScriptNodeKind::PublicFieldDefinition
            | EcmaScriptNodeKind::AbstractClassDeclaration
            | EcmaScriptNodeKind::EnumAssignment,
        ) => vec![SyntaxKind::Declaration, SyntaxKind::Definition],
        Some(
            EcmaScriptNodeKind::FunctionSignature
            | EcmaScriptNodeKind::MethodSignature
            | EcmaScriptNodeKind::PropertySignature
            | EcmaScriptNodeKind::AbstractMethodSignature,
        ) => vec![SyntaxKind::Declaration],
        Some(EcmaScriptNodeKind::LexicalDeclaration | EcmaScriptNodeKind::VariableDeclaration) => {
            vec![SyntaxKind::Declaration, SyntaxKind::Statement]
        }
        Some(EcmaScriptNodeKind::ExportStatement) => {
            vec![SyntaxKind::Export, SyntaxKind::Statement]
        }
        Some(EcmaScriptNodeKind::ImportStatement) => {
            vec![SyntaxKind::Import, SyntaxKind::Statement]
        }
        Some(EcmaScriptNodeKind::StatementBlock) => vec![SyntaxKind::Block],
        Some(
            EcmaScriptNodeKind::ClassBody
            | EcmaScriptNodeKind::InterfaceBody
            | EcmaScriptNodeKind::EnumBody,
        ) => vec![SyntaxKind::Body],
        Some(EcmaScriptNodeKind::RequiredParameter | EcmaScriptNodeKind::OptionalParameter) => {
            vec![SyntaxKind::Parameter]
        }
        Some(EcmaScriptNodeKind::Decorator) => vec![SyntaxKind::Annotation],
        Some(EcmaScriptNodeKind::Comment | EcmaScriptNodeKind::HtmlComment) => {
            vec![SyntaxKind::Comment]
        }
        Some(EcmaScriptNodeKind::TypeAnnotation) => vec![SyntaxKind::TypeExpression],
        Some(
            EcmaScriptNodeKind::ArrowFunction
            | EcmaScriptNodeKind::JsxElement
            | EcmaScriptNodeKind::JsxSelfClosingElement,
        ) => {
            vec![SyntaxKind::Expression]
        }
        _ => suffix_kinds(kind),
    }
}

/// The grammar's spelling conventions for kinds outside the named table.
fn suffix_kinds(kind: &str) -> Vec<SyntaxKind> {
    let mut kinds = Vec::new();
    if kind.ends_with("_statement") {
        kinds.push(SyntaxKind::Statement);
    }
    if kind.ends_with("_expression") {
        kinds.push(SyntaxKind::Expression);
    }
    if kind.ends_with("_type") {
        kinds.push(SyntaxKind::TypeExpression);
    }
    kinds
}

pub(crate) fn restored_symbol_kind(kinds: &EcmaScriptKinds, name: &str) -> Option<&'static str> {
    use EcmaScriptSyntheticKind as Kind;

    if EcmaScriptSymbolKind::Object.matches(name) {
        return Some(EcmaScriptSymbolKind::Object.as_str());
    }
    if name == Kind::Parameter.as_str() {
        return Some(Kind::Parameter.as_str());
    }
    if name == Kind::CallbackParameter.as_str() {
        return Some(Kind::CallbackParameter.as_str());
    }
    if name == Kind::CallbackPatternParameter.as_str() {
        return Some(Kind::CallbackPatternParameter.as_str());
    }
    if name == Kind::OverloadParameter.as_str() {
        return Some(Kind::OverloadParameter.as_str());
    }
    if name == Kind::MethodParameter.as_str() {
        return Some(Kind::MethodParameter.as_str());
    }
    if name == Kind::SignatureParameter.as_str() {
        return Some(Kind::SignatureParameter.as_str());
    }
    if name == Kind::ScopedFunctionParameter.as_str() {
        return Some(Kind::ScopedFunctionParameter.as_str());
    }
    if name == Kind::ShorthandParameter.as_str() && kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::ShorthandParameter.as_str());
    }
    if name == Kind::CallableTypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::CallableTypeParameter.as_str());
    }
    if name == Kind::CallableTypeRestParameter.as_str() && !kinds.formal_parameter_kinds.is_empty()
    {
        return Some(Kind::CallableTypeRestParameter.as_str());
    }
    if name == Kind::CallableTypePatternParameter.as_str()
        && !kinds.formal_parameter_kinds.is_empty()
    {
        return Some(Kind::CallableTypePatternParameter.as_str());
    }
    if name == Kind::IndexSignatureParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::IndexSignatureParameter.as_str());
    }
    if name == Kind::WrappedParameter.as_str() && kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::WrappedParameter.as_str());
    }
    if name == Kind::ArrowWrappedParameter.as_str() && kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::ArrowWrappedParameter.as_str());
    }
    if name == Kind::DestructuredParameter.as_str() && kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::DestructuredParameter.as_str());
    }
    if name == Kind::MethodTypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::MethodTypeParameter.as_str());
    }
    if name == Kind::FunctionTypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::FunctionTypeParameter.as_str());
    }
    if name == Kind::SignatureTypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::SignatureTypeParameter.as_str());
    }
    if name == Kind::DeclaredSignatureTypeParameter.as_str()
        && !kinds.formal_parameter_kinds.is_empty()
    {
        return Some(Kind::DeclaredSignatureTypeParameter.as_str());
    }
    if name == Kind::InferenceParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::InferenceParameter.as_str());
    }
    if name == Kind::TypedDestructuredParameter.as_str() && !kinds.formal_parameter_kinds.is_empty()
    {
        return Some(Kind::TypedDestructuredParameter.as_str());
    }
    if name == Kind::TypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::TypeParameter.as_str());
    }
    if name == Kind::MappedTypeParameter.as_str() && !kinds.formal_parameter_kinds.is_empty() {
        return Some(Kind::MappedTypeParameter.as_str());
    }
    kinds
        .declarations
        .iter()
        .map(|(_, kind)| kind.as_str())
        .find(|word| *word == name)
}

#[cfg(test)]
mod declaration_tests;

#[cfg(test)]
mod export_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolution asserts every kind and field id is non-zero, so resolving
    /// each pinned grammar's table is the proof the vocabulary exists.
    #[test]
    fn test_kind_tables_resolve_on_every_pinned_grammar() {
        let javascript =
            EcmaScriptKinds::resolve_javascript(&tree_sitter_javascript::LANGUAGE.into());
        assert_eq!(javascript.declarations.len(), 8);
        assert!(javascript.accessibility_modifier.is_none());

        for grammar in [
            tree_sitter_typescript::language_typescript(),
            tree_sitter_typescript::language_tsx(),
        ] {
            let typescript = EcmaScriptKinds::resolve_typescript(&grammar);
            assert_eq!(typescript.declarations.len(), 19);
            assert_eq!(typescript.member_signatures.len(), 2);
            assert!(typescript.accessibility_modifier.is_some());
        }
    }

    #[test]
    #[should_panic(
        expected = "must define syntax_element kind used by symbol extraction: \
                               kind=interface_declaration"
    )]
    fn test_typescript_table_refuses_a_grammar_without_the_typescript_kinds() {
        let _ = EcmaScriptKinds::resolve_typescript(&tree_sitter_javascript::LANGUAGE.into());
    }

    /// Every kind word a declaration carries on the wire, pinned.
    #[test]
    fn test_kind_words_are_the_wire_spellings() {
        let words = [
            (EcmaScriptSymbolKind::Object, "object"),
            (EcmaScriptSymbolKind::Function, "function"),
            (EcmaScriptSymbolKind::Class, "class"),
            (EcmaScriptSymbolKind::Method, "method"),
            (EcmaScriptSymbolKind::Variable, "variable"),
            (EcmaScriptSymbolKind::Interface, "interface"),
            (EcmaScriptSymbolKind::Enum, "enum"),
            (EcmaScriptSymbolKind::TypeAlias, "type_alias"),
            (EcmaScriptSymbolKind::Namespace, "namespace"),
            (EcmaScriptSymbolKind::Property, "property"),
            (EcmaScriptSymbolKind::ClassProperty, "property"),
            (EcmaScriptSymbolKind::Field, "field"),
            (EcmaScriptSymbolKind::EnumMember, "enum_member"),
        ];
        assert_eq!(EcmaScriptSymbolKind::parse(""), None);
        assert_eq!(EcmaScriptSymbolKind::parse("unknown_ecmascript_kind"), None);
        for (kind, word) in words {
            assert_eq!(kind.as_str(), word);
            assert!(kind.matches(word));
            assert_eq!(
                EcmaScriptSymbolKind::parse(word).map(EcmaScriptSymbolKind::as_str),
                Some(word)
            );
        }
    }

    /// Every declaration kind the rules interpret carries the `Declaration`
    /// kind, so the syntax element table stays exhaustive over the interpreted
    /// vocabulary.
    #[test]
    fn test_syntax_element_kinds_classify_every_interpreted_declaration_kind() {
        for kind in [
            EcmaScriptNodeKind::FunctionDeclaration.as_str(),
            EcmaScriptNodeKind::GeneratorFunctionDeclaration.as_str(),
            EcmaScriptNodeKind::ClassDeclaration.as_str(),
            EcmaScriptNodeKind::MethodDefinition.as_str(),
            EcmaScriptNodeKind::VariableDeclarator.as_str(),
            EcmaScriptNodeKind::InterfaceDeclaration.as_str(),
            EcmaScriptNodeKind::EnumDeclaration.as_str(),
            EcmaScriptNodeKind::TypeAliasDeclaration.as_str(),
            EcmaScriptNodeKind::InternalModule.as_str(),
            EcmaScriptNodeKind::FunctionSignature.as_str(),
            EcmaScriptNodeKind::MethodSignature.as_str(),
            EcmaScriptNodeKind::PropertySignature.as_str(),
            EcmaScriptNodeKind::FieldDefinition.as_str(),
            EcmaScriptNodeKind::PublicFieldDefinition.as_str(),
            EcmaScriptNodeKind::AbstractClassDeclaration.as_str(),
            EcmaScriptNodeKind::AbstractMethodSignature.as_str(),
            EcmaScriptNodeKind::EnumAssignment.as_str(),
            EcmaScriptNodeKind::LexicalDeclaration.as_str(),
            EcmaScriptNodeKind::VariableDeclaration.as_str(),
        ] {
            assert!(
                syntax_element_kinds(kind).contains(&SyntaxKind::Declaration),
                "kind {kind} must classify as a declaration"
            );
        }
    }

    #[test]
    fn test_syntax_element_kinds_classify_structure_boundaries_and_suffix_conventions() {
        assert_eq!(
            syntax_element_kinds("export_statement"),
            [SyntaxKind::Export, SyntaxKind::Statement]
        );
        assert_eq!(
            syntax_element_kinds("import_statement"),
            [SyntaxKind::Import, SyntaxKind::Statement]
        );
        assert_eq!(syntax_element_kinds("statement_block"), [SyntaxKind::Block]);
        assert_eq!(syntax_element_kinds("class_body"), [SyntaxKind::Body]);
        assert_eq!(syntax_element_kinds("interface_body"), [SyntaxKind::Body]);
        assert_eq!(syntax_element_kinds("enum_body"), [SyntaxKind::Body]);
        assert_eq!(
            syntax_element_kinds("required_parameter"),
            [SyntaxKind::Parameter]
        );
        assert_eq!(syntax_element_kinds("decorator"), [SyntaxKind::Annotation]);
        assert_eq!(syntax_element_kinds("comment"), [SyntaxKind::Comment]);
        assert_eq!(
            syntax_element_kinds("type_annotation"),
            [SyntaxKind::TypeExpression]
        );
        assert_eq!(
            syntax_element_kinds("jsx_element"),
            [SyntaxKind::Expression]
        );
        assert_eq!(
            syntax_element_kinds("return_statement"),
            [SyntaxKind::Statement]
        );
        assert_eq!(
            syntax_element_kinds("binary_expression"),
            [SyntaxKind::Expression]
        );
        assert_eq!(
            syntax_element_kinds("predefined_type"),
            [SyntaxKind::TypeExpression]
        );
        assert_eq!(syntax_element_kinds("identifier"), []);
    }
}
