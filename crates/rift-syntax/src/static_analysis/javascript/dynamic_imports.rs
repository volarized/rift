//! Namespace values fulfilled by fixed import calls.

use super::{Kinds, text};
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{StaticFactsParts, StaticValue, StaticValueKind};
use crate::{ByteRange, EcmaScriptNodeKind, EcmaScriptWellKnownName};
use rift_error::RiftError;
use tree_sitter::Node;

impl Kinds {
    fn import_literal(&self, call: Node<'_>, source: &str) -> Result<Option<ByteRange>, RiftError> {
        if call.kind_id() != self.call
            || call.has_error()
            || !call
                .child_by_field_id(self.callee)
                .is_some_and(|callee| EcmaScriptNodeKind::Import.matches(callee.kind()))
        {
            return Ok(None);
        }
        let literal = call
            .child_by_field_id(self.arguments)
            .and_then(|arguments| arguments.named_child(0));
        match literal {
            Some(literal) => self.dynamic_import_literal(literal, source),
            None => Ok(None),
        }
    }

    pub(super) fn record_dynamic_value(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if !EcmaScriptNodeKind::AwaitExpression.matches(element.kind()) {
            return Ok(());
        }
        if let Some(module) = element
            .named_child(0)
            .map(|call| self.import_literal(call, source))
            .transpose()?
            .flatten()
        {
            let range = byte_range(element)?;
            if let Some(value) = facts
                .values
                .last_mut()
                .filter(|value| value.range == range && value.kind == StaticValueKind::Await)
            {
                value.value = module;
                value.kind = StaticValueKind::DynamicImport;
            }
        }
        Ok(())
    }

    pub(super) fn record_import_callback(
        &self,
        function: Node<'_>,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let Some(arguments) = visited
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.argument_list)
        else {
            return Ok(());
        };
        if arguments.syntax_element().named_child(0) != Some(visited.syntax_element()) {
            return Ok(());
        }
        let Some(call) = arguments.parent().map(Visited::syntax_element) else {
            return Ok(());
        };
        let member = call
            .child_by_field_id(self.callee)
            .filter(|callee| callee.kind_id() == self.member);
        let Some(member) = member.filter(|member| {
            member
                .child_by_field_id(self.property)
                .and_then(|property| text(property, source))
                == Some(EcmaScriptWellKnownName::Then.as_str())
        }) else {
            return Ok(());
        };
        let Some(module) = member
            .child_by_field_id(self.object)
            .map(|call| self.import_literal(call, source))
            .transpose()?
            .flatten()
        else {
            return Ok(());
        };
        let Some(mut parameter) = self.callback_parameters(function).first().copied() else {
            return Ok(());
        };
        if self.parameter_wrappers.contains(&parameter.kind_id()) {
            if self
                .type_field
                .and_then(|field| parameter.child_by_field_id(field))
                .is_some()
            {
                return Ok(());
            }
            let Some(pattern) = self
                .pattern
                .and_then(|field| parameter.child_by_field_id(field))
            else {
                return Ok(());
            };
            parameter = pattern;
        }
        self.record_import_names(parameter, module, facts)
    }

    fn record_import_names(
        &self,
        pattern: Node<'_>,
        module: ByteRange,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut names = Vec::new();
        if pattern.kind_id() == self.identifier {
            names.push((pattern, None));
        }
        if pattern.kind_id() == self.patterns[0] {
            let mut cursor = pattern.walk();
            for entry in pattern.named_children(&mut cursor) {
                if entry.kind_id() == self.shorthand_pattern {
                    names.push((entry, Some(entry)));
                } else if entry.kind_id() == self.pair_pattern
                    && let Some((name, key)) = entry
                        .child_by_field_id(self.value)
                        .zip(entry.child_by_field_name("key"))
                    && name.kind_id() == self.identifier
                    && key.kind_id() == self.property_identifier
                {
                    names.push((name, Some(key)));
                }
            }
        }
        for (name, key) in names {
            facts.values.push(StaticValue {
                range: byte_range(name)?,
                value: module,
                alternative: key.map(byte_range).transpose()?,
                kind: StaticValueKind::DynamicImport,
            });
        }
        Ok(())
    }
}
