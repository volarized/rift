//! Compares two parses of a file with a syntax error outside the function body an edit lies in.

use tree_sitter::{Node, TreeCursor};

use super::{parse_tree, rust_parser};
use crate::document::{ByteRange, EditShift};
use crate::extract::byte_range;
use crate::provider::SyntaxLimits;

/// Whether the parses of `old` and `new`, each a source and the body of its edited function,
/// hold the same elements outside these bodies, at the places `shift` moves them to.
///
/// Text outside an edited body parses as it did while a file has no error. Where it has one,
/// the parser weighs the ways to go on by what it read before, so an edit of one body can
/// change what it makes of an error in another item. `false` also when a parse is refused, or
/// when the edited body itself holds an error.
///
/// The walk ends with the shorter tree, and both sources are admitted under `limits`.
pub(crate) fn is_same_outside_body(
    (old, old_body): (&str, ByteRange),
    (new, new_body): (&str, ByteRange),
    shift: EditShift,
    limits: SyntaxLimits,
) -> bool {
    let Ok(mut parser) = rust_parser() else {
        return false;
    };
    let mut parsed = |source: &str| parse_tree(&mut parser, source, limits, None);
    let Some((old, new)) = parsed(old).zip(parsed(new)) else {
        return false;
    };
    let (mut old, mut new) = (old.walk(), new.walk());
    loop {
        let elements = (old.node(), new.node());
        let (Ok(before), Ok(now)) = (byte_range(elements.0), byte_range(elements.1)) else {
            return false;
        };
        let is_alike = old.field_id() == new.field_id() && reads_alike(elements.0, elements.1);
        if !is_alike || shift.range(before) != Some(now) {
            return false;
        }
        let is_body = before == old_body && now == new_body;
        // What is broken in the body is not compared, and an item in it can be.
        if is_body && elements.0.has_error() {
            return false;
        }
        let is_entered = !is_body && old.goto_first_child();
        if is_entered != (!is_body && new.goto_first_child()) {
            return false;
        }
        if is_entered {
            continue;
        }
        match follow(&mut old, &mut new) {
            Some(true) => {}
            Some(false) => return true,
            None => return false,
        }
    }
}

/// Whether two elements are of one kind and stand in the same relation to the errors.
fn reads_alike(old: Node<'_>, new: Node<'_>) -> bool {
    old.kind_id() == new.kind_id()
        && old.is_missing() == new.is_missing()
        && old.has_error() == new.has_error()
}

/// Moves both cursors to the element behind the one they stand at. `Some(false)` when both
/// trees end there, `None` when they differ in what follows.
fn follow(old: &mut TreeCursor<'_>, new: &mut TreeCursor<'_>) -> Option<bool> {
    loop {
        match (old.goto_next_sibling(), new.goto_next_sibling()) {
            (true, true) => return Some(true),
            (false, false) => {}
            _ => return None,
        }
        match (old.goto_parent(), new.goto_parent()) {
            (true, true) => {}
            (false, false) => return Some(false),
            _ => return None,
        }
    }
}
