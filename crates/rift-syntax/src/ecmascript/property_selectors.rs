//! Property selectors in written TypeScript declarations.

use crate::EcmaScriptNodeKind;
mod keyof;

use std::collections::BTreeMap;

use rift_error::errors;
use tree_sitter::{Language, Node, Tree};

use crate::extract::{byte_range, push_named_children};
use crate::{ByteRange, SyntaxLimits, SyntaxSource, failure::RiftError};

use super::parser_for_ranges;

/// The syntax that bounds the index to the written object's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedKeyofBound {
    /// The type parameter declares the bound directly.
    Parameter,
    /// A conditional's true branch provides the bound.
    TrueBranch {
        /// The read of the type parameter in the conditional test.
        key: ByteRange,
    },
}

/// A property selector with its checked written type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedPropertySelector {
    /// A string-literal index names a property of the specified type.
    IndexedAccess {
        /// The written type name.
        owner: ByteRange,
        /// The written property name, excluding its quotes.
        selector: ByteRange,
    },
    /// A literal member of an object indexed through its own checked `keyof` bound.
    KeyofIndexedAccess {
        /// The written object type in the indexed access.
        owner: ByteRange,
        /// The object type stated in the bound.
        bound: ByteRange,
        /// The read of the index type parameter.
        key: ByteRange,
        /// The declaration of the index type parameter.
        parameter: ByteRange,
        /// The source of the checked bound.
        proof: CheckedKeyofBound,
        /// The property name, excluding its quotes.
        member: ByteRange,
        /// The complete literal at the final index, including its quotes.
        selector: ByteRange,
    },
    /// A destructured parameter names a property in its own object annotation.
    DestructuredParameter {
        /// The written property selector, before any binding alias.
        selector: ByteRange,
        /// The name of the declared property in the annotation.
        property: ByteRange,
    },
}

struct Kinds {
    indexed: u16,
    owners: [u16; 2],
    literal: u16,
    string: u16,
    fragment: u16,
    parameters: ParameterKinds,
    keyof: keyof::Kinds,
}

impl Kinds {
    fn resolve(grammar: &Language) -> Self {
        let named = |kind| grammar.id_for_node_kind(kind, true);
        Self {
            indexed: named(EcmaScriptNodeKind::LookupType.as_str()),
            owners: [
                named(EcmaScriptNodeKind::TypeIdentifier.as_str()),
                named(EcmaScriptNodeKind::NestedTypeIdentifier.as_str()),
            ],
            literal: named(EcmaScriptNodeKind::LiteralType.as_str()),
            string: named(EcmaScriptNodeKind::String.as_str()),
            fragment: named(EcmaScriptNodeKind::StringFragment.as_str()),
            parameters: ParameterKinds::resolve(grammar),
            keyof: keyof::Kinds::resolve(grammar),
        }
    }

    fn indexed<'tree>(
        &self,
        indexed: Node<'tree>,
    ) -> Option<(Node<'tree>, Node<'tree>, Node<'tree>)> {
        let mut cursor = indexed.walk();
        let mut parts = indexed
            .named_children(&mut cursor)
            .filter(|node| !node.is_extra());
        let owner = parts.next()?;
        let literal = parts.next().filter(|node| node.kind_id() == self.literal)?;
        if parts.next().is_some() {
            return None;
        }
        let string = literal
            .named_child(0)
            .filter(|node| node.kind_id() == self.string)?;
        let fragment = string
            .named_child(0)
            .filter(|node| node.kind_id() == self.fragment)?;
        // One source fragment states the name without decoding an escape sequence.
        (string.named_child_count() == 1 && !fragment.is_missing())
            .then_some((owner, string, fragment))
    }
}

struct ParameterKinds {
    declarations: [u16; 2],
    object_pattern: u16,
    object_type: u16,
    property_signature: u16,
    property_identifier: u16,
    shorthand: u16,
    pair: u16,
    pattern: u16,
    annotation: u16,
    name: u16,
    key: u16,
}

impl ParameterKinds {
    fn resolve(grammar: &Language) -> Self {
        let named = |kind| grammar.id_for_node_kind(kind, true);
        let field = |name| {
            grammar
                .field_id_for_name(name)
                .expect("TypeScript field")
                .get()
        };
        Self {
            declarations: [
                named(EcmaScriptNodeKind::RequiredParameter.as_str()),
                named(EcmaScriptNodeKind::OptionalParameter.as_str()),
            ],
            object_pattern: named(EcmaScriptNodeKind::ObjectPattern.as_str()),
            object_type: named(EcmaScriptNodeKind::ObjectType.as_str()),
            property_signature: named(EcmaScriptNodeKind::PropertySignature.as_str()),
            property_identifier: named(EcmaScriptNodeKind::PropertyIdentifier.as_str()),
            shorthand: named(EcmaScriptNodeKind::ShorthandPropertyIdentifierPattern.as_str()),
            pair: named(EcmaScriptNodeKind::PairPattern.as_str()),
            pattern: field("pattern"),
            annotation: field("type"),
            name: field("name"),
            key: field("key"),
        }
    }

    fn append(
        &self,
        declaration: Node<'_>,
        source: &str,
        selected: &mut Vec<CheckedPropertySelector>,
    ) -> Result<(), RiftError> {
        let Some(pattern) = declaration
            .child_by_field_id(self.pattern)
            .filter(|node| node.kind_id() == self.object_pattern)
        else {
            return Ok(());
        };
        let Some(annotation) = declaration.child_by_field_id(self.annotation) else {
            return Ok(());
        };
        let mut cursor = annotation.walk();
        let Some(object) = annotation
            .named_children(&mut cursor)
            .find(|node| !node.is_extra())
            .filter(|node| node.kind_id() == self.object_type)
        else {
            return Ok(());
        };
        let mut properties = BTreeMap::new();
        let mut cursor = object.walk();
        for property in object
            .named_children(&mut cursor)
            .filter(|node| node.kind_id() == self.property_signature)
        {
            if let Some(name) = property
                .child_by_field_id(self.name)
                .filter(|node| node.kind_id() == self.property_identifier)
                && let Some(written) = source.get(name.byte_range())
            {
                properties
                    .entry(written)
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(name));
            }
        }
        let mut cursor = pattern.walk();
        for element in pattern.named_children(&mut cursor) {
            let selector = if element.kind_id() == self.shorthand {
                Some(element)
            } else if element.kind_id() == self.pair {
                element
                    .child_by_field_id(self.key)
                    .filter(|node| node.kind_id() == self.property_identifier)
            } else {
                None
            };
            if let Some(selector) = selector
                && let Some(written) = source.get(selector.byte_range())
                && let Some(Some(property)) = properties.get(written)
            {
                selected.push(CheckedPropertySelector::DestructuredParameter {
                    selector: byte_range(selector)?,
                    property: byte_range(*property)?,
                });
            }
        }
        Ok(())
    }
}

pub(crate) fn check(
    grammar: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
) -> Result<Vec<CheckedPropertySelector>, RiftError> {
    let tree = parse(grammar, source, limits)?;
    let root = tree.root_node();
    if root.has_error() {
        return Ok(Vec::new());
    }
    let kinds = Kinds::resolve(grammar);
    let mut cursor = root.walk();
    let mut pending = vec![(root, 0)];
    let mut visited = 0;
    let mut selected = Vec::new();
    while let Some((node, depth)) = pending.pop() {
        visited += 1;
        if !limits.accepts_depth(depth)
            || !limits.accepts_rows(visited + pending.len() + node.named_child_count())
        {
            return Ok(Vec::new());
        }
        if node.kind_id() == kinds.indexed
            && let Some((owner, selector, member)) = kinds.indexed(node)
        {
            if kinds.owners.contains(&owner.kind_id()) {
                selected.push(CheckedPropertySelector::IndexedAccess {
                    owner: byte_range(owner)?,
                    selector: byte_range(member)?,
                });
            } else if owner.kind_id() == kinds.indexed {
                selected.extend(kinds.keyof.select(
                    owner,
                    selector,
                    member,
                    source.text,
                    limits.ancestor_steps(root),
                )?);
            }
        } else if kinds.parameters.declarations.contains(&node.kind_id()) {
            kinds.parameters.append(node, source.text, &mut selected)?;
        }
        push_named_children(&mut pending, &mut cursor, node, |child| (child, depth + 1));
    }
    Ok(selected)
}

pub(crate) fn closed_keyof_members(
    grammar: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    owner: ByteRange,
    member: &str,
) -> Result<Option<Vec<ByteRange>>, RiftError> {
    let tree = parse(grammar, source, limits)?;
    let root = tree.root_node();
    if root.has_error() {
        return Ok(None);
    }
    keyof::Kinds::resolve(grammar).closed_members(root, owner, member, source.text, limits)
}

fn parse(
    grammar: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
) -> Result<Tree, RiftError> {
    limits.admit_source(source)?;
    let mut parser = parser_for_ranges(grammar, &[])?;
    crate::held_tree::parse(&mut parser, source.text, limits, None)
        .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())
}
