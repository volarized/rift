//! Places written method names selected by a single local macro rule.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, RustAttribute, RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind,
    RustSyntaxProvider, SyntaxElement, SyntaxLimits, SyntaxProvider, SyntaxSource, SyntaxSymbol,
};

use super::super::{PreparedModule, SelectedFile};
use super::configuration::Configurations;
use super::macros::{consume, group, text_range};
use super::{Modules, source_identifier};

pub(super) fn retain(
    input: &crate::ModulePlacementInput<'_>,
    files: &[SelectedFile<'_>],
    configurations: &Configurations<'_>,
    admitted: &BTreeMap<String, Option<bool>>,
    prepared: &mut PreparedModule,
) {
    if !matches!(input.namespace(), SymbolNamespace::Package { .. }) {
        return;
    }
    let modules = Modules {
        configurations,
        admitted,
    };
    let mut nominal = BTreeSet::new();
    for file in files {
        let Some(anchors) = prepared.anchors.get(file.path.as_str()) else {
            continue;
        };
        for symbol in file.syntax.symbols() {
            if matches!(
                symbol.kind,
                RustSymbolKind::STRUCT | RustSymbolKind::ENUM | RustSymbolKind::UNION
            ) && let Some(identity) = anchors.get(&symbol.qualified_name)
            {
                nominal.insert(identity.clone());
            }
        }
    }
    for file in files {
        let Some(anchors) = prepared.anchors.get_mut(file.path.as_str()) else {
            continue;
        };
        if !file.source.contains(RustKeyword::MACRO_RULES)
            || file.syntax.has_errors()
            || file.syntax.left_out_declaration_count() != 0
            || !file.syntax.symbols().iter().any(|symbol| {
                symbol
                    .syntax_element_kind
                    .and_then(OwnerKind::from_grammar)
                    .is_some()
            })
            || modules.file(file) != Some(true)
        {
            continue;
        }
        let methods = collect(file, anchors, &nominal, &modules, input.syntax());
        if !methods.is_empty() {
            let public_traits = file
                .syntax
                .symbols()
                .iter()
                .filter(|symbol| {
                    symbol.syntax_element_kind.and_then(OwnerKind::from_grammar)
                        == Some(OwnerKind::Trait)
                        && symbol.visibility.as_deref() == Some(RustKeyword::PUB)
                })
                .map(|symbol| symbol.qualified_name.as_str())
                .collect::<BTreeSet<_>>();
            let public_methods = prepared
                .public_names
                .entry(file.path.as_str().to_owned())
                .or_default();
            let anchors = std::sync::Arc::make_mut(anchors);
            for (method, identity) in &methods {
                anchors.insert(method.qualified_name.clone(), identity.clone());
                if method
                    .container
                    .as_deref()
                    .is_some_and(|owner| public_traits.contains(owner))
                {
                    public_methods.insert(method.qualified_name.clone());
                }
            }
            prepared.rust_macro_methods.insert(
                file.path.as_str().to_owned(),
                methods.into_iter().map(|(symbol, _)| symbol).collect(),
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Pattern<'source> {
    Literal,
    Header { attributes: Option<&'source str> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerKind {
    Impl,
    Trait,
}

impl OwnerKind {
    fn from_grammar(kind: &str) -> Option<Self> {
        match kind {
            K::IMPL_ITEM => Some(Self::Impl),
            K::TRAIT_ITEM => Some(Self::Trait),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Rule<'source> {
    pattern: Pattern<'source>,
    public: bool,
    is_const: bool,
    at_least_one: bool,
}

struct Tokens<'source> {
    source: &'source str,
    limits: SyntaxLimits,
    left: usize,
}

impl<'source> Tokens<'source> {
    fn read(&mut self, range: ByteRange) -> Option<Vec<(ByteRange, &'source str)>> {
        let mut rows = Vec::new();
        rift_syntax::tokens(self.source, range, self.limits, |range| {
            let Some(value) = text_range(self.source, range) else {
                return false;
            };
            let Some(left) = self.left.checked_sub(1) else {
                return false;
            };
            self.left = left;
            rows.push((range, value));
            true
        })
        .then_some(rows)
    }

    fn values(&mut self, range: ByteRange) -> Option<Vec<&'source str>> {
        Some(
            self.read(range)?
                .into_iter()
                .map(|(_, value)| value)
                .collect(),
        )
    }
}

fn collect(
    file: &SelectedFile<'_>,
    anchors: &BTreeMap<String, SymbolFqdn>,
    nominal: &BTreeSet<SymbolFqdn>,
    modules: &Modules<'_, '_>,
    limits: SyntaxLimits,
) -> Vec<(SyntaxSymbol, SymbolFqdn)> {
    let Ok(document) = RustSyntaxProvider::default().analyze(
        SyntaxSource {
            path: file.path,
            text: file.source,
        },
        limits,
    ) else {
        return Vec::new();
    };
    let rows = document.syntax_elements();
    if rows
        .first()
        .is_none_or(|root| root.kind != K::SOURCE_FILE || root.has_error)
    {
        return Vec::new();
    }
    let mut children = vec![Vec::new(); rows.len()];
    for (index, row) in rows.iter().enumerate() {
        if let Some(parent) = row.parent {
            children[parent].push(index);
        }
    }
    let mut tokens = Tokens {
        source: file.source,
        limits,
        left: limits.syntax_elements_max(),
    };
    let method_owners = method_owners(file.syntax.symbols());
    let mut definitions = BTreeMap::new();
    let mut methods = BTreeMap::new();
    let mut attributes = Vec::new();
    for &index in &children[0] {
        let row = &rows[index];
        if matches!(row.kind, K::LINE_COMMENT | K::BLOCK_COMMENT) {
            continue;
        }
        if row.kind == K::ATTRIBUTE_ITEM {
            attributes.push(row.range);
            continue;
        }
        let plain = attributes
            .iter()
            .all(|range| inert_attribute(file.source, *range));
        attributes.clear();
        match row.kind {
            K::MACRO_DEFINITION => {
                let Some(name) = children[index]
                    .iter()
                    .map(|&child| &rows[child])
                    .find(|child| child.kind == K::IDENTIFIER)
                    .and_then(|child| text_range(file.source, child.range))
                else {
                    definitions.clear();
                    continue;
                };
                let checked = (plain && modules.declared(file, row.range) == Some(true))
                    .then(|| rule(&mut tokens, row.range, name))
                    .flatten();
                definitions.insert(name, checked);
            }
            K::MACRO_INVOCATION | K::EXPRESSION_STATEMENT => definitions.clear(),
            grammar if plain && !definitions.is_empty() => {
                let Some((kind, member_scope)) = method_owners.get(&(row.range, grammar)).copied()
                else {
                    continue;
                };
                let Some(owner) = method_owner(kind, member_scope, anchors, nominal)
                    .filter(|_| modules.declared(file, row.range) == Some(true))
                else {
                    continue;
                };
                retain_methods(
                    (kind, member_scope),
                    &owner,
                    (rows, &children),
                    index,
                    &definitions,
                    &mut tokens,
                    |method, identity| {
                        if !anchors.contains_key(&method.qualified_name) {
                            methods
                                .entry(identity)
                                .and_modify(|previous| *previous = None)
                                .or_insert(Some(method));
                        }
                    },
                );
            }
            _ => {}
        }
    }
    methods
        .into_iter()
        .filter_map(|(identity, method)| Some((method?, identity)))
        .collect()
}

type MethodOwners<'source> =
    BTreeMap<(ByteRange, &'static str), (OwnerKind, &'source SyntaxSymbol)>;

fn method_owners(symbols: &[SyntaxSymbol]) -> MethodOwners<'_> {
    symbols
        .iter()
        .filter_map(|symbol| {
            let grammar = symbol.syntax_element_kind?;
            let kind = OwnerKind::from_grammar(grammar)?;
            Some(((symbol.item_range, grammar), (kind, symbol)))
        })
        .collect()
}

fn method_owner(
    kind: OwnerKind,
    symbol: &SyntaxSymbol,
    anchors: &BTreeMap<String, SymbolFqdn>,
    nominal: &BTreeSet<SymbolFqdn>,
) -> Option<SymbolFqdn> {
    let owner = anchors.get(&symbol.qualified_name)?;
    let supported = match kind {
        OwnerKind::Trait => symbol.kinds.contains(&SymbolKind::MemberContainer),
        OwnerKind::Impl => nominal.contains(owner),
    };
    supported
        .then(|| SymbolFqdn::parse(owner.as_str()).ok())
        .flatten()
}

fn inert_attribute(source: &str, range: ByteRange) -> bool {
    let Some(value) = text_range(source, range).and_then(super::macros::tokens) else {
        return false;
    };
    matches!(
        value.as_slice(),
        [
            "#",
            "[",
            RustAttribute::DOC
                | RustAttribute::ALLOW
                | RustAttribute::EXPECT
                | RustAttribute::WARN
                | RustAttribute::DENY
                | RustAttribute::FORBID
                | RustAttribute::INLINE
                | RustAttribute::MUST_USE
                | RustAttribute::DEPRECATED,
            ..,
            "]"
        ]
    )
}

fn rule<'source>(
    tokens: &mut Tokens<'source>,
    range: ByteRange,
    name: &str,
) -> Option<Rule<'source>> {
    let values = tokens.values(range)?;
    let mut outer = values.as_slice();
    if !consume(&mut outer, &[RustKeyword::MACRO_RULES, "!", name]) {
        return None;
    }
    let mut arm = group(&mut outer, "{", "}")?;
    if !outer.is_empty() && outer != [";"] {
        return None;
    }
    let mut pattern = group(&mut arm, "(", ")")?;
    if !consume(&mut pattern, &["$"]) {
        return None;
    }
    let mut pattern_body = group(&mut pattern, "(", ")")?;
    let [repeat @ ("+" | "*")] = pattern else {
        return None;
    };
    let mut attributes = None;
    if pattern_body.starts_with(&["$", "(", "#"]) && consume(&mut pattern_body, &["$"]) {
        let ["#", "[", "$", name, ":", RustKeyword::META, "]"] =
            group(&mut pattern_body, "(", ")")?
        else {
            return None;
        };
        if !consume(&mut pattern_body, &["*"]) {
            return None;
        }
        attributes = Some(*name);
    }
    let (pattern, written, fields) = match pattern_body {
        [
            "$",
            written,
            ":",
            RustKeyword::IDENT,
            "=",
            ">",
            "$",
            value,
            ":",
            RustKeyword::LITERAL,
            ";",
        ] if attributes.is_none() && written != value => (Pattern::Literal, *written, None),
        [
            RustKeyword::FN,
            "$",
            written,
            ":",
            RustKeyword::IDENT,
            "(",
            "$",
            field,
            ":",
            RustKeyword::IDENT,
            ":",
            "$",
            ty,
            ":",
            RustKeyword::TY,
            ")",
            ";",
        ] if written != field && written != ty && field != ty => (
            Pattern::Header { attributes },
            *written,
            Some((*field, *ty)),
        ),
        _ => return None,
    };
    if !consume(&mut arm, &["=", ">"]) {
        return None;
    }
    let mut replacement = group(&mut arm, "{", "}")?;
    if !arm.is_empty() && arm != [";"] || !consume(&mut replacement, &["$"]) {
        return None;
    }
    let output = group(&mut replacement, "(", ")")?;
    if replacement != [*repeat] {
        return None;
    }
    let (public, is_const) = method_output(output, attributes, written, fields)?;
    Some(Rule {
        pattern,
        public,
        is_const,
        at_least_one: *repeat == "+",
    })
}

fn method_output(
    mut output: &[&str],
    attributes: Option<&str>,
    written: &str,
    fields: Option<(&str, &str)>,
) -> Option<(bool, bool)> {
    if let Some(name) = attributes
        && !consume(&mut output, &["$", "(", "#", "[", "$", name, "]", ")", "*"])
    {
        return None;
    }
    while consume(&mut output, &["#"]) {
        let attribute = group(&mut output, "[", "]")?;
        if !matches!(
            attribute,
            [
                RustAttribute::DOC
                    | RustAttribute::ALLOW
                    | RustAttribute::EXPECT
                    | RustAttribute::INLINE
                    | RustAttribute::MUST_USE
                    | RustAttribute::DEPRECATED,
                ..
            ]
        ) || attribute.contains(&"$")
        {
            return None;
        }
    }
    let public = consume(&mut output, &[RustKeyword::PUB]);
    let is_const = consume(&mut output, &[RustKeyword::CONST]);
    if !consume(&mut output, &[RustKeyword::FN, "$", written]) {
        return None;
    }
    let receiver = group(&mut output, "(", ")")?;
    let valid_receiver = if let Some((field, ty)) = fields {
        receiver == [RustKeyword::SELF_VALUE, ",", "$", field, ":", "$", ty]
    } else {
        matches!(
            receiver,
            [RustKeyword::SELF_VALUE]
                | ["&", RustKeyword::SELF_VALUE]
                | ["&", RustKeyword::MUT, RustKeyword::SELF_VALUE]
        )
    };
    if !valid_receiver || !consume(&mut output, &["-", ">"]) {
        return None;
    }
    let [result, rest @ ..] = output else {
        return None;
    };
    source_identifier(result)?;
    let mut rest = rest;
    group(&mut rest, "{", "}")?;
    rest.is_empty().then_some((public, is_const))
}

fn retain_methods<'source>(
    member_scope: (OwnerKind, &SyntaxSymbol),
    owner: &SymbolFqdn,
    tree: (&[SyntaxElement], &[Vec<usize>]),
    index: usize,
    definitions: &BTreeMap<&'source str, Option<Rule<'source>>>,
    tokens: &mut Tokens<'source>,
    mut publish: impl FnMut(SyntaxSymbol, SymbolFqdn),
) {
    let (kind, member_scope) = member_scope;
    let (rows, children) = tree;
    let Some(&body_index) = children[index]
        .iter()
        .find(|&&child| rows[child].kind == K::DECLARATION_LIST)
    else {
        return;
    };
    let body = &rows[body_index];
    let header = ByteRange {
        start: rows[index].range.start,
        end: body.range.start,
    };
    if kind == OwnerKind::Impl
        && !matches!(tokens.values(header).as_deref(), Some([RustKeyword::IMPL, name]) if source_identifier(name).is_some())
    {
        return;
    }
    let mut attributes = Vec::new();
    for &index in &children[body_index] {
        let row = &rows[index];
        if matches!(row.kind, K::LINE_COMMENT | K::BLOCK_COMMENT) {
            continue;
        }
        if row.kind == K::ATTRIBUTE_ITEM {
            attributes.push(row.range);
            continue;
        }
        let plain = attributes
            .iter()
            .all(|range| inert_attribute(tokens.source, *range));
        attributes.clear();
        let invocation = if row.kind == K::MACRO_INVOCATION {
            Some(row)
        } else if row.kind == K::EXPRESSION_STATEMENT {
            children[index].iter().find_map(|&child| {
                (rows[child].kind == K::MACRO_INVOCATION).then_some(&rows[child])
            })
        } else {
            continue;
        };
        let Some(invocation) = invocation else {
            return;
        };
        let Some(values) = tokens.read(invocation.range) else {
            return;
        };
        let Some((_, name)) = values.first() else {
            return;
        };
        let Some(Some(rule)) = definitions.get(name) else {
            return;
        };
        if kind == OwnerKind::Trait && (rule.public || rule.is_const) {
            continue;
        }
        let Some(heads) = plain.then(|| invocation_heads(&values, *rule)).flatten() else {
            return;
        };
        for (range, written) in heads {
            let Some(name) = source_identifier(written) else {
                continue;
            };
            let Ok(identity) = owner
                .with_path(&owner.path().clone().child(name.clone()))
                .and_then(|identity| SymbolFqdn::parse(identity.as_str()))
            else {
                continue;
            };
            let (kinds, visibility) = method_visibility(kind, member_scope, *rule);
            publish(
                SyntaxSymbol {
                    qualified_name: format!("{}::{name}", member_scope.qualified_name),
                    container: Some(member_scope.qualified_name.clone()),
                    name,
                    declaration_ordinal: 0,
                    kind: RustSymbolKind::FUNCTION,
                    syntax_element_kind: Some(K::IDENTIFIER),
                    kinds,
                    visibility,
                    range,
                    item_range: range,
                    name_range: Some(range),
                    body_range: None,
                    signatures: Arc::from([]),
                    documentation: Arc::from([]),
                    documentation_ranges: Vec::new(),
                    module_path: None,
                    python_overload: None,
                    rust_structural_impl: false,
                },
                identity,
            );
        }
    }
}

fn method_visibility(
    kind: OwnerKind,
    member_scope: &SyntaxSymbol,
    rule: Rule<'_>,
) -> (Vec<SymbolKind>, Option<String>) {
    let visibility = match kind {
        OwnerKind::Trait => member_scope.visibility.clone(),
        OwnerKind::Impl => rule.public.then(|| RustKeyword::PUB.to_owned()),
    };
    let mut kinds = vec![SymbolKind::Value, SymbolKind::Callable];
    if visibility.as_deref() == Some(RustKeyword::PUB) {
        kinds.push(SymbolKind::Public);
    }
    (kinds, visibility)
}

fn invocation_heads<'source>(
    rows: &[(ByteRange, &'source str)],
    rule: Rule<'_>,
) -> Option<Vec<(ByteRange, &'source str)>> {
    let values = rows.iter().map(|(_, value)| *value).collect::<Vec<_>>();
    let [_, "!", open @ ("{" | "(" | "["), rest @ ..] = values.as_slice() else {
        return None;
    };
    let close = match *open {
        "{" => "}",
        "(" => ")",
        _ => "]",
    };
    let (tail, body) = rest.split_last()?;
    if *tail != close || rule.at_least_one && body.is_empty() {
        return None;
    }
    let mut result = Vec::new();
    let mut body = body;
    while !body.is_empty() {
        if matches!(
            rule.pattern,
            Pattern::Header {
                attributes: Some(_)
            }
        ) {
            while consume(&mut body, &["#"]) {
                let attribute = group(&mut body, "[", "]")?;
                if !matches!(
                    attribute,
                    [
                        RustAttribute::DOC
                            | RustAttribute::ALLOW
                            | RustAttribute::EXPECT
                            | RustAttribute::INLINE
                            | RustAttribute::MUST_USE
                            | RustAttribute::DEPRECATED,
                        ..
                    ]
                ) {
                    return None;
                }
            }
        }
        if matches!(rule.pattern, Pattern::Header { .. }) && !consume(&mut body, &[RustKeyword::FN])
        {
            return None;
        }
        let offset = values.len().checked_sub(body.len() + 1)?;
        let (name, rest) = body.split_first()?;
        source_identifier(name)?;
        body = rest;
        match rule.pattern {
            Pattern::Literal => {
                if !consume(&mut body, &["=", ">"]) {
                    return None;
                }
                let (literal, rest) = body.split_first()?;
                if !literal.as_bytes().iter().all(u8::is_ascii_digit) {
                    return None;
                }
                body = rest;
            }
            Pattern::Header { .. } => {
                let [field, ":", ty] = group(&mut body, "(", ")")? else {
                    return None;
                };
                source_identifier(field)?;
                source_identifier(ty)?;
            }
        }
        if !consume(&mut body, &[";"]) {
            return None;
        }
        result.push(rows[offset]);
    }
    Some(result)
}
