//! Enum declarations from a selected local identifier repetition, with original name tokens.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SymbolFqdn, SymbolPath};
use rift_syntax::{
    ByteRange, RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind, RustSyntaxProvider,
    SyntaxLimits, SyntaxProvider, SyntaxSource, SyntaxSymbol,
};

use super::super::SelectedFile;
use super::configuration::Configuration;
use super::macros::{consume, group, text_range};

type Token<'a> = (ByteRange, &'a str);

fn tokens(source: &str, range: ByteRange, limits: SyntaxLimits) -> Option<Vec<Token<'_>>> {
    let mut result = Vec::new();
    rift_syntax::tokens(source, range, limits, |range| {
        if let Some(text) = text_range(source, range) {
            result.push((range, text));
            true
        } else {
            false
        }
    })
    .then_some(result)
}

struct Rule<'a> {
    variable: &'a str,
    output: Vec<Token<'a>>,
    trailing: bool,
}

fn rule<'a>(tokens: &[Token<'a>], name: &str) -> Option<Rule<'a>> {
    let values = tokens.iter().map(|(_, text)| *text).collect::<Vec<_>>();
    let mut outer = values.as_slice();
    if !consume(&mut outer, &[RustKeyword::MACRO_RULES, "!", name]) {
        return None;
    }
    let mut arm = group(&mut outer, "{", "}")?;
    if !outer.is_empty() {
        return None;
    }
    let mut pattern = group(&mut arm, "(", ")")?;
    if !consume(&mut pattern, &["$"]) {
        return None;
    }
    let ["$", variable, ":", RustKeyword::IDENT] = group(&mut pattern, "(", ")")? else {
        return None;
    };
    if !consume(&mut pattern, &[",", "+"]) {
        return None;
    }
    let trailing = consume(&mut pattern, &["$", "(", ",", ")", "?"]);
    if !pattern.is_empty() || !consume(&mut arm, &["=", ">"]) {
        return None;
    }
    let start = values.len().checked_sub(arm.len())?;
    let output = group(&mut arm, "{", "}")?;
    if !arm.is_empty() && arm != [";"] {
        return None;
    }
    Some(Rule {
        variable,
        output: tokens
            .get(start..start.checked_add(output.len())?)?
            .to_vec(),
        trailing,
    })
}

fn expand<'a>(rule: &Rule<'a>, arguments: &[Token<'a>], limit: usize) -> Option<Vec<Token<'a>>> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < rule.output.len() {
        let token = rule.output[index];
        if token.1 == "$" {
            let rest = &rule.output[index + 1..];
            let values = rest.iter().map(|(_, text)| *text).collect::<Vec<_>>();
            let mut tail = values.as_slice();
            let body = group(&mut tail, "(", ")")?;
            if !consume(&mut tail, &["+"]) {
                return None;
            }
            let body_tokens = &rest[1..=body.len()];
            for &argument in arguments {
                let mut body = body_tokens;
                while let Some((&token, remaining)) = body.split_first() {
                    body = remaining;
                    if token.1 == "$" {
                        let (&(_, name), remaining) = body.split_first()?;
                        if name != rule.variable {
                            return None;
                        }
                        result.push(argument);
                        body = remaining;
                    } else {
                        result.push(token);
                    }
                    if result.len() > limit {
                        return None;
                    }
                }
            }
            index += 1 + values.len() - tail.len();
        } else {
            result.push(token);
            index += 1;
        }
        if result.len() > limit {
            return None;
        }
    }
    Some(result)
}

fn declarations(
    file: &SelectedFile<'_>,
    output: &[Token<'_>],
    limits: SyntaxLimits,
) -> Option<Vec<SyntaxSymbol>> {
    let mut source = String::new();
    let mut provenance = BTreeMap::new();
    for &(original, text) in output {
        if text == "#" {
            return None;
        }
        if source.len().checked_add(text.len())?.checked_add(1)? > limits.source_bytes_max() {
            return None;
        }
        let start = u64::try_from(source.len()).ok()?;
        source.push_str(text);
        provenance.insert(
            ByteRange {
                start,
                end: u64::try_from(source.len()).ok()?,
            },
            original,
        );
        source.push(' ');
    }
    if source.len() > limits.source_bytes_max() {
        return None;
    }
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: file.path,
                text: &source,
            },
            limits,
        )
        .ok()?;
    if document.has_errors() || document.left_out_declaration_count() != 0 {
        return None;
    }
    let mut result = Vec::new();
    for symbol in document.symbols() {
        if !matches!(symbol.kind, RustSymbolKind::ENUM | RustSymbolKind::VARIANT) {
            return None;
        }
        let mut symbol = symbol.clone();
        let range = *provenance.get(&symbol.name_range?)?;
        symbol.range = range;
        symbol.item_range = range;
        symbol.name_range = Some(range);
        symbol.body_range = None;
        symbol.syntax_element_kind = Some(K::IDENTIFIER);
        symbol.signatures = [].into();
        symbol.documentation = [].into();
        symbol.documentation_ranges.clear();
        result.push(symbol);
    }
    Some(result)
}

fn invocation<'a>(
    file: &SelectedFile<'a>,
    range: ByteRange,
    definitions: &BTreeMap<&str, Option<Rule<'a>>>,
    limits: SyntaxLimits,
    budget: &mut usize,
) -> Option<Vec<SyntaxSymbol>> {
    let tokens = tokens(file.source, range, limits)?;
    let (_, name) = *tokens.first()?;
    let rule = definitions.get(name)?.as_ref()?;
    let values = tokens.iter().map(|(_, text)| *text).collect::<Vec<_>>();
    let mut rest = values.as_slice();
    if !consume(&mut rest, &[name, "!"]) {
        return None;
    }
    let [open @ ("(" | "{" | "["), ..] = rest else {
        return None;
    };
    let close = match *open {
        "(" => ")",
        "{" => "}",
        _ => "]",
    };
    let body = group(&mut rest, open, close)?;
    if !rest.is_empty() && rest != [";"] {
        return None;
    }
    if body.is_empty() || body.len() % 2 == 0 && !rule.trailing {
        return None;
    }
    let mut arguments = Vec::new();
    for (index, text) in body.iter().enumerate() {
        if index % 2 == 0 {
            super::source_identifier(text)?;
            arguments.push(tokens[index + 3]);
        } else if *text != "," {
            return None;
        }
    }
    let output = expand(rule, &arguments, *budget)?;
    *budget = budget.checked_sub(output.len())?;
    declarations(file, &output, limits)
}

pub(super) fn collect(
    file: &SelectedFile<'_>,
    configuration: &Configuration<'_>,
    limits: SyntaxLimits,
) -> Vec<SyntaxSymbol> {
    if !file.source.contains(RustKeyword::MACRO_RULES)
        || file.syntax.has_errors()
        || file.syntax.left_out_declaration_count() != 0
    {
        return Vec::new();
    }
    let Ok(document) = RustSyntaxProvider::default().analyze(
        SyntaxSource {
            path: file.path,
            text: file.source,
        },
        limits,
    ) else {
        return Vec::new();
    };
    let mut definitions = BTreeMap::new();
    let mut result = Vec::new();
    let mut attributed = false;
    let mut budget = limits.syntax_elements_max();
    for row in document
        .syntax_elements()
        .iter()
        .filter(|row| row.parent == Some(0))
    {
        if matches!(row.kind, K::LINE_COMMENT | K::BLOCK_COMMENT) {
            continue;
        }
        if row.kind == K::ATTRIBUTE_ITEM {
            attributed = true;
            continue;
        }
        let plain = !std::mem::take(&mut attributed);
        if row.kind == K::MACRO_DEFINITION {
            let Some(name) = file
                .syntax
                .symbols()
                .iter()
                .find(|symbol| symbol.item_range == row.range)
                .map(|symbol| symbol.name.as_str())
            else {
                definitions.clear();
                continue;
            };
            let checked = (plain
                && configuration.admitted(file.syntax, file.source, row.range) == Some(true))
            .then(|| tokens(file.source, row.range, limits).and_then(|tokens| rule(&tokens, name)))
            .flatten();
            definitions.insert(name, checked);
        } else if matches!(row.kind, K::MACRO_INVOCATION | K::EXPRESSION_STATEMENT) {
            let site = file
                .syntax
                .macro_invocations()
                .unwrap_or_default()
                .iter()
                .find(|(range, _, _)| row.range.encloses(*range))
                .map(|(range, _, _)| *range);
            let generated = site
                .filter(|_| plain)
                .filter(|range| {
                    configuration.admitted(file.syntax, file.source, *range) == Some(true)
                })
                .and_then(|range| invocation(file, range, &definitions, limits, &mut budget));
            if let Some(generated) = generated {
                result.extend(generated);
            } else {
                definitions.clear();
            }
        }
    }
    let mut seen = BTreeSet::new();
    if result
        .iter()
        .any(|symbol| !seen.insert(&symbol.qualified_name))
    {
        return Vec::new();
    }
    result
}

pub(super) fn retain(
    input: &crate::ModulePlacementInput<'_>,
    namespace: &[String],
    file: &SelectedFile<'_>,
    symbols: Vec<SyntaxSymbol>,
    declared: &mut BTreeMap<String, SymbolFqdn>,
) -> Vec<SyntaxSymbol> {
    if symbols.iter().any(|generated| {
        file.syntax.symbols().iter().any(|written| {
            written.qualified_name == generated.qualified_name
                && !RustSymbolKind::Impl.matches(written.kind)
        })
    }) {
        return Vec::new();
    }
    let mut retained = Vec::new();
    for symbol in symbols {
        let path = SymbolPath::declaration(
            namespace.to_vec(),
            symbol
                .qualified_name
                .split("::")
                .map(str::to_owned)
                .collect(),
        );
        if let Ok(identity) =
            SymbolFqdn::new(input.namespace().clone(), file.syntax.language(), &path)
        {
            declared.insert(symbol.qualified_name.clone(), identity);
            retained.push(symbol);
        }
    }
    retained
}
