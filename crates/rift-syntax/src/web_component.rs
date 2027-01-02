//! Vue, Svelte, and Angular template syntax with original source ranges.

use rift_error::{RiftError, errors};
use rift_protocol::read::{Language, SyntaxKind};
use tree_sitter::{Node, Range};

use crate::extract::{Declaration, GrammarRules, Visited};
use crate::{SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource};

/// The shipped Vue grammar.
pub(crate) fn vue_grammar() -> tree_sitter::Language {
    tree_sitter_vue_next::LANGUAGE.into()
}

/// The shipped Svelte grammar.
pub(crate) fn svelte_grammar() -> tree_sitter::Language {
    tree_sitter_svelte_ng::LANGUAGE.into()
}

/// The shipped Angular template grammar.
pub(crate) fn angular_grammar() -> tree_sitter::Language {
    tree_sitter_angular::language()
}

/// Bounded Vue component syntax provider.
#[derive(Debug)]
pub struct VueSyntaxProvider {
    language: Language,
}

impl Default for VueSyntaxProvider {
    fn default() -> Self {
        Self {
            language: Language {
                name: "vue".into(),
                dialect: None,
            },
        }
    }
}

/// Bounded Svelte component syntax provider.
#[derive(Debug)]
pub struct SvelteSyntaxProvider {
    language: Language,
}

impl Default for SvelteSyntaxProvider {
    fn default() -> Self {
        Self {
            language: Language {
                name: "svelte".into(),
                dialect: None,
            },
        }
    }
}

/// Bounded Angular template provider selected by component ownership or configuration.
#[derive(Debug)]
pub struct AngularSyntaxProvider {
    language: Language,
}

impl Default for AngularSyntaxProvider {
    fn default() -> Self {
        Self {
            language: Language {
                name: "html".into(),
                dialect: Some("angular".into()),
            },
        }
    }
}

impl SyntaxProvider for VueSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        let document = analyze(&self.language, &vue_grammar(), source, limits, &[])?;
        crate::embedded::append(source, limits, &document)
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        syntax_element_kinds(kind)
    }
}

impl SyntaxProvider for SvelteSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        let document = analyze(&self.language, &svelte_grammar(), source, limits, &[])?;
        crate::embedded::append(source, limits, &document)
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        syntax_element_kinds(kind)
    }
}

impl SyntaxProvider for AngularSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        let document = analyze(&self.language, &angular_grammar(), source, limits, &[])?;
        crate::embedded::append(source, limits, &document)
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        syntax_element_kinds(kind)
    }
}

/// Parses an Angular template range captured from its TypeScript component.
///
/// # Errors
///
/// Returns provider failures for source, syntax element, and depth bounds, invalid ranges, or cancellation.
pub fn analyze_angular_included(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    range: crate::ByteRange,
) -> Result<SyntaxDocument, RiftError> {
    crate::restore::range(source.text, range)?;
    let range = crate::embedded::source_range(source.text, range);
    let provider = AngularSyntaxProvider::default();
    let document = analyze(
        provider.language(),
        &angular_grammar(),
        source,
        limits,
        &[range],
    )?;
    crate::embedded::append(source, limits, &document)
}

fn analyze(
    language: &Language,
    grammar: &tree_sitter::Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    ranges: &[Range],
) -> Result<SyntaxDocument, RiftError> {
    crate::parse::document(source, limits, language, grammar, &ComponentRules, ranges)
}

struct ComponentRules;

impl GrammarRules for ComponentRules {
    fn declaration(
        &self,
        _visited: Visited<'_, '_>,
        _text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        Ok(None)
    }
    fn container_name(&self, _syntax_element: Node<'_>, _text: &str) -> Option<String> {
        None
    }
    fn declaration_start(&self, visited: Visited<'_, '_>, _text: &str) -> usize {
        visited.syntax_element().start_byte()
    }
    fn qualification_separator(&self) -> &'static str {
        "."
    }
}

fn syntax_element_kinds(kind: &str) -> Vec<SyntaxKind> {
    match kind {
        "comment" => vec![SyntaxKind::Comment],
        "attribute" | "directive_attribute" => vec![SyntaxKind::Annotation],
        "interpolation" | "expression" | "pipe_call" => vec![SyntaxKind::Expression],
        kind if kind.ends_with("_statement") || kind.ends_with("_block") => vec![SyntaxKind::Block],
        _ => crate::ecmascript::syntax_element_kinds(kind),
    }
}

pub(crate) const MODULE: &str = "module";

/// The component file and its embedded JavaScript, TypeScript, and CSS.
pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    (name == MODULE)
        .then_some(MODULE)
        .or_else(|| crate::embedded::restored_symbol_kind(name))
}

/// Adds captured inline Angular template syntax to its TypeScript document.
///
/// # Errors
///
/// Returns provider failures for invalid ranges or when combined syntax crosses a syntax element or depth bound.
pub fn append_angular_templates(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    document: &SyntaxDocument,
    ranges: &[crate::ByteRange],
) -> Result<SyntaxDocument, RiftError> {
    limits.admit_source(source)?;
    if !document.facts().parsed_from(source) {
        return errors::syntax::facts_range_invalid().fail();
    }
    if !limits.accepts_rows(document.syntax_elements().len()) {
        return errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .fail();
    }
    crate::embedded::admit_depth(source, limits, 0, document)?;
    if !limits.accepts_rows(ranges.len()) {
        return errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .fail();
    }
    let mut previous_end = 0;
    for range in ranges {
        crate::restore::range(source.text, *range)?;
        if range.start < previous_end {
            return errors::syntax::facts_range_invalid().fail();
        }
        previous_end = range.end;
    }
    let mut syntax_elements = document.syntax_elements().to_vec();
    let mut has_errors = document.has_errors();
    let mut symbols = document.symbols().to_vec();
    symbols.extend_from_slice(document.facts().left_out_symbols());
    let mut omitted =
        document.left_out_declaration_count() - document.facts().left_out_symbols().len();
    for range in ranges {
        if range.start == range.end {
            continue;
        }
        let parent = containing_syntax_element(document, *range)
            .ok_or_else(|| errors::syntax::facts_range_invalid().error())?;
        let depth = crate::embedded::syntax_element_depth(document, parent) + 1;
        let remaining =
            crate::embedded::remaining_limits(source, limits, syntax_elements.len(), depth)?;
        let template = analyze_angular_included(source, remaining, *range)
            .map_err(|error| crate::embedded::aggregate_error(error, source, limits))?;
        crate::embedded::admit_depth(source, limits, depth, &template)?;
        has_errors |= template.has_errors();
        omitted = omitted
            .checked_add(
                template.left_out_declaration_count() - template.facts().left_out_symbols().len(),
            )
            .ok_or_else(|| {
                errors::syntax::too_many_syntax_elements()
                    .path(source.path)
                    .syntax_elements_max(limits.syntax_elements_max())
                    .error()
            })?;
        symbols.extend_from_slice(template.symbols());
        symbols.extend_from_slice(template.facts().left_out_symbols());
        crate::embedded::append_syntax_elements(&mut syntax_elements, &template, parent);
    }
    crate::embedded::order_syntax_elements(&mut syntax_elements);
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
    .with_left_out_declarations(omitted)
    .with_framework_context())
}

fn containing_syntax_element(document: &SyntaxDocument, range: crate::ByteRange) -> Option<usize> {
    let mut index = document
        .syntax_elements()
        .partition_point(|syntax_element| syntax_element.range.start <= range.start)
        .checked_sub(1)?;
    loop {
        let syntax_element = &document.syntax_elements()[index];
        if syntax_element.range.start <= range.start && range.end <= syntax_element.range.end {
            return Some(index);
        }
        index = syntax_element.parent?;
    }
}
