mod attributes;
mod imports;
#[cfg(test)]
pub(super) use imports::IMPORT_STEPS;
mod macro_arguments;
mod macro_scopes;
mod macros;
mod patterns;
mod references;
pub use patterns::{StaticRustPatternBinding, StaticRustPatternSource, StaticRustPatternStep};
mod values;

pub(crate) use macros::holds_binding_macro;
pub(super) use macros::{MacroRows, Macros};

use std::sync::OnceLock;

use rift_error::RiftError;
use tree_sitter::Node;

use super::{
    RustPreludeMacros, StaticBinding, StaticBindingKind, StaticCallee, StaticFactsParts,
    StaticInherentImpl, binding, call, enclosing, field, identifier,
};
use crate::extract::{Visited, byte_range};
use crate::{ByteRange, RustAttribute, RustGrammarSyntaxKind as K, RustKeyword, RustStdName};

/// Most names one unread place can bind; a place with more costs its scope.
const UNREAD_NAMES_MAX: usize = 64;

/// Most unread places of one file that cost less than their scope.
const UNREAD_PLACES_MAX: usize = 1024;

pub(super) struct Kinds {
    crate_value: u16,
    super_value: u16,
    visibility_modifier: u16,
    arguments_node: u16,
    identifier: u16,
    field_identifier: u16,
    type_identifier: u16,
    generic_type: u16,
    reference_type: u16,
    tuple_type: u16,
    trait_types: [u16; 3],
    unit_type: u16,
    self_parameter: u16,
    self_value: u16,
    scoped_identifier: u16,
    scoped_type_identifier: u16,
    call: u16,
    generic_function: u16,
    field_expression: u16,
    field_declaration: u16,
    value_items: [u16; 2],
    struct_item: u16,
    enum_item: u16,
    tuple_fields: u16,
    foreign_item: u16,
    function_type: u16,
    struct_expression: u16,
    mutable_specifier: u16,
    field_initializers: [u16; 2],
    struct_pattern: u16,
    use_declaration: u16,
    extern_crate: u16,
    use_alias: u16,
    use_list: [u16; 3],
    let_declaration: u16,
    else_token: u16,
    expression_statement: u16,
    value_path_parents: [u16; VALUE_PATH_PARENTS.len()],
    value_path_items: [u16; VALUE_PATH_ITEMS.len()],
    assignment_value: u16,
    local_value_struct: u16,
    ordered_value_fields: u16,
    local_type_items: [u16; 3],
    named_value_patterns: [u16; 2],
    parameter: u16,
    closure_parameters: u16,
    parameters: u16,
    conditional: [u16; 5],
    attribute: u16,
    inner_attribute: u16,
    impl_item: u16,
    trait_item: u16,
    type_item: u16,
    block_type_items: [u16; 5],
    type_parameter: u16,
    where_predicate: u16,
    non_method_bounds: [u16; 2],
    bounds: u16,
    edge_macro: u16,
    macro_definition: u16,
    macro_name: u16,
    assignment: [u16; 2],
    scopes: [u16; 3],
    functions: [u16; 3],
    function: u16,
    value: u16,
    member: u16,
    argument: u16,
    arguments: u16,
    name: u16,
    alias: u16,
    path: u16,
    pattern: u16,
    match_pattern: u16,
    range_pattern: u16,
    binding_patterns: [u16; 9],
    or_pattern: u16,
    condition: u16,
    consequence: u16,
    type_arguments: u16,
    named_patterns: [u16; 3],
    field_pattern: u16,
    shorthand_field: u16,
    value_type: u16,
    return_type: u16,
    left: u16,
    right: u16,
    body: u16,
    values: ValueKinds,
}

/// The kinds an expression is followed through to the values it can have.
struct ValueKinds {
    parenthesized: u16,
    borrow: u16,
    tried: u16,
    unsafe_block: u16,
    if_expression: u16,
    match_expression: u16,
    match_arm: u16,
    jumps: [u16; 3],
    label: u16,
    alternative: u16,
    operations: [u16; 3],
    literals: [u16; 6],
    operator: u16,
}

pub(super) fn kinds() -> &'static Kinds {
    static KINDS: OnceLock<Kinds> = OnceLock::new();
    KINDS.get_or_init(resolve_kinds)
}

/// Item kinds a block may declare as local types.
const BLOCK_TYPE_ITEMS: [K; 5] = [
    K::StructItem,
    K::EnumItem,
    K::UnionItem,
    K::TraitItem,
    K::TypeItem,
];

/// Parents whose every `identifier` or `scoped_identifier` slot holds an expression, from
/// tree-sitter-rust `node-types.json`. Arguments are recorded separately.
const VALUE_PATH_PARENTS: [K; 28] = [
    K::ArrayExpression,
    K::ArrayType,
    K::AwaitExpression,
    K::BaseFieldInitializer,
    K::BinaryExpression,
    K::Block,
    K::BreakExpression,
    K::ClosureExpression,
    K::CompoundAssignmentExpr,
    K::ExpressionStatement,
    K::FieldExpression,
    K::FieldInitializer,
    K::IfExpression,
    K::IndexExpression,
    K::LetChain,
    K::MatchArm,
    K::MatchExpression,
    K::ParenthesizedExpression,
    K::RangeExpression,
    K::ReferenceExpression,
    K::ReturnExpression,
    K::ShorthandFieldInitializer,
    K::TryExpression,
    K::TupleExpression,
    K::TypeCastExpression,
    K::UnaryExpression,
    K::WhileExpression,
    K::YieldExpression,
];

/// Parents whose `value` field is their only expression slot for an `identifier` or
/// `scoped_identifier`; their other slots name or bind.
const VALUE_PATH_ITEMS: [K; 7] = [
    K::ConstItem,
    K::ConstParameter,
    K::EnumVariant,
    K::ForExpression,
    K::LetCondition,
    K::LetDeclaration,
    K::StaticItem,
];

const BINDING_PATTERNS: [K; 9] = [
    K::MatchPattern,
    K::OrPattern,
    K::TuplePattern,
    K::TupleStructPattern,
    K::SlicePattern,
    K::RefPattern,
    K::MutPattern,
    K::ReferencePattern,
    K::CapturedPattern,
];

/// The three kinds whose pattern binds for one branch or one turn, then the two expressions a
/// `let` condition stands in.
const CONDITIONAL: [K; 5] = [
    K::LetCondition,
    K::MatchArm,
    K::ForExpression,
    K::IfExpression,
    K::WhileExpression,
];

fn resolve_kinds() -> Kinds {
    let id = K::id;
    let field = |name| field(&crate::rust::rust_grammar(), name);
    Kinds {
        crate_value: id(K::Crate),
        super_value: id(K::Super),
        visibility_modifier: id(K::VisibilityModifier),
        arguments_node: id(K::Arguments),
        identifier: id(K::Identifier),
        field_identifier: id(K::FieldIdentifier),
        type_identifier: id(K::TypeIdentifier),
        generic_type: id(K::GenericType),
        reference_type: id(K::ReferenceType),
        tuple_type: id(K::TupleType),
        trait_types: [id(K::AbstractType), id(K::DynamicType), id(K::BoundedType)],
        unit_type: id(K::UnitType),
        self_parameter: id(K::SelfParameter),
        self_value: id(K::SelfValue),
        scoped_identifier: id(K::ScopedIdentifier),
        scoped_type_identifier: id(K::ScopedTypeIdentifier),
        call: id(K::CallExpression),
        generic_function: id(K::GenericFunction),
        field_expression: id(K::FieldExpression),
        field_declaration: id(K::FieldDeclaration),
        value_items: [id(K::ConstItem), id(K::StaticItem)],
        struct_item: id(K::StructItem),
        enum_item: id(K::EnumItem),
        tuple_fields: id(K::OrderedFieldDeclarationList),
        foreign_item: id(K::ForeignModItem),
        function_type: id(K::FunctionType),
        struct_expression: id(K::StructExpression),
        mutable_specifier: id(K::MutableSpecifier),
        field_initializers: [id(K::FieldInitializer), id(K::ShorthandFieldInitializer)],
        struct_pattern: id(K::StructPattern),
        use_declaration: id(K::UseDeclaration),
        extern_crate: id(K::ExternCrateDeclaration),
        use_alias: id(K::UseAsClause),
        use_list: [K::UseList, K::ScopedUseList, K::UseWildcard].map(K::id),
        let_declaration: id(K::LetDeclaration),
        else_token: crate::rust::rust_grammar().id_for_node_kind(RustKeyword::Else.as_str(), false),
        expression_statement: id(K::ExpressionStatement),
        value_path_parents: VALUE_PATH_PARENTS.map(K::id),
        value_path_items: VALUE_PATH_ITEMS.map(K::id),
        assignment_value: id(K::AssignmentExpression),
        local_value_struct: id(K::StructItem),
        ordered_value_fields: id(K::OrderedFieldDeclarationList),
        local_type_items: [K::EnumItem, K::UnionItem, K::ModItem].map(K::id),
        named_value_patterns: [id(K::TupleStructPattern), id(K::StructPattern)],
        parameter: id(K::Parameter),
        closure_parameters: id(K::ClosureParameters),
        parameters: id(K::Parameters),
        conditional: CONDITIONAL.map(K::id),
        attribute: id(K::AttributeItem),
        inner_attribute: id(K::InnerAttributeItem),
        impl_item: id(K::ImplItem),
        trait_item: id(K::TraitItem),
        type_item: id(K::TypeItem),
        block_type_items: BLOCK_TYPE_ITEMS.map(K::id),
        type_parameter: id(K::TypeParameter),
        where_predicate: id(K::WherePredicate),
        non_method_bounds: [id(K::Lifetime), id(K::RemovedTraitBound)],
        bounds: field("bounds"),
        edge_macro: id(K::MacroInvocation),
        macro_definition: id(K::MacroDefinition),
        macro_name: field("macro"),
        assignment: [id(K::AssignmentExpression), id(K::CompoundAssignmentExpr)],
        scopes: [K::SourceFile, K::Block, K::DeclarationList].map(K::id),
        functions: [
            id(K::FunctionItem),
            id(K::FunctionSignatureItem),
            id(K::ClosureExpression),
        ],
        function: field("function"),
        value: field("value"),
        member: field("field"),
        argument: field("argument"),
        arguments: field("arguments"),
        name: field("name"),
        alias: field("alias"),
        path: field("path"),
        pattern: field("pattern"),
        match_pattern: id(K::MatchPattern),
        range_pattern: id(K::RangePattern),
        binding_patterns: BINDING_PATTERNS.map(K::id),
        or_pattern: id(K::OrPattern),
        condition: field("condition"),
        consequence: field("consequence"),
        type_arguments: field("type_arguments"),
        named_patterns: [K::StructPattern, K::TupleStructPattern, K::GenericPattern].map(K::id),
        field_pattern: id(K::FieldPattern),
        shorthand_field: id(K::ShorthandFieldIdentifier),
        value_type: field("type"),
        return_type: field("return_type"),
        left: field("left"),
        right: field("right"),
        body: field("body"),
        values: resolve_value_kinds(),
    }
}

fn resolve_value_kinds() -> ValueKinds {
    let id = K::id;
    let field = |name| field(&crate::rust::rust_grammar(), name);
    ValueKinds {
        parenthesized: id(K::ParenthesizedExpression),
        borrow: id(K::ReferenceExpression),
        tried: id(K::TryExpression),
        unsafe_block: id(K::UnsafeBlock),
        if_expression: id(K::IfExpression),
        match_expression: id(K::MatchExpression),
        match_arm: id(K::MatchArm),
        jumps: [
            K::ReturnExpression,
            K::BreakExpression,
            K::ContinueExpression,
        ]
        .map(K::id),
        label: id(K::Label),
        alternative: field("alternative"),
        operations: [
            K::UnaryExpression,
            K::BinaryExpression,
            K::CompoundAssignmentExpr,
        ]
        .map(K::id),
        literals: [
            K::IntegerLiteral,
            K::FloatLiteral,
            K::CharLiteral,
            K::BooleanLiteral,
            K::StringLiteral,
            K::RawStringLiteral,
        ]
        .map(K::id),
        operator: field("operator"),
    }
}

impl Kinds {
    pub(super) fn opaque(&self, node: tree_sitter::Node<'_>) -> bool {
        node.kind_id() == self.macro_definition
    }

    fn record_lists(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let id = syntax_element.kind_id();
        if matches!(
            K::from_id(id),
            Some(K::Parameters | K::TypeArguments | K::TypeParameters)
        ) && !syntax_element.has_error()
        {
            let parameters = id == self.parameters;
            let key = if parameters {
                syntax_element.parent().unwrap_or(syntax_element)
            } else {
                syntax_element
            };
            let mut cursor = syntax_element.walk();
            let items = syntax_element
                .named_children(&mut cursor)
                .filter(|item| {
                    !item.is_extra()
                        && (!parameters
                            || item.kind_id() == self.parameter
                            || item.kind_id() == self.self_parameter)
                })
                .map(|item| {
                    let part = if parameters {
                        item.child_by_field_id(self.value_type)
                    } else if id == K::TypeParameters.id() {
                        item.child_by_field_id(self.name)
                    } else {
                        None
                    };
                    byte_range(part.unwrap_or(item))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut range = byte_range(key)?;
            if !parameters
                && let Some(previous) = std::iter::successors(key.prev_named_sibling(), |node| {
                    node.prev_named_sibling()
                })
                .find(|node| !node.is_extra())
            {
                range.start = byte_range(previous)?.end;
            }
            facts.rust_lists.push((range, items));
        }
        if matches!(
            K::from_id(id),
            Some(K::BoundedType | K::DynamicType | K::AbstractType)
        ) {
            let mut cursor = syntax_element.walk();
            let parts = syntax_element
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra())
                .map(byte_range)
                .collect::<Result<Vec<_>, _>>()?;
            facts.rust_lists.push((byte_range(syntax_element)?, parts));
        }
        Ok(())
    }

    pub(super) fn record<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        budget: &mut crate::provider::RowBudget,
        macros: &mut Macros<'source>,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let bindings_start = facts.bindings.len();
        let id = syntax_element.kind_id();
        if id == self.macro_definition {
            self.record_macro_definition(visited, source, macros)?;
            return self.record_textual_macro_definition(visited, facts);
        }
        self.record_lists(syntax_element, facts)?;
        self.record_reference(visited, facts)?;
        if self.block_type_items.contains(&id) {
            self.record_block_type(visited, facts)?;
        }
        if id == self.call {
            self.record_call(syntax_element, facts)?;
        } else if id == self.struct_expression {
            if let Some(callee) = syntax_element
                .child_by_field_id(self.name)
                .and_then(|name| self.named_type(name))
            {
                let shape = StaticCallee::Qualified;
                facts.calls.push(call(syntax_element, callee, shape)?);
            }
        } else if id == self.use_declaration {
            self.record_import(visited, source, facts, budget, macros)?;
        } else if id == self.extern_crate {
            self.record_extern_crate(visited, source, facts, macros)?;
        } else if id == self.self_parameter
            || (id == self.parameter
                && syntax_element
                    .child_by_field_id(self.pattern)
                    .is_some_and(|pattern| pattern.kind_id() == self.self_value))
        {
            self.record_receiver(visited, source, facts)?;
        } else if id == self.let_declaration || id == self.parameter {
            self.record_value(visited, facts)?;
        } else if id == self.identifier
            && visited
                .parent()
                .is_some_and(|parent| parent.syntax_element().kind_id() == self.closure_parameters)
        {
            self.record_closure_argument(visited, facts)?;
        } else if id == self.trait_item {
            self.record_supertraits(syntax_element, source, facts)?;
        } else if id == self.functions[0] {
            self.record_item_binding(syntax_element, visited, facts)?;
            self.record_return(syntax_element, facts)?;
        } else if id == self.functions[1] {
            self.record_return(syntax_element, facts)?;
            self.record_named_value_binding(visited, facts)?;
        } else if self.value_items.contains(&id) || self.value_struct(syntax_element) {
            self.record_named_value_binding(visited, facts)?;
        } else if id == self.field_declaration {
            self.record_function_field(syntax_element, facts)?;
        } else if self.assignment.contains(&id) {
            self.record_mutation(syntax_element, facts)?;
            self.record_operation(syntax_element, source, facts)?;
        } else if self.values.operations[..2].contains(&id) || id == K::IndexExpression.id() {
            self.record_operation(syntax_element, source, facts)?;
        } else if id == self.edge_macro {
            self.record_macro_binding(visited, source, macros, facts)?;
            self.record_macro_invocation(visited, source, facts, budget, macros)?;
        } else if id == self.local_type_items[2]
            && syntax_element.child_by_field_id(self.body).is_none()
        {
            // A file-backed module can carry a macro_use inner attribute. Loading it
            // changes only the textual macro scope.
            self.record_macro_scope_barrier(visited, false, RustPreludeMacros::NONE, facts)?;
        } else if id == self.impl_item {
            self.record_impl(syntax_element, facts)?;
        } else if id == self.type_item {
            self.record_declared_type(syntax_element, facts)?;
        } else if id == self.type_parameter || id == self.where_predicate {
            self.record_bounds(visited, facts)?;
        } else if id == self.attribute || id == self.inner_attribute {
            self.record_attribute(visited, source, facts, macros)?;
        } else if self.conditional[..3].contains(&id) {
            let scope = if id == self.conditional[0] {
                enclosing(visited, &self.conditional[3..])
                    .map_or(syntax_element, Visited::syntax_element)
            } else {
                syntax_element
            };
            self.record_pattern(syntax_element, scope, facts)?;
        } else if id == self.parameters || id == self.closure_parameters {
            self.record_patterns(visited, facts)?;
        }
        self.record_pattern_values(syntax_element, source, bindings_start, facts)?;
        Ok(())
    }

    /// Records the name and the written type of a `type` item.
    fn record_declared_type(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(name) = syntax_element.child_by_field_id(self.name)
            && let Some(value) = syntax_element.child_by_field_id(self.value_type)
            && !name.is_missing()
            && !value.is_missing()
        {
            facts
                .declared_types
                .push((byte_range(name)?, byte_range(value)?));
        }
        Ok(())
    }

    /// Records a place the parser could not read.
    ///
    /// The place costs the calls of the smallest syntax element the parser closed around it,
    /// and every name written in the unread text: it can bind one in the enclosing scope. The
    /// declarations and statements beside that element keep their structure when the unread
    /// text closes every delimiter it opens. A place that stands among the statements of a
    /// file or block, or that leaves a delimiter open, can tear its neighbors apart and costs
    /// the whole scope.
    pub(super) fn record_error(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        unread: &mut Vec<ByteRange>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        facts.unread_places.push(byte_range(element)?);
        let mut ancestor = visited.parent();
        if ancestor.is_none()
            || (element.is_error()
                && ancestor.is_some_and(|parent| {
                    parent.parent().is_none()
                        && element.end_byte() == parent.syntax_element().end_byte()
                }))
        {
            let start = if ancestor.is_none() {
                crate::parse_errors::rust_prefix(element)
            } else {
                element.start_byte()
            };
            let mut cursor = element.walk();
            let mut header = element
                .children(&mut cursor)
                .filter(|node| node.start_byte() >= start && !node.is_extra())
                .skip_while(|node| node.kind_id() == self.visibility_modifier);
            if header
                .next()
                .is_some_and(|token| RustKeyword::Fn.matches(token.kind()))
                && let Some(name) = header
                    .next()
                    .filter(|node| node.kind_id() == self.identifier)
                && header.any(|node| node.kind() == "{")
                && let Some(name) = source.get(name.byte_range())
            {
                let mut place = byte_range(element)?;
                if !identifiers(&source[..start]).any(|range| &source[range] == name) {
                    place.start = u64::try_from(start).unwrap_or(place.start);
                } else if let Some(parent) = ancestor {
                    place = byte_range(parent.syntax_element())?;
                }
                facts.unsupported_bindings.push(place);
                unread.push(place);
                return Ok(());
            }
            if ancestor.is_none() {
                facts.unsupported_bindings.push(byte_range(element)?);
                return Ok(());
            }
        }
        let mut scope = None;
        while let Some(current) = ancestor {
            let element = current.syntax_element();
            if element.kind_id() == self.macro_definition || element.is_error() {
                return Ok(());
            }
            if scope.is_none() && self.scopes.contains(&element.kind_id()) {
                scope = Some(element);
            }
            ancestor = current.parent();
        }
        let Some((scope, parent)) = scope.zip(visited.parent().map(Visited::syntax_element)) else {
            return Ok(());
        };
        let text = source.get(element.byte_range()).unwrap_or_default();
        // Only a declaration list admits nothing but whole items around the place.
        let place = if !self.scopes.contains(&parent.kind_id()) {
            Some(parent)
        } else if parent.kind_id() == self.scopes[2] && element.is_error() {
            Some(element)
        } else {
            None
        };
        let names = identifiers(text)
            .take(UNREAD_NAMES_MAX + 1)
            .collect::<Vec<_>>();
        let Some(place) = place.filter(|place| {
            !place.byte_range().is_empty()
                && closed(text)
                && names.len() <= UNREAD_NAMES_MAX
                && unread.len() < UNREAD_PLACES_MAX
        }) else {
            facts.unsupported_bindings.push(byte_range(scope)?);
            return Ok(());
        };
        let place = byte_range(place)?;
        facts.unsupported_bindings.push(place);
        unread.push(place);
        let scope_start = byte_range(scope)?.start;
        let start = byte_range(element)?.start;
        for name in names {
            let name = ByteRange {
                start: start + name.start as u64,
                end: start + name.end as u64,
            };
            // An item is in its whole scope, a pattern in what follows it.
            for available_from in [scope_start, place.end] {
                facts.bindings.push(super::StaticBinding {
                    name,
                    scope: byte_range(scope)?,
                    available_from,
                    kind: StaticBindingKind::Shadow,
                });
            }
        }
        Ok(())
    }

    /// Takes the type of every binding away whose own text holds an unread place or whose
    /// initializer starts in one: the parser read something else there.
    pub(super) fn close_unread(mut unread: Vec<ByteRange>, facts: &mut StaticFactsParts) {
        facts.rust_branch_values.sort_unstable();
        facts.rust_lists.sort_unstable();
        facts
            .rust_operators
            .sort_by_key(|op| (op.range.start, std::cmp::Reverse(op.range.end)));
        if unread.is_empty() {
            return;
        }
        unread.sort_unstable();
        // Every place overlapping an earlier one extends it, so a search by start finds it.
        let mut places: Vec<ByteRange> = Vec::with_capacity(unread.len());
        for place in unread {
            match places.last_mut() {
                Some(last) if place.start < last.end => last.end = last.end.max(place.end),
                _ => places.push(place),
            }
        }
        let holds = |position: u64| {
            let next = places.partition_point(|place| place.start <= position);
            next.checked_sub(1)
                .is_some_and(|index| position < places[index].end)
        };
        for binding in &mut facts.bindings {
            let typed = match binding.kind {
                StaticBindingKind::RustValue { initializer, .. } => holds(initializer.start),
                StaticBindingKind::RustReceiver { .. } => false,
                _ => continue,
            };
            if typed || holds(binding.name.start) {
                binding.kind = StaticBindingKind::Shadow;
            }
        }
    }

    fn record_prelude_changes(
        &self,
        syntax_element: Node<'_>,
        attribute: Option<RustAttribute>,
        source: &str,
        macros: &mut Macros<'_>,
    ) {
        if matches!(
            attribute,
            Some(RustAttribute::NoStd | RustAttribute::NoImplicitPrelude)
        ) || (attribute == Some(RustAttribute::CfgAttr)
            && [RustAttribute::NoStd, RustAttribute::NoImplicitPrelude]
                .into_iter()
                .any(|name| self.contains_attribute(syntax_element, source, name)))
        {
            macros.shadow_expressions(
                syntax_element
                    .parent()
                    .is_some_and(|parent| parent.parent().is_none()),
            );
        }
    }

    fn record_attribute(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
        macros: &mut Macros<'_>,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let name = syntax_element
            .named_child(0)
            .and_then(|attribute| attribute.named_child(0));
        let tool = name.is_some_and(|name| attributes::is_tool_attribute(name, source));
        let name = name.and_then(|name| source.get(name.byte_range()));
        let conditional_attribute = name.is_some_and(|name| RustAttribute::Cfg.matches(name))
            || (name.is_some_and(|name| RustAttribute::CfgAttr.matches(name))
                && self.contains_attribute(syntax_element, source, RustAttribute::Cfg));
        let attribute = name.and_then(RustAttribute::parse);
        self.record_prelude_changes(syntax_element, attribute, source, macros);
        // `cfg_attr(predicate, macro_use)` imports macros whenever the predicate holds.
        let macro_use = attribute == Some(RustAttribute::MacroUse)
            || (attribute == Some(RustAttribute::CfgAttr)
                && self.contains_attribute(syntax_element, source, RustAttribute::MacroUse));
        let opaque_macro_attribute = !matches!(
            attribute,
            Some(
                RustAttribute::Allow
                    | RustAttribute::Cfg
                    | RustAttribute::Deny
                    | RustAttribute::Doc
                    | RustAttribute::Forbid
                    | RustAttribute::MacroExport
                    | RustAttribute::Warn
            )
        );
        if !conditional_attribute && !opaque_macro_attribute {
            return Ok(());
        }
        let parent = visited.parent().map(Visited::syntax_element);
        let conditional = if syntax_element.kind_id() == self.inner_attribute
            || parent.is_some_and(|parent| parent.kind_id() == self.field_pattern)
        {
            parent
        } else {
            // Consecutive attributes are source-ordered siblings. A cfg at the end of
            // a list owns the next item only when that item exists.
            let mut next = syntax_element.next_named_sibling();
            while let Some(sibling) = next {
                if sibling.kind_id() != self.attribute && !sibling.is_extra() {
                    break;
                }
                next = sibling.next_named_sibling();
            }
            next
        };
        if let Some(item) = conditional {
            let extern_crate = macro_use
                && item.kind_id() == self.extern_crate
                && !item
                    .child_by_field_id(self.name)
                    .is_some_and(|name| self.standard_root(name, source));
            if extern_crate && item.parent().is_some_and(|scope| scope.parent().is_none()) {
                macros.shadow_crate();
            } else if extern_crate {
                macros.shadow_all();
            } else if macro_use && K::from_id(item.kind_id()) == Some(K::ModItem) {
                if item.child_by_field_id(self.body).is_none()
                    && attribute == Some(RustAttribute::MacroUse)
                {
                    macros.shadow_all();
                } else if attribute != Some(RustAttribute::MacroUse) {
                    macros.shadow_expressions(false);
                }
            }
            if conditional_attribute {
                facts.conditional_items.push(super::StaticConditionalItem {
                    range: byte_range(item)?,
                    attribute: byte_range(syntax_element)?,
                });
            }
            if opaque_macro_attribute {
                let arguments = syntax_element
                    .named_child(0)
                    .and_then(|attribute| attribute.child_by_field_id(self.arguments));
                let mut prelude = RustPreludeMacros::NONE;
                let expands =
                    !tool && attributes::expands(attribute, arguments, source, 0, &mut prelude);
                let imported = if attribute == Some(RustAttribute::MacroUse)
                    && arguments.is_none()
                    && K::from_id(item.kind_id()) == Some(K::ModItem)
                {
                    item.child_by_field_id(self.name)
                        .map(byte_range)
                        .transpose()?
                } else {
                    None
                };
                self.record_macro_attribute_barrier(
                    visited, item, imported, expands, prelude, facts,
                )?;
            }
        }
        Ok(())
    }

    fn contains_attribute(
        &self,
        element: Node<'_>,
        source: &str,
        attribute: RustAttribute,
    ) -> bool {
        let mut pending = vec![element];
        let mut cursor = element.walk();
        while let Some(element) = pending.pop() {
            if element.kind_id() == self.identifier
                && source
                    .get(element.byte_range())
                    .is_some_and(|text| attribute.matches(text))
            {
                return true;
            }
            pending.extend(element.named_children(&mut cursor));
        }
        false
    }

    fn record_call(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(expression) = syntax_element
            .child_by_field_id(self.function)
            .filter(|syntax_element| !syntax_element.is_missing())
        else {
            return Ok(());
        };
        let callee = if expression.kind_id() == self.generic_function {
            expression
                .child_by_field_id(self.function)
                .unwrap_or(expression)
        } else {
            expression
        };
        let shape = if callee.kind_id() == self.identifier {
            StaticCallee::Direct
        } else if callee.kind_id() == self.scoped_identifier {
            StaticCallee::Qualified
        } else {
            self.member(callee, facts)?
        };
        facts.calls.push(call(syntax_element, callee, shape)?);
        if let Some(arguments) = syntax_element.child_by_field_id(self.arguments) {
            let mut cursor = arguments.walk();
            let arguments = arguments
                .named_children(&mut cursor)
                .filter(|argument| !argument.is_extra())
                .collect::<Vec<_>>();
            let ranges = arguments
                .iter()
                .map(|argument| byte_range(*argument))
                .collect::<Result<Vec<_>, _>>()?;
            facts.rust_lists.push((byte_range(syntax_element)?, ranges));
            if arguments
                .iter()
                .any(|argument| argument.kind_id() == self.functions[2])
            {
                let ranges = arguments
                    .iter()
                    .map(|argument| byte_range(*argument))
                    .collect::<Result<Vec<_>, _>>()?;
                facts
                    .closure_calls
                    .push((byte_range(syntax_element)?, ranges));
            }
        }
        if shape == StaticCallee::Qualified
            && let Some(arguments) = syntax_element.child_by_field_id(self.arguments)
        {
            let mut cursor = arguments.walk();
            if let Some(first) = arguments
                .named_children(&mut cursor)
                .find(|argument| !argument.is_extra())
                .filter(|argument| !argument.is_missing())
            {
                facts
                    .receiver_arguments
                    .push((byte_range(syntax_element)?, byte_range(first)?));
            }
        }
        Ok(())
    }

    fn member(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<StaticCallee, RiftError> {
        if syntax_element.kind_id() != self.field_expression {
            return Ok(StaticCallee::Unsupported);
        }
        let member = syntax_element
            .child_by_field_id(self.member)
            .and_then(|syntax_element| identifier(syntax_element, self.field_identifier));
        let receiver = syntax_element.child_by_field_id(self.value);
        let (Some(receiver), Some(member)) = (receiver, member) else {
            return Ok(StaticCallee::Unsupported);
        };
        let read = [
            self.identifier,
            self.self_value,
            self.field_expression,
            self.call,
            self.struct_expression,
            K::IndexExpression.id(),
            self.values.operations[0],
            self.values.operations[1],
        ];
        let receiver = self.record_read_value(receiver, &read, facts)?;
        Ok(match receiver {
            Some(receiver) => StaticCallee::Member {
                receiver,
                member: byte_range(member)?,
            },
            None => StaticCallee::Unsupported,
        })
    }

    fn record_value(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let is_let = syntax_element.kind_id() == self.let_declaration;
        let scopes = if is_let {
            &self.scopes
        } else {
            &self.functions
        };
        let Some(scope) = enclosing(visited, scopes).map(Visited::syntax_element) else {
            return Ok(());
        };
        let Some(name) = syntax_element
            .child_by_field_id(self.pattern)
            .and_then(|syntax_element| identifier(syntax_element, self.identifier))
        else {
            self.record_pattern(syntax_element, scope, facts)?;
            return Ok(());
        };
        let value_type = syntax_element
            .child_by_field_id(self.value_type)
            .or_else(|| self.struct_value(syntax_element))
            .and_then(|ty| {
                self.named_type(ty)
                    .or_else(|| K::PrimitiveType.matches(ty.kind()).then_some(ty))
            });
        let value = syntax_element.child_by_field_id(self.value);
        let mut cursor = syntax_element.walk();
        let mutable = syntax_element
            .named_children(&mut cursor)
            .any(|element| element.kind_id() == self.mutable_specifier);
        let kind = match (value_type, value) {
            (Some(value_type), _) => StaticBindingKind::RustReceiver {
                type_path: byte_range(value_type)?,
            },
            (None, Some(value)) if value.kind_id() == self.functions[2] => StaticBindingKind::Local,
            (None, Some(value)) => self.record_initializer(value, facts)?.map_or(
                StaticBindingKind::Shadow,
                |initializer| StaticBindingKind::RustValue {
                    initializer,
                    mutable,
                },
            ),
            (None, None) => StaticBindingKind::Shadow,
        };
        let available_from = if is_let {
            byte_range(syntax_element)?.end
        } else {
            byte_range(scope)?.start
        };
        facts
            .bindings
            .push(binding(name, scope, available_from, kind)?);
        Ok(())
    }

    fn record_receiver(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let Some(scope) = enclosing(visited, &self.functions) else {
            return Ok(());
        };
        let Some(implementation) =
            enclosing(scope, &[self.impl_item, self.trait_item]).map(Visited::syntax_element)
        else {
            return Ok(());
        };
        let scope = scope.syntax_element();
        let Some(value_type) = implementation
            .child_by_field_id(if implementation.kind_id() == self.trait_item {
                self.name
            } else {
                self.value_type
            })
            .and_then(Self::implementation_type)
        else {
            return Ok(());
        };
        let reference_implementation = value_type.kind_id() == self.reference_type;
        if element.kind_id() == self.parameter
            && !element
                .child_by_field_id(self.value_type)
                .is_some_and(|receiver| {
                    self.self_receiver_type(receiver, source, reference_implementation)
                })
        {
            return Ok(());
        }
        let mut cursor = element.walk();
        if let Some(name) = element
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == self.self_value)
        {
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::RustReceiver {
                    type_path: byte_range(value_type)?,
                },
            )?);
        }
        Ok(())
    }

    /// Whether a typed `self` parameter's type is a receiver of the implementation type:
    /// `Self`, a reference to a receiver, or one of the standard receiver wrappers `Box`,
    /// `Rc`, `Arc` and `Pin` around one. Boxed and pinned receivers of reference
    /// implementations need the wrapper itself to resolve their members.
    fn self_receiver_type(
        &self,
        mut element: Node<'_>,
        source: &str,
        reference_implementation: bool,
    ) -> bool {
        // Each step removes one wrapper from the bounded syntax tree.
        loop {
            if element.kind_id() == self.reference_type {
                let Some(inner) = element.child_by_field_id(self.value_type) else {
                    return false;
                };
                element = inner;
                continue;
            }
            if element.kind_id() == self.type_identifier {
                return element
                    .utf8_text(source.as_bytes())
                    .is_ok_and(|text| RustKeyword::SelfType.matches(text));
            }
            if element.kind_id() != self.generic_type {
                return false;
            }
            let Some(name) = element
                .child_by_field_id(self.value_type)
                .and_then(|name| name.utf8_text(source.as_bytes()).ok())
            else {
                return false;
            };
            let name = name.rsplit("::").next().unwrap_or(name).trim();
            if ![
                RustStdName::Box,
                RustStdName::Rc,
                RustStdName::Arc,
                RustStdName::Pin,
            ]
            .iter()
            .any(|keyword| keyword.matches(name))
                || (reference_implementation
                    && (RustStdName::Box.matches(name) || RustStdName::Pin.matches(name)))
            {
                return false;
            }
            let Some(arguments) = element.child_by_field_id(self.type_arguments) else {
                return false;
            };
            let mut cursor = arguments.walk();
            let mut types = arguments
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra());
            let (Some(inner), None) = (types.next(), types.next()) else {
                return false;
            };
            element = inner;
        }
    }

    fn record_bounds(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let parameter = element.kind_id() == self.type_parameter;
        let Some(name) = element
            .child_by_field_id(if parameter { self.name } else { self.left })
            .filter(|name| name.kind_id() == self.type_identifier)
        else {
            return Ok(());
        };
        if parameter
            && let Some(scope) = enclosing(
                visited,
                &[
                    self.functions[0],
                    self.functions[1],
                    self.impl_item,
                    self.trait_item,
                    self.struct_item,
                    self.enum_item,
                    self.type_item,
                ],
            )
            .map(Visited::syntax_element)
        {
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::RustTypeParameter,
            )?);
        }
        if let Some(bounds) = element.child_by_field_id(self.bounds) {
            let mut cursor = bounds.walk();
            for bound in bounds.named_children(&mut cursor) {
                if self.non_method_bounds.contains(&bound.kind_id()) || bound.is_extra() {
                    continue;
                }
                let bound = self.named_type(bound).unwrap_or(bound);
                facts
                    .declared_types
                    .push((byte_range(name)?, byte_range(bound)?));
            }
        }
        Ok(())
    }

    fn record_impl(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(value_type) = syntax_element
            .child_by_field_id(self.value_type)
            .and_then(Self::implementation_type)
        {
            facts.inherent_impls.push(StaticInherentImpl {
                range: byte_range(syntax_element)?,
                type_path: byte_range(value_type)?,
            });
        }
        Ok(())
    }

    /// Keeps the bounds at a trait's name for method lookup through its supertraits.
    fn record_supertraits(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(name) = element.child_by_field_id(self.name) else {
            return Ok(());
        };
        let mut lists = element
            .child_by_field_id(self.bounds)
            .into_iter()
            .collect::<Vec<_>>();
        let mut cursor = element.walk();
        for clause in element.named_children(&mut cursor) {
            if clause.kind_id() != K::WhereClause.id() {
                continue;
            }
            let mut cursor = clause.walk();
            for predicate in clause.named_children(&mut cursor) {
                let left = predicate.child_by_field_id(self.left);
                if left
                    .and_then(|left| source.get(left.byte_range()))
                    .is_some_and(|left| RustKeyword::SelfType.matches(left))
                {
                    lists.extend(predicate.child_by_field_id(self.bounds));
                }
            }
        }
        for bounds in lists {
            let mut cursor = bounds.walk();
            for bound in bounds.named_children(&mut cursor) {
                if !self.non_method_bounds.contains(&bound.kind_id()) && !bound.is_extra() {
                    facts.heritage_edges.push(super::HeritageEdge {
                        from: byte_range(name)?,
                        target: byte_range(bound)?,
                        kind: rift_protocol::read::EdgeKind::Extends,
                    });
                }
            }
        }
        Ok(())
    }

    fn named_type<'tree>(&self, mut element: Node<'tree>) -> Option<Node<'tree>> {
        element = crate::rust::implemented_type(element);
        // Each step follows one grammar child, bounded by the captured syntax depth.
        while [self.generic_type, self.reference_type].contains(&element.kind_id()) {
            element = crate::rust::implemented_type(element.child_by_field_id(self.value_type)?);
        }
        (!element.is_missing()
            && [
                self.type_identifier,
                self.scoped_type_identifier,
                self.tuple_type,
                self.unit_type,
            ]
            .into_iter()
            .chain(self.trait_types)
            .any(|kind| kind == element.kind_id()))
        .then_some(element)
    }

    fn implementation_type(element: Node<'_>) -> Option<Node<'_>> {
        let element = crate::rust::implemented_type(element);
        (!element.is_missing()).then_some(element)
    }

    fn struct_value<'tree>(&self, syntax_element: Node<'tree>) -> Option<Node<'tree>> {
        let value = syntax_element.child_by_field_id(self.value)?;
        (value.kind_id() == self.struct_expression).then_some(())?;
        value.child_by_field_id(self.name)
    }

    fn record_closure_argument(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(scope) = enclosing(visited, &self.functions).map(Visited::syntax_element) {
            facts.bindings.push(binding(
                visited.syntax_element(),
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::Shadow,
            )?);
        }
        Ok(())
    }

    fn record_return(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let name = element.child_by_field_id(self.name);
        let return_type = element
            .child_by_field_id(self.return_type)
            .and_then(|value| self.named_type(value));
        if let Some((name, return_type)) = name.zip(return_type) {
            facts
                .declared_types
                .push((byte_range(name)?, byte_range(return_type)?));
        }
        Ok(())
    }

    fn record_function_field(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(value) = element
            .child_by_field_id(self.value_type)
            .filter(|value| value.kind_id() == self.function_type)
        else {
            return Ok(());
        };
        if let Some(name) = element.child_by_field_id(self.name) {
            let result = value
                .child_by_field_id(self.return_type)
                .and_then(|result| self.named_type(result))
                .unwrap_or(value);
            facts
                .declared_types
                .push((byte_range(name)?, byte_range(result)?));
        }
        Ok(())
    }

    /// A named type item inside a block binds for the whole block.
    fn record_block_type(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let scope = enclosing(visited, &self.scopes)
            .map(Visited::syntax_element)
            .filter(|scope| scope.kind_id() == self.scopes[1]);
        let name = visited
            .syntax_element()
            .child_by_field_id(self.name)
            .filter(|name| {
                !name.is_missing()
                    && [self.identifier, self.type_identifier].contains(&name.kind_id())
            });
        if let Some((name, scope)) = name.zip(scope) {
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::RustBlockType,
            )?);
        }
        Ok(())
    }

    /// Tuple and unit structs declare a value alongside their type.
    fn value_struct(&self, item: Node<'_>) -> bool {
        item.kind_id() == self.struct_item
            && item
                .child_by_field_id(self.body)
                .is_none_or(|body| body.kind_id() == self.tuple_fields)
    }

    /// Finds the block or module where a named value item binds its name.
    fn record_named_value_binding(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let item = visited.syntax_element();
        let container = visited.parent().and_then(Visited::parent);
        let owner = if item.kind_id() == self.functions[1] {
            container.filter(|parent| parent.syntax_element().kind_id() == self.foreign_item)
        } else {
            container
                .is_none_or(|parent| {
                    ![self.impl_item, self.trait_item].contains(&parent.syntax_element().kind_id())
                })
                .then_some(visited)
        };
        if let Some(owner) = owner {
            self.record_item_binding(item, owner, facts)?;
        }
        Ok(())
    }

    fn record_item_binding(
        &self,
        declaration: Node<'_>,
        item: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let name = declaration.child_by_field_id(self.name).filter(|name| {
            [self.identifier, self.type_identifier].contains(&name.kind_id()) && !name.is_missing()
        });
        let scope = enclosing(item, &self.scopes)
            .map(Visited::syntax_element)
            .or_else(|| recovered_file(item));
        if let Some((name, scope)) = name.zip(scope) {
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::Local,
            )?);
        }
        Ok(())
    }

    fn record_mutation(
        &self,
        syntax_element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(target) = syntax_element
            .child_by_field_id(self.left)
            .filter(|syntax_element| !syntax_element.is_missing())
        {
            facts.assignments.push(byte_range(target)?);
        }
        Ok(())
    }

    fn record_pattern(
        &self,
        element: Node<'_>,
        scope: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(pattern) = element.child_by_field_id(self.pattern) else {
            return Ok(());
        };
        let available_from =
            if [self.let_declaration, self.conditional[0]].contains(&element.kind_id()) {
                byte_range(element)?.end
            } else if element.kind_id() == self.conditional[2] {
                element
                    .child_by_field_id(self.body)
                    .map_or(byte_range(scope)?.start, |body| body.start_byte() as u64)
            } else {
                byte_range(scope)?.start
            };
        let mut binding_scope = byte_range(scope)?;
        if scope.kind_id() == self.conditional[3] {
            let Some(consequence) = scope.child_by_field_id(self.consequence) else {
                return Ok(());
            };
            // Later let-chain operands can read the binding, but an else branch cannot.
            // Keep the pattern inside its scope so stored binding facts remain valid.
            binding_scope.end = byte_range(consequence)?.end;
        }
        self.bind_pattern(pattern, binding_scope, available_from, facts)
    }

    /// Binds every name a pattern introduces in `scope`: identifiers and `{ name }`
    /// shorthand fields, never the type path of a struct or tuple struct pattern. A macro
    /// in the pattern stops the binding: the walk visits the invocation itself and records
    /// it as an unsupported range and a macro call, which keep every binding the expansion
    /// could introduce unproved.
    fn bind_pattern(
        &self,
        pattern: Node<'_>,
        scope: ByteRange,
        available_from: u64,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut pending = vec![(pattern, true)];
        let mut cursor = pattern.walk();
        while let Some((element, canonical)) = pending.pop() {
            let kind = element.kind_id();
            if [
                self.scoped_identifier,
                self.scoped_type_identifier,
                self.type_identifier,
                self.attribute,
                self.range_pattern,
            ]
            .contains(&kind)
            {
                continue;
            }
            if kind == self.edge_macro {
                return Ok(());
            }
            if kind == self.identifier || kind == self.shorthand_field {
                if canonical {
                    facts.bindings.push(StaticBinding {
                        name: byte_range(element)?,
                        scope,
                        available_from,
                        kind: StaticBindingKind::Shadow,
                    });
                }
                continue;
            }
            // A match arm guard is an expression evaluated with the arm's bindings; it
            // introduces none of its own names.
            let path = if self.named_patterns.contains(&kind) {
                element.child_by_field_id(self.value_type)
            } else if kind == self.match_pattern {
                element.child_by_field_id(self.condition)
            } else {
                None
            };
            // All alternatives bind the same names. Keep one physical declaration per
            // name, but still inspect every alternative for unsupported macro patterns.
            let first = (kind == self.or_pattern)
                .then(|| crate::rust::local_bindings::first_alternative(element))
                .flatten();
            pending.extend(
                element
                    .named_children(&mut cursor)
                    .filter(|child| Some(*child) != path)
                    .map(|child| {
                        let canonical =
                            canonical && (kind != self.or_pattern || Some(child) == first);
                        (child, canonical)
                    }),
            );
        }
        Ok(())
    }

    fn record_patterns(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(scope) = enclosing(visited, &self.functions).map(Visited::syntax_element) else {
            return Ok(());
        };
        if syntax_element.kind_id() != self.closure_parameters {
            return Ok(());
        }
        // A closure's pattern parameters bind their names for the whole closure body.
        let mut cursor = syntax_element.walk();
        let patterns = syntax_element
            .named_children(&mut cursor)
            .filter(|child| {
                !child.is_extra()
                    && child.kind_id() != self.parameter
                    && child.kind_id() != self.identifier
            })
            .collect::<Vec<_>>();
        for pattern in patterns {
            if pattern.is_missing() {
                continue;
            }
            let scope = byte_range(scope)?;
            self.bind_pattern(pattern, scope, scope.start, facts)?;
        }
        Ok(())
    }
}

/// Whether `text` closes every delimiter it opens and none it does not.
fn closed(text: &str) -> bool {
    let mut open = Vec::new();
    for character in text.chars() {
        match character {
            '(' => open.push(')'),
            '[' => open.push(']'),
            '{' => open.push('}'),
            ')' | ']' | '}' if open.pop() != Some(character) => return false,
            _ => {}
        }
    }
    open.is_empty()
}

/// The identifiers written in `text`.
fn identifiers(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let part = |character: char| character.is_alphanumeric() || character == '_';
    text.split(move |character| !part(character))
        .filter(|word| {
            word.chars()
                .next()
                .is_some_and(|first| first.is_alphabetic() || first == '_')
        })
        .map(move |word| {
            let start = word.as_ptr() as usize - text.as_ptr() as usize;
            start..start + word.len()
        })
}

fn recovered_file<'tree>(item: Visited<'_, 'tree>) -> Option<Node<'tree>> {
    item.parent()
        .filter(|parent| parent.parent().is_none() && parent.syntax_element().is_error())
        .map(Visited::syntax_element)
}
