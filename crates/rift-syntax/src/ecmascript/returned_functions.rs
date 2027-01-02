//! Named function expressions directly returned by a retained callable.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::read::{Language, SymbolKind};
use tree_sitter::Node;

use super::EcmaScriptSymbolKind;
use crate::EcmaScriptNodeKind;
use crate::extract::{self, Declaration, Visited, Visits};
use crate::{ByteRange, StaticFacts, SyntaxSymbol, failure::RiftError};

pub(super) fn append(
    walk: extract::Walk<'_, '_>,
    facts: &StaticFacts,
    visits: &Visits<'_>,
    symbols: &mut Vec<SyntaxSymbol>,
) -> Result<(), RiftError> {
    if !super::is_javascript(walk.language) {
        return Ok(());
    }
    let returned = facts
        .function_values()
        .iter()
        .filter(|(function, value)| function == value)
        .filter_map(|(range, _)| {
            let visited = visits.containing(*range)?;
            let function = visited.syntax_element();
            if !matches!(
                EcmaScriptNodeKind::parse(function.kind()),
                Some(
                    EcmaScriptNodeKind::FunctionExpression | EcmaScriptNodeKind::GeneratorFunction
                )
            ) || extract::byte_range(function).ok()? != *range
            {
                return None;
            }
            let name = function
                .child_by_field_name("name")
                .filter(|name| !name.is_missing())?;
            let owner = direct_owner(visited)?;
            Some((function, name, owner, *range))
        })
        .collect::<Vec<_>>();
    if returned.is_empty() {
        return Ok(());
    }
    let mut owners = BTreeMap::<ByteRange, Option<&SyntaxSymbol>>::new();
    let mut declared = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for symbol in symbols.iter() {
        if !declared.insert(symbol.qualified_name.as_str()) {
            repeated.insert(symbol.qualified_name.as_str());
        }
        if symbol.kinds.contains(&SymbolKind::Callable) {
            let body = symbol.body_range.filter(|&body| body != symbol.item_range);
            for range in std::iter::once(symbol.item_range).chain(body) {
                owners
                    .entry(range)
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(symbol));
            }
        }
    }
    let mut additions = BTreeMap::new();
    let mut names = extract::RepeatedNames::within(walk.limits);
    for (function, name, owner, range) in returned {
        let Some(owner) = placed_owner(&owners, owner, range) else {
            continue;
        };
        if repeated.contains(owner.qualified_name.as_str()) {
            continue;
        }
        // The function spells its owner in two names and in its key here.
        names.count(owner.qualified_name.len(), 3)?;
        let Some(symbol) = returned_symbol(
            function,
            name,
            range,
            owner,
            walk.source.text,
            walk.language,
        )?
        else {
            continue;
        };
        if !declared.contains(symbol.qualified_name.as_str()) {
            additions
                .entry(symbol.qualified_name.clone())
                .and_modify(|prior| *prior = None)
                .or_insert(Some(symbol));
        }
    }
    symbols.extend(additions.into_values().flatten());
    Ok(())
}

fn returned_symbol(
    function: Node<'_>,
    name: Node<'_>,
    range: ByteRange,
    owner: &SyntaxSymbol,
    source: &str,
    language: &Language,
) -> Result<Option<SyntaxSymbol>, RiftError> {
    let Some(written) = source
        .get(name.byte_range())
        .filter(|text| !text.contains('\\') && rift_core::is_portable_name(text))
    else {
        return Ok(None);
    };
    let qualified = extract::qualify(".", &owner.qualified_name, written);
    let body_range = function
        .child_by_field_name("body")
        .map(extract::byte_range)
        .transpose()?;
    let kind = EcmaScriptSymbolKind::Function;
    let declaration = Declaration {
        name: written.to_owned(),
        kind: kind.as_str(),
        kinds: kind.kinds(),
        visibility: None,
        body_range,
        documentation: Vec::new(),
        documentation_ranges: Vec::new(),
    };
    let signature = extract::callable_signature(&declaration, range, source, language);
    Ok(Some(SyntaxSymbol {
        name: declaration.name,
        qualified_name: qualified,
        declaration_ordinal: 0,
        container: Some(owner.qualified_name.clone()),
        range,
        item_range: range,
        name_range: Some(extract::byte_range(name)?),
        body_range,
        attributes: std::sync::Arc::new(crate::SyntaxAttributes {
            kind: declaration.kind,
            syntax_element_kind: Some(
                if function.kind() == EcmaScriptNodeKind::GeneratorFunction.as_str() {
                    EcmaScriptNodeKind::GeneratorFunction.as_str()
                } else {
                    EcmaScriptNodeKind::FunctionExpression.as_str()
                },
            ),
            kinds: declaration.kinds,
            visibility: None,
            signatures: Arc::from_iter(signature),
            documentation: Arc::default(),
            documentation_ranges: Vec::new(),
            module_path: None,
            python_overload: None,
            rust_structural_impl: false,
            ecmascript_implicit_export: false,
        }),
    }))
}

fn direct_owner<'walk, 'tree>(value: Visited<'walk, 'tree>) -> Option<Visited<'walk, 'tree>> {
    let (value, parent) = through_parentheses(value)?;
    let holder = parent.syntax_element();
    if holder.kind() == EcmaScriptNodeKind::ArrowFunction.as_str()
        && holder.child_by_field_name("body") == Some(value)
    {
        return Some(parent);
    }
    if holder.kind() != EcmaScriptNodeKind::ReturnStatement.as_str() {
        return None;
    }
    let block = parent.parent()?;
    let owner = block.parent()?;
    let callable = owner.syntax_element();
    (block.syntax_element().kind() == EcmaScriptNodeKind::StatementBlock.as_str()
        && callable.child_by_field_name("body") == Some(block.syntax_element())
        && matches!(
            EcmaScriptNodeKind::parse(callable.kind()),
            Some(
                EcmaScriptNodeKind::ArrowFunction
                    | EcmaScriptNodeKind::FunctionDeclaration
                    | EcmaScriptNodeKind::FunctionExpression
                    | EcmaScriptNodeKind::GeneratorFunctionDeclaration
                    | EcmaScriptNodeKind::GeneratorFunction
                    | EcmaScriptNodeKind::MethodDefinition
            )
        ))
    .then_some(owner)
}

fn through_parentheses<'walk, 'tree>(
    mut value: Visited<'walk, 'tree>,
) -> Option<(Node<'tree>, Visited<'walk, 'tree>)> {
    let mut parent = value.parent()?;
    // The shared syntax walk has admitted the depth of each parent.
    while parent.syntax_element().kind() == EcmaScriptNodeKind::ParenthesizedExpression.as_str() {
        value = parent;
        parent = value.parent()?;
    }
    Some((value.syntax_element(), parent))
}

fn placed_owner<'source>(
    owners: &BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    function: Visited<'_, '_>,
    returned: ByteRange,
) -> Option<&'source SyntaxSymbol> {
    let callable = function.syntax_element();
    let own = extract::byte_range(callable).ok()?;
    let value = extract::byte_range(through_parentheses(function)?.0).ok()?;
    let body = extract::byte_range(callable.child_by_field_name("body")?).ok()?;
    let owner = (*owners
        .get(&own)
        .or_else(|| owners.get(&value))
        .or_else(|| owners.get(&body))?)?;
    (owner.item_range.encloses(own) && body.encloses(returned)).then_some(owner)
}
