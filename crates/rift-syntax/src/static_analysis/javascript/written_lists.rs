//! The lists that ECMAScript source writes behind a name, with their parts in order.

use rift_error::RiftError;
use tree_sitter::Node;

use super::{Kinds, StaticFactsParts, TypeShapeKinds};
use crate::StaticListKind;
use crate::extract::{Visited, byte_range};

impl Kinds {
    /// Records the list that the syntax element is.
    pub(super) fn record_written_list(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let id = element.kind_id();
        if id == self.call || id == self.new {
            return self.record_call_arguments(element, facts);
        }
        let Some(shapes) = &self.type_shapes else {
            return Ok(());
        };
        if id == shapes.type_parameters || id == shapes.array[2] {
            self.record_type_list(visited, shapes, facts)?;
        } else if id == shapes.signatures[3] {
            self.record_constructed_type(visited, facts)?;
        }
        Ok(())
    }

    /// Records the value arguments of a call; `new` without a list has none to record.
    fn record_call_arguments(
        &self,
        call: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let written = call.child_by_field_id(self.arguments);
        let Some(written) = written.filter(|_| !call.has_error()) else {
            return Ok(());
        };
        let mut cursor = written.walk();
        let values = written
            .named_children(&mut cursor)
            .filter(|value| !value.is_extra())
            .map(byte_range)
            .collect::<Result<Vec<_>, _>>()?;
        let row = (byte_range(call)?, StaticListKind::CallArguments, values);
        facts.written_lists.push(row);
        Ok(())
    }

    /// Records the type that a parameter's written construct signature gives, as `T` in
    /// `kind: new () => T`.
    fn record_constructed_type(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let written = visited.syntax_element();
        let constructed = self
            .type_field
            .and_then(|field| written.child_by_field_id(field));
        let annotation = visited
            .parent()
            .filter(|parent| self.annotation == Some(parent.syntax_element().kind_id()));
        let name = annotation
            .and_then(Visited::parent)
            .and_then(|parameter| parameter.syntax_element().child_by_field_id(self.pattern?))
            .filter(|name| name.kind_id() == self.identifier);
        if let Some((name, constructed)) = name.zip(constructed)
            && !written.has_error()
        {
            facts.written_lists.push((
                byte_range(name)?,
                StaticListKind::ConstructedType,
                vec![byte_range(constructed)?],
            ));
        }
        Ok(())
    }

    /// The name of a generic type, by which its own arguments are found, or the type itself.
    pub(super) fn type_or_its_name<'tree>(&self, written: Node<'tree>) -> Option<Node<'tree>> {
        if self.generic == Some(written.kind_id()) {
            written.child_by_field_id(self.name)
        } else {
            Some(written)
        }
    }

    /// Records the type arguments behind a name, or the type parameters of a declaration
    /// with the default of each. A list with an error in it states nothing.
    fn record_type_list(
        &self,
        visited: Visited<'_, '_>,
        shapes: &TypeShapeKinds,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let list = visited.syntax_element();
        let owner = visited.parent().map(Visited::syntax_element);
        let Some(owner) = owner.filter(|owner| !owner.has_error()) else {
            return Ok(());
        };
        let base = (owner.kind_id() == shapes.extends).then_some(self.value);
        let Some(name) = [self.name, self.callee, self.constructor]
            .into_iter()
            .chain(base)
            .find_map(|field| owner.child_by_field_id(field))
        else {
            return Ok(());
        };
        let is_called = [self.call, self.new].contains(&owner.kind_id())
            || self.jsx_openings.contains(&owner.kind_id());
        let kind = if list.kind_id() == shapes.type_parameters {
            StaticListKind::TypeParameters
        } else if is_called {
            StaticListKind::CalledTypeArguments
        } else {
            StaticListKind::TypeArguments
        };
        let mut parts = Vec::new();
        let mut cursor = list.walk();
        for part in list.named_children(&mut cursor) {
            if part.is_extra() {
                continue;
            }
            let written = if kind == StaticListKind::TypeParameters {
                part.child_by_field_id(self.name)
            } else {
                self.type_or_its_name(part)
            };
            let Some(written) = written.filter(|written| !written.is_missing()) else {
                return Ok(());
            };
            if kind == StaticListKind::TypeParameters {
                let default = part
                    .child_by_field_id(self.value)
                    .and_then(|default| default.named_child(0))
                    .and_then(|default| self.type_or_its_name(default));
                let default = default.map(byte_range).transpose()?;
                facts.written_lists.push((
                    byte_range(written)?,
                    StaticListKind::TypeArguments,
                    default.into_iter().collect(),
                ));
            }
            parts.push(byte_range(written)?);
        }
        facts.written_lists.push((byte_range(name)?, kind, parts));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ByteRange, HeldTree, StaticFacts, StaticListKind, SyntaxLimits, SyntaxProvider,
        SyntaxSource, TypeScriptDialect,
    };

    /// The owner, the kind and the parts of each list, as written.
    fn lists<'text>(
        facts: &StaticFacts,
        text: &'text str,
    ) -> Vec<(&'text str, StaticListKind, Vec<&'text str>)> {
        let slice = |range: ByteRange| {
            &text[usize::try_from(range.start).expect("start")
                ..usize::try_from(range.end).expect("end")]
        };
        let rows = facts.0.written_lists.iter();
        rows.map(|(owner, kind, parts)| {
            let parts = parts.iter().map(|&part| slice(part)).collect();
            (slice(*owner), *kind, parts)
        })
        .collect()
    }

    /// The facts of each text from an edit of the one before it, which equal its own.
    fn facts_after_edits(texts: &[String]) -> Vec<StaticFacts> {
        let path = rift_core::ProjectPath::new("main.ts").expect("path");
        let provider = TypeScriptDialect::TypeScript.provider();
        let mut held = HeldTree::default();
        let analyzed = texts.iter().map(|text| {
            let source = SyntaxSource {
                path: &path,
                text,
                identity: None,
            };
            let warm = provider
                .analyze_held(source, SyntaxLimits::default(), &mut held)
                .expect("edited syntax");
            let cold = provider
                .analyze(source, SyntaxLimits::default())
                .expect("cold syntax");
            let facts = warm.facts().static_facts().expect("static facts");
            assert_eq!(Some(facts), cold.facts().static_facts());
            facts.clone()
        });
        analyzed.collect()
    }

    #[test]
    fn constructed_types_and_the_arguments_of_a_base_survive_a_body_edit() {
        use StaticListKind::{ConstructedType, TypeArguments, TypeParameters};
        let texts = ["", "const value = 1;", ""].map(|body| {
            format!(
                "function touch() {{ {body} }} declare function pick<T>(kind: new () => T): T; class Child<X> extends Bag<X> {{}}"
            )
        });
        for (facts, text) in facts_after_edits(&texts).iter().zip(&texts) {
            assert_eq!(
                lists(facts, text),
                [
                    ("pick", TypeParameters, vec!["T"]),
                    ("T", TypeArguments, vec![]),
                    ("kind", ConstructedType, vec!["T"]),
                    ("Child", TypeParameters, vec!["X"]),
                    ("X", TypeArguments, vec![]),
                    ("Bag", TypeArguments, vec!["X"]),
                ]
            );
        }
    }

    #[test]
    fn ordered_generic_ranges_restore_and_move_after_an_edit() {
        use StaticListKind::{CallArguments, CalledTypeArguments, TypeArguments, TypeParameters};
        let texts = ["", "// moved\n", ""].map(|prefix| {
            format!(
                "{prefix}class Bag<T, U = Bag<One, T>> {{ item: T; }} function use(x: Bag<One, Bag<Two, One>>) {{ make<One>(); run(1, x); }} "
            )
        });
        for (facts, text) in facts_after_edits(&texts).iter().zip(&texts) {
            assert_eq!(
                lists(facts, text),
                [
                    ("Bag", TypeParameters, vec!["T", "U"]),
                    ("T", TypeArguments, vec![]),
                    ("U", TypeArguments, vec!["Bag"]),
                    ("Bag", TypeArguments, vec!["One", "T"]),
                    ("Bag", TypeArguments, vec!["One", "Bag"]),
                    ("Bag", TypeArguments, vec!["Two", "One"]),
                    ("make", CalledTypeArguments, vec!["One"]),
                    ("make<One>()", CallArguments, vec![]),
                    ("run(1, x)", CallArguments, vec!["1", "x"]),
                ]
            );
            for (owner, kind, parts) in &facts.0.written_lists {
                assert_eq!(facts.written_list(*owner, *kind), Some(parts.as_slice()));
            }
            let restored = |parts| StaticFacts::from_parts(text, SyntaxLimits::default(), parts);
            assert!(restored(facts.0.clone()).is_ok());
            let mut invalid = facts.0.clone();
            invalid.written_lists[0].2[0].end = u64::MAX;
            assert!(restored(invalid).is_err());
            let mut unordered = facts.0.clone();
            unordered.written_lists.reverse();
            assert!(restored(unordered).is_err());
        }
    }
}
