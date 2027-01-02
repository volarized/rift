//! Items from a selected local identifier rule, with original name tokens.
//!
//! One path expands a same-file `macro_rules!` arm that takes one identifier or an identifier
//! repetition and emits enums, structs or functions. Generated names point at the written
//! argument or the arm token; no generated body is attributed to an authored span.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_syntax::{
    ByteRange, RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind, RustSyntaxProvider,
    SyntaxElement, SyntaxLimits, SyntaxProvider, SyntaxSource, SyntaxSymbol,
};

use super::super::{RustMacroExpansion, SelectedFile};
use super::configuration::Configuration;
use super::macros::{consume, group, inert_attribute, text_range};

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
    /// Name of the selected definition.
    definition: ByteRange,
    variable: &'a str,
    repeated: bool,
    output: Vec<Token<'a>>,
    trailing: bool,
    separator: Option<&'a str>,
    at_least_one: bool,
}

fn rule<'a>(tokens: &[Token<'a>], name: &str, definition: ByteRange) -> Option<Rule<'a>> {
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
    if let [variable, ":", RustKeyword::IDENT] = pattern {
        return single(tokens, &values, arm, (variable, definition));
    }
    let ["$", variable, ":", RustKeyword::IDENT] = group(&mut pattern, "(", ")")? else {
        return None;
    };
    let separator = if pattern
        .first()
        .is_some_and(|text| !matches!(*text, "+" | "*"))
    {
        let (&separator, rest) = pattern.split_first()?;
        pattern = rest;
        Some(separator)
    } else {
        None
    };
    let [repeat @ ("+" | "*"), rest @ ..] = pattern else {
        return None;
    };
    pattern = rest;
    let at_least_one = *repeat == "+";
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
        definition,
        variable,
        repeated: true,
        output: tokens
            .get(start..start.checked_add(output.len())?)?
            .to_vec(),
        trailing,
        separator,
        at_least_one,
    })
}

/// Reads the output of an arm whose matcher is one `$variable:ident`.
fn single<'a>(
    tokens: &[Token<'a>],
    values: &[&str],
    mut arm: &[&str],
    (variable, definition): (&'a str, ByteRange),
) -> Option<Rule<'a>> {
    if !consume(&mut arm, &["=", ">"]) {
        return None;
    }
    let start = values.len().checked_sub(arm.len())?;
    let output = group(&mut arm, "{", "}")?;
    if !arm.is_empty() && arm != [";"] {
        return None;
    }
    Some(Rule {
        definition,
        variable,
        repeated: false,
        output: tokens
            .get(start..start.checked_add(output.len())?)?
            .to_vec(),
        trailing: false,
        separator: None,
        at_least_one: true,
    })
}

fn expand<'a>(rule: &Rule<'a>, arguments: &[Token<'a>], limit: usize) -> Option<Vec<Token<'a>>> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < rule.output.len() {
        let token = rule.output[index];
        if token.1 == "$" && !rule.repeated {
            let [argument] = arguments else {
                return None;
            };
            if rule.output.get(index + 1)?.1 != rule.variable {
                return None;
            }
            result.push(*argument);
            index += 2;
        } else if token.1 == "$" {
            let rest = &rule.output[index + 1..];
            let values = rest.iter().map(|(_, text)| *text).collect::<Vec<_>>();
            let mut tail = values.as_slice();
            let body = group(&mut tail, "(", ")")?;
            let separator = if tail.first().is_some_and(|text| !matches!(*text, "+" | "*")) {
                let separator = rest[values.len() - tail.len()];
                tail = &tail[1..];
                Some(separator)
            } else {
                None
            };
            let (&repeat, remaining) = tail.split_first()?;
            if !matches!(repeat, "+" | "*") || repeat == "+" && arguments.is_empty() {
                return None;
            }
            tail = remaining;
            let body_tokens = &rest[1..=body.len()];
            for (argument_index, &argument) in arguments.iter().enumerate() {
                if let Some(separator) = separator.filter(|_| argument_index != 0) {
                    result.push(separator);
                }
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
    module: &[&str],
    limits: SyntaxLimits,
) -> Option<Vec<SyntaxSymbol>> {
    let mut source = String::new();
    let mut provenance = BTreeMap::new();
    let mut previous_end = None;
    for &(original, text) in output {
        if source.len().checked_add(text.len())?.checked_add(1)? > limits.source_bytes_max() {
            return None;
        }
        // Preserve joint punctuation such as `->` and `::` from the template.
        if !source.is_empty() && previous_end != Some(original.start) {
            source.push(' ');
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
        previous_end = Some(original.end);
    }
    if source.len() > limits.source_bytes_max() {
        return None;
    }
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                text: &source,
                ..file.syntax_source()
            },
            limits,
        )
        .ok()?;
    if document.has_errors() || document.left_out_declaration_count() != 0 {
        return None;
    }
    let visibility = visibilities(
        file.source,
        &source,
        document.syntax_elements(),
        &provenance,
    )?;
    let mut result = Vec::new();
    let mut function_end = 0;
    for symbol in document.symbols() {
        // Retain the function name without attributing its synthetic signature or body.
        if symbol.item_range.start < function_end {
            continue;
        }
        if !matches!(
            symbol.kind,
            RustSymbolKind::ENUM
                | RustSymbolKind::VARIANT
                | RustSymbolKind::STRUCT
                | RustSymbolKind::FIELD
                | RustSymbolKind::FUNCTION
        ) {
            return None;
        }
        if RustSymbolKind::Function.matches(symbol.kind) {
            function_end = symbol.item_range.end;
        }
        let mut symbol = symbol.clone();
        if let Some(authored) = visibility.get(&symbol.item_range) {
            symbol.visibility = Some(authored.clone());
        }
        if !module.is_empty() {
            symbol
                .kinds
                .retain(|kind| *kind != rift_protocol::read::SymbolKind::Entrypoint);
            let module = module.join("::");
            symbol.qualified_name = format!("{module}::{}", symbol.qualified_name);
            symbol.container = Some(symbol.container.map_or_else(
                || module.clone(),
                |container| format!("{module}::{container}"),
            ));
        }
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

/// Checks expanded attributes and restores authored visibility in one syntax-row pass.
fn visibilities(
    original: &str,
    source: &str,
    rows: &[SyntaxElement],
    provenance: &BTreeMap<ByteRange, ByteRange>,
) -> Option<BTreeMap<ByteRange, String>> {
    let mut visibility = BTreeMap::new();
    for row in rows {
        if matches!(row.kind, K::ATTRIBUTE_ITEM | K::INNER_ATTRIBUTE_ITEM)
            && !inert_attribute(source, row.range)
        {
            return None;
        }
        if K::VisibilityModifier.matches(row.kind) {
            let mut origins = provenance.range(
                ByteRange {
                    start: row.range.start,
                    end: 0,
                }..ByteRange {
                    start: row.range.end,
                    end: 0,
                },
            );
            let (_, first) = origins.next()?;
            let mut last = first;
            for (_, next) in origins {
                if next.start < last.end
                    || !text_range(
                        original,
                        ByteRange {
                            start: last.end,
                            end: next.start,
                        },
                    )?
                    .chars()
                    .all(char::is_whitespace)
                {
                    return None;
                }
                last = next;
            }
            let authored = text_range(
                original,
                ByteRange {
                    start: first.start,
                    end: last.end,
                },
            )?;
            visibility.insert(rows.get(row.parent?)?.range, authored.to_owned());
        }
    }
    Some(visibility)
}

fn invocation<'a>(
    file: &SelectedFile<'a>,
    range: ByteRange,
    definitions: &Rules<'a>,
    module: &[&str],
    limits: SyntaxLimits,
    budget: &mut usize,
) -> Option<(ByteRange, Vec<SyntaxSymbol>)> {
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
    let body = if rule.trailing && body.last() == Some(&",") {
        &body[..body.len() - 1]
    } else {
        body
    };
    if body.is_empty() && rule.at_least_one {
        return None;
    }
    let mut arguments = Vec::new();
    let mut index = 0;
    while index < body.len() {
        super::source_identifier(body[index])?;
        arguments.push(tokens[index + 3]);
        index += 1;
        if index == body.len() {
            break;
        }
        if let Some(separator) = rule.separator {
            if body[index] != separator || index + 1 == body.len() {
                return None;
            }
            index += 1;
        }
    }
    if !rule.repeated && arguments.len() != 1 {
        return None;
    }
    let output = expand(rule, &arguments, *budget)?;
    *budget = budget.checked_sub(output.len())?;
    Some((
        rule.definition,
        declarations(file, &output, module, limits)?,
    ))
}

/// Whether the file defines a macro with a [`Rule`]. No other definition makes an item, and
/// the facts of the file tell this without its syntax rows.
fn defines_rule(file: &SelectedFile<'_>, limits: SyntaxLimits) -> bool {
    let mut macros = file.syntax.symbols().iter();
    macros.any(|symbol| {
        RustSymbolKind::Macro.matches(symbol.kind)
            && symbol.name_range.is_some_and(|definition| {
                tokens(file.source, symbol.item_range, limits)
                    .is_some_and(|tokens| rule(&tokens, &symbol.name, definition).is_some())
            })
    })
}

pub(super) fn collect(
    file: &SelectedFile<'_>,
    configuration: &Configuration<'_>,
    limits: SyntaxLimits,
) -> Vec<Generated> {
    if !file.source.contains(RustKeyword::MACRO_RULES)
        || file.syntax.left_out_declaration_count() != 0
        || !defines_rule(file, limits)
    {
        return Vec::new();
    }
    // The facts of a file hold no syntax rows, so it is parsed as a whole once more.
    let source = file.syntax_source();
    let Ok(document) = RustSyntaxProvider::default().analyze(source, limits) else {
        return Vec::new();
    };
    let rows = document.syntax_elements();
    let mut children = vec![Vec::new(); rows.len()];
    for (index, row) in rows.iter().enumerate() {
        if let Some(parent) = row.parent {
            children[parent].push(index);
        }
    }
    let mut scan = Scan {
        file,
        configuration,
        limits,
        rows,
        children: &children,
        symbols: file.syntax.symbols(),
        budget: limits.syntax_elements_max(),
        result: Vec::new(),
    };
    scan.items();
    let mut seen = BTreeSet::new();
    if scan
        .result
        .iter()
        .any(|generated| !seen.insert(&generated.symbol.qualified_name))
    {
        return Vec::new();
    }
    scan.result
}

/// A generated declaration and the expansion that produced it.
pub(super) struct Generated {
    /// Count of inline module names leading the qualified name.
    depth: usize,
    symbol: SyntaxSymbol,
    invocation: ByteRange,
    definition: ByteRange,
}

/// Source-order cursors over one file while macro definitions follow their textual scope.
struct Scan<'a, 'file> {
    file: &'file SelectedFile<'a>,
    configuration: &'file Configuration<'file>,
    limits: SyntaxLimits,
    rows: &'file [SyntaxElement],
    children: &'file [Vec<usize>],
    symbols: &'a [SyntaxSymbol],
    budget: usize,
    result: Vec<Generated>,
}

type Rules<'a> = BTreeMap<&'a str, Option<Rule<'a>>>;

enum Undo<'a> {
    Set(&'a str, Option<Rule<'a>>),
    Remove(&'a str),
    Clear(Rules<'a>),
}

#[derive(Default)]
struct Definitions<'a> {
    visible: Rules<'a>,
    undo: Vec<Undo<'a>>,
}

impl<'a> Definitions<'a> {
    fn insert(&mut self, name: &'a str, rule: Option<Rule<'a>>) {
        self.undo.push(match self.visible.insert(name, rule) {
            Some(old) => Undo::Set(name, old),
            None => Undo::Remove(name),
        });
    }

    fn clear(&mut self) {
        self.undo
            .push(Undo::Clear(std::mem::take(&mut self.visible)));
    }

    fn restore(&mut self, start: usize) {
        for change in self.undo.drain(start..).rev() {
            match change {
                Undo::Set(name, old) => {
                    self.visible.insert(name, old);
                }
                Undo::Remove(name) => {
                    self.visible.remove(name);
                }
                Undo::Clear(old) => self.visible = old,
            }
        }
    }
}

impl Scan<'_, '_> {
    /// An inline module sees earlier definitions and undoes only its own changes.
    fn items(&mut self) {
        let (file, rows, children) = (self.file, self.rows, self.children);
        let mut attributes = Vec::new();
        let mut module = Vec::new();
        let mut definitions = Definitions::default();
        let mut frames = vec![(children[0].iter(), 0)];
        while let Some((items, start)) = frames.last_mut() {
            let Some(&index) = items.next() else {
                definitions.restore(*start);
                frames.pop();
                module.pop();
                attributes.clear();
                continue;
            };
            let row = &rows[index];
            if matches!(row.kind, K::LINE_COMMENT | K::BLOCK_COMMENT) {
                continue;
            }
            if row.kind == K::ATTRIBUTE_ITEM {
                attributes.push(row.range);
                continue;
            }
            if row.has_error && row.kind != K::MOD_ITEM {
                if row.kind == K::MACRO_DEFINITION || row.kind == K::MACRO_INVOCATION {
                    definitions.clear();
                }
                attributes.clear();
                continue;
            }
            let has_attributes = !attributes.is_empty();
            let plain = attributes
                .iter()
                .all(|range| inert_attribute(file.source, *range));
            attributes.clear();
            if row.kind == K::MOD_ITEM {
                if has_attributes {
                    definitions.clear();
                } else if let Some(body) = self.module_body(index) {
                    let Some(name) = children[index]
                        .iter()
                        .find(|&&child| rows[child].kind == K::IDENTIFIER)
                        .and_then(|&child| text_range(file.source, rows[child].range))
                    else {
                        definitions.clear();
                        continue;
                    };
                    module.push(name);
                    frames.push((children[body].iter(), definitions.undo.len()));
                }
            } else if row.kind == K::MACRO_DEFINITION {
                self.symbols = &self.symbols[self
                    .symbols
                    .partition_point(|symbol| symbol.item_range.start < row.range.start)..];
                let Some((name, definition)) = self
                    .symbols
                    .first()
                    .filter(|symbol| symbol.item_range == row.range)
                    .and_then(|symbol| Some((symbol.name.as_str(), symbol.name_range?)))
                else {
                    definitions.clear();
                    continue;
                };
                let checked = (plain && self.admitted(row.range))
                    .then(|| {
                        tokens(file.source, row.range, self.limits)
                            .and_then(|tokens| rule(&tokens, name, definition))
                    })
                    .flatten();
                definitions.insert(name, checked);
            } else if matches!(row.kind, K::MACRO_INVOCATION | K::EXPRESSION_STATEMENT) {
                if definitions.visible.is_empty() {
                    continue;
                }
                let generated = self
                    .invocation_site(index)
                    .filter(|range| plain && self.admitted(*range))
                    .and_then(|range| {
                        let (definition, symbols) = invocation(
                            file,
                            range,
                            &definitions.visible,
                            &module,
                            self.limits,
                            &mut self.budget,
                        )?;
                        Some((range, definition, symbols))
                    });
                if let Some((invocation, definition, symbols)) = generated {
                    let depth = module.len();
                    self.result
                        .extend(symbols.into_iter().map(|symbol| Generated {
                            depth,
                            symbol,
                            invocation,
                            definition,
                        }));
                } else {
                    definitions.clear();
                }
            }
        }
    }

    fn invocation_site(&self, index: usize) -> Option<ByteRange> {
        let row = &self.rows[index];
        if row.kind == K::MACRO_INVOCATION {
            Some(row.range)
        } else {
            self.children[index]
                .iter()
                .map(|&child| &self.rows[child])
                .find(|child| child.kind == K::MACRO_INVOCATION)
                .map(|child| child.range)
        }
    }

    fn module_body(&self, index: usize) -> Option<usize> {
        self.children[index]
            .iter()
            .copied()
            .find(|&child| self.rows[child].kind == K::DECLARATION_LIST)
    }

    fn admitted(&self, range: ByteRange) -> bool {
        self.configuration
            .admitted(self.file.syntax, self.file.source, range)
            == Some(true)
    }
}

pub(super) fn retain(
    input: &crate::ModulePlacementInput<'_>,
    namespace: &[String],
    file: &SelectedFile<'_>,
    symbols: Vec<Generated>,
    (declared, expansions): (
        &mut BTreeMap<String, SymbolAddress>,
        &mut BTreeMap<SymbolAddress, RustMacroExpansion>,
    ),
) -> Vec<SyntaxSymbol> {
    let written = file
        .syntax
        .symbols()
        .iter()
        .filter(|symbol| !RustSymbolKind::Impl.matches(symbol.kind))
        .map(|symbol| symbol.qualified_name.as_str())
        .collect::<BTreeSet<_>>();
    if symbols
        .iter()
        .any(|generated| written.contains(generated.symbol.qualified_name.as_str()))
    {
        return Vec::new();
    }
    let mut retained = Vec::new();
    for Generated {
        depth,
        symbol,
        invocation,
        definition,
    } in symbols
    {
        let mut names = symbol.qualified_name.split("::").map(str::to_owned);
        let mut module = namespace.to_vec();
        module.extend(names.by_ref().take(depth));
        let path = SymbolPath::declaration(module, names.collect());
        if let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            file.syntax.language(),
            &path,
        ) {
            expansions.insert(
                identity.clone(),
                RustMacroExpansion {
                    path: file.path.as_str().to_owned(),
                    invocation,
                    definition,
                },
            );
            declared.insert(symbol.qualified_name.clone(), identity);
            retained.push(symbol);
        }
    }
    retained
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_syntax::{RustSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

    use super::{SelectedFile, defines_rule};

    #[test]
    fn a_deep_module_inherits_the_rule_and_restores_it_for_the_next_item() {
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let manifest = ProjectPath::new("Cargo.toml").expect("manifest");
        let key = rift_core::FileKey::released("fixture".into(), "1".into(), path.as_str().into());
        let source = format!(
            "macro_rules! make {{ ($i:ident) => {{ struct $i; }} }} {} make!(Deep); macro_rules! make {{ () => {{}} }} {} make!(After);",
            "mod m { ".repeat(600),
            " }".repeat(600)
        );
        let limits = SyntaxLimits::DEFAULT.for_index();
        let syntax = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &source,
                    identity: Some(&key),
                },
                limits,
            )
            .expect("deep modules")
            .into_facts();
        let file = SelectedFile {
            path: &path,
            source: &source,
            syntax: &syntax,
            identity: key,
        };
        let files = [crate::PackageSource::new(&path, &source)];
        let context = [crate::PackageSource::new(
            &manifest,
            "[package]\nname='fixture'\nversion='0.1.0'\n",
        )];
        let language = rift_syntax::ShippedLanguage::Rust.language();
        let input = crate::ModulePlacementInput::project(
            &rift_protocol::identity::SymbolNamespace::Local,
            &language,
            &files,
            &context,
            &[],
            crate::ExactPackageLimits::new(10, 65_536),
        )
        .expect("package");
        let configurations = super::super::configuration::Configurations::new(&input);
        let rows = super::collect(&file, &configurations.file(path.as_str()), limits);
        assert_eq!(
            rows.iter()
                .map(|row| (row.depth, row.symbol.name.as_str()))
                .collect::<Vec<_>>(),
            [(600, "Deep"), (0, "After")]
        );
    }

    #[test]
    fn nested_modules_undo_only_local_definitions() {
        let names = (0..4096).map(|i| format!("name{i}")).collect::<Vec<_>>();
        let mut definitions = super::Definitions::default();
        for name in &names {
            definitions.insert(name, None);
        }
        let mut frames = Vec::new();
        for _ in &names {
            frames.push(definitions.undo.len());
            definitions.insert("local", None);
        }
        assert_eq!(definitions.undo.len(), 2 * names.len());
        definitions.clear();
        for start in frames.into_iter().rev() {
            definitions.restore(start);
            assert_eq!(definitions.undo.len(), start);
        }
        assert_eq!(definitions.visible.len(), names.len());
        assert!(definitions.visible.contains_key("name0"));
    }

    #[test]
    fn only_a_macro_that_takes_identifiers_defines_a_rule() {
        let key = rift_core::FileKey::released(
            concat!(module_path!(), "::defines_a_rule").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let path = ProjectPath::new("src/lib.rs").expect("a path");
        let limits = SyntaxLimits::default();
        for (source, expected) in [
            (
                "macro_rules! made { ($name:ident) => { struct $name; } }",
                true,
            ),
            (
                "mod inner { macro_rules! made { ($($name:ident),*) => { enum E { $($name),* } } } }",
                true,
            ),
            (
                "macro_rules! read { ($value:expr) => { $value } }\n\
                 macro_rules! made { ($name:ident) => { struct $name; } }",
                true,
            ),
            ("macro_rules! read { ($value:expr) => { $value } }", false),
            ("fn text() -> &'static str { \"macro_rules! made\" }", false),
        ] {
            let syntax = RustSyntaxProvider::default()
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: source,
                        identity: Some(&key),
                    },
                    limits,
                )
                .expect("a source")
                .into_facts();
            let file = SelectedFile {
                path: &path,
                source,
                syntax: &syntax,
                identity: key.clone(),
            };
            assert_eq!(defines_rule(&file, limits), expected, "{source}");
        }
    }
}
