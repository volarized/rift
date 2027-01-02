//! Paths from pattern bindings to the values or annotations they select from.

use std::collections::BTreeMap;

use rift_error::RiftError;
use tree_sitter::Node;

use super::{Kinds, StaticFactsParts};
use crate::extract::byte_range;
use crate::extract::{Moved, Place};
use crate::{ByteRange, RustGrammarSyntaxKind as K};

impl Moved for StaticRustPatternSource {
    fn moved(self, place: Place) -> Option<Self> {
        Some(match self {
            Self::Value(range) => Self::Value(range.moved(place)?),
            Self::Type(range) => Self::Type(range.moved(place)?),
        })
    }
}

impl Moved for StaticRustPatternStep {
    fn moved(self, place: Place) -> Option<Self> {
        Some(match self {
            Self::Alternative {
                pattern,
                branch,
                count,
            } => Self::Alternative {
                pattern: pattern.moved(place)?,
                branch: branch.moved(place)?,
                count,
            },
            Self::Payload {
                position,
                visibility,
            } => Self::Payload {
                position,
                visibility: visibility.moved(place)?,
            },
            Self::Constructor(range) => Self::Constructor(range.moved(place)?),
            Self::Field(range) => Self::Field(range.moved(place)?),
            other => other,
        })
    }
}

/// A selection made by a Rust pattern, in order from its outside to a bound name.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum StaticRustPatternStep {
    /// An element yielded by a for loop.
    Iterate,
    /// One branch of an or-pattern, whose alternatives must bind the same names.
    Alternative {
        /// The entire or-pattern.
        pattern: ByteRange,
        /// The alternative containing this binding.
        branch: ByteRange,
        /// The number of alternatives in the pattern.
        count: u32,
    },
    /// An ordered constructor field retained at its declaration.
    Payload {
        /// The field position in its constructor.
        position: u32,
        /// The visibility modifier, when present.
        visibility: Option<ByteRange>,
    },
    /// Selects a tuple element, counting from either end around `..`.
    Tuple {
        /// The zero-based position from the selected end.
        position: u32,
        /// Whether the element follows `..` and is counted from the end.
        from_end: bool,
    },
    /// Selects a constructor before its fields.
    Constructor(ByteRange),
    /// Selects a named field of the preceding constructor.
    Field(ByteRange),
    /// Matches an explicit reference pattern.
    Reference,
    /// Binds by shared reference.
    Ref,
    /// Binds by mutable reference.
    RefMut,
    /// An explicit mutable binding uses the move binding mode.
    Mut,
}

/// The source selected by a pattern.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum StaticRustPatternSource {
    /// A written expression.
    Value(ByteRange),
    /// A complete annotation, including references and type arguments.
    Type(ByteRange),
}

/// One path to a canonical binding. Or-pattern alternatives retain separate paths.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct StaticRustPatternBinding {
    /// The physical name of the canonical declaration.
    pub name: ByteRange,
    /// Whether this name is introduced by a conditional or destructuring pattern.
    pub is_pattern: bool,
    /// The value or annotation the pattern selects from.
    pub source: StaticRustPatternSource,
    /// Selections from that source to this name.
    pub steps: Vec<StaticRustPatternStep>,
}

impl StaticRustPatternBinding {
    pub(in crate::static_analysis) fn valid(
        &self,
        valid: &impl Fn(ByteRange) -> bool,
        limit: usize,
    ) -> bool {
        use StaticRustPatternStep::{Constructor, Field};
        let source = match self.source {
            StaticRustPatternSource::Value(range) | StaticRustPatternSource::Type(range) => range,
        };
        valid(self.name)
            && valid(source)
            && self.steps.len() <= limit
            && self.steps.iter().all(|step| match step {
                StaticRustPatternStep::Payload { visibility, .. } => visibility.is_none_or(valid),
                Constructor(range) | Field(range) => valid(*range),
                StaticRustPatternStep::Alternative {
                    pattern,
                    branch,
                    count,
                } => valid(*pattern) && valid(*branch) && pattern.encloses(*branch) && *count > 0,
                _ => true,
            })
    }
}

impl Kinds {
    pub(super) fn record_pattern_values(
        &self,
        element: Node<'_>,
        source: &str,
        bindings_start: usize,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        self.record_payloads(element, facts)?;
        if ![
            self.let_declaration,
            self.parameter,
            self.conditional[0],
            self.conditional[1],
            self.conditional[2],
        ]
        .contains(&element.kind_id())
            || element.has_error()
        {
            return Ok(());
        }
        let Some(pattern) = element.child_by_field_id(self.pattern) else {
            return Ok(());
        };
        let value = if let Some(annotation) = element.child_by_field_id(self.value_type) {
            StaticRustPatternSource::Type(byte_range(annotation)?)
        } else {
            let value = if element.kind_id() == self.conditional[1] {
                element
                    .parent()
                    .and_then(|block| block.parent())
                    .and_then(|matched| matched.child_by_field_id(self.value))
            } else {
                element.child_by_field_id(self.value)
            };
            let Some(value) = value else {
                return Ok(());
            };
            StaticRustPatternSource::Value(byte_range(value)?)
        };
        self.pattern_values(element, pattern, value, source, bindings_start, facts)
    }

    pub(super) fn pattern_values(
        &self,
        element: Node<'_>,
        pattern: Node<'_>,
        value: StaticRustPatternSource,
        source: &str,
        bindings_start: usize,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let names = facts.bindings[bindings_start..]
            .iter()
            .filter_map(|binding| {
                let start = usize::try_from(binding.name.start).ok()?;
                let end = usize::try_from(binding.name.end).ok()?;
                Some((source.get(start..end)?, binding.name))
            })
            .collect::<BTreeMap<_, _>>();
        let steps = if element.kind_id() == self.conditional[2] {
            vec![StaticRustPatternStep::Iterate]
        } else {
            Vec::new()
        };
        let mut pending = vec![(pattern, steps)];
        let mut rows = Vec::new();
        while let Some((node, steps)) = pending.pop() {
            if node.kind_id() == self.edge_macro {
                return Ok(());
            }
            if [self.identifier, self.shorthand_field].contains(&node.kind_id()) {
                let name = source.get(node.byte_range());
                if let Some(&name) = name.and_then(|name| names.get(name)) {
                    rows.push(StaticRustPatternBinding {
                        name,
                        is_pattern: pattern.kind_id() != self.identifier
                            || self.conditional[..3].contains(&element.kind_id()),
                        source: value,
                        steps,
                    });
                }
            } else {
                self.pattern_children(node, steps, &mut pending)?;
            }
        }
        facts.rust_pattern_bindings.extend(rows);
        Ok(())
    }

    fn record_payloads(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        // The named field itself can supply a receiver. Only its head, through
        // references and grouping parentheses, names a declaration. The full
        // annotation remains available for indexing, iteration and patterns.
        if element.kind_id() == self.field_declaration {
            if let Some(name) = element.child_by_field_id(self.name)
                && let Some(head) = element
                    .child_by_field_id(self.value_type)
                    .and_then(|ty| self.named_type(ty))
                && [self.type_identifier, self.scoped_type_identifier].contains(&head.kind_id())
            {
                facts.rust_pattern_bindings.push(StaticRustPatternBinding {
                    name: byte_range(name)?,
                    is_pattern: false,
                    source: StaticRustPatternSource::Type(byte_range(head)?),
                    steps: Vec::new(),
                });
            }
            return Ok(());
        }
        if self.functions[..2].contains(&element.kind_id()) {
            if let Some((name, annotation)) = element
                .child_by_field_id(self.name)
                .zip(element.child_by_field_id(self.return_type))
            {
                facts.rust_pattern_bindings.push(StaticRustPatternBinding {
                    name: byte_range(name)?,
                    is_pattern: false,
                    source: StaticRustPatternSource::Type(byte_range(annotation)?),
                    steps: Vec::new(),
                });
            }
            return Ok(());
        }
        if !matches!(
            K::from_id(element.kind_id()),
            Some(K::StructItem | K::EnumVariant)
        ) {
            return Ok(());
        }
        let Some(name) = element.child_by_field_id(self.name) else {
            return Ok(());
        };
        let Some(fields) = element
            .child_by_field_id(self.body)
            .filter(|body| body.kind_id() == self.tuple_fields)
        else {
            return Ok(());
        };
        let mut position = 0;
        let mut rows = Vec::new();
        let mut visibility = None;
        for field in fields.named_children(&mut fields.walk()) {
            if field.kind_id() == self.visibility_modifier {
                visibility = Some(byte_range(field)?);
                continue;
            }
            if field.is_extra() {
                continue;
            }
            if field.kind_id() == self.attribute {
                return Ok(());
            }
            rows.push(StaticRustPatternBinding {
                name: byte_range(name)?,
                is_pattern: false,
                source: StaticRustPatternSource::Type(byte_range(field)?),
                steps: vec![StaticRustPatternStep::Payload {
                    position,
                    visibility: visibility.take(),
                }],
            });
            position += 1;
        }
        facts.rust_pattern_bindings.extend(rows);
        Ok(())
    }

    fn pattern_field<'tree>(
        &self,
        node: Node<'tree>,
        mut steps: Vec<StaticRustPatternStep>,
        pending: &mut Vec<(Node<'tree>, Vec<StaticRustPatternStep>)>,
    ) -> Result<(), RiftError> {
        use StaticRustPatternStep as S;
        let Some(name) = node.child_by_field_id(self.name) else {
            return Ok(());
        };
        steps.push(S::Field(byte_range(name)?));
        let by_ref = node
            .children(&mut node.walk())
            .any(|child| child.kind_id() == K::RefToken.id());
        let mutable = node
            .named_children(&mut node.walk())
            .any(|child| child.kind_id() == self.mutable_specifier);
        if by_ref {
            steps.push(if mutable { S::RefMut } else { S::Ref });
        } else if mutable {
            steps.push(S::Mut);
        }
        if let Some(pattern) = node.child_by_field_id(self.pattern) {
            pending.push((pattern, steps));
        } else {
            pending.push((name, steps));
        }
        Ok(())
    }

    fn pattern_children<'tree>(
        &self,
        node: Node<'tree>,
        mut steps: Vec<StaticRustPatternStep>,
        pending: &mut Vec<(Node<'tree>, Vec<StaticRustPatternStep>)>,
    ) -> Result<(), RiftError> {
        use StaticRustPatternStep as S;
        let kind = K::from_id(node.kind_id());
        let constructor = node.child_by_field_id(self.value_type);
        if matches!(kind, Some(K::TupleStructPattern | K::StructPattern)) {
            let Some(path) = constructor else {
                return Ok(());
            };
            steps.push(S::Constructor(byte_range(path)?));
        } else if kind == Some(K::FieldPattern) {
            return self.pattern_field(node, steps, pending);
        } else if matches!(
            kind,
            Some(K::RefPattern | K::MutPattern | K::ReferencePattern)
        ) {
            let inner = node
                .named_children(&mut node.walk())
                .find(|child| !child.is_extra());
            if kind == Some(K::RefPattern)
                && inner.is_some_and(|inner| inner.kind_id() == K::MutPattern.id())
            {
                steps.push(S::RefMut);
                for child in inner
                    .into_iter()
                    .flat_map(|inner| inner.named_children(&mut inner.walk()).collect::<Vec<_>>())
                    .filter(|child| child.kind_id() != self.mutable_specifier)
                {
                    pending.push((child, steps.clone()));
                }
                return Ok(());
            }
            let mutable = node
                .named_children(&mut node.walk())
                .any(|child| child.kind_id() == self.mutable_specifier);
            steps.push(match kind {
                Some(K::ReferencePattern) => S::Reference,
                Some(K::MutPattern) => S::Mut,
                _ if mutable => S::RefMut,
                _ => S::Ref,
            });
        } else if !matches!(
            kind,
            Some(K::MatchPattern | K::OrPattern | K::TuplePattern | K::CapturedPattern)
        ) {
            return Ok(());
        }
        let children = node
            .children(&mut node.walk())
            .filter(|child| {
                (child.is_named() || child.kind_id() == K::Wildcard.id())
                    && !child.is_extra()
                    && Some(*child) != constructor
                    && Some(*child) != node.child_by_field_id(self.condition)
                    && child.kind_id() != self.mutable_specifier
            })
            .collect::<Vec<_>>();
        let rest = children
            .iter()
            .position(|child| child.kind_id() == K::RemainingFieldPattern.id());
        for (at, child) in children.iter().enumerate() {
            let mut steps = steps.clone();
            if kind == Some(K::OrPattern) {
                let Ok(count) = u32::try_from(children.len()) else {
                    return Ok(());
                };
                steps.push(S::Alternative {
                    pattern: byte_range(node)?,
                    branch: byte_range(*child)?,
                    count,
                });
            }
            if matches!(kind, Some(K::TuplePattern | K::TupleStructPattern)) {
                let from_end = rest.is_some_and(|rest| rest < at);
                let position = if from_end {
                    children.len() - at - 1
                } else {
                    at
                };
                let Ok(position) = u32::try_from(position) else {
                    return Ok(());
                };
                steps.push(S::Tuple { position, from_end });
            }
            pending.push((*child, steps));
        }
        Ok(())
    }
}
