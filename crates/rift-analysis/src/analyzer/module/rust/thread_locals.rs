//! Retains exact authored static items after standard macro scope verification.

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_syntax::{
    ByteRange, RustGrammarSyntaxKind as K, RustSymbolKind, RustSyntaxProvider, SyntaxLimits,
    SyntaxProvider, SyntaxSource, SyntaxSymbol,
};

use super::super::SelectedFile;
use super::macros::text_range;

pub(super) fn declarations(
    file: &SelectedFile<'_>,
    invocation: ByteRange,
    limits: SyntaxLimits,
) -> Option<Vec<SyntaxSymbol>> {
    let mut tokens = Vec::new();
    if !rift_syntax::tokens(file.source, invocation, limits, |range| {
        tokens.push((range, text_range(file.source, range)));
        true
    }) {
        return None;
    }
    let bang = tokens.iter().position(|(_, text)| *text == Some("!"))?;
    let start = tokens.get(bang + 1)?.0.end;
    let end = tokens
        .iter()
        .rev()
        .find(|(_, text)| *text != Some(";"))?
        .0
        .start;
    let source = text_range(file.source, ByteRange { start, end })?;
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                text: source,
                ..file.syntax_source()
            },
            limits,
        )
        .ok()?;
    if document.has_errors() || document.left_out_declaration_count() != 0 {
        return None;
    }
    let mut output = Vec::new();
    for symbol in document.symbols() {
        if symbol.container.is_some()
            || !RustSymbolKind::Static.matches(symbol.kind)
            || !document.syntax_elements().iter().any(|row| {
                row.parent == Some(0)
                    && K::StaticItem.matches(row.kind)
                    && row.range == symbol.item_range
            })
        {
            continue;
        }
        let mut symbol = symbol.clone();
        for range in [&mut symbol.range, &mut symbol.item_range]
            .into_iter()
            .chain(symbol.name_range.iter_mut())
            .chain(symbol.body_range.iter_mut())
            .chain(
                std::sync::Arc::make_mut(&mut symbol.attributes)
                    .documentation_ranges
                    .iter_mut(),
            )
        {
            range.start = range.start.checked_add(start)?;
            range.end = range.end.checked_add(start)?;
        }
        symbol.range = symbol.name_range?;
        symbol.item_range = symbol.range;
        symbol.body_range = None;
        symbol.documentation_ranges.clear();
        output.push(symbol);
    }
    Some(output)
}

pub(super) fn identity(
    input: &crate::ModulePlacementInput<'_>,
    namespace: &[String],
    file: &SelectedFile<'_>,
    symbol: &SyntaxSymbol,
) -> Option<SymbolAddress> {
    crate::PackageAnalyzer::symbol_address(
        &(input.namespace().clone()),
        file.syntax.language(),
        &SymbolPath::declaration(namespace.to_vec(), vec![symbol.name.clone()]),
    )
    .ok()
}

pub(super) fn collect(
    file: &SelectedFile<'_>,
    configuration: &super::configuration::Configuration<'_>,
    scope: &super::macros::Scope,
    library: bool,
    limits: SyntaxLimits,
) -> Vec<SyntaxSymbol> {
    // Only files that name the macro pay for the whole-file scope check.
    let named = file.syntax.macro_invocations().is_some_and(|invocations| {
        invocations.iter().any(|(range, _, _)| {
            text_range(file.source, *range)
                .and_then(|text| text.split_once('!'))
                .and_then(|(path, _)| path.rsplit(':').next())
                .is_some_and(|name| name.trim() == rift_syntax::RustMacroName::THREAD_LOCAL)
        })
    });
    if !named {
        return Vec::new();
    }
    super::macros::standard_static_sites(file, configuration, scope, library)
        .into_iter()
        .filter(|range| configuration.admitted(file.syntax, file.source, *range) == Some(true))
        .filter_map(|range| declarations(file, range, limits))
        .flatten()
        .collect()
}

pub(super) fn retain(
    input: &crate::ModulePlacementInput<'_>,
    namespace: &[String],
    file: &SelectedFile<'_>,
    statics: Vec<SyntaxSymbol>,
    declared: &mut std::collections::BTreeMap<String, SymbolAddress>,
) -> Vec<SyntaxSymbol> {
    let mut retained = Vec::new();
    for symbol in statics {
        if !declared.contains_key(&symbol.qualified_name)
            && let Some(identity) = identity(input, namespace, file, &symbol)
        {
            declared.insert(symbol.qualified_name.clone(), identity);
            retained.push(symbol);
        }
    }
    retained
}

pub(super) fn retain_public(prepared: &mut super::super::PreparedModule) {
    for (path, symbols) in &prepared.rust_macro_items {
        let public = prepared.public_names.entry(path.clone()).or_default();
        public.extend(
            symbols
                .iter()
                .filter(|symbol| {
                    symbol.visibility.as_deref() == Some(rift_syntax::RustKeyword::PUB)
                })
                .map(|symbol| symbol.qualified_name.clone()),
        );
    }
}
