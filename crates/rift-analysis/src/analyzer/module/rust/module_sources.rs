//! Physical source contributions for out-of-line modules with an authored declaration.

use std::collections::BTreeMap;

use rift_protocol::identity::SymbolAddress;
use rift_protocol::identity::SymbolNamespace;
use rift_syntax::{ByteRange, RustGrammarSyntaxKind as K, RustSymbolKind};

use super::{Declaring, source_is_valid};
use crate::ModulePlacementInput;
use crate::analyzer::module::{PreparedModule, SelectedFile};

type ItemOwners<'a> = BTreeMap<ByteRange, &'a SymbolAddress>;

#[rift_tracing::timed("analysis.rust_prepare_module_sources", component = "analysis")]
pub(super) fn retain(
    input: &ModulePlacementInput<'_>,
    inventory: &BTreeMap<&str, &SelectedFile<'_>>,
    declaring: &BTreeMap<String, Vec<(String, Declaring)>>,
    admitted: &super::AdmittedModules,
    prepared: &mut PreparedModule,
) {
    if !matches!(input.namespace(), SymbolNamespace::Package { manager, .. } if manager == "cargo")
    {
        return;
    }
    let mut per_parent = BTreeMap::<&str, ItemOwners<'_>>::new();
    for (path, module) in &prepared.rust_modules {
        if admitted.get(path).and_then(|item| item.normal) != Some(true) {
            continue;
        }
        let Some([(parent, Declaring::Item(item, _))]) = declaring.get(path).map(Vec::as_slice)
        else {
            continue;
        };
        let Some(file) = inventory.get(path.as_str()) else {
            continue;
        };
        if file.syntax.has_errors()
            || file.syntax.left_out_declaration_count() != 0
            || !source_is_valid(file)
        {
            continue;
        }
        let written = per_parent.entry(parent).or_insert_with(|| {
            inventory
                .get(parent.as_str())
                .zip(prepared.anchors.get(parent))
                .into_iter()
                .flat_map(|(file, anchors)| {
                    file.syntax
                        .symbols()
                        .iter()
                        .filter(|symbol| {
                            RustSymbolKind::Module.matches(symbol.kind)
                                && symbol.syntax_element_kind == Some(K::MOD_ITEM)
                                && symbol.body_range.is_none()
                        })
                        .filter_map(|symbol| {
                            Some((symbol.item_range, anchors.get(&symbol.qualified_name)?))
                        })
                })
                .collect()
        });
        if written.get(item).copied() == Some(module) {
            prepared.rust_module_sources.insert(path.clone());
        }
    }
}
