//! Captured Python call sites and lexical import bindings.

mod errors;
mod guards;
mod initializers;
mod lists;
mod names;
mod operations;
mod return_flow;
mod returns;

pub(super) use names::{NameRows, Names};

use std::sync::OnceLock;

use rift_error::RiftError;
use tree_sitter::Node;

use super::{
    PythonBranch, PythonPosition, PythonResult, StaticBinding, StaticBindingKind, StaticCallee,
    StaticFactsParts, StaticReference, call, field, identifier, kind,
};
use crate::ByteRange;
use crate::extract::{Visited, byte_range};
use crate::{PythonKeyword, PythonName, PythonNodeKind};

/// The decorators that leave an `async` function one.
const COROUTINE_DECORATORS: [PythonName; 8] = [
    PythonName::Abstractmethod,
    PythonName::Abstractproperty,
    PythonName::CachedProperty,
    PythonName::Classmethod,
    PythonName::Overload,
    PythonName::Override,
    PythonName::Property,
    PythonName::Staticmethod,
];

/// Where a target stands in the target of its statement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetPlace {
    /// The statement binds this target alone.
    Whole,
    /// The statement unpacks its value into this target and others.
    Part(PythonPosition),
    /// The target is inside another pattern or beside a starred target.
    Other,
}

/// All whole targets in a chain share the same operations on the right side.
struct AssignmentValue<'tree> {
    node: Option<Node<'tree>>,
    whole: Option<StaticBindingKind>,
}

pub(super) struct EdgePythonKinds {
    identifier: u16,
    none: u16,
    list: u16,
    argument_list: u16,
    keyword_argument: u16,
    call: u16,
    attribute: u16,
    definitions: [u16; 2],
    scopes: [u16; 8],
    patterns: [u16; 5],
    annotation: u16,
    member_type: u16,
    string_content: u16,
    subscript: u16,
    superclasses: u16,
    augmented: u16,
    named: u16,
    decorated: u16,
    decorator: u16,
    imports: [u16; 2],
    aliased: u16,
    parameters: [u16; 2],
    assignment: [u16; 4],
    unsupported: u16,
    global: u16,
    nonlocal: u16,
    name: std::num::NonZeroU16,
    alias: u16,
    module: u16,
    function: u16,
    body: u16,
    object: u16,
    member: u16,
    type_field: u16,
    left: u16,
    right: u16,
    guards: guards::TypeGuards,
    returns: returns::ReturnKinds,
    operations: operations::OperationKinds,
    names: names::NameKinds,
    alternative: u16,
    return_type: u16,
    parameter_list: u16,
    default_value: u16,
    type_parameter_default: u16,
    loops: [u16; 2],
    /// Compound statements and clauses a class body may define methods under.
    conditional: [u16; 6],
    block: u16,
    if_statement: u16,
    try_statement: u16,
    except_clause: u16,
}

pub(super) fn edge_python_kinds() -> &'static EdgePythonKinds {
    static KINDS: OnceLock<EdgePythonKinds> = OnceLock::new();
    KINDS.get_or_init(EdgePythonKinds::new)
}

impl EdgePythonKinds {
    fn new() -> Self {
        let grammar = tree_sitter_python::LANGUAGE.into();
        let id = |name: PythonNodeKind| kind(&grammar, name.as_str());
        let field = |name| field(&grammar, name);
        let definitions = [
            id(PythonNodeKind::FunctionDefinition),
            id(PythonNodeKind::ClassDefinition),
        ];
        EdgePythonKinds {
            identifier: id(PythonNodeKind::Identifier),
            none: id(PythonNodeKind::None),
            list: id(PythonNodeKind::List),
            argument_list: id(PythonNodeKind::ArgumentList),
            keyword_argument: id(PythonNodeKind::KeywordArgument),
            call: id(PythonNodeKind::Call),
            attribute: id(PythonNodeKind::Attribute),
            definitions,
            scopes: [
                id(PythonNodeKind::Module),
                definitions[0],
                definitions[1],
                id(PythonNodeKind::Lambda),
                id(PythonNodeKind::ListComprehension),
                id(PythonNodeKind::DictionaryComprehension),
                id(PythonNodeKind::SetComprehension),
                id(PythonNodeKind::GeneratorExpression),
            ],
            // The first three unpack a value into every target they hold.
            patterns: [
                id(PythonNodeKind::PatternList),
                id(PythonNodeKind::TuplePattern),
                id(PythonNodeKind::ListPattern),
                id(PythonNodeKind::ListSplatPattern),
                id(PythonNodeKind::DictionarySplatPattern),
            ],
            annotation: id(PythonNodeKind::Type),
            member_type: id(PythonNodeKind::MemberType),
            string_content: id(PythonNodeKind::StringContent),
            subscript: id(PythonNodeKind::Subscript),
            superclasses: field("superclasses"),
            augmented: id(PythonNodeKind::AugmentedAssignment),
            named: id(PythonNodeKind::NamedExpression),
            decorated: id(PythonNodeKind::DecoratedDefinition),
            decorator: id(PythonNodeKind::Decorator),
            imports: [
                id(PythonNodeKind::ImportStatement),
                id(PythonNodeKind::ImportFromStatement),
            ],
            aliased: id(PythonNodeKind::AliasedImport),
            parameters: [
                id(PythonNodeKind::Parameters),
                id(PythonNodeKind::LambdaParameters),
            ],
            assignment: [
                id(PythonNodeKind::Assignment),
                id(PythonNodeKind::AugmentedAssignment),
                id(PythonNodeKind::ForStatement),
                id(PythonNodeKind::ForInClause),
            ],
            unsupported: id(PythonNodeKind::WildcardImport),
            global: id(PythonNodeKind::GlobalStatement),
            nonlocal: id(PythonNodeKind::NonlocalStatement),
            name: grammar
                .field_id_for_name("name")
                .unwrap_or_else(|| panic!("the pinned Python grammar must define field name")),
            alias: field("alias"),
            module: field("module_name"),
            function: field("function"),
            body: field("body"),
            object: field("object"),
            member: field("attribute"),
            type_field: field("type"),
            left: field("left"),
            right: field("right"),
            guards: guards::TypeGuards::new(&grammar),
            returns: returns::ReturnKinds::new(&grammar),
            operations: operations::OperationKinds::new(&grammar),
            names: names::NameKinds::new(&grammar),
            if_statement: id(PythonNodeKind::IfStatement),
            try_statement: id(PythonNodeKind::TryStatement),
            except_clause: id(PythonNodeKind::ExceptClause),
            alternative: field("alternative"),
            return_type: field("return_type"),
            parameter_list: field("parameters"),
            default_value: field("value"),
            type_parameter_default: id(PythonNodeKind::TypeParameterDefault),
            loops: [
                id(PythonNodeKind::ForStatement),
                id(PythonNodeKind::WhileStatement),
            ],
            conditional: [
                id(PythonNodeKind::IfStatement),
                id(PythonNodeKind::ElifClause),
                id(PythonNodeKind::ElseClause),
                id(PythonNodeKind::TryStatement),
                id(PythonNodeKind::ExceptClause),
                id(PythonNodeKind::FinallyClause),
            ],
            block: id(PythonNodeKind::Block),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ReferenceContext {
    #[default]
    Value,
    Annotation,
    Call,
}

/// Links on the current path, including across parts of one expression.
#[derive(Clone, Copy, Default)]
struct Enclosing {
    scope: Option<usize>,
    /// Assignment expressions bind outside comprehensions.
    outer: Option<usize>,
    block: Option<usize>,
    container: Option<usize>,
    pattern: Option<usize>,
    reference: ReferenceContext,
    literal: bool,
}

impl EdgePythonKinds {
    pub(super) fn enter(
        &self,
        visited: Visited<'_, '_>,
        depth: usize,
        source: &str,
        names: &mut Names<'_>,
    ) {
        names.path.truncate(depth);
        let mut context = names.path.last().copied().unwrap_or_default();
        if let Some(parent) = visited.parent() {
            let node = parent.syntax_element();
            let id = node.kind_id();
            let at = parent.position();
            let error_root = node.is_error() && parent.parent().is_none();
            if self.scopes.contains(&id) || error_root {
                context.scope = Some(at);
                if self.scopes[..4].contains(&id) || error_root {
                    context.outer = Some(at);
                }
                context.reference = if id == self.definitions[1]
                    && node
                        .child_by_field_id(self.superclasses)
                        .is_some_and(|bases| {
                            bases
                                .byte_range()
                                .contains(&visited.syntax_element().start_byte())
                        }) {
                    ReferenceContext::Annotation
                } else {
                    ReferenceContext::Value
                };
                context.literal = false;
            } else if id == self.call {
                context.reference = ReferenceContext::Call;
                context.literal = false;
            } else if id == self.annotation && context.reference != ReferenceContext::Call {
                context.reference = ReferenceContext::Annotation;
            }
            if id == self.block {
                context.block = Some(at);
            }
            context.literal |= node
                .named_child(0)
                .and_then(|base| source.get(base.byte_range()))
                .and_then(|name| name.strip_suffix(PythonKeyword::Literal.as_str()))
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'));
            context.container = self
                .names
                .containers
                .contains(&id)
                .then(|| context.container.unwrap_or(at));
            context.pattern = self
                .patterns
                .contains(&id)
                .then(|| context.pattern.unwrap_or(at));
        }
        names.path.push(context);
    }

    pub(super) fn record_edge<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'source>,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let id = syntax_element.kind_id();
        let owner = names
            .path
            .last()
            .and_then(|path| path.scope)
            .map(|at| visited.enclosing(at).syntax_element());
        if self.loops.contains(&id) {
            self.edge_loop(syntax_element, facts)?;
        } else if self.scopes[3..].contains(&id) {
            let scope = byte_range(syntax_element)?;
            facts.expression_scopes.push(scope);
            if self.scopes[4..].contains(&id) && !syntax_element.has_error() {
                names.comprehension(scope);
            }
            self.edge_first_iterable(syntax_element, facts)?;
            self.edge_evaluated_outside(syntax_element, facts)?;
        }
        if id == self.call {
            if let Some(callee) = syntax_element.child_by_field_id(self.function) {
                let form = self.edge_callee(callee, facts)?;
                let call = call(syntax_element, callee, form)?;
                self.edge_initializer_keywords(syntax_element, call, source, facts)?;
                facts.calls.push(call);
            }
        } else if id == self.decorator {
            // A decorator written without arguments is called with the decorated definition.
            if let Some(expression) = syntax_element
                .named_children(&mut syntax_element.walk())
                .find(|element| !element.is_extra())
                .filter(|expression| {
                    [self.identifier, self.attribute].contains(&expression.kind_id())
                })
            {
                let form = self.edge_callee(expression, facts)?;
                facts.calls.push(call(expression, expression, form)?);
            }
        } else if self.definitions.contains(&id) {
            if id == self.definitions[1] {
                names.class(byte_range(syntax_element)?);
                self.edge_initializer(visited, source, facts)?;
            }
            self.edge_definition(visited, owner, source, facts)?;
        } else if self.imports.contains(&id) {
            self.edge_import(syntax_element, owner, facts)?;
        } else if self.parameters.contains(&id) {
            self.edge_parameters(visited, source, facts, names)?;
        } else if self.assignment.contains(&id) {
            if let Some(target) = syntax_element.child_by_field_id(self.left) {
                if id != self.assignment[0] || visited.outer().is_none() {
                    self.edge_shadow(target, visited, source, facts, names)?;
                }
                self.edge_direct_local(visited, target, source, names)?;
            }
        } else if id == self.named {
            self.edge_named_expression(visited, source, facts, names)?;
        } else if id == self.names.type_alias {
            self.edge_type_alias(syntax_element, owner, facts)?;
        } else if id == self.type_parameter_default {
            self.edge_type_parameter_default(syntax_element, source, facts, names)?;
        } else if (id == self.global || id == self.nonlocal)
            && let Some(scope) = owner
        {
            if scope.kind_id() != self.scopes[0] && !scope.is_error() {
                let kind = if id == self.global {
                    StaticBindingKind::PythonGlobal
                } else {
                    StaticBindingKind::PythonNonlocal
                };
                let mut cursor = syntax_element.walk();
                for name in syntax_element
                    .named_children(&mut cursor)
                    .filter(|name| name.kind_id() == self.identifier)
                {
                    facts.bindings.push(self.scoped_binding(
                        name,
                        scope,
                        self.scope_range(scope)?.start,
                        kind,
                    )?);
                }
            }
        } else if id == self.unsupported
            && let Some(scope) = owner
        {
            self.edge_star_import(visited, scope, facts)?;
        }
        self.guards.record(visited, source, facts)?;
        self.edge_reference(visited, source, facts, names)?;
        self.edge_pattern_path(visited, facts)?;
        Ok(())
    }

    /// Records what nothing tells the names of, and the module when it is a star import.
    fn edge_star_import(
        &self,
        visited: Visited<'_, '_>,
        scope: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        facts.unsupported_bindings.push(self.scope_range(scope)?);
        let statement = visited.parent();
        let Some(module) = statement
            .and_then(|statement| statement.syntax_element().child_by_field_id(self.module))
        else {
            return Ok(());
        };
        // A star import in a branch may not run, so it counts from its own place on.
        let around = statement.and_then(Visited::parent);
        let around = around.map(Visited::syntax_element);
        let star = visited.syntax_element();
        let available = if around.is_some_and(|around| around.id() == scope.id()) {
            self.scope_range(scope)?.start
        } else {
            byte_range(star)?.end
        };
        let kind = StaticBindingKind::PythonImport {
            module: byte_range(module)?,
            export: None,
        };
        let binding = self.scoped_binding(star, scope, available, kind)?;
        facts.bindings.push(binding);
        Ok(())
    }

    fn edge_type_parameter_default(
        &self,
        parameter: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'_>,
    ) -> Result<(), RiftError> {
        if let Some(value) = parameter.child_by_field_id(self.default_value) {
            // Type parameter defaults are evaluated lazily in an annotation scope.
            facts.unsupported_bindings.push(byte_range(value)?);
            // The upstream expression grammar can admit a leading splat. Only a tuple of
            // type variables has the starred default form.
            if source.as_bytes().get(value.start_byte()) == Some(&b'*')
                && parameter
                    .child(0)
                    .is_none_or(|prefix| !PythonNodeKind::Star.matches(prefix.kind()))
            {
                let defaults = &mut names.rows.invalid_type_parameter_defaults;
                defaults.push(byte_range(value)?);
            }
        }
        Ok(())
    }

    /// The range a scope covers. A module covers its file from the first byte: the syntax root
    /// leaves out the spaces, line ends and byte order mark before the first token.
    fn scope_range(&self, scope: Node<'_>) -> Result<ByteRange, RiftError> {
        let range = byte_range(scope)?;
        Ok(if scope.kind_id() == self.scopes[0] || scope.is_error() {
            ByteRange { start: 0, ..range }
        } else {
            range
        })
    }

    fn scoped_binding(
        &self,
        name: Node<'_>,
        scope: Node<'_>,
        available_from: u64,
        kind: StaticBindingKind,
    ) -> Result<StaticBinding, RiftError> {
        Ok(StaticBinding {
            name: byte_range(name)?,
            scope: self.scope_range(scope)?,
            available_from,
            kind,
        })
    }

    /// A loop, with the iterable and the `else` that run once for it.
    fn edge_loop(
        &self,
        statement: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let range = byte_range(statement)?;
        facts.loops.push(range);
        for field in [self.right, self.alternative] {
            let once = statement.child_by_field_id(field);
            if let Some(once) = once.filter(|once| !once.is_missing()) {
                facts.evaluated_outside.push((range, byte_range(once)?));
            }
        }
        Ok(())
    }

    /// The iterable of a comprehension's first clause, which the enclosing scope evaluates.
    fn edge_first_iterable(
        &self,
        comprehension: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut cursor = comprehension.walk();
        let clause = comprehension
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == self.assignment[3]);
        if let Some(iterable) = clause.and_then(|clause| clause.child_by_field_id(self.right)) {
            facts
                .evaluated_outside
                .push((byte_range(comprehension)?, byte_range(iterable)?));
        }
        Ok(())
    }

    /// The parameters and return annotation of a function or lambda, and the arguments of a
    /// class, which the enclosing scope evaluates.
    fn edge_evaluated_outside(
        &self,
        scope: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let part = |field| scope.child_by_field_id(field).map(byte_range).transpose();
        if let Some(arguments) = part(self.superclasses)? {
            facts
                .evaluated_outside
                .push((byte_range(scope)?, arguments));
        } else if let Some(parameters) = part(self.parameter_list)? {
            let end = part(self.return_type)?.unwrap_or(parameters).end;
            let outside = ByteRange { end, ..parameters };
            facts.evaluated_outside.push((byte_range(scope)?, outside));
        }
        Ok(())
    }

    fn edge_type_parameters(
        &self,
        definition: Node<'_>,
        parameters: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        // The type parameter scope holds the function's annotations and body or the class's
        // arguments and body or the alias's right side. Function argument defaults run in the
        // enclosing scope.
        let scope = ByteRange {
            end: byte_range(definition)?.end,
            ..byte_range(parameters)?
        };
        if let Some(arguments) = definition.child_by_field_id(self.parameter_list) {
            let mut cursor = arguments.walk();
            for value in arguments
                .named_children(&mut cursor)
                .filter_map(|parameter| parameter.child_by_field_id(self.default_value))
            {
                facts.evaluated_outside.push((scope, byte_range(value)?));
            }
        }
        let mut cursor = parameters.walk();
        for parameter in parameters
            .named_children(&mut cursor)
            .filter(|parameter| !parameter.is_extra())
        {
            let mut candidate = if parameter.kind_id() == self.type_parameter_default {
                parameter.child_by_field_id(self.left)
            } else {
                Some(parameter)
            };
            let mut name = None;
            // A declared name sits below `type`, `constrained_type` or `splat_type` wrappers.
            for _ in 0..4 {
                let Some(element) = candidate else {
                    break;
                };
                if element.kind_id() == self.identifier {
                    name = Some(element);
                    break;
                }
                candidate = element.named_child(0);
            }
            if let Some(name) = name {
                facts.bindings.push(StaticBinding {
                    name: byte_range(name)?,
                    scope,
                    available_from: scope.start,
                    kind: StaticBindingKind::Shadow,
                });
            } else {
                facts.unsupported_bindings.push(byte_range(definition)?);
            }
        }
        Ok(())
    }

    fn edge_callee(
        &self,
        callee: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<StaticCallee, RiftError> {
        if callee.kind_id() == self.identifier {
            return Ok(StaticCallee::Direct);
        }
        if callee.kind_id() == self.attribute {
            let receiver = callee.child_by_field_id(self.object);
            let member = callee
                .child_by_field_id(self.member)
                .and_then(|value| identifier(value, self.identifier));
            if let Some((receiver, member)) = receiver.zip(member)
                && ((PythonNodeKind::String.matches(receiver.kind()) && !receiver.has_error())
                    || self.operations.record(receiver, facts)?)
            {
                return Ok(StaticCallee::Member {
                    receiver: byte_range(receiver)?,
                    member: byte_range(member)?,
                });
            }
        }
        Ok(StaticCallee::Unsupported)
    }

    fn edge_definition(
        &self,
        visited: Visited<'_, '_>,
        scope: Option<Node<'_>>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let name = syntax_element.child_by_field_id(self.name.get());
        if let Some((name, scope)) = name.zip(scope) {
            let annotation = syntax_element.child_by_field_id(self.return_type);
            let is_decorated = visited
                .parent()
                .is_some_and(|parent| parent.syntax_element().kind_id() == self.decorated);
            // A decorator can put anything in place of the function.
            if annotation.is_none()
                && !is_decorated
                && syntax_element.kind_id() == self.definitions[0]
            {
                let is_method = scope.kind_id() == self.definitions[1];
                self.returns
                    .record(syntax_element, name, is_method, source, facts)?;
            }
            let kind = match annotation {
                Some(annotation) if syntax_element.kind_id() == self.definitions[0] => {
                    StaticBindingKind::PythonFunction {
                        annotation: byte_range(annotation)?,
                        decorator: self
                            .edge_function_decorator(visited)
                            .map(byte_range)
                            .transpose()?,
                        result: self.edge_function_result(visited, source),
                    }
                }
                _ => StaticBindingKind::Local,
            };
            facts.bindings.push(self.scoped_binding(
                name,
                scope,
                self.scope_range(scope)?.start,
                kind,
            )?);
        }
        if let Some(parameters) = syntax_element.child_by_field_name("type_parameters") {
            self.edge_type_parameters(syntax_element, parameters, facts)?;
        }
        self.edge_evaluated_outside(syntax_element, facts)
    }

    fn edge_function_result(&self, visited: Visited<'_, '_>, source: &str) -> PythonResult {
        if !self.returns.is_coroutine(visited.syntax_element()) {
            return PythonResult::Value;
        }
        let decorated = visited.parent().map(Visited::syntax_element);
        let Some(decorated) = decorated.filter(|around| around.kind_id() == self.decorated) else {
            return PythonResult::Coroutine;
        };
        let mut cursor = decorated.walk();
        let mut decorators = decorated
            .named_children(&mut cursor)
            .filter(|element| element.kind_id() == self.decorator);
        let is_kept = decorators.all(|decorator| {
            let written = decorator.named_child(0);
            let written = written.and_then(|written| source.get(written.byte_range()));
            let name = written.and_then(|written| written.rsplit('.').next());
            let name = name.and_then(PythonName::parse);
            name.is_some_and(|name| COROUTINE_DECORATORS.contains(&name))
        });
        if is_kept {
            PythonResult::Coroutine
        } else {
            PythonResult::Unknown
        }
    }

    fn edge_function_decorator<'tree>(&self, visited: Visited<'_, 'tree>) -> Option<Node<'tree>> {
        let decorated = visited.parent()?.syntax_element();
        if decorated.kind_id() != self.decorated {
            return None;
        }
        let mut cursor = decorated.walk();
        let mut decorators = decorated
            .named_children(&mut cursor)
            .filter(|element| element.kind_id() == self.decorator);
        let expression = decorators.next()?.named_child(0)?;
        let is_named = [self.identifier, self.attribute].contains(&expression.kind_id());
        (decorators.next().is_none() && is_named).then_some(expression)
    }

    fn edge_import(
        &self,
        syntax_element: Node<'_>,
        scope: Option<Node<'_>>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(scope) = scope else {
            return Ok(());
        };
        let module = syntax_element.child_by_field_id(self.module);
        let mut cursor = syntax_element.walk();
        for imported in syntax_element.children_by_field_id(self.name, &mut cursor) {
            let (name, alias) = if imported.kind_id() == self.aliased {
                (
                    imported.child_by_field_id(self.name.get()),
                    imported.child_by_field_id(self.alias),
                )
            } else {
                (Some(imported), None)
            };
            let Some(name) = name else {
                continue;
            };
            let local = alias.or_else(|| name.named_child(0)).unwrap_or(name);
            let (module, export) = match module {
                Some(module) => (module, Some(byte_range(name)?)),
                None => (name, None),
            };
            let kind = if export.is_none() && alias.is_none() && name.named_child_count() > 1 {
                StaticBindingKind::PythonModule {
                    module: byte_range(module)?,
                }
            } else {
                StaticBindingKind::PythonImport {
                    module: byte_range(module)?,
                    export,
                }
            };
            facts.bindings.push(self.scoped_binding(
                local,
                scope,
                self.scope_range(scope)?.start,
                kind,
            )?);
        }
        Ok(())
    }

    fn edge_parameters<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'source>,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        let Some(scope) = visited.parent().map(Visited::syntax_element) else {
            return Ok(());
        };
        let class_name = self.edge_receiver_class(visited, source);
        let mut cursor = syntax_element.walk();
        let mut first = true;
        for parameter in syntax_element.named_children(&mut cursor) {
            if parameter.is_extra() {
                continue;
            }
            let name = if parameter.kind_id() == self.identifier {
                Some(parameter)
            } else {
                parameter
                    .child_by_field_id(self.name.get())
                    .or_else(|| parameter.named_child(0))
            };
            // An annotated `*args` or `**kwargs` holds its name under the splat, and its
            // annotation states each element.
            let splat = name.filter(|name| self.patterns[3..].contains(&name.kind_id()));
            let name = splat.map_or(name, |splat| splat.named_child(0));
            let collects = splat.is_some() || self.patterns.contains(&parameter.kind_id());
            if let Some(name) = name.filter(|name| name.kind_id() == self.identifier) {
                let annotated = parameter
                    .child_by_field_id(self.type_field)
                    .filter(|_| !collects)
                    .map(byte_range)
                    .transpose()?;
                let receiver = class_name.filter(|_| first && !collects);
                if scope.kind_id() == self.definitions[0]
                    && crate::python::parameter_name(parameter) == Some(name)
                {
                    let scope_range = self.scope_range(scope)?;
                    let name = byte_range(name)?;
                    if receiver.is_some() {
                        names.receiver_binding(scope_range, name);
                    } else {
                        let kind = if collects {
                            names::DirectBindingKind::VariadicParameter
                        } else {
                            names::DirectBindingKind::Parameter
                        };
                        names.direct_binding(source, name, scope_range, scope_range.start, kind);
                    }
                }
                if scope.kind_id() == self.scopes[3]
                    && !scope.has_error()
                    && crate::python::parameter_name(parameter) == Some(name)
                    && let Some(body) = scope.child_by_field_id(self.body)
                {
                    names.body_binding(
                        source,
                        byte_range(name)?,
                        self.scope_range(scope)?,
                        byte_range(body)?,
                        names::BodyBindingKind::Local,
                    );
                }
                facts.bindings.push(self.scoped_binding(
                    name,
                    scope,
                    self.scope_range(scope)?.start,
                    match receiver {
                        Some(class_name) => StaticBindingKind::PythonReceiver {
                            class_name: byte_range(class_name)?,
                        },
                        None => annotated.map_or(StaticBindingKind::Shadow, |annotation| {
                            StaticBindingKind::PythonAnnotation { annotation }
                        }),
                    },
                )?);
            }
            first = false;
        }
        Ok(())
    }

    fn edge_receiver_class<'tree>(
        &self,
        visited: Visited<'_, 'tree>,
        source: &str,
    ) -> Option<Node<'tree>> {
        let function = visited.parent()?;
        if function.syntax_element().kind_id() != self.definitions[0] {
            return None;
        }
        let mut parent = function.parent()?;
        if parent.syntax_element().kind_id() == self.decorated {
            let element = parent.syntax_element();
            let mut cursor = element.walk();
            for decorator in element
                .named_children(&mut cursor)
                .filter(|item| item.kind_id() == self.decorator)
            {
                let expression = decorator.named_child(0)?;
                if source
                    .get(expression.byte_range())?
                    .rsplit('.')
                    .next()
                    .is_some_and(|text| PythonName::Staticmethod.matches(text))
                {
                    return None;
                }
            }
            parent = parent.parent()?;
        }
        // A method defined under `if`, `try` and their clauses still belongs to the class body.
        let mut owner = parent.parent()?;
        while self.conditional.contains(&owner.syntax_element().kind_id()) {
            owner = owner.parent()?;
            if owner.syntax_element().kind_id() == self.block {
                owner = owner.parent()?;
            }
        }
        let class = owner.syntax_element();
        (class.kind_id() == self.definitions[1])
            .then(|| class.child_by_field_id(self.name.get()))
            .flatten()
    }

    fn edge_reference<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'source>,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let id = element.kind_id();
        if ![
            self.identifier,
            self.attribute,
            self.member_type,
            self.string_content,
        ]
        .contains(&id)
        {
            return Ok(());
        }
        let parent = visited.parent().map(Visited::syntax_element);
        let in_path = id == self.identifier
            && parent.is_some_and(|parent| parent.kind_id() == self.attribute);
        if parent.is_some_and(|parent| {
            parent.kind_id() == self.member_type
                || self.is_defaulted_type_parameter_name(parent, element)
                || (in_path
                    && parent
                        .child_by_field_id(self.member)
                        .is_some_and(|member| member.id() == element.id()))
        }) || visited
            .parent()
            .and_then(Visited::parent)
            .is_some_and(|parent| parent.syntax_element().kind_id() == self.member_type)
        {
            return Ok(());
        }
        let context = names.path.last().expect("entered reference");
        if id == self.string_content && context.literal {
            return Ok(());
        }
        let range = byte_range(element)?;
        if context.reference == ReferenceContext::Annotation {
            if !in_path {
                facts.references.push(StaticReference {
                    target: range,
                    role: self.annotation_role(parent),
                });
            }
        } else if id == self.identifier {
            self.edge_name(visited, source, facts, names)?;
        } else if id == self.attribute {
            self.edge_member_access(visited, context.pattern, facts)?;
        }
        Ok(())
    }

    /// Records the read and the write of one member access.
    fn edge_member_access(
        &self,
        visited: Visited<'_, '_>,
        pattern: Option<usize>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        use rift_core::ReferenceRole;
        let range = byte_range(visited.syntax_element())?;
        let target = pattern.map_or(visited, |at| visited.enclosing(at));
        let target_element = target.syntax_element();
        let assignment = target
            .parent()
            .map(Visited::syntax_element)
            .filter(|parent| self.assignment.contains(&parent.kind_id()));
        let target = assignment.and_then(|parent| parent.child_by_field_id(self.left));
        let written = target.is_some_and(|target| target.id() == target_element.id());
        if written
            && assignment.is_some_and(|parent| {
                parent.kind_id() == self.assignment[0]
                    && parent.child_by_field_id(self.right).is_none()
            })
        {
            return Ok(());
        }
        if !written || assignment.is_some_and(|parent| parent.kind_id() == self.augmented) {
            facts.references.push(StaticReference {
                target: range,
                role: ReferenceRole::Read,
            });
        }
        if written {
            facts.references.push(StaticReference {
                target: range,
                role: ReferenceRole::Write,
            });
        }
        Ok(())
    }

    fn is_defaulted_type_parameter_name(&self, parent: Node<'_>, name: Node<'_>) -> bool {
        parent.kind_id() == self.type_parameter_default
            && parent
                .child_by_field_id(self.left)
                .is_some_and(|binding| binding.id() == name.id())
    }

    /// The role of one name of a written type: `a` and `a.b` of `a.b.C` are read to reach
    /// the type that `C` names.
    fn annotation_role(&self, parent: Option<Node<'_>>) -> rift_core::ReferenceRole {
        if parent.is_some_and(|parent| parent.kind_id() == self.attribute) {
            rift_core::ReferenceRole::Read
        } else {
            rift_core::ReferenceRole::Type
        }
    }

    fn edge_named_expression<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'source>,
    ) -> Result<(), RiftError> {
        let expression = visited.syntax_element();
        if let Some(name) = expression.child_by_field_id(self.name.get()) {
            self.edge_shadow(name, visited, source, facts, names)?;
            if let Some(owner) = crate::python::direct_assignment_expression_owner(expression) {
                names.assignment_expression(
                    source,
                    byte_range(name)?,
                    self.scope_range(owner)?,
                    byte_range(expression)?.end,
                );
            }
        }
        Ok(())
    }

    /// Python writes the targets of a chain in order, all from the final right side.
    /// Keep their span separate from the value, which runs before any target.
    fn edge_targets<'tree>(
        &self,
        statement: Node<'tree>,
        target: Node<'tree>,
        pending: &mut Vec<(Node<'tree>, TargetPlace)>,
        facts: &mut StaticFactsParts,
    ) -> Result<Option<Node<'tree>>, RiftError> {
        pending.push((target, TargetPlace::Whole));
        if statement.kind_id() != self.assignment[0] {
            return Ok(None);
        }
        let mut last = target;
        let mut value = statement.child_by_field_id(self.right);
        while let Some(next) = value.filter(|value| value.kind_id() == self.assignment[0]) {
            if let Some(left) = next.child_by_field_id(self.left) {
                last = left;
                pending.push((left, TargetPlace::Whole));
            }
            value = next.child_by_field_id(self.right);
        }
        if last != target || self.patterns.contains(&target.kind_id()) {
            facts.assignments.push(ByteRange {
                start: byte_range(target)?.start,
                end: byte_range(last)?.end,
            });
        }
        pending.reverse();
        Ok(value)
    }

    fn edge_shadow<'source, 'tree>(
        &self,
        target: Node<'tree>,
        visited: Visited<'_, 'tree>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        names: &mut Names<'source>,
    ) -> Result<(), RiftError> {
        let context = names.path.last().expect("entered assignment");
        let owner = if visited.syntax_element().kind_id() == self.named {
            context.outer
        } else {
            context.scope
        };
        let Some(scope) = owner.map(|at| visited.enclosing(at).syntax_element()) else {
            return Ok(());
        };
        let statement = visited.syntax_element();
        let loop_body = (statement.kind_id() == self.assignment[2]
            && !statement.has_error()
            && scope.kind_id() == self.definitions[0])
            .then(|| statement.child_by_field_id(self.body))
            .flatten()
            .filter(|body| !body.is_missing())
            .map(byte_range)
            .transpose()?;
        let mut pending = Vec::new();
        let mut value = AssignmentValue {
            node: self.edge_targets(statement, target, &mut pending, facts)?,
            whole: None,
        };
        while let Some((target, place)) = pending.pop() {
            if target.kind_id() == self.identifier {
                if let Some(body) = loop_body {
                    names.body_binding(
                        source,
                        byte_range(target)?,
                        self.scope_range(scope)?,
                        body,
                        names::BodyBindingKind::Local,
                    );
                }
                let kind = self.edge_assignment_kind(visited, target, place, facts, &mut value)?;
                let available = self.edge_available(statement, scope, place, kind, value.node)?;
                facts
                    .bindings
                    .push(self.scoped_binding(target, scope, available, kind)?);
            } else if target.kind_id() == self.attribute {
                facts.assignments.push(byte_range(target)?);
                if let Some((receiver, member)) = target
                    .child_by_field_id(self.object)
                    .zip(target.child_by_field_id(self.member))
                {
                    facts.bindings.push(self.scoped_binding(
                        member,
                        scope,
                        byte_range(visited.syntax_element())?.end,
                        StaticBindingKind::PythonMemberWrite {
                            receiver: byte_range(receiver)?,
                        },
                    )?);
                }
                let kind = self.edge_assignment_kind(visited, target, place, facts, &mut value)?;
                if kind != StaticBindingKind::Shadow {
                    facts.bindings.push(self.scoped_binding(
                        target,
                        scope,
                        self.scope_range(scope)?.start,
                        kind,
                    )?);
                }
            } else if target.kind_id() == self.subscript
                && scope.kind_id() == self.definitions[1]
                && let Some(call) = target.child_by_field_name("value")
                && call.kind_id() == self.call
                && call
                    .child_by_field_id(self.function)
                    .and_then(|name| source.get(name.byte_range()))
                    .is_some_and(|name| crate::PythonBuiltin::Locals.matches(name))
            {
                if let Some(key) = target.child_by_field_name("subscript")
                    && let Some(name) = key.named_child(1)
                    && name.kind_id() == self.string_content
                    && key.named_child_count() == 3
                {
                    facts.bindings.push(self.scoped_binding(
                        name,
                        scope,
                        byte_range(statement)?.end,
                        StaticBindingKind::Shadow,
                    )?);
                } else {
                    facts.unsupported_bindings.push(self.scope_range(scope)?);
                }
            } else if self.patterns.contains(&target.kind_id()) {
                self.edge_pattern_targets(target, place, &mut pending);
            }
        }
        Ok(())
    }

    /// The position from which on a name of `scope` holds what `statement` gives it.
    fn edge_available(
        &self,
        statement: Node<'_>,
        scope: Node<'_>,
        place: TargetPlace,
        kind: StaticBindingKind,
        value: Option<Node<'_>>,
    ) -> Result<u64, RiftError> {
        let is_plain = place == TargetPlace::Whole
            && value.is_some_and(|value| self.operations.is_plain(value));
        let is_function = [self.scopes[1], self.scopes[3]].contains(&scope.kind_id());
        Ok(match kind {
            // Even when the new value is unknown, Python reads the right side before
            // rebinding the name. A loop target takes effect inside the loop instead.
            StaticBindingKind::Shadow
                if statement.kind_id() == self.named
                    || self.assignment[..2].contains(&statement.kind_id()) =>
            {
                byte_range(statement)?.end
            }
            StaticBindingKind::PythonUnpacked { .. }
            | StaticBindingKind::PythonEmptyList
            | StaticBindingKind::PythonNone { .. } => byte_range(statement)?.end,
            // A name of a module or a class can be read above its statement: by a function
            // that runs later, or in an annotation.
            StaticBindingKind::PythonInstance { .. } | StaticBindingKind::PythonAlias { .. }
                if is_plain || is_function =>
            {
                byte_range(statement)?.end
            }
            // The loop body reads each element after the iterated value. A comprehension
            // writes its result before the value.
            StaticBindingKind::PythonElement { iterable, .. }
                if statement.kind_id() == self.assignment[2] =>
            {
                iterable.end
            }
            _ => self.scope_range(scope)?.start,
        })
    }

    /// Queues the targets one pattern holds, with the part of the value each takes.
    fn edge_pattern_targets<'tree>(
        &self,
        pattern: Node<'tree>,
        place: TargetPlace,
        pending: &mut Vec<(Node<'tree>, TargetPlace)>,
    ) {
        let mut cursor = pattern.walk();
        let targets = pattern
            .named_children(&mut cursor)
            .filter(|target| !target.is_extra())
            .collect::<Vec<_>>();
        let unpacks = place == TargetPlace::Whole
            && self.patterns[..3].contains(&pattern.kind_id())
            && !targets
                .iter()
                .any(|target| self.patterns[3..].contains(&target.kind_id()));
        let count = u32::try_from(targets.len()).ok().filter(|_| unpacks);
        for (index, target) in (0_u32..).zip(targets) {
            let place = count.map_or(TargetPlace::Other, |count| {
                TargetPlace::Part(PythonPosition { index, count })
            });
            pending.push((target, place));
        }
    }

    fn edge_assignment_kind(
        &self,
        visited: Visited<'_, '_>,
        target: Node<'_>,
        place: TargetPlace,
        facts: &mut StaticFactsParts,
        assigned: &mut AssignmentValue<'_>,
    ) -> Result<StaticBindingKind, RiftError> {
        let assignment = visited.syntax_element();
        let position = match place {
            TargetPlace::Whole => None,
            TargetPlace::Part(position) => Some(position),
            TargetPlace::Other => return Ok(StaticBindingKind::Shadow),
        };
        if self.assignment[2..].contains(&assignment.kind_id()) {
            return match assignment.child_by_field_id(self.right) {
                Some(iterable) if target.kind_id() == self.identifier => {
                    self.operations.record(iterable, facts)?;
                    Ok(StaticBindingKind::PythonElement {
                        iterable: byte_range(iterable)?,
                        position,
                    })
                }
                _ => Ok(StaticBindingKind::Shadow),
            };
        }
        if assignment.kind_id() == self.named
            && let Some(value) = assignment.child_by_field_id(self.default_value)
        {
            return self.edge_value_kind(value, facts);
        }
        if assignment.kind_id() != self.assignment[0] {
            return Ok(StaticBindingKind::Shadow);
        }
        if let Some(position) = position {
            return match assigned.node {
                Some(value) if self.operations.is_display(value) => {
                    match self.operations.displayed(value, position) {
                        Some(part) => self.edge_value_kind(part, facts),
                        None => Ok(StaticBindingKind::Shadow),
                    }
                }
                Some(value) if self.operations.record(value, facts)? => {
                    Ok(StaticBindingKind::PythonUnpacked {
                        value: byte_range(value)?,
                        position,
                    })
                }
                _ => Ok(StaticBindingKind::Shadow),
            };
        }
        if let Some(annotation) = assignment.child_by_field_id(self.type_field) {
            return Ok(StaticBindingKind::PythonAnnotation {
                annotation: byte_range(annotation)?,
            });
        }
        if let Some(kind) = assigned.whole {
            return Ok(kind);
        }
        let kind = match assigned.node {
            Some(value) if value.kind_id() == self.none && !value.is_missing() => {
                StaticBindingKind::PythonNone {
                    branch: self.edge_branch(visited)?,
                }
            }
            // Only a list with one owner can be tracked through its appends.
            Some(value)
                if target.kind_id() == self.identifier
                    && value.kind_id() == self.list
                    && value.named_child_count() == 0
                    && !value.has_error()
                    && assignment.child_by_field_id(self.right) == Some(value) =>
            {
                StaticBindingKind::PythonEmptyList
            }
            Some(value) => self.edge_value_kind(value, facts)?,
            None => StaticBindingKind::Shadow,
        };
        assigned.whole = Some(kind);
        Ok(kind)
    }

    /// What a name holds that `value` is assigned to.
    fn edge_value_kind(
        &self,
        value: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<StaticBindingKind, RiftError> {
        if value.kind_id() == self.call {
            let constructor = value
                .child_by_field_id(self.function)
                .filter(|callee| [self.identifier, self.attribute].contains(&callee.kind_id()));
            return match constructor {
                Some(constructor) => Ok(StaticBindingKind::PythonInstance {
                    constructor: byte_range(constructor)?,
                }),
                None => Ok(StaticBindingKind::Shadow),
            };
        }
        if self.operations.record(value, facts)? {
            return Ok(StaticBindingKind::PythonAlias {
                value: byte_range(value)?,
            });
        }
        Ok(StaticBindingKind::Shadow)
    }
}

impl EdgePythonKinds {
    /// The branch of an `if` or the `except` of a `try` that `visited` stands in, in the same
    /// scope.
    fn edge_branch(&self, visited: Visited<'_, '_>) -> Result<Option<PythonBranch>, RiftError> {
        let mut clause = visited;
        // Each step ascends within the admitted tree.
        while let Some(statement) = clause.parent() {
            let (around, part) = (statement.syntax_element(), clause.syntax_element());
            let kind = around.kind_id();
            if self.scopes.contains(&kind) {
                break;
            }
            let is_except = kind == self.try_statement && part.kind_id() == self.except_clause;
            if kind == self.if_statement || is_except {
                return Ok(Some(PythonBranch {
                    statement: byte_range(around)?,
                    clause: byte_range(part)?,
                }));
            }
            clause = statement;
        }
        Ok(None)
    }
}
