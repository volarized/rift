//! Resolve the sites of an unselected Rust item with the predicates required by that
//! item. The ordinary pass keeps its configuration and its replay entries. In particular,
//! a conditional import must never enter the ordinary tables of the importing file.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{DeclarationBinding, SourceUnitId};

use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;

use rift_syntax::{ByteRange, RustSymbolKind, ShippedLanguage};

use super::{EdgeCallCoverage, File, Index, StaticResolution, Target, Work, role_kind};
use crate::analyzer::module::{
    RustAdmission, RustConfigurations, RustRequirements as Requirements,
};

impl<'source> File<'source> {
    pub(super) fn condition_texts(&self) -> impl Iterator<Item = &'source str> + '_ {
        self.facts
            .conditional_items()
            .iter()
            .map(move |item| self.text(item.attribute).unwrap_or_default())
    }

    pub(super) fn states(&self) -> &[(ByteRange, RustAdmission)] {
        self.carried.as_ref().map_or_else(
            || self.conditions.as_slice(),
            |held| held.source.conditions.as_ref(),
        )
    }
}

#[derive(Clone, Default)]
struct Gate {
    all: Requirements,
    inactive: Requirements,
}

#[derive(Default)]
struct Scopes(BTreeMap<u64, Gate>);

impl Scopes {
    fn new(inherited: &Gate, gates: &[(ByteRange, Requirements, bool)]) -> Self {
        let mut boundaries = BTreeMap::<u64, Vec<(bool, usize)>>::new();
        for (index, (range, ..)) in gates.iter().enumerate() {
            boundaries
                .entry(range.start)
                .or_default()
                .push((true, index));
            boundaries
                .entry(range.end)
                .or_default()
                .push((false, index));
        }
        let mut open = BTreeSet::new();
        let mut scopes = Self::default();
        scopes.0.insert(0, inherited.clone());
        for (start, changes) in boundaries {
            for (enter, index) in changes {
                if enter {
                    open.insert(index);
                } else {
                    open.remove(&index);
                }
            }
            let mut gate = inherited.clone();
            for &index in &open {
                let (_, predicate, active) = &gates[index];
                gate.all.extend(predicate);
                if !*active {
                    gate.inactive.extend(predicate);
                }
            }
            scopes.0.insert(start, gate);
        }
        scopes
    }

    fn at(&self, position: u64) -> &Gate {
        self.0
            .range(..=position)
            .next_back()
            .expect("scope from byte zero")
            .1
    }
}

type Site = (SourceUnitId, u64, u64, EdgeKind);

fn site(binding: &DeclarationBinding, kind: EdgeKind) -> Site {
    (
        binding.unit().clone(),
        binding.range().start(),
        binding.range().end(),
        kind,
    )
}

/// Coverage counts a written site once. When packages disagree about its
/// condition, the same site can still need a target for another caller.
#[derive(Default)]
struct Sites {
    written: BTreeSet<Site>,
    projected: BTreeSet<(Site, Option<SymbolAddress>)>,
}

impl Sites {
    fn record(&mut self, selection: &Selection, key: Site, caller: Option<&SymbolAddress>) {
        if selection.mixed.contains_key(&key.0) {
            self.projected.insert((key.clone(), caller.cloned()));
        }
        self.written.insert(key);
    }

    fn contains(&self, selection: &Selection, key: &Site, caller: Option<&SymbolAddress>) -> bool {
        if selection.mixed.contains_key(&key.0) {
            self.projected.contains(&(key.clone(), caller.cloned()))
        } else {
            self.written.contains(key)
        }
    }
}

/// Independent features share a pass. Split only when the two readings
/// need opposite answers, including two paths to the same module.
#[derive(Default)]
struct Reading {
    assumed: Requirements,
    paths: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Selection {
    scopes: BTreeMap<SourceUnitId, Scopes>,
    readings: Vec<Reading>,
    predicates: BTreeMap<String, Requirements>,
    /// Positions of conditions that the compiling packages read differently.
    mixed: BTreeMap<SourceUnitId, BTreeSet<usize>>,
}

impl Selection {
    /// Conditions that another placement of the same text reads differently.
    /// A body selected in only one package still needs a reading in the other.
    fn differing_conditions(index: &Index<'_>) -> BTreeMap<SourceUnitId, BTreeSet<usize>> {
        let mut differing = BTreeMap::<_, BTreeSet<_>>::new();
        if index.rust_shared.is_empty() {
            return differing;
        }
        let configurations = RustConfigurations::new(&index.rust_input);
        for source in index.rust_shared {
            let path = source.path.as_str();
            let Some(file) = index.files.0.get(path) else {
                continue;
            };
            let package = source.placement.rust_package();
            if file.states().is_empty() || file.document.placement.rust_package() == package {
                continue;
            }
            if index.rust_input.cancelled() {
                break;
            }
            let configuration = configurations.for_file(path, package);
            let conditions = file.states().iter().zip(file.condition_texts());
            for (position, ((_, state), text)) in conditions.enumerate() {
                let active = state.admitted() == Some(true);
                if active != (configuration.readings(text).admitted() == Some(true)) {
                    differing
                        .entry(source.placement.unit().clone())
                        .or_default()
                        .insert(position);
                }
            }
        }
        differing
    }

    fn of(index: &Index<'_>) -> Self {
        let mut result = Self::default();
        let rust = || {
            index
                .files
                .0
                .values()
                .filter(|file| file.language == Some(ShippedLanguage::Rust))
        };
        if !rust().any(|file| !file.facts.conditional_items().is_empty()) {
            return result;
        }
        result.mixed = Self::differing_conditions(index);
        let mut files = rust()
            .map(|file| (file.document.placement.module_path(), file))
            .collect::<Vec<_>>();
        let mut places = BTreeMap::<&[String], Vec<_>>::new();
        for (module, file) in &files {
            places.entry(*module).or_default().push(file.document.path);
        }
        files.sort_by_key(|(module, _)| module.len());
        let mut inherited = BTreeMap::<String, Gate>::new();
        for (_, file) in files {
            if index.rust_input.cancelled() {
                return Self::default();
            }
            let path = file.document.path.as_str();
            let outer = inherited.remove(path).unwrap_or_default();
            if file.facts.conditional_items().is_empty() && outer.all.is_empty() {
                continue;
            }
            let mixed = result.mixed.get(file.document.placement.unit());
            let gates = file
                .states()
                .iter()
                .zip(file.condition_texts())
                .enumerate()
                .map(|(position, (&(range, state), text))| {
                    let predicate = result.predicates.entry(text.to_owned()).or_insert_with(|| {
                        let mut predicate = Requirements::default();
                        predicate.add(text);
                        predicate
                    });
                    let active = state.admitted() == Some(true)
                        && mixed.is_none_or(|positions| !positions.contains(&position));
                    (range, predicate.clone(), active)
                })
                .collect::<Vec<_>>();
            let scopes = Scopes::new(&outer, &gates);
            for symbol in file.document.facts.symbols() {
                if RustSymbolKind::Module.matches(symbol.kind)
                    && symbol.body_range.is_none()
                    && !symbol.is_package_binding()
                    && let Some(address) =
                        file.document.placement.logical_identity_for_symbol(symbol)
                    && let Some(paths) = places.get(address.path().as_components())
                    && let Some(physical) = super::rust::conditional_file(file, symbol, paths)
                {
                    inherited.insert(physical, scopes.at(symbol.item_range.start).clone());
                }
            }
            for gate in scopes.0.values().filter(|gate| !gate.inactive.is_empty()) {
                let reading = result
                    .readings
                    .iter_mut()
                    .find(|reading| !reading.assumed.incompatible(&gate.all));
                if let Some(reading) = reading {
                    reading.assumed.extend(&gate.all);
                    reading.paths.insert(path.to_owned());
                } else {
                    result.readings.push(Reading {
                        assumed: gate.all.clone(),
                        paths: BTreeSet::from([path.to_owned()]),
                    });
                }
            }
            result
                .scopes
                .insert(file.document.placement.unit().clone(), scopes);
        }
        result
    }

    fn gate(&self, binding: &DeclarationBinding) -> Option<&Gate> {
        Some(self.scopes.get(binding.unit())?.at(binding.range().start()))
    }

    fn permits(&self, row: &super::StaticOccurrence) -> bool {
        if row.edge_kind == Some(EdgeKind::Contains) {
            return true;
        }
        let Some(target) = row
            .target_binding
            .as_ref()
            .and_then(|binding| self.gate(binding))
        else {
            return true;
        };
        let Some(source) = self.gate(&row.binding) else {
            return false;
        };
        !source.all.incompatible(&target.all) && source.all.implies(&target.inactive)
    }

    fn selects(&self, binding: &DeclarationBinding, required: &Requirements) -> bool {
        self.gate(binding)
            .is_some_and(|gate| !gate.inactive.is_empty() && required.implies(&gate.inactive))
    }
}

impl<'source> Index<'source> {
    fn selection(&self) -> &Selection {
        self.rust_conditions.get_or_init(|| Selection::of(self))
    }

    pub(super) fn resolves_conditions(&self, unit: &SourceUnitId) -> bool {
        self.selection()
            .scopes
            .get(unit)
            .is_some_and(|scopes| scopes.0.values().any(|gate| !gate.inactive.is_empty()))
    }

    /// When packages disagree, selecting or excluding the item changes at
    /// least one placement, even if the primary file already agrees.
    pub(super) fn changes_shared_conditions(
        &self,
        file: &File<'_>,
        required: &Requirements,
    ) -> bool {
        let selection = self.selection();
        let Some(positions) = selection.mixed.get(file.document.placement.unit()) else {
            return false;
        };
        positions.iter().any(|&position| {
            let item = &file.facts.conditional_items()[position];
            let predicate = &selection.predicates[file.text(item.attribute).unwrap_or_default()];
            required.implies(predicate) || required.incompatible(predicate)
        })
    }

    /// Keep the original file and its manifest selection. Only a file whose
    /// local declarations change needs fresh tables under this assumption.
    pub(super) fn assumed_files(
        &self,
        required: &Requirements,
        admitted: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
    ) -> Option<super::preparation::PreparedFiles<'source>> {
        let mut prepared = super::preparation::PreparedFiles::default();
        let selection = self.selection();
        for (&path, file) in self
            .files
            .0
            .iter()
            .filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            work.charge();
            if self.rust_input.cancelled() {
                return None;
            }
            let mut items = file.states().to_vec();
            for ((_, state), text) in items.iter_mut().zip(file.condition_texts()) {
                work.charge();
                let target = selection.predicates.get(text)?;
                required.apply(target, state);
            }
            let mut lifted = if items == file.states() {
                let mut same = if let Some(carried) = &file.carried {
                    File::carried(
                        file.document,
                        file.facts,
                        &carried.source,
                        carried.declarations.as_ref(),
                    )
                } else {
                    let mut lifted = File::unread(file.document, file.facts);
                    lifted.tables =
                        std::sync::OnceLock::from(std::sync::Arc::clone(file.tables.get()?));
                    lifted.prepared = file.prepared;
                    lifted
                };
                same.rust_admissions = file.rust_admissions.clone();
                same
            } else {
                let mut lifted = File::unread(file.document, file.facts);
                lifted.conditions = items;
                lifted.index(admitted, work, None)?;
                lifted
            };
            lifted.chain_modules.clone_from(&file.chain_modules);
            prepared.files.insert(path, lifted);
        }
        Some(prepared)
    }

    pub(super) fn resolve_conditional_rust(&self, work: &mut Work, result: &mut StaticResolution) {
        let selection = self.selection();
        if selection.readings.is_empty() {
            return;
        }
        work.used = work
            .used
            .saturating_add(selection.predicates.keys().map(String::len).sum::<usize>());
        let mut found = Sites::default();

        for (i, row) in result.occurrences.iter().enumerate() {
            if i.is_multiple_of(1024) && self.rust_input.cancelled() {
                return;
            }
            work.charge();
            if selection
                .gate(&row.binding)
                .is_some_and(|gate| !gate.inactive.is_empty())
            {
                let kind = row.edge_kind.unwrap_or_else(|| role_kind(row.role));
                found.record(selection, site(&row.binding, kind), row.edge_from.as_ref());
            }
        }
        for (i, row) in result.external.iter().enumerate() {
            if i.is_multiple_of(1024) && self.rust_input.cancelled() {
                return;
            }
            work.charge();
            if selection
                .gate(&row.binding)
                .is_some_and(|gate| !gate.inactive.is_empty())
            {
                let kind = row.edge_kind.unwrap_or_else(|| role_kind(row.role));
                found.record(selection, site(&row.binding, kind), row.edge_from.as_ref());
            }
        }
        let ordinary = found.written.clone();
        for Reading {
            assumed: required,
            paths,
        } in &selection.readings
        {
            if paths.is_empty() {
                continue;
            }
            work.charge();
            if self.rust_input.cancelled() {
                return;
            }
            let Some(extra) = self.resolve_reading(required, paths, work) else {
                continue;
            };
            let mut added = Sites::default();
            if self
                .merge_reading(required, &extra, work, result, &found, &mut added)
                .is_none()
            {
                return;
            }
            found.written.extend(added.written);
            found.projected.extend(added.projected);
        }
        self.account_conditional_sites(work, result, &ordinary, &found.written);
    }

    fn account_conditional_sites(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
        ordinary: &BTreeSet<Site>,
        found: &BTreeSet<Site>,
    ) {
        for file in self.files.0.values() {
            if self.rust_input.cancelled() {
                return;
            }
            let unit = file.document.placement.unit();
            let Some(scopes) = self.selection().scopes.get(unit) else {
                continue;
            };
            let mut counted_sites = BTreeSet::new();
            let mut account = |range: ByteRange, kind: EdgeKind, counted: bool| {
                work.charge();
                if scopes.at(range.start).inactive.is_empty() {
                    return;
                }
                let key = (unit.clone(), range.start, range.end, kind);
                if ordinary.contains(&key) || !counted_sites.insert((range, kind)) {
                    return;
                }
                let resolved = found.contains(&key);
                if !resolved && !counted {
                    result.record_unit_kind(unit, None, kind);
                    if kind == EdgeKind::Calls
                        && let Some(coverage) = result.edge_calls.get_mut(unit)
                    {
                        coverage.unresolved.push(range);
                    }
                } else if resolved && counted {
                    result.recover_unit_omission(unit, kind);
                    result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
                    if kind == EdgeKind::Calls
                        && let Some(coverage) = result.edge_calls.get_mut(unit)
                    {
                        coverage.unresolved.retain(|site| *site != range);
                    }
                }
            };
            for call in file.facts.calls() {
                account(call.range, EdgeKind::Calls, !file.inactive(call.range));
            }
            for edge in file.facts.heritage_edges() {
                account(edge.target, edge.kind, !file.inactive(edge.from));
            }
            for read in file.facts.rust_value_reads() {
                account(read.range, EdgeKind::Reads, !file.conditional(read.range));
            }
            for field in file.facts.rust_field_sites() {
                let kind = if field.literal.is_some() {
                    EdgeKind::Writes
                } else {
                    EdgeKind::Reads
                };
                account(field.field, kind, !file.conditional(field.field));
            }
            for reference in &file.facts.references()[..file.primary_reference_count] {
                account(reference.target, role_kind(reference.role), false);
            }
            for symbol in file.document.facts.symbols() {
                if !symbol
                    .kinds
                    .contains(&rift_protocol::read::SymbolKind::Callable)
                    || symbol.is_package_binding()
                {
                    continue;
                }
                if let Some(implementation) = super::rust::inherent_member(file, symbol)
                    && file
                        .heritage_from(implementation.type_path)
                        .next()
                        .is_some()
                {
                    account(
                        symbol.name_range.unwrap_or(symbol.item_range),
                        EdgeKind::Overrides,
                        false,
                    );
                }
            }
            for call in file
                .facts
                .rust_root_macro_calls()
                .iter()
                .chain(file.facts.rust_textual_macro_calls())
            {
                if file.conditional(call.range)
                    && found.contains(&(
                        unit.clone(),
                        call.range.start,
                        call.range.end,
                        EdgeKind::Calls,
                    ))
                {
                    account(call.range, EdgeKind::Calls, true);
                }
            }
            for item in file.facts.rust_uses() {
                account(item.range, EdgeKind::Imports, false);
            }
        }
    }

    fn merge_reading(
        &self,
        required: &Requirements,
        extra: &StaticResolution,
        work: &mut Work,
        result: &mut StaticResolution,
        found: &Sites,
        added: &mut Sites,
    ) -> Option<()> {
        for (i, row) in extra.occurrences.iter().enumerate() {
            if i.is_multiple_of(1024) && self.rust_input.cancelled() {
                return None;
            }
            work.charge();
            if !self.selection().selects(&row.binding, required) {
                continue;
            }
            let kind = row.edge_kind.unwrap_or_else(|| role_kind(row.role));
            let key = site(&row.binding, kind);
            if found.contains(self.selection(), &key, row.edge_from.as_ref()) {
                continue;
            }
            if !self.selection().permits(row) {
                continue;
            }
            added.record(self.selection(), key, row.edge_from.as_ref());
            result.occurrences.push(row.clone());
        }
        for (i, row) in extra.external.iter().enumerate() {
            if i.is_multiple_of(1024) && self.rust_input.cancelled() {
                return None;
            }
            work.charge();
            if !self.selection().selects(&row.binding, required) {
                continue;
            }
            let key = site(
                &row.binding,
                row.edge_kind.unwrap_or_else(|| role_kind(row.role)),
            );
            if !found.contains(self.selection(), &key, row.edge_from.as_ref()) {
                added.record(self.selection(), key, row.edge_from.as_ref());
                result.external.push(row.clone());
            }
        }
        Some(())
    }

    fn resolve_reading(
        &self,
        required: &Requirements,
        paths: &BTreeSet<String>,
        work: &mut Work,
    ) -> Option<StaticResolution> {
        let (index, _) = Index::new_prepared(
            self.graph,
            (&[], self.rust_shared),
            &self.rust_input,
            work,
            None,
            Some((self, required)),
        )?;
        let _ = index.left_to_base.set(
            index
                .files
                .0
                .keys()
                .copied()
                .filter(|path| !paths.contains(*path))
                .collect(),
        );
        let mut extra = StaticResolution::default();
        for file in index.resolution_files() {
            extra.edge_calls.insert(
                file.document.placement.unit().clone(),
                EdgeCallCoverage::captured(file.document),
            );
        }
        index.resolve_files(work, &mut extra);
        super::resolve_rust_late(&index, self.rust_shared, &self.rust_input, work, &mut extra);
        Some(extra)
    }
}
