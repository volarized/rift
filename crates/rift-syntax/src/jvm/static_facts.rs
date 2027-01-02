//! Calls, imports and inheritance captured by the retained JVM extraction walk.

use rift_error::RiftError;
use rift_protocol::read::EdgeKind;
use tree_sitter::Node;

use super::grammar::{Field, Keyword, Kinds, NodeKind};
use super::{JvmLanguage, Rules};
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{
    HeritageEdge, StaticBinding, StaticBindingKind, StaticCall, StaticCallee, StaticFactsParts,
};

/// Only ancestors that change how a call is interpreted need a stack entry.
#[derive(Clone, Copy)]
enum Scope {
    Ordinary,
    Annotation,
    Implicit,
    Object(usize),
}

pub(crate) struct CallScopes {
    language: JvmLanguage,
    stack: Vec<(usize, Scope)>,
}

impl CallScopes {
    pub(crate) fn new(language: JvmLanguage) -> Self {
        Self {
            language,
            stack: Vec::new(),
        }
    }

    fn current(&self) -> Scope {
        self.stack
            .last()
            .map_or(Scope::Ordinary, |&(_, scope)| scope)
    }

    pub(crate) fn enter(&mut self, visited: Visited<'_, '_>, depth: usize) {
        while self.stack.last().is_some_and(|(level, _)| *level >= depth) {
            self.stack.pop();
        }
        let outer = self.current();
        if matches!(outer, Scope::Annotation) {
            return;
        }
        let kinds = Kinds::for_language(self.language);
        let node = visited.syntax_element();
        let scope = match kinds.kind(node) {
            Some(NodeKind::Annotation) => Scope::Annotation,
            _ if self.language != JvmLanguage::Kotlin => return,
            Some(NodeKind::Lambda) => Scope::Implicit,
            Some(NodeKind::Function | NodeKind::Property | NodeKind::AnonymousFunction)
                if kinds.token(node, Keyword::Dot).is_some() =>
            {
                Scope::Implicit
            }
            Some(NodeKind::Class | NodeKind::Object | NodeKind::Companion) => Scope::Ordinary,
            // Delegation arguments still use the enclosing receiver. Only the
            // object body introduces the anonymous object's receiver.
            Some(NodeKind::ClassBody) if !matches!(outer, Scope::Ordinary) => {
                let Some(owner) = visited.parent().filter(|parent| {
                    kinds.kind(parent.syntax_element()) == Some(NodeKind::AnonymousClass)
                }) else {
                    return;
                };
                Scope::Object(owner.position())
            }
            _ => return,
        };
        self.stack.push((depth, scope));
    }
}

pub(crate) fn record(
    scopes: &CallScopes,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let language = scopes.language;
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    match kinds.kind(node) {
        Some(NodeKind::Call | NodeKind::ConstructorCall) => {
            let scope = scopes.current();
            if !matches!(scope, Scope::Annotation) {
                record_call(language, scope, visited, facts)?;
            }
        }
        Some(NodeKind::Method | NodeKind::Function) => {
            record_parameter_types(language, visited, facts)?;
        }
        Some(NodeKind::IsExpression | NodeKind::AsExpression | NodeKind::TypeTest) => {
            record_type_test(language, visited, facts)?;
        }
        Some(NodeKind::Import) => {
            record_import(language, visited, facts)?;
        }
        Some(
            NodeKind::Superclass
            | NodeKind::Interfaces
            | NodeKind::ExtendedInterfaces
            | NodeKind::Delegation,
        ) => {
            record_supertypes(language, visited, facts)?;
        }
        Some(
            NodeKind::Parameter
            | NodeKind::ClassParameter
            | NodeKind::Variable
            | NodeKind::SpreadParameter
            | NodeKind::Catch
            | NodeKind::Loop
            | NodeKind::LocalBinding
            | NodeKind::InstanceOf
            | NodeKind::PatternVariable
            | NodeKind::Identifier,
        ) => {
            capture_binding(language, visited, facts)?;
        }
        _ => {}
    }
    Ok(())
}

/// Records a call or constructor call, unless an annotation holds it.
fn record_call(
    language: JvmLanguage,
    scope: Scope,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    let constructor = kinds.kind(node) == Some(NodeKind::ConstructorCall);
    if constructor
        && kinds.child(node, NodeKind::ClassBody).is_some()
        && let Some(from) = Rules::new(language).name_node(node)
        && let Some(target) = kinds
            .field(node, Field::Type)
            .and_then(|node| type_name(kinds, node))
    {
        facts.heritage_edges.push(HeritageEdge {
            from: byte_range(from)?,
            target: byte_range(target)?,
            kind: EdgeKind::Extends,
        });
    }
    let name = kinds
        .field(
            node,
            if constructor {
                Field::Type
            } else {
                Field::Name
            },
        )
        .or_else(|| first(node));
    if let Some(name) = name {
        let receiver = kinds.field(node, Field::Object);
        let member = if kinds.kind(name) == Some(NodeKind::MemberAccess) {
            last(kinds, name).zip(first(name))
        } else {
            receiver.map(|receiver| (name, receiver))
        };
        let callee = if constructor {
            StaticCallee::Constructor
        } else if let Some((member, receiver)) = member {
            StaticCallee::Member {
                receiver: byte_range(receiver)?,
                member: byte_range(member)?,
            }
        } else if kinds.kind(name) == Some(NodeKind::Identifier) {
            StaticCallee::Direct
        } else {
            StaticCallee::Unsupported
        };
        let callee = if matches!(scope, Scope::Implicit | Scope::Object(_))
            && (matches!(callee, StaticCallee::Direct)
                || member.is_some_and(|(_, receiver)| {
                    kinds.keyword(receiver) == Some(Keyword::This)
                        || kinds.token(receiver, Keyword::This).is_some()
                })) {
            if let Scope::Object(owner) = scope {
                StaticCallee::JvmObject {
                    owner: byte_range(visited.enclosing(owner).syntax_element())?,
                    member: byte_range(member.map_or(name, |(member, _)| member))?,
                }
            } else {
                StaticCallee::Unsupported
            }
        } else {
            callee
        };
        if let Some(arguments) = kinds.child(node, NodeKind::Arguments) {
            let ranges = arguments
                .named_children(&mut arguments.walk())
                .filter(|child| !child.is_extra())
                .map(byte_range)
                .collect::<Result<Vec<_>, _>>()?;
            facts.jvm_arguments.push((byte_range(node)?, ranges));
        }
        facts.calls.push(StaticCall {
            range: byte_range(node)?,
            callee_range: match member {
                Some((member, receiver)) => crate::ByteRange {
                    start: byte_range(receiver)?.start,
                    end: byte_range(member)?.end,
                },
                None => byte_range(name)?,
            },
            callee,
        });
    }
    Ok(())
}

/// Java permits dimensions on both the type and the individual declarator.
/// Count direct brackets only, excluding any in annotations or initializers.
fn declared_type(
    language: JvmLanguage,
    declarator: Node<'_>,
    target: Node<'_>,
) -> Result<crate::JvmParameter, RiftError> {
    if language != JvmLanguage::Java {
        return Ok((byte_range(target)?, 0));
    }
    let dimensions = |node: Node<'_>| {
        node.child_by_field_name("dimensions").map_or(0, |array| {
            array
                .children(&mut array.walk())
                .filter(|token| token.kind() == "[")
                .count()
        })
    };
    let base = target.child_by_field_name("element").unwrap_or(target);
    Ok((
        byte_range(base)?,
        dimensions(target) + dimensions(declarator),
    ))
}

/// Records the written type of each parameter of a method, if every parameter has one.
fn record_parameter_types(
    language: JvmLanguage,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    if let Some(parameters) = kinds
        .field(node, Field::Parameters)
        .or_else(|| kinds.child(node, NodeKind::Parameters))
    {
        let mut types = Some(Vec::new());
        for parameter in parameters
            .named_children(&mut parameters.walk())
            .filter(|child| !child.is_extra())
        {
            if kinds.kind(parameter) == Some(NodeKind::Parameter)
                && let Some(target) = kinds
                    .field(parameter, Field::Type)
                    .or_else(|| kinds.child(parameter, NodeKind::Type))
            {
                if let Some(types) = types.as_mut() {
                    types.push(declared_type(language, parameter, target)?);
                }
            } else {
                types = None;
            }
        }
        if let Some(types) = types {
            facts.jvm_methods.push((byte_range(node)?, types));
        }
    }
    Ok(())
}

/// Records a name that a type test or cast narrows, so its written type does not count after it.
fn record_type_test(
    language: JvmLanguage,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    let scope = binding_scope(kinds, node);
    let value = if kinds.kind(node) == Some(NodeKind::TypeTest) {
        scope
            .filter(|scope| kinds.kind(*scope) == Some(NodeKind::When))
            .and_then(|scope| kinds.child(scope, NodeKind::WhenSubject))
            .and_then(|subject| {
                kinds
                    .child(subject, NodeKind::Variable)
                    .and_then(|variable| Rules::new(language).name_node(variable))
                    .or_else(|| first(subject))
            })
    } else {
        first(node)
    };
    let name = value.and_then(|value| match kinds.kind(value) {
        Some(NodeKind::Identifier) => Some(value),
        Some(NodeKind::MemberAccess)
            if first(value)
                .is_some_and(|receiver| kinds.token(receiver, Keyword::This).is_some()) =>
        {
            last(kinds, value)
        }
        _ => None,
    });
    if let Some(name) = name
        && let Some(scope) = scope
    {
        facts.bindings.push(StaticBinding {
            name: byte_range(name)?,
            scope: byte_range(scope)?,
            available_from: byte_range(node)?.end,
            kind: StaticBindingKind::Local,
        });
    }
    Ok(())
}

/// Records the name an import binds in its file.
fn record_import(
    language: JvmLanguage,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    let target = kinds
        .child(node, NodeKind::QualifiedName)
        .or_else(|| kinds.child(node, NodeKind::Identifier));
    if let Some(target) = target {
        let star = kinds.child(node, NodeKind::Star).is_some()
            || kinds.token(node, Keyword::Star).is_some();
        let name = kinds
            .child(node, NodeKind::Identifier)
            .filter(|alias| alias.start_byte() > target.end_byte())
            .or_else(|| last(kinds, target))
            .unwrap_or(target);
        let scope = visited.parent().map_or(node, Visited::syntax_element);
        facts.bindings.push(StaticBinding {
            name: byte_range(name)?,
            scope: byte_range(scope)?,
            available_from: byte_range(scope)?.start,
            kind: StaticBindingKind::JvmImport {
                target: byte_range(target)?,
                star,
                member: kinds.token(node, Keyword::Static).is_some(),
            },
        });
    }
    Ok(())
}

/// Records the types a class or interface is declared to extend or implement.
fn record_supertypes(
    language: JvmLanguage,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    let mut owner = visited.parent();
    while let Some(parent) = owner {
        let declaration = parent.syntax_element();
        if matches!(
            kinds.kind(declaration),
            Some(
                NodeKind::Class
                    | NodeKind::Interface
                    | NodeKind::Record
                    | NodeKind::Enum
                    | NodeKind::Object
                    | NodeKind::Companion
                    | NodeKind::AnonymousClass
            )
        ) {
            if let Some(from) = Rules::new(language).name_node(declaration) {
                let edge = if kinds.kind(node) == Some(NodeKind::Interfaces) {
                    EdgeKind::Implements
                } else {
                    EdgeKind::Extends
                };
                let mut targets = Vec::new();
                for target in node.named_children(&mut node.walk()) {
                    if kinds.kind(target) == Some(NodeKind::TypeList) {
                        targets.extend(target.named_children(&mut target.walk()));
                    } else if kinds.kind(target) != Some(NodeKind::Annotation) {
                        targets.push(target);
                    }
                }
                for target in targets {
                    if let Some(target) = type_name(kinds, target) {
                        facts.heritage_edges.push(HeritageEdge {
                            from: byte_range(from)?,
                            target: byte_range(target)?,
                            kind: edge,
                        });
                    }
                }
            }
            break;
        }
        owner = parent.parent();
    }
    Ok(())
}

fn first(node: Node<'_>) -> Option<Node<'_>> {
    node.named_children(&mut node.walk())
        .find(|child| !child.is_extra() && !child.is_missing())
}

fn last<'tree>(kinds: &Kinds, node: Node<'tree>) -> Option<Node<'tree>> {
    if matches!(
        kinds.kind(node),
        Some(NodeKind::Identifier | NodeKind::TypeIdentifier)
    ) {
        return Some(node);
    }
    node.named_children(&mut node.walk())
        .filter(|child| {
            matches!(
                kinds.kind(*child),
                Some(NodeKind::Identifier | NodeKind::TypeIdentifier)
            )
        })
        .last()
}

fn type_name<'tree>(kinds: &Kinds, mut node: Node<'tree>) -> Option<Node<'tree>> {
    // These grammar wrappers nest at most once around the written type.
    for _ in 0..4 {
        match kinds.kind(node) {
            Some(
                NodeKind::GenericType | NodeKind::ConstructorCall | NodeKind::ExplicitDelegation,
            ) => node = first(node)?,
            Some(NodeKind::Type | NodeKind::TypeIdentifier | NodeKind::Identifier) => {
                return Some(node);
            }
            _ => return None,
        }
    }
    None
}

fn binding_type<'tree>(
    kinds: &Kinds,
    node: Node<'tree>,
    parent: Option<Node<'tree>>,
) -> Option<Node<'tree>> {
    let inferred = || {
        let parent = parent.filter(|parent| kinds.kind(*parent) == Some(NodeKind::Property))?;
        let value = kinds.child(parent, NodeKind::Call)?;
        first(value)
    };
    if matches!(
        kinds.kind(node),
        Some(NodeKind::InstanceOf | NodeKind::PatternVariable)
    ) {
        return None;
    }
    kinds
        .field(node, Field::Type)
        .or_else(|| kinds.child(node, NodeKind::Type))
        .or_else(|| kinds.child(node, NodeKind::CatchType).and_then(first))
        .or_else(|| parent.and_then(|parent| kinds.field(parent, Field::Type)))
        .or_else(|| {
            parent
                .filter(|parent| kinds.kind(*parent) == Some(NodeKind::Accessor))
                .and_then(|accessor| accessor.parent())
                .and_then(|property| kinds.child(property, NodeKind::Variable))
                .and_then(|variable| {
                    kinds
                        .field(variable, Field::Type)
                        .or_else(|| kinds.child(variable, NodeKind::Type))
                })
        })
        .or_else(inferred)
}

fn capture_binding(
    language: JvmLanguage,
    visited: Visited<'_, '_>,
    facts: &mut StaticFactsParts,
) -> Result<(), RiftError> {
    let kinds = Kinds::for_language(language);
    let node = visited.syntax_element();
    let parent = visited.parent().map(Visited::syntax_element);
    if kinds.kind(node) == Some(NodeKind::Identifier)
        && !parent.is_some_and(|parent| {
            matches!(
                kinds.kind(parent),
                Some(NodeKind::LambdaParameters | NodeKind::Accessor)
            ) || (kinds.kind(parent) == Some(NodeKind::Lambda)
                && kinds.field(parent, Field::Parameters) == Some(node))
        })
    {
        return Ok(());
    }
    let Some(name) = Rules::new(language).name_node(node) else {
        return Ok(());
    };
    let Some(scope) = binding_scope(kinds, node) else {
        return Ok(());
    };
    let target = binding_type(kinds, node, parent);
    let member = matches!(
        kinds.kind(scope),
        Some(
            NodeKind::Class
                | NodeKind::Interface
                | NodeKind::AnnotationType
                | NodeKind::Record
                | NodeKind::Enum
                | NodeKind::Object
                | NodeKind::Companion
                | NodeKind::Root
        )
    );
    let mut scope_range = byte_range(scope)?;
    if kinds.kind(scope) == Some(NodeKind::Try)
        && let Some(body) = kinds.field(scope, Field::Body)
    {
        scope_range.end = byte_range(body)?.end;
    }
    facts.bindings.push(StaticBinding {
        name: byte_range(name)?,
        scope: scope_range,
        available_from: if member {
            scope_range.start
        } else if matches!(kinds.kind(scope), Some(NodeKind::Loop | NodeKind::Catch)) {
            kinds
                .token(scope, Keyword::CloseParen)
                .map(byte_range)
                .transpose()?
                .map_or(scope_range.end, |end| end.end)
        } else if language == JvmLanguage::Kotlin {
            let declaration = parent
                .filter(|parent| kinds.kind(*parent) == Some(NodeKind::Property))
                .unwrap_or(node);
            byte_range(declaration)?.end
        } else {
            byte_range(name)?.end
        },
        kind: match target {
            Some(target) => {
                let (target, rank) = declared_type(language, node, target)?;
                StaticBindingKind::JvmReceiver { target, rank }
            }
            None => StaticBindingKind::Local,
        },
    });
    Ok(())
}

fn binding_scope<'tree>(kinds: &Kinds, node: Node<'tree>) -> Option<Node<'tree>> {
    if matches!(
        kinds.kind(node),
        Some(NodeKind::Catch | NodeKind::Loop | NodeKind::For)
    ) {
        return Some(node);
    }
    let mut scope = node.parent();
    while let Some(parent) = scope {
        if matches!(
            kinds.kind(parent),
            Some(
                NodeKind::Method
                    | NodeKind::Function
                    | NodeKind::AnonymousFunction
                    | NodeKind::Constructor
                    | NodeKind::Class
                    | NodeKind::Interface
                    | NodeKind::AnnotationType
                    | NodeKind::Record
                    | NodeKind::Enum
                    | NodeKind::Object
                    | NodeKind::Companion
                    | NodeKind::AnonymousClass
                    | NodeKind::Lambda
                    | NodeKind::Catch
                    | NodeKind::Accessor
                    | NodeKind::When
                    | NodeKind::For
                    | NodeKind::Loop
                    | NodeKind::Try
                    | NodeKind::Block
                    | NodeKind::Body
                    | NodeKind::Root
            )
        ) {
            return Some(parent);
        }
        scope = parent.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::StaticFactsParts;
    use crate::ByteRange;
    #[test]
    fn jvm_signatures_round_trip_only_with_the_parameter_rank() {
        let range = ByteRange { start: 0, end: 1 };
        let parts = StaticFactsParts {
            jvm_methods: vec![(range, vec![(range, 1)])],
            ..StaticFactsParts::default()
        };
        let mut wire = serde_json::to_value(&parts).expect("signature");
        assert_eq!(
            serde_json::from_value::<StaticFactsParts>(wire.clone()).expect("ranked parameter"),
            parts
        );
        wire["jvm_methods"] = serde_json::json!([[range, [range]]]);
        assert!(serde_json::from_value::<StaticFactsParts>(wire).is_err());
    }
}
