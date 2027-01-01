//! Reparses a source whose document root is one error, leaving out the bodies that hold it.
//!
//! A malformed member list can keep the parser from resynchronizing. The root becomes an
//! error and every declaration in the file is inside it. The source before the first error
//! is read correctly, so its tokens name the braced body that holds the error. Parsing
//! again without that body's interior keeps every byte offset and loses only what the body
//! declares.

use crate::provider::RowBudget;
use tree_sitter::{Node, Parser, Tree};

use crate::EcmaScriptNodeKind;
use crate::{ByteRange, SyntaxLimits};

/// Most bodies left out of one source before recovery gives up.
const BODIES_MAX: usize = 64;

/// Parses `text`, recovering a document whose root is an error.
///
/// Returns the tree and whether bodies were left out. Recovery is accepted only when the
/// remaining source parses without any error; otherwise the first tree is returned as the
/// parser produced it. Each round parses the whole text once, at most `BODIES_MAX` times.
/// Only the first parse reads `held`. The walk of another tree is not kept.
pub(crate) fn parse(
    parser: &mut Parser,
    text: &str,
    limits: SyntaxLimits,
    mut held: Option<&mut crate::HeldTree>,
) -> Option<(Tree, bool)> {
    let first = crate::held_tree::parse(parser, text, limits, held.as_deref_mut())?;
    if !first.root_node().is_error() {
        return Some((first, false));
    }
    let lines = crate::embedded::line_starts(text);
    let mut omitted: Vec<ByteRange> = Vec::new();
    let mut recovered = None;
    let mut root_error_start = open_before_first_error(first.root_node());
    for _ in 0..BODIES_MAX {
        let Some(interior) = root_error_start.and_then(|open| interior(text, open)) else {
            break;
        };
        if omitted.contains(&interior) {
            break;
        }
        // A body that encloses earlier ones replaces them.
        omitted.retain(|range| !interior.encloses(*range));
        omitted.push(interior);
        omitted.sort_unstable_by_key(|range| range.start);
        let mut included = Vec::with_capacity(omitted.len() + 1);
        let mut start = 0_u64;
        for range in &omitted {
            included.push(crate::embedded::included_range(
                text,
                ByteRange {
                    start,
                    end: range.start,
                },
                &lines,
            ));
            start = range.end;
        }
        included.push(crate::embedded::included_range(
            text,
            ByteRange {
                start,
                end: text.len() as u64,
            },
            &lines,
        ));
        if parser.set_included_ranges(&included).is_err() {
            break;
        }
        let Some(tree) = crate::held_tree::parse(parser, text, limits, None) else {
            break;
        };
        if !tree.root_node().has_error() {
            recovered = Some(tree);
            break;
        }
        root_error_start = open_before_first_error(tree.root_node());
    }
    // Later parses with this parser read the whole text again.
    let reset = parser.set_included_ranges(&[]);
    debug_assert!(reset.is_ok(), "an empty range list is always accepted");
    let Some(tree) = recovered else {
        return Some((first, false));
    };
    if let Some(held) = held {
        held.leave_walk();
    }
    Some((tree, true))
}

/// Parses TypeScript, also checking standalone reexport names the grammar can mistake for
/// type-only prefixes. A tree with omitted bodies still reports that source is incomplete.
pub(super) fn parse_typescript(
    parser: &mut Parser,
    source: &str,
    limits: SyntaxLimits,
    mut held: Option<&mut crate::HeldTree>,
) -> Option<(Tree, bool)> {
    let (tree, omitted_bodies) = parse(parser, source, limits, held.as_deref_mut())?;
    if omitted_bodies || !tree.root_node().has_error() {
        return Some((tree, omitted_bodies));
    }
    let Some(contextual) = contextual_reexports(parser, tree.root_node(), source, limits) else {
        return Some((tree, false));
    };
    if let Some(held) = held {
        held.leave_walk();
    }
    Some((contextual, false))
}

/// Only a complete reparse can supply new facts, all read from the original source bytes.
fn contextual_reexports(
    parser: &mut Parser,
    root: Node<'_>,
    source: &str,
    limits: SyntaxLimits,
) -> Option<Tree> {
    let mut budget = RowBudget::new(limits);
    budget.consume().ok()?;
    let mut pending = vec![(root, 0)];
    let mut names = Vec::new();
    let mut cursor = root.walk();
    while let Some((node, depth)) = pending.pop() {
        if !limits.accepts_depth(depth) {
            return None;
        }
        let reexport = node.kind() == EcmaScriptNodeKind::ExportStatement.as_str()
            && node.child_by_field_name("source").is_some_and(|literal| {
                literal.kind() == EcmaScriptNodeKind::String.as_str() && !literal.has_error()
            });
        for child in node.named_children(&mut cursor) {
            budget.consume().ok()?;
            if !child.has_error() {
                continue;
            }
            if reexport && child.kind() == EcmaScriptNodeKind::ExportClause.as_str() {
                contextual_names(child, source, &mut budget, &mut names, depth + 1, limits)?;
            } else {
                pending.push((child, depth + 1));
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    let mut checked = source.as_bytes().to_vec();
    // Keep token lengths fixed so every range still addresses the original source.
    for start in names {
        checked[start] = b'_';
    }
    crate::held_tree::parse(parser, std::str::from_utf8(&checked).ok()?, limits, None)
        .filter(|tree| !tree.root_node().has_error())
}

fn contextual_names(
    clause: Node<'_>,
    source: &str,
    budget: &mut RowBudget,
    names: &mut Vec<usize>,
    depth: usize,
    limits: SyntaxLimits,
) -> Option<()> {
    let language = clause.language();
    let export_clause = super::kind_id(&language, EcmaScriptNodeKind::ExportClause.as_str());
    let export_specifier = super::kind_id(&language, EcmaScriptNodeKind::ExportSpecifier.as_str());
    let comma = super::token_id(&language, EcmaScriptNodeKind::Comma.as_str());
    let open_brace = super::token_id(&language, EcmaScriptNodeKind::OpenBrace.as_str());
    let close_brace = super::token_id(&language, EcmaScriptNodeKind::CloseBrace.as_str());
    let type_token = super::token_id(&language, EcmaScriptNodeKind::Type.as_str());
    let typeof_token = super::token_id(&language, EcmaScriptNodeKind::Typeof.as_str());
    let mut pending = vec![(clause, depth)];
    let mut cursor = clause.walk();
    let mut after_separator = false;
    let mut name = None;
    while let Some((node, depth)) = pending.pop() {
        if !limits.accepts_depth(depth) {
            return None;
        }
        let kind = node.kind_id();
        if kind == export_clause || kind == export_specifier || node.is_error() {
            let first = pending.len();
            for child in node.children(&mut cursor) {
                budget.consume().ok()?;
                pending.push((child, depth + 1));
            }
            pending[first..].reverse();
        } else if !node.is_missing() && !node.is_extra() {
            if kind == comma || kind == close_brace {
                names.extend(name.take());
            }
            name = (after_separator
                && (kind == type_token || kind == typeof_token)
                && !node.is_named()
                && source.get(node.byte_range()) == Some(node.kind()))
            .then_some(node.start_byte());
            after_separator = kind == open_brace || kind == comma;
        }
    }
    Some(())
}

/// The opening brace of the innermost body still open at the first error below `root`.
///
/// Tokens before the first error were read correctly, so their braces nest as written.
/// `None` when the tree holds no error below its root, or when the first error is outside
/// every braced body or inside a template substitution.
fn open_before_first_error(root: Node<'_>) -> Option<u64> {
    let mut open: Vec<Option<u64>> = Vec::new();
    let mut cursor = root.walk();
    let mut descend = true;
    loop {
        let node = cursor.node();
        if descend {
            if node != root && (node.is_error() || node.is_missing()) {
                return open.last().copied().flatten();
            }
            if node.child_count() == 0 {
                // Every leaf of the tree passes here: three single compares,
                // not a parse through the whole node vocabulary.
                let kind = node.kind();
                if EcmaScriptNodeKind::OpenBrace.matches(kind) {
                    open.push(Some(node.start_byte() as u64));
                } else if EcmaScriptNodeKind::TemplateSubstitution.matches(kind) {
                    open.push(None);
                } else if EcmaScriptNodeKind::CloseBrace.matches(kind) {
                    open.pop();
                }
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        if cursor.goto_next_sibling() {
            descend = true;
        } else if cursor.goto_parent() {
            descend = false;
        } else {
            return None;
        }
    }
}

/// The bytes between the brace at `open` and the brace that closes it.
///
/// Quoted strings, template literals and comments are skipped. A body this reading closes
/// at the wrong brace leaves a source that still fails to parse, which `parse` refuses.
fn interior(text: &str, open: u64) -> Option<ByteRange> {
    let bytes = text.as_bytes();
    let open = usize::try_from(open).ok()?;
    let mut depth = 0_usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    let start = open as u64 + 1;
                    let end = index as u64;
                    return (start < end).then_some(ByteRange { start, end });
                }
            }
            quote @ (b'\'' | b'"' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index += 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The TypeScript grammar requires a name on a bodyless function. Borrow space from
/// the default modifier for that name. Accept only complete top-level signatures,
/// with every parameter and return type still at its original byte offset.
pub(crate) fn anonymous_defaults(
    parser: &mut Parser,
    original: Node<'_>,
    source: &str,
    limits: SyntaxLimits,
) -> Option<Tree> {
    use crate::EcmaScriptKeyword::{Default, Export, Function};
    let mut budget = RowBudget::new(limits);
    let mut checked = source.as_bytes().to_vec();
    let mut starts = Vec::new();
    let mut cursor = original.walk();
    let mut previous: [Option<Node<'_>>; 3] = [None; 3];
    'tokens: loop {
        budget.consume().ok()?;
        let node = cursor.node();
        let kind = EcmaScriptNodeKind::parse(node.kind());
        if matches!(
            kind,
            Some(EcmaScriptNodeKind::String | EcmaScriptNodeKind::TemplateString)
        ) {
            previous = [None; 3];
        } else if !node.is_missing() && (!node.is_extra() || node.is_error()) {
            if cursor.goto_first_child() {
                continue;
            }
            if matches!(
                kind,
                Some(EcmaScriptNodeKind::OpenParen | EcmaScriptNodeKind::LessThan)
            ) && let [Some(export), Some(default), Some(function)] = previous
                && Export.matches(source.get(export.byte_range())?)
                && Default.matches(source.get(default.byte_range())?)
                && Function.matches(source.get(function.byte_range())?)
            {
                let offset = default.start_byte();
                let header = checked.get_mut(offset..function.end_byte())?;
                header.fill(b' ');
                header
                    .get_mut(..Function.as_str().len())?
                    .copy_from_slice(Function.as_str().as_bytes());
                *header.last_mut()? = b'_';
                starts.push((export.start_byte(), offset));
            }
            previous.rotate_left(1);
            previous[2] = Some(node);
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'tokens;
            }
        }
    }
    if starts.is_empty() {
        return None;
    }
    let tree = crate::held_tree::parse(parser, std::str::from_utf8(&checked).ok()?, limits, None)?;
    {
        let root = tree.root_node();
        if root.has_error() {
            return None;
        }
        let mut cursor = root.walk();
        let mut statements = root.named_children(&mut cursor);
        for (start, offset) in starts {
            let statement = statements.find(|node| node.start_byte() == start)?;
            let declaration = statement.child_by_field_name("declaration")?;
            if !EcmaScriptNodeKind::ExportStatement.matches(statement.kind())
                || !EcmaScriptNodeKind::FunctionSignature.matches(declaration.kind())
                || declaration.start_byte() != offset
            {
                return None;
            }
        }
    }
    Some(tree)
}
