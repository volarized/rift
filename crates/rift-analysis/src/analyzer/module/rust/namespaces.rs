//! Distinguish Rust declarations only where several namespaces occupy the same path.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::read::SymbolKind;
use rift_syntax::{RustSymbolKind as Kind, ScopedIdentityAnchors, ShippedLanguage, SyntaxSymbol};

use super::super::{PreparedModule, SelectedFile};
use super::{
    file_rows::{FileAnchors, FileRows, path_key, prefixes},
    implementations::Types,
    macros,
};

/// The file and its projection index, or the primary placement.
type Placement<'a> = (&'a str, Option<usize>);

struct Declaration<'a> {
    placement: Placement<'a>,
    symbol: &'a SyntaxSymbol,
    namespace: String,
}

fn namespace(symbol: &SyntaxSymbol, implemented: Option<&str>) -> String {
    if Kind::Field.matches(symbol.kind) {
        "field".into()
    } else if Kind::Variant.matches(symbol.kind) {
        "variant".into()
    } else if Kind::Macro.matches(symbol.kind) {
        "macro".into()
    } else if Kind::Module.matches(symbol.kind) {
        "module".into()
    } else if Kind::Impl.matches(symbol.kind) || symbol.kinds.contains(&SymbolKind::Type) {
        "type".into()
    } else if let Some(name) = implemented {
        format!("trait({})", name.split_whitespace().collect::<String>())
    } else {
        "value".into()
    }
}

/// Candidate ordinals in one placement before any members move between modules.
pub(super) fn repeated(symbols: &[SyntaxSymbol], anchors: &FileAnchors) -> Vec<usize> {
    let mut seen = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for symbol in symbols {
        if !symbol.is_rust_local_binding()
            && !Kind::Impl.matches(symbol.kind)
            && let Some(address) = anchors.get(&symbol.qualified_name)
            && !seen.insert(address)
        {
            repeated.insert(address);
        }
    }
    if repeated.is_empty() {
        return Vec::new();
    }
    symbols
        .iter()
        .enumerate()
        .filter_map(|(i, symbol)| {
            repeated
                .contains(anchors.get(&symbol.qualified_name)?)
                .then_some(i)
        })
        .collect()
}

fn placements<'a>(
    prepared: &'a PreparedModule,
    path: &str,
) -> impl Iterator<Item = (Option<usize>, &'a SymbolAddress, &'a FileAnchors)> {
    let primary = prepared
        .rust_modules
        .get(path)
        .zip(prepared.anchors.get(path))
        .map(|(module, anchors)| (None, module, anchors));
    let others = prepared
        .shared_rust_modules
        .get(path)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, placed)| (Some(i), placed.module(), placed.anchors()));
    primary.into_iter().chain(others)
}

fn repeated_modules(prepared: &PreparedModule) -> BTreeSet<&SymbolAddress> {
    let mut seen = BTreeSet::new();
    let mut shared = BTreeSet::new();
    let projections = prepared.shared_rust_modules.values().flatten();
    for module in prepared
        .rust_modules
        .values()
        .chain(projections.map(super::SharedRustModule::module))
    {
        if !seen.insert(module) {
            shared.insert(module);
        }
    }
    shared
}

/// Work with the final owners of implementations, including members moved across files.
/// A module and a value already have distinct spellings at the module/member boundary.
pub(super) fn separate(
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
    rows: &FileRows<'_>,
) {
    // Only moved members and modules with several physical bodies can collide
    // across files. Within a file each placement has its own anchors.
    let shared = repeated_modules(prepared);
    let mut affected = BTreeSet::new();
    let mut moved = BTreeSet::new();
    for path in prepared.rust_modules.keys() {
        if let Some(anchors) = prepared.anchors.get(path)
            && let Some(paths) = rows.moved_paths(path, anchors)
        {
            for key in paths {
                affected.extend(prefixes(&key).map(str::to_owned));
                moved.insert(key);
            }
        }
    }
    let resolver = std::cell::OnceCell::new();
    let mut groups = BTreeMap::<&SymbolAddress, Vec<Declaration<'_>>>::new();
    for file in selected {
        let path = file.path.as_str();
        if ShippedLanguage::of(file.syntax.language()) != Some(ShippedLanguage::Rust) {
            continue;
        }
        let symbols = file.syntax.symbols();
        let traits = std::cell::OnceCell::new();
        for (projection, module, anchors) in placements(prepared, path) {
            let base = module.qualified_path();
            let mut candidates = if projection.is_some() {
                repeated(symbols, anchors)
            } else {
                rows.type_rows()
                    .get(path)
                    .map_or_else(Vec::new, |held| held.repeated.to_vec())
            };
            let several = shared.contains(module);
            let check_moved = !moved.is_empty()
                && (affected.contains(&path_key(&base))
                    || rows
                        .moved_paths(path, anchors)
                        .is_some_and(|paths| !paths.is_empty()));
            if several || check_moved {
                candidates.extend(symbols.iter().enumerate().filter_map(|(i, symbol)| {
                    let address = anchors.get(&symbol.qualified_name)?;
                    (several || moved.contains(&path_key(&address.qualified_path()))).then_some(i)
                }));
                candidates.sort_unstable();
                candidates.dedup();
            }
            for index in candidates {
                let symbol = &symbols[index];
                if symbol.is_rust_local_binding() {
                    continue;
                }
                let Some(anchor) = anchors.get(&symbol.qualified_name) else {
                    continue;
                };
                let implemented = traits
                    .get_or_init(|| implemented_traits(file))
                    .range(..symbol.item_range)
                    .next_back()
                    .filter(|(range, _)| range.encloses(symbol.item_range))
                    .and_then(|(range, name)| {
                        let owner = symbols.iter().find(|symbol| symbol.item_range == *range)?;
                        let inline = owner
                            .container
                            .as_ref()
                            .and_then(|container| anchors.get(container))
                            .map(SymbolAddress::qualified_path);
                        let types = resolver.get_or_init(|| {
                            let mut types = Types::default();
                            for held in rows.type_rows().values() {
                                types.join(held);
                            }
                            types
                        });
                        types.trait_name(inline.as_deref().unwrap_or(&base), name)
                    });
                groups.entry(anchor).or_default().push(Declaration {
                    placement: (path, projection),
                    symbol,
                    namespace: namespace(symbol, implemented.as_deref()),
                });
            }
        }
    }
    for ((path, projection), scoped) in assign_namespaces(groups) {
        if let Some(index) = projection {
            let places = prepared
                .shared_rust_modules
                .get_mut(path)
                .expect("projected file");
            places[index].scoped_anchors = Some(Arc::new(scoped));
        } else {
            prepared
                .scoped_anchors
                .insert(path.to_owned(), Arc::new(scoped));
        }
    }
}

fn assign_namespaces<'a>(
    groups: BTreeMap<&SymbolAddress, Vec<Declaration<'a>>>,
) -> BTreeMap<Placement<'a>, ScopedIdentityAnchors> {
    let mut scoped_anchors = BTreeMap::<_, ScopedIdentityAnchors>::new();
    for (anchor, declarations) in groups {
        if declarations
            .iter()
            .all(|row| row.namespace == declarations[0].namespace)
        {
            continue;
        }
        let path = anchor.path();
        let other_namespaces = declarations
            .iter()
            .filter(|row| row.namespace != "module")
            .map(|row| &row.namespace)
            .collect::<BTreeSet<_>>()
            .len();
        for row in declarations {
            if row.namespace == "module" {
                continue;
            }
            let mut module = path.module().to_vec();
            let mut members = path.declarations().to_vec();
            if members.is_empty()
                && let Some(last) = module.pop()
            {
                members.push(last);
            }
            if other_namespaces > 1
                && let Some(last) = members.last_mut()
            {
                last.push('@');
                last.push_str(&row.namespace);
            }
            if let Ok(identity) = anchor.with_path(&SymbolPath::declaration(module, members)) {
                scoped_anchors
                    .entry(row.placement)
                    .or_default()
                    .entry(row.symbol.qualified_name.clone())
                    .or_default()
                    .insert(row.symbol.declaration_ordinal, identity);
            }
        }
    }
    scoped_anchors
}

fn implemented_traits<'a>(file: &SelectedFile<'a>) -> BTreeMap<rift_syntax::ByteRange, &'a str> {
    let mut traits = BTreeMap::new();
    if let Some(facts) = file.syntax.static_facts() {
        let edges = facts
            .heritage_edges()
            .iter()
            .map(|edge| (edge.from, edge.target))
            .collect::<BTreeMap<_, _>>();
        for implementation in facts.inherent_impls() {
            if let Some(target) = edges.get(&implementation.type_path)
                && let Some(name) = macros::text_range(file.source, *target)
            {
                traits.insert(implementation.range, name);
            }
        }
    }
    traits
}
