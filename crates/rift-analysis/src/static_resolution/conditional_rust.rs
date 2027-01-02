//! Rust sites are visited once. Outside the selected build a reference can
//! use a declaration if its enclosing predicates require the declaration's
//! predicates. No configuration is guessed for an unconditional caller.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_syntax::{ByteRange, RustSymbolKind, ShippedLanguage};

use super::File;
use super::replay::lookups::record_declarations;
use crate::analyzer::module::RustRequirements as Requirements;

impl<'source> File<'source> {
    pub(super) fn condition_texts(&self) -> impl Iterator<Item = &'source str> + '_ {
        self.facts
            .conditional_items()
            .iter()
            .map(move |item| self.text(item.attribute).unwrap_or_default())
    }

    pub(super) fn states(&self) -> &[(ByteRange, super::ItemCondition)] {
        self.carried.as_ref().map_or_else(
            || self.conditions.as_slice(),
            |held| held.source.conditions.as_ref(),
        )
    }

    /// A disabled feature can still have references. An item confined to the
    /// other build of a shared file cannot have a reference in this placement.
    pub(super) fn skip_site(&self, range: ByteRange) -> bool {
        if self.language != Some(ShippedLanguage::Rust) {
            return false;
        }
        self.rust_opaque_argument(range.start)
            || self.rust_placement.get().is_some_and(|placement| {
                let builds = self.item_condition(range.start).builds;
                let here = builds.inside(*placement);
                here.normal == Some(false) && here.test == Some(false)
            })
    }

    /// Only a site outside the selected build needs extra declarations.
    pub(super) fn guard(&self, position: u64) -> Option<&Gate> {
        self.rust_guards.get()?.at(position, true)
    }

    pub(super) fn conditions_at(&self, position: u64) -> Option<&Gate> {
        self.rust_guards.get()?.at(position, false)
    }

    /// A declaration that needs a guard must be available throughout the caller.
    pub(super) fn admits(&self, range: ByteRange, position: u64) -> bool {
        let Some(source) = self.guard(position) else {
            return !self.conditional(range);
        };
        self.conditions_at(range.start)
            .map_or_else(|| !self.conditional(range), |target| source.permits(target))
    }

    /// A file compiled by another crate can have different enabled features.
    pub(super) fn place_guards(&self) {
        if !self.facts.conditional_items().is_empty() {
            self.rust_guards
                .get_or_init(|| Box::new(Predicates::default().scopes(self, Inherited::default())));
        }
    }
}

/// Enabled conditions still matter when a caller requires their negation.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Gate {
    all: Requirements,
    inactive: Requirements,
}

impl Gate {
    pub(super) fn permits(&self, target: &Self) -> bool {
        std::ptr::eq(self, target)
            || (self.all.implies(&target.inactive) && !self.all.incompatible(&target.all))
    }
}

#[derive(Default)]
struct Inherited {
    guard: Arc<Gate>,
    parents: Vec<ProjectPath>,
}

/// All sites between two boundaries share their enclosing conditions.
pub(super) struct Scopes {
    starts: BTreeMap<u64, Arc<Gate>>,
    parents: Vec<ProjectPath>,
}

impl Scopes {
    fn at(&self, position: u64, outside_build: bool) -> Option<&Gate> {
        let (_, gate) = self.starts.range(..=position).next_back()?;
        if gate.all.is_empty() || outside_build && gate.inactive.is_empty() {
            return None;
        }
        for path in &self.parents {
            record_declarations(path.as_str());
        }
        Some(gate)
    }
}

/// A path through an import can end at an enabled definition whose guard
/// contradicts the caller. Check the physical target of that lookup too.
impl<'source> super::Index<'source> {
    pub(super) fn permits_reference(
        &self,
        file: &File<'source>,
        position: u64,
        target: super::Target<'source>,
    ) -> bool {
        let Some(source) = file.guard(position) else {
            return true;
        };
        let declared = if std::ptr::eq(file.document, target.file) {
            file
        } else {
            let Some(other) = self.files.get(target.file.path.as_str()) else {
                return true;
            };
            // The same file in another package can have different features.
            if !std::ptr::eq(other.document, target.file) {
                return true;
            }
            other
        };
        let Some(required) = declared.conditions_at(target.symbol.item_range.start) else {
            return true;
        };
        source.permits(required)
            && (!required.inactive.is_empty()
                || source.all.implies(&required.all)
                || !self
                    .rust()
                    .has_alternative(target, |other| !source.all.incompatible(&other.all)))
    }
}

/// Parse each spelling once and intern intersections across the project.
#[derive(Default)]
struct Predicates<'source> {
    parsed: BTreeMap<&'source str, Requirements>,
    shared: BTreeSet<Arc<Gate>>,
}

impl<'source> Predicates<'source> {
    fn scopes(&mut self, file: &File<'source>, outer: Inherited) -> Scopes {
        let mut boundaries = BTreeMap::<u64, Vec<(bool, usize)>>::new();
        let mut gates = Vec::new();
        for (&(range, state), text) in file.states().iter().zip(file.condition_texts()) {
            if range.start >= range.end {
                continue;
            }
            let index = gates.len();
            self.parsed.entry(text).or_insert_with(|| {
                let mut predicate = Requirements::default();
                predicate.add(text);
                predicate
            });
            gates.push((text, state.selected.admitted() == Some(true)));
            boundaries
                .entry(range.start)
                .or_default()
                .push((true, index));
            boundaries
                .entry(range.end)
                .or_default()
                .push((false, index));
        }
        let mut starts = BTreeMap::from([(0, Arc::clone(&outer.guard))]);
        let mut open = BTreeSet::new();
        for (start, changes) in boundaries {
            for (enter, index) in changes {
                if enter {
                    open.insert(index);
                } else {
                    open.remove(&index);
                }
            }
            let mut required = (*outer.guard).clone();
            for &index in &open {
                let (text, active) = gates[index];
                let predicate = &self.parsed[text];
                required.all.extend(predicate);
                if !active {
                    required.inactive.extend(predicate);
                }
            }
            let guard = if let Some(known) = self.shared.get(&required) {
                Arc::clone(known)
            } else {
                let guard = Arc::new(required);
                self.shared.insert(Arc::clone(&guard));
                guard
            };
            starts.insert(start, guard);
        }
        Scopes {
            starts,
            parents: outer.parents,
        }
    }
}

/// Pass an outline's predicates only to the physical file it names. For
/// example, two `#[path]` items can have the same logical module path.
pub(super) fn prepare(files: &BTreeMap<&str, File<'_>>) {
    let mut rust = files
        .values()
        .filter(|file| file.language == Some(ShippedLanguage::Rust))
        .map(|file| (file.document.placement.module_path(), file))
        .collect::<Vec<_>>();
    if !rust
        .iter()
        .any(|(_, file)| !file.facts.conditional_items().is_empty())
    {
        return;
    }
    let mut places = BTreeMap::<&[String], Vec<_>>::new();
    for (module, file) in &rust {
        places.entry(*module).or_default().push(file.document.path);
    }
    rust.sort_by_key(|(module, _)| module.len());
    let mut predicates = Predicates::default();
    let mut inherited = BTreeMap::<String, Inherited>::new();
    for (_, file) in rust {
        let outer = inherited
            .remove(file.document.path.as_str())
            .unwrap_or_default();
        if file.facts.conditional_items().is_empty() && outer.parents.is_empty() {
            continue;
        }
        let scopes = file
            .rust_guards
            .get_or_init(|| Box::new(predicates.scopes(file, outer)));
        for symbol in file.document.facts.symbols() {
            if RustSymbolKind::Module.matches(symbol.kind)
                && symbol.body_range.is_none()
                && !symbol.is_package_binding()
                && let Some((_, guard)) =
                    scopes.starts.range(..=symbol.item_range.start).next_back()
                && !guard.all.is_empty()
                && let Some(address) = file.document.placement.logical_identity_for_symbol(symbol)
                && let Some(paths) = places.get(address.path().as_components())
                && let Some(physical) = super::rust::conditional_file(file, symbol, paths)
            {
                let mut parents = scopes.parents.clone();
                parents.push(file.document.path.clone());
                inherited.insert(
                    physical,
                    Inherited {
                        guard: Arc::clone(guard),
                        parents,
                    },
                );
            }
        }
    }
}
