use crate::EcmaScriptWellKnownName;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use rift_error::RiftError;
use tree_sitter::Node;

use super::{
    StaticAssignedCall, StaticAssignedObject, StaticBinding, StaticBindingKind, StaticBodyMember,
    StaticCallee, StaticDeclaredReturn, StaticFactsParts, StaticFunctionContext, StaticMember,
    StaticMemberCopy, StaticParameter, StaticReexport, StaticReference, StaticReturn, binding,
    call, enclosing, field, identifier, kind,
};
use crate::extract::{Visited, byte_range};
use crate::{ByteRange, SyntaxLimits};
use crate::{EcmaScriptKeyword, EcmaScriptNodeKind, EcmaScriptToken};

mod class_checks;
mod documentation;
mod dynamic_imports;
mod member_callbacks;
mod written_lists;

pub(super) use documentation::Documentation;
pub(crate) use documentation::keeps_documentation;

/// One syntax element that makes its file a module.
#[derive(Debug, Clone, Copy)]
struct ModuleMark;

crate::extract::unmoved!(ModuleMark);

/// What makes a file a module, with a row for every syntax element that does.
#[derive(Debug, Clone, Default)]
pub(super) struct ModuleRows {
    syntax: Vec<ModuleMark>,
    statements: Vec<ModuleMark>,
}

crate::extract::row_lists! {
    ModuleRows { syntax, statements } values {}
}

impl ModuleRows {
    /// Takes what the syntax element recorded last says of its file.
    pub(super) fn take(&mut self, facts: &mut StaticFactsParts) {
        if std::mem::take(&mut facts.javascript_module_syntax) {
            self.syntax.push(ModuleMark);
        }
        if std::mem::take(&mut facts.javascript_module_statement) {
            self.statements.push(ModuleMark);
        }
    }

    pub(super) fn settle(&self, facts: &mut StaticFactsParts) {
        facts.javascript_module_syntax = !self.syntax.is_empty();
        facts.javascript_module_statement = !self.statements.is_empty();
    }
}

pub(super) struct Kinds {
    syntax: &'static crate::ecmascript::EcmaScriptKinds,
    identifier: u16,
    property_identifier: u16,
    shorthand: u16,
    excluded_values: Vec<u16>,
    receivers: [u16; 2],
    private_property: u16,
    type_identifier: Option<u16>,
    nested_type: Option<u16>,
    type_parameter: Option<u16>,
    infer: Option<u16>,
    type_shapes: Option<TypeShapeKinds>,
    annotation: Option<u16>,
    asserted: Option<u16>,
    generic: Option<u16>,
    type_alias: Option<u16>,
    type_field: Option<u16>,
    parameter_wrappers: Vec<u16>,
    /// Object, array and rest binding patterns, in that order.
    patterns: [u16; 3],
    shorthand_pattern: u16,
    pair_pattern: u16,
    /// An object literal and one of its `key: value` members.
    object_literal: [u16; 2],
    default_patterns: [u16; 2],
    pattern: Option<u16>,
    call: u16,
    /// Opening tags only; the TypeScript grammar without JSX has none.
    jsx_openings: Vec<u16>,
    member: u16,
    subscript: u16,
    parenthesized: u16,
    new: u16,
    /// The string wrapper and an unescaped value fragment.
    string_literal: [u16; 2],
    number_literal: u16,
    variable: u16,
    var: u16,
    /// The `var` keyword a loop head binds with.
    var_keyword: u16,
    for_in: u16,
    /// Every loop statement.
    loops: [u16; 4],
    loop_kind: u16,
    assignment: [u16; 2],
    update: u16,
    binary: u16,
    function: [u16; 2],
    named_expression: [u16; 3],
    class: u16,
    class_expression: u16,
    class_body: u16,
    edge_types: Vec<u16>,
    parameters: u16,
    argument_list: u16,
    return_statement: u16,
    arrow: u16,
    import: u16,
    import_clause: u16,
    import_specifier: u16,
    namespace_import: u16,
    export_specifier: u16,
    export: u16,
    module_syntax: ModuleSyntaxKinds,
    with: u16,
    catch: u16,
    scopes: [u16; 8],
    pub(super) function_scopes: [u16; 8],
    /// TypeScript namespace declarations, whose bodies are `var` scopes; empty in JavaScript.
    namespaces: Vec<u16>,
    name: u16,
    value: u16,
    callee: u16,
    object: u16,
    property: u16,
    index: u16,
    constructor: u16,
    arguments: u16,
    source: u16,
    alias: u16,
    left: u16,
    right: u16,
    argument: u16,
    parameter: u16,
}

struct ModuleSyntaxKinds {
    meta_property: u16,
    await_expression: u16,
    await_token: u16,
}

impl ModuleSyntaxKinds {
    fn resolve(grammar: &tree_sitter::Language) -> Self {
        let await_token = grammar.id_for_node_kind(EcmaScriptNodeKind::Await.as_str(), false);
        assert!(
            await_token != 0,
            "the pinned ECMAScript grammar must define the await token"
        );
        Self {
            meta_property: kind(grammar, EcmaScriptNodeKind::MetaProperty.as_str()),
            await_expression: kind(grammar, EcmaScriptNodeKind::AwaitExpression.as_str()),
            await_token,
        }
    }
}

/// Grammar kinds read from TypeScript type declarations only.
struct TypeShapeKinds {
    interface: u16,
    /// Call and construct signatures, then function and constructor types.
    signatures: [u16; 4],
    /// Bodies that can hold a signature member, then the parenthesized type wrapper.
    signature_holders: [u16; 3],
    /// The `get` keyword of an accessor.
    getter: u16,
    /// Field holding a callable's declared return type.
    return_type: u16,
    /// A method with a body and a `return` statement.
    method: u16,
    return_statement: u16,
    /// Field holding an arrow function's or a function's body.
    body: u16,
    /// Fields holding a type parameter's constraint and a pattern pair's key.
    constraint: u16,
    key: u16,
    /// A member of an object type with a name and a type.
    property_signature: u16,
    /// A union of written types.
    union: u16,
    /// An array type, a `readonly` type operator and a generic's type argument list.
    array: [u16; 3],
    /// The type parameter list of a declaration.
    type_parameters: u16,
    /// The `extends` clause of a class.
    extends: u16,
}

impl TypeShapeKinds {
    fn resolve(grammar: &tree_sitter::Language) -> Self {
        let id = |name| kind(grammar, name);
        Self {
            interface: id(EcmaScriptNodeKind::InterfaceDeclaration.as_str()),
            signatures: [
                id(EcmaScriptNodeKind::CallSignature.as_str()),
                id(EcmaScriptNodeKind::ConstructSignature.as_str()),
                id(EcmaScriptNodeKind::FunctionType.as_str()),
                id(EcmaScriptNodeKind::ConstructorType.as_str()),
            ],
            signature_holders: [
                id(EcmaScriptNodeKind::InterfaceBody.as_str()),
                id(EcmaScriptNodeKind::ObjectType.as_str()),
                id(EcmaScriptNodeKind::ParenthesizedType.as_str()),
            ],
            getter: {
                let id = grammar.id_for_node_kind(EcmaScriptNodeKind::Get.as_str(), false);
                assert_ne!(
                    id, 0,
                    "shipped grammar must define accessor keyword: kind=get"
                );
                id
            },
            return_type: field(grammar, "return_type"),
            method: id(EcmaScriptNodeKind::MethodDefinition.as_str()),
            return_statement: id(EcmaScriptNodeKind::ReturnStatement.as_str()),
            body: field(grammar, "body"),
            constraint: field(grammar, "constraint"),
            key: field(grammar, "key"),
            property_signature: id(EcmaScriptNodeKind::PropertySignature.as_str()),
            union: id(EcmaScriptNodeKind::UnionType.as_str()),
            array: [
                id(EcmaScriptNodeKind::ArrayType.as_str()),
                id(EcmaScriptNodeKind::ReadonlyType.as_str()),
                id(EcmaScriptNodeKind::TypeArguments.as_str()),
            ],
            type_parameters: id(EcmaScriptNodeKind::TypeParameters.as_str()),
            extends: id(EcmaScriptNodeKind::ExtendsClause.as_str()),
        }
    }
}

pub(super) fn kinds() -> &'static Kinds {
    static KINDS: OnceLock<Kinds> = OnceLock::new();
    KINDS.get_or_init(|| {
        Kinds::resolve_edge(
            &crate::javascript::javascript_grammar(),
            crate::javascript::javascript_kinds(),
        )
    })
}

pub(super) fn checked_argument_require_ranges(
    source: &str,
    limits: SyntaxLimits,
    mut ranges: BTreeSet<ByteRange>,
) -> bool {
    if ranges.is_empty() {
        return true;
    }
    if !limits.accepts_bytes(source.len()) {
        return false;
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&crate::javascript::javascript_grammar())
        .is_err()
    {
        return false;
    }
    let Some(tree) = crate::held_tree::parse(&mut parser, source, limits, None) else {
        return false;
    };
    let root = tree.root_node();
    let kinds = kinds();
    let mut pending = vec![(root, 0_usize)];
    let mut cursor = root.walk();
    let mut visited = 0_usize;
    while let Some((node, depth)) = pending.pop() {
        visited += 1;
        if !limits.accepts_depth(depth)
            || !limits.accepts_rows(visited + pending.len() + node.named_child_count())
        {
            return false;
        }
        if node.kind_id() == kinds.call
            && let Ok(range) = byte_range(node)
            && ranges.contains(&range)
            && kinds
                .argument_require(node, source)
                .is_ok_and(|checked| checked)
        {
            ranges.remove(&range);
        }
        crate::extract::push_named_children(&mut pending, &mut cursor, node, |child| {
            (child, depth + 1)
        });
    }
    ranges.is_empty()
}

pub(super) fn edge_typescript_kinds(
    dialect: crate::typescript::TypeScriptDialect,
) -> &'static Kinds {
    static TYPESCRIPT: OnceLock<Kinds> = OnceLock::new();
    static TSX: OnceLock<Kinds> = OnceLock::new();
    let cache = match dialect {
        crate::typescript::TypeScriptDialect::TypeScript => &TYPESCRIPT,
        crate::typescript::TypeScriptDialect::Tsx => &TSX,
    };
    cache.get_or_init(|| Kinds::resolve_edge(&dialect.grammar(), dialect.kinds()))
}

fn edge_type_kinds(grammar: &tree_sitter::Language) -> Vec<u16> {
    if grammar.id_for_node_kind(EcmaScriptNodeKind::TypeIdentifier.as_str(), true) == 0 {
        return Vec::new();
    }
    [
        EcmaScriptNodeKind::AbstractClassDeclaration.as_str(),
        EcmaScriptNodeKind::InterfaceDeclaration.as_str(),
        EcmaScriptNodeKind::TypeAliasDeclaration.as_str(),
        EcmaScriptNodeKind::EnumDeclaration.as_str(),
        EcmaScriptNodeKind::InternalModule.as_str(),
        EcmaScriptNodeKind::Module.as_str(),
    ]
    .into_iter()
    .map(|name| kind(grammar, name))
    .collect()
}

/// TypeScript namespace declarations, whose bodies are `var` scopes; none in JavaScript.
fn namespace_kinds(grammar: &tree_sitter::Language) -> Vec<u16> {
    if grammar.id_for_node_kind(EcmaScriptNodeKind::TypeIdentifier.as_str(), true) == 0 {
        return Vec::new();
    }
    [
        EcmaScriptNodeKind::InternalModule,
        EcmaScriptNodeKind::Module,
    ]
    .into_iter()
    .map(|name| kind(grammar, name.as_str()))
    .collect()
}

fn function_declaration_kinds(grammar: &tree_sitter::Language) -> [u16; 2] {
    [
        kind(grammar, EcmaScriptNodeKind::FunctionDeclaration.as_str()),
        kind(
            grammar,
            EcmaScriptNodeKind::GeneratorFunctionDeclaration.as_str(),
        ),
    ]
}

fn named_expression_kinds(grammar: &tree_sitter::Language) -> [u16; 3] {
    [
        kind(grammar, EcmaScriptNodeKind::FunctionExpression.as_str()),
        kind(grammar, EcmaScriptNodeKind::GeneratorFunction.as_str()),
        kind(grammar, EcmaScriptNodeKind::Class.as_str()),
    ]
}

fn function_scope_kinds(grammar: &tree_sitter::Language) -> [u16; 8] {
    use EcmaScriptNodeKind as Kind;
    [
        Kind::Program,
        Kind::FunctionDeclaration,
        Kind::GeneratorFunctionDeclaration,
        Kind::FunctionExpression,
        Kind::GeneratorFunction,
        Kind::ArrowFunction,
        Kind::MethodDefinition,
        Kind::ClassStaticBlock,
    ]
    .map(|name| kind(grammar, name.as_str()))
}

fn scope_kinds(grammar: &tree_sitter::Language, program: u16) -> [u16; 8] {
    let id = |name| kind(grammar, name);
    [
        program,
        id(EcmaScriptNodeKind::StatementBlock.as_str()),
        id(EcmaScriptNodeKind::SwitchBody.as_str()),
        id(EcmaScriptNodeKind::ForStatement.as_str()),
        id(EcmaScriptNodeKind::ForInStatement.as_str()),
        id(EcmaScriptNodeKind::CatchClause.as_str()),
        id(EcmaScriptNodeKind::ClassStaticBlock.as_str()),
        id(EcmaScriptNodeKind::ClassBody.as_str()),
    ]
}

fn excluded_value_kinds(grammar: &tree_sitter::Language) -> Vec<u16> {
    [
        EcmaScriptNodeKind::ImportStatement.as_str(),
        EcmaScriptNodeKind::ExportClause.as_str(),
        EcmaScriptNodeKind::NamespaceExport.as_str(),
        EcmaScriptNodeKind::TypeQuery.as_str(),
        EcmaScriptNodeKind::NestedTypeIdentifier.as_str(),
    ]
    .into_iter()
    .filter_map(|name| {
        let kind = grammar.id_for_node_kind(name, true);
        (kind != 0).then_some(kind)
    })
    .collect()
}

/// The `var` keyword, which the grammar holds without a name of its own.
fn var_keyword_kind(grammar: &tree_sitter::Language) -> u16 {
    let id = grammar.id_for_node_kind(EcmaScriptKeyword::Var.as_str(), false);
    assert_ne!(id, 0, "shipped grammar must define keyword: kind=var");
    id
}

fn jsx_opening_kinds(grammar: &tree_sitter::Language) -> Vec<u16> {
    [
        EcmaScriptNodeKind::JsxOpeningElement,
        EcmaScriptNodeKind::JsxSelfClosingElement,
    ]
    .into_iter()
    .filter_map(|kind| {
        let id = grammar.id_for_node_kind(kind.as_str(), true);
        (id != 0).then_some(id)
    })
    .collect()
}

fn loop_kinds(grammar: &tree_sitter::Language) -> [u16; 4] {
    let id = |name: EcmaScriptNodeKind| kind(grammar, name.as_str());
    [
        id(EcmaScriptNodeKind::ForStatement),
        id(EcmaScriptNodeKind::ForInStatement),
        id(EcmaScriptNodeKind::WhileStatement),
        id(EcmaScriptNodeKind::DoStatement),
    ]
}

/// A named part of an expression, skipping interleaved comments.
fn expression_part(element: Node<'_>, position: usize) -> Option<Node<'_>> {
    let mut cursor = element.walk();
    element
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .nth(position)
}

impl Kinds {
    fn resolve_edge(
        grammar: &tree_sitter::Language,
        syntax: &'static crate::ecmascript::EcmaScriptKinds,
    ) -> Self {
        use EcmaScriptNodeKind as Kind;
        let id = |name: Kind| kind(grammar, name.as_str());
        let field = |name| field(grammar, name);
        let program = id(Kind::Program);
        let function = function_declaration_kinds(grammar);
        let named_expression = named_expression_kinds(grammar);
        let typescript = grammar.id_for_node_kind(Kind::TypeIdentifier.as_str(), true) != 0;
        Kinds {
            syntax,
            identifier: id(Kind::Identifier),
            property_identifier: id(Kind::PropertyIdentifier),
            shorthand: id(Kind::ShorthandPropertyIdentifier),
            excluded_values: excluded_value_kinds(grammar),
            receivers: [id(Kind::This), id(Kind::Super)],
            private_property: id(Kind::PrivatePropertyIdentifier),
            type_identifier: typescript.then(|| id(Kind::TypeIdentifier)),
            nested_type: typescript.then(|| id(Kind::NestedTypeIdentifier)),
            type_parameter: typescript.then(|| id(Kind::TypeParameter)),
            infer: typescript.then(|| id(Kind::InferType)),
            type_shapes: typescript.then(|| TypeShapeKinds::resolve(grammar)),
            annotation: typescript.then(|| id(Kind::TypeAnnotation)),
            asserted: typescript.then(|| id(Kind::AsExpression)),
            generic: typescript.then(|| id(Kind::GenericType)),
            type_alias: typescript.then(|| id(Kind::TypeAliasDeclaration)),
            type_field: typescript.then(|| field("type")),
            parameter_wrappers: if typescript {
                vec![id(Kind::RequiredParameter), id(Kind::OptionalParameter)]
            } else {
                Vec::new()
            },
            patterns: [
                id(Kind::ObjectPattern),
                id(Kind::ArrayPattern),
                id(Kind::RestPattern),
            ],
            shorthand_pattern: id(Kind::ShorthandPropertyIdentifierPattern),
            pair_pattern: id(Kind::PairPattern),
            object_literal: [id(Kind::Object), id(Kind::Pair)],
            default_patterns: [
                id(Kind::AssignmentPattern),
                id(Kind::ObjectAssignmentPattern),
            ],
            pattern: typescript.then(|| field("pattern")),
            call: id(Kind::CallExpression),
            jsx_openings: jsx_opening_kinds(grammar),
            member: id(Kind::MemberExpression),
            subscript: id(Kind::SubscriptExpression),
            parenthesized: id(Kind::ParenthesizedExpression),
            new: id(Kind::NewExpression),
            string_literal: [id(Kind::String), id(Kind::StringFragment)],
            number_literal: id(Kind::Number),
            variable: id(Kind::VariableDeclarator),
            var: id(Kind::VariableDeclaration),
            var_keyword: var_keyword_kind(grammar),
            for_in: id(Kind::ForInStatement),
            loops: loop_kinds(grammar),
            loop_kind: field("kind"),
            assignment: [
                id(Kind::AssignmentExpression),
                id(Kind::AugmentedAssignmentExpression),
            ],
            update: id(Kind::UpdateExpression),
            binary: id(Kind::BinaryExpression),
            function,
            named_expression,
            class: id(Kind::ClassDeclaration),
            class_expression: id(Kind::Class),
            class_body: field("body"),
            edge_types: edge_type_kinds(grammar),
            parameters: id(Kind::FormalParameters),
            argument_list: id(Kind::Arguments),
            return_statement: id(Kind::ReturnStatement),
            arrow: id(Kind::ArrowFunction),
            import: id(Kind::ImportStatement),
            import_clause: id(Kind::ImportClause),
            import_specifier: id(Kind::ImportSpecifier),
            namespace_import: id(Kind::NamespaceImport),
            export_specifier: id(Kind::ExportSpecifier),
            export: id(Kind::ExportStatement),
            module_syntax: ModuleSyntaxKinds::resolve(grammar),
            with: id(Kind::WithStatement),
            catch: id(Kind::CatchClause),
            scopes: scope_kinds(grammar, program),
            function_scopes: function_scope_kinds(grammar),
            namespaces: namespace_kinds(grammar),
            name: field("name"),
            value: field("value"),
            callee: field("function"),
            object: field("object"),
            property: field("property"),
            index: field("index"),
            constructor: field("constructor"),
            arguments: field("arguments"),
            source: field("source"),
            alias: field("alias"),
            left: field("left"),
            right: field("right"),
            argument: field("argument"),
            parameter: field("parameter"),
        }
    }
}

impl Kinds {
    pub(super) fn excludes_values(&self, node: Node<'_>) -> bool {
        self.excluded_values.contains(&node.kind_id())
    }

    pub(super) fn record(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        documentation: &mut Documentation,
        facts: &mut StaticFactsParts,
        excluded: bool,
        function: Option<Visited<'_, '_>>,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let id = syntax_element.kind_id();
        self.record_documented_function(syntax_element, source, documentation, facts)?;
        self.record_object_member(visited, facts)?;
        self.record_body_member(visited, facts)?;
        self.record_written_list(visited, facts)?;
        self.record_returned_value(visited, facts)?;
        self.record_spread_value(syntax_element, facts)?;
        self.record_constructed_member(visited, facts)?;
        self.record_module_statement(visited, source, facts)?;
        self.record_module_syntax(syntax_element, source, facts, function);
        self.record_commonjs_write(visited, source, facts)?;
        self.record_skippable(syntax_element, facts, function)?;
        self.record_reference(visited, source, facts, excluded)?;
        self.record_member(syntax_element, source, facts)?;
        self.record_value(visited, source, facts)?;
        self.record_promise(syntax_element, source, facts)?;
        self.record_dynamic_value(syntax_element, source, facts)?;
        self.record_pattern_values(syntax_element, source, facts)?;
        self.record_element_value(syntax_element, source, facts)?;
        self.record_declared_type(syntax_element, source, facts)?;
        self.record_member_type_shape(syntax_element, source, facts)?;
        self.record_type_signature(syntax_element, facts)?;
        self.record_return_type(syntax_element, source, facts)?;
        self.record_function(visited, source, facts)?;
        self.record_loop(syntax_element, facts)?;
        self.record_class_check(visited, facts)?;
        if self.jsx_openings.contains(&id) {
            self.record_jsx(syntax_element, source, facts)?;
        } else if id == self.call {
            self.record_call(visited, source, facts)?;
        } else if id == self.new {
            if let Some(callee) = syntax_element.child_by_field_id(self.constructor) {
                facts
                    .calls
                    .push(call(syntax_element, callee, StaticCallee::Constructor)?);
            }
        } else if id == self.variable {
            self.record_variable(visited, source, facts)?;
        } else if self.type_parameter == Some(id) {
            self.record_type_parameter(visited, facts)?;
        } else if self.infer == Some(id)
            && let Some((name, branch)) =
                crate::ecmascript::type_parameters::inferred_name_and_branch(syntax_element)
        {
            let name = byte_range(name)?;
            let branch = byte_range(branch)?;
            facts.bindings.push(StaticBinding {
                name,
                scope: ByteRange {
                    start: name.start,
                    end: branch.end,
                },
                available_from: branch.start,
                kind: StaticBindingKind::TypeScriptInference,
            });
        } else if self.function.contains(&id) || id == self.class || self.edge_types.contains(&id) {
            self.record_declaration(visited, source, facts)?;
        } else if id == self.import_specifier || self.is_default_import(visited) {
            self.record_import(visited, source, facts)?;
        } else if id == self.namespace_import {
            self.record_namespace_import(visited, source, facts)?;
        } else if id == self.export_specifier {
            self.record_reexport(visited, source, facts)?;
        } else {
            self.record_shadow_or_mutation(visited, source, facts)?;
        }
        Ok(())
    }

    /// Records a class field, or a member written through `this` in an instance method, whose
    /// value is a `new` expression written in place: the member holds an instance of the
    /// class it constructs until another write replaces it. Records a field declared without
    /// a value too, which leaves the value to a write through `this`.
    fn record_constructed_member(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let (name, value) = match self.syntax.node_kind(syntax_element) {
            Some(
                EcmaScriptNodeKind::FieldDefinition | EcmaScriptNodeKind::PublicFieldDefinition,
            ) => (
                syntax_element
                    .child_by_field_name("property")
                    .or_else(|| syntax_element.child_by_field_id(self.name)),
                syntax_element.child_by_field_id(self.value),
            ),
            _ if syntax_element.kind_id() == self.assignment[0] => (
                syntax_element
                    .child_by_field_id(self.left)
                    .filter(|left| {
                        left.kind_id() == self.member
                            && left
                                .child_by_field_id(self.object)
                                .is_some_and(|object| object.kind_id() == self.receivers[0])
                    })
                    .and_then(|left| left.child_by_field_id(self.property)),
                syntax_element.child_by_field_id(self.right),
            ),
            _ => return Ok(()),
        };
        if syntax_element.kind_id() == self.assignment[0] {
            if !self.in_instance_method(visited) {
                return Ok(());
            }
        } else if let Some(name) = name.filter(|_| value.is_none() && !syntax_element.has_error()) {
            facts.valueless_fields.push(byte_range(name)?);
        }
        if let (Some(name), Some(value)) = (name, value)
            && value.kind_id() == self.new
            && !syntax_element.has_error()
        {
            facts
                .constructed_members
                .push((byte_range(name)?, byte_range(value)?));
        }
        Ok(())
    }

    /// Whether `this` at the element is the instance of a class: the nearest function that
    /// binds `this` is a method that is not static.
    fn in_instance_method(&self, visited: Visited<'_, '_>) -> bool {
        let mut scopes = self.function_scopes;
        // An arrow function takes `this` from where it is written.
        scopes[5] = self.function_scopes[6];
        enclosing(visited, &scopes).is_some_and(|scope| {
            let method = scope.syntax_element();
            let mut cursor = method.walk();
            method.kind_id() == self.function_scopes[6]
                && !method
                    .children(&mut cursor)
                    .any(|child| child.kind() == EcmaScriptKeyword::Static.as_str())
        })
    }

    /// Records a declared name whose initializer is an object literal that ends in a spread
    /// of a name: `const o = { a: 1, ...base }`. The members the spread value has are the
    /// last ones written, so they are the members of `o` that value declares.
    fn record_spread_value(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if element.kind_id() != self.variable {
            return Ok(());
        }
        let Some(name) = element
            .child_by_field_id(self.name)
            .filter(|name| name.kind_id() == self.identifier)
        else {
            return Ok(());
        };
        let mut value = element.child_by_field_id(self.value);
        // Each step descends within the admitted syntax depth.
        while let Some(inner) = value.filter(|node| node.kind_id() == self.parenthesized) {
            value = inner.named_child(0);
        }
        let Some(object) = value.filter(|node| node.kind_id() == self.object_literal[0]) else {
            return Ok(());
        };
        let mut cursor = object.walk();
        let last = object
            .named_children(&mut cursor)
            .filter(|child| !child.is_extra())
            .last();
        let spread = last
            .filter(|child| child.kind() == EcmaScriptNodeKind::SpreadElement.as_str())
            .and_then(|child| child.named_child(0))
            .filter(|argument| argument.kind_id() == self.identifier && !argument.is_missing());
        if let Some(spread) = spread {
            facts
                .spread_values
                .push((byte_range(name)?, byte_range(spread)?));
        }
        Ok(())
    }

    /// Records what a `return` returns, or what an arrow function's expression body is:
    /// an object literal, an instance of a written class, or any other value. Keyed by the name
    /// of the declaration the function belongs to.
    fn record_returned_value(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let (function, value) = if element.kind_id() == self.return_statement {
            // The syntax walk has admitted every enclosing statement's depth.
            let mut enclosing = visited.parent();
            while let Some(candidate) = enclosing {
                let id = candidate.syntax_element().kind_id();
                if id == self.arrow
                    || id == self.function_scopes[6]
                    || self.function.contains(&id)
                    || self.named_expression[..2].contains(&id)
                {
                    break;
                }
                enclosing = candidate.parent();
            }
            let Some(function) = enclosing else {
                return Ok(());
            };
            let mut cursor = element.walk();
            let value = element
                .named_children(&mut cursor)
                .find(|child| !child.is_extra());
            (function, value)
        } else if element.kind_id() == self.arrow {
            let body = self.type_shapes.as_ref().map_or_else(
                || element.child_by_field_name("body"),
                |shapes| element.child_by_field_id(shapes.body),
            );
            match body {
                Some(body) if body.kind_id() != self.scopes[1] => (visited, Some(body)),
                _ => return Ok(()),
            }
        } else {
            return Ok(());
        };
        let function_element = function.syntax_element();
        let owner = if function_element.kind_id() == self.arrow
            || self.named_expression[..2].contains(&function_element.kind_id())
        {
            // A function value belongs to the declaration it initializes.
            function
                .parent()
                .map(Visited::syntax_element)
                .filter(|parent| parent.child_by_field_id(self.value) == Some(function_element))
                .and_then(|parent| parent.child_by_field_id(self.name))
        } else {
            function_element.child_by_field_id(self.name)
        };
        let Some(owner) = owner else {
            return Ok(());
        };
        let owner = byte_range(owner)?;
        let value = self.written_return_value(value);
        let literal = value.filter(|node| node.kind_id() == self.object_literal[0]);
        let returned = self.returned_value(value, function_element)?;
        facts.returned_values.push((owner, returned));
        if self.type_shapes.is_none()
            && let Some((literal, range)) = literal.zip(returned.object())
            && self.plain_return_object(literal)
        {
            facts.plain_return_objects.push(range);
        }
        if self.type_shapes.is_none()
            && self.function.contains(&function_element.kind_id())
            && let Some(value) = value.filter(|node| {
                node.kind() == EcmaScriptNodeKind::TernaryExpression.as_str() && !node.has_error()
            })
        {
            let branches = ["consequence", "alternative"].map(|field| {
                self.written_return_value(value.child_by_field_name(field))
                    .filter(|node| node.kind_id() == self.object_literal[0])
            });
            if let [Some(first), Some(second)] = branches {
                for branch in [first, second] {
                    facts
                        .returned_branch_objects
                        .push((owner, byte_range(branch)?));
                }
            }
        }
        Ok(())
    }

    fn returned_value(
        &self,
        value: Option<Node<'_>>,
        function: Node<'_>,
    ) -> Result<StaticReturn, RiftError> {
        let Some(value) = value else {
            return Ok(StaticReturn::Nothing);
        };
        if EcmaScriptKeyword::Null.matches(value.kind())
            || EcmaScriptWellKnownName::Undefined.matches(value.kind())
        {
            return Ok(StaticReturn::Nothing);
        }
        if value.kind_id() == self.object_literal[0] {
            return Ok(StaticReturn::Object(byte_range(value)?));
        }
        let class = Some(value)
            .filter(|value| value.kind_id() == self.new && !self.states_its_result(function))
            .and_then(|value| value.child_by_field_id(self.constructor))
            .filter(|constructor| self.receiver(*constructor));
        class.map_or(Ok(StaticReturn::Other), |class| {
            Ok(StaticReturn::Instance(byte_range(class)?))
        })
    }

    /// Whether something else than its `return` values decides what a call of the function
    /// gives: a written result type, a generator, or an accessor, whose value is
    /// read and not called.
    fn states_its_result(&self, function: Node<'_>) -> bool {
        let is_annotated = self
            .type_shapes
            .as_ref()
            .is_some_and(|shapes| function.child_by_field_id(shapes.return_type).is_some());
        let mut cursor = function.walk();
        is_annotated
            || function.children(&mut cursor).any(|child| {
                [
                    EcmaScriptKeyword::Get.as_str(),
                    EcmaScriptToken::Star.as_str(),
                ]
                .contains(&child.kind())
            })
    }

    fn written_return_value<'tree>(&self, mut value: Option<Node<'tree>>) -> Option<Node<'tree>> {
        // Each step descends within the admitted syntax depth.
        while let Some(inner) = value.filter(|node| node.kind_id() == self.parenthesized) {
            value = inner.named_child(0);
        }
        value
    }

    /// Records a function written as a member of an object literal: a method, or a
    /// `function` expression given as a `key: value` member. Arrow functions take `this`
    /// from their surroundings and are not recorded.
    fn record_object_member(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let id = element.kind_id();
        let object = if id == self.function_scopes[6] {
            visited.parent()
        } else if self.named_expression[..2].contains(&id) {
            visited
                .parent()
                .filter(|pair| {
                    pair.syntax_element().kind_id() == self.object_literal[1]
                        && pair.syntax_element().child_by_field_id(self.value) == Some(element)
                })
                .and_then(Visited::parent)
        } else {
            return Ok(());
        }
        .map(Visited::syntax_element);
        if let Some(object) = object.filter(|object| object.kind_id() == self.object_literal[0]) {
            facts
                .object_members
                .push((byte_range(element)?, byte_range(object)?));
        }
        Ok(())
    }

    /// Records a member of an object literal, a type literal or a class with the syntax
    /// element that holds the literal or class.
    fn record_body_member(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let member = visited.syntax_element();
        let Some(body) = self.member_body(visited) else {
            return Ok(());
        };
        // A class expression is one value, whose holder stands around the class itself.
        let body = match body.parent() {
            Some(class) if body.syntax_element().kind_id() == self.scopes[7] => class,
            _ => body,
        };
        // The syntax walk has admitted every enclosing element's depth.
        let mut holder = body.parent();
        while let Some(outer) = holder.filter(|outer| {
            matches!(
                EcmaScriptNodeKind::parse(outer.syntax_element().kind()),
                Some(
                    EcmaScriptNodeKind::ParenthesizedExpression
                        | EcmaScriptNodeKind::ParenthesizedType
                        | EcmaScriptNodeKind::AsExpression
                        | EcmaScriptNodeKind::SatisfiesExpression
                        | EcmaScriptNodeKind::TypeAssertion
                        | EcmaScriptNodeKind::NonNullExpression
                        | EcmaScriptNodeKind::TypeAnnotation
                )
            )
        }) {
            holder = outer.parent();
        }
        if let Some(mut holder) = holder {
            if body.syntax_element().kind_id() == self.object_literal[0]
                && matches!(
                    EcmaScriptNodeKind::parse(member.kind()),
                    Some(
                        EcmaScriptNodeKind::Pair | EcmaScriptNodeKind::ShorthandPropertyIdentifier
                    )
                )
            {
                holder = self.array_property_holder(holder);
            }
            facts.body_members.push(StaticBodyMember {
                member: byte_range(member)?,
                body: byte_range(body.syntax_element())?,
                holder: byte_range(holder.syntax_element())?,
            });
        }
        Ok(())
    }

    pub(super) fn record_type_union_branch(
        &self,
        visited: Visited<'_, '_>,
        depth: usize,
        stack: &mut Vec<(usize, crate::ByteRange, Option<crate::ByteRange>)>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(shapes) = &self.type_shapes else {
            return Ok(());
        };
        while stack.last().is_some_and(|(level, ..)| *level >= depth) {
            stack.pop();
        }
        let branch = visited.syntax_element();
        #[cfg(test)]
        super::ANCESTOR_VISITS.set(super::ANCESTOR_VISITS.get() + 1);
        let under_union = visited
            .parent()
            .is_some_and(|parent| parent.syntax_element().kind_id() == shapes.union);
        if branch.kind_id() == shapes.union && !under_union {
            let owner = self
                .type_union_owner(visited, shapes)
                .map(byte_range)
                .transpose()?;
            stack.push((depth, byte_range(branch)?, owner));
        } else if branch.kind_id() == shapes.signature_holders[1]
            && under_union
            && let Some(&(_, union, Some(owner))) = stack.last()
        {
            facts
                .typescript_union_branches
                .push(crate::StaticTypeUnionBranch {
                    owner,
                    union,
                    branch: byte_range(branch)?,
                });
        }
        Ok(())
    }

    fn type_union_owner<'tree>(
        &self,
        union: Visited<'_, 'tree>,
        shapes: &TypeShapeKinds,
    ) -> Option<Node<'tree>> {
        let mut expression = union;
        loop {
            let parent = expression.parent()?;
            match EcmaScriptNodeKind::parse(parent.syntax_element().kind()) {
                Some(EcmaScriptNodeKind::ParenthesizedType) => expression = parent,
                Some(EcmaScriptNodeKind::TypeArguments) => {
                    expression = parent
                        .parent()
                        .filter(|node| Some(node.syntax_element().kind_id()) == self.generic)?;
                }
                Some(EcmaScriptNodeKind::TypeAliasDeclaration) => {
                    // Existing direct unions keep their original placement proof.
                    return (expression.syntax_element() != union.syntax_element()
                        && parent.syntax_element().child_by_field_id(self.value)
                            == Some(expression.syntax_element()))
                    .then_some(parent.syntax_element());
                }
                Some(EcmaScriptNodeKind::TypeAnnotation) => {
                    let callable = parent.parent()?;
                    return (callable
                        .syntax_element()
                        .child_by_field_id(shapes.return_type)
                        == Some(parent.syntax_element()))
                    .then_some(callable.syntax_element());
                }
                _ => return None,
            }
        }
    }

    /// A written initializer can hold objects through consecutive array element positions.
    fn array_property_holder<'walk, 'tree>(
        &self,
        holder: Visited<'walk, 'tree>,
    ) -> Visited<'walk, 'tree> {
        if holder.syntax_element().kind() != EcmaScriptNodeKind::Array.as_str() {
            return holder;
        }
        if let Some(arguments) = holder.parent().filter(|arguments| {
            let node = arguments.syntax_element();
            node.kind_id() == self.argument_list
                && arguments.parent().is_some_and(|parent| {
                    let call = parent.syntax_element();
                    call.kind_id() == self.call
                        && call.child_by_field_name("arguments") == Some(node)
                })
        }) {
            return arguments;
        }
        let mut array = holder;
        while let Some(parent) = array
            .parent()
            .filter(|parent| parent.syntax_element().kind() == EcmaScriptNodeKind::Array.as_str())
        {
            array = parent;
        }
        if array.parent().is_some_and(|parent| {
            let pair = parent.syntax_element();
            [self.object_literal[1], self.variable].contains(&pair.kind_id())
                && pair.child_by_field_name("value") == Some(array.syntax_element())
        }) {
            array
        } else {
            holder
        }
    }

    /// The object literal, type literal or class body a member is written in. A parameter of
    /// a class method that declares a property is a member of the class.
    fn member_body<'walk, 'tree>(
        &self,
        visited: Visited<'walk, 'tree>,
    ) -> Option<Visited<'walk, 'tree>> {
        let member = visited.syntax_element();
        let parent = visited.parent()?;
        let id = parent.syntax_element().kind_id();
        if id == self.parameters && self.parameter_wrappers.contains(&member.kind_id()) {
            let mut cursor = member.walk();
            let property = member.children(&mut cursor).any(|child| {
                matches!(
                    EcmaScriptNodeKind::parse(child.kind()),
                    Some(
                        EcmaScriptNodeKind::AccessibilityModifier
                            | EcmaScriptNodeKind::OverrideModifier
                            | EcmaScriptNodeKind::Readonly
                    )
                )
            });
            return parent
                .parent()
                .filter(|_| property)
                .and_then(Visited::parent)
                .filter(|body| body.syntax_element().kind_id() == self.scopes[7]);
        }
        let type_literal = self
            .type_shapes
            .as_ref()
            .is_some_and(|shapes| shapes.signature_holders[1] == id);
        ((id == self.object_literal[0] || id == self.scopes[7] || type_literal)
            && matches!(
                EcmaScriptNodeKind::parse(member.kind()),
                Some(
                    EcmaScriptNodeKind::Pair
                        | EcmaScriptNodeKind::ShorthandPropertyIdentifier
                        | EcmaScriptNodeKind::MethodDefinition
                        | EcmaScriptNodeKind::PropertySignature
                        | EcmaScriptNodeKind::MethodSignature
                        | EcmaScriptNodeKind::AbstractMethodSignature
                        | EcmaScriptNodeKind::FieldDefinition
                        | EcmaScriptNodeKind::PublicFieldDefinition
                )
            ))
        .then_some(parent)
    }

    /// Records a write of `module.exports` or of a computed key of `module` that runs while
    /// its file does, and whether no condition encloses it.
    fn record_commonjs_write(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        if element.kind_id() != self.assignment[0]
            || !element.child_by_field_id(self.left).is_some_and(|left| {
                text(left, source) == Some(EcmaScriptWellKnownName::ModuleExports.as_str())
                    || (left.kind_id() == self.subscript
                        && left
                            .child_by_field_id(self.object)
                            .and_then(|object| text(object, source))
                            == Some(EcmaScriptWellKnownName::Module.as_str()))
            })
        {
            return Ok(());
        }
        let mut always = true;
        // The syntax walk has admitted every enclosing element's depth.
        let mut parent = visited.parent();
        while let Some(candidate) = parent {
            let id = candidate.syntax_element().kind_id();
            if id == self.scopes[0] {
                facts.commonjs_writes.push((byte_range(element)?, always));
                break;
            }
            let called = self.immediately_called(candidate);
            if !called && (id == self.scopes[7] || self.function_scopes.contains(&id)) {
                break;
            }
            always &= called
                || same_branches(candidate.syntax_element(), source)
                || matches!(
                    EcmaScriptNodeKind::parse(candidate.syntax_element().kind()),
                    Some(
                        EcmaScriptNodeKind::AssignmentExpression
                            | EcmaScriptNodeKind::CallExpression
                            | EcmaScriptNodeKind::ElseClause
                            | EcmaScriptNodeKind::ExpressionStatement
                            | EcmaScriptNodeKind::LexicalDeclaration
                            | EcmaScriptNodeKind::ParenthesizedExpression
                            | EcmaScriptNodeKind::StatementBlock
                            | EcmaScriptNodeKind::VariableDeclaration
                            | EcmaScriptNodeKind::VariableDeclarator
                    )
                );
            parent = candidate.parent();
        }
        Ok(())
    }

    /// Records the source that a `return` of the file or of an immediately called function can
    /// skip. Only the first one of each stays when the walk is finished.
    fn record_skippable(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
        function: Option<Visited<'_, '_>>,
    ) -> Result<(), RiftError> {
        if element.kind_id() != self.return_statement {
            return Ok(());
        }
        let Some(function) = function.filter(|function| {
            function.syntax_element().kind_id() == self.scopes[0]
                || self.immediately_called(*function)
        }) else {
            return Ok(());
        };
        let skipped = crate::ByteRange {
            start: byte_range(element)?.start,
            end: byte_range(function.syntax_element())?.end,
        };
        facts.skippable.push(skipped);
        Ok(())
    }

    /// Whether a function expression is called where it is written: `(function () { .. })()`.
    fn immediately_called(&self, function: Visited<'_, '_>) -> bool {
        let element = function.syntax_element();
        if element.kind_id() != self.named_expression[0]
            || element.child(0).map(|first| first.kind()) == Some(EcmaScriptKeyword::Async.as_str())
        {
            return false;
        }
        let mut callee = function;
        while let Some(outer) = callee
            .parent()
            .filter(|outer| outer.syntax_element().kind_id() == self.parenthesized)
        {
            callee = outer;
        }
        callee.parent().is_some_and(|call| {
            call.syntax_element().kind_id() == self.call
                && call.syntax_element().child_by_field_id(self.callee)
                    == Some(callee.syntax_element())
        })
    }

    fn record_module_statement(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let statement = visited.syntax_element();
        if ![self.import, self.export].contains(&statement.kind_id())
            || visited
                .parent()
                .is_none_or(|parent| parent.syntax_element().kind_id() != self.scopes[0])
        {
            return Ok(());
        }
        facts.javascript_module_statement = true;
        if statement.kind_id() == self.import
            && !statement.has_error()
            && let Some(literal) = statement.child_by_field_id(self.source)
            && !takes_a_type(statement)
            && !statement
                .named_children(&mut statement.walk())
                .any(|child| {
                    child.kind_id() == self.import_clause
                        && child.named_children(&mut child.walk()).any(|name| {
                            !name.is_extra()
                                && (!EcmaScriptNodeKind::NamedImports.matches(name.kind())
                                    || name
                                        .named_children(&mut name.walk())
                                        .any(|item| item.kind_id() == self.import_specifier))
                        })
                })
        {
            facts.unbound_imports.push((
                byte_range(literal)?,
                self.literal(literal, source)?,
                false,
            ));
        }
        if statement.kind_id() == self.import
            && self.type_shapes.is_some()
            && !statement.has_error()
            && let Some(literal) = statement.child_by_field_id(self.source)
        {
            self.record_relative_module_import(literal, source, facts)?;
        }
        Ok(())
    }

    fn record_relative_module_import(
        &self,
        literal: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if self.literal(literal, source)?.is_some()
            && text(literal, source)
                .and_then(|token| token.get(1..))
                .is_some_and(|specifier| {
                    specifier.starts_with("./") || specifier.starts_with("../")
                })
        {
            facts.typescript_module_imports.push(byte_range(literal)?);
        }
        Ok(())
    }

    fn record_module_syntax(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
        function: Option<Visited<'_, '_>>,
    ) {
        let id = element.kind_id();
        if [self.import, self.export].contains(&id)
            || (id == self.module_syntax.meta_property
                && element.child(0).and_then(|first| text(first, source))
                    == Some(EcmaScriptKeyword::Import.as_str()))
        {
            facts.javascript_module_syntax = true;
            return;
        }
        let await_loop = id == self.for_in && {
            let mut cursor = element.walk();
            // Immediate children are bounded by the admitted source and syntax selection.
            element
                .children(&mut cursor)
                .any(|child| child.kind_id() == self.module_syntax.await_token)
        };
        if (id == self.module_syntax.await_expression || await_loop)
            && function
                .is_some_and(|scope| scope.syntax_element().kind_id() == self.function_scopes[0])
        {
            facts.javascript_module_syntax = true;
        }
    }

    fn wrapper_name(name: Option<&str>) -> bool {
        matches!(
            name.and_then(EcmaScriptWellKnownName::parse),
            Some(
                EcmaScriptWellKnownName::Require
                    | EcmaScriptWellKnownName::Module
                    | EcmaScriptWellKnownName::Exports
                    | EcmaScriptWellKnownName::Dirname
                    | EcmaScriptWellKnownName::Filename
            )
        )
    }

    fn record_element_value(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        use super::{StaticValue, StaticValueKind as Form};
        let mut selected = None;
        if element.kind_id() == self.for_in {
            let mut cursor = element.walk();
            if element
                .children(&mut cursor)
                .any(|child| EcmaScriptKeyword::Of.matches(child.kind()))
            {
                selected = element
                    .child_by_field_id(self.left)
                    .filter(|left| left.kind_id() == self.identifier)
                    .zip(element.child_by_field_id(self.right))
                    .map(|(name, value)| (name, value, Form::ForOf));
            }
        } else if element.kind_id() == self.subscript {
            let numeric = element
                .child_by_field_id(self.index)
                .and_then(|index| text(index, source))
                .is_some_and(|text| {
                    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
                });
            if numeric {
                selected = element
                    .child_by_field_id(self.object)
                    .map(|value| (element, value, Form::Index));
            }
        } else if self.generic == Some(element.kind_id()) {
            let name = element.child_by_field_id(self.name);
            if name.and_then(|name| text(name, source))
                == Some(EcmaScriptWellKnownName::MapType.as_str())
                && let Some(shapes) = &self.type_shapes
            {
                let mut cursor = element.walk();
                let args = element
                    .named_children(&mut cursor)
                    .find(|child| child.kind_id() == shapes.array[2]);
                if let Some(args) = args.filter(|args| args.named_child_count() == 2) {
                    selected = name
                        .zip(args.named_child(1))
                        .map(|(name, value)| (name, value, Form::MapValue));
                }
            }
        }
        if let Some((name, value, kind)) = selected {
            facts.values.push(StaticValue {
                range: byte_range(name)?,
                value: byte_range(value)?,
                alternative: None,
                kind,
            });
        }
        if self.generic == Some(element.kind_id())
            && let Some(name) = element.child_by_field_id(self.name)
            && matches!(
                text(name, source).and_then(EcmaScriptWellKnownName::parse),
                Some(EcmaScriptWellKnownName::ArrayType | EcmaScriptWellKnownName::ReadonlyArray)
            )
            && let Some(value) = self.element_type(element, source)
        {
            facts.values.push(StaticValue {
                range: byte_range(value)?,
                value: byte_range(value)?,
                alternative: Some(byte_range(name)?),
                kind: Form::ArrayElement,
            });
        }
        Ok(())
    }

    fn record_pattern_values(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        use super::{StaticValue, StaticValueKind as Form};
        if element.kind_id() != self.variable
            && !self.parameter_wrappers.contains(&element.kind_id())
        {
            return Ok(());
        }
        let pattern = element.child_by_field_id(self.name).or_else(|| {
            self.pattern
                .and_then(|field| element.child_by_field_id(field))
        });
        let Some(pattern) = pattern.filter(|pattern| pattern.kind_id() == self.patterns[0]) else {
            return Ok(());
        };
        let annotation = self
            .type_field
            .and_then(|field| element.child_by_field_id(field))
            .and_then(|annotation| annotation.named_child(0));
        let value = annotation.or_else(|| element.child_by_field_id(self.value));
        let Some(value) = value.filter(|value| !value.has_error() && value.kind_id() != self.call)
        else {
            return Ok(());
        };
        let inline = self
            .type_shapes
            .as_ref()
            .is_some_and(|shapes| value.kind_id() == shapes.signature_holders[1]);
        let mut types = BTreeMap::new();
        if inline {
            let mut cursor = value.walk();
            for member in value.named_children(&mut cursor) {
                let written = self
                    .type_field
                    .and_then(|field| member.child_by_field_id(field))
                    .and_then(|annotation| annotation.named_child(0));
                if let Some((key, written)) = member.child_by_field_id(self.name).zip(written) {
                    types.insert(text(key, source), written);
                }
            }
        }
        let mut cursor = pattern.walk();
        for entry in pattern.named_children(&mut cursor) {
            let (name, key) = if entry.kind_id() == self.shorthand_pattern {
                (Some(entry), Some(entry))
            } else if entry.kind_id() == self.pair_pattern {
                (
                    entry.child_by_field_id(self.value),
                    entry.child_by_field_name("key"),
                )
            } else {
                (None, None)
            };
            let Some((name, key)) = name
                .filter(|name| [self.identifier, self.shorthand_pattern].contains(&name.kind_id()))
                .zip(key.filter(|key| {
                    [self.property_identifier, self.shorthand_pattern].contains(&key.kind_id())
                }))
            else {
                continue;
            };
            let (value, kind) = if inline {
                let Some(written) = types.get(&text(key, source)) else {
                    continue;
                };
                (*written, Form::DestructuredInline)
            } else if annotation.is_some() {
                (value, Form::DestructuredType)
            } else {
                (value, Form::DestructuredValue)
            };
            facts.values.push(StaticValue {
                range: byte_range(name)?,
                value: byte_range(value)?,
                alternative: Some(byte_range(key)?),
                kind,
            });
        }
        Ok(())
    }

    fn record_promise(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        use super::{StaticValue, StaticValueKind};
        if self.generic == Some(element.kind_id()) {
            let name = element.child_by_field_id(self.name);
            if name.and_then(|name| text(name, source))
                == Some(EcmaScriptWellKnownName::Promise.as_str())
                && let Some(shapes) = &self.type_shapes
            {
                let mut cursor = element.walk();
                let arguments = element
                    .named_children(&mut cursor)
                    .find(|child| child.kind_id() == shapes.array[2]);
                if let Some(arguments) = arguments.filter(|args| args.named_child_count() == 1)
                    && let Some(value) = arguments.named_child(0)
                    && let Some(name) = name
                {
                    facts.values.push(StaticValue {
                        range: byte_range(name)?,
                        value: byte_range(value)?,
                        alternative: None,
                        kind: StaticValueKind::Promise,
                    });
                }
            }
        }
        if self.function_scopes.contains(&element.kind_id()) {
            let mut cursor = element.walk();
            if element
                .children(&mut cursor)
                .any(|child| EcmaScriptKeyword::Async.matches(child.kind()))
                && let Some(owner) = self.function_owner(element)?
            {
                facts.values.push(StaticValue {
                    range: owner,
                    value: owner,
                    alternative: None,
                    kind: StaticValueKind::Async,
                });
            }
        }
        Ok(())
    }

    /// Only parentheses may separate a cast from the declaration it types.
    /// For a `JSDoc` cast the visit is the comment beside the expression.
    fn initializes_declaration<'tree>(
        &self,
        mut visited: Visited<'_, 'tree>,
        mut value: Node<'tree>,
    ) -> bool {
        while let Some(parent) = visited.parent() {
            let outer = parent.syntax_element();
            let id = outer.kind_id();
            if id == self.parenthesized {
                visited = parent;
                value = outer;
                continue;
            }
            if self.default_patterns.contains(&id) {
                return outer.child_by_field_id(self.right) == Some(value);
            }
            let untyped_parameter = self.parameter_wrappers.contains(&id)
                && self
                    .type_field
                    .and_then(|field| outer.child_by_field_id(field))
                    .is_none();
            let declaration = id == self.variable
                || id == self.object_literal[1]
                || untyped_parameter
                || matches!(
                    EcmaScriptNodeKind::parse(outer.kind()),
                    Some(
                        EcmaScriptNodeKind::FieldDefinition
                            | EcmaScriptNodeKind::PublicFieldDefinition
                    )
                );
            return declaration && outer.child_by_field_id(self.value) == Some(value);
        }
        false
    }

    fn record_value(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        use super::{StaticValue, StaticValueKind as Form};
        let element = visited.syntax_element();
        if element.has_error() {
            return Ok(());
        }
        let kind = match self.syntax.node_kind(element) {
            Some(EcmaScriptNodeKind::ParenthesizedExpression) => Form::Parenthesized,
            Some(EcmaScriptNodeKind::NonNullExpression) => Form::NonNull,
            Some(EcmaScriptNodeKind::AwaitExpression) => Form::Await,
            Some(EcmaScriptNodeKind::AsExpression | EcmaScriptNodeKind::TypeAssertion) => {
                Form::Assertion
            }
            Some(EcmaScriptNodeKind::SatisfiesExpression) => Form::Satisfies,
            Some(EcmaScriptNodeKind::TernaryExpression) => Form::Conditional,
            Some(EcmaScriptNodeKind::BinaryExpression) => {
                match element
                    .child_by_field_name("operator")
                    .and_then(|operator| text(operator, source))
                    .and_then(EcmaScriptToken::parse)
                {
                    Some(EcmaScriptToken::Coalesce) => Form::Coalesce,
                    Some(EcmaScriptToken::Or) => Form::Or,
                    _ => return Ok(()),
                }
            }
            _ => return Ok(()),
        };
        let (value, alternative) = match kind {
            Form::Assertion => {
                let written = if EcmaScriptNodeKind::TypeAssertion.matches(element.kind()) {
                    expression_part(element, 0).and_then(|arguments| expression_part(arguments, 0))
                } else {
                    expression_part(element, 1)
                };
                // Inference uses the name. References cover the type arguments too.
                (
                    written.and_then(|written| self.type_or_its_name(written)),
                    written.filter(|_| !self.initializes_declaration(visited, element)),
                )
            }
            Form::Satisfies => (expression_part(element, 0), expression_part(element, 1)),
            Form::Conditional => (
                element.child_by_field_name("consequence"),
                element.child_by_field_name("alternative"),
            ),
            Form::Coalesce | Form::Or => (
                element.child_by_field_id(self.left),
                element.child_by_field_id(self.right),
            ),
            _ => (element.named_child(0), None),
        };
        if let Some(value) = value {
            facts.values.push(StaticValue {
                range: byte_range(element)?,
                value: byte_range(value)?,
                alternative: alternative.map(byte_range).transpose()?,
                kind,
            });
        }
        Ok(())
    }

    fn record_member(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let id = element.kind_id();
        if ![self.member, self.subscript].contains(&id) {
            return Ok(());
        }
        let Some(receiver) = element
            .child_by_field_id(self.object)
            .filter(|receiver| !receiver.is_missing())
        else {
            return Ok(());
        };
        let member = if id == self.subscript {
            self.literal_subscript(element, source)
        } else {
            element.child_by_field_id(self.property).filter(|member| {
                [self.property_identifier, self.private_property].contains(&member.kind_id())
                    && !member.is_missing()
            })
        };
        facts.members.push(StaticMember {
            range: byte_range(element)?,
            receiver: byte_range(receiver)?,
            member: member.map(byte_range).transpose()?,
        });
        Ok(())
    }

    /// The key of `element[key]` when it is written as one certain property name.
    fn literal_subscript<'tree>(&self, element: Node<'tree>, source: &str) -> Option<Node<'tree>> {
        let key = element.child_by_field_id(self.index)?;
        if key.kind_id() == self.number_literal && !key.has_error() {
            crate::ecmascript::ecmascript_property_name(text(key, source)?)?;
            return Some(key);
        }
        crate::ecmascript::literal_property_fragment(key, self.string_literal, source)
    }

    fn record_function(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        if element.kind_id() == self.scopes[6] {
            facts.static_blocks.push(byte_range(element)?);
        }
        if element.kind_id() != self.arrow
            && !self.named_expression[..2].contains(&element.kind_id())
        {
            return Ok(());
        }
        let range = byte_range(element)?;
        if self.type_shapes.is_none()
            && let Some(body) = crate::ecmascript::arrow_body_with_wrapped_parameters(element)
        {
            facts
                .javascript_wrapped_arrow_bodies
                .push((range, byte_range(body)?));
        }
        if element.kind_id() != self.arrow {
            facts.function_scopes.push(range);
        }
        let mut value = visited;
        // The syntax walk has admitted every enclosing expression's depth.
        loop {
            facts
                .function_values
                .push((range, byte_range(value.syntax_element())?));
            let Some(parent) = value.parent() else {
                break;
            };
            if !matches!(
                EcmaScriptNodeKind::parse(parent.syntax_element().kind()),
                Some(
                    EcmaScriptNodeKind::ParenthesizedExpression
                        | EcmaScriptNodeKind::AsExpression
                        | EcmaScriptNodeKind::TypeAssertion
                        | EcmaScriptNodeKind::SatisfiesExpression
                        | EcmaScriptNodeKind::NonNullExpression
                )
            ) {
                break;
            }
            value = parent;
        }
        if let Some(context) = self.function_context(value)? {
            facts.function_contexts.push((range, context));
        }
        self.record_import_callback(element, value, source, facts)?;
        self.record_asserted_callback(element, value, source, facts)?;
        self.record_member_callback(element, value, facts)
    }

    /// Types the parameters of a callback passed to a member of a value asserted to an
    /// inline object type: in `(x as { m: (fn: (v: T) => void) => void }).m((v) => ...)`
    /// the parameter `v` is declared `T`. The asserted type, the member's function type and
    /// the callback's function type must all be written; positions without a named type, and
    /// callback parameters with their own annotation, type nothing.
    fn record_asserted_callback(
        &self,
        function: Node<'_>,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(shapes) = &self.type_shapes else {
            return Ok(());
        };
        let value = visited.syntax_element();
        let Some(arguments) = visited
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.argument_list)
        else {
            return Ok(());
        };
        let Some(callee) = arguments
            .parent()
            .map(Visited::syntax_element)
            .filter(|call| call.kind_id() == self.call)
            .and_then(|call| call.child_by_field_id(self.callee))
            .filter(|callee| callee.kind_id() == self.member)
        else {
            return Ok(());
        };
        let arguments = arguments.syntax_element();
        let mut cursor = arguments.walk();
        let Some(index) = arguments
            .named_children(&mut cursor)
            .filter(|argument| !argument.is_extra())
            .position(|argument| argument == value)
        else {
            return Ok(());
        };
        let member = callee
            .child_by_field_id(self.property)
            .and_then(|property| text(property, source));
        let mut object = callee.child_by_field_id(self.object);
        // Each step descends within the admitted syntax depth.
        while let Some(inner) = object.filter(|node| node.kind_id() == self.parenthesized) {
            object = inner.named_child(0);
        }
        let asserted = object
            .filter(|node| Some(node.kind_id()) == self.asserted)
            .and_then(|node| node.named_child(1))
            .map(|written| Self::unparenthesized(written, shapes));
        let Some((asserted, member)) = asserted
            .filter(|written| written.kind_id() == shapes.signature_holders[1])
            .zip(member)
        else {
            return Ok(());
        };
        let mut cursor = asserted.walk();
        let signature = asserted
            .named_children(&mut cursor)
            .filter(|child| child.kind_id() == shapes.property_signature)
            .find(|child| {
                child
                    .child_by_field_id(self.name)
                    .and_then(|name| text(name, source))
                    == Some(member)
            });
        let callback = signature
            .and_then(|signature| self.written_function_type(signature, shapes))
            .and_then(|member_type| self.function_type_parameter(member_type, index))
            .and_then(|parameter| self.written_function_type(parameter, shapes));
        let Some(callback) = callback else {
            return Ok(());
        };
        let own = self.callback_parameters(function);
        for (position, parameter) in own.into_iter().enumerate() {
            let Some(parameter) = self.unannotated_callback_parameter(parameter) else {
                continue;
            };
            let written = self
                .function_type_parameter(callback, position)
                .and_then(|written| {
                    self.type_field
                        .and_then(|field| written.child_by_field_id(field))
                })
                .and_then(|annotation| annotation.named_child(0))
                .map(|written| self.nullable_type(written, source))
                .and_then(|written| self.named_type(written));
            if let Some(written) = written {
                facts
                    .declared_types
                    .push((byte_range(parameter)?, byte_range(written)?));
            }
        }
        Ok(())
    }

    /// The name of a callback parameter to which a written contextual type can apply.
    fn unannotated_callback_parameter<'tree>(&self, parameter: Node<'tree>) -> Option<Node<'tree>> {
        if self
            .type_field
            .is_some_and(|field| parameter.child_by_field_id(field).is_some())
        {
            return None;
        }
        let name = if self.parameter_wrappers.contains(&parameter.kind_id()) {
            parameter.child_by_field_id(self.pattern?)?
        } else {
            parameter
        };
        (name.kind_id() == self.identifier).then_some(name)
    }

    /// The parameters of a function value: its single unparenthesized parameter, or the
    /// entries of its parameter list.
    fn callback_parameters<'tree>(&self, function: Node<'tree>) -> Vec<Node<'tree>> {
        if let Some(single) = function.child_by_field_id(self.parameter) {
            return vec![single];
        }
        let mut cursor = function.walk();
        let Some(list) = function
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == self.parameters)
        else {
            return Vec::new();
        };
        let mut cursor = list.walk();
        list.named_children(&mut cursor)
            .filter(|child| !child.is_extra())
            .collect()
    }

    /// The function type written as the type of `holder` (a member signature or a
    /// parameter), through parentheses.
    fn written_function_type<'tree>(
        &self,
        holder: Node<'tree>,
        shapes: &TypeShapeKinds,
    ) -> Option<Node<'tree>> {
        let annotation = self
            .type_field
            .and_then(|field| holder.child_by_field_id(field))?
            .named_child(0)?;
        Some(Self::unparenthesized(annotation, shapes))
            .filter(|written| written.kind_id() == shapes.signatures[2])
    }

    /// The parameter at `index` of a written function type.
    fn function_type_parameter<'tree>(
        &self,
        function_type: Node<'tree>,
        index: usize,
    ) -> Option<Node<'tree>> {
        let mut cursor = function_type.walk();
        let list = function_type
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == self.parameters)?;
        let mut cursor = list.walk();
        list.named_children(&mut cursor)
            .filter(|child| !child.is_extra())
            .nth(index)
    }

    /// The type a parenthesized type writes.
    fn unparenthesized<'tree>(mut written: Node<'tree>, shapes: &TypeShapeKinds) -> Node<'tree> {
        // Each step descends within the admitted syntax depth.
        while written.kind_id() == shapes.signature_holders[2] {
            let Some(inner) = written.named_child(0) else {
                break;
            };
            written = inner;
        }
        written
    }

    /// The written place that can type the function value `value`: the declaration it
    /// initializes, the call it is an argument of, or the function that returns it.
    fn function_context(
        &self,
        visited: Visited<'_, '_>,
    ) -> Result<Option<StaticFunctionContext>, RiftError> {
        let value = visited.syntax_element();
        let Some(parent) = visited.parent() else {
            return Ok(None);
        };
        let parent_element = parent.syntax_element();
        // An argument position types a callback in either grammar: a declared parameter of
        // the callee, or the element type of an array a standard array method walks.
        if parent_element.kind_id() == self.argument_list
            && let Some(call) = parent.parent()
        {
            let mut cursor = parent_element.walk();
            let index = parent_element
                .named_children(&mut cursor)
                .filter(|argument| !argument.is_extra())
                .position(|argument| argument == value);
            return Ok(match index.and_then(|index| u32::try_from(index).ok()) {
                Some(index) => Some(StaticFunctionContext::Argument {
                    call: byte_range(call.syntax_element())?,
                    index,
                }),
                None => None,
            });
        }
        let Some(shapes) = &self.type_shapes else {
            return Ok(None);
        };
        if parent_element.child_by_field_id(self.value) == Some(value)
            && let Some(name) = parent_element.child_by_field_id(self.name)
        {
            return Ok(Some(StaticFunctionContext::Initializer(byte_range(name)?)));
        }
        if parent_element.kind_id() == self.arrow
            && parent_element.child_by_field_id(shapes.body) == Some(value)
        {
            return Ok(Some(StaticFunctionContext::Returned(byte_range(
                parent_element,
            )?)));
        }
        if parent_element.kind_id() != shapes.return_statement {
            return Ok(None);
        }
        // The syntax walk has admitted every enclosing statement's depth.
        let mut enclosing = parent.parent();
        while let Some(function) = enclosing {
            let id = function.syntax_element().kind_id();
            if id == self.arrow
                || id == shapes.method
                || self.function.contains(&id)
                || self.named_expression[..2].contains(&id)
            {
                return Ok(Some(StaticFunctionContext::Returned(byte_range(
                    function.syntax_element(),
                )?)));
            }
            enclosing = function.parent();
        }
        Ok(None)
    }

    /// Records the named type a function's return annotation writes.
    fn record_return_type(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(shapes) = &self.type_shapes else {
            return Ok(());
        };
        let Some(mut annotation) = element.child_by_field_id(shapes.return_type) else {
            return Ok(());
        };
        if self.annotation == Some(annotation.kind_id()) {
            let mut cursor = annotation.walk();
            let Some(inner) = annotation
                .named_children(&mut cursor)
                .find(|child| !child.is_extra() && !child.is_missing())
            else {
                return Ok(());
            };
            annotation = inner;
        }
        let annotation = self.nullable_type(annotation, source);
        let owner = self.function_owner(element)?;
        if let Some((name, written)) = owner.zip(self.element_type(annotation, source)) {
            facts.element_returns.push((name, byte_range(written)?));
            return Ok(());
        }
        if annotation.kind_id() == shapes.signature_holders[1] {
            // An inline object type: each named member types the value under that key.
            let Some(owner) = owner else {
                return Ok(());
            };
            let mut cursor = annotation.walk();
            for member in annotation.named_children(&mut cursor) {
                if member.kind_id() != shapes.property_signature {
                    continue;
                }
                let written = self
                    .type_field
                    .and_then(|field| member.child_by_field_id(field))
                    .and_then(|annotation| annotation.named_child(0))
                    .and_then(|written| self.named_type(written));
                if let Some((name, written)) = member.child_by_field_id(self.name).zip(written) {
                    facts.declared_returns.push(StaticDeclaredReturn {
                        owner,
                        function: byte_range(element)?,
                        member: Some(byte_range(name)?),
                        annotation: byte_range(written)?,
                    });
                }
            }
            return Ok(());
        }
        if let Some(annotation) = self.named_type(annotation) {
            facts
                .return_types
                .push((byte_range(element)?, byte_range(annotation)?));
            if let Some(owner) = owner {
                facts.declared_returns.push(StaticDeclaredReturn {
                    owner,
                    function: byte_range(element)?,
                    member: None,
                    annotation: byte_range(annotation)?,
                });
            }
        }
        Ok(())
    }

    fn record_type_parameter(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let parameter = visited.syntax_element();
        let name = parameter.child_by_field_id(self.name);
        let scope = visited
            .parent()
            .and_then(Visited::parent)
            .map(Visited::syntax_element);
        if let Some((name, scope)) = name.zip(scope) {
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::Shadow,
            )?);
        }
        if let Some(scope) = scope {
            self.record_type_parameter_errors(parameter, scope, facts)?;
        }
        // A value typed by the parameter has at least the members its constraint names.
        let constraint = self
            .type_shapes
            .as_ref()
            .and_then(|shapes| parameter.child_by_field_id(shapes.constraint))
            .and_then(|constraint| constraint.named_child(0))
            .and_then(|written| self.named_type(written));
        if let Some((name, constraint)) = name.zip(constraint) {
            facts
                .declared_types
                .push((byte_range(name)?, byte_range(constraint)?));
        }
        Ok(())
    }

    /// The one type a union writes besides `null` and `undefined`, or the written type
    /// itself: `T | undefined` and `(T | null)` are written as `T`.
    ///
    /// `Partial<T>`, `Readonly<T>` and `Required<T>` keep every member name of `T`, so
    /// they are written as `T` too. No other utility type is.
    fn nullable_type<'tree>(&self, written: Node<'tree>, source: &str) -> Node<'tree> {
        let mut written = self.nullable_member(written, source);
        // Each argument lies inside the written type the syntax walk has admitted.
        while let Some(inner) = self.projected_argument(written, source) {
            written = self.nullable_member(inner, source);
        }
        written
    }

    /// The single type argument of `Partial<T>`, `Readonly<T>` or `Required<T>`.
    fn projected_argument<'tree>(&self, written: Node<'tree>, source: &str) -> Option<Node<'tree>> {
        let shapes = self.type_shapes.as_ref()?;
        if self.generic != Some(written.kind_id())
            || !matches!(
                written
                    .child_by_field_id(self.name)
                    .and_then(|name| text(name, source))
                    .and_then(EcmaScriptWellKnownName::parse),
                Some(
                    EcmaScriptWellKnownName::Partial
                        | EcmaScriptWellKnownName::Readonly
                        | EcmaScriptWellKnownName::Required
                )
            )
        {
            return None;
        }
        let mut cursor = written.walk();
        let arguments = written
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == shapes.array[2])?;
        let mut cursor = arguments.walk();
        let mut named = arguments
            .named_children(&mut cursor)
            .filter(|child| !child.is_extra());
        let first = named.next()?;
        named.next().is_none().then_some(first)
    }

    fn nullable_member<'tree>(&self, mut written: Node<'tree>, source: &str) -> Node<'tree> {
        let Some(shapes) = &self.type_shapes else {
            return written;
        };
        // The syntax walk has admitted every enclosing type's depth.
        while written.kind_id() == shapes.signature_holders[2] {
            let Some(inner) = written.named_child(0) else {
                return written;
            };
            written = inner;
        }
        if written.kind_id() != shapes.union {
            return written;
        }
        let mut named = None;
        let mut pending = vec![written];
        // Each member lies inside the written type the syntax walk has admitted.
        while let Some(member) = pending.pop() {
            if member.kind_id() == shapes.union || member.kind_id() == shapes.signature_holders[2] {
                let mut cursor = member.walk();
                pending.extend(
                    member
                        .named_children(&mut cursor)
                        .filter(|child| !child.is_extra()),
                );
                continue;
            }
            if text(member, source).is_some_and(|text| {
                EcmaScriptKeyword::Null.matches(text)
                    || EcmaScriptWellKnownName::Undefined.matches(text)
            }) {
                continue;
            }
            if named.replace(member).is_some() {
                return written;
            }
        }
        named.unwrap_or(written)
    }

    /// The named element type an array type writes: `T[]`, `readonly T[]`, `Array<T>` and
    /// `ReadonlyArray<T>`, with `T` a type name or a generic type's name.
    fn element_type<'tree>(&self, written: Node<'tree>, source: &str) -> Option<Node<'tree>> {
        let shapes = self.type_shapes.as_ref()?;
        let written = if written.kind_id() == shapes.array[1] {
            written.named_child(0)?
        } else {
            written
        };
        let element = if written.kind_id() == shapes.array[0] {
            written.named_child(0)?
        } else if self.generic == Some(written.kind_id())
            && matches!(
                written
                    .child_by_field_id(self.name)
                    .and_then(|name| text(name, source))
                    .and_then(EcmaScriptWellKnownName::parse),
                Some(EcmaScriptWellKnownName::ArrayType | EcmaScriptWellKnownName::ReadonlyArray)
            )
        {
            let mut cursor = written.walk();
            let arguments = written
                .named_children(&mut cursor)
                .find(|child| child.kind_id() == shapes.array[2])?;
            let mut cursor = arguments.walk();
            let mut named = arguments
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra());
            let first = named.next()?;
            if named.next().is_some() {
                return None;
            }
            first
        } else {
            return None;
        };
        self.named_type(element)
    }

    /// The name a written type refers to: a type name, or the name of a generic type.
    fn named_type<'tree>(&self, written: Node<'tree>) -> Option<Node<'tree>> {
        let written = if self.generic == Some(written.kind_id()) {
            written.child_by_field_id(self.name)?
        } else {
            written
        };
        (!written.is_missing()
            && (self.type_identifier == Some(written.kind_id())
                || self.nested_type == Some(written.kind_id())))
        .then_some(written)
    }

    /// Names the parser left inside an error of a type parameter list.
    ///
    /// The grammar has no variance annotation, so `out T` parses as a parameter named `out`
    /// followed by an error holding `T`, or as an error holding `out` before the parameter.
    /// Each such name is declared by the list: it shadows outer declarations for the whole
    /// declaration and never resolves outside it. Errors between two parameters are read
    /// with the parameter that follows them, trailing errors with the last parameter.
    fn record_type_parameter_errors(
        &self,
        parameter: Node<'_>,
        scope: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut errors = Vec::new();
        let mut cursor = parameter.walk();
        errors.extend(parameter.children(&mut cursor).filter(Node::is_error));
        // Sibling walks stop at the next parameter, so each is bounded by the list.
        let mut before = parameter.prev_sibling();
        while let Some(sibling) = before.filter(|sibling| sibling.is_error() || !sibling.is_named())
        {
            errors.extend(sibling.is_error().then_some(sibling));
            before = sibling.prev_sibling();
        }
        let mut trailing = Vec::new();
        let mut after = parameter.next_sibling();
        while let Some(sibling) = after.filter(|sibling| sibling.is_error() || !sibling.is_named())
        {
            trailing.extend(sibling.is_error().then_some(sibling));
            after = sibling.next_sibling();
        }
        if after.is_none() {
            errors.append(&mut trailing);
        }
        let available_from = byte_range(scope)?.start;
        for error in errors {
            let mut names = error.walk();
            for name in error.named_children(&mut names) {
                if name.kind_id() == self.identifier || self.type_identifier == Some(name.kind_id())
                {
                    facts.bindings.push(binding(
                        name,
                        scope,
                        available_from,
                        StaticBindingKind::Shadow,
                    )?);
                }
            }
        }
        Ok(())
    }

    /// Records the component an opening tag names as a read and a call, like `Item({})`.
    /// A name in lower case or with a hyphen is an element of the page, not a value.
    fn record_jsx(
        &self,
        opening: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(name) = opening.child_by_field_id(self.name) else {
            return Ok(());
        };
        if opening.has_error() || name.is_missing() || !self.receiver(name) {
            return Ok(());
        }
        if name.kind_id() == self.identifier
            && text(name, source).is_some_and(|name| {
                name.starts_with(|c: char| c.is_ascii_lowercase()) || name.contains('-')
            })
        {
            return Ok(());
        }
        let shape = if name.kind_id() == self.identifier {
            // The walk records the read of a member name, and leaves out a name in a tag.
            facts.references.push(StaticReference {
                target: byte_range(name)?,
                role: rift_core::ReferenceRole::Read,
            });
            StaticCallee::Direct
        } else {
            self.member(name, source)?
        };
        facts.calls.push(call(opening, name, shape)?);
        Ok(())
    }

    fn object_operation(&self, callee: Node<'_>, source: &str) -> Option<EcmaScriptWellKnownName> {
        let receiver = callee.child_by_field_id(self.object)?;
        if !EcmaScriptWellKnownName::Object.matches(text(receiver, source)?) {
            return None;
        }
        let key = if callee.kind_id() == self.subscript {
            self.literal_subscript(callee, source)?
        } else {
            callee.child_by_field_id(self.property)?
        };
        EcmaScriptWellKnownName::parse(&format!(
            "{}.{}",
            EcmaScriptWellKnownName::Object.as_str(),
            text(key, source)?
        ))
    }

    fn record_object_writes(
        &self,
        syntax_element: Node<'_>,
        callee: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(
            operation @ (EcmaScriptWellKnownName::ObjectAssign
            | EcmaScriptWellKnownName::ObjectDefineProperty),
        ) = self.object_operation(callee, source)
            && let Some(args) = syntax_element.child_by_field_id(self.arguments)
        {
            let mut cursor = args.walk();
            let mut arguments = args
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra());
            if let Some(receiver) = arguments.next() {
                let call = byte_range(syntax_element)?;
                let receiver = byte_range(receiver)?;
                for argument in arguments {
                    if operation == EcmaScriptWellKnownName::ObjectDefineProperty {
                        facts
                            .object_writes
                            .push((call, receiver, self.literal(argument, source)?));
                        break;
                    }
                    if argument.kind_id() != self.object_literal[0] {
                        facts.object_writes.push((call, receiver, None));
                        continue;
                    }
                    let mut keys = argument.walk();
                    for entry in argument
                        .named_children(&mut keys)
                        .filter(|child| !child.is_extra())
                    {
                        let key = if EcmaScriptNodeKind::ShorthandPropertyIdentifier
                            .matches(entry.kind())
                        {
                            Some(byte_range(entry)?)
                        } else if let Some(key) = entry.child_by_field_name("key") {
                            if key.kind_id() == self.property_identifier {
                                Some(byte_range(key)?)
                            } else {
                                self.literal(key, source)?
                            }
                        } else {
                            None
                        };
                        facts.object_writes.push((call, receiver, key));
                    }
                }
            }
        }
        Ok(())
    }

    fn record_call(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(callee) = syntax_element
            .child_by_field_id(self.callee)
            .filter(|syntax_element| !syntax_element.is_missing())
        else {
            return Ok(());
        };
        self.record_object_writes(syntax_element, callee, source, facts)?;
        // The TypeScript grammar aliases inline import types to call expressions.
        if EcmaScriptNodeKind::Import.matches(callee.kind())
            && syntax_element.grammar_id() == self.call
        {
            if !syntax_element.has_error()
                && let Some(arguments) = syntax_element.child_by_field_id(self.arguments)
                && let Some(literal) = {
                    let mut cursor = arguments.walk();
                    arguments
                        .named_children(&mut cursor)
                        .find(|child| !child.is_extra())
                }
                && let Some(module) = self.dynamic_import_literal(literal, source)?
            {
                facts.javascript_dynamic_imports.push(module);
            } else {
                facts
                    .unbound_imports
                    .push((byte_range(syntax_element)?, None, false));
            }
            return Ok(());
        }
        if callee.kind_id() == self.identifier
            && text(callee, source) == Some(EcmaScriptWellKnownName::Require.as_str())
            && {
                let mut expression = visited;
                while let Some(outer) = expression
                    .parent()
                    .filter(|outer| outer.syntax_element().kind_id() == self.parenthesized)
                {
                    expression = outer;
                }
                expression.parent().is_some_and(|parent| {
                    EcmaScriptNodeKind::ExpressionStatement.matches(parent.syntax_element().kind())
                })
            }
        {
            let module = syntax_element
                .child_by_field_id(self.arguments)
                .and_then(|arguments| {
                    let mut cursor = arguments.walk();
                    let mut args = arguments
                        .named_children(&mut cursor)
                        .filter(|child| !child.is_extra());
                    let argument = args.next()?;
                    args.next().is_none().then_some(argument)
                })
                .map(|argument| self.dynamic_import_literal(argument, source))
                .transpose()?
                .flatten();
            facts
                .unbound_imports
                .push((byte_range(syntax_element)?, module, true));
        }
        let shape = if callee.kind_id() == self.identifier {
            if text(callee, source) == Some(EcmaScriptWellKnownName::Eval.as_str()) {
                let root = visited.enclosing(0).syntax_element();
                facts.unsupported_bindings.push(byte_range(root)?);
            }
            StaticCallee::Direct
        } else if callee.kind_id() == self.receivers[1] {
            StaticCallee::Constructor
        } else {
            self.member(callee, source)?
        };
        facts.calls.push(call(syntax_element, callee, shape)?);
        if self.type_identifier.is_none()
            && shape == StaticCallee::Direct
            && text(callee, source) == Some(EcmaScriptWellKnownName::Require.as_str())
            && self.argument_require(syntax_element, source)?
        {
            // Keep the call range for the checked binding join. Module statements
            // retain their literal's interior in the same reference carrier.
            facts.references.push(StaticReference {
                target: byte_range(syntax_element)?,
                role: rift_core::ReferenceRole::Import,
            });
        }
        Ok(())
    }

    /// Whether a call is the direct literal require argument of another call.
    fn argument_require(&self, syntax_element: Node<'_>, source: &str) -> Result<bool, RiftError> {
        let named_require = syntax_element
            .child_by_field_id(self.callee)
            .is_some_and(|callee| {
                callee.kind_id() == self.identifier
                    && text(callee, source) == Some(EcmaScriptWellKnownName::Require.as_str())
            });
        let Some(arguments) = syntax_element.parent() else {
            return Ok(false);
        };
        let Some(outer) = arguments.parent() else {
            return Ok(false);
        };
        if !named_require
            || outer.kind_id() != self.call
            || outer.child_by_field_id(self.arguments) != Some(arguments)
            || outer.child_by_field_name("optional_chain").is_some()
            || outer.has_error()
            || syntax_element
                .child_by_field_name("optional_chain")
                .is_some()
        {
            return Ok(false);
        }
        if let Some(inner) = syntax_element.child_by_field_id(self.arguments)
            && inner.named_child_count() == 1
            && let Some(literal) = inner.named_child(0)
            && self.literal(literal, source)?.is_some()
            && let Some(path) = text(literal, source).and_then(|quoted| quoted.get(1..))
            && (path.starts_with("./") || path.starts_with("../"))
        {
            return Ok(true);
        }
        Ok(false)
    }

    fn member(&self, syntax_element: Node<'_>, source: &str) -> Result<StaticCallee, RiftError> {
        let member = if syntax_element.kind_id() == self.member {
            syntax_element
                .child_by_field_id(self.property)
                .filter(|member| {
                    [self.property_identifier, self.private_property].contains(&member.kind_id())
                })
        } else if syntax_element.kind_id() == self.subscript {
            self.literal_subscript(syntax_element, source)
        } else {
            None
        };
        // A call result and a constructed value are receivers too: a declared return type
        // or the constructed class names their members.
        let receiver = syntax_element
            .child_by_field_id(self.object)
            .filter(|receiver| !receiver.is_missing());
        match receiver.zip(member) {
            Some((receiver, member)) => Ok(StaticCallee::Member {
                receiver: byte_range(receiver)?,
                member: byte_range(member)?,
            }),
            None => Ok(StaticCallee::Unsupported),
        }
    }

    fn receiver(&self, receiver: Node<'_>) -> bool {
        [self.identifier, self.member].contains(&receiver.kind_id())
            || self.receivers.contains(&receiver.kind_id())
    }

    fn record_reference(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
        excluded: bool,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let id = element.kind_id();
        let lexical = !excluded
            && [self.identifier, self.shorthand, self.shorthand_pattern].contains(&id)
            && self.value_reference(visited);
        if id == self.member
            || lexical
            || (id == self.subscript && self.literal_subscript(element, source).is_some())
        {
            let access = visited.outer().unwrap_or(visited);
            let parent = access.parent().map(Visited::syntax_element);
            let access = access.syntax_element();
            let assigned = parent.is_some_and(|parent| {
                let assignment = self.assignment.contains(&parent.kind_id())
                    || (parent.kind_id() == self.for_in
                        && parent.child_by_field_id(self.loop_kind).is_none());
                assignment && parent.child_by_field_id(self.left) == Some(access)
            });
            let updated = parent.is_some_and(|parent| parent.kind_id() == self.update);
            let augmented = parent.is_some_and(|parent| parent.kind_id() == self.assignment[1]);
            let target = byte_range(element)?;
            if !assigned || augmented || updated {
                facts.references.push(StaticReference {
                    target,
                    role: rift_core::ReferenceRole::Read,
                });
            }
            if assigned || updated {
                facts.references.push(StaticReference {
                    target,
                    role: rift_core::ReferenceRole::Write,
                });
            }
        } else if self.type_identifier == Some(id) || self.nested_type == Some(id) {
            let parent = visited.parent().map(Visited::syntax_element);
            let declared = parent.is_some_and(|parent| {
                (self.infer == Some(parent.kind_id()) && parent.named_child(0) == Some(element))
                    || (parent.child_by_field_id(self.name) == Some(element)
                        && (self.edge_types.contains(&parent.kind_id())
                            || parent.kind_id() == self.class
                            || self.type_parameter == Some(parent.kind_id())))
            });
            let nested = parent.is_some_and(|parent| self.nested_type == Some(parent.kind_id()));
            if !declared && !nested {
                facts.references.push(StaticReference {
                    target: byte_range(element)?,
                    role: rift_core::ReferenceRole::Type,
                });
            }
        }
        Ok(())
    }

    fn value_reference(&self, visited: Visited<'_, '_>) -> bool {
        let visited = visited.outer().unwrap_or(visited);
        if let Some(recorded) = visited.parent() {
            let (current, parent) = (visited.syntax_element(), recorded.syntax_element());
            let id = parent.kind_id();
            if parent.child_by_field_id(self.name) == Some(current)
                || id == self.parameters
                || (id == self.arrow && parent.child_by_field_id(self.parameter) == Some(current))
                || (id == self.catch && parent.child_by_field_id(self.parameter) == Some(current))
                || (self.parameter_wrappers.contains(&id)
                    && self
                        .pattern
                        .and_then(|field| parent.child_by_field_id(field))
                        == Some(current))
                || (id == self.for_in
                    && parent.child_by_field_id(self.loop_kind).is_some()
                    && parent.child_by_field_id(self.left) == Some(current))
            {
                return false;
            }
        }
        true
    }

    fn record_declared_type(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let name = element.child_by_field_id(self.name).or_else(|| {
            self.pattern
                .and_then(|field| element.child_by_field_id(field))
        });
        let annotation = if self.type_alias == Some(element.kind_id()) {
            element.child_by_field_id(self.value)
        } else {
            self.type_field
                .and_then(|field| element.child_by_field_id(field))
                .or_else(|| self.getter_return_type(element))
                .or_else(|| self.asserted_type(element))
        };
        let Some((name, mut annotation)) = name.zip(annotation) else {
            return Ok(());
        };
        if self.annotation == Some(annotation.kind_id()) {
            let mut cursor = annotation.walk();
            let Some(inner) = annotation
                .named_children(&mut cursor)
                .find(|child| !child.is_extra() && !child.is_missing())
            else {
                return Ok(());
            };
            annotation = inner;
        }
        annotation = self.nullable_type(annotation, source);
        if let Some(element) = self.element_type(annotation, source) {
            facts
                .element_types
                .push((byte_range(name)?, byte_range(element)?));
            return Ok(());
        }
        if self.generic == Some(annotation.kind_id()) {
            let Some(inner) = annotation.child_by_field_id(self.name) else {
                return Ok(());
            };
            annotation = inner;
        }
        if name.is_missing() || annotation.is_missing() {
            return Ok(());
        }
        if let Some(shapes) = &self.type_shapes {
            // The syntax walk has admitted every enclosing type's depth.
            let mut written = annotation;
            while written.kind_id() == shapes.signature_holders[2] {
                let Some(inner) = written.named_child(0) else {
                    break;
                };
                written = inner;
            }
            if written.kind_id() == shapes.signatures[2] {
                facts
                    .function_types
                    .push((byte_range(name)?, byte_range(written)?));
                return Ok(());
            }
        }
        if (self.type_identifier == Some(annotation.kind_id())
            || self.nested_type == Some(annotation.kind_id()))
            && ([
                self.identifier,
                self.property_identifier,
                self.private_property,
            ]
            .contains(&name.kind_id())
                || self.type_identifier == Some(name.kind_id()))
        {
            facts
                .declared_types
                .push((byte_range(name)?, byte_range(annotation)?));
        }
        Ok(())
    }

    /// The type the initializer of a variable without its own annotation asserts:
    /// `const name = value as T` declares `name` as `T`. In `value as any as T` the outer
    /// assertion decides.
    fn asserted_type<'tree>(&self, element: Node<'tree>) -> Option<Node<'tree>> {
        if element.kind_id() != self.variable {
            return None;
        }
        let mut value = element.child_by_field_id(self.value)?;
        // Each step descends within the admitted syntax depth.
        while value.kind_id() == self.parenthesized {
            value = value.named_child(0)?;
        }
        if Some(value.kind_id()) != self.asserted {
            return None;
        }
        value.named_child(1)
    }

    /// The declared return type of a `get` accessor: the type its property reads as.
    fn getter_return_type<'tree>(&self, element: Node<'tree>) -> Option<Node<'tree>> {
        let shapes = self.type_shapes.as_ref()?;
        let mut cursor = element.walk();
        element
            .children(&mut cursor)
            .any(|child| child.kind_id() == shapes.getter)
            .then(|| element.child_by_field_id(shapes.return_type))
            .flatten()
    }

    /// Records the type declaration whose own shape is this signature.
    ///
    /// `interface I { (): void }`, `type F = () => void` and `type C = new () => T` state
    /// that a value of the named type can be called or constructed. A signature nested
    /// deeper, such as a member's type, says nothing about the declaration itself.
    fn record_type_signature(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(shapes) = &self.type_shapes else {
            return Ok(());
        };
        let (signatures, holders) = (shapes.signatures, shapes.signature_holders);
        let Some(position) = signatures
            .iter()
            .position(|kind| *kind == element.kind_id())
        else {
            return Ok(());
        };
        let constructs = position % 2 == 1;
        let member = position < 2;
        let mut holder = element.parent();
        if member {
            // A signature member belongs to an interface body or an aliased object type.
            let Some(body) = holder.filter(|body| holders[..2].contains(&body.kind_id())) else {
                return Ok(());
            };
            holder = body.parent();
        }
        // The syntax walk has admitted every enclosing type's depth.
        while let Some(wrapper) = holder.filter(|wrapper| wrapper.kind_id() == holders[2]) {
            holder = wrapper.parent();
        }
        let Some(declaration) = holder else {
            return Ok(());
        };
        let declares = self.type_alias == Some(declaration.kind_id())
            || (member && shapes.interface == declaration.kind_id());
        if !declares {
            return Ok(());
        }
        if let Some(name) = declaration
            .child_by_field_id(self.name)
            .filter(|name| !name.is_missing())
        {
            facts.type_signatures.push((byte_range(name)?, constructs));
            if position == 0 {
                // A call signature states the parameters a value of the type is called with.
                facts
                    .function_types
                    .push((byte_range(name)?, byte_range(element)?));
            }
        }
        Ok(())
    }

    fn record_declaration(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let scope = enclosing(visited, &self.scopes).map(Visited::syntax_element);
        let name = syntax_element
            .child_by_field_id(self.name)
            .filter(|syntax_element| !syntax_element.is_missing());
        if let Some((name, scope)) = name.zip(scope) {
            if syntax_element.kind_id() == self.class
                && scope.kind_id() == self.scopes[0]
                && Self::wrapper_name(text(name, source))
            {
                facts.javascript_module_syntax = true;
            }
            let available = if syntax_element.kind_id() == self.class
                || self.edge_types.first() == Some(&syntax_element.kind_id())
            {
                byte_range(syntax_element)?.start
            } else {
                byte_range(scope)?.start
            };
            facts
                .bindings
                .push(binding(name, scope, available, StaticBindingKind::Local)?);
        }
        Ok(())
    }

    /// The scope a `var` binds in: the nearest function, class static block, TypeScript
    /// namespace body, or the program.
    fn var_scope<'walk, 'tree>(
        &self,
        visited: Visited<'walk, 'tree>,
    ) -> Option<Visited<'walk, 'tree>> {
        let mut parent = visited.parent();
        // Capture runs after the shared syntax walk has admitted each syntax element's depth.
        while let Some(candidate) = parent {
            let id = candidate.syntax_element().kind_id();
            let outer = candidate.parent();
            if self.function_scopes.contains(&id)
                || (id == self.scopes[1]
                    && outer.is_some_and(|outer| {
                        self.namespaces.contains(&outer.syntax_element().kind_id())
                    }))
            {
                return Some(candidate);
            }
            parent = outer;
        }
        None
    }

    fn record_variable(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(parent) = visited.parent().map(Visited::syntax_element) else {
            return Ok(());
        };
        let is_var = parent.kind_id() == self.var;
        let scope = if is_var {
            self.var_scope(visited)
        } else {
            enclosing(visited, &self.scopes)
        };
        let Some(scope) = scope.map(Visited::syntax_element) else {
            return Ok(());
        };
        let Some(name) = syntax_element.child_by_field_id(self.name) else {
            return Ok(());
        };
        if name.kind_id() != self.identifier {
            let start = facts.bindings.len();
            self.record_destructured(name, syntax_element, source, facts)?;
            if !self.record_required_names(name, syntax_element, scope, source, facts)? {
                let start = facts.bindings.len();
                self.record_parameter(name, scope, facts)?;
                for binding in &mut facts.bindings[start..] {
                    binding.kind = StaticBindingKind::Local;
                }
            }
            if !is_var && scope.kind_id() == self.scopes[0] {
                facts.javascript_module_syntax |= facts.bindings[start..].iter().any(|binding| {
                    let start = usize::try_from(binding.name.start).ok();
                    let end = usize::try_from(binding.name.end).ok();
                    Self::wrapper_name(
                        start
                            .zip(end)
                            .and_then(|(start, end)| source.get(start..end)),
                    )
                });
            }
            return Ok(());
        }
        if !is_var && scope.kind_id() == self.scopes[0] && Self::wrapper_name(text(name, source)) {
            facts.javascript_module_syntax = true;
        }
        let kind = match syntax_element.child_by_field_id(self.value) {
            Some(value) => self.initializer(value, source)?,
            _ => StaticBindingKind::Local,
        };
        let kind = match kind {
            StaticBindingKind::JavaScriptInstance { constructor }
                if parent
                    .child_by_field_id(self.loop_kind)
                    .is_some_and(|kind| {
                        kind.kind() == EcmaScriptKeyword::Const.as_str() && !kind.is_missing()
                    }) =>
            {
                StaticBindingKind::JavaScriptConstInstance { constructor }
            }
            _ => kind,
        };
        if let Some(call) = syntax_element
            .child_by_field_id(self.value)
            .filter(|value| value.kind_id() == self.call)
        {
            // The name takes the whole result of the call.
            facts
                .destructured
                .push((byte_range(name)?, None, byte_range(call)?));
        }
        facts
            .bindings
            .push(binding(name, scope, byte_range(syntax_element)?.end, kind)?);
        if let Some(function) = syntax_element
            .child_by_field_id(self.value)
            .and_then(|value| self.function_value(value))
        {
            let name = byte_range(name)?;
            let function = byte_range(function)?;
            // Include the authored name without moving the start of the binding's availability.
            facts.bindings.push(StaticBinding {
                name,
                scope: ByteRange {
                    start: name.start,
                    end: function.end,
                },
                available_from: function.start,
                kind: StaticBindingKind::Local,
            });
        }
        Ok(())
    }

    /// Binds the names an object pattern takes from `require` to the exports their keys
    /// name, as the member form `require('./lib').name` does. Answers whether it bound
    /// them: a pattern with a default, a rest or a nested entry binds no export.
    fn record_required_names(
        &self,
        pattern: Node<'_>,
        declarator: Node<'_>,
        scope: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<bool, RiftError> {
        let Some(value) = declarator
            .child_by_field_id(self.value)
            .filter(|value| value.kind_id() == self.call && pattern.kind_id() == self.patterns[0])
        else {
            return Ok(false);
        };
        let StaticBindingKind::JavaScriptRequire {
            require,
            module,
            export: None,
        } = self.initializer(value, source)?
        else {
            return Ok(false);
        };
        let mut names = Vec::new();
        let mut cursor = pattern.walk();
        for entry in pattern
            .named_children(&mut cursor)
            .filter(|entry| !entry.is_extra())
        {
            let (name, key) = if entry.kind_id() == self.shorthand_pattern {
                (Some(entry), Some(entry))
            } else if entry.kind_id() == self.pair_pattern {
                (entry.child_by_field_id(self.value), entry.named_child(0))
            } else {
                (None, None)
            };
            let Some((name, key)) = name
                .filter(|name| name.kind_id() == self.identifier || name == &entry)
                .zip(key.filter(|key| {
                    [self.property_identifier, self.shorthand_pattern].contains(&key.kind_id())
                }))
            else {
                return Ok(false);
            };
            names.push((name, byte_range(key)?));
        }
        let available = byte_range(declarator)?.end;
        for (name, key) in names {
            facts.bindings.push(binding(
                name,
                scope,
                available,
                StaticBindingKind::JavaScriptRequire {
                    require,
                    module,
                    export: Some(key),
                },
            )?);
        }
        Ok(true)
    }

    fn plain_return_object(&self, object: Node<'_>) -> bool {
        let mut cursor = object.walk();
        object
            .named_children(&mut cursor)
            .filter(|member| !member.is_extra())
            .all(|member| {
                member.kind_id() == self.shorthand
                    || (member.kind_id() == self.object_literal[1]
                        && member
                            .child_by_field_name("key")
                            .is_some_and(|key| key.kind_id() == self.property_identifier))
            })
    }

    /// Records the names an object pattern takes from a call, each with its key.
    fn record_destructured(
        &self,
        pattern: Node<'_>,
        declarator: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(mut call) = declarator
            .child_by_field_id(self.value)
            .filter(|_| pattern.kind_id() == self.patterns[0])
        else {
            return Ok(());
        };
        while call.kind_id() == self.parenthesized {
            let Some(inner) = call
                .named_children(&mut call.walk())
                .find(|node| !node.is_extra())
            else {
                return Ok(());
            };
            call = inner;
        }
        if call.kind_id() == self.identifier || EcmaScriptKeyword::This.matches(call.kind()) {
            return self.record_call_object_selectors(pattern, call, source, facts);
        }
        if call.kind_id() != self.call {
            return Ok(());
        }
        let Some(shapes) = &self.type_shapes else {
            return self.record_call_object_selectors(pattern, call, source, facts);
        };
        let mut cursor = pattern.walk();
        for entry in pattern.named_children(&mut cursor) {
            let (name, key) = if entry.kind_id() == self.shorthand_pattern {
                (Some(entry), Some(entry))
            } else if entry.kind_id() == self.pair_pattern {
                (
                    entry.child_by_field_id(self.value),
                    entry.child_by_field_id(shapes.key),
                )
            } else {
                (None, None)
            };
            if let Some((name, key)) = name
                .filter(|name| name.kind_id() == self.identifier || name == &entry)
                .zip(key.filter(|key| {
                    [self.property_identifier, self.shorthand_pattern].contains(&key.kind_id())
                }))
            {
                facts.destructured.push((
                    byte_range(name)?,
                    Some(byte_range(key)?),
                    byte_range(call)?,
                ));
            }
        }
        Ok(())
    }

    fn record_call_object_selectors(
        &self,
        pattern: Node<'_>,
        call: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if call.child_by_field_name("optional_chain").is_some() {
            return Ok(());
        }
        let invocation = byte_range(call)?;
        let mut cursor = pattern.walk();
        for entry in pattern.named_children(&mut cursor) {
            let key = if entry.kind_id() == self.shorthand_pattern {
                Some(entry)
            } else if entry.kind_id() == self.default_patterns[1] {
                entry
                    .child_by_field_id(self.left)
                    .filter(|key| key.kind_id() == self.shorthand_pattern)
            } else if entry.kind_id() == self.pair_pattern {
                let local = entry.child_by_field_id(self.value).and_then(|value| {
                    if value.kind_id() == self.default_patterns[0] {
                        value.child_by_field_id(self.left)
                    } else {
                        Some(value)
                    }
                });
                entry
                    .child_by_field_name("key")
                    .filter(|_| local.is_some_and(|local| local.kind_id() == self.identifier))
                    .and_then(|key| {
                        if key.kind_id() == self.property_identifier {
                            Some(key)
                        } else {
                            crate::ecmascript::literal_property_fragment(
                                key,
                                self.string_literal,
                                source,
                            )
                        }
                    })
            } else {
                None
            };
            if let Some(key) = key {
                facts
                    .call_object_selectors
                    .push((byte_range(key)?, invocation));
            }
        }
        Ok(())
    }

    fn function_value<'tree>(&self, mut value: Node<'tree>) -> Option<Node<'tree>> {
        // Each step descends within the admitted syntax depth.
        while value.kind_id() == self.parenthesized {
            value = value.named_child(0)?;
        }
        (value.kind_id() == self.arrow || self.named_expression[..2].contains(&value.kind_id()))
            .then_some(value)
    }

    fn initializer(&self, value: Node<'_>, source: &str) -> Result<StaticBindingKind, RiftError> {
        if value.kind_id() == self.class_expression
            && !value.has_error()
            && let Some(body) = value
                .child_by_field_id(self.class_body)
                .filter(|body| !body.is_missing())
        {
            return Ok(StaticBindingKind::JavaScriptClassValue {
                body: byte_range(body)?,
            });
        }
        if value.kind_id() == self.new
            && let Some(constructor) = value
                .child_by_field_id(self.constructor)
                .filter(|constructor| self.receiver(*constructor))
        {
            return Ok(StaticBindingKind::JavaScriptInstance {
                constructor: byte_range(constructor)?,
            });
        }
        if let Some((call, require, export)) = self.require_shape(value)
            && text(require, source) == Some(EcmaScriptWellKnownName::Require.as_str())
            && let Some(arguments) = call.child_by_field_id(self.arguments)
            && arguments.named_child_count() == 1
            && let Some(module) = arguments
                .named_child(0)
                .map(|syntax_element| self.literal(syntax_element, source))
                .transpose()?
                .flatten()
        {
            return Ok(StaticBindingKind::JavaScriptRequire {
                require: byte_range(require)?,
                module,
                export: export.map(byte_range).transpose()?,
            });
        }
        Ok(StaticBindingKind::Local)
    }

    /// The call holding a `require` shape, its callee, and the member read from it.
    fn require_shape<'tree>(
        &self,
        syntax_element: Node<'tree>,
    ) -> Option<(Node<'tree>, Node<'tree>, Option<Node<'tree>>)> {
        if syntax_element.kind_id() == self.call {
            return Some((
                syntax_element,
                syntax_element.child_by_field_id(self.callee)?,
                None,
            ));
        }
        if syntax_element.kind_id() != self.member {
            return None;
        }
        let object = syntax_element.child_by_field_id(self.object)?;
        let export = syntax_element
            .child_by_field_id(self.property)
            .and_then(|syntax_element| identifier(syntax_element, self.property_identifier))?;
        (object.kind_id() == self.call).then_some(())?;
        Some((object, object.child_by_field_id(self.callee)?, Some(export)))
    }

    fn literal(
        &self,
        syntax_element: Node<'_>,
        source: &str,
    ) -> Result<Option<ByteRange>, RiftError> {
        let Some(value) = text(syntax_element, source)
            .filter(|_| syntax_element.kind_id() == self.string_literal[0])
        else {
            return Ok(None);
        };
        let bytes = value.as_bytes();
        let Some((quote, interior)) = bytes.split_first() else {
            return Ok(None);
        };
        let Some((end, interior)) = interior.split_last() else {
            return Ok(None);
        };
        if quote != end
            || !matches!(quote, b'\'' | b'"')
            || interior.is_empty()
            || interior.contains(&b'\\')
        {
            return Ok(None);
        }
        let range = byte_range(syntax_element)?;
        Ok(Some(ByteRange {
            start: range.start + 1,
            end: range.end - 1,
        }))
    }

    /// Reads a string literal or a template literal without substitutions.
    fn dynamic_import_literal(
        &self,
        literal: Node<'_>,
        source: &str,
    ) -> Result<Option<ByteRange>, RiftError> {
        if !EcmaScriptNodeKind::TemplateString.matches(literal.kind()) {
            return self.literal(literal, source);
        }
        let mut cursor = literal.walk();
        if literal
            .named_children(&mut cursor)
            .any(|child| EcmaScriptNodeKind::TemplateInterpolation.matches(child.kind()))
        {
            return Ok(None);
        }
        if !text(literal, source)
            .and_then(|value| value.strip_prefix('`')?.strip_suffix('`'))
            .is_some_and(|value| !value.is_empty() && !value.contains('\\'))
        {
            return Ok(None);
        }
        let range = byte_range(literal)?;
        Ok(Some(ByteRange {
            start: range.start + 1,
            end: range.end - 1,
        }))
    }

    fn is_default_import(&self, visited: Visited<'_, '_>) -> bool {
        visited.syntax_element().kind_id() == self.identifier
            && visited
                .parent()
                .is_some_and(|parent| parent.syntax_element().kind_id() == self.import_clause)
    }

    fn record_import(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(statement) = enclosing(visited, &[self.import]) else {
            return Ok(());
        };
        let Some(scope) = enclosing(statement, &self.scopes[..1]).map(Visited::syntax_element)
        else {
            return Ok(());
        };
        let statement = statement.syntax_element();
        let export = syntax_element.child_by_field_id(self.name);
        let local = if self.is_default_import(visited) {
            Some(syntax_element)
        } else {
            syntax_element.child_by_field_id(self.alias).or(export)
        };
        let Some(name) =
            local.and_then(|syntax_element| identifier(syntax_element, self.identifier))
        else {
            return Ok(());
        };
        let module = statement
            .child_by_field_id(self.source)
            .map(|syntax_element| self.literal(syntax_element, source))
            .transpose()?
            .flatten();
        let kind = match module {
            Some(module) => StaticBindingKind::JavaScriptImport {
                module,
                export: export.map(byte_range).transpose()?,
            },
            None => StaticBindingKind::Shadow,
        };
        if takes_a_type(statement) || takes_a_type(syntax_element) {
            facts.type_imports.push(byte_range(name)?);
        }
        facts
            .bindings
            .push(binding(name, scope, byte_range(scope)?.start, kind)?);
        Ok(())
    }

    fn record_namespace_import(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let scope = enclosing(visited, &self.scopes[..1]).map(Visited::syntax_element);
        let name = syntax_element
            .named_child(0)
            .and_then(|syntax_element| identifier(syntax_element, self.identifier));
        let statement = enclosing(visited, &[self.import]).map(Visited::syntax_element);
        let module = statement
            .and_then(|statement| statement.child_by_field_id(self.source))
            .map(|syntax_element| self.literal(syntax_element, source))
            .transpose()?
            .flatten();
        if let Some(((name, scope), module)) = name.zip(scope).zip(module) {
            if statement.is_some_and(takes_a_type) {
                facts.type_imports.push(byte_range(name)?);
            }
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::JavaScriptEdgeNamespace { module },
            )?);
        }
        Ok(())
    }

    fn record_reexport(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(statement) = enclosing(visited, &[self.export]).map(Visited::syntax_element)
        else {
            return Ok(());
        };
        let Some(module) = statement
            .child_by_field_id(self.source)
            .map(|syntax_element| self.literal(syntax_element, source))
            .transpose()?
            .flatten()
        else {
            return Ok(());
        };
        let Some(export) = syntax_element
            .child_by_field_id(self.name)
            .and_then(|syntax_element| identifier(syntax_element, self.identifier))
        else {
            return Ok(());
        };
        let name = syntax_element
            .child_by_field_id(self.alias)
            .unwrap_or(export);
        facts.reexports.push(StaticReexport {
            name: byte_range(name)?,
            module,
            export: byte_range(export)?,
        });
        Ok(())
    }

    fn record_shadow_or_mutation(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let id = syntax_element.kind_id();
        if self.assignment.contains(&id) {
            self.record_mutation(syntax_element, self.left, facts)?;
            // A name or a member given a function written in place stays callable, and a
            // member given an object literal written in place is declared by it (D38).
            if id == self.assignment[0]
                && let Some(left) = syntax_element
                    .child_by_field_id(self.left)
                    .filter(|left| [self.identifier, self.member].contains(&left.kind_id()))
                && let Some(value) = syntax_element.child_by_field_id(self.right)
            {
                if self.function_value(value).is_some()
                    || (left.kind_id() == self.member && value.kind_id() == self.object_literal[0])
                {
                    facts.function_writes.push(byte_range(left)?);
                }
                self.record_member_copy(syntax_element, left, value, source, facts)?;
                if left.kind_id() == self.identifier {
                    self.record_direct_local_assignment(visited, left, value, facts)?;
                }
            }
        } else if id == self.update
            || (EcmaScriptNodeKind::UnaryExpression.matches(syntax_element.kind())
                && syntax_element
                    .child(0)
                    .is_some_and(|op| EcmaScriptKeyword::Delete.matches(op.kind())))
        {
            self.record_mutation(syntax_element, self.argument, facts)?;
        } else if id == self.for_in {
            if syntax_element.child_by_field_id(self.loop_kind).is_none() {
                self.record_mutation(syntax_element, self.left, facts)?;
            } else if let Some(left) = syntax_element.child_by_field_id(self.left) {
                // A `var` head binds in the enclosing function, `let` and `const` in the loop.
                let scope = if syntax_element
                    .child_by_field_id(self.loop_kind)
                    .is_some_and(|kind| kind.kind_id() == self.var_keyword)
                {
                    self.var_scope(visited).map(Visited::syntax_element)
                } else {
                    Some(syntax_element)
                };
                let start = facts.bindings.len();
                if let Some(scope) = scope {
                    self.record_parameter(left, scope, facts)?;
                }
                for binding in &mut facts.bindings[start..] {
                    binding.kind = StaticBindingKind::Local;
                }
            }
        } else if id == self.parameters {
            self.record_parameters(visited, facts)?;
        } else if id == self.with {
            facts.unsupported_bindings.push(byte_range(syntax_element)?);
        } else if id == self.catch
            || self.named_expression.contains(&id)
            || self.function_scopes.last() == Some(&id)
        {
            self.record_named_shadow(syntax_element, facts)?;
        } else if id == self.arrow
            && let Some(parameter) = syntax_element.child_by_field_id(self.parameter)
        {
            self.record_parameter(parameter, syntax_element, facts)?;
            if parameter.kind_id() == self.identifier {
                facts.parameters.push(StaticParameter {
                    function: byte_range(syntax_element)?,
                    owner: self.function_owner(syntax_element)?,
                    index: 0,
                    name: byte_range(parameter)?,
                });
            }
        }
        Ok(())
    }

    fn record_direct_local_assignment(
        &self,
        visited: Visited<'_, '_>,
        target: Node<'_>,
        value: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let id = value.kind_id();
        if (id != self.call && id != self.object_literal[0]) || visited.syntax_element().has_error()
        {
            return Ok(());
        }
        let Some(block) = visited
            .parent()
            .filter(|parent| {
                parent.syntax_element().kind() == EcmaScriptNodeKind::ExpressionStatement.as_str()
            })
            .and_then(Visited::parent)
            .map(Visited::syntax_element)
            .filter(|block| block.kind_id() == self.scopes[1])
        else {
            return Ok(());
        };
        let target = byte_range(target)?;
        let value = byte_range(value)?;
        let block = byte_range(block)?;
        if id == self.call {
            facts.assigned_calls.push(StaticAssignedCall {
                target,
                call: value,
                block,
            });
        } else {
            facts.assigned_objects.push(StaticAssignedObject {
                target,
                object: value,
                block,
            });
        }
        Ok(())
    }

    fn record_member_copy(
        &self,
        assignment: Node<'_>,
        target: Node<'_>,
        value: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let direct_member = |expression: Node<'_>, receiver| {
            expression.kind_id() == self.member
                && expression.child_by_field_name("optional_chain").is_none()
                && expression
                    .child_by_field_id(self.object)
                    .is_some_and(|object| object.kind_id() == receiver)
        };
        let property = |expression: Node<'_>| {
            expression
                .child_by_field_id(self.property)
                .and_then(|name| text(name, source))
        };
        if direct_member(target, self.identifier)
            && direct_member(value, self.receivers[0])
            && !assignment.has_error()
            && property(target).is_some_and(|name| property(value) == Some(name))
        {
            facts.member_copies.push(StaticMemberCopy {
                assignment: byte_range(assignment)?,
                target: byte_range(target)?,
                value: byte_range(value)?,
            });
        }
        Ok(())
    }

    fn record_mutation(
        &self,
        syntax_element: Node<'_>,
        target: u16,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut pending = syntax_element
            .child_by_field_id(target)
            .into_iter()
            .collect::<Vec<_>>();
        // The syntax walk's element limit bounds each assignment subtree.
        while let Some(target) = pending.pop() {
            let id = target.kind_id();
            if [
                self.identifier,
                self.shorthand_pattern,
                self.member,
                self.subscript,
            ]
            .contains(&id)
            {
                facts.assignments.push(byte_range(target)?);
            } else if id == self.parenthesized || self.patterns.contains(&id) {
                let mut cursor = target.walk();
                pending.extend(target.named_children(&mut cursor));
            } else {
                let field = if id == self.pair_pattern {
                    Some(self.value)
                } else if self.default_patterns.contains(&id) {
                    Some(self.left)
                } else {
                    None
                };
                if let Some(child) = field.and_then(|field| target.child_by_field_id(field)) {
                    pending.push(child);
                }
            }
        }
        Ok(())
    }

    fn record_parameters(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(scope) = visited.parent().map(Visited::syntax_element) else {
            return Ok(());
        };
        let owner = self.function_owner(scope)?;
        let mut cursor = syntax_element.walk();
        for (index, parameter) in syntax_element
            .named_children(&mut cursor)
            .filter(|syntax_element| !syntax_element.is_extra())
            .enumerate()
        {
            let earlier = facts.bindings.len();
            self.record_parameter(parameter, scope, facts)?;
            if self.type_shapes.is_none()
                && (scope.kind_id() == self.arrow
                    || self.named_expression[..2].contains(&scope.kind_id()))
                && matches!(
                    EcmaScriptNodeKind::parse(parameter.kind()),
                    Some(EcmaScriptNodeKind::ObjectPattern | EcmaScriptNodeKind::ArrayPattern)
                )
                && !parameter.has_error()
                && let Ok(index) = u32::try_from(index)
            {
                let function = byte_range(scope)?;
                facts
                    .callback_pattern_parameters
                    .extend(
                        facts.bindings[earlier..]
                            .iter()
                            .map(|binding| StaticParameter {
                                function,
                                owner,
                                index,
                                name: binding.name,
                            }),
                    );
            }
            let name = if self.parameter_wrappers.contains(&parameter.kind_id()) {
                self.pattern
                    .and_then(|field| parameter.child_by_field_id(field))
                    .and_then(|pattern| {
                        if pattern.kind_id() == self.patterns[2] {
                            pattern.named_child(0)
                        } else {
                            Some(pattern)
                        }
                    })
            } else {
                Some(parameter)
            };
            if let Some((name, index)) = name
                .filter(|name| name.kind_id() == self.identifier)
                .zip(u32::try_from(index).ok())
            {
                facts.parameters.push(StaticParameter {
                    function: byte_range(scope)?,
                    owner,
                    index,
                    name: byte_range(name)?,
                });
            }
        }
        Ok(())
    }

    /// Name of the declaration a function belongs to: its own name, or the name of the
    /// declaration a function value initializes.
    fn function_owner(&self, function: Node<'_>) -> Result<Option<ByteRange>, RiftError> {
        let value = function.kind_id() == self.arrow
            || self.named_expression[..2].contains(&function.kind_id());
        if !value {
            return function
                .child_by_field_id(self.name)
                .map(byte_range)
                .transpose();
        }
        function
            .parent()
            .filter(|parent| parent.child_by_field_id(self.value) == Some(function))
            .and_then(|parent| parent.child_by_field_id(self.name))
            .map(byte_range)
            .transpose()
    }

    fn record_parameter(
        &self,
        parameter: Node<'_>,
        scope: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        // Each parameter subtree is bounded by the enclosing syntax walk's element limit.
        let mut pending = vec![parameter];
        while let Some(parameter) = pending.pop() {
            let id = parameter.kind_id();
            if [self.identifier, self.shorthand_pattern].contains(&id) {
                facts.bindings.push(binding(
                    parameter,
                    scope,
                    byte_range(scope)?.start,
                    StaticBindingKind::Shadow,
                )?);
            } else if self.patterns.contains(&id) {
                let mut cursor = parameter.walk();
                pending.extend(parameter.named_children(&mut cursor));
            } else {
                let field = if id == self.pair_pattern {
                    Some(self.value)
                } else if self.default_patterns.contains(&id) {
                    Some(self.left)
                } else if self.parameter_wrappers.contains(&id) {
                    self.pattern
                } else {
                    None
                };
                if let Some(child) = field.and_then(|field| parameter.child_by_field_id(field)) {
                    pending.push(child);
                }
            }
        }
        Ok(())
    }

    fn record_named_shadow(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let field = if syntax_element.kind_id() == self.catch {
            self.parameter
        } else {
            self.name
        };
        if let Some(name) = syntax_element.child_by_field_id(field) {
            if self.named_expression[..2].contains(&syntax_element.kind_id()) {
                facts.bindings.push(binding(
                    name,
                    syntax_element,
                    byte_range(syntax_element)?.start,
                    StaticBindingKind::Local,
                )?);
            } else {
                let start = facts.bindings.len();
                self.record_parameter(name, syntax_element, facts)?;
                if syntax_element.kind_id() == self.catch {
                    for binding in &mut facts.bindings[start..] {
                        binding.kind = StaticBindingKind::Local;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Whether an `if` statement runs the same source whether its condition holds or not.
fn same_branches(statement: Node<'_>, source: &str) -> bool {
    if statement.kind() != EcmaScriptNodeKind::IfStatement.as_str() {
        return false;
    }
    let branch = |element: Node<'_>| {
        let written = text(element, source)?.trim();
        let written = written
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
            .unwrap_or(written);
        Some(written.trim().trim_end_matches(';'))
    };
    let consequence = statement
        .child_by_field_name("consequence")
        .and_then(branch);
    let alternative = statement
        .child_by_field_name("alternative")
        .and_then(|clause| clause.named_child(0))
        .and_then(branch);
    consequence.is_some() && consequence == alternative
}

/// Counts competing declarations at candidate scopes and records writes to those names.
#[derive(Default)]
struct ClassValueBindings {
    scopes: BTreeMap<ByteRange, usize>,
    writes: BTreeSet<u64>,
}

/// Keeps class-value evidence for one authored binding whose visible name has no competing
/// declaration or later write. A write to an inner binding of the same name also withholds evidence.
pub(super) fn settle_class_values(source: &str, facts: &mut StaticFactsParts) {
    let written = |range: ByteRange| {
        source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    };
    let mut names = BTreeMap::<&str, ClassValueBindings>::new();
    for binding in &facts.bindings {
        if matches!(binding.kind, StaticBindingKind::JavaScriptClassValue { .. })
            && let Some(name) = written(binding.name)
        {
            names
                .entry(name)
                .or_default()
                .scopes
                .entry(binding.scope)
                .or_default();
        }
    }
    if names.is_empty() {
        return;
    }
    for binding in &facts.bindings {
        if let Some(count) = written(binding.name)
            .and_then(|name| names.get_mut(name))
            .and_then(|class| class.scopes.get_mut(&binding.scope))
        {
            *count = count.saturating_add(1);
        }
    }
    for &write in &facts.assignments {
        if let Some(class) = written(write).and_then(|target| names.get_mut(target.trim())) {
            class.writes.insert(write.start);
        }
    }
    for binding in &mut facts.bindings {
        if !matches!(binding.kind, StaticBindingKind::JavaScriptClassValue { .. }) {
            continue;
        }
        let stable = written(binding.name)
            .and_then(|name| names.get(name))
            .is_some_and(|class| {
                class.scopes.get(&binding.scope) == Some(&1)
                    && class
                        .writes
                        .range(binding.scope.start..binding.scope.end)
                        .next()
                        .is_none()
            });
        if !stable {
            binding.kind = StaticBindingKind::Local;
        }
    }
}

/// Whether `import`, an import statement or one name in its braces, is written with `type`.
fn takes_a_type(import: Node<'_>) -> bool {
    let mut cursor = import.walk();
    import.children(&mut cursor).any(|child| {
        !child.is_named()
            && matches!(
                EcmaScriptNodeKind::parse(child.kind()),
                Some(EcmaScriptNodeKind::Type | EcmaScriptNodeKind::Typeof)
            )
    })
}

fn text<'a>(syntax_element: Node<'_>, source: &'a str) -> Option<&'a str> {
    source.get(syntax_element.byte_range())
}
