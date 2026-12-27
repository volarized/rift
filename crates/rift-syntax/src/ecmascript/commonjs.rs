use super::{
    DEFAULT_EXPORT_NAME, EcmaScriptGrammarField, EcmaScriptKinds, EcmaScriptSymbolKind,
    ExportTarget, named_children,
};
use crate::EcmaScriptToken;
use crate::EcmaScriptWellKnownName;
use crate::{
    ByteRange, StaticCommonJsExport, SyntaxExportBinding, SyntaxExportKind, SyntaxLimits,
    SyntaxSource, extract,
};
use crate::{EcmaScriptKeyword, EcmaScriptNodeKind};
use rift_error::{RiftError, errors};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

/// Checks the exact direct statements of a superseded `CommonJS` placeholder.
pub(crate) fn commonjs_class_export_initializations(
    source: &str,
    limits: SyntaxLimits,
    initializations: &BTreeMap<ByteRange, ByteRange>,
) -> BTreeSet<ByteRange> {
    if initializations.is_empty()
        || initializations.len() > limits.syntax_elements_max()
        || source.len() > limits.source_bytes_max()
    {
        return BTreeSet::new();
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&crate::javascript::javascript_grammar())
        .is_err()
    {
        return BTreeSet::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return BTreeSet::new();
    };
    let root = tree.root_node();
    if root.has_error() || !checked_placeholder_wrapper(root, source, limits) {
        return BTreeSet::new();
    }
    initializations
        .iter()
        .filter_map(|(&later, &earlier)| {
            let earlier = exact_named_node(root, earlier, EcmaScriptNodeKind::MemberExpression)?;
            let first = earlier.parent()?;
            if first.child_by_field_name("left") != Some(earlier) {
                return None;
            }
            let last = exact_named_node(root, later, EcmaScriptNodeKind::AssignmentExpression)?;
            let last_key = last.child_by_field_name("left")?;
            let first_key = named_placeholder_member(earlier, source)?;
            (first_key == named_placeholder_member(last_key, source)?
                && first.end_byte() <= last.start_byte()
                && pure_placeholder_statement(first, root, source)
                && direct_expression_statement(last, root)
                && last.child_by_field_name("right")?.kind()
                    == EcmaScriptNodeKind::Identifier.as_str())
            .then_some(later)
        })
        .collect()
}

fn exact_named_node(
    root: Node<'_>,
    range: ByteRange,
    kind: EcmaScriptNodeKind,
) -> Option<Node<'_>> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    let node = root.named_descendant_for_byte_range(start, end)?;
    (kind.matches(node.kind()) && node.start_byte() == start && node.end_byte() == end)
        .then_some(node)
}

impl EcmaScriptKinds {
    /// Whether `literal` is the object literal written as the whole right side of
    /// `assignment`, checked on a fresh parse of `source` with the JavaScript grammar.
    ///
    /// The parse writes this literal only for JavaScript, so a file outside JavaScript is
    /// refused before this check. A source past the byte bound or a parse with errors is
    /// refused.
    pub(crate) fn checked_commonjs_literal(
        source: &str,
        limits: SyntaxLimits,
        assignment: ByteRange,
        literal: ByteRange,
    ) -> bool {
        if source.len() > limits.source_bytes_max() {
            return false;
        }
        let language = crate::javascript::javascript_grammar();
        let kinds = crate::javascript::javascript_kinds();
        let mut parser = tree_sitter::Parser::new();
        if parser.set_language(&language).is_err() {
            return false;
        }
        let Some(tree) = parser.parse(source, None) else {
            return false;
        };
        let root = tree.root_node();
        !root.has_error()
            && exact_named_node(root, assignment, EcmaScriptNodeKind::AssignmentExpression)
                .and_then(|assignment| kinds.child(assignment, EcmaScriptGrammarField::Right))
                .is_some_and(|value| {
                    value.kind_id() == kinds.object_literal
                        && u64::try_from(value.start_byte())
                            .is_ok_and(|start| start == literal.start)
                        && u64::try_from(value.end_byte()).is_ok_and(|end| end == literal.end)
                })
    }
}

fn named_placeholder_member<'source>(node: Node<'_>, source: &'source str) -> Option<&'source str> {
    let receiver = node.child_by_field_name("object")?;
    let property = node.child_by_field_name("property")?;
    (node.kind() == EcmaScriptNodeKind::MemberExpression.as_str()
        && receiver.kind() == EcmaScriptNodeKind::Identifier.as_str()
        && text(source, receiver) == EcmaScriptWellKnownName::Exports.as_str()
        && property.kind() == EcmaScriptNodeKind::PropertyIdentifier.as_str()
        && !matches!(
            EcmaScriptWellKnownName::parse(text(source, property)),
            Some(EcmaScriptWellKnownName::Proto | EcmaScriptWellKnownName::EsModule)
        ))
    .then(|| text(source, property))
}

/// The full assignment chain writes only named exports and ends in literal undefined.
fn pure_placeholder_statement(mut node: Node<'_>, root: Node<'_>, source: &str) -> bool {
    while let Some(parent) = node
        .parent()
        .filter(|node| node.kind() == EcmaScriptNodeKind::AssignmentExpression.as_str())
    {
        if parent.child_by_field_name("right") != Some(node) {
            return false;
        }
        node = parent;
    }
    if !direct_expression_statement(node, root) {
        return false;
    }
    while node.kind() == EcmaScriptNodeKind::AssignmentExpression.as_str() {
        if node
            .child_by_field_name("left")
            .and_then(|left| named_placeholder_member(left, source))
            .is_none()
        {
            return false;
        }
        let Some(value) = node.child_by_field_name("right") else {
            return false;
        };
        node = value;
    }
    node.kind() == EcmaScriptNodeKind::UnaryExpression.as_str()
        && text(source, node) == EcmaScriptToken::VoidZero.as_str()
}

fn direct_expression_statement(node: Node<'_>, root: Node<'_>) -> bool {
    node.parent().is_some_and(|statement| {
        statement.kind() == EcmaScriptNodeKind::ExpressionStatement.as_str()
            && statement.parent() == Some(root)
    })
}

/// The exported object stays with known writes and an optional compiler marker.
fn checked_placeholder_wrapper(root: Node<'_>, source: &str, limits: SyntaxLimits) -> bool {
    let kinds = crate::javascript::javascript_kinds();
    let mut pending = vec![(root, 0_usize)];
    let mut cursor = root.walk();
    let mut visited = 0_usize;
    while let Some((node, depth)) = pending.pop() {
        visited += 1;
        if depth > limits.syntax_depth_max()
            || visited
                .saturating_add(pending.len())
                .saturating_add(node.named_child_count())
                > limits.syntax_elements_max()
        {
            return false;
        }
        if node.kind_id() == kinds.identifier
            || node.kind_id() == kinds.shorthand_property_identifier
            || node.kind_id() == kinds.shorthand_property_identifier_pattern
        {
            let name = text(source, node);
            if name.contains('\\')
                || (EcmaScriptWellKnownName::Module.matches(name)
                    || EcmaScriptWellKnownName::Eval.matches(name))
                || (name == EcmaScriptWellKnownName::Exports.as_str()
                    && !placeholder_exports_use(node, root, source))
                || (name == EcmaScriptWellKnownName::Object.as_str()
                    && !placeholder_marker_receiver(node, root, source))
            {
                return false;
            }
        }
        extract::push_named_children(&mut pending, &mut cursor, node, |child| (child, depth + 1));
    }
    true
}

fn placeholder_exports_use(node: Node<'_>, root: Node<'_>, source: &str) -> bool {
    node.parent().is_some_and(|parent| {
        (parent.child_by_field_name("object") == Some(node)
            && named_placeholder_member(parent, source).is_some()
            && parent.parent().is_some_and(|assignment| {
                assignment.kind() == EcmaScriptNodeKind::AssignmentExpression.as_str()
                    && assignment.child_by_field_name("left") == Some(parent)
            }))
            || (parent.kind() == EcmaScriptNodeKind::Arguments.as_str()
                && parent
                    .parent()
                    .is_some_and(|call| placeholder_marker(call, root, source)))
    })
}

fn placeholder_marker_receiver(node: Node<'_>, root: Node<'_>, source: &str) -> bool {
    node.parent().is_some_and(|member| {
        member.child_by_field_name("object") == Some(node)
            && member.parent().is_some_and(|call| {
                call.child_by_field_name("function") == Some(member)
                    && placeholder_marker(call, root, source)
            })
    })
}

/// The boolean module marker gives another named property a value without moving the object.
fn placeholder_marker(call: Node<'_>, root: Node<'_>, source: &str) -> bool {
    if call.kind() != EcmaScriptNodeKind::CallExpression.as_str()
        || !direct_expression_statement(call, root)
        || call.child_by_field_name("function").is_none_or(|function| {
            text(source, function) != EcmaScriptWellKnownName::ObjectDefineProperty.as_str()
        })
    {
        return false;
    }
    let args = call_arguments(call);
    let [receiver, property, descriptor] = args.as_slice() else {
        return false;
    };
    text(source, *receiver) == EcmaScriptWellKnownName::Exports.as_str()
        && matches!(
            EcmaScriptWellKnownName::parse(text(source, *property)),
            Some(
                EcmaScriptWellKnownName::QuotedEsModule
                    | EcmaScriptWellKnownName::SingleQuotedEsModule
            )
        )
        && descriptor.kind() == EcmaScriptNodeKind::Object.as_str()
        && descriptor.named_child_count() == 1
        && descriptor.named_child(0).is_some_and(|pair| {
            pair.kind() == EcmaScriptNodeKind::Pair.as_str()
                && pair
                    .child_by_field_name("key")
                    .is_some_and(|key| EcmaScriptWellKnownName::Value.matches(text(source, key)))
                && pair
                    .child_by_field_name("value")
                    .is_some_and(|value| value.kind() == EcmaScriptKeyword::True.as_str())
        })
}

/// What the module body assigns to its exports, beside the recorded bindings.
#[derive(Default)]
pub(super) struct CommonJsExports<'tree> {
    pub(super) closed_export: Option<StaticCommonJsExport>,
    /// A single root wrapper assignment with a written callable expression.
    pub(super) expression_export: bool,
    /// Assignments that declare their own export at module scope.
    pub(super) declared: Vec<Node<'tree>>,
    /// Identifiers an export names, whose declarations the module exports.
    pub(super) named: Vec<Node<'tree>>,
    /// Object literals a module value or an export holds: their members are exported.
    pub(super) objects: Vec<Node<'tree>>,
    /// Assignments that declare a value under a name a module-scope declaration takes.
    pub(super) shadowing: Vec<Node<'tree>>,
}

/// What the writes of a module body decide about its statements, in the order of the source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CommonJsState {
    bindings: Vec<SyntaxExportBinding>,
    /// Places of [`CommonJsExports::declared`], `objects` and `shadowing`.
    declared: Vec<ByteRange>,
    objects: Vec<ByteRange>,
    shadowing: Vec<ByteRange>,
}

impl CommonJsState {
    /// Whether the statements `place` keeps have the same state here and in `old`.
    pub(super) fn agrees(&self, old: &Self, place: extract::Place) -> bool {
        place.agrees(&old.bindings, &self.bindings, |binding| binding.range)
            && [
                (&old.declared, &self.declared),
                (&old.objects, &self.objects),
                (&old.shadowing, &self.shadowing),
            ]
            .iter()
            .all(|(old, new)| place.agrees(old, new, |range| *range))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        let places = [&self.declared, &self.objects, &self.shadowing];
        std::mem::size_of_val(self.bindings.as_slice())
            + places
                .iter()
                .map(|places| std::mem::size_of_val(places.as_slice()))
                .sum::<usize>()
    }
}

impl CommonJsExports<'_> {
    /// The state behind these exports and the recorded `bindings`, by value.
    pub(super) fn state(
        &self,
        bindings: &BTreeMap<usize, SyntaxExportBinding>,
    ) -> Result<CommonJsState, RiftError> {
        let places = |nodes: &[Node<'_>]| {
            nodes
                .iter()
                .map(|node| extract::byte_range(*node))
                .collect::<Result<Vec<_>, _>>()
        };
        let mut bindings = bindings.values().cloned().collect::<Vec<_>>();
        bindings.sort_unstable_by_key(|binding| {
            (
                binding.range,
                binding.local,
                binding.exported,
                binding.source,
            )
        });
        Ok(CommonJsState {
            bindings,
            declared: places(&self.declared)?,
            objects: places(&self.objects)?,
            shadowing: places(&self.shadowing)?,
        })
    }
}

/// Whether a text without a syntax error can write a `CommonJS` export: each form spells
/// `exports` or a helper named `__export` or `__exportStar`.
pub(super) fn names_exports(text: &str) -> bool {
    [
        EcmaScriptWellKnownName::Exports,
        EcmaScriptWellKnownName::Export,
    ]
    .iter()
    .any(|name| text.contains(name.as_str()))
}

/// Records what the `CommonJS` writes of the source export.
///
/// A source that names no export is not walked here. The walk that extracts its rows holds it
/// to the same bounds.
pub(super) fn record<'tree>(
    root: Node<'tree>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    kinds: &EcmaScriptKinds,
    allow_literal: bool,
    bindings: &mut BTreeMap<usize, SyntaxExportBinding>,
) -> Result<CommonJsExports<'tree>, RiftError> {
    if !root.has_error() && !names_exports(source.text) {
        return Ok(CommonJsExports::default());
    }
    record_writes(root, source, limits, kinds, allow_literal, bindings)
}

/// Records the exports from a walk of the whole tree.
pub(super) fn record_writes<'tree>(
    root: Node<'tree>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    kinds: &EcmaScriptKinds,
    allow_literal: bool,
    bindings: &mut BTreeMap<usize, SyntaxExportBinding>,
) -> Result<CommonJsExports<'tree>, RiftError> {
    let mut captured = capture_assignments(root, source, limits, kinds)?;
    let synchronized = captured.synchronized.and_then(|(outer, inner)| {
        if !captured.blocked.contains(&root.id())
            && closed_wrapper_uses(root, Some(outer), inner, source.text, kinds)
        {
            Some(inner)
        } else {
            captured.blocked.insert(root.id());
            None
        }
    });
    let body = ModuleBody {
        root,
        source: source.text,
        kinds,
        replaced: &captured.replaced,
        synchronized,
    };
    let mut closed_export = None;
    let mut direct_callable = None;
    let mut direct_arrow = None;
    let mut shadowing = Vec::new();
    for &syntax_element in &captured.assignments {
        if synchronized != Some(syntax_element)
            && !module_execution(syntax_element, &captured.blocked)
        {
            continue;
        }
        let direct = captured.direct_default == Some(syntax_element);
        if allow_literal
            && direct
            && let Some(literal) = body.closed_literal(syntax_element)
        {
            closed_export = Some((
                extract::byte_range(syntax_element)?,
                false,
                Some(extract::byte_range(literal)?),
            ));
        }
        let Some(binding) = assignment(syntax_element, source.text, kinds)? else {
            record_conditional_forward(syntax_element, source.text, kinds, bindings)?;
            continue;
        };
        if binding.kind == SyntaxExportKind::Named && !body.keeps(syntax_element) {
            continue;
        }
        if body.is_closed_default(syntax_element, &binding, direct) {
            closed_export = Some((binding.range, synchronized == Some(syntax_element), None));
        } else if allow_literal && direct {
            direct_callable = body.checked_direct_callable(syntax_element, &binding)?;
            if direct_callable.is_none() {
                direct_arrow = body.closed_written_arrow(syntax_element, &binding);
            }
        }
        if declares_taken_name(
            syntax_element,
            &binding,
            source.text,
            kinds,
            &captured.names,
        ) {
            shadowing.push(syntax_element);
        }
        bindings.insert(syntax_element.id(), binding);
    }
    if !captured.blocked.contains(&root.id()) {
        record_aliases(&body, &captured, bindings)?;
        record_calls(&body, &captured.calls, bindings)?;
    }
    let closed_export = closed_export
        .map(|(assignment, synchronized, literal)| {
            let initialized = if literal.is_some() {
                Vec::new()
            } else {
                initialized_exports(root, source.text, kinds, bindings)?
            };
            Ok::<_, RiftError>(StaticCommonJsExport {
                assignment,
                synchronized,
                initialized,
                literal,
                anonymous_callable: None,
            })
        })
        .transpose()?;
    let mut exports = exported(&body, &captured, bindings);
    exports.expression_export = allow_literal
        && (direct_callable
            .as_ref()
            .is_some_and(|export| export.anonymous_callable.is_none())
            || body.is_closed_callable(&captured, closed_export.is_some()));
    exports.closed_export = closed_export.or(direct_callable).or(direct_arrow);
    exports.shadowing = shadowing;
    Ok(exports)
}

fn written_callable_composite(value: Node<'_>, source: &str, kinds: &EcmaScriptKinds) -> bool {
    if value.kind() != EcmaScriptNodeKind::CallExpression.as_str()
        || value.child_by_field_name("optional_chain").is_some()
        || value.child_by_field_name("function").is_none_or(|callee| {
            text(source, callee) != EcmaScriptWellKnownName::ObjectAssign.as_str()
        })
    {
        return false;
    }
    let Some(arguments) = value.child_by_field_name("arguments") else {
        return false;
    };
    let mut children = named_children(arguments).filter(|child| !child.is_extra());
    children
        .next()
        .is_some_and(|first| kinds.function_values.contains(&first.kind_id()))
        && children
            .next()
            .is_some_and(|next| next.kind_id() == kinds.object_literal)
        && children.all(|argument| argument.kind_id() == kinds.object_literal)
}

/// The module body and the writes that replace or synchronize its exported object.
struct ModuleBody<'capture, 'tree> {
    root: Node<'tree>,
    source: &'capture str,
    kinds: &'capture EcmaScriptKinds,
    /// Scope of each `module.exports = value`, with the end of its last write there.
    replaced: &'capture BTreeMap<usize, usize>,
    /// The checked `module.exports` write that also updates `exports`.
    synchronized: Option<Node<'tree>>,
}

impl<'tree> ModuleBody<'_, 'tree> {
    /// The end of the last `module.exports = value` of the module body.
    fn replaced_until(&self) -> Option<usize> {
        self.replaced.get(&self.root.id()).copied()
    }

    /// Whether `exports` names the object the last replacement assigned.
    fn synchronizes(&self, end: usize) -> bool {
        self.synchronized
            .is_some_and(|inner| inner.end_byte() == end)
    }

    /// Whether the named export `assignment` writes survives every replacement.
    fn keeps(&self, assignment: Node<'_>) -> bool {
        let synchronized = self
            .synchronized
            .map(|inner| (self.root.id(), inner.end_byte()));
        kept_after_replacement(assignment, self.source, self.replaced, synchronized)
    }

    /// The literal a direct `module.exports = { .. }` assigns, when the file uses its
    /// wrapper names nowhere else.
    fn closed_literal(&self, assignment: Node<'tree>) -> Option<Node<'tree>> {
        self.kinds
            .child(assignment, EcmaScriptGrammarField::Right)
            .filter(|value| value.kind_id() == self.kinds.object_literal)
            .filter(|_| closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds))
    }

    /// Whether the default assignment has a checked callable value.
    fn is_closed_callable(&self, captured: &CapturedAssignments<'_>, closed_export: bool) -> bool {
        let Some(assignment) = captured.direct_default else {
            return false;
        };
        let Some(value) = self.kinds.assigned_value(assignment) else {
            return false;
        };
        if captured.blocked.contains(&self.root.id()) {
            return false;
        }
        if closed_export {
            let name = text(self.source, value);
            return value.kind_id() == self.kinds.identifier
                && captured.bound.get(name) == Some(&1)
                && !captured.rebound.contains(name)
                && named_children(self.root).any(|statement| {
                    statement.kind_id() == self.kinds.function_declaration
                        && statement
                            .child_by_field_name("name")
                            .is_some_and(|written| text(self.source, written) == name)
                });
        }
        !captured
            .bound
            .contains_key(EcmaScriptWellKnownName::Object.as_str())
            && !captured
                .rebound
                .contains(EcmaScriptWellKnownName::Object.as_str())
            && written_callable_composite(value, self.source, self.kinds)
            && closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds)
    }

    /// The written function that a closed module assigns directly to its default export.
    fn is_closed_written_function(
        &self,
        assignment: Node<'_>,
        binding: &SyntaxExportBinding,
    ) -> bool {
        let Some(value) = self.kinds.child(assignment, EcmaScriptGrammarField::Right) else {
            return false;
        };
        binding.kind == SyntaxExportKind::Default
            && value.kind() == EcmaScriptNodeKind::FunctionExpression.as_str()
            && value
                .child_by_field_name("name")
                .is_some_and(|name| extract::byte_range(name).ok() == binding.local)
            && closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds)
    }

    /// The single written callable the closed wrapper assigns directly.
    fn checked_direct_callable(
        &self,
        assignment: Node<'tree>,
        binding: &SyntaxExportBinding,
    ) -> Result<Option<StaticCommonJsExport>, RiftError> {
        let anonymous_callable = if self.is_closed_written_function(assignment, binding) {
            None
        } else if let Some(callable) = self.closed_anonymous_callable(assignment, binding)
            && !has_module_statements(self.root, self.kinds)
        {
            Some(extract::byte_range(callable)?)
        } else {
            return Ok(None);
        };
        Ok(Some(StaticCommonJsExport {
            assignment: binding.range,
            synchronized: false,
            initialized: Vec::new(),
            literal: None,
            anonymous_callable,
        }))
    }

    /// The ordinary anonymous function a closed wrapper assigns to its default export.
    fn closed_anonymous_callable(
        &self,
        assignment: Node<'tree>,
        binding: &SyntaxExportBinding,
    ) -> Option<Node<'tree>> {
        let (property, callable) = self.kinds.export_definition(assignment, self.source)?;
        let mut children = callable.walk();
        (binding.kind == SyntaxExportKind::Default
            && extract::byte_range(property).ok() == binding.local
            && self.kinds.child(assignment, EcmaScriptGrammarField::Right) == Some(callable)
            && callable.kind() == EcmaScriptNodeKind::FunctionExpression.as_str()
            && self
                .kinds
                .child(callable, EcmaScriptGrammarField::Name)
                .is_none()
            && callable
                .children(&mut children)
                .find(|child| !child.is_extra())
                .is_some_and(|child| {
                    child.kind() == EcmaScriptNodeKind::Function.as_str() && !child.is_missing()
                })
            && closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds))
        .then_some(callable)
    }

    /// The written arrow that a closed module assigns directly to its default export.
    fn closed_written_arrow(
        &self,
        assignment: Node<'_>,
        binding: &SyntaxExportBinding,
    ) -> Option<StaticCommonJsExport> {
        let (property, value) = self.kinds.export_definition(assignment, self.source)?;
        (binding.kind == SyntaxExportKind::Default
            && value.kind() == EcmaScriptNodeKind::ArrowFunction.as_str()
            && self.kinds.child(assignment, EcmaScriptGrammarField::Right) == Some(value)
            && extract::byte_range(property).is_ok_and(|range| binding.local == Some(range))
            && closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds))
        .then_some(StaticCommonJsExport {
            assignment: binding.range,
            synchronized: false,
            initialized: Vec::new(),
            literal: None,
            anonymous_callable: None,
        })
    }

    /// Whether the default export names a declaration and the file uses its wrapper names
    /// nowhere else.
    fn is_closed_default(
        &self,
        assignment: Node<'_>,
        binding: &SyntaxExportBinding,
        direct: bool,
    ) -> bool {
        binding.kind == SyntaxExportKind::Default
            && binding.local.is_some()
            && self
                .kinds
                .child(assignment, EcmaScriptGrammarField::Right)
                .is_some_and(|value| value.kind_id() == self.kinds.identifier)
            && (self.synchronized == Some(assignment)
                || (direct
                    && closed_wrapper_uses(self.root, None, assignment, self.source, self.kinds)))
    }
}

fn has_module_statements(root: Node<'_>, kinds: &EcmaScriptKinds) -> bool {
    named_children(root).any(|statement| {
        statement.kind_id() == kinds.export_statement
            || statement.kind() == EcmaScriptNodeKind::ImportStatement.as_str()
    })
}

/// Reads what the recorded bindings export at module scope. A file with ECMAScript module
/// syntax runs no `CommonJS` wrapper, so its assignments export nothing.
fn exported<'tree>(
    body: &ModuleBody<'_, 'tree>,
    captured: &CapturedAssignments<'tree>,
    bindings: &BTreeMap<usize, SyntaxExportBinding>,
) -> CommonJsExports<'tree> {
    let ModuleBody {
        root,
        source,
        kinds,
        ..
    } = *body;
    let mut exports = CommonJsExports::default();
    if has_module_statements(root, kinds) {
        return exports;
    }
    for &assignment in &captured.assignments {
        if !bindings.contains_key(&assignment.id()) || !module_statement(assignment, root, kinds) {
            continue;
        }
        let value = kinds.assigned_value(assignment);
        if value.is_some_and(|value| value.kind_id() == kinds.identifier) {
            exports.named.extend(value);
            continue;
        }
        exports.declared.push(assignment);
        if let Some(object) = value.filter(|value| value.kind_id() == kinds.object_literal) {
            exports.objects.push(object);
        }
    }
    for alias in captured
        .aliases
        .iter()
        .filter(|alias| bindings.contains_key(&alias.declarator.id()))
    {
        exports.named.push(alias.name);
        if alias.value.kind_id() == kinds.object_literal {
            exports.objects.push(alias.value);
        }
    }
    for &call in captured
        .calls
        .iter()
        .filter(|call| bindings.contains_key(&call.id()))
    {
        exports.named.extend(
            defined_value(call, source, kinds).filter(|value| value.kind_id() == kinds.identifier),
        );
    }
    exports
}

/// Whether an assignment is a statement of the module body or the inner part of one.
fn module_statement(mut assignment: Node<'_>, root: Node<'_>, kinds: &EcmaScriptKinds) -> bool {
    while let Some(parent) = assignment.parent() {
        if parent.kind_id() == kinds.assignment_expression {
            assignment = parent;
            continue;
        }
        if parent.kind_id() == kinds.variable_declarator {
            return parent
                .parent()
                .is_some_and(|statement| statement.parent() == Some(root));
        }
        return parent.kind_id() == kinds.expression_statement && parent.parent() == Some(root);
    }
    false
}

/// A module-scope name bound to the object the module exports.
#[derive(Clone, Copy)]
struct Alias<'tree> {
    declarator: Node<'tree>,
    name: Node<'tree>,
    /// The value the declarator's assignment chain ends in.
    value: Node<'tree>,
    /// The `module.exports = value` of the chain. Without one the name is bound to the
    /// `exports` or `module.exports` object that already exists.
    write: Option<Node<'tree>>,
}

/// Reads `var app = exports = module.exports = value`, `var app = module.exports = value`,
/// `var app = exports` and `var app = module.exports` in the module body.
fn alias<'tree>(
    declarator: Node<'tree>,
    root: Node<'tree>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Option<Alias<'tree>> {
    if declarator.kind_id() != kinds.variable_declarator
        || declarator.has_error()
        || declarator.parent()?.parent()? != root
    {
        return None;
    }
    let name = kinds
        .child(declarator, EcmaScriptGrammarField::Name)
        .filter(|name| name.kind_id() == kinds.identifier)?;
    let mut value = kinds.child(declarator, EcmaScriptGrammarField::Value)?;
    let mut write = None;
    let mut chained = false;
    // Each step descends one admitted syntax element.
    while value.kind_id() == kinds.assignment_expression {
        let left = kinds.child(value, EcmaScriptGrammarField::Left)?;
        match source.get(left.byte_range())? {
            text if EcmaScriptWellKnownName::ModuleExports.matches(text) => write = Some(value),
            text if EcmaScriptWellKnownName::Exports.matches(text) => {}
            _ => return None,
        }
        chained = true;
        value = kinds.child(value, EcmaScriptGrammarField::Right)?;
    }
    let bound = matches!(
        EcmaScriptWellKnownName::parse(source.get(value.byte_range())?),
        Some(EcmaScriptWellKnownName::Exports | EcmaScriptWellKnownName::ModuleExports)
    );
    (if chained {
        write.is_some() && !bound
    } else {
        bound
    })
    .then_some(Alias {
        declarator,
        name,
        value,
        write,
    })
}

/// Records the module value an alias names and the exports written through the alias.
fn record_aliases(
    body: &ModuleBody<'_, '_>,
    captured: &CapturedAssignments<'_>,
    bindings: &mut BTreeMap<usize, SyntaxExportBinding>,
) -> Result<(), RiftError> {
    let ModuleBody {
        root,
        source,
        kinds,
        ..
    } = *body;
    let aliases = &captured.aliases;
    let mut current = BTreeMap::new();
    for alias in aliases {
        let name = text(source, alias.name);
        // A name bound again anywhere can hold another value when the module body runs on.
        if !alias_is_current(body, alias)
            || captured.rebound.contains(name)
            || captured.bound.get(name) != Some(&1)
        {
            continue;
        }
        current.insert(name, alias);
        if let Some(write) = alias.write {
            let binding = match assignment(write, source, kinds)? {
                Some(binding) => binding,
                None => SyntaxExportBinding {
                    kind: SyntaxExportKind::Default,
                    range: extract::byte_range(alias.declarator)?,
                    local: Some(extract::byte_range(alias.name)?),
                    exported: None,
                    source: None,
                    container: None,
                    type_only: false,
                },
            };
            let recorded = if binding.local == Some(extract::byte_range(alias.name)?) {
                alias.declarator
            } else {
                write
            };
            bindings.insert(recorded.id(), binding);
        }
    }
    if current.is_empty() {
        return Ok(());
    }
    for &assignment in &captured.assignments {
        if let Some(binding) = alias_write(root, &current, assignment, source, kinds)? {
            bindings.insert(assignment.id(), binding);
        }
    }
    Ok(())
}

fn text<'source>(source: &'source str, node: Node<'_>) -> &'source str {
    source.get(node.byte_range()).unwrap_or_default()
}

/// Whether the alias still names the exported object when the module body ends.
fn alias_is_current(body: &ModuleBody<'_, '_>, alias: &Alias<'_>) -> bool {
    let Some(end) = body.replaced_until() else {
        return true;
    };
    match alias.write {
        Some(write) => write.end_byte() == end,
        // `exports` names the replaced object only after a checked synchronization.
        None => {
            end <= alias.declarator.start_byte()
                && (text(body.source, alias.value)
                    == EcmaScriptWellKnownName::ModuleExports.as_str()
                    || body.synchronizes(end))
        }
    }
}

/// `app.name = value` in the module body, with `app` the checked alias. A function is
/// declared as the member the assignment writes; an identifier names its declaration.
fn alias_write(
    root: Node<'_>,
    aliases: &BTreeMap<&str, &Alias<'_>>,
    assignment: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Result<Option<SyntaxExportBinding>, RiftError> {
    let statement = assignment.parent().filter(|statement| {
        statement.kind_id() == kinds.expression_statement && statement.parent() == Some(root)
    });
    let left = kinds
        .child(assignment, EcmaScriptGrammarField::Left)
        .filter(|left| left.kind_id() == kinds.member_expression);
    let (Some(_), Some(left)) = (statement, left) else {
        return Ok(None);
    };
    let receiver = kinds
        .child(left, EcmaScriptGrammarField::Object)
        .filter(|object| object.kind_id() == kinds.identifier)
        .and_then(|object| aliases.get(text(source, object)));
    let property = kinds
        .child(left, EcmaScriptGrammarField::Property)
        .filter(|property| property.kind_id() == kinds.property_identifier);
    let value = kinds.child(assignment, EcmaScriptGrammarField::Right);
    let (Some(alias), Some(property), Some(value)) = (receiver, property, value) else {
        return Ok(None);
    };
    if assignment.start_byte() < alias.declarator.end_byte() {
        return Ok(None);
    }
    let local = if kinds
        .function_values
        .contains(&kinds.expression_value(value).kind_id())
    {
        property
    } else if value.kind_id() == kinds.identifier && !is_undefined(value, source) {
        value
    } else {
        return Ok(None);
    };
    named_binding(assignment, local, property).map(Some)
}

fn named_binding(
    range: Node<'_>,
    local: Node<'_>,
    exported: Node<'_>,
) -> Result<SyntaxExportBinding, RiftError> {
    Ok(SyntaxExportBinding {
        kind: SyntaxExportKind::Named,
        range: extract::byte_range(range)?,
        local: Some(extract::byte_range(local)?),
        exported: Some(extract::byte_range(exported)?),
        source: None,
        container: None,
        type_only: false,
    })
}

/// Records the export calls TypeScript writes into its `CommonJS` output:
/// `Object.defineProperty(exports, "name", ..)`, `__exportStar(require(".."), exports)` and
/// the older `__export(require(".."))`.
fn record_calls(
    body: &ModuleBody<'_, '_>,
    calls: &[Node<'_>],
    bindings: &mut BTreeMap<usize, SyntaxExportBinding>,
) -> Result<(), RiftError> {
    let ModuleBody { source, kinds, .. } = *body;
    for &call in calls {
        if let Some(target) = star_source(call, source) {
            // The helper copies onto `exports`, which names the exported object only until
            // `module.exports` is replaced.
            if body.replaced_until().is_some() && body.synchronized.is_none() {
                continue;
            }
            bindings.insert(
                call.id(),
                forward_binding(extract::byte_range(call)?, target)?,
            );
            continue;
        }
        let Some((receiver, name)) = defined_property(call, source, kinds) else {
            continue;
        };
        let kept = body.replaced_until().is_none_or(|end| {
            end <= call.start_byte()
                && (receiver == EcmaScriptWellKnownName::ModuleExports.as_str()
                    || body.synchronizes(end))
        });
        if let Some(value) = defined_value(call, source, kinds).filter(|_| kept) {
            bindings.insert(call.id(), named_binding(call, value, name)?);
        }
    }
    Ok(())
}

fn call_arguments(call: Node<'_>) -> Vec<Node<'_>> {
    call.child_by_field_name("arguments")
        .map(|arguments| {
            named_children(arguments)
                .filter(|argument| argument.kind() != EcmaScriptNodeKind::Comment.as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// The module `__exportStar(require("./module"), exports)` copies its exports from.
fn star_source<'tree>(call: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    let function = text(source, call.child_by_field_name("function")?);
    let arguments = call_arguments(call);
    let required = match arguments.as_slice() {
        [required, exports]
            if function.rsplit_once('.').map_or(function, |(_, name)| name)
                == EcmaScriptWellKnownName::ExportStar.as_str()
                && EcmaScriptWellKnownName::Exports.matches(text(source, *exports)) =>
        {
            *required
        }
        [required] if EcmaScriptWellKnownName::Export.matches(function) => *required,
        _ => return None,
    };
    required_module(required, source)
}

/// The string literal of a `require("./module")` call.
fn required_module<'tree>(value: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    if value.kind() != EcmaScriptNodeKind::CallExpression.as_str()
        || text(source, value.child_by_field_name("function")?)
            != EcmaScriptWellKnownName::Require.as_str()
    {
        return None;
    }
    match call_arguments(value).as_slice() {
        [module] if module.kind() == EcmaScriptNodeKind::String.as_str() => Some(*module),
        _ => None,
    }
}

/// The receiver and the literal name of `Object.defineProperty(exports, "name", ..)`.
fn defined_property<'tree, 'source>(
    call: Node<'tree>,
    source: &'source str,
    kinds: &EcmaScriptKinds,
) -> Option<(&'source str, Node<'tree>)> {
    if text(source, call.child_by_field_name("function")?)
        != EcmaScriptWellKnownName::ObjectDefineProperty.as_str()
    {
        return None;
    }
    let arguments = call_arguments(call);
    let [receiver, name, descriptor] = arguments.as_slice() else {
        return None;
    };
    let receiver = text(source, *receiver);
    if !matches!(
        EcmaScriptWellKnownName::parse(receiver),
        Some(EcmaScriptWellKnownName::Exports | EcmaScriptWellKnownName::ModuleExports)
    ) || name.kind_id() != kinds.literal_property[0]
        || name.named_child_count() != 1
        || descriptor.kind_id() != kinds.object_literal
    {
        return None;
    }
    let fragment = name
        .named_child(0)
        .filter(|fragment| fragment.kind_id() == kinds.literal_property[1])?;
    // The interop marker describes the module; it is no export of it.
    (text(source, fragment) != EcmaScriptWellKnownName::EsModule.as_str())
        .then_some((receiver, fragment))
}

/// The name or member a property descriptor gives: its `value`, or what its `get` returns.
fn defined_value<'tree>(
    call: Node<'tree>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Option<Node<'tree>> {
    let descriptor = *call_arguments(call).get(2)?;
    let mut found = None;
    for property in named_children(descriptor) {
        // A spread or computed entry can give another value.
        let key = match EcmaScriptNodeKind::parse(property.kind()) {
            Some(EcmaScriptNodeKind::Pair) => property.child_by_field_name("key")?,
            Some(EcmaScriptNodeKind::MethodDefinition) => property.child_by_field_name("name")?,
            Some(EcmaScriptNodeKind::Comment) => continue,
            _ => return None,
        };
        if key.kind_id() != kinds.property_identifier {
            return None;
        }
        let value = match (property.kind_id(), text(source, key)) {
            (id, key) if id == kinds.method_definition && EcmaScriptKeyword::Get.matches(key) => {
                property.child_by_field_name("body").and_then(returned)
            }
            (id, key) if id == kinds.pair && EcmaScriptKeyword::Get.matches(key) => property
                .child_by_field_name("value")
                .filter(|value| kinds.function_values.contains(&value.kind_id()))
                .and_then(|function| function.child_by_field_name("body"))
                .and_then(returned),
            (id, key) if id == kinds.pair && EcmaScriptWellKnownName::Value.matches(key) => {
                property.child_by_field_name("value")
            }
            _ => None,
        };
        let value = value.filter(|value| {
            value.kind_id() == kinds.identifier || value.kind_id() == kinds.member_expression
        });
        if value.is_some() && found.replace(value).is_some() {
            return None;
        }
    }
    found.flatten()
}

/// The expression a getter body returns, when returning it is all the body does.
fn returned(body: Node<'_>) -> Option<Node<'_>> {
    if body.kind() != EcmaScriptNodeKind::StatementBlock.as_str() {
        return Some(body);
    }
    let mut statements = named_children(body)
        .filter(|statement| statement.kind() != EcmaScriptNodeKind::Comment.as_str());
    let statement = statements.next()?;
    (statement.kind() == EcmaScriptNodeKind::ReturnStatement.as_str()
        && statements.next().is_none())
    .then(|| statement.named_child(0))
    .flatten()
}

/// `void 0` or `undefined`: the export exists and holds no declaration yet.
fn is_undefined(value: Node<'_>, source: &str) -> bool {
    let value = text(source, value);
    EcmaScriptWellKnownName::Undefined.matches(value) || EcmaScriptToken::VoidZero.matches(value)
}

#[derive(Default)]
struct CapturedAssignments<'tree> {
    assignments: Vec<Node<'tree>>,
    /// Calls that are statements of the module body.
    calls: Vec<Node<'tree>>,
    aliases: Vec<Alias<'tree>>,
    /// Every name a declaration outside a named scope binds.
    names: BTreeSet<String>,
    /// How many declarations outside a named scope bind each name.
    bound: BTreeMap<String, usize>,
    /// Names an assignment, an update or a loop gives another value.
    rebound: BTreeSet<String>,
    blocked: BTreeSet<usize>,
    replaced: BTreeMap<usize, usize>,
    synchronized: Option<(Node<'tree>, Node<'tree>)>,
    direct_default: Option<Node<'tree>>,
}

/// Captures assignments and wrapper rebindings in the bounded syntax walk.
fn capture_assignments<'tree>(
    root: Node<'tree>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    kinds: &EcmaScriptKinds,
) -> Result<CapturedAssignments<'tree>, RiftError> {
    let mut pending = vec![(root, 0_usize, true)];
    let mut captured = CapturedAssignments::default();
    let mut visited = 0_usize;
    let mut cursor = root.walk();
    while let Some((syntax_element, depth, module_scope)) = pending.pop() {
        visited += 1;
        if depth > limits.syntax_depth_max() {
            return errors::syntax::too_deep()
                .path(source.path)
                .syntax_depth_max(limits.syntax_depth_max())
                .fail();
        }
        if visited + pending.len() > limits.syntax_elements_max() {
            return errors::syntax::too_many_syntax_elements()
                .path(source.path)
                .syntax_elements_max(limits.syntax_elements_max())
                .fail();
        }
        captured.add(syntax_element, root, source.text, kinds);
        captured.rebind(syntax_element, source.text);
        if visited
            .saturating_add(pending.len())
            .saturating_add(syntax_element.named_child_count())
            > limits.syntax_elements_max()
        {
            return errors::syntax::too_many_syntax_elements()
                .path(source.path)
                .syntax_elements_max(limits.syntax_elements_max())
                .fail();
        }
        if module_scope {
            declared_names(syntax_element, source.text, kinds, &mut captured.names);
            captured.bind(syntax_element, source.text, kinds);
        }
        let module_scope =
            module_scope && !opens_named_scope(syntax_element, root, source.text, kinds);
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| {
            (child, depth + 1, module_scope)
        });
    }
    Ok(captured)
}

impl<'tree> CapturedAssignments<'tree> {
    /// Counts the one name a variable, function or class declaration binds.
    fn bind(&mut self, syntax_element: Node<'tree>, source: &str, kinds: &EcmaScriptKinds) {
        if matches!(
            kinds.symbol_kind(syntax_element),
            Some(
                EcmaScriptSymbolKind::Variable
                    | EcmaScriptSymbolKind::Function
                    | EcmaScriptSymbolKind::Class
            )
        ) && let Some(name) = kinds.name_syntax_element(syntax_element)
        {
            binding_holds(name, source, |identifier| {
                *self.bound.entry(identifier.to_owned()).or_default() += 1;
                false
            });
        }
    }

    /// Adds each name an assignment, an update or a loop head without a declaration writes,
    /// and a replacement of `module.exports` in a form no assignment binding reads.
    fn rebind(&mut self, syntax_element: Node<'tree>, source: &str) {
        let written = match EcmaScriptNodeKind::parse(syntax_element.kind()) {
            Some(
                EcmaScriptNodeKind::AssignmentExpression
                | EcmaScriptNodeKind::AugmentedAssignmentExpression,
            ) => syntax_element.child_by_field_name("left"),
            Some(EcmaScriptNodeKind::UpdateExpression) => {
                syntax_element.child_by_field_name("argument")
            }
            Some(EcmaScriptNodeKind::ForInStatement) => syntax_element
                .child_by_field_name("left")
                .filter(|_| syntax_element.child_by_field_name("kind").is_none()),
            _ => None,
        };
        let Some(written) = written else {
            return;
        };
        let plain = EcmaScriptNodeKind::AssignmentExpression.matches(syntax_element.kind());
        let replaces = match EcmaScriptNodeKind::parse(written.kind()) {
            Some(EcmaScriptNodeKind::MemberExpression) => {
                !plain && text(source, written) == EcmaScriptWellKnownName::ModuleExports.as_str()
            }
            Some(EcmaScriptNodeKind::SubscriptExpression) => {
                written.child_by_field_name("object").is_some_and(|object| {
                    text(source, object) == EcmaScriptWellKnownName::Module.as_str()
                })
            }
            _ => {
                binding_holds(written, source, |identifier| {
                    self.rebound.insert(identifier.to_owned());
                    false
                });
                false
            }
        };
        if replaces && let Some(scope) = lexical_scope(syntax_element) {
            let end = self.replaced.entry(scope.id()).or_default();
            *end = (*end).max(syntax_element.end_byte());
        }
    }

    /// Adds what one element writes: a rebound wrapper name, an assignment, a call of the
    /// module body or an alias of the exported object.
    fn add(
        &mut self,
        syntax_element: Node<'tree>,
        root: Node<'tree>,
        source: &str,
        kinds: &EcmaScriptKinds,
    ) {
        if blocked_binding(syntax_element, source)
            && let Some(scope) = lexical_scope(syntax_element)
        {
            let write = synchronization(syntax_element, root, source, kinds)
                .or_else(|| aliased_synchronization(syntax_element, root, source, kinds));
            match write {
                Some(write) => {
                    let previous = self.synchronized.replace((syntax_element, write));
                    self.blocked.extend(previous.map(|_| root.id()));
                }
                None => {
                    self.blocked.insert(scope.id());
                }
            }
        }
        let statement = || {
            syntax_element.parent().is_some_and(|statement| {
                statement.kind_id() == kinds.expression_statement
                    && statement.parent() == Some(root)
            })
        };
        if syntax_element.kind_id() == kinds.assignment_expression {
            self.assignments.push(syntax_element);
            if kinds
                .child(syntax_element, EcmaScriptGrammarField::Left)
                .is_some_and(|left| {
                    text(source, left) == EcmaScriptWellKnownName::ModuleExports.as_str()
                })
                && let Some(scope) = lexical_scope(syntax_element)
            {
                self.names.insert(DEFAULT_EXPORT_NAME.to_owned());
                let end = self.replaced.entry(scope.id()).or_default();
                *end = (*end).max(syntax_element.end_byte());
                if statement() {
                    self.direct_default = Some(syntax_element);
                }
            }
        } else if syntax_element.kind() == EcmaScriptNodeKind::CallExpression.as_str()
            && statement()
        {
            self.calls.push(syntax_element);
        }
        self.aliases
            .extend(alias(syntax_element, root, source, kinds));
    }
}

/// Whether declarations inside `syntax_element` qualify under its name: a declaration that
/// holds others, a function assigned to an export, or the literal the module exports whole.
fn opens_named_scope(
    syntax_element: Node<'_>,
    root: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> bool {
    if syntax_element.kind_id() == kinds.assignment_expression {
        let function = kinds
            .export_definition(syntax_element, source)
            .is_some_and(|(_, value)| value.kind_id() != kinds.class_expression);
        let literal = kinds
            .child(syntax_element, EcmaScriptGrammarField::Left)
            .is_some_and(|left| kinds.is_module_exports(left, source))
            && kinds
                .child(syntax_element, EcmaScriptGrammarField::Right)
                .is_some_and(|value| value.kind_id() == kinds.object_literal)
            && syntax_element.parent().is_some_and(|statement| {
                statement.kind_id() == kinds.expression_statement
                    && statement.parent() == Some(root)
            });
        return function || literal;
    }
    kinds.symbol_kind(syntax_element).is_some_and(|kind| {
        kind.opens_scope()
            && (kind != EcmaScriptSymbolKind::Variable
                || kinds
                    .child(syntax_element, EcmaScriptGrammarField::Name)
                    .is_some_and(|name| name.kind_id() == kinds.identifier))
    })
}

/// Adds every name this element can declare at module scope. A pattern adds each
/// identifier inside it, so the set can hold more names than the file declares.
fn declared_names(
    syntax_element: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
    names: &mut BTreeSet<String>,
) {
    let name = kinds
        .symbol_kind(syntax_element)
        .and_then(|_| kinds.name_syntax_element(syntax_element))
        .or_else(|| match EcmaScriptNodeKind::parse(syntax_element.kind()) {
            Some(EcmaScriptNodeKind::CatchClause) => {
                syntax_element.child_by_field_name("parameter")
            }
            Some(EcmaScriptNodeKind::ForInStatement) => syntax_element.child_by_field_name("left"),
            _ => None,
        });
    if let Some(name) = name {
        binding_holds(name, source, |identifier| {
            names.insert(identifier.to_owned());
            false
        });
        names.insert(text(source, name).to_owned());
    }
}

/// Finds the authored bindings that supply these exports directly from the module body.
fn initialized_exports(
    root: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
    bindings: &BTreeMap<usize, SyntaxExportBinding>,
) -> Result<Vec<crate::ByteRange>, RiftError> {
    let exported = bindings
        .values()
        .filter(|binding| binding.container.is_none() && binding.source.is_none())
        .filter_map(|binding| {
            let range = binding.local?;
            source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
        })
        .collect::<BTreeSet<_>>();
    let mut initialized = Vec::new();
    let mut record = |declaration| -> Result<(), RiftError> {
        if let Some(name) = kinds.child(declaration, EcmaScriptGrammarField::Name)
            && name.kind_id() == kinds.identifier
            && source
                .get(name.byte_range())
                .is_some_and(|name| exported.contains(name))
        {
            initialized.push(extract::byte_range(name)?);
        }
        Ok(())
    };
    // The main capture walk bounded this tree. Only direct children can run
    // unconditionally in the module, regardless of their lexical hoisting scope.
    for statement in named_children(root) {
        match EcmaScriptNodeKind::parse(statement.kind()) {
            Some(EcmaScriptNodeKind::FunctionDeclaration) => record(statement)?,
            Some(
                EcmaScriptNodeKind::VariableDeclaration | EcmaScriptNodeKind::LexicalDeclaration,
            ) => {
                for declaration in named_children(statement) {
                    if declaration.kind_id() == kinds.variable_declarator
                        && kinds
                            .child(declaration, EcmaScriptGrammarField::Value)
                            .is_some()
                    {
                        record(declaration)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(initialized)
}

/// Inner write of one unconditional `exports = module.exports = value` statement.
fn synchronization<'tree>(
    outer: Node<'tree>,
    root: Node<'tree>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Option<Node<'tree>> {
    if outer.kind_id() != kinds.assignment_expression {
        return None;
    }
    let left = kinds.child(outer, EcmaScriptGrammarField::Left)?;
    if source.get(left.byte_range())? != EcmaScriptWellKnownName::Exports.as_str() {
        return None;
    }
    let statement = outer.parent()?;
    if outer.has_error()
        || statement.kind_id() != kinds.expression_statement
        || statement.parent() != Some(root)
    {
        return None;
    }
    let inner = kinds.child(outer, EcmaScriptGrammarField::Right)?;
    if inner.kind_id() != kinds.assignment_expression {
        return None;
    }
    let module = kinds.child(inner, EcmaScriptGrammarField::Left)?;
    let value = kinds.child(inner, EcmaScriptGrammarField::Right)?;
    (source.get(module.byte_range())? == EcmaScriptWellKnownName::ModuleExports.as_str()
        && value.kind_id() != kinds.assignment_expression)
        .then_some(inner)
}

/// The `module.exports` write of `var app = exports = module.exports = value`, when `outer`
/// is its `exports` write.
fn aliased_synchronization<'tree>(
    outer: Node<'tree>,
    root: Node<'tree>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Option<Node<'tree>> {
    if outer.kind_id() != kinds.assignment_expression
        || text(source, kinds.child(outer, EcmaScriptGrammarField::Left)?)
            != EcmaScriptWellKnownName::Exports.as_str()
    {
        return None;
    }
    let mut chain = outer;
    while let Some(parent) = chain
        .parent()
        .filter(|parent| parent.kind_id() == kinds.assignment_expression)
    {
        chain = parent;
    }
    alias(chain.parent()?, root, source, kinds)?.write
}

/// The wrapper names stay inside the synchronized writes and direct root export writes.
fn closed_wrapper_uses(
    root: Node<'_>,
    outer: Option<Node<'_>>,
    inner: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> bool {
    let outer_left = outer.and_then(|outer| kinds.child(outer, EcmaScriptGrammarField::Left));
    let module = kinds
        .child(inner, EcmaScriptGrammarField::Left)
        .and_then(|left| kinds.child(left, EcmaScriptGrammarField::Object));
    let mut pending = vec![root];
    let mut cursor = root.walk();
    // The capture walk has already admitted the element count and depth of this tree.
    while let Some(node) = pending.pop() {
        if (node.kind_id() == kinds.identifier
            || node.kind_id() == kinds.shorthand_property_identifier
            || node.kind_id() == kinds.shorthand_property_identifier_pattern)
            && source.get(node.byte_range()).is_some_and(|name| {
                name.contains('\\')
                    || ((EcmaScriptWellKnownName::Module.matches(name)
                        || EcmaScriptWellKnownName::Exports.matches(name)
                        || EcmaScriptWellKnownName::Eval.matches(name))
                        && Some(node) != outer_left
                        && Some(node) != module
                        && !(outer.is_some() && direct_exports_write(node, root, source, kinds)))
            })
        {
            return false;
        }
        extract::push_named_children(&mut pending, &mut cursor, node, |child| child);
    }
    true
}

fn direct_exports_write(
    receiver: Node<'_>,
    root: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> bool {
    // `exports` and `module.exports` name the same object while both stay synchronized.
    let object = match source.get(receiver.byte_range()) {
        Some(text) if EcmaScriptWellKnownName::Exports.matches(text) => Some(receiver),
        Some(text) if EcmaScriptWellKnownName::Module.matches(text) => receiver
            .parent()
            .filter(|exports| kinds.is_module_exports(*exports, source)),
        _ => None,
    };
    let Some(object) = object else {
        return false;
    };
    object.parent().is_some_and(|member| {
        member.kind_id() == kinds.member_expression
            && kinds.child(member, EcmaScriptGrammarField::Object) == Some(object)
            && kinds
                .child(member, EcmaScriptGrammarField::Property)
                .is_some_and(|name| name.kind_id() == kinds.property_identifier)
            && member.parent().is_some_and(|assignment| {
                assignment.kind_id() == kinds.assignment_expression
                    && !assignment.has_error()
                    && kinds.child(assignment, EcmaScriptGrammarField::Left) == Some(member)
                    && module_statement(assignment, root, kinds)
            })
    })
}

/// Whether a named export survives every `module.exports = value` of the scopes around it.
///
/// A replacement written later replaces the object the name was added to. One written
/// earlier is the object `module.exports.name = ...` adds to. A checked synchronization
/// also establishes that `exports` names that same object. The default slot stays ambiguous.
fn kept_after_replacement(
    syntax_element: Node<'_>,
    source: &str,
    replaced: &BTreeMap<usize, usize>,
    synchronized: Option<(usize, usize)>,
) -> bool {
    let left = syntax_element
        .child_by_field_name("left")
        .and_then(|left| source.get(left.byte_range()))
        .unwrap_or_default();
    let through_module = left
        .strip_prefix(EcmaScriptWellKnownName::ModuleExports.as_str())
        .is_some_and(|tail| tail.starts_with('.'))
        && left != EcmaScriptWellKnownName::ModuleExportsDefault.as_str();
    let mut scope = syntax_element;
    while let Some(parent) = scope.parent() {
        if let Some(&end) = replaced.get(&parent.id()) {
            let through_synchronized = synchronized == Some((parent.id(), end))
                && left
                    .strip_prefix(EcmaScriptWellKnownName::Exports.as_str())
                    .is_some_and(|tail| tail.starts_with('.'))
                && left != EcmaScriptWellKnownName::ExportsDefault.as_str();
            if end > syntax_element.start_byte() || !(through_module || through_synchronized) {
                return false;
            }
        }
        scope = parent;
    }
    true
}

fn receiver(text: &str) -> bool {
    matches!(
        EcmaScriptWellKnownName::parse(text),
        Some(
            EcmaScriptWellKnownName::Exports
                | EcmaScriptWellKnownName::Module
                | EcmaScriptWellKnownName::Require
                | EcmaScriptWellKnownName::Eval
        )
    )
}

fn binding_contains(syntax_element: Node<'_>, source: &str) -> bool {
    binding_holds(syntax_element, source, receiver)
}

fn binding_holds(
    syntax_element: Node<'_>,
    source: &str,
    mut matches: impl FnMut(&str) -> bool,
) -> bool {
    let mut pending = vec![syntax_element];
    let mut cursor = syntax_element.walk();
    while let Some(syntax_element) = pending.pop() {
        if matches!(
            EcmaScriptNodeKind::parse(syntax_element.kind()),
            Some(
                EcmaScriptNodeKind::Identifier
                    | EcmaScriptNodeKind::ShorthandPropertyIdentifierPattern
            )
        ) && source
            .get(syntax_element.byte_range())
            .is_some_and(&mut matches)
        {
            return true;
        }
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| child);
    }
    false
}

fn blocked_binding(syntax_element: Node<'_>, source: &str) -> bool {
    let binding = match EcmaScriptNodeKind::parse(syntax_element.kind()) {
        Some(
            EcmaScriptNodeKind::VariableDeclarator
            | EcmaScriptNodeKind::FunctionDeclaration
            | EcmaScriptNodeKind::ClassDeclaration,
        ) => syntax_element.child_by_field_name("name"),
        Some(
            EcmaScriptNodeKind::FormalParameters
            | EcmaScriptNodeKind::ImportClause
            | EcmaScriptNodeKind::CatchClause,
        ) => Some(syntax_element),
        Some(
            EcmaScriptNodeKind::AssignmentExpression
            | EcmaScriptNodeKind::AugmentedAssignmentExpression,
        ) => syntax_element.child_by_field_name("left").filter(|left| {
            !matches!(
                EcmaScriptNodeKind::parse(left.kind()),
                Some(
                    EcmaScriptNodeKind::MemberExpression | EcmaScriptNodeKind::SubscriptExpression
                )
            )
        }),
        Some(EcmaScriptNodeKind::UpdateExpression) => syntax_element
            .child_by_field_name("argument")
            .filter(|left| {
                !matches!(
                    EcmaScriptNodeKind::parse(left.kind()),
                    Some(
                        EcmaScriptNodeKind::MemberExpression
                            | EcmaScriptNodeKind::SubscriptExpression
                    )
                )
            }),
        Some(EcmaScriptNodeKind::CallExpression) => {
            return syntax_element
                .child_by_field_name("function")
                .and_then(|function| source.get(function.byte_range()))
                == Some(EcmaScriptWellKnownName::Eval.as_str());
        }
        _ => None,
    };
    binding.is_some_and(|binding| binding_contains(binding, source))
}

fn lexical_scope(mut syntax_element: Node<'_>) -> Option<Node<'_>> {
    let function_binding = matches!(
        EcmaScriptNodeKind::parse(syntax_element.kind()),
        Some(
            EcmaScriptNodeKind::FormalParameters
                | EcmaScriptNodeKind::VariableDeclarator
                | EcmaScriptNodeKind::AssignmentExpression
                | EcmaScriptNodeKind::AugmentedAssignmentExpression
                | EcmaScriptNodeKind::UpdateExpression
                | EcmaScriptNodeKind::CallExpression
                | EcmaScriptNodeKind::FunctionDeclaration
        )
    );
    while let Some(parent) = syntax_element.parent() {
        if matches!(
            EcmaScriptNodeKind::parse(parent.kind()),
            Some(
                EcmaScriptNodeKind::Program
                    | EcmaScriptNodeKind::FunctionExpression
                    | EcmaScriptNodeKind::FunctionDeclaration
                    | EcmaScriptNodeKind::ArrowFunction
                    | EcmaScriptNodeKind::GeneratorFunction
                    | EcmaScriptNodeKind::GeneratorFunctionDeclaration
            )
        ) || (!function_binding && parent.kind() == EcmaScriptNodeKind::StatementBlock.as_str())
        {
            return Some(parent);
        }
        syntax_element = parent;
    }
    None
}

fn immediate_function(function: Node<'_>) -> bool {
    if function.kind() != EcmaScriptNodeKind::FunctionExpression.as_str()
        || function.child_by_field_name("name").is_some()
        || function
            .child_by_field_name("parameters")
            .is_none_or(|parameters| parameters.named_child_count() != 0)
    {
        return false;
    }
    let mut called = function;
    while let Some(parent) = called.parent().filter(|parent| {
        parent.kind() == EcmaScriptNodeKind::ParenthesizedExpression.as_str()
            && parent.named_child_count() == 1
    }) {
        called = parent;
    }
    called.parent().is_some_and(|call| {
        call.kind() == EcmaScriptNodeKind::CallExpression.as_str()
            && call.child_by_field_name("function") == Some(called)
            && call
                .child_by_field_name("arguments")
                .is_some_and(|arguments| arguments.named_child_count() == 0)
    })
}

fn module_execution(mut syntax_element: Node<'_>, blocked: &BTreeSet<usize>) -> bool {
    while let Some(parent) = syntax_element.parent() {
        if blocked.contains(&parent.id()) {
            return false;
        }
        match EcmaScriptNodeKind::parse(parent.kind()) {
            Some(EcmaScriptNodeKind::Program) => return true,
            Some(EcmaScriptNodeKind::FunctionExpression) if immediate_function(parent) => {}
            Some(
                EcmaScriptNodeKind::ExpressionStatement
                | EcmaScriptNodeKind::StatementBlock
                | EcmaScriptNodeKind::IfStatement
                | EcmaScriptNodeKind::ElseClause
                | EcmaScriptNodeKind::BinaryExpression
                | EcmaScriptNodeKind::ParenthesizedExpression
                | EcmaScriptNodeKind::CallExpression
                | EcmaScriptNodeKind::AssignmentExpression,
            ) => {}
            _ => return false,
        }
        syntax_element = parent;
    }
    false
}

fn assignment(
    syntax_element: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Result<Option<SyntaxExportBinding>, RiftError> {
    let Some(left) = kinds.child(syntax_element, EcmaScriptGrammarField::Left) else {
        return Ok(None);
    };
    let Some(target) = kinds.export_target(left, source) else {
        return Ok(None);
    };
    let range = extract::byte_range(syntax_element)?;
    if let Some((property, function)) = kinds.export_definition(syntax_element, source) {
        // A named function assigned to `module.exports` is declared under its own name.
        let written = (target == ExportTarget::Module)
            .then(|| kinds.child(function, EcmaScriptGrammarField::Name))
            .flatten();
        let name = extract::byte_range(written.unwrap_or(property))?;
        return Ok(Some(SyntaxExportBinding {
            kind: if target == ExportTarget::Property {
                SyntaxExportKind::Named
            } else {
                SyntaxExportKind::Default
            },
            range,
            local: Some(name),
            exported: (target == ExportTarget::Property).then_some(name),
            source: None,
            container: None,
            type_only: false,
        }));
    }
    if target == ExportTarget::Property {
        return property_export(syntax_element, left, source, kinds);
    }
    let Some(value) = kinds.child(syntax_element, EcmaScriptGrammarField::Right) else {
        return Ok(None);
    };
    if value.kind_id() == kinds.identifier {
        // `module.exports = name` exports the declaration the name binds, as
        // `export default name` does.
        return Ok(Some(SyntaxExportBinding {
            kind: SyntaxExportKind::Default,
            range,
            local: Some(extract::byte_range(value)?),
            exported: None,
            source: None,
            container: None,
            type_only: false,
        }));
    }
    if let Some(module) = required_module(value, source) {
        return Ok(Some(forward_binding(range, module)?));
    }
    // `module.exports = require("./module").name` exports that export of the module.
    let property = kinds
        .child(value, EcmaScriptGrammarField::Property)
        .filter(|property| {
            value.kind_id() == kinds.member_expression
                && property.kind_id() == kinds.property_identifier
        });
    let module = kinds
        .child(value, EcmaScriptGrammarField::Object)
        .and_then(|object| required_module(object, source));
    let (Some(property), Some(module)) = (property, module) else {
        return Ok(None);
    };
    Ok(Some(SyntaxExportBinding {
        kind: SyntaxExportKind::Default,
        local: Some(extract::byte_range(property)?),
        ..forward_binding(range, module)?
    }))
}

/// All exports of a required module.
fn forward_binding(
    range: crate::ByteRange,
    module: Node<'_>,
) -> Result<SyntaxExportBinding, RiftError> {
    Ok(SyntaxExportBinding {
        kind: SyntaxExportKind::All,
        range,
        local: None,
        exported: None,
        source: Some(extract::byte_range(module)?),
        container: None,
        type_only: false,
    })
}

/// `module.exports = condition ? require("./a") : require("./b")`: one forward for each
/// module, over one assignment.
fn record_conditional_forward(
    assignment: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
    bindings: &mut BTreeMap<usize, SyntaxExportBinding>,
) -> Result<(), RiftError> {
    let left = kinds.child(assignment, EcmaScriptGrammarField::Left);
    if left.and_then(|left| kinds.export_target(left, source)) != Some(ExportTarget::Module) {
        return Ok(());
    }
    let Some(value) = kinds
        .child(assignment, EcmaScriptGrammarField::Right)
        .map(|value| kinds.expression_value(value))
        .filter(|value| value.kind() == EcmaScriptNodeKind::TernaryExpression.as_str())
    else {
        return Ok(());
    };
    let branches = ["consequence", "alternative"].map(|field| {
        value
            .child_by_field_name(field)
            .map(|branch| kinds.expression_value(branch))
            .and_then(|branch| Some((branch, required_module(branch, source)?)))
    });
    if let [Some(first), Some(second)] = branches {
        for (branch, module) in [first, second] {
            bindings.insert(
                branch.id(),
                forward_binding(extract::byte_range(assignment)?, module)?,
            );
        }
    }
    Ok(())
}

/// `exports.name = value`: an identifier exports the declaration it names, a chain ending
/// in a function or class the declaration of its inner assignment, and any other value the
/// property the assignment itself declares.
fn property_export(
    syntax_element: Node<'_>,
    left: Node<'_>,
    source: &str,
    kinds: &EcmaScriptKinds,
) -> Result<Option<SyntaxExportBinding>, RiftError> {
    let property = kinds
        .child(left, EcmaScriptGrammarField::Property)
        .filter(|property| property.kind_id() == kinds.property_identifier);
    let (Some(property), Some((inner, value))) = (property, kinds.assignment_chain(syntax_element))
    else {
        return Ok(None);
    };
    let local = if is_undefined(value, source) {
        None
    } else if value.kind_id() == kinds.identifier {
        Some(value)
    } else if let Some((declared, _)) = kinds.export_definition(inner, source) {
        Some(declared)
    } else {
        Some(property)
    };
    local
        .map(|local| named_binding(syntax_element, local, property))
        .transpose()
}

/// Whether the assignment declares a class or another value under a name a declaration at
/// module scope takes: `var etag = require('etag'); exports.etag = create();` writes two.
/// A function keeps the name it is assigned to.
fn declares_taken_name(
    assignment: Node<'_>,
    binding: &SyntaxExportBinding,
    source: &str,
    kinds: &EcmaScriptKinds,
    names: &BTreeSet<String>,
) -> bool {
    let function = kinds
        .export_definition(assignment, source)
        .is_some_and(|(_, value)| value.kind_id() != kinds.class_expression);
    binding.kind == SyntaxExportKind::Named
        && binding.local == binding.exported
        && !function
        && kinds
            .child(assignment, EcmaScriptGrammarField::Left)
            .and_then(|left| kinds.child(left, EcmaScriptGrammarField::Property))
            .is_some_and(|property| names.contains(text(source, property)))
}
