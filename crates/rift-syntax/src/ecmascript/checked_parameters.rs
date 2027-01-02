//! Parameter declarations with a named owner and a captured lexical scope.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ByteRange, EcmaScriptNodeKind, EcmaScriptSymbolKind, StaticBindingKind, StaticFacts,
    SyntaxSymbol,
};

pub(super) fn append_under_named_owner(
    symbols: &mut Vec<SyntaxSymbol>,
    parameters: Vec<SyntaxSymbol>,
    facts: &StaticFacts,
    accepts_owner: impl Fn(&str) -> bool,
) {
    append_under_checked_owner(symbols, parameters, facts, |owner, name| {
        if accepts_owner(owner.syntax_element_kind?) {
            return Some(owner.item_range);
        }
        owner
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Callable)
            .then_some(())?;
        let scope = facts
            .bindings()
            .iter()
            .find(|binding| binding.name == name)?
            .scope;
        owner.item_range.encloses(scope).then_some(scope)
    });
}

pub(super) fn append_under_checked_owner(
    symbols: &mut Vec<SyntaxSymbol>,
    parameters: Vec<SyntaxSymbol>,
    facts: &StaticFacts,
    binding_scope: impl Fn(&SyntaxSymbol, ByteRange) -> Option<ByteRange>,
) {
    if parameters.is_empty() {
        return;
    }
    let mut owners = BTreeMap::new();
    for symbol in symbols.iter() {
        owners
            .entry(symbol.qualified_name.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(symbol));
    }
    let mut counts = BTreeMap::new();
    for parameter in &parameters {
        *counts
            .entry(parameter.qualified_name.as_str())
            .or_insert(0_usize) += 1;
    }
    let checked = facts
        .bindings()
        .iter()
        .filter(|binding| binding.kind == StaticBindingKind::Shadow)
        .map(|binding| (binding.name, binding.scope))
        .collect::<BTreeSet<_>>();
    let retained = parameters
        .iter()
        .filter_map(|parameter| {
            let owner = owners.get(parameter.container.as_deref()?)?.as_ref()?;
            let name = parameter.name_range?;
            let scope = binding_scope(owner, name)?;
            ((!owners.contains_key(parameter.qualified_name.as_str())
                || distinct_binding(symbols, facts, parameter))
                && counts.get(parameter.qualified_name.as_str()) == Some(&1)
                && checked.contains(&(name, scope))
                && rift_core::is_portable_name(&parameter.qualified_name)
                && rift_core::is_portable_name(&parameter.name))
            .then_some(name)
        })
        .collect::<BTreeSet<_>>();
    symbols.extend(parameters.into_iter().filter(|parameter| {
        parameter
            .name_range
            .is_some_and(|name| retained.contains(&name))
    }));
}

/// A repeated name can denote a separate binding or a `var` redeclaration of the parameter.
/// A key of an object literal written in the function, `value` in `f({ value: 1 })`, binds
/// nothing in the function's scope, so it never redeclares the parameter.
pub(super) fn distinct_binding(
    symbols: &[SyntaxSymbol],
    facts: &StaticFacts,
    parameter: &SyntaxSymbol,
) -> bool {
    let scope = parameter.name_range.and_then(|name| {
        facts
            .bindings()
            .iter()
            .find(|binding| binding.name == name)
            .map(|binding| binding.scope)
    });
    scope.is_some_and(|scope| {
        symbols
            .iter()
            .filter(|other| other.qualified_name == parameter.qualified_name)
            .all(|other| {
                is_literal_key(other)
                    || other
                        .name_range
                        .and_then(|name| {
                            facts.bindings().iter().find(|binding| binding.name == name)
                        })
                        .is_some_and(|binding| {
                            binding.scope != scope
                                || (EcmaScriptSymbolKind::Variable.matches(other.kind)
                                    && binding.kind == StaticBindingKind::Local)
                        })
            })
    })
}

/// A property, shorthand, method or accessor key of an object literal.
fn is_literal_key(symbol: &SyntaxSymbol) -> bool {
    match symbol
        .syntax_element_kind
        .and_then(EcmaScriptNodeKind::parse)
    {
        Some(EcmaScriptNodeKind::Pair | EcmaScriptNodeKind::ShorthandPropertyIdentifier) => {
            EcmaScriptSymbolKind::Property.matches(symbol.kind)
        }
        Some(EcmaScriptNodeKind::MethodDefinition) => {
            EcmaScriptSymbolKind::Method.matches(symbol.kind)
        }
        _ => false,
    }
}

/// Follow declaration order through the nested keys of each object. Only
/// declarations inside the key move with it, even when a sibling reuses its name.
pub(super) fn qualify_literal_keys(symbols: &mut [SyntaxSymbol], held: &BTreeSet<&str>) {
    let mut renamed = Vec::<(ByteRange, String, String)>::new();
    for symbol in symbols {
        while renamed
            .last()
            .is_some_and(|(range, _, _)| !range.encloses(symbol.item_range))
        {
            renamed.pop();
        }
        let collision = held.contains(symbol.qualified_name.as_str()) && is_literal_key(symbol);
        let old = &symbol.qualified_name;
        let mut qualified = None;
        if let Some((_, before, after)) = renamed.last()
            && let Some(parent) = &mut symbol.container
            && (parent == before
                || parent
                    .strip_prefix(before)
                    .is_some_and(|tail| tail.starts_with('.')))
        {
            parent.replace_range(..before.len(), after);
            qualified = Some(old.replacen(before, after, 1));
        }
        if collision && let Some(parent) = &symbol.container {
            let name = format!("{parent}.{}.{}", super::OBJECT_LITERAL, symbol.name);
            renamed.push((symbol.item_range, old.clone(), name.clone()));
            qualified = Some(name);
        }
        if let Some(name) = qualified {
            symbol.qualified_name = name;
        }
    }
}
