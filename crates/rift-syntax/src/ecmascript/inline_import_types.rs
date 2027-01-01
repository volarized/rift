//! Checks written import types against a byte-preserving TypeScript parse.

use crate::EcmaScriptKeyword;
use rift_core::constants::PROJECT_PATH_BYTES_MAX;
use rift_error::errors;
use tree_sitter::{Node, Parser, Tree};

mod checked_type_aliases;
pub(super) use checked_type_aliases::recover as recover_type_aliases;

use crate::EcmaScriptNodeKind;
use crate::{ByteRange, SyntaxLimits, SyntaxSource, failure::RiftError};

use super::parser_for_ranges;

/// The written parts of a checked inline TypeScript type import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedInlineTypeImport {
    /// The relative module name inside its quotes.
    pub module: ByteRange,
    /// The written type identifier after the specifier.
    pub qualifier: ByteRange,
    /// The written name of the declaration whose type uses the import.
    pub owner_name: ByteRange,
    /// The parser kind of the owning declaration.
    pub owner_kind: &'static str,
}

#[derive(Debug)]
struct Candidate {
    prefix: std::ops::Range<usize>,
    module: std::ops::Range<usize>,
    qualifier: usize,
}

pub(crate) fn check(
    grammar: &tree_sitter::Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
) -> Result<Vec<CheckedInlineTypeImport>, RiftError> {
    limits.admit_source(source)?;
    let candidates = bounded_candidates(source, limits, |specifier| {
        specifier.starts_with(b"./") || specifier.starts_with(b"../")
    })?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut parser = parser_for_ranges(grammar, &[])?;
    let original = crate::held_tree::parse(&mut parser, source.text, limits, None)
        .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    let Some((tree, candidates)) = comparison_tree(
        &mut parser,
        original.root_node(),
        source,
        limits,
        candidates,
    )?
    else {
        return Ok(Vec::new());
    };
    let root = tree.root_node();
    let mut checked = Vec::new();
    for candidate in &candidates {
        if let Some(import) = checked_candidate(root, candidate, limits.ancestor_steps(root)) {
            checked.push(import);
        }
    }
    Ok(checked)
}

/// Creates the parser shared by all documentation types in one file visit.
pub(crate) fn documented_type_parser() -> Result<Parser, RiftError> {
    parser_for_ranges(&crate::TypeScriptDialect::TypeScript.grammar(), &[])
}

/// Parses a documentation type with the same byte-preserving import substitution
/// used for TypeScript inline import qualifiers. Ranges refer to `text`.
pub(crate) fn parse_documented_type(
    parser: &mut Parser,
    text: &str,
) -> Option<(Tree, Vec<(ByteRange, ByteRange)>)> {
    let imports = candidates(text, text.len(), |_| true)?;
    let mut comparison = mask_candidates(text, &imports);
    // JSDoc's nullable, non-nullable, optional and variadic wrappers carry their
    // inner type. Preserve offsets while removing wrappers around the whole type.
    let start = "type _ = ".len();
    let end = comparison.len().checked_sub(1)?;
    normalize_documented_type(&mut comparison[start..end]);
    normalize_closure_types(&mut comparison[start..end]);
    let tree = parser.parse(&comparison, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let imports = imports
        .into_iter()
        .filter_map(|candidate| {
            let qualifier =
                root.named_descendant_for_byte_range(candidate.qualifier, candidate.qualifier + 1)?;
            if qualifier.start_byte() != candidate.qualifier
                || !EcmaScriptNodeKind::TypeIdentifier.matches(qualifier.kind())
            {
                return None;
            }
            Some((
                ByteRange {
                    start: u64::try_from(candidate.module.start).ok()?,
                    end: u64::try_from(candidate.module.end).ok()?,
                },
                crate::extract::byte_range(qualifier).ok()?,
            ))
        })
        .collect();
    Some((tree, imports))
}

fn normalize_documented_type(bytes: &mut [u8]) {
    let mut start = 0;
    let mut end = bytes.len();
    loop {
        while start < end && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        while end > start && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if start == end {
            break;
        }
        if matches!(bytes[start], b'?' | b'!') {
            bytes[start] = b' ';
            start += 1;
        } else if bytes[start..end].starts_with(b"...") {
            bytes[start..start + 3].fill(b' ');
            start += 3;
        } else if matches!(bytes[end - 1], b'=' | b'?' | b'!') {
            bytes[end - 1] = b' ';
            end -= 1;
        } else {
            break;
        }
    }
}

/// Delimiters that distinguish object members from documentation type positions.
enum TypeDelimiter {
    Object,
    Tuple,
    TypeArguments,
    Parenthesis { closure: bool },
}

/// Retains type-name offsets while making Closure generics and function types parseable.
/// Function arguments become tuple elements and the return becomes a union member:
/// `function(Foo): Bar` becomes `[        Foo]| Bar`. Only reference sites are read
/// from this tree; it supplies no function shape or assignability facts.
fn normalize_closure_types(bytes: &mut [u8]) {
    let mut at = 0;
    let mut delimiters = Vec::new();
    let mut type_start = true;
    while at < bytes.len() {
        match bytes[at] {
            b'\'' | b'"' | b'`' => {
                type_start = false;
                at = after_type_string(bytes, at);
            }
            b'.' if bytes.get(at + 1) == Some(&b'<') => {
                bytes[at] = b' ';
                at += 1;
            }
            b'.' if bytes.get(at + 1) == Some(&b'.') && bytes.get(at + 2) == Some(&b'.') => {
                type_start = true;
                at += 3;
            }
            b'{' | b'[' | b'<' => {
                let delimiter = match bytes[at] {
                    b'{' => TypeDelimiter::Object,
                    b'[' => TypeDelimiter::Tuple,
                    _ => TypeDelimiter::TypeArguments,
                };
                type_start = !matches!(delimiter, TypeDelimiter::Object);
                delimiters.push(delimiter);
                at += 1;
            }
            b'}' | b']' | b'>' => {
                delimiters.pop();
                type_start = false;
                at += 1;
            }
            b',' | b';' => {
                // Object separators introduce member names; tuple and generic commas introduce types.
                type_start = !matches!(delimiters.last(), Some(TypeDelimiter::Object));
                at += 1;
            }
            b':' | b'|' | b'&' | b'?' | b'!' => {
                type_start = true;
                at += 1;
            }
            b'=' if bytes.get(at + 1) == Some(&b'>') => {
                type_start = true;
                at += 2;
            }
            b'(' => {
                delimiters.push(TypeDelimiter::Parenthesis { closure: false });
                type_start = true;
                at += 1;
            }
            b')' => {
                if matches!(
                    delimiters.pop(),
                    Some(TypeDelimiter::Parenthesis { closure: true })
                ) {
                    bytes[at] = b']';
                    let mut after = at + 1;
                    while bytes.get(after).is_some_and(u8::is_ascii_whitespace) {
                        after += 1;
                    }
                    if bytes.get(after) == Some(&b':') {
                        bytes[after] = b'|';
                    }
                }
                type_start = false;
                at += 1;
            }
            byte if byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$') || byte >= 128 => {
                let start = at;
                at += 1;
                while bytes.get(at).is_some_and(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || *byte >= 128
                }) {
                    at += 1;
                }
                if type_start
                    && std::str::from_utf8(&bytes[start..at])
                        .is_ok_and(|word| EcmaScriptKeyword::Function.matches(word))
                {
                    let mut open = at;
                    while bytes.get(open).is_some_and(u8::is_ascii_whitespace) {
                        open += 1;
                    }
                    if bytes.get(open) == Some(&b'(') {
                        bytes[start..=open].fill(b' ');
                        bytes[start] = b'[';
                        delimiters.push(TypeDelimiter::Parenthesis { closure: true });
                        at = open + 1;
                        continue;
                    }
                }
                type_start = false;
            }
            byte if byte.is_ascii_whitespace() => at += 1,
            _ => {
                type_start = false;
                at += 1;
            }
        }
    }
}

/// Skips a quoted type literal without interpreting its contents as type syntax.
fn after_type_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut at = start + 1;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at = (at + 2).min(bytes.len());
        } else if bytes[at] == quote {
            return at + 1;
        } else {
            at += 1;
        }
    }
    at
}

fn mask_candidates(text: &str, candidates: &[Candidate]) -> Vec<u8> {
    let mut comparison = text.as_bytes().to_vec();
    for candidate in candidates {
        // Keep newlines and byte offsets; the comparison tree contributes no other facts.
        for byte in &mut comparison[candidate.prefix.clone()] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    }
    comparison
}

fn bounded_candidates(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    module_prefix: impl Fn(&[u8]) -> bool,
) -> Result<Vec<Candidate>, RiftError> {
    let maximum = if limits.by_part() {
        source.text.len()
    } else {
        limits.syntax_elements_max()
    };
    candidates(source.text, maximum, module_prefix).ok_or_else(|| {
        errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .error()
    })
}

fn comparison_tree(
    parser: &mut Parser,
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    mut candidates: Vec<Candidate>,
) -> Result<Option<(Tree, Vec<Candidate>)>, RiftError> {
    if root.kind() != EcmaScriptNodeKind::Program.as_str() || root.is_error() {
        return Ok(None);
    }
    candidates.retain(|candidate| original_tokens(root, candidate));
    if candidates.is_empty() {
        return Ok(None);
    }
    let comparison = mask_candidates(source.text, &candidates);
    let comparison = std::str::from_utf8(&comparison)
        .map_err(|_| errors::syntax::parse_cancelled().path(source.path).error())?;
    let tree = crate::held_tree::parse(parser, comparison, limits, None)
        .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    let root = tree.root_node();
    Ok(
        (root.kind() == EcmaScriptNodeKind::Program.as_str() && !root.is_error())
            .then_some((tree, candidates)),
    )
}

fn original_tokens(root: Node<'_>, candidate: &Candidate) -> bool {
    let start = candidate.prefix.start;
    let dot = candidate.prefix.end - 1;
    let quoted = candidate.module.start - 1..candidate.module.end + 1;
    root.descendant_for_byte_range(start, start + EcmaScriptKeyword::Import.as_str().len())
        .is_some_and(|keyword| {
            keyword.byte_range() == (start..start + EcmaScriptKeyword::Import.as_str().len())
                && matches!(
                    EcmaScriptNodeKind::parse(keyword.kind()),
                    Some(
                        EcmaScriptNodeKind::Import
                            | EcmaScriptNodeKind::TypeIdentifier
                            | EcmaScriptNodeKind::Identifier
                    )
                )
        })
        && root
            .named_descendant_for_byte_range(quoted.start, quoted.end)
            .is_some_and(|literal| {
                literal.kind() == EcmaScriptNodeKind::String.as_str()
                    && literal.byte_range() == quoted
                    && !literal.has_error()
            })
        && root
            .descendant_for_byte_range(dot, dot + 1)
            .is_some_and(|separator| {
                EcmaScriptNodeKind::Dot.matches(separator.kind())
                    && separator.byte_range() == (dot..dot + 1)
            })
}

fn candidates(
    text: &str,
    maximum: usize,
    module_prefix: impl Fn(&[u8]) -> bool,
) -> Option<Vec<Candidate>> {
    let mut results = Vec::new();
    let mut consumed = 0;
    for (position, _) in text.match_indices(EcmaScriptKeyword::Import.as_str()) {
        if position < consumed
            || position
                .checked_sub(1)
                .and_then(|previous| text.as_bytes().get(previous))
                .is_some_and(|byte| {
                    byte.is_ascii_alphanumeric()
                        || *byte >= 128
                        || matches!(*byte, b'_' | b'$' | b'.')
                })
        {
            continue;
        }
        if let Some(candidate) = candidate_at(text.as_bytes(), position, &module_prefix) {
            if results.len() == maximum {
                return None;
            }
            consumed = candidate.prefix.end;
            results.push(candidate);
        }
    }
    Some(results)
}

fn candidate_at(
    bytes: &[u8],
    start: usize,
    module_prefix: &impl Fn(&[u8]) -> bool,
) -> Option<Candidate> {
    let open = after_space(
        bytes,
        start.checked_add(EcmaScriptKeyword::Import.as_str().len())?,
    );
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let quote_index = after_space(bytes, open + 1);
    let quote = *bytes.get(quote_index)?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    let module_start = quote_index + 1;
    let rest = bytes.get(module_start..)?;
    if !module_prefix(rest) {
        return None;
    }
    let module_len = rest
        .iter()
        .take(PROJECT_PATH_BYTES_MAX + 1)
        .position(|byte| *byte == quote || matches!(*byte, b'\\' | b'\r' | b'\n'))?;
    let module_end = module_start + module_len;
    if module_len == 0 || bytes.get(module_end) != Some(&quote) {
        return None;
    }
    let close = after_space(bytes, module_end + 1);
    if bytes.get(close) != Some(&b')') {
        return None;
    }
    let dot = after_space(bytes, close + 1);
    if bytes.get(dot) != Some(&b'.') {
        return None;
    }
    let qualifier = after_space(bytes, dot + 1);
    bytes
        .get(qualifier)
        .filter(|byte| !byte.is_ascii_whitespace())?;
    Some(Candidate {
        prefix: start..dot + 1,
        module: module_start..module_end,
        qualifier,
    })
}

fn after_space(bytes: &[u8], mut offset: usize) -> usize {
    while bytes.get(offset).is_some_and(u8::is_ascii_whitespace) {
        offset += 1;
    }
    offset
}

fn checked_candidate(
    root: Node<'_>,
    candidate: &Candidate,
    depth_max: usize,
) -> Option<CheckedInlineTypeImport> {
    let qualifier =
        root.named_descendant_for_byte_range(candidate.qualifier, candidate.qualifier + 1)?;
    if qualifier.start_byte() != candidate.qualifier
        || qualifier.kind() != EcmaScriptNodeKind::TypeIdentifier.as_str()
        || qualifier.has_error()
    {
        return None;
    }
    let (owner, owner_kind) = checked_owner(qualifier, depth_max)?;
    let name = owner.child_by_field_name("name")?;
    if name.has_error() || owner.has_error() {
        return None;
    }
    Some(CheckedInlineTypeImport {
        module: ByteRange {
            start: u64::try_from(candidate.module.start).ok()?,
            end: u64::try_from(candidate.module.end).ok()?,
        },
        qualifier: crate::extract::byte_range(qualifier).ok()?,
        owner_name: crate::extract::byte_range(name).ok()?,
        owner_kind,
    })
}

fn checked_owner(qualifier: Node<'_>, depth_max: usize) -> Option<(Node<'_>, &'static str)> {
    let mut inner = qualifier;
    for _ in 0..depth_max {
        let parent = inner.parent()?;
        match EcmaScriptNodeKind::parse(parent.kind()) {
            Some(
                EcmaScriptNodeKind::UnionType
                | EcmaScriptNodeKind::IntersectionType
                | EcmaScriptNodeKind::ParenthesizedType
                | EcmaScriptNodeKind::ArrayType
                | EcmaScriptNodeKind::GenericType
                | EcmaScriptNodeKind::TypeArguments,
            ) => inner = parent,
            Some(EcmaScriptNodeKind::TypeAliasDeclaration)
                if parent.child_by_field_name("value") == Some(inner) =>
            {
                return Some((parent, EcmaScriptNodeKind::TypeAliasDeclaration.as_str()));
            }
            Some(EcmaScriptNodeKind::TypeAnnotation) => {
                let parameter = parent.parent()?;
                if !matches!(
                    EcmaScriptNodeKind::parse(parameter.kind()),
                    Some(
                        EcmaScriptNodeKind::RequiredParameter
                            | EcmaScriptNodeKind::OptionalParameter
                    )
                ) || parameter.child_by_field_name("type") != Some(parent)
                {
                    return None;
                }
                let parameters = parameter.parent()?;
                let owner = parameters.parent()?;
                return (parameters.kind() == EcmaScriptNodeKind::FormalParameters.as_str()
                    && owner.kind() == EcmaScriptNodeKind::FunctionSignature.as_str()
                    && owner.child_by_field_name("parameters") == Some(parameters))
                .then_some((owner, EcmaScriptNodeKind::FunctionSignature.as_str()));
            }
            _ => return None,
        }
    }
    None
}
