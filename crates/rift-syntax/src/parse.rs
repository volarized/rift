//! Shared bounded parsing for shipped source grammars.

use crate::extract::{self, GrammarRules};
use crate::{SyntaxDocument, SyntaxLimits, SyntaxSource};
use rift_error::{RiftError, errors};
use rift_protocol::read::Language;
use tree_sitter::{Language as Grammar, Parser, Range, Tree};

pub(crate) fn document(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    grammar: &Grammar,
    rules: &dyn GrammarRules,
    included: &[Range],
) -> Result<SyntaxDocument, RiftError> {
    extracted(
        &tree(source, limits, grammar, included)?,
        source,
        limits,
        language,
        rules,
    )
}

/// Parses all of `source` as [`document`] does, whole or through the tree `held` keeps.
pub(crate) fn document_held(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    grammar: &Grammar,
    rules: &dyn GrammarRules,
    held: Option<&mut crate::HeldTree>,
) -> Result<SyntaxDocument, RiftError> {
    let mut parser = parser(source, limits, grammar, &[])?;
    let tree = crate::held_tree::parse(&mut parser, source.text, limits, held)
        .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    extracted(&tree, source, limits, language, rules)
}

fn extracted(
    tree: &Tree,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
    rules: &dyn GrammarRules,
) -> Result<SyntaxDocument, RiftError> {
    let (syntax_elements, symbols) =
        extract::extract(tree.root_node(), source, limits, language, rules)?;
    Ok(SyntaxDocument::new(
        language.clone(),
        source.path.clone(),
        syntax_elements,
        symbols,
        tree.root_node().has_error(),
    )
    .with_source_witness(source)
    .with_syntax_limits(limits))
}

pub(crate) fn tree(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    grammar: &Grammar,
    included: &[Range],
) -> Result<Tree, RiftError> {
    crate::held_tree::parse(
        &mut parser(source, limits, grammar, included)?,
        source.text,
        limits,
        None,
    )
    .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())
}

/// The parser of `grammar` over `included` for a source `limits` admit.
fn parser(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    grammar: &Grammar,
    included: &[Range],
) -> Result<Parser, RiftError> {
    limits.admit_source(source)?;
    let mut parser = Parser::new();
    parser.set_language(grammar).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(grammar.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    parser
        .set_included_ranges(included)
        .map_err(|_| errors::syntax::facts_range_invalid().error())?;
    Ok(parser)
}

pub(crate) fn kind(grammar: &Grammar, name: &str) -> u16 {
    let id = grammar.id_for_node_kind(name, true);
    assert!(
        id != 0,
        "shipped grammar must define extraction kind: name={name}"
    );
    id
}
