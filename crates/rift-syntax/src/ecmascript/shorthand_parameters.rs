//! Parameters whose shorthand properties already hold the shared package name.

use crate::EcmaScriptSymbolKind;
use crate::{EcmaScriptNodeKind, EcmaScriptSyntheticKind};
use std::collections::BTreeMap;

use crate::{ByteRange, StaticFacts, SyntaxSymbol};

pub(super) fn capture(
    symbols: &[SyntaxSymbol],
    parameters: &mut Vec<SyntaxSymbol>,
    facts: &StaticFacts,
) -> Vec<SyntaxSymbol> {
    let mut by_name = BTreeMap::<&str, Vec<&SyntaxSymbol>>::new();
    for symbol in symbols {
        by_name
            .entry(&symbol.qualified_name)
            .or_default()
            .push(symbol);
    }
    let sites = facts
        .parameters()
        .iter()
        .map(|site| (site.name, site))
        .collect::<BTreeMap<ByteRange, _>>();
    let mut captured = BTreeMap::new();
    for parameter in parameters.iter() {
        let Some(container) = parameter.container.as_deref() else {
            continue;
        };
        let Some(site) = parameter.name_range.and_then(|name| sites.get(&name)) else {
            continue;
        };
        let Some([owner]) = by_name.get(container).map(Vec::as_slice) else {
            continue;
        };
        if parameter.kind != EcmaScriptSyntheticKind::Parameter.as_str()
            || !matches!(
                owner
                    .syntax_element_kind
                    .and_then(EcmaScriptNodeKind::parse),
                Some(
                    EcmaScriptNodeKind::FunctionDeclaration
                        | EcmaScriptNodeKind::GeneratorFunctionDeclaration
                )
            )
            || site.owner != owner.name_range
            || site.function != owner.item_range
        {
            continue;
        }
        let Some(properties) = by_name.get(parameter.qualified_name.as_str()) else {
            continue;
        };
        if !properties.iter().all(|property| {
            property.kind == EcmaScriptSymbolKind::Property.as_str()
                && property.syntax_element_kind
                    == Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
                && property.container.as_deref() == Some(container)
        }) {
            continue;
        }
        let qualified = format!("{container}.$parameter.{}", parameter.name);
        if by_name.contains_key(qualified.as_str()) || !rift_core::is_portable_name(&qualified) {
            continue;
        }
        captured
            .entry(qualified.clone())
            .and_modify(|entry| *entry = None)
            .or_insert_with(|| {
                let mut parameter = parameter.clone();
                parameter.kind = EcmaScriptSyntheticKind::ShorthandParameter.as_str();
                parameter.qualified_name = qualified;
                Some(parameter)
            });
    }
    let captured = captured.into_values().flatten().collect::<Vec<_>>();
    // These parameters already have independent identities beside their shorthand keys.
    if !captured.is_empty() {
        parameters.retain(|parameter| {
            !captured
                .iter()
                .any(|captured| captured.name_range == parameter.name_range)
        });
    }
    captured
}
