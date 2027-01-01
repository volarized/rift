//! Parse only expression slots of standard macro invocations. The delimiter and
//! wrapper never become facts. Every node we keep names bytes of the input.

use crate::provider::RowBudget;
use rift_error::RiftError;
use tree_sitter::{Node, Point};

use super::{Kinds, Macros, RustPreludeMacros, StaticFactsParts};
use crate::RustStandardMacro as M;
use crate::extract::{Visits, byte_range};

// Nested token trees are parsed again at each enclosing invocation.
const ARGUMENT_DEPTH: usize = 8;

pub(super) fn expression_macro(path: &str) -> Option<(M, RustPreludeMacros)> {
    let (name, required) = if let Some(name) = path
        .strip_prefix("std::")
        .or_else(|| path.strip_prefix("::std::"))
    {
        (name, RustPreludeMacros::STANDARD_ROOT)
    } else {
        (path, RustPreludeMacros::named(path))
    };
    let kind = M::parse(name)?;
    matches!(
        kind,
        M::Assert
            | M::AssertEq
            | M::AssertNe
            | M::DebugAssert
            | M::DebugAssertEq
            | M::DebugAssertNe
            | M::Format
            | M::FormatArgs
            | M::Print
            | M::Println
            | M::Eprint
            | M::Eprintln
            | M::Write
            | M::Writeln
            | M::Panic
            | M::Todo
            | M::Unreachable
            | M::Vec
            | M::Matches
            | M::Dbg
    )
    .then_some((kind, required))
}

/// A tuple accepts comma-separated expressions. An array also accepts the
/// repetition form of vec. In matches, keep the pattern and guard in a match arm.
fn fragment(
    kind: M,
    tree: Node<'_>,
    source: &str,
    parser: &mut tree_sitter::Parser,
    limits: crate::SyntaxLimits,
) -> Option<(String, usize)> {
    let start = tree.start_byte().checked_add(1)?;
    let end = tree.end_byte().checked_sub(1)?;
    let text = source.get(start..end)?;
    let (prefix, suffix) = match kind {
        M::Vec => ("fn f(){[", "];}"),
        M::Matches => ("fn f(){match ", "=>0}}"),
        _ => ("fn f(){(", ");}"),
    };
    let offset = start.checked_sub(prefix.len())?;
    let mut buffer = String::from(prefix);
    buffer.push_str(text);
    if kind == M::Matches {
        // The pattern and guard need not be valid arguments. End the
        // probe at the last possible separator, before the trailing comma.
        let mut last = None;
        let mut trailing = None;
        for token in tree.children(&mut tree.walk()).filter(|child| {
            !child.is_extra() && start <= child.start_byte() && child.end_byte() <= end
        }) {
            if trailing.is_some() {
                last = trailing;
            }
            trailing = (source.get(token.byte_range()) == Some(",")).then(|| token.start_byte());
        }
        if let Some(at) = trailing {
            let at = at - offset;
            buffer.replace_range(at..=at, " ");
        }
        let last = last?;
        // Generic arguments and closure parameters can contain earlier
        // commas. Only the argument list knows where the expression ends.
        let wrapper = "fn f(){f(";
        let candidate = source.get(start..last)?;
        let text = format!("{wrapper}{candidate},());}}");
        let probe = crate::held_tree::parse(parser, &text, limits, None)?;
        let visits = Visits::of(probe.root_node()).ok()?;
        let arguments = visits
            .of_kind(crate::RustGrammarSyntaxKind::Arguments.id())
            .next()?;
        if arguments.start_byte() + 1 != wrapper.len() {
            return None;
        }
        let separator = arguments.children(&mut arguments.walk()).find(|node| {
            node.kind_id() == crate::RustGrammarSyntaxKind::Comma.id() && !node.is_missing()
        })?;
        let at = prefix.len() + separator.start_byte().checked_sub(wrapper.len())?;
        if buffer.as_bytes().get(at) != Some(&b',') {
            return None;
        }
        buffer.replace_range(at..=at, "{");
    }
    buffer.push_str(suffix);
    Some((buffer, offset))
}

impl Kinds {
    pub(super) fn expression_arguments<'source>(
        &self,
        (path, tree): (&str, Node<'_>),
        source: &'source str,
        facts: &mut StaticFactsParts,
        budget: &mut RowBudget,
        macros: &mut Macros<'source>,
    ) -> Result<Option<RustPreludeMacros>, RiftError> {
        let Some((kind, required)) = expression_macro(path) else {
            return Ok(None);
        };
        let limits = budget.limits();
        if macros.argument_depth >= ARGUMENT_DEPTH
            || tree.has_error()
            || !limits.accepts_rows(budget.consumed().saturating_add(tree.descendant_count()))
        {
            return Ok(None);
        }
        let mut parser = crate::rust::rust_parser()?;
        let Some((text, offset)) = fragment(kind, tree, source, &mut parser, limits) else {
            return Ok(None);
        };
        let Some(parsed) = crate::held_tree::parse(&mut parser, &text, limits, None) else {
            return Ok(None);
        };
        let root = parsed.root_node_with_offset(offset, Point::new(0, offset));
        if root.has_error()
            || !limits.accepts_rows(budget.consumed().saturating_add(root.descendant_count()))
        {
            return Ok(None);
        }
        let visits = Visits::of(root)?;
        let inside = || {
            visits.iter().filter(|visit| {
                let node = visit.syntax_element();
                tree.start_byte() < node.start_byte()
                    && node.end_byte() < tree.end_byte()
                    && !node.is_extra()
            })
        };
        // The wrapper declares nothing in the project. Reject local items and
        // attributes, which would need their own declaration and cfg walk.
        for visit in inside() {
            let node = visit.syntax_element();
            let id = node.kind_id();
            budget.consume()?;
            if [
                self.attribute,
                self.inner_attribute,
                self.macro_definition,
                self.use_declaration,
                self.extern_crate,
                self.impl_item,
                self.functions[0],
                self.functions[1],
            ]
            .contains(&id)
                || self.local_type_items.contains(&id)
                || self.block_type_items.contains(&id)
                || self.value_items.contains(&id)
                || std::iter::successors(Some(visit), |visit| visit.parent())
                    .nth(128)
                    .is_some()
            {
                return Ok(None);
            }
        }
        macros.argument_depth += 1;
        for visit in inside() {
            let node = visit.syntax_element();
            if kind == M::Matches
                && node.kind_id() == self.match_pattern
                && let Some(arm) = visit.parent()
                && arm.syntax_element().end_byte() >= tree.end_byte()
                && let Some(value) = arm
                    .parent()
                    .and_then(crate::extract::Visited::parent)
                    .and_then(|matched| matched.syntax_element().child_by_field_id(self.value))
            {
                // The synthetic arm ends past the original delimiter. Its
                // bindings are visible only through the authored guard.
                let scope = byte_range(node)?;
                let start = facts.bindings.len();
                self.bind_pattern(node, scope, scope.start, facts)?;
                self.pattern_values(
                    arm.syntax_element(),
                    node,
                    super::StaticRustPatternSource::Value(byte_range(value)?),
                    source,
                    start,
                    facts,
                )?;
            }
            self.record(visit, source, facts, budget, macros)?;
        }
        macros.argument_depth -= 1;
        Ok(Some(required))
    }
}
