//! Retains literal module ranges witnessed by the original Rust token-tree rows.

use std::collections::{BTreeMap, HashMap};

use super::{ByteRange, ScopeRange, SyntaxElement};
use crate::rust::{RustGrammarSyntaxKind, RustKeyword};

#[cfg(test)]
std::thread_local! {
    static SCAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn capture(
    source: &str,
    syntax_elements: &[SyntaxElement],
    invocations: &mut [super::MacroInvocation],
    mut functions: Option<(
        &super::Language,
        crate::SyntaxLimits,
        &mut Vec<super::SyntaxSymbol>,
    )>,
) {
    if invocations.is_empty() {
        return;
    }
    let indices = invocations
        .iter()
        .enumerate()
        .map(|(index, (range, _, _))| (*range, index))
        .collect::<BTreeMap<_, _>>();
    let mut previous = BTreeMap::<usize, usize>::new();
    let mut pending = BTreeMap::<usize, (ByteRange, u64, bool, bool)>::new();
    let mut work = 0_usize;
    let mut token_work = 0_usize;
    let mut direct = BTreeMap::<usize, Vec<ByteRange>>::new();
    let mut unknown = std::collections::BTreeSet::new();
    for (index, syntax_element) in syntax_elements.iter().enumerate() {
        let Some(parent_index) = syntax_element.parent else {
            continue;
        };
        let previous_index = previous.insert(parent_index, index);
        let Some(parent) = syntax_elements
            .get(parent_index)
            .filter(|syntax_element| RustGrammarSyntaxKind::TokenTree.matches(syntax_element.kind))
        else {
            continue;
        };
        let Some(invocation) = parent.parent.and_then(|index| syntax_elements.get(index)) else {
            continue;
        };
        let Some(index) = indices.get(&invocation.range).copied() else {
            continue;
        };
        direct.entry(index).or_default().push(syntax_element.range);
        let malformed = syntax_element.has_error || parent.has_error || invocation.has_error;
        if malformed {
            unknown.insert(index);
        }
        if let Some(functions) = functions.as_mut()
            && RustGrammarSyntaxKind::TokenTree.matches(syntax_element.kind)
        {
            capture_function(
                source,
                syntax_element,
                parent_index,
                functions,
                &mut pending,
                (&mut work, &mut token_work),
            );
        }
        if !RustGrammarSyntaxKind::Identifier.matches(syntax_element.kind) {
            continue;
        }
        let start = previous_index.map_or(parent.range.start.saturating_add(1), |index| {
            syntax_elements[index].range.end
        });
        let Some(prefix) = text(
            source,
            ByteRange {
                start,
                end: syntax_element.range.start,
            },
        ) else {
            continue;
        };
        if functions.is_some() && !malformed {
            let trimmed = prefix.trim();
            let public = RustKeyword::PubFn.matches(trimmed);
            if public || RustKeyword::Fn.matches(trimmed) {
                let leading = prefix.len() - prefix.trim_start().len();
                if let Some(start) = u64::try_from(leading)
                    .ok()
                    .and_then(|leading| start.checked_add(leading))
                {
                    pending.insert(parent_index, (syntax_element.range, start, public, false));
                }
            }
        }
        capture_module(
            source,
            syntax_element,
            parent,
            start,
            prefix,
            &mut invocations[index].1,
        );
    }
    for (index, (invocation, modules, children)) in invocations.iter_mut().enumerate() {
        let ranges = direct.remove(&index).unwrap_or_default();
        if !unknown.contains(&index)
            && direct_children_valid(source, *invocation, &ranges, syntax_elements.len())
        {
            *children = Some(ranges);
        }
        let Some(mut context) = Context::new(source, *invocation) else {
            modules.clear();
            continue;
        };
        modules.retain(|module| context.direct(*module));
    }
}

fn capture_module(
    source: &str,
    syntax_element: &SyntaxElement,
    parent: &SyntaxElement,
    start: u64,
    prefix: &str,
    modules: &mut Vec<ByteRange>,
) {
    let Some(keyword) = prefix
        .strip_suffix(' ')
        .and_then(|prefix| prefix.strip_suffix(RustKeyword::Mod.as_str()))
        .or_else(|| prefix.trim_end().strip_suffix(RustKeyword::Mod.as_str()))
    else {
        return;
    };
    let before = keyword.trim();
    if !matches!(before, "" | ";" | RustKeyword::PUB)
        && !before
            .strip_prefix(';')
            .is_some_and(|rest| RustKeyword::Pub.matches(rest.strip_prefix(' ').unwrap_or(rest)))
    {
        return;
    }
    let Some(tail) = text(
        source,
        ByteRange {
            start: syntax_element.range.end,
            end: parent.range.end,
        },
    ) else {
        return;
    };
    let spaces = tail.len() - tail.trim_start().len();
    if !tail.trim_start().starts_with(';') {
        return;
    }
    let leading = prefix
        .find(RustKeyword::Mod.as_str())
        .unwrap_or(prefix.len());
    let Some(start) = start.checked_add(u64::try_from(leading).unwrap_or(u64::MAX)) else {
        return;
    };
    let Some(end) = syntax_element
        .range
        .end
        .checked_add(u64::try_from(spaces + 1).unwrap_or(u64::MAX))
    else {
        return;
    };
    let range = ByteRange { start, end };
    modules.push(range);
}

fn capture_function(
    source: &str,
    syntax_element: &SyntaxElement,
    parent_index: usize,
    functions: &mut (
        &super::Language,
        crate::SyntaxLimits,
        &mut Vec<super::SyntaxSymbol>,
    ),
    pending: &mut BTreeMap<usize, (ByteRange, u64, bool, bool)>,
    work: (&mut usize, &mut usize),
) {
    let (language, limits, symbols) = functions;
    let (work, token_work) = work;
    let first = text(source, syntax_element.range)
        .and_then(|text| text.as_bytes().first())
        .copied();
    if first == Some(b'(') {
        if let Some(candidate) = pending.get_mut(&parent_index) {
            candidate.3 = true;
        }
    } else if first == Some(b'{')
        && let Some((name, start, public, true)) = pending.remove(&parent_index)
    {
        let header = ByteRange {
            start,
            end: syntax_element.range.start,
        };
        let width = usize::try_from(syntax_element.range.end.saturating_sub(header.start)).ok();
        if let Some(next) =
            width.and_then(|width| limits.advance(*work, width, limits.source_bytes_max()))
        {
            *work = next;
            if limits.accepts_rows(symbols.len().saturating_add(1))
                && function_header(source, header, name, *limits, token_work)
                && tokens(source, syntax_element.range, *limits, |_| {
                    let Some(next) = limits.advance(*token_work, 1, limits.syntax_elements_max())
                    else {
                        return false;
                    };
                    *token_work = next;
                    true
                })
                && let Some(symbol) = crate::rust::literal_function(
                    source,
                    language,
                    name,
                    ByteRange {
                        start,
                        end: syntax_element.range.end,
                    },
                    syntax_element.range,
                    public,
                )
            {
                symbols.push(symbol);
            }
        }
    }
}

fn text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

// Match the parser's single BOM at byte zero without changing original offsets.
fn after_file_bom(source: &str, range: ByteRange) -> ByteRange {
    const UTF8_BOM_BYTES: u64 = 3;
    if range.start == 0 && source.starts_with('\u{feff}') {
        return ByteRange {
            start: UTF8_BOM_BYTES,
            ..range
        };
    }
    range
}

// The source identity and original syntax element rows establish the capture. Restoration checks
// the literal bytes and rejects ranges inside strings, comments, or nested groups.
pub(crate) struct Context<'source> {
    source: &'source str,
    invocation: ByteRange,
    offset: usize,
    stack: Vec<u8>,
    boundary: Option<usize>,
    depth_max: Option<usize>,
    groups: Option<&'source ScopeGroups>,
    peak: usize,
    valid: bool,
}

impl<'source> Context<'source> {
    pub(crate) fn new(source: &'source str, invocation: ByteRange) -> Option<Self> {
        text(source, invocation)?;
        Some(Self {
            source,
            invocation,
            offset: 0,
            stack: Vec::new(),
            boundary: None,
            depth_max: None,
            groups: None,
            peak: 0,
            valid: true,
        })
    }

    pub(crate) fn direct(&mut self, module: ByteRange) -> bool {
        if !self.valid || !module_name(self.source, module) {
            return false;
        }
        let Some(prefix) = text(
            self.source,
            ByteRange {
                start: self.invocation.start,
                end: module.start,
            },
        ) else {
            self.valid = false;
            return false;
        };
        if self.offset > prefix.len() || !self.scan(prefix) {
            self.valid = false;
            return false;
        }
        if self.stack.as_slice() != b"{" {
            return false;
        }
        let Some(boundary) = self.boundary else {
            return false;
        };
        let visibility = prefix[boundary..].split_whitespace().collect::<String>();
        [
            "",
            RustKeyword::Pub.as_str(),
            RustKeyword::PubCrate.as_str(),
            RustKeyword::PubSelf.as_str(),
            RustKeyword::PubSuper.as_str(),
        ]
        .contains(&visibility.as_str())
    }

    fn scan(&mut self, prefix: &str) -> bool {
        self.scan_to(prefix, None, None)
    }

    fn scan_to(
        &mut self,
        prefix: &str,
        depth_max: Option<usize>,
        mut callback: Option<&mut dyn FnMut(ByteRange) -> bool>,
    ) -> bool {
        let bytes = prefix.as_bytes();
        let mut checkpoint = 1024;
        while self.offset < bytes.len() {
            #[cfg(test)]
            SCAN_STEPS.set(SCAN_STEPS.get() + 1);
            let start = self.offset;
            if start >= checkpoint {
                if !crate::work::proceed(crate::SyntaxProgress::Walking) {
                    return false;
                }
                checkpoint = start.saturating_add(1024);
            }
            // Whitespace never emits a token or changes the scope stack.
            // Skip the run before looking for a literal or calling the visitor.
            if bytes[start].is_ascii_whitespace() {
                self.offset = bytes.len() - bytes[start..].trim_ascii_start().len();
                continue;
            }
            if matches!(bytes[start], b'r' | b'b' | b'c') {
                match raw_string_end(prefix, self.offset) {
                    Ok(Some(end)) => {
                        self.offset = end;
                        if !self.record(start, &mut callback) {
                            return false;
                        }
                        continue;
                    }
                    Err(()) => return false,
                    Ok(None) => {}
                }
            }
            match bytes[self.offset] {
                b'"' => {
                    let Some(end) = quoted_end(prefix, self.offset) else {
                        return false;
                    };
                    self.offset = end;
                }
                b'\'' => {
                    let Some(end) = apostrophe_end(prefix, self.offset) else {
                        return false;
                    };
                    self.offset = end;
                }
                b'/' if matches!(bytes.get(start + 1), Some(b'/' | b'*')) => {
                    if !self.skip_comment(prefix) {
                        return false;
                    }
                    continue;
                }
                open @ (b'(' | b'[' | b'{') => {
                    if !self.open_group(open, depth_max, &mut callback) {
                        return false;
                    }
                    continue;
                }
                close @ (b')' | b']' | b'}') => {
                    let expected = match close {
                        b')' => b'(',
                        b']' => b'[',
                        _ => b'{',
                    };
                    if self.stack.pop() != Some(expected) {
                        return false;
                    }
                    self.offset += 1;
                    if depth_max.is_some() && self.stack.is_empty() {
                        return self.record(start, &mut callback);
                    }
                    // An outer attribute ends before the item's visibility.
                    // The item parser checks the attribute itself.
                    if self.stack.len() == 1
                        && (close == b'}'
                            || (close == b']'
                                && self.boundary.is_some_and(|at| {
                                    prefix[at..start].trim_start().starts_with("#[")
                                })))
                    {
                        self.boundary = Some(self.offset);
                    }
                }
                b';' if self.stack.len() == 1 => {
                    self.offset += 1;
                    self.boundary = Some(self.offset);
                }
                byte if callback.is_some() && identifier_byte(byte) => {
                    self.offset += 1;
                    while bytes
                        .get(self.offset)
                        .is_some_and(|byte| identifier_byte(*byte))
                    {
                        self.offset += 1;
                    }
                }
                byte if callback.is_some() && !byte.is_ascii() => return false,
                _ => self.offset += 1,
            }
            if !self.record(start, &mut callback) {
                return false;
            }
        }
        true
    }

    fn skip_comment(&mut self, prefix: &str) -> bool {
        let bytes = prefix.as_bytes();
        let start = self.offset + 2;
        if bytes[self.offset + 1] == b'/' {
            self.offset = start;
            while self.offset < bytes.len() && bytes[self.offset] != b'\n' {
                self.offset += 1;
            }
        } else {
            let Some(end) = prefix[start..].find("*/") else {
                return false;
            };
            // Nested comments remain unsupported by this literal context check.
            if prefix[start..start + end].contains("/*") {
                return false;
            }
            self.offset = start + end + 2;
        }
        if self.stack.len() == 1 {
            self.boundary = Some(self.offset);
        }
        true
    }

    fn open_group(
        &mut self,
        open: u8,
        depth_max: Option<usize>,
        callback: &mut Option<&mut dyn FnMut(ByteRange) -> bool>,
    ) -> bool {
        let start = self.offset;
        if open == b'{'
            && let Some(groups) = self.groups
        {
            let at = self.invocation.start + start as u64;
            if let Some(&(end, depth)) = groups.0.get(&at)
                && end <= self.invocation.end
            {
                self.peak = self.peak.max(self.stack.len().saturating_add(depth));
                if depth_max
                    .or(self.depth_max)
                    .is_some_and(|limit| self.peak > limit)
                {
                    return false;
                }
                self.offset = usize::try_from(end - self.invocation.start)
                    .expect("a checked group lies inside the source");
                return true;
            }
        }
        self.stack.push(open);
        self.peak = self.peak.max(self.stack.len());
        if depth_max
            .or(self.depth_max)
            .is_some_and(|limit| self.stack.len() > limit)
        {
            return false;
        }
        self.offset += 1;
        if self.stack.len() == 1 && open == b'{' {
            self.boundary = Some(self.offset);
        }
        self.record(start, callback)
    }

    fn record(
        &self,
        start: usize,
        callback: &mut Option<&mut dyn FnMut(ByteRange) -> bool>,
    ) -> bool {
        let Some(callback) = callback else {
            return true;
        };
        let range = u64::try_from(start)
            .ok()
            .and_then(|start| self.invocation.start.checked_add(start))
            .zip(
                u64::try_from(self.offset)
                    .ok()
                    .and_then(|end| self.invocation.start.checked_add(end)),
            );
        range.is_some_and(|(start, end)| callback(ByteRange { start, end }))
    }
}

fn module_name(source: &str, module: ByteRange) -> bool {
    let Some(item) = text(source, module) else {
        return false;
    };
    let Some(name) = item
        .strip_prefix(RustKeyword::Mod.as_str())
        .and_then(|rest| rest.strip_suffix(';'))
    else {
        return false;
    };
    if !name.starts_with(char::is_whitespace) {
        return false;
    }
    let name = name.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || !name.as_bytes()[0].is_ascii_alphabetic() && name.as_bytes()[0] != b'_'
    {
        return false;
    }
    true
}

/// Checks complete direct named token ranges against the original invocation text.
pub(crate) fn direct_children_valid(
    source: &str,
    invocation: ByteRange,
    children: &[ByteRange],
    depth_max: usize,
) -> bool {
    let Some(invoked) = text(source, invocation) else {
        return false;
    };
    let Some((name, body)) = invoked.split_once('!') else {
        return false;
    };
    if !identifier(name.trim()) {
        return false;
    }
    let body = body.trim_start();
    if group_end(body, depth_max) != Some(body.len()) {
        return false;
    }
    let Some(start) = invoked.len().checked_sub(body.len()).and_then(|offset| {
        invocation
            .start
            .checked_add(u64::try_from(offset + 1).ok()?)
    }) else {
        return false;
    };
    let Some(end) = invocation.end.checked_sub(1) else {
        return false;
    };
    let mut previous = start;
    for child in children {
        if child.start < previous || child.start >= child.end || child.end > end {
            return false;
        }
        let Some(gap) = text(
            source,
            ByteRange {
                start: previous,
                end: child.start,
            },
        ) else {
            return false;
        };
        let Some(token) = text(source, *child) else {
            return false;
        };
        if !anonymous_gap(gap) || !named_token(token, depth_max) {
            return false;
        }
        if source
            .get(
                usize::try_from(child.start.saturating_sub(1)).unwrap_or(usize::MAX)
                    ..usize::try_from(child.start).unwrap_or(usize::MAX),
            )
            .is_some_and(|before| before.bytes().all(identifier_byte))
            && token.bytes().next().is_some_and(identifier_byte)
        {
            return false;
        }
        previous = child.end;
    }
    text(
        source,
        ByteRange {
            start: previous,
            end,
        },
    )
    .is_some_and(anonymous_gap)
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn identifier(value: &str) -> bool {
    let value = value.strip_prefix("r#").unwrap_or(value);
    value
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && value.bytes().all(identifier_byte)
}

fn anonymous_gap(value: &str) -> bool {
    let mut rest = value;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|character: char| character.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }
        let length = rest
            .bytes()
            .take_while(|byte| identifier_byte(*byte))
            .count();
        if length != 0 {
            // Exact unnamed tokens in tree-sitter-rust's token_tree grammar.
            if !matches!(
                &rest[..length],
                RustKeyword::AS
                    | RustKeyword::ASYNC
                    | RustKeyword::AWAIT
                    | RustKeyword::BREAK
                    | RustKeyword::CONST
                    | RustKeyword::CONTINUE
                    | RustKeyword::DEFAULT
                    | RustKeyword::ENUM
                    | RustKeyword::FN
                    | RustKeyword::FOR
                    | RustKeyword::GEN
                    | RustKeyword::IF
                    | RustKeyword::IMPL
                    | RustKeyword::LET
                    | RustKeyword::LOOP
                    | RustKeyword::MATCH
                    | RustKeyword::MOD
                    | RustKeyword::PUB
                    | RustKeyword::RETURN
                    | RustKeyword::STATIC
                    | RustKeyword::STRUCT
                    | RustKeyword::TRAIT
                    | RustKeyword::TYPE
                    | RustKeyword::UNION
                    | RustKeyword::UNSAFE
                    | RustKeyword::USE
                    | RustKeyword::WHERE
                    | RustKeyword::WHILE
            ) {
                return false;
            }
            rest = &rest[length..];
        } else {
            let byte = rest.as_bytes()[0];
            if byte == b'\'' {
                if rest == "'" {
                    return true;
                }
                let Some(end) = apostrophe_end(rest, 0) else {
                    return false;
                };
                let Some(name) = rest.get(1..end).filter(|name| identifier(name)) else {
                    return false;
                };
                if !anonymous_gap(name) {
                    return false;
                }
                rest = &rest[end..];
                continue;
            }
            if !b"!#$%&*+,-./:;<=>?@^|~".contains(&byte)
                || rest.starts_with("//")
                || rest.starts_with("/*")
            {
                return false;
            }
            rest = &rest[1..];
        }
    }
    true
}

fn named_token(value: &str, depth_max: usize) -> bool {
    if identifier(value) {
        return true;
    }
    if value
        .as_bytes()
        .first()
        .is_some_and(|byte| b"([{\"".contains(byte))
    {
        if value.starts_with('"') {
            return quoted_end(value, 0) == Some(value.len());
        }
        return group_end(value, depth_max) == Some(value.len());
    }
    if value.starts_with("//") {
        return value
            .find('\n')
            .is_none_or(|end| end == value.len().saturating_sub(1));
    }
    if value.starts_with("/*") {
        return value.ends_with("*/") && !value[2..value.len().saturating_sub(2)].contains("/*");
    }
    if let Ok(Some(end)) = raw_string_end(value, 0) {
        return end == value.len();
    }
    if let Some(character) = value
        .strip_prefix('b')
        .filter(|rest| rest.starts_with('\''))
    {
        return apostrophe_end(character, 0) == Some(character.len());
    }
    if let Some(string) = value
        .strip_prefix('b')
        .or_else(|| value.strip_prefix('c'))
        .filter(|rest| rest.starts_with('"'))
    {
        return quoted_end(string, 0) == Some(string.len());
    }
    if value.starts_with('\'') {
        return apostrophe_end(value, 0) == Some(value.len());
    }
    value.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
}

fn quoted_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut offset = start.checked_add(1)?;
    while offset < bytes.len() {
        match bytes[offset] {
            b'\\' => offset = offset.checked_add(2)?,
            b'"' => return offset.checked_add(1),
            _ => offset += 1,
        }
    }
    None
}

fn apostrophe_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let content = start.checked_add(1)?;
    let mut end = content;
    if bytes.get(content) == Some(&b'\\') {
        end = content.checked_add(2)?;
        match bytes.get(content + 1)? {
            b'x' => {
                let tail = source.get(end..end.checked_add(2)?)?;
                if !tail.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                end += 2;
            }
            b'u' if bytes.get(end) == Some(&b'{') => {
                let tail = source.get(end + 1..)?;
                let close = tail.find('}')?;
                if close == 0 || !tail[..close].bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                end += close + 2;
            }
            b'u' => {
                let tail = source.get(end..end.checked_add(4)?)?;
                if !tail.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                end += 4;
            }
            _ => {}
        }
    } else {
        let character = source.get(content..)?.chars().next()?;
        if character == '\n' || character == '\r' {
            return None;
        }
        end += character.len_utf8();
    }
    if bytes.get(end) == Some(&b'\'') {
        return end.checked_add(1);
    }
    if bytes.get(content) == Some(&b'\\') {
        return None;
    }
    end = content;
    while bytes.get(end).is_some_and(|byte| identifier_byte(*byte)) {
        end += 1;
    }
    identifier(source.get(content..end)?).then_some(end)
}

fn raw_string_end(source: &str, start: usize) -> Result<Option<usize>, ()> {
    let bytes = source.as_bytes();
    let mut offset = start;
    if matches!(bytes.get(offset), Some(b'b' | b'c')) {
        offset += 1;
    }
    if bytes.get(offset) != Some(&b'r') {
        return Ok(None);
    }
    offset += 1;
    let hashes = offset;
    while bytes.get(offset) == Some(&b'#') {
        offset += 1;
    }
    if bytes.get(offset) != Some(&b'"') {
        return Ok(None);
    }
    let count = offset - hashes;
    if count > usize::from(u8::MAX) {
        return Err(());
    }
    offset += 1;
    while offset < bytes.len() {
        if bytes[offset] == b'"'
            && bytes
                .get(offset + 1..offset + 1 + count)
                .is_some_and(|tail| tail.iter().all(|byte| *byte == b'#'))
        {
            return Ok(Some(offset + 1 + count));
        }
        offset += 1;
    }
    Err(())
}

fn group_end(source: &str, depth_max: usize) -> Option<usize> {
    if !source
        .as_bytes()
        .first()
        .is_some_and(|byte| b"([{".contains(byte))
    {
        return None;
    }
    let mut context = Context::new(
        source,
        ByteRange {
            start: 0,
            end: u64::try_from(source.len()).ok()?,
        },
    )?;
    context
        .scan_to(source, Some(depth_max), None)
        .then_some(context.offset)
        .filter(|_| context.stack.is_empty())
}

pub(super) fn capture_scope(
    source: &str,
    syntax_elements: &[SyntaxElement],
) -> Option<Vec<super::Scope>> {
    syntax_elements.iter().find(|syntax_element| {
        RustGrammarSyntaxKind::SourceFile.matches(syntax_element.kind)
            && syntax_element.parent.is_none()
    })?;
    let mut rows = Vec::new();
    let mut parents = HashMap::new();
    for (index, syntax_element) in syntax_elements.iter().enumerate() {
        crate::work::check(index).ok()?;
        let root = RustGrammarSyntaxKind::SourceFile.matches(syntax_element.kind)
            && syntax_element.parent.is_none();
        let module = RustGrammarSyntaxKind::DeclarationList.matches(syntax_element.kind)
            && syntax_element
                .parent
                .and_then(|parent| syntax_elements.get(parent))
                .is_some_and(|parent| RustGrammarSyntaxKind::ModItem.matches(parent.kind));
        if root || module {
            // The parsed root starts at the first token; the scope is the whole file.
            let range = if root {
                ScopeRange::File
            } else {
                ScopeRange::Inner(syntax_element.range)
            };
            parents.insert(index, rows.len());
            rows.push((range, Vec::new(), !syntax_element.has_error));
        }
    }
    for (index, syntax_element) in syntax_elements.iter().enumerate() {
        crate::work::check(index).ok()?;
        // Comments hold no token: a comment edit leaves the scope rows equal.
        if RustGrammarSyntaxKind::LineComment.matches(syntax_element.kind)
            || RustGrammarSyntaxKind::BlockComment.matches(syntax_element.kind)
        {
            continue;
        }
        if let Some(&row) = syntax_element.parent.and_then(|index| parents.get(&index)) {
            let parent = &mut rows[row];
            parent.1.push(syntax_element.range);
            parent.2 &= !syntax_element.has_error;
            // A damaged import cannot establish which names are in scope.
            // Its error can be inside the use tree. Inspect only direct
            // imports so damage in a nested module or function stays local.
            if RustGrammarSyntaxKind::UseDeclaration.matches(syntax_element.kind)
                || RustGrammarSyntaxKind::ExternCrateDeclaration.matches(syntax_element.kind)
            {
                parent.2 &= !syntax_elements[index + 1..]
                    .iter()
                    .take_while(|child| syntax_element.range.encloses(child.range))
                    .any(|child| child.has_error);
            }
        }
    }
    // The walk records parents before children. Check each body before
    // using its delimiters in the enclosing item.
    let mut groups = ScopeGroups::default();
    let mut scopes = Vec::with_capacity(rows.len());
    for (index, (range, children, valid)) in rows.into_iter().rev().enumerate() {
        crate::work::check(index).ok()?;
        let complete =
            valid && groups.children_valid(source, range, &children, syntax_elements.len());
        scopes.push((range, complete.then_some(children)));
    }
    scopes.reverse();
    Some(scopes)
}

/// The closing offset and greatest relative delimiter depth of each module body.
#[derive(Default)]
pub(crate) struct ScopeGroups(HashMap<u64, (u64, usize)>);

impl ScopeGroups {
    pub(crate) fn children_valid(
        &mut self,
        source: &str,
        scope: ScopeRange,
        children: &[ByteRange],
        depth_max: usize,
    ) -> bool {
        let (start, end) = match scope {
            ScopeRange::File => {
                let Ok(end) = u64::try_from(source.len()) else {
                    return false;
                };
                (
                    after_file_bom(source, ByteRange { start: 0, end }).start,
                    end,
                )
            }
            ScopeRange::Inner(range) => {
                let Some(scope) = text(source, range) else {
                    return false;
                };
                let Some(mut context) = Context::new(source, range) else {
                    return false;
                };
                context.groups = Some(self);
                let balanced = scope.starts_with('{')
                    && scope.ends_with('}')
                    && context.scan_to(scope, Some(depth_max), None)
                    && context.stack.is_empty()
                    && context.offset == scope.len();
                let peak = if balanced { context.peak } else { usize::MAX };
                self.0.insert(range.start, (range.end, peak));
                if !balanced {
                    return false;
                }
                let Some(start) = range.start.checked_add(1) else {
                    return false;
                };
                let Some(end) = range.end.checked_sub(1) else {
                    return false;
                };
                (start, end)
            }
        };
        let mut previous = start;
        for (index, child) in children.iter().enumerate() {
            if index != 0 && crate::work::check(index).is_err() {
                return false;
            }
            if child.start < previous || child.start >= child.end || child.end > end {
                return false;
            }
            if !gap_holds_no_token(
                source,
                ByteRange {
                    start: previous,
                    end: child.start,
                },
                depth_max,
            ) {
                return false;
            }
            let Some(value) = text(source, *child) else {
                return false;
            };
            let Some(mut context) = Context::new(source, *child) else {
                return false;
            };
            context.depth_max = Some(depth_max);
            context.groups = Some(self);
            if !context.scan(value) || !context.stack.is_empty() {
                return false;
            }
            previous = child.end;
        }
        gap_holds_no_token(
            source,
            ByteRange {
                start: previous,
                end,
            },
            depth_max,
        )
    }
}

/// Whether `gap` holds only whitespace and comments: the scanner visits no token in it, so
/// an item left out of the children still fails.
fn gap_holds_no_token(source: &str, gap: ByteRange, depth_max: usize) -> bool {
    let Some(value) = text(source, gap) else {
        return false;
    };
    if value.chars().all(char::is_whitespace) {
        return true;
    }
    let Some(mut context) = Context::new(source, gap) else {
        return false;
    };
    context.depth_max = Some(depth_max);
    context.scan_to(value, None, Some(&mut |_| false)) && context.stack.is_empty()
}

/// Visits bounded original token ranges with the existing literal source scanner.
///
/// The caller supplies original captured source and its checked range. Comments are
/// omitted; literals remain whole. Invalid groups, unsupported text, exhausted bounds,
/// or a refused callback return `false`. This operation stores no token table.
pub fn tokens(
    source: &str,
    range: ByteRange,
    limits: crate::SyntaxLimits,
    mut callback: impl FnMut(ByteRange) -> bool,
) -> bool {
    if !limits.accepts_bytes(source.len()) {
        return false;
    }
    let range = after_file_bom(source, range);
    let Some(value) = text(source, range) else {
        return false;
    };
    let Some(mut context) = Context::new(source, range) else {
        return false;
    };
    context.depth_max = (!limits.by_part()).then_some(limits.syntax_depth_max());
    let mut count = 0_usize;
    let mut bounded = |range| {
        let Some(next) = limits.advance(count, 1, limits.syntax_elements_max()) else {
            return false;
        };
        count = next;
        callback(range)
    };
    context.scan_to(value, None, Some(&mut bounded)) && context.stack.is_empty()
}

fn function_header(
    source: &str,
    range: ByteRange,
    name: ByteRange,
    limits: crate::SyntaxLimits,
    work: &mut usize,
) -> bool {
    let mut rows = Vec::new();
    if !tokens(source, range, limits, |range| {
        let Some(next) = limits.advance(*work, 1, limits.syntax_elements_max()) else {
            return false;
        };
        *work = next;
        let Some(value) = text(source, range) else {
            return false;
        };
        rows.push((range, value));
        true
    }) {
        return false;
    }
    let offset = usize::from(
        rows.first()
            .is_some_and(|(_, value)| RustKeyword::Pub.matches(value)),
    );
    if rows.get(offset).map(|(_, value)| *value) != Some(RustKeyword::Fn.as_str())
        || rows.get(offset + 1).map(|(range, _)| *range) != Some(name)
    {
        return false;
    }
    let values = rows[offset..]
        .iter()
        .map(|(_, value)| *value)
        .collect::<Vec<_>>();
    function_header_tokens(&values)
}

pub(super) fn function_header_tokens(input: &[&str]) -> bool {
    if input.first() != Some(&RustKeyword::Fn.as_str())
        || input.get(1).is_none_or(|value| !identifier(value))
    {
        return false;
    }
    let mut input = &input[2..];
    if consume(&mut input, "<") {
        loop {
            let Some(value) = input.first() else {
                return false;
            };
            if !identifier(value) && !value.strip_prefix('\'').is_some_and(identifier) {
                return false;
            }
            input = &input[1..];
            if consume(&mut input, ">") {
                break;
            }
            if !consume(&mut input, ",") {
                return false;
            }
        }
    }
    if !function_parameters(&mut input) {
        return false;
    }
    if consume(&mut input, "-") && (!consume(&mut input, ">") || !type_path(&mut input)) {
        return false;
    }
    if consume(&mut input, RustKeyword::Where.as_str()) {
        loop {
            if !type_path(&mut input) || !consume(&mut input, ":") {
                return false;
            }
            loop {
                if input
                    .first()
                    .is_some_and(|value| value.strip_prefix('\'').is_some_and(identifier))
                {
                    input = &input[1..];
                } else if !type_path(&mut input) {
                    return false;
                }
                if !consume(&mut input, "+") {
                    break;
                }
            }
            if input.is_empty() {
                break;
            }
            if !consume(&mut input, ",") {
                return false;
            }
            if input.is_empty() {
                break;
            }
        }
    }
    input.is_empty()
}

fn function_parameters(input: &mut &[&str]) -> bool {
    if !consume(input, "(") {
        return false;
    }
    if !consume(input, ")") {
        loop {
            let Some(value) = input.first() else {
                return false;
            };
            if !identifier(value) {
                return false;
            }
            *input = &input[1..];
            if !consume(input, ":") || !type_path(input) {
                return false;
            }
            if consume(input, ")") {
                break;
            }
            if !consume(input, ",") {
                return false;
            }
            if consume(input, ")") {
                break;
            }
        }
    }
    true
}

fn consume(input: &mut &[&str], expected: &str) -> bool {
    if input.first().copied() != Some(expected) {
        return false;
    }
    *input = &input[1..];
    true
}

fn type_path(input: &mut &[&str]) -> bool {
    if !literal_path(input) {
        return false;
    }
    if consume(input, "<") {
        loop {
            if input
                .first()
                .is_some_and(|value| value.strip_prefix('\'').is_some_and(identifier))
            {
                *input = &input[1..];
            } else if !literal_path(input) {
                return false;
            }
            if consume(input, ">") {
                break;
            }
            if !consume(input, ",") {
                return false;
            }
        }
    }
    true
}

fn literal_path(input: &mut &[&str]) -> bool {
    loop {
        let Some(value) = input.first() else {
            return false;
        };
        if !identifier(value) {
            return false;
        }
        *input = &input[1..];
        if input.get(..2) != Some(&[":", ":"][..]) {
            return true;
        }
        *input = &input[2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SyntaxLimits, SyntaxSource, registry};

    #[test]
    fn nested_module_scopes_keep_delimiter_work_linear() {
        let path = rift_core::ProjectPath::new("sample.rs").expect("path");
        let text = format!(
            "{}fn leaf() {{ let _ = \"}}\"; }}{}",
            "mod m {".repeat(800),
            "}".repeat(800)
        );
        SCAN_STEPS.set(0);
        let doc = registry::provider_for_extension("rs")
            .expect("Rust")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: None,
                },
                SyntaxLimits::DEFAULT.for_index(),
            )
            .expect("modules");
        let steps = SCAN_STEPS.get();
        let scopes = doc.facts().scope().expect("scopes");
        assert_eq!(scopes.len(), 801);
        assert!(scopes.iter().all(|(_, children)| children.is_some()));
        assert!(
            steps <= 4 * text.len(),
            "{steps} steps for {} bytes",
            text.len()
        );
    }

    #[test]
    fn delimiter_scan_checks_progress_inside_one_group() {
        let text = format!("{{{}}}", "a;".repeat(5000));
        let result = crate::with_syntax_work(
            |_| rift_error::errors::index::workspace_cancelled().fail(),
            || Ok(group_end(&text, 10)),
        );
        assert!(result.is_err());
    }
}
