//! Checks captured item-repetition macros without expanding source.

pub(crate) mod chain;
mod scope;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_syntax::{
    ByteRange, RustAttribute, RustGrammarSyntaxKind as K, RustKeyword, RustMacroName,
    RustPreludeMacros, RustStdName, RustSymbolKind, SyntaxElement, SyntaxSymbol,
};

use super::super::SelectedFile;
use super::ModuleFile;
use super::configuration::{module_attribute, split};
use super::file_rows::Reads;

/// Whether a macro only passes its items through, with the file that defines it. A name
/// that one file defines twice resolves nowhere, so the file finds the definition, and a
/// scope stays equal when other items of that file move.
type Binding = (bool, Option<rift_core::ProjectPath>);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Scope {
    symbols: Arc<BTreeMap<String, Binding>>,
    complete: bool,
    registry_cfg_if: bool,
    standard: Standard,
    /// Prelude macros that textual macro definitions in this scope replace. Unknown
    /// effects keep the names already known.
    prelude: RustPreludeMacros,
}

/// What a crate root leaves to the standard library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Standard {
    Unknown,
    /// The extern prelude name `std` names the standard library across the crate.
    Crate,
    /// The root also keeps the standard library prelude macros.
    Prelude,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            symbols: Arc::default(),
            complete: true,
            registry_cfg_if: false,
            standard: Standard::Unknown,
            prelude: RustPreludeMacros::NONE,
        }
    }
}

impl Scope {
    /// The scope at a crate root that neither its manifest nor its own items give
    /// another crate the name `std`, and whether the root keeps the standard prelude
    /// macros: no `no_std`, `no_implicit_prelude`, or `macro_use` outside its function
    /// bodies. No attribute in a body reaches the crate, and an edit of a body keeps what
    /// was prepared (`SyntaxFacts::body_edit`).
    pub(super) fn crate_root(
        file: &SelectedFile<'_>,
        configuration: &super::configuration::Configuration<'_>,
    ) -> Self {
        let standard_crate = configuration.standard_crate()
            && file.syntax.left_out_declaration_count() == 0
            && !file
                .syntax
                .symbols()
                .iter()
                .any(|symbol| symbol.container.is_none() && symbol.name == RustStdName::STD)
            && file.syntax.static_facts().is_some_and(|facts| {
                facts.bindings().iter().all(|binding| {
                    text_range(file.source, binding.name) != Some(RustStdName::STD)
                        || matches!(
                            binding.kind,
                            rift_syntax::StaticBindingKind::RustExternCrate { crate_name }
                                if text_range(file.source, crate_name) == Some(RustStdName::STD)
                        )
                })
            });
        let mut no_std = true;
        let prelude = texts_outside_bodies(file).is_some_and(|tokens| {
            no_std = tokens.contains(&RustAttribute::NO_STD);
            !tokens.iter().any(|token| {
                [
                    RustAttribute::NO_STD,
                    RustAttribute::NO_IMPLICIT_PRELUDE,
                    RustAttribute::MACRO_USE,
                ]
                .contains(token)
            })
        });
        // `extern crate std;` at the crate root brings the standard crate back under `no_std`.
        let whole = u64::try_from(file.source.len()).unwrap_or_default();
        let explicit_std = file.syntax.static_facts().is_some_and(|facts| {
            facts.bindings().iter().any(|binding| {
                text_range(file.source, binding.name) == Some(RustStdName::STD)
                    && binding.scope.start == 0
                    && binding.scope.end == whole
                    && matches!(
                        binding.kind,
                        rift_syntax::StaticBindingKind::RustExternCrate { crate_name }
                            if text_range(file.source, crate_name) == Some(RustStdName::STD)
                    )
            })
        });
        let standard = match (standard_crate && (!no_std || explicit_std), prelude) {
            (false, _) => Standard::Unknown,
            (true, false) => Standard::Crate,
            (true, true) => Standard::Prelude,
        };
        Self {
            standard,
            ..Self::default()
        }
    }

    /// Prelude macros that textual macro definitions in this scope replace.
    pub(super) fn prelude_macros(&self) -> RustPreludeMacros {
        self.prelude
    }

    /// An empty scope that keeps only the prelude macros textual definitions replace.
    fn textual(prelude: RustPreludeMacros) -> Self {
        Self {
            prelude,
            ..Self::default()
        }
    }

    /// Records a `macro_rules!` definition whose item the scope does not keep.
    fn define_textual(&mut self, name: String) {
        self.prelude.insert(RustPreludeMacros::named(&name));
        self.insert(name, false);
    }

    fn get(&self, name: &str) -> Option<&bool> {
        self.symbols.get(name).map(|(transparent, _)| transparent)
    }
    fn contains_key(&self, name: &str) -> bool {
        self.symbols.contains_key(name)
    }
    fn insert(&mut self, name: String, transparent: bool) {
        if name == RustMacroName::CFG_IF {
            self.registry_cfg_if = false;
        }
        Arc::make_mut(&mut self.symbols).insert(name, (transparent, None));
    }
    fn define(
        &mut self,
        file: &SelectedFile<'_>,
        symbol: &SyntaxSymbol,
        transparent: bool,
        original: Option<&str>,
    ) {
        if symbol.name == RustMacroName::CFG_IF {
            self.registry_cfg_if = false;
        }
        self.prelude.insert(RustPreludeMacros::named(&symbol.name));
        if symbol.kind != RustSymbolKind::MACRO
            || symbol.syntax_element_kind != Some(K::MACRO_DEFINITION)
            || original != Some(file.source)
            || !valid_definition(file, symbol.item_range)
            || text_range(file.source, symbol.item_range).is_none()
        {
            self.insert(symbol.name.clone(), false);
            return;
        }
        Arc::make_mut(&mut self.symbols)
            .insert(symbol.name.clone(), (transparent, Some(file.path.clone())));
    }

    fn definition(&self, name: &str) -> Option<&rift_core::ProjectPath> {
        self.symbols.get(name)?.1.as_ref()
    }

    fn clear(&mut self) {
        Arc::make_mut(&mut self.symbols).clear();
        self.complete = false;
        self.registry_cfg_if = false;
    }
}

type Inventory<'a> = BTreeMap<&'a str, &'a SelectedFile<'a>>;
pub(super) type Child = (ModuleFile, Vec<String>, Scope);
/// A module file a conditional item chain declares, with the condition of its branch.
pub(super) type Conditioned<'a> = (String, Vec<&'a str>);

pub(super) fn text_range(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

/// The function bodies of `file` that lie in no other one, sorted.
fn function_bodies(file: &SelectedFile<'_>) -> Vec<ByteRange> {
    let functions = file.syntax.symbols().iter();
    let functions = functions.filter(|symbol| RustSymbolKind::Function.matches(symbol.kind));
    let mut bodies = functions
        .filter_map(|symbol| symbol.body_range)
        .collect::<Vec<_>>();
    bodies.sort_unstable_by_key(|body| (body.start, std::cmp::Reverse(body.end)));
    bodies.dedup_by(|body, outer| outer.encloses(*body));
    bodies
}

/// The token texts of `file` outside its function bodies.
fn texts_outside_bodies<'source>(file: &SelectedFile<'source>) -> Option<Vec<&'source str>> {
    let source = file.source;
    let whole = ByteRange {
        start: 0,
        end: u64::try_from(source.len()).ok()?,
    };
    let mut bodies = function_bodies(file).into_iter().peekable();
    let mut body_end = 0;
    let mut texts = Vec::new();
    rift_syntax::tokens(source, whole, file.syntax.syntax_limits()?, |token| {
        while let Some(body) = bodies.next_if(|body| body.start <= token.start) {
            body_end = body_end.max(body.end);
        }
        if token.end <= body_end {
            return true;
        }
        let Some(text) = text_range(source, token) else {
            return false;
        };
        texts.push(text);
        true
    })
    .then_some(texts)
}

// Every token borrows the admitted source. Unsupported literal forms refuse proof.
pub(super) fn tokens(source: &str) -> Option<Vec<&str>> {
    let mut output = Vec::new();
    let mut offset = 0;
    let bytes = source.as_bytes();
    while offset < bytes.len() {
        if bytes[offset].is_ascii_whitespace() {
            offset += 1;
            continue;
        }
        let start = offset;
        match bytes[offset] {
            b'"' => {
                offset += 1;
                loop {
                    match *bytes.get(offset)? {
                        b'\\' => offset = offset.checked_add(2)?,
                        b'"' => {
                            offset += 1;
                            break;
                        }
                        _ => offset += 1,
                    }
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                offset += 1;
                while bytes
                    .get(offset)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                {
                    offset += 1;
                }
            }
            b'(' | b')' | b'{' | b'}' | b'[' | b']' | b'$' | b'*' | b':' | b';' | b'#' | b'!'
            | b',' | b'=' | b'>' => offset += 1,
            _ => return None,
        }
        output.push(source.get(start..offset)?);
    }
    Some(output)
}

pub(super) fn inert_attribute(source: &str, range: ByteRange) -> bool {
    let Some(value) = text_range(source, range).and_then(tokens) else {
        return false;
    };
    matches!(
        value.as_slice(),
        [
            "#",
            "[",
            RustAttribute::DERIVE
                | RustAttribute::REPR
                | RustAttribute::MACRO_EXPORT
                | RustAttribute::DOC
                | RustAttribute::ALLOW
                | RustAttribute::EXPECT
                | RustAttribute::WARN
                | RustAttribute::DENY
                | RustAttribute::FORBID
                | RustAttribute::INLINE
                | RustAttribute::MUST_USE
                | RustAttribute::DEPRECATED
                | RustAttribute::PROC_MACRO
                | RustAttribute::PROC_MACRO_ATTRIBUTE
                | RustAttribute::PROC_MACRO_DERIVE,
            ..,
            "]"
        ]
    )
}

pub(super) fn module_shadows_macros(
    rows: &[SyntaxElement],
    index: usize,
    attributed: bool,
) -> bool {
    attributed
        || rows[index + 1..]
            .iter()
            .take_while(|row| row.range.start < rows[index].range.end)
            .any(|row| row.kind == K::MACRO_DEFINITION)
}

pub(super) fn consume(input: &mut &[&str], expected: &[&str]) -> bool {
    if input.starts_with(expected) {
        *input = &input[expected.len()..];
        true
    } else {
        false
    }
}

pub(super) fn group<'tokens, 'source>(
    input: &mut &'tokens [&'source str],
    open: &str,
    close: &str,
) -> Option<&'tokens [&'source str]> {
    if !consume(input, &[open]) {
        return None;
    }
    let mut depth = 1_usize;
    for (index, token) in input.iter().enumerate() {
        if *token == open {
            depth = depth.checked_add(1)?;
        } else if *token == close {
            depth -= 1;
            if depth == 0 {
                let contents = &input[..index];
                *input = &input[index + 1..];
                return Some(contents);
            }
        }
    }
    None
}

fn attribute<'a>(input: &mut &'a [&'a str]) -> Option<&'a [&'a str]> {
    if !consume(input, &["#"]) {
        return None;
    }
    group(input, "[", "]")
}

fn cfg_attribute(input: &[&str]) -> bool {
    let Some((name, mut rest)) = input.split_first() else {
        return false;
    };
    let Some(body) = group(&mut rest, "(", ")") else {
        return false;
    };
    if !rest.is_empty()
        || body
            .iter()
            .any(|token| ["$", "!", "{", "}", "[", "]", ";"].contains(token))
    {
        return false;
    }
    if *name == RustAttribute::CFG {
        return true;
    }
    if *name != RustAttribute::CFG_ATTR
        || !body.starts_with(&[RustAttribute::DOCSRS, ",", RustAttribute::DOC, "("])
    {
        return false;
    }
    let mut documentation = &body[3..];
    group(&mut documentation, "(", ")").is_some() && documentation.is_empty()
}

fn valid_definition(file: &SelectedFile<'_>, range: ByteRange) -> bool {
    !file.syntax.has_errors()
        || file
            .syntax
            .syntax_limits()
            .and_then(|limits| super::super::errors::invalid_declarations(file, limits))
            .is_some_and(|invalid| !invalid.contains(&range))
}

fn transparent_definition(source: &str, symbol: &SyntaxSymbol, scope: &Scope) -> bool {
    let prefix = ByteRange {
        start: symbol.range.start,
        end: symbol.item_range.start,
    };
    let Some(prefix) = text_range(source, prefix).and_then(tokens) else {
        return false;
    };
    let mut prefix = prefix.as_slice();
    while !prefix.is_empty() {
        let Some(attribute) = attribute(&mut prefix) else {
            return false;
        };
        if !attribute.starts_with(&[RustAttribute::DOC, "("]) || attribute.last() != Some(&")") {
            return false;
        }
    }
    let Some(source) = text_range(source, symbol.item_range) else {
        return false;
    };
    let Some(tokens) = tokens(source) else {
        return false;
    };
    let mut input = tokens.as_slice();
    if !consume(
        &mut input,
        &[
            RustKeyword::MACRO_RULES,
            "!",
            &symbol.name,
            "{",
            "(",
            "$",
            "(",
            "$",
            RustKeyword::ITEM,
            ":",
            RustKeyword::ITEM,
            ")",
            "*",
            ")",
            "=",
            ">",
            "{",
        ],
    ) {
        return false;
    }
    let repeated = consume(&mut input, &["$", "("]);
    let mut attributes = 0;
    while input.first() == Some(&"#") {
        let Some(value) = attribute(&mut input) else {
            return false;
        };
        if !cfg_attribute(value) {
            return false;
        }
        attributes += 1;
    }
    if attributes == 0 {
        return false;
    }
    if repeated {
        if !consume(&mut input, &["$", RustKeyword::ITEM, ")", "*", "}"]) {
            return false;
        }
    } else {
        let Some(&target) = input.first() else {
            return false;
        };
        if target == symbol.name
            || scope.get(target) != Some(&true)
            || !consume(
                &mut input,
                &[
                    target,
                    "!",
                    "{",
                    "$",
                    "(",
                    "$",
                    RustKeyword::ITEM,
                    ")",
                    "*",
                    "}",
                    "}",
                ],
            )
        {
            return false;
        }
    }
    let _ = consume(&mut input, &[";"]);
    consume(&mut input, &["}"]) && input.is_empty()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Condition {
    Known(bool),
    Unknown,
}

fn cfg(input: &[&str], library: bool, depth: usize) -> Option<Condition> {
    configured(input, library, depth, &|_| None)
}

pub(super) fn configured(
    input: &[&str],
    library: bool,
    depth: usize,
    feature: &impl Fn(&str) -> Option<bool>,
) -> Option<Condition> {
    configured_with_flags(input, library, depth, feature, &|_| None)
}

pub(super) fn configured_with_flags(
    input: &[&str],
    library: bool,
    depth: usize,
    feature: &impl Fn(&str) -> Option<bool>,
    flag: &impl Fn(&[&str]) -> Option<bool>,
) -> Option<Condition> {
    if depth == 0 {
        return None;
    }
    match input {
        [RustAttribute::TEST] => Some(flag(input).map_or_else(
            || {
                if library {
                    Condition::Known(false)
                } else {
                    Condition::Unknown
                }
            },
            Condition::Known,
        )),
        [RustKeyword::TRUE] => Some(Condition::Known(true)),
        [RustKeyword::FALSE] => Some(Condition::Known(false)),
        [name] if super::crate_name_is_valid(name) => {
            Some(flag(input).map_or(Condition::Unknown, Condition::Known))
        }
        [RustAttribute::FEATURE, "=", value] if value.starts_with('"') && value.ends_with('"') => {
            Some(
                flag(input)
                    .or_else(|| feature(value))
                    .map_or(Condition::Unknown, Condition::Known),
            )
        }
        [name, "=", value]
            if super::crate_name_is_valid(name)
                && value.starts_with('"')
                && value.ends_with('"') =>
        {
            Some(flag(input).map_or(Condition::Unknown, Condition::Known))
        }
        [RustAttribute::NOT, "(", rest @ .., ")"] => {
            configured_with_flags(rest, library, depth - 1, feature, flag).map(
                |value| match value {
                    Condition::Known(value) => Condition::Known(!value),
                    Condition::Unknown => Condition::Unknown,
                },
            )
        }
        [
            operation @ (RustAttribute::ALL | RustAttribute::ANY),
            "(",
            rest @ ..,
            ")",
        ] => {
            let mut rest = rest;
            let mut result = Condition::Known(*operation == RustAttribute::ALL);
            while !rest.is_empty() {
                let mut split = 0;
                let mut nested = 0_usize;
                while split < rest.len() {
                    match rest[split] {
                        "(" => nested = nested.checked_add(1)?,
                        ")" => nested = nested.checked_sub(1)?,
                        "," if nested == 0 => break,
                        _ => {}
                    }
                    if nested > depth {
                        return None;
                    }
                    split += 1;
                }
                if nested != 0 || split == 0 {
                    return None;
                }
                let value =
                    configured_with_flags(&rest[..split], library, depth - 1, feature, flag)?;
                result = if *operation == RustAttribute::ALL {
                    match (result, value) {
                        (Condition::Known(false), _) | (_, Condition::Known(false)) => {
                            Condition::Known(false)
                        }
                        (Condition::Known(true), Condition::Known(true)) => Condition::Known(true),
                        _ => Condition::Unknown,
                    }
                } else {
                    match (result, value) {
                        (Condition::Known(true), _) | (_, Condition::Known(true)) => {
                            Condition::Known(true)
                        }
                        (Condition::Known(false), Condition::Known(false)) => {
                            Condition::Known(false)
                        }
                        _ => Condition::Unknown,
                    }
                };
                rest = rest.get(split.saturating_add(1)..).unwrap_or_default();
            }
            Some(result)
        }
        _ => None,
    }
}

/// Whether the attributes of a module item name `macro_use`, possibly under `cfg_attr`.
fn writes_macro_use(tokens: &scope::Tokens<'_>, symbol: &SyntaxSymbol) -> bool {
    tokens
        .range(ByteRange {
            start: symbol.range.start,
            end: symbol.item_range.start,
        })
        .is_some_and(|prefix| prefix.contains(&RustAttribute::MACRO_USE))
}

/// Whether an attribute of a module item, neither a `cfg` nor a `macro_use`, leaves the file
/// of the module and its macros alone: a lint, documentation or deprecation attribute, or
/// a `cfg_attr` that adds only such ones, through further `cfg_attr` too.
fn is_inert_attribute(attribute: &[&str]) -> bool {
    // Each step takes one attribute written inside the one before it.
    let mut pending = vec![attribute];
    while let Some(attribute) = pending.pop() {
        if let [RustAttribute::CFG_ATTR, "(", contents @ .., ")"] = attribute {
            let parts = split(contents);
            let Some((_, added)) = parts.as_deref().and_then(<[_]>::split_first) else {
                return false;
            };
            pending.extend_from_slice(added);
        } else if attribute.first() == Some(&RustAttribute::CFG) || !module_attribute(attribute) {
            return false;
        }
    }
    true
}

fn macro_use(
    tokens: &scope::Tokens<'_>,
    symbol: &SyntaxSymbol,
    library: bool,
    depth_max: usize,
) -> Option<bool> {
    let prefix = ByteRange {
        start: symbol.range.start,
        end: symbol.item_range.start,
    };
    let prefix = tokens.range(prefix)?;
    let mut input = prefix.as_slice();
    let mut imported = false;
    let mut condition = Condition::Known(true);
    while !input.is_empty() {
        let value = attribute(&mut input)?;
        if value == [RustAttribute::MACRO_USE] {
            if imported {
                return None;
            }
            imported = true;
        } else if let [RustAttribute::CFG, "(", predicate @ .., ")"] = value {
            condition = match (condition, cfg(predicate, library, depth_max)?) {
                (Condition::Known(false), _) | (_, Condition::Known(false)) => {
                    Condition::Known(false)
                }
                (Condition::Known(true), Condition::Known(true)) => Condition::Known(true),
                _ => Condition::Unknown,
            };
        } else if !is_inert_attribute(value) {
            return None;
        }
    }
    match condition {
        Condition::Known(false) => Some(false),
        Condition::Known(true) => Some(imported),
        Condition::Unknown if !imported => Some(false),
        Condition::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Condition, Scope, cfg};

    #[test]
    fn captured_literal_definition_callbacks_keep_original_ranges_and_refuse_changed_definitions() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::captured_literal_definition_callbacks_keep_original_ranges_and_refuse_changed_definitions").to_owned(),
            "1".to_owned(), "source".to_owned(),
        );

        let source = "macro_rules! crate_root { () => { unknown! {}; pub mod de; include!(\"generated.rs\"); }; }";
        let path = rift_core::ProjectPath::new("src/crate_root.rs").expect("original path");
        let facts = rift_syntax::SyntaxProvider::analyze(
            &rift_syntax::RustSyntaxProvider::default(),
            rift_syntax::SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            rift_syntax::SyntaxLimits::default(),
        )
        .expect("original definition")
        .into_facts();
        let file = super::SelectedFile {
            path: &path,
            source,
            syntax: &facts,
            identity: fixture_file_key_1.clone(),
        };
        let symbol = facts
            .symbols()
            .iter()
            .find(|symbol| symbol.kind == "macro")
            .expect("captured definition");
        let tokens = super::scope::Tokens::new(&file, None).expect("original bounded scanner");
        let mut rows = Vec::new();
        assert!(
            tokens
                .definition_modules(
                    symbol.item_range,
                    "crate_root",
                    |range, name, default_path, paths| {
                        rows.push(range);
                        assert_eq!(name, "de");
                        assert!(default_path && paths.is_empty());
                        assert_eq!(super::text_range(source, range), Some("mod de;"));
                        Some(())
                    }
                )
                .is_some()
        );
        assert_eq!(rows.len(), 1);
        assert!(
            tokens
                .definition_modules(symbol.item_range, "wrong", |_, _, _, _| panic!(
                    "wrong definition cannot call back"
                ))
                .is_none()
        );
        let changed = rift_syntax::ByteRange {
            start: symbol.item_range.start + 1,
            end: symbol.item_range.end,
        };
        assert!(
            tokens
                .definition_modules(changed, "crate_root", |_, _, _, _| panic!(
                    "changed range cannot call back"
                ))
                .is_none()
        );
    }

    fn definition_scope(source: &str, changed: Option<&str>) -> Scope {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::definition_scope").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(module_path!(), "::definition_scope").to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("src/crate_root.rs").expect("captured path");
        let document = rift_syntax::SyntaxProvider::analyze(
            &rift_syntax::RustSyntaxProvider::default(),
            rift_syntax::SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            rift_syntax::SyntaxLimits::default(),
        )
        .expect("original captured definition");
        let facts = document.into_facts();
        let file = super::SelectedFile {
            path: &path,
            source: changed.unwrap_or(source),
            syntax: &facts,
            identity: fixture_file_key_2.clone(),
        };
        let symbol = facts
            .symbols()
            .iter()
            .find(|symbol| symbol.kind == "macro")
            .expect("captured macro");
        let mut scope = Scope::default();
        let transparent = super::transparent_definition(source, symbol, &scope);
        scope.define(&file, symbol, transparent, Some(source));
        scope
    }

    #[test]
    fn a_macro_definition_keeps_its_file_across_clones_and_moved_items() {
        let source = "macro_rules! crate_root { () => { pub mod de; }; }";
        let scope = definition_scope(source, None);
        let cloned = scope.clone();
        assert_eq!(cloned.get("crate_root"), Some(&false));
        let path = cloned.definition("crate_root").expect("the definition");
        assert_eq!(path.as_str(), "src/crate_root.rs");
        assert!(scope.complete && cloned.complete);
        let moved = definition_scope(&format!("fn above() {{}}\n{source}"), None);
        assert_eq!(moved, scope);
    }

    #[test]
    fn captured_macro_definition_references_clear_on_rebinding_and_unknown_effects() {
        let source = "macro_rules! crate_root { () => { pub mod de; }; }";
        let mut scope = definition_scope(source, None);
        scope.insert("crate_root".to_owned(), false);
        assert!(scope.symbols["crate_root"].1.is_none());
        scope = definition_scope(source, None);
        scope.clear();
        assert!(scope.symbols.is_empty());
        assert!(!scope.complete);
        scope.insert("later".to_owned(), true);
        assert!(!scope.complete);
        assert_eq!(scope.get("later"), Some(&true));
    }

    #[test]
    fn captured_macro_definition_references_refuse_changed_source_and_keep_templates_opaque() {
        let source = "macro_rules! crate_root { () => { #[cfg(feature = \"std\")] mod de; include!(\"generated.rs\"); }; }";
        let scope = definition_scope(source, None);
        assert_eq!(scope.get("crate_root"), Some(&false));
        assert!(scope.symbols["crate_root"].1.is_some());
        let changed = definition_scope(source, Some("macro_rules! other { () => {}; }"));
        assert_eq!(changed.get("crate_root"), Some(&false));
        assert!(changed.symbols["crate_root"].1.is_none());
    }

    #[test]
    fn selected_library_test_predicate_keeps_other_configuration_unknown() {
        assert_eq!(cfg(&["test"], false, 20), Some(Condition::Unknown));
        assert_eq!(cfg(&["test"], true, 20), Some(Condition::Known(false)));
        assert_eq!(
            cfg(&["not", "(", "test", ")"], true, 20),
            Some(Condition::Known(true))
        );
        assert_eq!(
            cfg(&["feature", "=", "\"rt\""], true, 20),
            Some(Condition::Unknown)
        );
        assert_eq!(
            cfg(&["target_family", "=", "\"wasm\""], true, 20),
            Some(Condition::Unknown)
        );
        assert_eq!(
            cfg(
                &[
                    "all",
                    "(",
                    "test",
                    ",",
                    "target_family",
                    "=",
                    "\"wasm\"",
                    ")"
                ],
                true,
                20
            ),
            Some(Condition::Known(false))
        );
        assert_eq!(
            cfg(
                &[
                    "any",
                    "(",
                    "test",
                    ",",
                    "target_family",
                    "=",
                    "\"wasm\"",
                    ")"
                ],
                true,
                20
            ),
            Some(Condition::Unknown)
        );
        assert_eq!(
            cfg(&["all", "(", ")"], true, 20),
            Some(Condition::Known(true))
        );
        assert_eq!(
            cfg(&["any", "(", ")"], true, 20),
            Some(Condition::Known(false))
        );
        assert_eq!(cfg(&["not", "(", "test", ")"], true, 1), None);
        assert_eq!(
            cfg(&["all", "(", "test", ",", ",", "false", ")"], true, 20),
            None
        );
        assert_eq!(cfg(&["unknown", "!", "(", ")"], true, 20), None);
    }
}

fn child_path(name: &str, directory: &str, contains: impl Fn(&str) -> bool) -> Option<String> {
    let stem = if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    };
    let candidates = [format!("{stem}.rs"), format!("{stem}/mod.rs")];
    let mut admitted = candidates
        .into_iter()
        .filter(|path| contains(path.as_str()));
    let path = admitted.next()?;
    admitted.next().is_none().then_some(path)
}

/// The folder named after the module file at `path`, or the one a `mod.rs` lies in.
pub(super) fn child_directory(path: &str) -> &str {
    path.strip_suffix("/mod.rs")
        .or_else(|| path.strip_suffix(".rs"))
        .unwrap_or(path)
}

#[derive(Clone, Copy)]
enum Event<'a> {
    Symbol(&'a SyntaxSymbol),
    Invocation(&'a rift_syntax::MacroInvocation),
    Item(ByteRange),
}

impl Event<'_> {
    fn start(self) -> u64 {
        match self {
            Self::Symbol(symbol) => symbol.item_range.start,
            Self::Invocation((range, _, _)) => range.start,
            Self::Item(range) => range.start,
        }
    }
}

fn macro_export_attribute(file: &SelectedFile<'_>, range: ByteRange) -> bool {
    let Some(source) = text_range(file.source, range) else {
        return false;
    };
    let local = source.trim() == "#[macro_export(local_inner_macros)]";
    (source.trim() == "#[macro_export]" || local)
        && file.syntax.symbols().iter().any(|symbol| {
            symbol.kind == RustSymbolKind::MACRO
                && symbol.syntax_element_kind == Some(K::MACRO_DEFINITION)
                && (local || symbol.visibility.as_deref() == Some(RustKeyword::PUB))
                && symbol.range.start <= range.start
                && range.end <= symbol.item_range.start
        })
}

fn events<'a>(file: &'a SelectedFile<'a>) -> Vec<Event<'a>> {
    let mut events = file
        .syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.container.is_none()
                && [RustSymbolKind::MACRO, RustSymbolKind::MODULE].contains(&symbol.kind)
        })
        .map(Event::Symbol)
        .collect::<Vec<_>>();
    events.extend(
        file.syntax
            .macro_invocations()
            .into_iter()
            .flatten()
            .map(Event::Invocation),
    );
    if let Some((_, Some(children))) = file.syntax.scope().and_then(|rows| rows.first()) {
        for range in children {
            if macro_export_attribute(file, *range) {
                continue;
            }
            if events.iter().any(|event| match event {
                Event::Symbol(symbol) => symbol.item_range == *range,
                Event::Invocation((invocation, _, _)) => *invocation == *range,
                Event::Item(_) => false,
            }) {
                continue;
            }
            events.push(Event::Item(*range));
        }
    }
    events.sort_by_key(|event| event.start());
    events
}

/// The scopes before and after each module file whose macros a file imports, by its path.
type ImportedModules = BTreeMap<String, (Scope, Scope)>;

/// One of the two passes over the items of a file. An item gives both the same scope, or
/// refuses the file, so the second takes over what the first found in the modules below.
/// Reading them again in it would double the work with each level.
enum Pass<'modules> {
    Proof(&'modules mut ImportedModules),
    Result(ImportedModules),
}

struct Context<'a, 'configuration> {
    inventory: &'a Inventory<'a>,
    originals: &'a super::Originals<'a>,
    configurations: &'configuration super::configuration::Configurations<'a>,
    /// The paths read beside the file whose children the context finds.
    reads: &'configuration std::cell::RefCell<Reads>,
    depth_max: usize,
    library: bool,
    /// Whether the package's registry cfg-if dependency names `cfg_if::cfg_if` in this
    /// file: no module of the file takes the name `cfg_if`.
    registry_cfg_if: bool,
}

impl<'a> Context<'a, '_> {
    fn inline_children(
        &self,
        file: &SelectedFile<'_>,
        directory: &str,
        symbol: &SyntaxSymbol,
        scope: &Scope,
        tokens: &scope::Tokens<'_>,
        children: &mut Vec<Child>,
    ) {
        let mut pending = vec![(symbol, Vec::<String>::new(), scope.clone())];
        while let Some((parent, mut prefix, mut local)) = pending.pop() {
            let Some(name) = super::source_identifier(&parent.name) else {
                continue;
            };
            prefix.push(name);
            let Some(items) = file.syntax.scope().into_iter().flatten().find_map(|(place,items)| {
                            matches!(place,rift_syntax::ScopeRange::Inner(body) if Some(*body)==parent.body_range)
                                .then_some(items.as_ref()).flatten()
                        }) else {continue;};
            let subdir = prefix.join("/");
            let dir = if directory.is_empty() {
                subdir
            } else {
                format!("{directory}/{subdir}")
            };
            for &item in items {
                let symbols = file.syntax.symbols();
                let start = symbols.partition_point(|s| s.item_range.start < item.start);
                if let Some(child) = symbols.get(start).filter(|s| s.item_range == item) {
                    if child.body_range.is_some() && super::module_has_default_path(child) {
                        pending.push((child, prefix.clone(), local.clone()));
                        continue;
                    }
                    if child.kind == RustSymbolKind::MACRO {
                        let transparent = transparent_definition(file.source, child, &local);
                        local.define(
                            file,
                            child,
                            transparent,
                            self.originals.get(file.path.as_str()).map(|o| o.text),
                        );
                        continue;
                    }
                }
                if let Some(names) = tokens.inline_modules(item, &mut local, self.library) {
                    for (name, at) in names {
                        if let Some(path) = self.child_path(&name, &dir) {
                            let mut components = prefix.clone();
                            components.push(name);
                            children.push((ModuleFile::named(path), components, at));
                        }
                    }
                } else if tokens.effects(item, &mut local, self.library).is_none() {
                    local.clear();
                }
            }
        }
    }
    /// The file at `path`, read as a whole.
    fn read(&self, path: &str) -> Option<&'a SelectedFile<'a>> {
        self.reads.borrow_mut().content(path);
        self.inventory.get(path).copied()
    }

    /// Whether the inventory holds `path`.
    fn contains(&self, path: &str) -> bool {
        self.reads.borrow_mut().presence(path);
        self.inventory.contains_key(path)
    }

    fn child_path(&self, name: &str, directory: &str) -> Option<String> {
        child_path(name, directory, |path| self.contains(path))
    }
}

impl Context<'_, '_> {
    fn exports(
        &self,
        path: &str,
        directory: &str,
        mut scope: Scope,
        visiting: &mut BTreeSet<String>,
    ) -> Option<Scope> {
        if visiting.len() >= self.depth_max || !visiting.insert(path.to_owned()) {
            return None;
        }
        let result = (|| {
            let file = self.read(path)?;
            if !self
                .originals
                .get(path)
                .is_some_and(|original| original.holds(file))
                || !super::source_is_valid(file)
                || file.syntax.macro_invocations().is_none()
            {
                return None;
            }
            let configuration = self.configurations.file(path);
            let mut tokens = scope::Tokens::new(file, Some(&configuration))?;
            let mut proof = scope.clone();
            let mut modules = ImportedModules::new();
            let pass = Pass::Proof(&mut modules);
            self.file_exports((path, directory), &mut proof, visiting, &tokens, pass)?;
            tokens.complete &= proof.complete;
            let pass = Pass::Result(modules);
            self.file_exports((path, directory), &mut scope, visiting, &tokens, pass)
        })();
        visiting.remove(path);
        result.map(|()| scope)
    }

    fn tokens<'a>(
        &self,
        file: &'a SelectedFile<'a>,
        directory: &str,
        scope: &Scope,
    ) -> Option<scope::Tokens<'a>> {
        let configuration = self.configurations.file(file.path.as_str());
        let mut tokens = scope::Tokens::new(file, Some(&configuration));
        if let Some(tokens) = tokens.as_mut() {
            let mut proof = scope.clone();
            let mut visiting = BTreeSet::new();
            visiting.insert(file.path.as_str().to_owned());
            let complete = self
                .file_exports(
                    (file.path.as_str(), directory),
                    &mut proof,
                    &mut visiting,
                    tokens,
                    Pass::Proof(&mut ImportedModules::new()),
                )
                .is_some()
                && proof.complete;
            tokens.complete &= complete;
        }
        tokens
    }

    /// Applies a module item's `macro_use` to the textual scope after it. A module that
    /// may import macros, under `cfg_attr` too, adds the prelude macros it exports, or
    /// every prelude macro when its exports are not proved.
    fn import_module(
        &self,
        file: &SelectedFile<'_>,
        symbol: &SyntaxSymbol,
        child: Option<&ModuleFile>,
        tokens: Option<&scope::Tokens<'_>>,
        scope: &mut Scope,
    ) {
        let imported =
            tokens.and_then(|tokens| macro_use(tokens, symbol, self.library, self.depth_max));
        let possible = imported == Some(true)
            || (imported.is_none()
                && tokens.is_some_and(|tokens| writes_macro_use(tokens, symbol)));
        let exports = possible
            .then(|| {
                child.and_then(|child| {
                    self.exports(
                        &child.path,
                        child.directory(),
                        scope.clone(),
                        &mut BTreeSet::new(),
                    )
                })
            })
            .flatten();
        let prelude = match (&exports, child, symbol.body_range) {
            (Some(exported), ..) => exported.prelude,
            (None, None, Some(body)) => defined_prelude(file, body),
            (None, ..) => RustPreludeMacros::ALL,
        };
        match exports {
            Some(exported) if imported == Some(true) => *scope = exported,
            _ if imported != Some(false) => scope.clear(),
            _ => {}
        }
        if possible {
            scope.prelude.insert(prelude);
        }
    }

    fn definition_children(
        &self,
        file: &SelectedFile<'_>,
        invocation: ByteRange,
        name: &str,
        directory: &str,
        scope: (&Scope, &mut Vec<Export>),
        tokens: &scope::Tokens<'_>,
    ) -> Option<Vec<Child>> {
        let (scope, exports) = scope;
        if !tokens.empty_invocation(invocation, name) {
            return None;
        }
        let path = scope.definition(name)?;
        let defining = self.read(path.as_str())?;
        if !self
            .originals
            .get(path.as_str())
            .is_some_and(|original| original.holds(defining))
            || !defining.syntax.symbols().iter().any(|symbol| {
                symbol.name == name
                    && valid_definition(defining, symbol.item_range)
                    && symbol.kind == RustSymbolKind::MACRO
                    && symbol.syntax_element_kind == Some(K::MACRO_DEFINITION)
            })
            || path.as_str().rsplit_once('/').map(|(parent, _)| parent)
                != file
                    .path
                    .as_str()
                    .rsplit_once('/')
                    .map(|(parent, _)| parent)
        {
            return None;
        }
        let configuration = self.configurations.file(path.as_str());
        let definition = scope::Tokens::new(defining, Some(&configuration))?;
        let mut symbols = defining
            .syntax
            .symbols()
            .iter()
            .filter(|symbol| symbol.name == name && symbol.kind == RustSymbolKind::MACRO);
        let symbol = symbols.next()?;
        if symbols.next().is_some() {
            return None;
        }
        definition.definition_prefix(ByteRange {
            start: symbol.range.start,
            end: symbol.item_range.start,
        })?;
        let mut requested = Vec::new();
        let mut children = Vec::new();
        let mut incomplete = scope.clone();
        incomplete.clear();
        let range = symbol.item_range;
        definition.definition_items(
            range,
            name,
            &mut |module, name, default_path, paths| {
                if module.start < range.start || module.end > range.end {
                    return None;
                }
                let mut candidates = Vec::new();
                if default_path && let Some(path) = self.child_path(name, directory) {
                    candidates.push(ModuleFile::named(path));
                }
                let parent = file
                    .path
                    .as_str()
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent);
                for path in paths {
                    let candidate = if parent.is_empty() {
                        path.as_str().to_owned()
                    } else {
                        format!("{parent}/{}", path.as_str())
                    };
                    if rift_core::ProjectPath::new(candidate.as_str()).is_ok()
                        && self.contains(candidate.as_str())
                    {
                        candidates.push(ModuleFile {
                            path: candidate,
                            written: true,
                        });
                    }
                }
                candidates.sort();
                candidates.dedup_by(|next, before| next.path == before.path);
                if let [child] = candidates.as_slice() {
                    children.push((child.clone(), vec![name.to_owned()], incomplete.clone()));
                }
                Some(())
            },
            &mut |range, name, target| {
                requested.push((path.clone(), range, name, target, None));
                Some(())
            },
        )?;
        exports.extend(requested);
        Some(children)
    }

    fn file_exports(
        &self,
        (path, directory): (&str, &str),
        scope: &mut Scope,
        visiting: &mut BTreeSet<String>,
        tokens: &scope::Tokens<'_>,
        mut pass: Pass<'_>,
    ) -> Option<()> {
        let file = self.read(path)?;
        let validate = matches!(pass, Pass::Result(_));
        for event in events(file) {
            match event {
                Event::Symbol(symbol) if symbol.kind == RustSymbolKind::MACRO => {
                    let transparent = transparent_definition(file.source, symbol, scope);
                    scope.define(
                        file,
                        symbol,
                        transparent,
                        self.originals.get(path).map(|original| original.text),
                    );
                }
                Event::Symbol(symbol)
                    if macro_use(tokens, symbol, self.library, self.depth_max)? =>
                {
                    if !super::module_has_default_path(symbol) || symbol.body_range.is_some() {
                        return None;
                    }
                    let path = self.child_path(&symbol.name, directory)?;
                    *scope = match &mut pass {
                        Pass::Proof(modules) => {
                            // Two such items of one name are no valid Rust, and a file read
                            // under two scopes on each level would take exponential time.
                            if modules.contains_key(&path) {
                                return None;
                            }
                            let before = scope.clone();
                            let directory = child_directory(&path);
                            let after = self.exports(&path, directory, before.clone(), visiting)?;
                            modules.insert(path, (before, after.clone()));
                            after
                        }
                        Pass::Result(modules) => {
                            let (before, after) = modules.remove(&path)?;
                            debug_assert_eq!(before, *scope, "both passes reach one scope");
                            after
                        }
                    };
                }
                Event::Invocation((range, _, children)) => {
                    children.as_ref()?;
                    if validate {
                        tokens.item(*range, scope, self.library)?;
                    } else {
                        tokens.effects(*range, scope, self.library)?;
                    }
                }
                Event::Item(range) => {
                    tokens.written_item(range, scope, self.library, validate)?;
                }
                Event::Symbol(_) => {}
            }
        }
        Some(())
    }
}

fn invocation_name(source: &str, range: ByteRange) -> Option<&str> {
    text_range(source, range)
        .and_then(|source| source.split_once('!'))
        .map(|(name, _)| name.trim())
        .filter(|name| super::crate_name_is_valid(name))
}

pub(super) type Export = (
    rift_core::ProjectPath,
    ByteRange,
    String,
    Vec<String>,
    Option<ByteRange>,
);

pub(super) fn standard_static_sites(
    file: &SelectedFile<'_>,
    configuration: &super::configuration::Configuration<'_>,
    scope: &Scope,
    library: bool,
) -> BTreeSet<ByteRange> {
    scope::Tokens::new(file, Some(configuration))
        .and_then(|mut tokens| tokens.verified_thread_locals(file, scope, library))
        .unwrap_or_default()
}

/// The child module files of `file` with their textual scopes, and the prelude macros
/// that textual definitions replace by the end of `file`.
pub(super) fn children<'a>(
    file: &'a SelectedFile<'a>,
    directory: &str,
    inventory: &'a Inventory<'a>,
    originals: &'a super::Originals<'a>,
    scope: (
        Scope,
        &mut std::collections::BTreeSet<ByteRange>,
        &mut Vec<Export>,
        &mut Vec<Conditioned<'a>>,
    ),
    limits: rift_syntax::SyntaxLimits,
    (library, ordinary, configurations, reads): (
        bool,
        &[super::ChildModulePath],
        &super::configuration::Configurations<'_>,
        &std::cell::RefCell<Reads>,
    ),
) -> (Vec<Child>, RustPreludeMacros) {
    let (mut scope, admitted, exports, conditioned) = scope;
    let configuration = configurations.file(file.path.as_str());
    // An ordinary use binds this file module. Its children need their own import.
    scope.registry_cfg_if = false;
    let registry_cfg_if = configuration.registry_cfg_if() && allows_registry_path(file.syntax);
    let context = Context {
        inventory,
        originals,
        configurations,
        reads,
        depth_max: limits.syntax_depth_max(),
        library,
        registry_cfg_if,
    };
    // Keyed by the declaring item: alternative `mod` items of one name each keep their file.
    let direct = ordinary
        .iter()
        .filter(|(_, local, _)| local.len() == 1)
        .map(|(path, local, item)| (*item, (path, local)))
        .collect::<BTreeMap<_, _>>();
    // Files declared inside inline modules inherit the textual scope at their module.
    let mut nested = nested_paths(ordinary);
    let mut children = Vec::new();
    let tokens = context.tokens(file, directory, &scope);
    if file.syntax.macro_invocations().is_none() || tokens.is_none() {
        scope.clear();
    }
    // The cfg-if macro import leaves of the file, read once for its top-level use items.
    let cfg_if_imports = if registry_cfg_if {
        cfg_if_macro_imports(file)
    } else {
        Vec::new()
    };
    for event in events(file) {
        match event {
            Event::Symbol(symbol) if symbol.kind == RustSymbolKind::MACRO => {
                let transparent = transparent_definition(file.source, symbol, &scope);
                let original = originals
                    .get(file.path.as_str())
                    .map(|original| original.text);
                scope.define(file, symbol, transparent, original);
            }
            Event::Symbol(symbol) => {
                let child = direct.get(&symbol.item_range).copied();
                if let Some((path, local)) = child {
                    children.push((path.clone(), local.clone(), scope.clone()));
                }
                nested_children(file, symbol, &scope, &mut nested, &mut children);
                if let Some(tokens) = tokens.as_ref()
                    && symbol.body_range.is_some()
                    && super::module_has_default_path(symbol)
                {
                    context.inline_children(file, directory, symbol, &scope, tokens, &mut children);
                }
                let child = child.map(|(child, _)| child);
                context.import_module(file, symbol, child, tokens.as_ref(), &mut scope);
            }
            Event::Invocation(invocation) => context.invocation_children(
                (file, directory, &configuration),
                invocation,
                tokens.as_ref(),
                (&mut scope, admitted, exports, conditioned),
                &mut children,
            ),
            Event::Item(range) => {
                let registry_import = registry_cfg_if
                    && scope.complete
                    && !scope.contains_key(RustMacroName::CFG_IF)
                    && tokens
                        .as_ref()
                        .and_then(|tokens| tokens.range(range))
                        .is_some_and(|item| item.first() == Some(&RustKeyword::USE))
                    && cfg_if_imports
                        .iter()
                        .any(|path| range.start <= path.start && path.end <= range.end)
                    && configuration.admitted(file.syntax, file.source, range) == Some(true);
                context.item(
                    (file, &configuration),
                    range,
                    (tokens.as_ref(), ordinary),
                    &mut scope,
                );
                if registry_import && scope.complete {
                    scope.registry_cfg_if = true;
                }
            }
        }
    }
    children.extend(
        nested
            .into_iter()
            .flatten()
            .map(|(_, path, local)| (path.clone(), local.clone(), Scope::default())),
    );
    (children, scope.prelude)
}

type Nested<'a> = Option<(ByteRange, &'a ModuleFile, &'a Vec<String>)>;

/// The files declared inside inline modules, keyed by their declaring item.
fn nested_paths(ordinary: &[super::ChildModulePath]) -> Vec<Nested<'_>> {
    ordinary
        .iter()
        .filter(|(_, local, _)| local.len() > 1)
        .map(|(path, local, item)| Some((*item, path, local)))
        .collect()
}

/// Queues the files declared inside the inline module `symbol` with the prelude macros
/// of the textual scope at their declaration.
fn nested_children(
    file: &SelectedFile<'_>,
    symbol: &SyntaxSymbol,
    scope: &Scope,
    nested: &mut [Nested<'_>],
    children: &mut Vec<Child>,
) {
    for entry in nested {
        if let Some((item, path, local)) =
            entry.take_if(|(item, ..)| symbol.item_range.encloses(*item))
        {
            let prelude = scope.prelude_macros().union(defined_prelude(
                file,
                ByteRange {
                    start: symbol.item_range.start,
                    end: item.start,
                },
            ));
            children.push((path.clone(), local.clone(), Scope::textual(prelude)));
        }
    }
}

/// Prelude macros that the items of `file` within `range` bring into textual scope:
/// macro definitions by name, and every prelude macro for a body-less `macro_use`
/// module, whose exports this query does not prove. Symbols are sorted by item start,
/// so one range query finds them.
fn defined_prelude(file: &SelectedFile<'_>, range: ByteRange) -> RustPreludeMacros {
    let symbols = file.syntax.symbols();
    let first = symbols.partition_point(|symbol| symbol.item_range.start < range.start);
    let mut prelude = RustPreludeMacros::NONE;
    for symbol in symbols[first..]
        .iter()
        .take_while(|symbol| symbol.item_range.start < range.end)
    {
        if symbol.kind == RustSymbolKind::MACRO {
            prelude.insert(RustPreludeMacros::named(&symbol.name));
        } else if symbol.kind == RustSymbolKind::MODULE
            && symbol.body_range.is_none()
            && imports_macros(file, symbol)
        {
            return RustPreludeMacros::ALL;
        }
    }
    prelude
}

/// Whether the attributes of a module item name `macro_use`, possibly under `cfg_attr`,
/// or cannot be read.
fn imports_macros(file: &SelectedFile<'_>, symbol: &SyntaxSymbol) -> bool {
    let prefix = ByteRange {
        start: symbol.range.start,
        end: symbol.item_range.start,
    };
    file.syntax
        .syntax_limits()
        .and_then(|limits| chain::token_texts(file.source, prefix, limits))
        .is_none_or(|tokens| tokens.contains(&RustAttribute::MACRO_USE))
}

fn top_level(file: &SelectedFile<'_>, range: ByteRange) -> bool {
    file.syntax
        .scope()
        .and_then(|scope| scope.first())
        .and_then(|(_, children)| children.as_ref())
        .is_some_and(|children| children.contains(&range))
}

/// Whether a name of the file module may come before the extern prelude crate `cfg_if` at
/// `range`, as a name bound in the module does in edition 2018 and later: a named `use` or
/// `use .. as cfg_if` other than the import of the cfg-if macro or crate itself, an
/// `extern crate .. as cfg_if`, or a glob import, whose names are unknown. Missing facts
/// count as such a name.
pub(super) fn allows_registry_path(syntax: &rift_syntax::SyntaxFacts) -> bool {
    !syntax.symbols().iter().any(|symbol| {
        symbol.container.is_none()
            && symbol.name == RustMacroName::CFG_IF
            && symbol.kind == RustSymbolKind::MODULE
    })
}

pub(super) fn binds_cfg_if(
    syntax: &rift_syntax::SyntaxFacts,
    source: &str,
    range: ByteRange,
) -> bool {
    let Some(facts) = syntax.static_facts() else {
        return true;
    };
    let encloses = |scope: ByteRange| scope.start <= range.start && range.end <= scope.end;
    facts
        .rust_uses()
        .iter()
        .any(|imported| imported.glob && imported.scope.encloses(range))
        || facts.bindings().iter().any(|binding| {
            let named = text_range(source, binding.name).is_none_or(|name| {
                name.strip_prefix("r#").unwrap_or(name) == RustMacroName::CFG_IF
            });
            named
                && encloses(binding.scope)
                && match binding.kind {
                    // The cfg-if crate's macro import binds only the macro namespace, and a
                    // group's `self` binds the crate `cfg_if` itself.
                    rift_syntax::StaticBindingKind::RustUse { path } => {
                        !names_cfg_if(syntax, source, path, true)
                    }
                    rift_syntax::StaticBindingKind::RustExternCrate { .. } => true,
                    _ => false,
                }
        })
}

/// The use leaves of `file` that import the cfg-if macro under its own name, alone or
/// inside a group.
fn cfg_if_macro_imports(file: &SelectedFile<'_>) -> Vec<ByteRange> {
    file.syntax.static_facts().map_or_else(Vec::new, |facts| {
        facts
            .bindings()
            .iter()
            .filter_map(|binding| match binding.kind {
                rift_syntax::StaticBindingKind::RustUse { path }
                    if text_range(file.source, binding.name) == Some(RustMacroName::CFG_IF)
                        && names_cfg_if(file.syntax, file.source, path, false) =>
                {
                    Some(path)
                }
                _ => None,
            })
            .collect()
    })
}

/// Whether the use leaf at `leaf` of `file`, read with the prefixes of its enclosing groups,
/// is `cfg_if::cfg_if` or `::cfg_if::cfg_if`, as in `use cfg_if::{self, cfg_if};`. With
/// `itself`, the group's `self` that names the crate `cfg_if` counts too, as do `use cfg_if;`
/// and `use ::cfg_if;`.
fn names_cfg_if(
    syntax: &rift_syntax::SyntaxFacts,
    source: &str,
    leaf: ByteRange,
    itself: bool,
) -> bool {
    let Some(imported) = syntax.static_facts().and_then(|facts| {
        facts
            .rust_uses()
            .iter()
            .find(|imported| imported.range == leaf && !imported.glob)
    }) else {
        return false;
    };
    let mut written = Vec::new();
    for (index, part) in imported.path.iter().enumerate() {
        let Some(part) = text_range(source, *part).and_then(tokens) else {
            return false;
        };
        if index > 0 {
            written.extend([":", ":"]);
        }
        written.extend(part);
    }
    match written.as_slice() {
        [RustMacroName::CFG_IF, ":", ":", last]
        | [":", ":", RustMacroName::CFG_IF, ":", ":", last] => {
            *last == RustMacroName::CFG_IF || (itself && *last == RustKeyword::SELF_VALUE)
        }
        [RustMacroName::CFG_IF] | [":", ":", RustMacroName::CFG_IF] => itself,
        _ => false,
    }
}

impl Context<'_, '_> {
    fn invocation_children<'a>(
        &self,
        (file, directory, configuration): (
            &SelectedFile<'_>,
            &str,
            &super::configuration::Configuration<'_>,
        ),
        (range, modules, direct): &rift_syntax::MacroInvocation,
        tokens: Option<&scope::Tokens<'a>>,
        (scope, admitted, exports, conditioned): (
            &mut Scope,
            &mut BTreeSet<ByteRange>,
            &mut Vec<Export>,
            &mut Vec<Conditioned<'a>>,
        ),
        children: &mut Vec<Child>,
    ) {
        if tokens.is_some_and(|tokens| tokens.compile_error(*range, scope, self.library)) {
            return;
        }
        let name = invocation_name(file.source, *range);
        if name.is_none_or(|name| scope.get(name) != Some(&true)) {
            if let Some(name) = name
                && direct.is_some()
                && let Some(literal) = tokens.and_then(|tokens| {
                    self.definition_children(
                        file,
                        *range,
                        name,
                        directory,
                        (scope, exports),
                        tokens,
                    )
                })
            {
                children.extend(literal);
            }
            // The crate path names the registry chain whatever textual macros are in scope.
            // Its relative form reaches the extern prelude only when no name of the file
            // module comes first.
            let qualified = name.is_none()
                && self.registry_cfg_if
                && tokens
                    .and_then(|tokens| tokens.range(*range))
                    .is_some_and(|invocation| {
                        chain::registry_path(&invocation).is_some()
                            && (invocation.starts_with(&[":", ":"])
                                || !binds_cfg_if(file.syntax, file.source, *range))
                    });
            let chain_name = if qualified {
                Some(RustMacroName::CFG_IF)
            } else {
                name
            };
            if let Some(name) = chain_name
                && let Some(tokens) = tokens
            {
                let declared = (&mut *children, &mut *conditioned);
                let registry = (scope.registry_cfg_if || qualified)
                    && configuration.admitted(file.syntax, file.source, *range) == Some(true)
                    && top_level(file, *range);
                if (registry || !qualified)
                    && self.chain_children(
                        (*range, name, directory),
                        scope,
                        tokens,
                        declared,
                        registry,
                        (file, configuration),
                    )
                {
                    return;
                }
            }
            scope.clear();
            return;
        }
        let complete = tokens.zip(direct.as_ref()).is_some_and(|(tokens, _)| {
            tokens
                .item_modules(*range, scope, self.library, modules, |range, scope| {
                    let name = text_range(file.source, range)
                        .and_then(|item| item.strip_prefix(RustKeyword::MOD))
                        .and_then(|item| item.strip_suffix(';'))
                        .map(str::trim)
                        .filter(|name| super::crate_name_is_valid(name));
                    if let Some(name) = name
                        && let Some(path) = self.child_path(name, directory)
                    {
                        let child = ModuleFile::named(path);
                        children.push((child, vec![name.to_owned()], scope.clone()));
                    }
                    Some(())
                })
                .is_some()
        });
        if complete {
            admitted.insert(*range);
        } else {
            scope.clear();
        }
    }

    /// Adds the module files of a conditional item chain invocation to `children`, and
    /// each with its branch condition to `conditioned`.
    fn chain_children<'a>(
        &self,
        (invocation, name, directory): (ByteRange, &str, &str),
        scope: &mut Scope,
        tokens: &scope::Tokens<'a>,
        (children, conditioned): (&mut Vec<Child>, &mut Vec<Conditioned<'a>>),
        registry: bool,
        selection: (&SelectedFile<'_>, &super::configuration::Configuration<'_>),
    ) -> bool {
        let modules = if registry && name == RustMacroName::CFG_IF {
            tokens
                .range(invocation)
                .and_then(|invocation| {
                    // A crate path names the same macro; the chain starts at its last segment.
                    let named = chain::registry_path(&invocation).unwrap_or(&invocation);
                    chain::modules(named, self.depth_max)
                })
                .map(|modules| (modules, chain::ScopeAfter::Unknown))
        } else {
            self.chain(invocation, name, scope, tokens, selection)
        };
        let Some((modules, certainty)) = modules else {
            return false;
        };
        let checked = self.chain_scope((name, directory), (&modules, certainty), scope);
        let preserved = checked.is_some();
        let inherited = checked.unwrap_or_else(|| {
            let mut unknown = scope.clone();
            unknown.clear();
            unknown
        });
        if preserved {
            *scope = inherited.clone();
        }
        for (module, condition) in modules {
            if let Some(path) = self.child_path(module, directory) {
                let child = ModuleFile::named(path.clone());
                children.push((child, vec![module.to_owned()], inherited.clone()));
                conditioned.push((path, condition));
            }
        }
        preserved
    }

    fn chain_scope(
        &self,
        (name, directory): (&str, &str),
        (modules, certainty): (&chain::ModuleBranches<'_>, chain::ScopeAfter),
        scope: &Scope,
    ) -> Option<Scope> {
        let (mut bindings, globs) = match certainty {
            chain::ScopeAfter::CheckedImports(bindings) => (bindings, BTreeSet::new()),
            chain::ScopeAfter::CheckedSiblingGlobs { bindings, modules } => (bindings, modules),
            chain::ScopeAfter::Unknown => return None,
        };
        for (module, _) in modules {
            let path = self.child_path(module, directory)?;
            let child = self.read(path.as_str())?;
            if !self.outline_keeps_macro_scope(child) {
                return None;
            }
            if globs.contains(*module) {
                let configuration = self.configurations.file(child.path.as_str());
                let mut tokens =
                    scope::Tokens::with_capture(child, Some(name), Some(&configuration))?;
                bindings.extend(tokens.outward_bindings(child, Some(name), scope, self.library)?);
            }
        }
        if !globs.is_empty() && bindings.contains(name) {
            return None;
        }
        let mut inherited = scope.clone();
        for binding in bindings {
            inherited.insert(binding, false);
        }
        Some(inherited)
    }

    fn ordinary_sibling_glob(
        &self,
        (file, configuration): (&SelectedFile<'_>, &super::configuration::Configuration<'_>),
        ordinary: &[super::ChildModulePath],
        (range, mut input): (ByteRange, &[&str]),
        tokens: &scope::Tokens<'_>,
        scope: &mut Scope,
    ) -> Option<()> {
        if !scope.complete {
            return None;
        }
        scope::visibility(&mut input)?;
        let [
            RustKeyword::USE,
            RustKeyword::SELF_VALUE,
            ":",
            ":",
            module,
            ":",
            ":",
            "*",
            ";",
        ] = input
        else {
            return None;
        };
        if tokens.configured_item(range, Some(configuration)) != Some(true)
            || !self.outline_keeps_macro_scope(file)
        {
            return None;
        }
        let child =
            self.ordinary_glob_target((file, configuration), ordinary, range, module, tokens)?;
        let child_configuration = self.configurations.file(child.path.as_str());
        let limits = child.syntax.syntax_limits()?;
        let mut captured = Vec::new();
        let mut selected = None;
        for (invocation, _, items) in child.syntax.macro_invocations()? {
            // The outward pass below checks the standard `thread_local` macro.
            if chain::token_texts(child.source, *invocation, limits).is_some_and(|tokens| {
                scope::thread_local_statics(&tokens, self.depth_max).is_some()
            }) {
                continue;
            }
            items.as_ref()?;
            let name = invocation_name(child.source, *invocation)?;
            if selected.is_some_and(|prior| prior != name) {
                return None;
            }
            selected = Some(name);
            captured.push(*invocation);
        }
        let mut child_tokens =
            scope::Tokens::with_capture(child, selected, Some(&child_configuration))?;
        // The child is charged by the tokens it holds, not its byte length.
        tokens.charge(child_tokens.visited())?;
        if let Some(name) = selected {
            for invocation in &captured {
                let original = child_tokens.range(*invocation)?;
                let body = chain::invocation_body(&original)?;
                let (predicate, _) = chain::captured_predicate_body(body)?;
                child_tokens.charge(predicate.len().checked_mul(self.depth_max)?)?;
                child_configuration.condition(predicate)?;
                // The definition and original selected predicate must be checked.
                // The complete outward pass below checks the admitted item effects.
                self.chain(
                    *invocation,
                    name,
                    scope,
                    &child_tokens,
                    (child, &child_configuration),
                )?;
            }
        }
        let bindings = child_tokens.outward_bindings(child, selected, scope, self.library)?;
        if bindings.iter().any(|name| {
            scope.definition(name).is_some()
                || scope.get(name) == Some(&true)
                || (name == RustMacroName::CFG_IF && scope.registry_cfg_if)
        }) {
            return None;
        }
        for name in bindings {
            scope.insert(name, false);
        }
        Some(())
    }

    fn ordinary_glob_target<'a>(
        &'a self,
        (file, configuration): (&SelectedFile<'_>, &super::configuration::Configuration<'_>),
        ordinary: &[super::ChildModulePath],
        occurrence: ByteRange,
        name: &str,
        tokens: &scope::Tokens<'_>,
    ) -> Option<&'a SelectedFile<'a>> {
        let symbols = file.syntax.symbols();
        tokens.charge(symbols.len().checked_add(ordinary.len())?)?;
        let mut selected = None;
        for symbol in symbols.iter().filter(|symbol| {
            symbol.container.is_none()
                && symbol.kind == RustSymbolKind::MODULE
                && symbol.name == name
        }) {
            match configuration.admitted(file.syntax, file.source, symbol.item_range)? {
                false => {}
                true if selected.is_none() && symbol.item_range.end <= occurrence.start => {
                    selected = Some(symbol);
                }
                true => return None,
            }
        }
        let symbol = selected?;
        if symbol.syntax_element_kind != Some(K::MOD_ITEM)
            || symbol.body_range.is_some()
            || !super::module_has_default_path(symbol)
            || macro_use(tokens, symbol, self.library, self.depth_max) != Some(false)
        {
            return None;
        }
        let mut targets = ordinary
            .iter()
            .filter(|(_, local, item)| *item == symbol.item_range && local.as_slice() == [name]);
        let (target, _, _) = targets.next()?;
        if targets.next().is_some() {
            return None;
        }
        let child = self.read(target.path.as_str())?;
        self.outline_keeps_macro_scope(child).then_some(child)
    }

    fn outline_keeps_macro_scope(&self, file: &SelectedFile<'_>) -> bool {
        if !self
            .originals
            .get(file.path.as_str())
            .is_some_and(|original| original.holds(file))
            || file.syntax.left_out_declaration_count() != 0
        {
            return false;
        }
        let Some(limits) = file.syntax.syntax_limits() else {
            return false;
        };
        // The module's own inner attributes can introduce outer macro bindings even
        // though its written outline has neither an attribute nor a changed path.
        file.syntax
            .rust_inner_attribute_ranges(file.source)
            .is_some_and(|attributes| {
                attributes.iter().all(|&attribute| {
                    chain::token_texts(file.source, attribute, limits).is_some_and(|tokens| {
                        let ["#", "!", "[", attribute @ .., "]"] = tokens.as_slice() else {
                            return false;
                        };
                        cfg_attribute(attribute)
                            || matches!(
                                attribute,
                                [
                                    RustAttribute::DOC
                                        | RustAttribute::ALLOW
                                        | RustAttribute::WARN
                                        | RustAttribute::DENY
                                        | RustAttribute::FORBID
                                        | RustAttribute::EXPECT,
                                    ..
                                ]
                            )
                    })
                })
            })
    }

    /// The modules of an invocation of `name` when its definition in scope is the
    /// conditional item chain or forwards one captured predicate to unchanged items.
    fn chain<'a>(
        &self,
        invocation: ByteRange,
        name: &str,
        scope: &Scope,
        tokens: &scope::Tokens<'a>,
        (file, configuration): (&SelectedFile<'_>, &super::configuration::Configuration<'_>),
    ) -> Option<chain::CheckedBranches<'a>> {
        let path = scope.definition(name)?;
        let defining = self.read(path.as_str())?;
        let limits = defining.syntax.syntax_limits()?;
        let mut symbols = defining
            .syntax
            .symbols()
            .iter()
            .filter(|symbol| symbol.name == name && symbol.kind == RustSymbolKind::MACRO);
        let symbol = symbols.next()?;
        let range = symbol.item_range;
        if symbols.next().is_some()
            || symbol.syntax_element_kind != Some(K::MACRO_DEFINITION)
            || !self
                .originals
                .get(path.as_str())
                .is_some_and(|original| original.holds(defining))
            || !valid_definition(defining, range)
        {
            return None;
        }
        let definition = chain::token_texts(defining.source, range, limits)?;
        if chain::is_captured_predicate_definition(&definition, name) {
            let defining_configuration = self.configurations.file(path.as_str());
            if defining_configuration.admitted(defining.syntax, defining.source, range)
                != Some(true)
                || configuration.admitted(file.syntax, file.source, invocation) != Some(true)
            {
                return None;
            }
            if symbol.range.start != range.start {
                let prefix = ByteRange {
                    start: symbol.range.start,
                    end: range.start,
                };
                if defining.path == file.path {
                    tokens.definition_prefix(prefix)?;
                } else {
                    scope::Tokens::new(defining, Some(&defining_configuration))?
                        .definition_prefix(prefix)?;
                }
            }
            chain::captured_predicate_modules(
                &tokens.range(invocation)?,
                self.depth_max,
                |predicate| configuration.condition(predicate),
            )
        } else if chain::is_definition(&definition, name, limits) {
            chain::modules(&tokens.range(invocation)?, self.depth_max)
                .map(|modules| (modules, chain::ScopeAfter::Unknown))
        } else {
            None
        }
    }

    fn item(
        &self,
        (file, configuration): (&SelectedFile<'_>, &super::configuration::Configuration<'_>),
        range: ByteRange,
        (tokens, ordinary): (Option<&scope::Tokens<'_>>, &[super::ChildModulePath]),
        scope: &mut Scope,
    ) {
        if tokens.is_some_and(|tokens| tokens.inert_item(range)) {
            return;
        }
        if let Some(tokens) = tokens
            && let Some(item) = tokens.range(range)
            && self
                .ordinary_sibling_glob(
                    (file, configuration),
                    ordinary,
                    (range, &item),
                    tokens,
                    scope,
                )
                .is_some()
        {
            return;
        }
        if tokens
            .and_then(|tokens| tokens.written_item(range, scope, self.library, true))
            .is_none()
        {
            scope.clear();
        }
    }
}
