//! Included script and style parses retain ranges into their host's original bytes.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rift_core::line::{LineEnding, lines_inclusive};
use rift_error::{RiftError, errors};
use tree_sitter::{Point, Range};

use crate::{ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxSource, TypeScriptDialect};

/// Host grammar spellings shared by HTML and component grammars.
const RAW_TEXT: &str = "raw_text";
const SCRIPT: &str = "script_element";
const STYLE: &str = "style_element";
const START_TAG: &str = "start_tag";
const ATTRIBUTE: &str = "attribute";
const ATTRIBUTE_NAME: &str = "attribute_name";
const ATTRIBUTE_VALUE: &str = "attribute_value";

/// Language selected by a script or style element's authored attributes.
#[derive(Clone, Copy)]
enum EmbeddedLanguage {
    JavaScript,
    TypeScript,
    Css,
}

#[derive(Clone, Copy)]
enum ScriptScope {
    Module,
    Instance { exports_public: bool },
}

impl ScriptScope {
    const INSTANCE_SCOPE: &'static str = "<instance>";
    const MODULE_ATTRIBUTE: &'static str = "module";
    const SETUP_ATTRIBUTE: &'static str = "setup";
    const CONTEXT_ATTRIBUTE: &'static str = "context";
}

#[derive(Clone, Copy)]
struct EmbeddedSelection {
    language: EmbeddedLanguage,
    scope: ScriptScope,
}

impl EmbeddedSelection {
    fn scope_symbol(self, mut symbol: crate::SyntaxSymbol) -> crate::SyntaxSymbol {
        if let ScriptScope::Instance { exports_public } = self.scope {
            let owner = ScriptScope::INSTANCE_SCOPE;
            symbol.qualified_name = format!("{owner}.{}", symbol.qualified_name);
            symbol.container = Some(match symbol.container {
                Some(container) => format!("{owner}.{container}"),
                None => owner.to_owned(),
            });
            if !exports_public {
                symbol
                    .kinds
                    .retain(|kind| *kind != rift_protocol::read::SymbolKind::Public);
            }
        }
        symbol
    }
}

/// Appends bounded script and style facts to the host grammar's document.
pub(crate) fn append(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    document: &SyntaxDocument,
) -> Result<SyntaxDocument, RiftError> {
    let lines = line_starts(source.text);
    let selections = selected_languages(document, source.text);
    let mut syntax_elements = document.syntax_elements().to_vec();
    let mut symbols = document.symbols().to_vec();
    symbols.extend_from_slice(document.facts().left_out_symbols());
    let mut has_errors = document.has_errors();
    let mut omitted =
        document.left_out_declaration_count() - document.facts().left_out_symbols().len();
    for (index, syntax_element) in document.syntax_elements().iter().enumerate() {
        if syntax_element.kind != RAW_TEXT {
            continue;
        }
        let Some(parent) = syntax_element.parent else {
            continue;
        };
        let Some(&selection) = selections.get(&parent) else {
            continue;
        };
        let depth = syntax_element_depth(document, index) + 1;
        let remaining = remaining_limits(source, limits, syntax_elements.len(), depth)?;
        let range = included_range(source.text, syntax_element.range, &lines);
        let embedded = analyze(selection.language, source, remaining, range)
            .map_err(|error| aggregate_error(error, source, limits))?;
        admit_depth(source, limits, depth, &embedded)?;
        has_errors |= embedded.has_errors();
        omitted = omitted
            .checked_add(
                embedded.left_out_declaration_count() - embedded.facts().left_out_symbols().len(),
            )
            .ok_or_else(|| {
                errors::syntax::too_many_syntax_elements()
                    .path(source.path)
                    .syntax_elements_max(limits.syntax_elements_max())
                    .error()
            })?;
        append_syntax_elements(&mut syntax_elements, &embedded, index);
        symbols.extend(
            embedded
                .symbols()
                .iter()
                .chain(embedded.facts().left_out_symbols())
                .cloned()
                .map(|symbol| selection.scope_symbol(symbol)),
        );
    }
    order_syntax_elements(&mut syntax_elements);
    symbols.sort_by_key(|symbol| symbol.range.start);
    Ok(SyntaxDocument::new(
        document.language().clone(),
        source.path.clone(),
        syntax_elements,
        symbols,
        has_errors,
    )
    .with_source_witness(source)
    .with_syntax_limits(limits)
    .with_left_out_declarations(omitted))
}

fn analyze(
    language: EmbeddedLanguage,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    range: Range,
) -> Result<SyntaxDocument, RiftError> {
    match language {
        EmbeddedLanguage::JavaScript => crate::ecmascript::analyze_included(
            &crate::ShippedLanguage::JavaScript.language(),
            &crate::javascript::javascript_grammar(),
            crate::javascript::javascript_kinds(),
            limits,
            source,
            &[range],
        ),
        EmbeddedLanguage::TypeScript => crate::ecmascript::analyze_included(
            &crate::ShippedLanguage::TypeScript.language(),
            &TypeScriptDialect::TypeScript.grammar(),
            TypeScriptDialect::TypeScript.kinds(),
            limits,
            source,
            &[range],
        ),
        EmbeddedLanguage::Css => crate::css::analyze_included(source, limits, range),
    }
}

fn selected_languages(document: &SyntaxDocument, text: &str) -> BTreeMap<usize, EmbeddedSelection> {
    let mut tags = BTreeMap::new();
    let mut attributes: BTreeMap<usize, BTreeMap<&str, &str>> = BTreeMap::new();
    for (index, syntax_element) in document.syntax_elements().iter().enumerate() {
        let Some(parent) = syntax_element.parent else {
            continue;
        };
        if syntax_element.kind == START_TAG {
            tags.insert(parent, index);
        }
        if syntax_element.kind == ATTRIBUTE
            && let Some((name, value)) = attribute(document, index, text)
        {
            attributes.entry(parent).or_default().insert(name, value);
        }
    }
    tags.into_iter()
        .filter_map(|(parent, tag)| {
            let attribute = attributes.get(&tag);
            let language = attribute.and_then(|values| values.get("lang").copied());
            let script_type = attribute.and_then(|values| values.get("type").copied());
            selection(
                document.syntax_elements()[parent].kind,
                language,
                script_type,
            )
            .map(|language| {
                (
                    parent,
                    EmbeddedSelection {
                        language,
                        scope: script_scope(document, language, attribute),
                    },
                )
            })
        })
        .collect()
}

fn script_scope(
    document: &SyntaxDocument,
    language: EmbeddedLanguage,
    attributes: Option<&BTreeMap<&str, &str>>,
) -> ScriptScope {
    if matches!(language, EmbeddedLanguage::Css) {
        return ScriptScope::Module;
    }
    let has = |name| attributes.is_some_and(|values| values.contains_key(name));
    let host = document.language();
    let instance = if host == &ShippedLanguage::Vue.language() {
        has(ScriptScope::SETUP_ATTRIBUTE)
    } else if host == &ShippedLanguage::Svelte.language() {
        let module = has(ScriptScope::MODULE_ATTRIBUTE)
            || attributes
                .and_then(|values| values.get(ScriptScope::CONTEXT_ATTRIBUTE))
                .is_some_and(|value| *value == ScriptScope::MODULE_ATTRIBUTE);
        !module
    } else {
        false
    };
    if instance {
        ScriptScope::Instance {
            exports_public: host == &ShippedLanguage::Svelte.language(),
        }
    } else {
        ScriptScope::Module
    }
}

fn selection(
    host: &str,
    language: Option<&str>,
    script_type: Option<&str>,
) -> Option<EmbeddedLanguage> {
    let language = match language {
        None => None,
        Some("js") => Some(ShippedLanguage::JavaScript),
        Some("ts") => Some(ShippedLanguage::TypeScript),
        Some(segment) => Some(ShippedLanguage::from_identity_segment(segment)?),
    };
    match (host, language, script_type) {
        (
            SCRIPT,
            None | Some(ShippedLanguage::JavaScript),
            None | Some("module" | "text/javascript" | "application/javascript"),
        ) => Some(EmbeddedLanguage::JavaScript),
        (SCRIPT, Some(ShippedLanguage::TypeScript), _) => Some(EmbeddedLanguage::TypeScript),
        (STYLE, None | Some(ShippedLanguage::Css), _) => Some(EmbeddedLanguage::Css),
        _ => None,
    }
}

fn attribute<'a>(
    document: &SyntaxDocument,
    index: usize,
    text: &'a str,
) -> Option<(&'a str, &'a str)> {
    let range = document.syntax_elements()[index].range;
    let children = document.syntax_elements()[index + 1..]
        .iter()
        .take_while(|syntax_element| syntax_element.range.start < range.end);
    let mut name = None;
    let mut value = None;
    for syntax_element in children {
        match syntax_element.kind {
            ATTRIBUTE_NAME => name = range_text(text, syntax_element.range),
            ATTRIBUTE_VALUE => value = range_text(text, syntax_element.range),
            _ => {}
        }
    }
    name.map(|name| (name, value.unwrap_or_default()))
}

fn range_text(text: &str, range: crate::ByteRange) -> Option<&str> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    text.get(start..end)
}

pub(crate) fn remaining_limits(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    count: usize,
    depth: usize,
) -> Result<SyntaxLimits, RiftError> {
    if limits.by_part() {
        return Ok(limits);
    }
    if count >= limits.syntax_elements_max() {
        return errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .fail();
    }
    if !limits.accepts_depth(depth) {
        return errors::syntax::too_deep()
            .path(source.path)
            .syntax_depth_max(limits.syntax_depth_max())
            .fail();
    }
    SyntaxLimits::new(
        limits.source_bytes_max(),
        limits.syntax_elements_max() - count,
        (limits.syntax_depth_max() - depth).max(1),
    )
}

pub(crate) fn syntax_element_depth(document: &SyntaxDocument, index: usize) -> usize {
    let mut depth = 0;
    let mut parent = document.syntax_elements()[index].parent;
    while let Some(index) = parent {
        depth += 1;
        parent = document.syntax_elements()[index].parent;
    }
    depth
}

pub(crate) fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut position = 0;
    for line in lines_inclusive(text) {
        position += line.len();
        if LineEnding::of(line).is_some() {
            starts.push(position);
        }
    }
    starts
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "captured ranges originate in the same in-memory source"
)]
pub(crate) fn included_range(text: &str, range: crate::ByteRange, lines: &[usize]) -> Range {
    assert!(
        range.end <= text.len() as u64,
        "captured range must fit original source: range={range:?}"
    );
    let start_byte = range.start as usize;
    let end_byte = range.end as usize;
    Range {
        start_byte,
        end_byte,
        start_point: point(start_byte, lines),
        end_point: point(end_byte, lines),
    }
}

fn point(position: usize, lines: &[usize]) -> Point {
    let row = lines
        .partition_point(|start| *start <= position)
        .saturating_sub(1);
    Point {
        row,
        column: position - lines[row],
    }
}

pub(crate) fn order_syntax_elements(syntax_elements: &mut Vec<crate::SyntaxElement>) {
    let mut order: Vec<usize> = (0..syntax_elements.len()).collect();
    order.sort_by_key(|index| {
        (
            syntax_elements[*index].range.start,
            Reverse(syntax_elements[*index].range.end),
        )
    });
    let mut positions = vec![0; syntax_elements.len()];
    for (position, index) in order.iter().enumerate() {
        positions[*index] = position;
    }
    *syntax_elements = order
        .into_iter()
        .map(|index| {
            let mut syntax_element = syntax_elements[index].clone();
            syntax_element.parent = syntax_element.parent.map(|parent| positions[parent]);
            syntax_element
        })
        .collect();
}

pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    crate::ecmascript::restored_symbol_kind(TypeScriptDialect::TypeScript.kinds(), name)
        .or_else(|| crate::css::restored_symbol_kind(name))
}

/// Appends one included tree and keeps every parent attached to its host syntax element.
pub(crate) fn append_syntax_elements(
    syntax_elements: &mut Vec<crate::SyntaxElement>,
    embedded: &SyntaxDocument,
    parent: usize,
) {
    let offset = syntax_elements.len();
    syntax_elements.extend(
        embedded
            .syntax_elements()
            .iter()
            .cloned()
            .map(|mut syntax_element| {
                syntax_element.parent = Some(
                    syntax_element
                        .parent
                        .map_or(parent, |parent| offset + parent),
                );
                syntax_element
            }),
    );
}

/// Resolves a captured byte range against the original source's line starts.
pub(crate) fn source_range(text: &str, range: crate::ByteRange) -> Range {
    included_range(text, range, &line_starts(text))
}

/// Reports combined parser bounds using the caller's configured ceiling.
pub(crate) fn aggregate_error(
    error: RiftError,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
) -> RiftError {
    match error.slug() {
        errors::syntax::too_many_syntax_elements::SLUG => {
            errors::syntax::too_many_syntax_elements()
                .path(source.path)
                .syntax_elements_max(limits.syntax_elements_max())
                .error()
        }
        errors::syntax::too_deep::SLUG => errors::syntax::too_deep()
            .path(source.path)
            .syntax_depth_max(limits.syntax_depth_max())
            .error(),
        _ => error,
    }
}

/// Checks the included root and its descendants against their host depth.
pub(crate) fn admit_depth(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    host_depth: usize,
    document: &SyntaxDocument,
) -> Result<(), RiftError> {
    let mut depths = Vec::with_capacity(document.syntax_elements().len());
    for syntax_element in document.syntax_elements() {
        let depth = syntax_element
            .parent
            .map_or(host_depth, |parent| depths[parent] + 1);
        if !limits.accepts_depth(depth) {
            return errors::syntax::too_deep()
                .path(source.path)
                .syntax_depth_max(limits.syntax_depth_max())
                .fail();
        }
        depths.push(depth);
    }
    Ok(())
}
