//! Which preceding outer attributes and doc comments belong to a
//! declaration's span.
//!
//! In tree-sitter-rust, `#[...]` attributes and `///`/`/** */` doc comments
//! precede a declaration as separate siblings, not children. Rift treats a
//! symbol's span as the whole declaration, the way rustdoc and an editor's
//! go-to-definition do: replacing or inserting beside a symbol must not
//! splice between its documentation and its item.

use std::sync::OnceLock;

use super::blanking::authored_start;
use super::{RustAttribute, RustGrammarSyntaxKind as K, RustToolNamespace};

use crate::ByteRange;
use crate::extract::{self, Visited};
use crate::failure::RiftError;
use rift_protocol::read::{Documentation, DocumentationFormat};
use tree_sitter::Node;

/// Grammar field naming the marker that classifies a `line_comment` or
/// `block_comment` as an outer (declaration-attached) doc comment, from
/// tree-sitter-rust's syntax element types. It is absent on inner docs (`//!`,
/// `/*! */`) and on plain comments, so reading it replaces re-deriving
/// rustdoc's own `///` / `////` / `/**` / `/***` / `/**/` lexing rules from
/// comment text.
const OUTER_DOC_MARKER_FIELD: &str = "outer";

/// Grammar spelling of an outer attribute, from tree-sitter-rust's
/// `node-types.json`.
pub(super) const ATTRIBUTE_ITEM_KIND: &str = K::AttributeItem.as_str();
/// Grammar spelling of a `//` comment, from tree-sitter-rust's
/// `node-types.json`.
const LINE_COMMENT_KIND: &str = K::LineComment.as_str();
/// Grammar spelling of a `/* */` comment, from tree-sitter-rust's
/// `node-types.json`.
const BLOCK_COMMENT_KIND: &str = K::BlockComment.as_str();

/// Numeric grammar ids for the syntax element kinds [`is_attached`] classifies,
/// resolved once from the pinned Tree-sitter Rust language so each
/// classification compares integers instead of syntax element-kind strings.
struct AttachmentKinds {
    attribute_item: u16,
    line_comment: u16,
    block_comment: u16,
}

impl AttachmentKinds {
    /// Resolves every kind id this module reads from `language`.
    ///
    /// # Panics
    ///
    /// Panics when the pinned grammar has no syntax element kind by one of the named
    /// spellings: `id_for_node_kind` returning `0` means the grammar the
    /// runtime loaded no longer defines a kind this module depends on, a
    /// programmer/grammar-version error rather than a reachable runtime
    /// state.
    fn resolve(language: &tree_sitter::Language) -> Self {
        let attribute_item = language.id_for_node_kind(ATTRIBUTE_ITEM_KIND, true);
        let line_comment = language.id_for_node_kind(LINE_COMMENT_KIND, true);
        let block_comment = language.id_for_node_kind(BLOCK_COMMENT_KIND, true);
        assert!(
            attribute_item != 0,
            "pinned Rust grammar must define syntax element kind: kind={ATTRIBUTE_ITEM_KIND}"
        );
        assert!(
            line_comment != 0,
            "pinned Rust grammar must define syntax element kind: kind={LINE_COMMENT_KIND}"
        );
        assert!(
            block_comment != 0,
            "pinned Rust grammar must define syntax element kind: kind={BLOCK_COMMENT_KIND}"
        );
        Self {
            attribute_item,
            line_comment,
            block_comment,
        }
    }
}

/// Returns the process-wide resolved [`AttachmentKinds`], computing it once.
fn attachment_kinds() -> &'static AttachmentKinds {
    static KINDS: OnceLock<AttachmentKinds> = OnceLock::new();
    KINDS.get_or_init(|| AttachmentKinds::resolve(&super::rust_grammar()))
}

/// Returns the byte offset where the visited declaration's whole declaration
/// starts: the front of its attached run, or its own start when nothing
/// attaches.
pub(super) fn declaration_start(visited: Visited<'_, '_>, text: &str) -> usize {
    attached_run(visited, text).last().map_or_else(
        || authored_start(text, visited.syntax_element().start_byte()),
        |(front, _)| front.start_byte(),
    )
}

/// Whether a macro carries a direct `macro_export` outer attribute.
pub(super) fn exports_macro(visited: Visited<'_, '_>, text: &str) -> bool {
    outer_attributes(visited).any(|item| {
        let mut cursor = item.walk();
        let Some(attribute) = item
            .named_children(&mut cursor)
            .find(|child| !child.is_extra())
            .filter(|child| child.kind_id() == K::Attribute.id())
        else {
            return false;
        };
        if item.has_error()
            || !matches!(
                semantic_attribute_name(attribute, text).and_then(RustAttribute::parse),
                Some(RustAttribute::MacroExport | RustAttribute::RawMacroExport)
            )
            || attribute.child_by_field_name("value").is_some()
        {
            return false;
        }
        let Some(arguments) = attribute.child_by_field_name("arguments") else {
            return true;
        };
        let mut cursor = arguments.walk();
        let mut tokens = arguments
            .children(&mut cursor)
            .filter(|child| !child.is_extra())
            .map(|child| text.get(child.byte_range()).unwrap_or_default());
        if tokens.next() != Some(K::OpenParen.as_str())
            || !matches!(
                tokens.next().and_then(RustAttribute::parse),
                Some(RustAttribute::LocalInnerMacros | RustAttribute::RawLocalInnerMacros)
            )
        {
            return false;
        }
        let mut close = tokens.next();
        if close == Some(K::Comma.as_str()) {
            close = tokens.next();
        }
        close == Some(K::CloseParen.as_str()) && tokens.next().is_none()
    })
}

fn outer_attributes<'walk, 'tree>(
    visited: Visited<'walk, 'tree>,
) -> impl Iterator<Item = Node<'tree>> + use<'walk, 'tree> {
    let kinds = attachment_kinds();
    let mut siblings = std::iter::successors(visited.previous_sibling(), |sibling| {
        sibling.previous_sibling()
    })
    .map(Visited::syntax_element)
    .filter(move |sibling| {
        sibling.kind_id() != kinds.line_comment && sibling.kind_id() != kinds.block_comment
    })
    .peekable();
    std::iter::from_fn(move || {
        let sibling = siblings.next()?;
        // Recovery can split `#[path "a.rs"]` into an incomplete attribute
        // and a separate error containing the literal and closing bracket.
        // An error in an unrelated item still ends the attribute list.
        let damaged = sibling.is_error()
            && (sibling.child(0).is_some_and(|first| {
                first.kind() == "#" || first.kind_id() == kinds.attribute_item
            }) || siblings.peek().is_some_and(|previous| {
                previous.kind_id() == kinds.attribute_item && previous.has_error()
            }));
        (damaged || sibling.is_missing() || sibling.kind_id() == kinds.attribute_item)
            .then_some(sibling)
    })
    .fuse()
}

/// Captures semantic module attributes independently of documentation attachment gaps.
pub(super) fn module_path(
    visited: Visited<'_, '_>,
    text: &str,
) -> Result<crate::RustModulePath, RiftError> {
    if let Some(body) = visited.syntax_element().child_by_field_name("body") {
        let mut cursor = body.walk();
        for syntax_element in body.named_children(&mut cursor) {
            if syntax_element.kind_id() != K::InnerAttributeItem.id() {
                continue;
            }
            let Some(attribute) = syntax_element
                .named_child(0)
                .filter(|syntax_element| syntax_element.kind_id() == K::Attribute.id())
            else {
                return Ok(crate::RustModulePath::Unknown);
            };
            match semantic_attribute_name(attribute, text).and_then(RustAttribute::parse) {
                Some(
                    RustAttribute::Cfg
                    | RustAttribute::Doc
                    | RustAttribute::Allow
                    | RustAttribute::Expect
                    | RustAttribute::Warn
                    | RustAttribute::Deny
                    | RustAttribute::Forbid
                    | RustAttribute::Deprecated
                    | RustAttribute::NoImplicitPrelude,
                ) => {}
                Some(RustAttribute::CfgAttr)
                    if documentation_cfg_attribute(attribute, text)
                        || plain_cfg_attribute(attribute, text) => {}
                _ => return Ok(crate::RustModulePath::Unknown),
            }
        }
    }
    let mut state = crate::RustModulePath::Absent;
    let mut paths = Vec::new();
    let mut conditional = false;
    for syntax_element in outer_attributes(visited) {
        if syntax_element.has_error() || syntax_element.is_missing() {
            return Ok(crate::RustModulePath::Unknown);
        }
        let Some(attribute) = syntax_element
            .named_child(0)
            .filter(|syntax_element| syntax_element.kind_id() == K::Attribute.id())
        else {
            return Ok(crate::RustModulePath::Unknown);
        };
        if rustfmt_skip(attribute, text) {
            continue;
        }
        let Some(name) = semantic_attribute_name(attribute, text) else {
            return Ok(crate::RustModulePath::Unknown);
        };
        match RustAttribute::parse(name) {
            Some(RustAttribute::Path) if state == crate::RustModulePath::Absent => {
                paths.push(extract::byte_range(syntax_element)?);
                state = literal_path(attribute, text)?;
                if state == crate::RustModulePath::Unknown {
                    return Ok(state);
                }
            }
            Some(
                RustAttribute::Cfg
                | RustAttribute::MacroUse
                | RustAttribute::Doc
                | RustAttribute::Allow
                | RustAttribute::Expect
                | RustAttribute::Warn
                | RustAttribute::Deny
                | RustAttribute::Forbid
                | RustAttribute::Deprecated
                | RustAttribute::NoImplicitPrelude,
            ) => {}
            Some(RustAttribute::CfgAttr)
                if documentation_cfg_attribute(attribute, text)
                    || test_deprecation_attribute(attribute, text)
                    || plain_cfg_attribute(attribute, text) => {}
            Some(RustAttribute::CfgAttr)
                if visited
                    .syntax_element()
                    .child_by_field_name("body")
                    .is_none()
                    && attribute
                        .child_by_field_name("arguments")
                        .is_some_and(|arguments| {
                            !arguments.has_error()
                                && text
                                    .get(arguments.byte_range())
                                    .is_some_and(|text| text.contains(RustAttribute::Path.as_str()))
                        }) =>
            {
                paths.push(extract::byte_range(syntax_element)?);
                conditional = true;
            }
            _ => return Ok(crate::RustModulePath::Unknown),
        }
    }
    if conditional {
        Ok(crate::RustModulePath::Conditional { attributes: paths })
    } else {
        Ok(state)
    }
}

fn rustfmt_skip(attribute: Node<'_>, text: &str) -> bool {
    if attribute.has_error() || attribute.named_child_count() != 1 {
        return false;
    }
    let Some(scoped) = attribute
        .named_child(0)
        .filter(|node| node.kind_id() == K::ScopedIdentifier.id())
    else {
        return false;
    };
    let component = |field| {
        scoped
            .child_by_field_name(field)
            .filter(|node| node.kind_id() == K::Identifier.id())
            .and_then(|node| text.get(node.byte_range()))
    };
    component("path") == Some(RustToolNamespace::Rustfmt.as_str())
        && component("name") == Some(RustAttribute::Skip.as_str())
}

fn semantic_attribute_name<'source>(
    attribute: Node<'_>,
    text: &'source str,
) -> Option<&'source str> {
    attribute
        .named_child(0)
        .filter(|syntax_element| syntax_element.kind_id() == K::Identifier.id())
        .and_then(|syntax_element| text.get(syntax_element.byte_range()))
}

fn bounded_cfg_arguments(attribute: Node<'_>) -> Option<Node<'_>> {
    let arguments = attribute.child_by_field_name("arguments")?;
    (!attribute.has_error()
        && attribute.named_child_count() == 2
        && arguments.kind_id() == K::TokenTree.id()
        && arguments.end_byte() - arguments.start_byte()
            <= rift_core::constants::PROJECT_PATH_BYTES_MAX)
        .then_some(arguments)
}

fn test_deprecation_attribute(attribute: Node<'_>, text: &str) -> bool {
    let Some(arguments) = bounded_cfg_arguments(attribute) else {
        return false;
    };
    let token = |group: Node<'_>, index| {
        group
            .child(index)
            .and_then(|node| text.get(node.byte_range()))
    };
    let (Some(guard), Some(deprecation)) = (arguments.child(2), arguments.child(5)) else {
        return false;
    };
    arguments.child_count() == 7
        && token(arguments, 0) == Some(K::OpenParen.as_str())
        && token(arguments, 1) == Some(RustAttribute::Not.as_str())
        && token(arguments, 3) == Some(K::Comma.as_str())
        && token(arguments, 4) == Some(RustAttribute::Deprecated.as_str())
        && token(arguments, 6) == Some(K::CloseParen.as_str())
        && guard.kind_id() == K::TokenTree.id()
        && guard.child_count() == 3
        && token(guard, 0) == Some(K::OpenParen.as_str())
        && token(guard, 1) == Some(RustAttribute::Test.as_str())
        && token(guard, 2) == Some(K::CloseParen.as_str())
        && deprecation.kind_id() == K::TokenTree.id()
        && deprecation.child_count() == 5
        && token(deprecation, 0) == Some(K::OpenParen.as_str())
        && token(deprecation, 1) == Some(RustAttribute::Note.as_str())
        && token(deprecation, 2) == Some(K::Equals.as_str())
        && deprecation.child(3).is_some_and(|value| {
            value.kind_id() == K::StringLiteral.id() || value.kind_id() == K::RawStringLiteral.id()
        })
        && token(deprecation, 4) == Some(K::CloseParen.as_str())
}

/// Whether a `cfg_attr` adds lints and written documentation alone, which leave the module as
/// it is under any condition. A `cfg_attr` it adds is one more condition around such ones.
fn plain_cfg_attribute(attribute: Node<'_>, text: &str) -> bool {
    let Some(arguments) = bounded_cfg_arguments(attribute) else {
        return false;
    };
    // Each step takes the arguments of one `cfg_attr` written in the bounded attribute.
    let mut pending = vec![arguments];
    while let Some(arguments) = pending.pop() {
        if !adds_plain_attributes(arguments, text, &mut pending) {
            return false;
        }
    }
    true
}

/// Whether the `arguments` of a `cfg_attr` are a condition and attributes that each set
/// lints, state documentation or are a `cfg_attr`, whose arguments are added to `nested`.
fn adds_plain_attributes<'tree>(
    arguments: Node<'tree>,
    text: &str,
    nested: &mut Vec<Node<'tree>>,
) -> bool {
    let mut cursor = arguments.walk();
    let tokens = arguments.children(&mut cursor).collect::<Vec<_>>();
    let [open, tokens @ .., _] = tokens.as_slice() else {
        return false;
    };
    let mut parts = tokens.split(|token| token.kind_id() == K::Comma.id());
    let conditioned = parts.next().is_some_and(|condition| !condition.is_empty());
    let mut added = parts.collect::<Vec<_>>();
    // The list may end with a comma.
    if added.len() > 1 && added.last().is_some_and(|last| last.is_empty()) {
        added.pop();
    }
    open.kind_id() == K::OpenParen.id()
        && conditioned
        && !added.is_empty()
        && added.iter().all(|attribute| {
            let [name, value @ ..] = *attribute else {
                return false;
            };
            match text.get(name.byte_range()).and_then(RustAttribute::parse) {
                Some(
                    RustAttribute::Allow
                    | RustAttribute::Expect
                    | RustAttribute::Warn
                    | RustAttribute::Deny
                    | RustAttribute::Forbid,
                ) => parenthesized(value).is_some(),
                Some(RustAttribute::Doc) => is_written_string(value),
                Some(RustAttribute::CfgAttr) => {
                    nested.extend(parenthesized(value));
                    parenthesized(value).is_some()
                }
                _ => false,
            }
        })
}

/// The one list in parentheses that `tokens` are.
fn parenthesized<'tree>(tokens: &[Node<'tree>]) -> Option<Node<'tree>> {
    let [list] = tokens else {
        return None;
    };
    let open = list.child(0)?;
    (list.kind_id() == K::TokenTree.id() && open.kind_id() == K::OpenParen.id()).then_some(*list)
}

/// Whether `tokens` are `=` and a string literal.
fn is_written_string(tokens: &[Node<'_>]) -> bool {
    let [equals, value] = tokens else {
        return false;
    };
    equals.kind_id() == K::Equals.id()
        && (value.kind_id() == K::StringLiteral.id() || value.kind_id() == K::RawStringLiteral.id())
}

fn documentation_cfg_attribute(attribute: Node<'_>, text: &str) -> bool {
    let Some(arguments) = bounded_cfg_arguments(attribute) else {
        return false;
    };
    let token = |index| {
        arguments
            .child(index)
            .and_then(|syntax_element| text.get(syntax_element.byte_range()))
    };
    let comma = match arguments.child_count() {
        6 if token(1) == Some(RustAttribute::Docsrs.as_str()) => 2,
        8 if token(1) == Some(RustAttribute::Feature.as_str())
            && token(2) == Some(K::Equals.as_str())
            && arguments.child(3).is_some_and(|value| {
                value.kind_id() == K::StringLiteral.id()
                    || value.kind_id() == K::RawStringLiteral.id()
            }) =>
        {
            4
        }
        _ => return false,
    };
    if token(0) != Some(K::OpenParen.as_str())
        || token(comma) != Some(K::Comma.as_str())
        || token(comma + 1) != Some(RustAttribute::Doc.as_str())
        || token(comma + 3) != Some(K::CloseParen.as_str())
    {
        return false;
    }
    let Some(documentation) = arguments
        .child(comma + 2)
        .filter(|syntax_element| syntax_element.kind_id() == K::TokenTree.id())
    else {
        return false;
    };
    if comma == 4
        && (documentation.child_count() != 4
            || documentation
                .child(1)
                .and_then(|token| text.get(token.byte_range()))
                != Some(RustAttribute::Cfg.as_str())
            || documentation
                .child(2)
                .is_none_or(|condition| condition.kind_id() != K::TokenTree.id()))
    {
        return false;
    }
    documentation_tokens(documentation, text)
}

fn documentation_tokens(documentation: Node<'_>, text: &str) -> bool {
    if documentation
        .child(0)
        .is_none_or(|syntax_element| syntax_element.kind_id() != K::OpenParen.id())
        || documentation
            .child(documentation.child_count() - 1)
            .is_none_or(|syntax_element| syntax_element.kind_id() != K::CloseParen.id())
    {
        return false;
    }
    let mut cursor = documentation.walk();
    for _ in 0..rift_core::constants::PROJECT_PATH_BYTES_MAX {
        let syntax_element = cursor.node();
        if (syntax_element.kind_id() == K::Metavariable.id()
            || syntax_element.kind_id() == K::TokenRepetition.id())
            || (!syntax_element.is_named()
                && text.get(syntax_element.byte_range()).is_none_or(|token| {
                    token
                        .chars()
                        .any(|value| ['$', '!', '{', '}', '[', ']', ';'].contains(&value))
                }))
            || syntax_element.is_missing()
            || syntax_element.is_error()
        {
            return false;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return true;
            }
        }
    }
    false
}

fn literal_path(attribute: Node<'_>, text: &str) -> Result<crate::RustModulePath, RiftError> {
    let Some(value) = attribute.child_by_field_name("value") else {
        return Ok(crate::RustModulePath::Unknown);
    };
    if !(value.kind_id() == K::StringLiteral.id() || value.kind_id() == K::RawStringLiteral.id())
        || value.named_child_count() != 1
    {
        return Ok(crate::RustModulePath::Unknown);
    }
    let Some(content) = value
        .named_child(0)
        .filter(|syntax_element| syntax_element.kind_id() == K::StringContent.id())
    else {
        return Ok(crate::RustModulePath::Unknown);
    };
    let Some(path) = text.get(content.byte_range()) else {
        return Ok(crate::RustModulePath::Unknown);
    };
    if !crate::RustModulePath::is_source_path(path) {
        return Ok(crate::RustModulePath::Unknown);
    }
    Ok(crate::RustModulePath::Literal {
        path: path.to_owned(),
        range: extract::byte_range(content)?,
    })
}

/// The attached outer attributes and doc comments standing before the
/// visited declaration, nearest first, each beside its text; empty when
/// nothing attaches.
///
/// Walks previous siblings, taking each that is an `attribute_item` or an
/// outer doc comment. The first sibling that fails either test stops the
/// walk, and a blank line between an attachable sibling and the declaration
/// detaches it, matching rustdoc's own attachment rule. Each step reads the
/// previous sibling the shared walk recorded, so the walk costs the run's length.
fn attached_run<'tree, 'text>(
    visited: Visited<'_, 'tree>,
    text: &'text str,
) -> Vec<(Node<'tree>, &'text str)> {
    let mut run = Vec::new();
    let mut front = visited;
    while let Some(previous) = front.previous_sibling() {
        let sibling = previous.syntax_element();
        if !is_attached(sibling) {
            break;
        }
        // tree-sitter guarantees every sibling's byte range indexes validly
        // into the exact text it was parsed from, so these two `None` arms
        // guard a caller contract (text must be that same source), not a
        // reachable parse outcome; no legitimate or malformed source drives
        // `text.get` to fail here.
        let Some(sibling_text) = text.get(sibling.byte_range()) else {
            break;
        };
        let start = authored_start(text, front.syntax_element().start_byte());
        let Some(gap) = text.get(sibling.end_byte()..start) else {
            break;
        };
        if !gap_permits_attachment(sibling_text, gap) {
            break;
        }
        run.push((sibling, sibling_text));
        front = previous;
    }
    run
}

/// Reports whether `syntax element` is an attribute or an outer doc comment, either
/// of which can attach to a following declaration.
fn is_attached(syntax_element: Node<'_>) -> bool {
    let kinds = attachment_kinds();
    let kind_id = syntax_element.kind_id();
    if kind_id == kinds.attribute_item {
        return true;
    }
    if kind_id == kinds.line_comment || kind_id == kinds.block_comment {
        return syntax_element
            .child_by_field_name(OUTER_DOC_MARKER_FIELD)
            .is_some();
    }
    false
}

/// Reports whether `syntax element` is specifically an outer doc comment - `///` or
/// `/** */` - never an attribute. [`declaration_start`] extends a
/// declaration's span over both; only a doc comment carries documentation
/// text.
fn is_doc_comment(syntax_element: Node<'_>) -> bool {
    let kinds = attachment_kinds();
    let kind_id = syntax_element.kind_id();
    (kind_id == kinds.line_comment || kind_id == kinds.block_comment)
        && syntax_element
            .child_by_field_name(OUTER_DOC_MARKER_FIELD)
            .is_some()
}

/// Doc-comment text attached in front of the visited declaration - the same
/// run [`declaration_start`] extends the span over, filtered to outer doc
/// comments alone, since an attribute contributes no text - stripped of
/// comment syntax and joined in source order. Empty when nothing attaches.
pub(super) fn attached_documentation(
    visited: Visited<'_, '_>,
    text: &str,
) -> Result<(Vec<Documentation>, Vec<ByteRange>), RiftError> {
    let mut comments: Vec<&str> = Vec::new();
    let mut ranges = Vec::new();
    for (sibling, sibling_text) in attached_run(visited, text).into_iter().rev() {
        if is_doc_comment(sibling) {
            comments.push(sibling_text);
            ranges.push(extract::byte_range(sibling)?);
        }
    }
    if comments.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let text = comments
        .iter()
        .map(|comment| strip_doc_comment_marker(comment))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((
        vec![Documentation {
            format: DocumentationFormat::Markdown,
            text,
        }],
        ranges,
    ))
}

/// Strips one doc comment's syntax, keeping its written text: `///` (with
/// one following space, when present) from a line comment, or the `/**`
/// `*/` delimiters and surrounding whitespace from a block comment.
///
/// Its only caller passes text `is_doc_comment` already accepted, and the pinned grammar's
/// outer doc markers guarantee that text always starts with `///` or with `/**` and ends
/// with `*/` - `////` and `/***` carry no outer marker at all, so neither reaches this
/// function. The trailing branch has no known input that reaches it.
fn strip_doc_comment_marker(comment: &str) -> String {
    let trimmed = comment.trim_end_matches(['\n', '\r']);
    if let Some(rest) = trimmed.strip_prefix("///") {
        rest.strip_prefix(' ').unwrap_or(rest).to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix("/**")
        .and_then(|rest| rest.strip_suffix("*/"))
    {
        rest.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Reports whether the whitespace between an attachable sibling and the
/// declaration holds at most one line break, so a blank line detaches it.
///
/// A `line_comment` syntax element's own span already ends with the newline that
/// terminates its source line (tree-sitter-rust folds it in so consecutive
/// `///` lines read as adjacent); that swallowed break counts toward the
/// budget the same as one found in the gap, or a comment immediately
/// followed by a blank line would misread as attached.
fn gap_permits_attachment(previous_text: &str, gap: &str) -> bool {
    if !gap.chars().all(char::is_whitespace) {
        return false;
    }
    let swallowed_break = usize::from(previous_text.ends_with('\n'));
    gap.matches('\n').count() + swallowed_break <= 1
}

#[cfg(test)]
mod tests {
    use crate::provider::SyntaxLimits;
    use rift_core::ProjectPath;

    use super::super::RustSyntaxProvider;
    use super::gap_permits_attachment;
    use crate::document::SyntaxSymbol;
    use crate::provider::{SyntaxProvider as _, SyntaxSource};

    fn path() -> ProjectPath {
        ProjectPath::new("src/lib.rs").expect("valid fixture path")
    }

    fn symbols(text: &str) -> Vec<SyntaxSymbol> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::symbols").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("fixture must parse")
            .symbols()
            .to_vec()
    }

    fn span_text<'a>(text: &'a str, symbol: &SyntaxSymbol) -> &'a str {
        let start = usize::try_from(symbol.range.start).expect("fixture span fits usize");
        let end = usize::try_from(symbol.range.end).expect("fixture span fits usize");
        &text[start..end]
    }

    fn item_span_text<'a>(text: &'a str, symbol: &SyntaxSymbol) -> &'a str {
        let start = usize::try_from(symbol.item_range.start).expect("fixture span fits usize");
        let end = usize::try_from(symbol.item_range.end).expect("fixture span fits usize");
        &text[start..end]
    }

    #[test]
    fn struct_span_includes_leading_doc_and_derive() {
        let text = "/// A beacon.\n#[derive(Debug)]\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), text.trim_end());
    }

    #[test]
    fn fn_span_includes_attribute_only_with_no_doc() {
        let text = "#[inline]\npub fn beacon() {}\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), text.trim_end());
    }

    #[test]
    fn enum_span_includes_multi_line_doc() {
        let text = "/// Level.\n/// Second line.\npub enum Level { Low, High }\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), text.trim_end());
    }

    #[test]
    fn block_comment_doc_attaches() {
        let text = "/** Beacon docs. */\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), text.trim_end());
    }

    #[test]
    fn plain_line_comment_does_not_attach() {
        let text = "// just a note\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), "pub struct Beacon;");
    }

    #[test]
    fn blank_line_detaches_leading_doc() {
        let text = "/// Orphaned by a blank line.\n\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), "pub struct Beacon;");
    }

    #[test]
    fn inner_doc_at_file_top_is_excluded_from_first_item() {
        let text = "//! Crate docs.\n\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(span_text(text, &symbols[0]), "pub struct Beacon;");
    }

    #[test]
    fn first_item_doc_with_no_preceding_sibling_is_included() {
        let text = "/// Beacon.\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(symbols[0].range.start, 0);
        assert_eq!(span_text(text, &symbols[0]), text.trim_end());
    }

    #[test]
    fn first_item_own_doc_after_file_level_inner_doc_starts_after_it() {
        let text = "//! Crate docs.\n\n/// Beacon.\npub struct Beacon;\n";
        let symbols = symbols(text);
        let expected_start = text
            .find("/// Beacon.")
            .expect("fixture contains its own doc");
        assert_eq!(
            symbols[0].range.start,
            u64::try_from(expected_start).expect("fits u64")
        );
    }

    #[test]
    fn item_range_excludes_attached_doc_and_attribute() {
        let text = "/// A beacon.\n#[derive(Debug)]\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(item_span_text(text, &symbols[0]), "pub struct Beacon;");
        assert_ne!(symbols[0].range.start, symbols[0].item_range.start);
        assert_eq!(symbols[0].range.end, symbols[0].item_range.end);
    }

    #[test]
    fn item_range_equals_range_with_nothing_attached() {
        let text = "pub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(symbols[0].range, symbols[0].item_range);
    }

    #[test]
    fn adjacent_documented_items_do_not_overlap() {
        let text = "/// Doc A.\nstruct A;\n/// Doc B.\nstruct B;\n";
        let symbols = symbols(text);
        assert_eq!(symbols.len(), 2);
        assert!(symbols[0].range.end <= symbols[1].range.start);
        assert_eq!(span_text(text, &symbols[1]), "/// Doc B.\nstruct B;");
    }

    #[test]
    fn gap_with_non_whitespace_content_does_not_permit_attachment() {
        assert!(!gap_permits_attachment("/// doc\n", "x"));
    }

    #[test]
    fn a_single_line_doc_comment_becomes_one_documentation_entry_with_the_marker_stripped() {
        let text = "/// A beacon.\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(symbols[0].documentation.len(), 1);
        assert_eq!(symbols[0].documentation[0].text, "A beacon.");
        assert_eq!(
            symbols[0].documentation[0].format,
            rift_protocol::read::DocumentationFormat::Markdown
        );
    }

    #[test]
    fn adjacent_doc_comment_lines_join_with_a_newline_in_source_order() {
        let text = "/// Level.\n/// Second line.\npub enum Level {\n    Low,\n}\n";
        let symbols = symbols(text);
        assert_eq!(symbols[0].documentation.len(), 1);
        assert_eq!(symbols[0].documentation[0].text, "Level.\nSecond line.");
    }

    #[test]
    fn a_block_doc_comment_strips_its_delimiters() {
        let text = "/** Beacon docs. */\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_eq!(symbols[0].documentation.len(), 1);
        assert_eq!(symbols[0].documentation[0].text, "Beacon docs.");
    }

    /// An attached attribute is not a doc comment: the declaration's `range` still extends
    /// over it, but `documentation` stays empty.
    #[test]
    fn an_attached_attribute_with_no_doc_comment_leaves_documentation_empty() {
        let text = "#[derive(Debug)]\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert_ne!(
            symbols[0].range, symbols[0].item_range,
            "the attribute still attaches"
        );
        assert!(symbols[0].documentation.is_empty());
    }

    /// A plain `//` comment never attaches at all, so it carries no documentation.
    #[test]
    fn a_plain_comment_leaves_documentation_empty() {
        let text = "// just a note\npub struct Beacon;\n";
        let symbols = symbols(text);
        assert!(symbols[0].documentation.is_empty());
    }

    #[test]
    fn a_declaration_with_nothing_attached_leaves_documentation_empty() {
        let text = "pub struct Beacon;\n";
        let symbols = symbols(text);
        assert!(symbols[0].documentation.is_empty());
    }

    /// A doc comment attached to one declaration never leaks into its neighbor's.
    #[test]
    fn documentation_does_not_leak_across_adjacent_declarations() {
        let text = "/// Doc A.\nstruct A;\nstruct B;\n";
        let symbols = symbols(text);
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].documentation[0].text, "Doc A.");
        assert!(symbols[1].documentation.is_empty());
    }
}
