//! Recover authored methods of a single, local item-repetition rule.
//! The second walk sees the same bytes except for the invocation delimiters.
//! Original macro calls and all syntax rows stay in the first walk.

use super::{
    ByteRange, RustGrammarRules, RustGrammarSyntaxKind as K, SyntaxLimits, SyntaxSource, extract,
};
use crate::{StaticConditionalItem, StaticFacts, SyntaxElement, SyntaxSymbol};
use std::collections::BTreeMap;

fn text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

fn copies_tokens(rest: &[&str]) -> bool {
    // A token repetition is transparent only if it copies every token, in order.
    if let [
        "(",
        "$",
        "(",
        "$",
        arg,
        ":",
        "tt",
        ")",
        "*",
        ")",
        "=",
        ">",
        "{",
        "$",
        "(",
        "$",
        out,
        ")",
        "*",
        "}",
    ] = rest
        && arg == out
    {
        return true;
    }
    if let [
        "(",
        "$",
        "(",
        "#",
        "[",
        "$",
        "(",
        "$",
        attr,
        ":",
        "tt",
        ")",
        "*",
        "]",
        ")",
        "*",
        "$",
        "(",
        "$",
        arg,
        ":",
        "tt",
        ")",
        "*",
        ")",
        "=",
        ">",
        "{",
        "$",
        "(",
        "#",
        "[",
        "$",
        "(",
        "$",
        attr_out,
        ")",
        "*",
        "]",
        ")",
        "*",
        "$",
        "(",
        "$",
        out,
        ")",
        "*",
        "}",
    ] = rest
        && attr == attr_out
        && arg == out
        && attr != arg
    {
        return true;
    }
    false
}

fn rule(source: &str, range: ByteRange, limits: SyntaxLimits) -> Option<(&str, Vec<ByteRange>)> {
    let mut tokens = Vec::new();
    if !crate::tokens(source, range, limits, |range| {
        let Some(value) = text(source, range) else {
            return false;
        };
        tokens.push((value, range));
        true
    }) {
        return None;
    }
    let values = tokens.iter().map(|(value, _)| *value).collect::<Vec<_>>();
    let ["macro_rules", "!", name, "{", rest @ .., "}"] = values.as_slice() else {
        return None;
    };
    let rest = rest.strip_suffix(&[";"]).unwrap_or(rest);
    if copies_tokens(rest) {
        return Some((name, Vec::new()));
    }
    let [
        "(",
        "$",
        "(",
        "$",
        arg,
        ":",
        "item",
        ")",
        "*",
        ")",
        "=",
        ">",
        "{",
        "$",
        "(",
        attributes @ ..,
        "$",
        out,
        ")",
        "*",
        "}",
    ] = rest
    else {
        return None;
    };
    if arg != out {
        return None;
    }
    let mut conditions = Vec::new();
    let mut left = attributes;
    while let ["#", "[", kind, "(", ..] = left {
        let end = left.iter().position(|token| *token == "]")?;
        if left.get(end.checked_sub(1)?) != Some(&")") || left[..end].contains(&"$") {
            return None;
        }
        let start = 19 + attributes.len() - left.len();
        match *kind {
            "cfg" => conditions.push(ByteRange {
                start: tokens.get(start)?.1.start,
                end: tokens.get(start + end)?.1.end,
            }),
            "allow" | "warn" | "deny" | "inline" => {}
            _ => return None,
        }
        left = &left[end + 1..];
    }
    left.is_empty().then_some((*name, conditions))
}

type Invocations = BTreeMap<u64, (ByteRange, Vec<ByteRange>)>;

fn mask_invocations(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    rows: &[SyntaxElement],
) -> Option<(String, Invocations)> {
    let mut scopes = BTreeMap::new();
    scopes.insert(0usize, (BTreeMap::<&str, Vec<ByteRange>>::new(), false));
    let errors = rows
        .iter()
        .filter(|row| row.has_error)
        .map(|row| row.range.start)
        .collect::<std::collections::BTreeSet<_>>();
    let clean = |range: ByteRange| errors.range(range.start..range.end).next().is_none();
    let mut invocations = BTreeMap::new();

    let mut masked = None;
    for (index, row) in rows.iter().enumerate() {
        let Some(parent) = row.parent else {
            continue;
        };
        if row.kind == K::DECLARATION_LIST && rows[parent].kind == K::MOD_ITEM {
            if let Some(outer) = rows[parent].parent.and_then(|id| scopes.get(&id)) {
                scopes.insert(index, (outer.0.clone(), false));
            }
            continue;
        }
        if let Some((definitions, attributed)) = scopes.get_mut(&parent)
            && !matches!(row.kind, K::LINE_COMMENT | K::BLOCK_COMMENT)
        {
            if row.kind == K::ATTRIBUTE_ITEM {
                *attributed = true;
                continue;
            }
            if row.kind == K::MACRO_DEFINITION {
                if !row.has_error
                    && clean(row.range)
                    && !*attributed
                    && let Some((name, conditions)) = rule(source.text, row.range, limits)
                {
                    definitions.insert(name, conditions);
                } else {
                    definitions.clear();
                }
            } else if matches!(row.kind, K::MACRO_INVOCATION | K::EXPRESSION_STATEMENT)
                || (row.kind == K::MOD_ITEM && *attributed)
            {
                definitions.clear();
            }
            *attributed = false;
        }
        if row.kind != K::TOKEN_TREE || row.has_error {
            continue;
        }
        let invocation = rows.get(row.parent?)?;
        if invocation.kind != K::MACRO_INVOCATION || invocation.has_error {
            continue;
        }
        let mut body = rows.get(invocation.parent?)?;
        if body.kind == K::EXPRESSION_STATEMENT {
            body = rows.get(body.parent?)?;
        }
        if body.kind != K::DECLARATION_LIST {
            continue;
        }
        let owner = rows.get(body.parent?)?;
        if owner.kind != K::IMPL_ITEM || !clean(owner.range) || owner.has_error {
            continue;
        }
        let Some((name, _)) = text(source.text, invocation.range)?.split_once('!') else {
            continue;
        };
        let Some(conditions) = scopes
            .get(&owner.parent?)
            .and_then(|(definitions, _)| definitions.get(name.trim()))
        else {
            continue;
        };
        let open = usize::try_from(row.range.start).ok()?;
        let close = usize::try_from(row.range.end).ok()?.checked_sub(1)?;
        if source.text.as_bytes().get(open) != Some(&b'{') {
            continue;
        }
        let bytes = masked.get_or_insert_with(|| source.text.as_bytes().to_vec());
        bytes[usize::try_from(invocation.range.start).ok()?..=open].fill(b' ');
        bytes[close] = b' ';
        invocations.insert(row.range.start, (row.range, conditions.clone()));
    }
    Some((String::from_utf8(masked?).ok()?, invocations))
}

pub(super) fn capture(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    rules: &RustGrammarRules,
    rows: &[SyntaxElement],
    symbols: &mut Vec<SyntaxSymbol>,
    facts: &mut StaticFacts,
) -> Option<()> {
    if !source.text.contains("macro_rules")
        || !rows.iter().any(|row| row.kind == K::MACRO_INVOCATION)
    {
        return None;
    }
    let (expanded, invocations) = mask_invocations(source, limits, rows)?;
    let tree = super::parse_tree(&mut super::rust_parser().ok()?, &expanded, limits, None)?;
    let mut capture = crate::static_analysis::Capture::for_rust(&expanded, limits);
    let (expanded_rows, generated, _) = extract::extract_with_capture(
        tree.root_node(),
        SyntaxSource {
            text: &expanded,
            ..source
        },
        limits,
        &crate::ShippedLanguage::Rust.language(),
        rules,
        Some(&mut capture),
    )
    .ok()?;
    let mut methods = Vec::new();
    let mut conditions = Vec::new();
    let mut ranges = BTreeMap::new();
    for symbol in generated {
        if symbol.syntax_element_kind != Some(K::FUNCTION_ITEM) {
            continue;
        }
        let Some((_, (range, attrs))) = invocations.range(..=symbol.item_range.start).next_back()
        else {
            continue;
        };
        if !range.encloses(symbol.item_range) {
            continue;
        }
        let index = expanded_rows.partition_point(|row| row.range.start < symbol.item_range.start);
        let Some(row) = expanded_rows[index..]
            .iter()
            .take_while(|row| row.range.start == symbol.item_range.start)
            .find(|row| row.kind == K::FUNCTION_ITEM && row.range == symbol.item_range)
        else {
            continue;
        };
        if row.has_error || expanded_rows.get(row.parent?)?.kind != K::DECLARATION_LIST {
            continue;
        }
        for &attribute in attrs {
            if !limits.accepts_rows(conditions.len().checked_add(1)?) {
                return None;
            }
            conditions.push(StaticConditionalItem {
                range: symbol.item_range,
                attribute,
            });
        }
        ranges.insert(symbol.item_range.start, symbol.item_range);
        methods.push(symbol);
    }
    if methods.is_empty() || !limits.accepts_rows(methods.len().checked_add(symbols.len())?) {
        return None;
    }
    facts.include_rust_methods(source.text, limits, capture.finish(), &ranges, conditions)?;
    symbols.extend(methods);
    symbols.sort_by_key(|symbol| symbol.item_range.start);
    Some(())
}
