//! Public identities of JVM source declarations, including declarations sharing a name.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_protocol::identity::SymbolPath;
use rift_protocol::read::SymbolKind;
use rift_syntax::{ScopedIdentityAnchors, ShippedLanguage};

use super::{CapturedWorkspace, PreparedModule, SelectedFile};
use crate::ModulePlacementInput;

pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
    workspace: Option<&CapturedWorkspace<'_>>,
) {
    for file in selected {
        if !matches!(
            file.syntax.shipped_language(),
            Some(ShippedLanguage::Java | ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
        ) || file.syntax.source_identity().is_none()
        {
            continue;
        }
        if let Some(placement) = workspace.and_then(|workspace| (workspace.anchors)(file))
            && let Some(anchors) = placement.shared_identity_anchors()
            && let Some(scoped) = placement.shared_scoped_identity_anchors()
        {
            prepared
                .anchors
                .insert(file.path.as_str().to_owned(), Arc::clone(anchors));
            prepared
                .scoped_anchors
                .insert(file.path.as_str().to_owned(), Arc::clone(scoped));
            continue;
        }
        let Some(invalid) = super::errors::invalid_declarations(file, input.syntax()) else {
            continue;
        };
        address_declarations(input, file, &invalid, prepared);
    }
}

/// Gives each valid declaration of `file` its address.
///
/// Two passes: the first finds the paths of the methods, and in the second a declaration of
/// another kind on such a path gets a path of its own.
fn address_declarations(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    invalid: &std::collections::BTreeSet<rift_syntax::ByteRange>,
    prepared: &mut PreparedModule,
) {
    let module = package_path(file);
    let mut method_paths = std::collections::BTreeSet::new();
    for pass in 0..2 {
        let mut parents = BTreeMap::<&str, (rift_syntax::ByteRange, SymbolPath)>::new();
        let mut counts = BTreeMap::new();
        let mut anchors = BTreeMap::new();
        let mut scoped = ScopedIdentityAnchors::new();
        for symbol in file.syntax.symbols() {
            let parent_range = symbol
                .container
                .as_deref()
                .and_then(|name| parents.get(name))
                .filter(|(range, _)| range.encloses(symbol.item_range))
                .map(|(range, _)| *range);
            let parent = symbol
                .container
                .as_deref()
                .and_then(|name| parents.get(name))
                .filter(|(range, _)| range.encloses(symbol.item_range))
                .map(|(_, path)| path);
            let mut members = parent.map_or_else(Vec::new, |path| path.declarations().to_vec());
            let callable = symbol.kinds.contains(&SymbolKind::Callable);
            let count = counts
                .entry((members.clone(), symbol.name.as_str(), callable))
                .or_insert(0usize);
            let ordinal = *count;
            *count += 1;
            let base = symbol.name.clone();
            let name = if ordinal == 0 {
                base
            } else {
                format!("{base}#{ordinal}")
            };
            members.push(name);
            let mut path = declaration_path(file, symbol, parent, members, &module);
            if pass == 0 {
                if callable {
                    method_paths.insert((
                        parent_range,
                        symbol.name.as_str(),
                        ordinal,
                        path.declarations().len(),
                        rift_syntax::JvmLanguage::Kotlin.file_private(symbol),
                    ));
                }
                parents.insert(&symbol.qualified_name, (symbol.item_range, path));
                continue;
            }
            if !callable
                && method_paths.contains(&(
                    parent_range,
                    symbol.name.as_str(),
                    ordinal,
                    path.declarations().len(),
                    rift_syntax::JvmLanguage::Kotlin.file_private(symbol),
                ))
            {
                let mut declarations = path.declarations().to_vec();
                if let Some(name) = declarations.last_mut() {
                    name.push_str("#value");
                }
                path = path.with_declarations(declarations);
            }
            parents.insert(&symbol.qualified_name, (symbol.item_range, path.clone()));
            // Scoped groups retain every valid declaration of this name.
            scoped.entry(symbol.qualified_name.clone()).or_default();
            if invalid.contains(&symbol.item_range) {
                continue;
            }
            let Ok(address) =
                super::symbol_address(input.namespace(), file.syntax.language(), &path)
            else {
                continue;
            };
            if symbol.declaration_ordinal == 0 {
                anchors.insert(symbol.qualified_name.clone(), address.clone());
            }
            scoped
                .entry(symbol.qualified_name.clone())
                .or_default()
                .insert(symbol.declaration_ordinal, address);
        }
        // The shared fallback is valid only when every declaration has an address.
        for symbol in file.syntax.symbols() {
            if invalid.contains(&symbol.item_range) {
                anchors.remove(&symbol.qualified_name);
            }
        }
        if pass == 0 {
            continue;
        }
        prepared
            .anchors
            .insert(file.path.as_str().to_owned(), anchors.into());
        prepared
            .scoped_anchors
            .insert(file.path.as_str().to_owned(), scoped.into());
    }
}

/// The components of the package a file declares.
fn package_path(file: &SelectedFile<'_>) -> Vec<String> {
    // The root's qualification is the package; declarations follow in source order.
    let package = file
        .syntax
        .symbols()
        .first()
        .and_then(|symbol| symbol.container.as_deref());
    let module = package
        .into_iter()
        .flat_map(|package| package.split('.'))
        .map(str::to_owned);
    module.collect::<Vec<_>>()
}

/// The path of a declaration: under its parent, in its file when the file keeps it private, or in
/// the package, where a Kotlin function or property stands under the facade of its file.
fn declaration_path(
    file: &SelectedFile<'_>,
    symbol: &rift_syntax::SyntaxSymbol,
    parent: Option<&SymbolPath>,
    mut members: Vec<String>,
    module: &[String],
) -> SymbolPath {
    if let Some(parent) = parent {
        parent.with_declarations(members)
    } else if rift_syntax::JvmLanguage::Kotlin.file_private(symbol) {
        SymbolPath::file(file.path.as_str(), members)
    } else {
        if matches!(
            file.syntax.shipped_language(),
            Some(ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
        ) && (symbol.kinds.contains(&SymbolKind::Callable)
            || symbol.kinds.contains(&SymbolKind::Property))
        {
            members.insert(0, facade(file.path.as_str()));
        }
        SymbolPath::declaration(module.to_vec(), members)
    }
}

fn facade(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let mut chars = stem.chars();
    let first = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect::<String>();
    format!("{first}{}Kt", chars.as_str().replace('.', "_"))
}
