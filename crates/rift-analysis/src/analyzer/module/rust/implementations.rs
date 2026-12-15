//! Places implementations written outside their type's module on the type's identity.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, RustSymbolKind, StaticBindingKind, StaticFacts, SyntaxSymbol};

use super::super::{Anchors, SelectedFile};
use super::{
    Modules,
    configuration::Configurations,
    macros,
    module_scope::{ModuleScope, import_segments, module_items},
    requested_path,
};
use crate::ModulePlacementInput;

/// Import bindings followed for one written type path; a longer chain stays unresolved.
const IMPORTS_MAX: usize = 64;

/// Segments a followed path keeps; import bindings that lengthen it further are a cycle.
const PATH_SEGMENTS_MAX: usize = 64;

/// Declarations of the captured library modules that a written type path can name.
struct Types {
    /// Paths of the type declarations of modules that are not inactive.
    declared: BTreeMap<Vec<String>, Declared>,
    /// Paths of the modules with whether the configuration admits one declaration of each:
    /// `Some(true)` when it does, `Some(false)` when every one is inactive.
    modules: BTreeMap<Vec<String>, Option<bool>>,
    /// Modules with a glob import that is not inactive.
    globs: BTreeSet<Vec<String>>,
    /// What a module's `use` declarations bind; `None` when an unknown condition or a
    /// second binding of the name leaves the target open.
    bindings: BTreeMap<Vec<String>, Option<Vec<String>>>,
}

/// The type declarations of one path.
struct Declared {
    /// Whether every one of them is a struct, enum, or union.
    nominal: bool,
    /// Whether the configuration admits one of them.
    admitted: bool,
    path: SymbolPath,
}

/// Counts the declarations, bindings, and path steps one placement pass reads.
struct Budget {
    left: usize,
}

impl Budget {
    fn charge(&mut self, count: usize) -> Option<()> {
        self.left = self.left.checked_sub(count)?;
        Some(())
    }
}

/// Rewrites the anchors of each implementation, and of its members, whose written type
/// names one package-local struct, enum, or union declared in another module.
///
/// An implementation keeps the identity under its own module when the type comes from a
/// glob import, a dependency, a type alias, a type parameter, or an import whose condition
/// is unknown, when two bindings compete, when an import or a glob competes with a type or a
/// module whose own condition is unknown, or when it sits in a block. The implementation's own
/// condition does not move it: an inactive one belongs to the type its imports name.
/// A written type with a leading `::` starts at the crate root only in a package of edition
/// 2015; later editions name an extern crate there, which owns no local type.
/// Exhausting the work bound leaves every implementation in place.
pub(super) fn place(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    file_modules: &BTreeMap<String, Vec<String>>,
    modules: &Modules<'_, '_>,
    configurations: &Configurations<'_>,
    anchors: &mut Anchors,
) {
    let Some(left) = input
        .syntax()
        .syntax_elements_max()
        .checked_mul(input.syntax().syntax_depth_max())
    else {
        return;
    };
    let mut budget = Budget { left };
    let Some(placed) = placements(
        selected,
        file_modules,
        modules,
        configurations,
        anchors,
        &mut budget,
    ) else {
        return;
    };
    for (file, name, owner) in placed {
        let Some(anchors) = anchors.get_mut(file) else {
            continue;
        };
        if let Some(moved) = moved_anchors(anchors, name, &owner) {
            std::sync::Arc::make_mut(anchors).extend(moved);
        }
    }
}

/// The identities of `name` and its members under `owner`, or none when one is invalid.
fn moved_anchors(
    anchors: &BTreeMap<String, SymbolAddress>,
    name: &str,
    owner: &SymbolPath,
) -> Option<Vec<(String, SymbolAddress)>> {
    let implementation = SymbolAddress::parse(anchors.get(name)?.as_str()).ok()?;
    let depth = implementation.path().declarations().len();
    let member = format!("{name}::");
    std::iter::once(name)
        .chain(
            anchors
                .range(member.clone()..)
                .map(|(key, _)| key.as_str())
                .take_while(|key| key.starts_with(&member)),
        )
        .map(|key| {
            let previous = SymbolAddress::parse(anchors.get(key)?.as_str()).ok()?;
            let mut declarations = owner.declarations().to_vec();
            declarations.extend_from_slice(previous.path().declarations().get(depth..)?);
            let identity = previous
                .with_path(&owner.with_declarations(declarations))
                .ok()?;
            Some((
                key.to_owned(),
                SymbolAddress::parse(identity.as_str()).ok()?,
            ))
        })
        .collect()
}

/// Each implementation name of a file whose owner is another module's type, with the type's
/// path. `None` when the work bound is exhausted.
fn placements<'source>(
    selected: &'source [SelectedFile<'source>],
    file_modules: &BTreeMap<String, Vec<String>>,
    modules: &Modules<'_, '_>,
    configurations: &Configurations<'_>,
    anchors: &Anchors,
    budget: &mut Budget,
) -> Option<Vec<(&'source str, &'source str, SymbolPath)>> {
    let mut files = Vec::new();
    for file in selected {
        let path = file.path.as_str();
        if let Some(facts) = file.syntax.static_facts()
            && let Some(module) = file_modules.get(path)
            && let Some(anchors) = anchors.get(path)
            && ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::Rust)
        {
            files.push((file, facts, module.as_slice(), anchors));
        }
    }
    let mut types = Types {
        declared: BTreeMap::new(),
        modules: BTreeMap::new(),
        globs: BTreeSet::new(),
        bindings: BTreeMap::new(),
    };
    for (file, facts, module, anchors) in &files {
        types.index(file, facts, module, anchors, modules, budget)?;
    }
    let mut placed = Vec::new();
    for (file, facts, module, anchors) in &files {
        let crate_rooted_globals = configurations
            .file(file.path.as_str())
            .global_paths_are_crate_rooted();
        let written = WrittenOwners::new(file, facts, module, crate_rooted_globals, budget)?;
        let mut owners = BTreeMap::<&str, Option<SymbolPath>>::new();
        let items = module_items(file)
            .map(|symbol| symbol.item_range)
            .collect::<BTreeSet<_>>();
        for symbol in file.syntax.symbols() {
            budget.charge(1)?;
            let name = symbol.qualified_name.as_str();
            if !RustSymbolKind::Impl.matches(symbol.kind) || !items.contains(&symbol.item_range) {
                // A declaration of the name in this file owns it already, and an
                // implementation in a block reads the block's own names.
                owners.insert(name, None);
                continue;
            }
            let owner = written
                .path(file, anchors, symbol)
                .and_then(|path| types.named(path, budget));
            budget.charge(1)?;
            owners
                .entry(name)
                .and_modify(|previous| {
                    if *previous != owner {
                        *previous = None;
                    }
                })
                .or_insert(owner);
        }
        placed.extend(owners.into_iter().filter_map(|(name, owner)| {
            let owner = owner?;
            let previous = SymbolAddress::parse(anchors.get(name)?.as_str()).ok()?;
            (previous.path() != owner).then(|| (file.path.as_str(), name, owner))
        }));
    }
    Some(placed)
}

/// The types one file's implementations write, by implementation range.
struct WrittenOwners<'source> {
    module: &'source [String],
    /// Whether a leading `::` names the crate root, as edition 2015 reads it.
    crate_rooted_globals: bool,
    implementations: BTreeMap<ByteRange, ByteRange>,
    parameters: BTreeSet<(ByteRange, &'source str)>,
    inline_modules: BTreeSet<&'source str>,
}

impl<'source> WrittenOwners<'source> {
    fn new(
        file: &SelectedFile<'source>,
        facts: &'source StaticFacts,
        module: &'source [String],
        crate_rooted_globals: bool,
        budget: &mut Budget,
    ) -> Option<Self> {
        let mut owners = Self {
            module,
            crate_rooted_globals,
            implementations: BTreeMap::new(),
            parameters: BTreeSet::new(),
            inline_modules: BTreeSet::new(),
        };
        for implementation in facts.inherent_impls() {
            budget.charge(1)?;
            owners
                .implementations
                .insert(implementation.range, implementation.type_path);
        }
        for binding in facts.bindings() {
            budget.charge(1)?;
            if binding.kind == StaticBindingKind::RustTypeParameter
                && let Some(name) = macros::text_range(file.source, binding.name)
            {
                owners.parameters.insert((binding.scope, name));
            }
        }
        for symbol in file.syntax.symbols() {
            budget.charge(1)?;
            if RustSymbolKind::Module.matches(symbol.kind) {
                owners.inline_modules.insert(&symbol.qualified_name);
            }
        }
        Some(owners)
    }

    /// The crate path an implementation's written type spells from its module.
    fn path(
        &self,
        file: &SelectedFile<'_>,
        anchors: &BTreeMap<String, SymbolAddress>,
        symbol: &SyntaxSymbol,
    ) -> Option<Vec<String>> {
        let range = symbol.item_range;
        let written = macros::text_range(file.source, *self.implementations.get(&range)?)?;
        let segments = written
            .split("::")
            .map(|segment| segment.trim().to_owned())
            .collect::<Vec<_>>();
        if self
            .parameters
            .contains(&(range, segments.first()?.as_str()))
        {
            return None;
        }
        let anchored;
        let module = match symbol.container.as_deref() {
            None => self.module,
            Some(container) if self.inline_modules.contains(container) => {
                anchored = anchored_path(anchors, container)?;
                anchored.as_slice()
            }
            Some(_) => return None,
        };
        match segments.split_first() {
            // A leading `::` names the crate root in edition 2015 and an extern crate in
            // later editions, never a type relative to the current module.
            Some((head, tail)) if head.is_empty() => self
                .crate_rooted_globals
                .then(|| requested_path(module.get(..1)?, tail))
                .flatten(),
            _ => requested_path(module, &segments),
        }
    }
}

impl Types {
    fn index(
        &mut self,
        file: &SelectedFile<'_>,
        facts: &StaticFacts,
        module: &[String],
        anchors: &BTreeMap<String, SymbolAddress>,
        modules: &Modules<'_, '_>,
        budget: &mut Budget,
    ) -> Option<()> {
        budget.charge(file.syntax.symbols().len())?;
        budget.charge(facts.bindings().len())?;
        let scopes = ModuleScope::new(file, module, anchors);
        self.declare_module(module.to_vec(), modules.file(file));
        for symbol in module_items(file) {
            budget.charge(1)?;
            let Some(identity) = anchors
                .get(&symbol.qualified_name)
                .and_then(|id| SymbolAddress::parse(id.as_str()).ok())
            else {
                continue;
            };
            let path = identity.qualified_path().clone();
            if RustSymbolKind::Module.matches(symbol.kind) {
                self.declare_module(path, modules.module(file, symbol));
                continue;
            }
            if RustSymbolKind::Impl.matches(symbol.kind)
                || !symbol.kinds.contains(&SymbolKind::Type)
            {
                continue;
            }
            let admitted = modules.declared(file, symbol.item_range);
            if admitted == Some(false) {
                continue;
            }
            let nominal = RustSymbolKind::nominal(symbol.kind);
            let declared = self.declared.entry(path).or_insert(Declared {
                nominal,
                admitted: false,
                path: identity.path().clone(),
            });
            declared.nominal &= nominal && declared.path == identity.path();
            declared.admitted |= admitted == Some(true);
        }
        for imported in facts.rust_uses() {
            budget.charge(1)?;
            let admitted = modules.admitted(file, imported.range);
            if admitted == Some(false) {
                continue;
            }
            let Some(module) = scopes.module_of(imported.scope) else {
                continue;
            };
            if imported.glob {
                self.globs.insert(module.to_vec());
                continue;
            }
            let Some(name) = scopes.name(file.source, imported) else {
                continue;
            };
            let target = (admitted == Some(true))
                .then(|| {
                    let path = import_segments(file, &imported.path)?;
                    // Global paths name extern crates (or the root in edition 2015),
                    // never a type relative to the current module.
                    if path.global {
                        return None;
                    }
                    requested_path(module, &path.segments)
                })
                .flatten();
            let mut path = module.to_vec();
            path.push(name);
            self.bindings
                .entry(path)
                .and_modify(|previous| {
                    if *previous != target {
                        *previous = None;
                    }
                })
                .or_insert(target);
        }
        Some(())
    }

    fn declare_module(&mut self, path: Vec<String>, admitted: Option<bool>) {
        self.modules
            .entry(path)
            .and_modify(|status| {
                *status = match (*status, admitted) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }
            })
            .or_insert(admitted);
    }

    /// The path of the one type `path` names, followed through the modules' import bindings.
    fn named(&self, mut path: Vec<String>, budget: &mut Budget) -> Option<SymbolPath> {
        for _ in 0..IMPORTS_MAX {
            budget.charge(path.len())?;
            // The longest bound prefix is the innermost module that imports the next name.
            // An import that shares the name of an admitted module binds another namespace.
            let bound = (1..=path.len()).rev().find(|length| {
                let prefix = &path[..*length];
                self.bindings.contains_key(prefix) && self.modules.get(prefix) != Some(&Some(true))
            });
            if let Some(declared) = self.declared.get(&path) {
                // Beside a declaration with an unknown condition an import or a glob can be
                // the type of the other configuration.
                let competes = !declared.admitted
                    && (bound.is_some()
                        || (1..path.len()).any(|length| self.globs.contains(&path[..length])));
                return (declared.nominal && !competes).then(|| declared.path.clone());
            }
            let length = bound?;
            if self.modules.get(&path[..length]) == Some(&None) {
                return None;
            }
            let mut next = self.bindings.get(&path[..length])?.clone()?;
            next.extend_from_slice(&path[length..]);
            if next.len() > PATH_SEGMENTS_MAX || next == path {
                return None;
            }
            path = next;
        }
        None
    }
}

fn anchored_path(anchors: &BTreeMap<String, SymbolAddress>, name: &str) -> Option<Vec<String>> {
    let identity = SymbolAddress::parse(anchors.get(name)?.as_str()).ok()?;
    Some(identity.qualified_path().clone())
}
