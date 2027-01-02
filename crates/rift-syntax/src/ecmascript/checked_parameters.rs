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

/// Only parameter defaults carry the literal scope before body keys are
/// separated from bindings with the same name.
pub(super) fn default_properties(symbols: &[SyntaxSymbol]) -> Vec<ByteRange> {
    symbols
        .iter()
        .filter(|symbol| {
            matches!(
                symbol
                    .syntax_element_kind
                    .and_then(EcmaScriptNodeKind::parse),
                Some(EcmaScriptNodeKind::Pair | EcmaScriptNodeKind::ShorthandPropertyIdentifier)
            ) && symbol.ecmascript_literal_scope() == Some(super::OBJECT_LITERAL)
        })
        .map(|symbol| symbol.item_range)
        .collect()
}

/// A local can share a name with a key in a return, assignment or call argument.
/// A binding inside a callback cannot move a key outside the callback.
pub(super) fn local_scopes(
    facts: &StaticFacts,
    locals: &BTreeMap<ByteRange, &str>,
) -> BTreeMap<String, Vec<ByteRange>> {
    let mut scopes = BTreeMap::<String, Vec<ByteRange>>::new();
    if !locals.is_empty() {
        for binding in facts.bindings() {
            if let Some(&name) = locals.get(&binding.name) {
                scopes
                    .entry(name.to_owned())
                    .or_default()
                    .push(binding.scope);
            }
        }
    }
    // At each start keep the furthest end so a nested binding cannot hide
    // the outer scope. Look up a key without scanning all sibling blocks.
    for ranges in scopes.values_mut() {
        ranges.sort_unstable();
        let mut end = 0;
        for range in ranges {
            end = end.max(range.end);
            range.end = end;
        }
    }
    scopes
}

#[derive(Default)]
pub(super) struct LiteralKeys {
    pub(super) parameters: BTreeSet<String>,
    pub(super) locals: BTreeMap<String, Vec<ByteRange>>,
}

/// Visit all members in declaration order, including parameters that were
/// held aside until the identity of their owning method was checked.
pub(super) fn qualify_literal_keys(symbols: &mut [SyntaxSymbol], keys: &LiteralKeys) {
    if keys.parameters.is_empty() && keys.locals.is_empty() {
        return;
    }
    symbols.sort_by_key(|symbol| symbol.range.start);
    // A function's returned and assigned properties share its address space
    // with locals in other blocks. A callback local in an object initializer
    // does not own the object's other members.
    let functions = symbols
        .iter()
        .filter(|symbol| {
            symbol
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Callable)
        })
        .map(|symbol| symbol.qualified_name.clone())
        .collect::<BTreeSet<_>>();
    // A parameter default may already own the literal address. Preserve it
    // and distinguish only the body keys that would reuse that address.
    let defaults = symbols
        .iter()
        .filter(|symbol| symbol.ecmascript_literal_scope() == Some(super::OBJECT_LITERAL))
        .map(|symbol| symbol.qualified_name.clone())
        .collect::<BTreeSet<_>>();
    let mut renamed = Vec::<(ByteRange, String, String)>::new();
    for symbol in symbols {
        while renamed
            .last()
            .is_some_and(|(range, _, _)| !range.encloses(symbol.item_range))
        {
            renamed.pop();
        }
        let collision = is_literal_key(symbol)
            && (keys.parameters.contains(symbol.qualified_name.as_str())
                || keys
                    .locals
                    .get(&symbol.qualified_name)
                    .is_some_and(|ranges| {
                        if symbol
                            .container
                            .as_ref()
                            .is_some_and(|owner| functions.contains(owner))
                        {
                            return true;
                        }
                        let at =
                            ranges.partition_point(|scope| scope.start <= symbol.item_range.start);
                        at > 0 && ranges[at - 1].encloses(symbol.item_range)
                    }));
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
            let mut name = format!("{parent}.{}.{}", super::OBJECT_LITERAL, symbol.name);
            if defaults.contains(&name) {
                name = format!("{parent}.{}.{}", super::BODY_LITERAL, symbol.name);
            }
            renamed.push((symbol.item_range, old.clone(), name.clone()));
            qualified = Some(name);
        }
        if let Some(name) = qualified {
            symbol.qualified_name = name;
        }
    }
}
