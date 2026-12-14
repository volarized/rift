//! Checks authored signatures and statics against complete selected Rust foreign declarations.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{FileDigest, ProjectPath, SourceRange};
use rift_protocol::{
    index::{PackagePublication, PackageSourceUnit, PackageSymbol},
    read::{SourceKind, SymbolFqdn, SymbolKind},
};
use rift_syntax::{
    ByteRange, RustAttribute, RustGrammarSyntaxKind as K, RustKeyword, RustModulePath,
    RustSymbolKind, SyntaxDocument, SyntaxElement, SyntaxLimits,
};

pub(super) use super::RustLspForeignDeclarationRole as Role;
use super::{
    Candidate, Definition, ItemKind, RustLspMacroSite, parse, range, same_source, text_at,
    variant_fields::{Token, TokenGroups},
};

/// A complete emitted foreign function signature or static declaration.
struct Signature<'source> {
    words: Vec<&'source str>,
    role: Role,
    name: usize,
    parameters: Vec<usize>,
    visibility: Option<String>,
}

/// Index of the name a `fn`, `static` or `static mut` keyword introduces, with its role.
fn declared_name<'a>(
    texts: impl Fn(usize) -> Option<&'a str>,
    keyword: usize,
) -> Option<(Role, usize)> {
    let text = texts(keyword)?;
    if RustKeyword::Fn.matches(text) {
        return Some((Role::Function, keyword + 1));
    }
    if !RustKeyword::Static.matches(text) {
        return None;
    }
    let next = keyword + 1;
    Some((
        Role::Static,
        if texts(next).is_some_and(|word| RustKeyword::Mut.matches(word)) {
            next + 1
        } else {
            next
        },
    ))
}

/// Each original signature or static has exactly the same tokens as a parsed emitted
/// declaration. Delimiters and separators belonging to the invocation are excluded.
pub(super) fn candidates(
    path: &ProjectPath,
    original: &str,
    invocation: SourceRange,
    expansion: &str,
    limits: SyntaxLimits,
) -> BTreeMap<SourceRange, (Role, Candidate)> {
    let Some(mut signatures) = emitted_signatures(path, expansion, limits) else {
        return BTreeMap::new();
    };
    if signatures.is_empty() {
        return BTreeMap::new();
    }
    let Some(TokenGroups(tokens)) = TokenGroups::capture(original, invocation, limits) else {
        return BTreeMap::new();
    };
    let mut written = BTreeMap::new();
    for (index, keyword) in tokens.iter().enumerate() {
        let Some((role, name_at)) =
            declared_name(|at| tokens.get(at).map(|token| token.text), index)
        else {
            continue;
        };
        let Some(group) = keyword
            .parent
            .filter(|&parent| tokens[parent].parent.is_none())
        else {
            continue;
        };
        let Some(name) = tokens.get(name_at).map(|token| token.text) else {
            continue;
        };
        if !signatures
            .get(name)
            .is_some_and(|signature| signature.as_ref().is_some_and(|s| s.role == role))
        {
            continue;
        }
        written
            .entry(name)
            .and_modify(|value| *value = None)
            .or_insert(Some((name_at, group)));
    }

    let mut output = BTreeMap::new();
    for (name, location) in written {
        let Some((index, group)) = location else {
            continue;
        };
        let Some(signature) = signatures.remove(name).flatten() else {
            continue;
        };
        let Some(start) = index.checked_sub(signature.name) else {
            continue;
        };
        let end = start + signature.words.len();
        let Some(authored) = tokens.get(start..end) else {
            continue;
        };
        if start <= group
            || (start != group + 1
                && !tokens.get(start - 1).is_some_and(|token| {
                    token.parent == Some(group) && matches!(token.text, "," | ";" | ":")
                }))
            || !tokens.get(end).is_some_and(|token| {
                token.parent == Some(group) && matches!(token.text, "," | ";" | ")" | "]" | "}")
            })
            || !authored
                .iter()
                .map(|token| token.text)
                .eq(signature.words.iter().copied())
        {
            continue;
        }
        insert(&mut output, name, signature, authored);
    }
    output
}

/// Adds the checked declaration name and its written parameters.
fn insert(
    output: &mut BTreeMap<SourceRange, (Role, Candidate)>,
    name: &str,
    signature: Signature<'_>,
    authored: &[Token<'_>],
) {
    let name_range = authored[signature.name].range;
    let kind = match signature.role {
        Role::Static => ItemKind {
            exact: RustSymbolKind::Static.as_str(),
            kinds: &[SymbolKind::Value],
            child: false,
        },
        Role::Function | Role::Parameter => ItemKind {
            exact: RustSymbolKind::FUNCTION,
            kinds: &[SymbolKind::Value, SymbolKind::Callable],
            child: false,
        },
    };
    output.insert(
        name_range,
        (
            signature.role,
            Candidate {
                name: name.to_owned(),
                relative: vec![name.to_owned()],
                kind,
                visibility: signature.visibility,
                variant_owner: None,
                member_owner: None,
            },
        ),
    );
    for index in signature.parameters {
        let parameter = &authored[index];
        output.insert(
            parameter.range,
            (
                Role::Parameter,
                Candidate {
                    name: parameter.text.to_owned(),
                    relative: vec![name.to_owned(), format!("{}#parameter0", parameter.text)],
                    kind: ItemKind {
                        exact: RustSymbolKind::PARAMETER_BINDING,
                        kinds: &[SymbolKind::Value, SymbolKind::Parameter],
                        child: true,
                    },
                    visibility: None,
                    variant_owner: None,
                    member_owner: Some(name_range),
                },
            ),
        );
    }
}

fn emitted_signatures<'a>(
    path: &ProjectPath,
    expansion: &'a str,
    limits: SyntaxLimits,
) -> Option<BTreeMap<&'a str, Option<Signature<'a>>>> {
    let document = parse(path, expansion, limits)?;
    let elements = document.syntax_elements();
    let mut children = vec![Vec::new(); elements.len()];
    for (index, element) in elements.iter().enumerate() {
        if let Some(parent) = element.parent {
            children[parent].push(index);
        }
    }
    let mut signatures = BTreeMap::new();
    for (index, item) in elements.iter().enumerate() {
        if !(K::FunctionSignatureItem.matches(item.kind) || K::StaticItem.matches(item.kind))
            || !foreign_scope(elements, item)
        {
            continue;
        }
        let Some(signature) = signature(expansion, index, elements, &children, limits) else {
            continue;
        };
        signatures
            .entry(signature.words[signature.name])
            .and_modify(|value| *value = None)
            .or_insert(Some(signature));
    }
    Some(signatures)
}

fn foreign_scope(elements: &[SyntaxElement], item: &SyntaxElement) -> bool {
    let Some(list) = item.parent.and_then(|index| elements.get(index)) else {
        return false;
    };
    K::DeclarationList.matches(list.kind)
        && list
            .parent
            .and_then(|index| elements.get(index))
            .is_some_and(|block| {
                K::ForeignModItem.matches(block.kind) && !block.has_error && block.parent == Some(0)
            })
}

fn signature<'source>(
    source: &'source str,
    index: usize,
    elements: &[SyntaxElement],
    children: &[Vec<usize>],
    limits: SyntaxLimits,
) -> Option<Signature<'source>> {
    let item = &elements[index];
    let name = children[index]
        .iter()
        .map(|&i| &elements[i])
        .find(|el| K::Identifier.matches(el.kind))?;
    let visibility = children[index]
        .iter()
        .map(|&i| &elements[i])
        .find(|el| K::VisibilityModifier.matches(el.kind))
        .and_then(|el| text_at(source, range(el.range)?))
        .map(str::to_owned);
    let mut words = link_name(source, index, elements, children, limits)?;
    if !rift_syntax::tokens(source, item.range, limits, |token| {
        let Some(text) = range(token).and_then(|span| text_at(source, span)) else {
            return false;
        };
        words.push((token, text));
        true
    }) || words.pop()?.1 != ";"
    {
        return None;
    }
    let name_index = words
        .binary_search_by_key(&name.range, |&(span, _)| span)
        .ok()?;
    let texts = |at: usize| words.get(at).map(|&(_, text)| text);
    let (role, declared) = (name_index.saturating_sub(2)..name_index)
        .rev()
        .find_map(|keyword| declared_name(texts, keyword))?;
    if declared != name_index || !rift_core::is_portable_name(words[name_index].1) {
        return None;
    }
    let (spans, words): (Vec<_>, Vec<_>) = words.into_iter().unzip();
    if role == Role::Static {
        // A foreign static is a complete `name: Type;`: its type element ends at the last
        // token before `;`, so the item has no value element.
        let typed = spans
            .get(name_index + 2)
            .zip(spans.last())
            .is_some_and(|(first, last)| {
                children[index].iter().any(|&child| {
                    elements[child].range.start == first.start
                        && elements[child].range.end == last.end
                })
            });
        return (words.get(name_index + 1) == Some(&":") && typed).then_some(Signature {
            words,
            role,
            name: name_index,
            parameters: Vec::new(),
            visibility,
        });
    }
    let list = *children[index]
        .iter()
        .find(|&&i| K::Parameters.matches(elements[i].kind))?;
    let mut parameters = Vec::new();
    let mut names = BTreeSet::new();
    for &position in &children[list] {
        if !K::Parameter.matches(elements[position].kind) {
            continue;
        }
        let first = elements.get(*children[position].first()?)?;
        if !K::Identifier.matches(first.kind) {
            return None;
        }
        let index = spans.binary_search(&first.range).ok()?;
        if !rift_core::is_portable_name(words[index]) || !names.insert(words[index]) {
            return None;
        }
        parameters.push(index);
    }
    Some(Signature {
        words,
        role,
        name: name_index,
        parameters,
        visibility,
    })
}

/// Tokens of at most one checked `#[link_name = "..."]` before a signature.
/// Doc attributes represent authored comments (rust-analyzer renders them as raw
/// strings) and contribute no matched tokens.
/// Any other attribute is opaque and refuses the signature.
fn link_name<'source>(
    source: &'source str,
    index: usize,
    elements: &[SyntaxElement],
    children: &[Vec<usize>],
    limits: SyntaxLimits,
) -> Option<Vec<(ByteRange, &'source str)>> {
    let siblings = &children[elements[index].parent?];
    let position = siblings.iter().position(|&sibling| sibling == index)?;
    let attributes = siblings[..position]
        .iter()
        .rev()
        .take_while(|&&sibling| K::AttributeItem.matches(elements[sibling].kind));
    let mut words = Vec::new();
    for &attribute in attributes {
        let mut tokens = Vec::new();
        if !rift_syntax::tokens(source, elements[attribute].range, limits, |token| {
            let Some(text) = range(token).and_then(|span| text_at(source, span)) else {
                return false;
            };
            tokens.push((token, text));
            true
        }) {
            return None;
        }
        let [
            (_, "#"),
            (_, "["),
            (_, name),
            (_, "="),
            (value, _),
            (_, "]"),
        ] = tokens.as_slice()
        else {
            return None;
        };
        if !children[attribute]
            .iter()
            .flat_map(|&node| &children[node])
            .map(|&node| &elements[node])
            .any(|node| {
                node.range == *value
                    && (K::StringLiteral.matches(node.kind)
                        || K::RawStringLiteral.matches(node.kind))
            })
        {
            return None;
        }
        match *name {
            RustAttribute::DOC => {}
            RustAttribute::LINK_NAME if words.is_empty() => words = tokens,
            _ => return None,
        }
    }
    Some(words)
}

pub(super) fn confirm(
    candidates: BTreeMap<SourceRange, (Role, Candidate)>,
    labels: &BTreeMap<SourceRange, Option<Role>>,
    confirmed: &mut Vec<SourceRange>,
) -> BTreeMap<SourceRange, Candidate> {
    let incomplete = candidates
        .iter()
        .filter_map(|(&range, (role, candidate))| {
            (labels.get(&range) != Some(&Some(*role)))
                .then_some(candidate.member_owner.unwrap_or(range))
        })
        .collect::<BTreeSet<_>>();
    candidates
        .into_iter()
        .filter_map(|(range, (_, candidate))| {
            if incomplete.contains(&candidate.member_owner.unwrap_or(range)) {
                return None;
            }
            confirmed.push(range);
            Some((range, candidate))
        })
        .collect()
}

pub(super) fn labels(
    observed: &[(SourceRange, Role)],
    limits: SyntaxLimits,
) -> BTreeMap<SourceRange, Option<Role>> {
    if observed.len() > limits.syntax_elements_max() {
        return BTreeMap::new();
    }
    let mut output = BTreeMap::new();
    for &(span, role) in observed {
        output
            .entry(span)
            .and_modify(|prior| *prior = None)
            .or_insert(Some(role));
    }
    output
}

struct Outline<'a> {
    root: &'a PackageSourceUnit,
    start: u64,
    end: u64,
    imported: bool,
    inline: bool,
    parent: SymbolFqdn,
    container: Option<String>,
    scope: String,
}

#[derive(Default)]
pub(super) struct ImportedOwners<'a> {
    outlines: BTreeMap<&'a SymbolFqdn, Option<Outline<'a>>>,
    files: BTreeMap<&'a SymbolFqdn, Option<&'a str>>,
    shadows: Vec<(&'a str, Option<String>, String, u64)>,
}

impl<'a> ImportedOwners<'a> {
    pub(super) fn capture(
        publication: &'a PackagePublication,
        declarations: &BTreeMap<&str, Vec<&'a PackageSymbol>>,
        limits: SyntaxLimits,
    ) -> Self {
        let mut proof = Self::default();
        for unit in &publication.units {
            if !unit.source_complete
                || ShippedLanguage::of(&unit.language) != Some(ShippedLanguage::Rust)
            {
                continue;
            }
            let Some(rows) = declarations.get(unit.unit.as_str()) else {
                continue;
            };
            let Ok(path) = ProjectPath::new(&unit.path.0) else {
                continue;
            };
            if !same_source(
                publication,
                &path,
                FileDigest::from_bytes(unit.file_digest),
                unit,
            ) {
                continue;
            }
            for row in rows {
                if row.syntax_element_kind.as_deref() == Some(K::SOURCE_FILE)
                    && row.origin.source_kind == SourceKind::Authored
                {
                    proof
                        .files
                        .entry(&row.symbol)
                        .and_modify(|old| *old = None)
                        .or_insert(Some(unit.unit.as_str()));
                }
            }
            let Some(original) = parse(&path, &unit.source, limits) else {
                continue;
            };
            proof.capture_shadows(unit, &original);
            let modules = original
                .facts()
                .symbols()
                .iter()
                .filter(|symbol| {
                    symbol.syntax_element_kind == Some(K::MOD_ITEM)
                        && matches!(
                            symbol.module_path,
                            Some(RustModulePath::Absent | RustModulePath::Literal { .. })
                        )
                })
                .map(|symbol| (symbol.item_range, symbol))
                .collect::<BTreeMap<_, _>>();
            for row in rows {
                if row.syntax_element_kind.as_deref() != Some(K::MOD_ITEM)
                    || row.origin.source_kind != SourceKind::Authored
                {
                    continue;
                }
                let Some(module) = modules.get(&ByteRange {
                    start: row.range.start,
                    end: row.range.end,
                }) else {
                    continue;
                };
                let prefix = ByteRange {
                    start: module.range.start,
                    end: module.item_range.start,
                };
                let imported = macro_use(&original, &unit.source, prefix, limits);
                let Some(parent) = row
                    .symbol
                    .path()
                    .parent()
                    .and_then(|path| row.symbol.with_path(&path).ok())
                else {
                    continue;
                };
                let outline = Outline {
                    root: unit,
                    start: row.range.start,
                    end: row.range.end,
                    imported,
                    inline: module.body_range.is_some(),
                    parent,
                    container: module.container.clone(),
                    scope: module.qualified_name.clone(),
                };
                proof
                    .outlines
                    .entry(&row.symbol)
                    .and_modify(|old| *old = None)
                    .or_insert(Some(outline));
            }
        }
        proof.capture_imported_shadows();
        proof
    }

    /// Records the unit's module-level macro definitions; block-scoped ones shadow nothing outside.
    fn capture_shadows(&mut self, unit: &'a PackageSourceUnit, original: &SyntaxDocument) {
        let elements = original.syntax_elements();
        for symbol in original.facts().symbols() {
            if symbol.syntax_element_kind == Some(K::MacroDefinition.as_str())
                && module_level(elements, symbol.item_range)
            {
                self.shadows.push((
                    unit.unit.as_str(),
                    symbol.container.clone(),
                    symbol.name.clone(),
                    symbol.item_range.end,
                ));
            }
        }
    }

    fn capture_imported_shadows(&mut self) {
        let mut imported = Vec::new();
        for (module, outline) in &self.outlines {
            let Some(outline) = outline.as_ref().filter(|outline| outline.imported) else {
                continue;
            };
            let unit = if outline.inline {
                outline.root.unit.as_str()
            } else {
                let Some(unit) = self.files.get(module).copied().flatten() else {
                    continue;
                };
                unit
            };
            let scope = outline.inline.then_some(outline.scope.as_str());
            for (owner, container, name, _) in &self.shadows {
                if *owner == unit && container.as_deref() == scope {
                    imported.push((
                        outline.root.unit.as_str(),
                        outline.container.clone(),
                        name.clone(),
                        outline.end,
                    ));
                }
            }
        }
        self.shadows.extend(imported);
    }

    pub(super) fn allows(
        &self,
        definition: &Definition<'_>,
        site: &RustLspMacroSite,
        invoking_owner: &PackageSymbol,
    ) -> bool {
        if site.name.start() != site.invocation.start() {
            return false;
        }
        let Some(defining_module) = definition
            .identity
            .path()
            .parent()
            .and_then(|path| definition.identity.with_path(&path).ok())
        else {
            return false;
        };
        if !self.owns(&defining_module, definition.unit.unit.as_str())
            || !self.owns(&invoking_owner.symbol, invoking_owner.unit.as_str())
        {
            return false;
        }
        let Some(defined) = self.outlines.get(&defining_module).and_then(Option::as_ref) else {
            return false;
        };
        if !defined.imported {
            return false;
        }
        self.allows_from(
            definition,
            site,
            invoking_owner,
            defined.root,
            &defined.parent,
            defined.end,
        )
    }

    pub(super) fn allows_textual(
        &self,
        definition: &Definition<'_>,
        site: &RustLspMacroSite,
        invoking_owner: &PackageSymbol,
    ) -> bool {
        let Some(module) = definition
            .identity
            .path()
            .parent()
            .and_then(|path| definition.identity.with_path(&path).ok())
        else {
            return false;
        };
        if !self.owns(&module, definition.unit.unit.as_str()) {
            return false;
        }
        self.allows_from(
            definition,
            site,
            invoking_owner,
            definition.unit,
            &module,
            definition.item_end,
        )
    }

    fn allows_from(
        &self,
        definition: &Definition<'_>,
        site: &RustLspMacroSite,
        invoking_owner: &PackageSymbol,
        root: &PackageSourceUnit,
        scope: &SymbolFqdn,
        end: u64,
    ) -> bool {
        let mut current = invoking_owner.symbol.clone();
        // Associated items inherit the textual scope of their containing module.
        if invoking_owner.syntax_element_kind.as_deref() == Some(K::TraitItem.as_str())
            || invoking_owner.syntax_element_kind.as_deref() == Some(K::ImplItem.as_str())
        {
            let Some(parent) = current
                .path()
                .parent()
                .and_then(|path| current.with_path(&path).ok())
            else {
                return false;
            };
            current = parent;
        }
        if !self.owns(&current, invoking_owner.unit.as_str()) {
            return false;
        }
        let shared_scope = root.unit == invoking_owner.unit && *scope == current;
        let start = if shared_scope { end } else { 0 };
        let container = self
            .outlines
            .get(&current)
            .and_then(Option::as_ref)
            .filter(|outline| outline.inline)
            .map(|outline| outline.scope.as_str());
        if self
            .shadows
            .iter()
            .any(|(unit, shadow_scope, name, shadow_end)| {
                *unit == invoking_owner.unit.as_str()
                    && shadow_scope.as_deref() == container
                    && *name == definition.name
                    && start < *shadow_end
                    && *shadow_end <= site.invocation.start()
            })
        {
            return false;
        }
        if shared_scope {
            return end <= site.invocation.start();
        }
        // Every step must be an admitted, unique module in the original source chain.
        for _ in 0..self.outlines.len() {
            let Some(invoking) = self.outlines.get(&current).and_then(Option::as_ref) else {
                return false;
            };
            let shared_scope = root.unit == invoking.root.unit && *scope == invoking.parent;
            let start = if shared_scope { end } else { 0 };
            if self.shadows.iter().any(|(unit, container, name, end)| {
                *unit == invoking.root.unit.as_str()
                    && *container == invoking.container
                    && *name == definition.name
                    && start < *end
                    && *end <= invoking.start
            }) {
                return false;
            }
            if shared_scope {
                return end <= invoking.start;
            }
            if !self.owns(&invoking.parent, invoking.root.unit.as_str()) {
                return false;
            }
            current = invoking.parent.clone();
        }
        false
    }

    fn owns(&self, module: &SymbolFqdn, unit: &str) -> bool {
        self.files
            .get(module)
            .is_some_and(|selected| *selected == Some(unit))
            || self
                .outlines
                .get(module)
                .and_then(Option::as_ref)
                .is_some_and(|outline| outline.inline && outline.root.unit.as_str() == unit)
    }
}

/// Whether a macro definition sits directly in a file or inline module body. A definition
/// inside a block (a function body, a constant initializer) is scoped to that block.
fn module_level(elements: &[SyntaxElement], item: ByteRange) -> bool {
    let first = elements.partition_point(|element| element.range.start < item.start);
    elements[first..]
        .iter()
        .take_while(|element| element.range.start == item.start)
        .find(|element| K::MacroDefinition.matches(element.kind) && element.range == item)
        .and_then(|element| elements.get(element.parent?))
        .is_some_and(|parent| {
            K::SourceFile.matches(parent.kind)
                || (K::DeclarationList.matches(parent.kind)
                    && parent
                        .parent
                        .and_then(|index| elements.get(index))
                        .is_some_and(|owner| K::ModItem.matches(owner.kind)))
        })
}

fn macro_use(
    original: &SyntaxDocument,
    source: &str,
    prefix: ByteRange,
    limits: SyntaxLimits,
) -> bool {
    // Pre-order keeps syntax element starts sorted: visit only the attribute prefix.
    let elements = original.syntax_elements();
    let first = elements.partition_point(|element| element.range.start < prefix.start);
    elements[first..]
        .iter()
        .take_while(|element| element.range.start < prefix.end)
        .any(|element| {
            if !K::AttributeItem.matches(element.kind) || !prefix.encloses(element.range) {
                return false;
            }
            let mut expected = ["#", "[", RustAttribute::MACRO_USE, "]"].into_iter();
            rift_syntax::tokens(source, element.range, limits, |token| {
                range(token).and_then(|span| text_at(source, span)) == expected.next()
            }) && expected.next().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_signatures_require_exact_tokens_and_scope() {
        let source =
            "make! { 3, pub fn pick(item: u32, count: u16) -> i32, pub fn put(item: u8) -> i32, }";
        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let outer = SourceRange::new(0, source.len() as u64).expect("full invocation");
        for (expansion, expected) in [
            (
                "unsafe extern \"C\" { pub fn pick(item:u32,count:u16)->i32; pub fn put(item:u8)->i32; }",
                vec!["pick", "item", "count", "put", "item"],
            ),
            (
                "unsafe extern \"system\" { pub fn pick(item:u32,count:u8)->i32; pub fn put(item:u8)->i32; }",
                vec!["put", "item"],
            ),
            (
                "mod other { unsafe extern \"C\" { pub fn put(item:u8)->i32; } }",
                vec![],
            ),
            (
                "unsafe extern \"C\" { pub fn put(item:u8)->i32; pub fn put(item:u8)->i32; }",
                vec![],
            ),
            (
                "unsafe extern \"C\" { pub fn pick(item:); pub fn put(item:u8)->i32;",
                vec![],
            ),
            (
                "unsafe extern \"C\" { pub fn generated_only(item:u8)->i32; }",
                vec![],
            ),
        ] {
            let matching = candidates(&path, source, outer, expansion, SyntaxLimits::DEFAULT);
            let visible = matching
                .keys()
                .filter_map(|&span| text_at(source, span))
                .collect::<Vec<_>>();
            assert_eq!(visible, expected, "{expansion}");
            let parents = matching
                .values()
                .filter_map(|(_, candidate)| candidate.member_owner)
                .collect::<BTreeSet<_>>();
            if visible.len() == 5 {
                assert_eq!(parents.len(), 2);
            }
        }
    }

    #[test]
    fn foreign_statics_require_exact_complete_written_declarations() {
        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let source = "imports! { pub static mut written: u32; pub static readonly: u32; }";
        let outer = SourceRange::new(0, source.len() as u64).expect("full invocation");
        for (expansion, expected) in [
            (
                "unsafe extern \"C\" { pub static mut written:u32; pub static readonly:u32; }",
                vec![("written", Role::Static), ("readonly", Role::Static)],
            ),
            (
                "unsafe extern \"C\" { pub static written:u32; pub static mut readonly:u32; }",
                vec![],
            ),
            (
                "unsafe extern \"C\" { pub static mut written:u64; pub static readonly:u32; }",
                vec![("readonly", Role::Static)],
            ),
            (
                "unsafe extern \"C\" { pub static mut written:u32; pub fn readonly(); }",
                vec![("written", Role::Static)],
            ),
            (
                "unsafe extern \"C\" { pub static readonly:u32; pub static readonly:u32; }",
                vec![],
            ),
            ("unsafe extern \"C\" { pub static generated:u32; }", vec![]),
            ("pub static mut written: u32 = 0;", vec![]),
        ] {
            let matching = candidates(&path, source, outer, expansion, SyntaxLimits::DEFAULT);
            let visible = matching
                .iter()
                .filter_map(|(&span, (role, candidate))| {
                    assert_eq!(candidate.kind.exact, RustSymbolKind::Static.as_str());
                    assert_eq!(candidate.visibility.as_deref(), Some("pub"));
                    Some((text_at(source, span)?, *role))
                })
                .collect::<Vec<_>>();
            assert_eq!(visible, expected, "{expansion}");
        }
    }

    #[test]
    fn foreign_statics_refuse_values_by_syntax_and_keep_linked_names() {
        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let initialized = "imports! { pub static mut written: u32 = 0; }";
        let bound = "imports! { pub static written: Option<&'static dyn Iterator<Item = u8>>; }";
        let linked = "imports! { #[link_name = \"native_word\"] pub static mut written: u32; }";
        for (source, expansion, admitted) in [
            (
                initialized,
                "unsafe extern \"C\" { pub static mut written:u32 = 0; }",
                false,
            ),
            (
                bound,
                "unsafe extern \"C\" { pub static written:Option<&'static dyn Iterator<Item = u8>>; }",
                true,
            ),
            (
                linked,
                "unsafe extern \"C\" { #[link_name = \"native_word\"] pub static mut written:u32; }",
                true,
            ),
            (
                linked,
                "unsafe extern \"C\" { #[link_name = \"other_word\"] pub static mut written:u32; }",
                false,
            ),
            (
                linked,
                "unsafe extern \"C\" { pub static mut written:u32; }",
                false,
            ),
        ] {
            let outer = SourceRange::new(0, source.len() as u64).expect("full invocation");
            let matching = candidates(&path, source, outer, expansion, SyntaxLimits::DEFAULT);
            let start = source.rfind("written").expect("written name") as u64;
            let expected = admitted
                .then(|| SourceRange::new(start, start + 7).expect("name range"))
                .into_iter()
                .collect::<Vec<_>>();
            assert_eq!(
                matching.keys().copied().collect::<Vec<_>>(),
                expected,
                "{expansion}"
            );
            for (role, candidate) in matching.values() {
                assert_eq!(*role, Role::Static);
                assert_eq!(candidate.kind.exact, RustSymbolKind::Static.as_str());
                assert_eq!(candidate.relative, ["written"]);
            }
        }
    }

    #[test]
    fn foreign_signatures_keep_rust_names_after_checked_link_names() {
        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let attributed = "imports! { #[link_name = \"native_value\"] pub fn written_func(argument: u32) -> i32; }";
        let plain = "imports! { pub fn written_func(argument: u32) -> i32; }";
        let opaque = "imports! { #[cfg(unix)] pub fn written_func(argument: u32) -> i32; }";
        let linked = "unsafe extern \"C\" { #[link_name = \"native_value\"] pub fn written_func(argument:u32)->i32; }";
        for (source, expansion, expected) in [
            (attributed, linked, vec!["written_func", "argument"]),
            (
                "imports! { /// Reads.\n pub fn written_func(argument: u32) -> i32; }",
                "unsafe extern \"C\" { #[doc = r\" Reads.\"] pub fn written_func(argument:u32)->i32; }",
                vec!["written_func", "argument"],
            ),
            (
                "imports! { /// Reads.\n #[link_name = \"native_value\"] pub fn written_func(argument: u32) -> i32; }",
                "unsafe extern \"C\" { #[doc = r\" Reads.\"] #[link_name = \"native_value\"] pub fn written_func(argument:u32)->i32; }",
                vec!["written_func", "argument"],
            ),
            (
                "imports! { #[link_name = \"native_value\"] /// Reads.\n pub fn written_func(argument: u32) -> i32; }",
                "unsafe extern \"C\" { #[link_name = \"native_value\"] #[doc = r\" Reads.\"] pub fn written_func(argument:u32)->i32; }",
                vec!["written_func", "argument"],
            ),
            (
                plain,
                "unsafe extern \"C\" { pub fn written_func(argument:u32)->i32; }",
                vec!["written_func", "argument"],
            ),
            (plain, linked, vec![]),
            (
                attributed,
                "unsafe extern \"C\" { #[link_name = \"other_value\"] pub fn written_func(argument:u32)->i32; }",
                vec![],
            ),
            (
                attributed,
                "unsafe extern \"C\" { #[link_name = \"native_value\"] pub fn written_func(argument:u64)->i32; }",
                vec![],
            ),
            (
                opaque,
                "unsafe extern \"C\" { #[cfg(unix)] pub fn written_func(argument:u32)->i32; }",
                vec![],
            ),
            (
                plain,
                "unsafe extern \"C\" { #[cfg(unix)] pub fn written_func(argument:u32)->i32; }",
                vec![],
            ),
            (
                attributed,
                "unsafe extern \"C\" { #[link_name = \"native_value\"] #[link_name = \"native_value\"] pub fn written_func(argument:u32)->i32; }",
                vec![],
            ),
        ] {
            let outer = SourceRange::new(0, source.len() as u64).expect("full invocation");
            let matching = candidates(&path, source, outer, expansion, SyntaxLimits::DEFAULT);
            let visible = matching
                .keys()
                .filter_map(|&span| text_at(source, span))
                .collect::<Vec<_>>();
            assert_eq!(visible, expected, "{source} => {expansion}");
            for (role, candidate) in matching.values() {
                assert_eq!(candidate.relative[0], "written_func");
                if *role == Role::Parameter {
                    assert!(candidate.member_owner.is_some());
                }
            }
        }
    }
}
