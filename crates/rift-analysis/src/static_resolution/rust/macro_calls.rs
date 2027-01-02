//! Authored Rust invocations and named imports with a proved macro declaration.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ReferenceRole;
use rift_protocol::read::EdgeKind;
use rift_syntax::{
    ByteRange, RustKeyword, RustPreludeMacros, RustSymbolKind, ScopeRange, StaticBindingKind,
    StaticRustMacroBarrier, StaticRustMacroDefinition,
};

use super::{Namespaces, TableName, namespace_visible};
use crate::EnclosingDefinitions;
use crate::static_resolution::{
    Binding, File, Index, StaticOccurrence, StaticResolution, Target, Work,
};

/// Adds resolved macro imports in site order. Each one replaces an import the earlier
/// passes left out, so the pass ends once none is left out. The result is the work left
/// at that import, which is all the pass charged.
pub(in crate::static_resolution) fn admit_macro_imports(
    result: &mut StaticResolution,
    found: impl IntoIterator<Item = (StaticOccurrence, usize)>,
) -> Option<usize> {
    for (occurrence, left) in found {
        let Some(remaining) = result.omitted.get_mut(&EdgeKind::Imports) else {
            return Some(left);
        };
        *remaining = remaining.saturating_sub(1);
        if *remaining == 0 {
            result.omitted.remove(&EdgeKind::Imports);
        }
        if let Some(coverage) = result.edge_calls.get_mut(occurrence.binding.unit()) {
            coverage.recover(EdgeKind::Imports, 1);
        }
        result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
        result.record_kind(Some(occurrence), EdgeKind::Imports);
    }
    None
}

fn scope_end(scope: ScopeRange) -> u64 {
    match scope {
        ScopeRange::File => u64::MAX,
        ScopeRange::Inner(scope) => scope.end,
    }
}

fn plain(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

/// A definition or statement changes only the suffix of its lexical scope.
/// Those suffixes nest or stay disjoint, just like the scopes themselves.
pub(in crate::static_resolution) struct MacroScopes<'source> {
    definitions: BTreeMap<&'source str, EnclosingDefinitions<StaticRustMacroDefinition>>,
    changes: EnclosingDefinitions<StaticRustMacroBarrier>,
    opaque: Vec<ByteRange>,
}

impl<'source> File<'source> {
    fn macro_scopes(&self) -> &MacroScopes<'source> {
        self.rust_macro_scopes
            .get_or_init(|| MacroScopes::new(self))
    }

    /// The invocation stays in coverage because its expansion may hide more calls.
    /// Its own name and the body of a method copied verbatim are still authored sites.
    pub(in crate::static_resolution) fn rust_macro_site(
        &self,
        scope: ByteRange,
        position: u64,
        invocation: Option<ByteRange>,
    ) -> bool {
        if self.language != Some(rift_syntax::ShippedLanguage::Rust)
            || self
                .facts
                .rust_textual_macro_calls()
                .binary_search_by_key(&scope, |call| call.range)
                .is_err()
        {
            return false;
        }
        let errors = self.facts.unread_places();
        let first = errors.partition_point(|error| error.start < scope.start);
        if errors
            .get(first)
            .is_some_and(|error| error.start < scope.end)
        {
            return false;
        }
        invocation == Some(scope)
            || self
                .callable_at(position, position.saturating_add(1))
                .is_some_and(|item| scope.encloses(item.item_range))
    }

    pub(in crate::static_resolution) fn rust_opaque_argument(&self, position: u64) -> bool {
        if self.facts.rust_textual_macro_calls().is_empty() {
            return false;
        }
        let ranges = &self.macro_scopes().opaque;
        let end = ranges.partition_point(|range| range.start <= position);
        end > 0 && position < ranges[end - 1].end
    }
}

impl<'source> MacroScopes<'source> {
    fn new(file: &File<'source>) -> Self {
        // The admission of arguments consults this index. Read only the
        // authored cfg here, never recursively ask for argument admission.
        let active = |item: ByteRange| file.item_admission(item.start).admitted() != Some(false);
        let mut definitions = BTreeMap::<_, Vec<_>>::new();
        for row in file.facts.rust_macro_definitions() {
            if active(row.item)
                && let Some(name) = file.text(row.name)
            {
                definitions.entry(plain(name)).or_default().push((
                    row.item.end,
                    scope_end(row.scope),
                    *row,
                ));
            }
        }
        let definitions = definitions
            .into_iter()
            .map(|(name, rows)| (name, EnclosingDefinitions::new(rows)))
            .collect::<BTreeMap<_, _>>();
        // A module and its attribute can both describe the very same item.
        let mut rows = BTreeMap::<_, StaticRustMacroBarrier>::new();
        for row in file
            .facts
            .rust_macro_barriers()
            .iter()
            .filter(|row| active(row.item))
        {
            let current = rows.entry(row.item).or_insert(*row);
            if (row.expands, row.macro_use.is_some())
                > (current.expands, current.macro_use.is_some())
            {
                *current = *row;
            }
        }
        let replaced = file
            .document
            .placement
            .rust_inherited_macros()
            .union(file.facts.rust_file_prelude());
        let mut hoisted = None;
        let calls = file.facts.rust_textual_macro_calls();
        let mut rows = rows.into_values().peekable();
        let mut changes = Vec::new();
        let mut opaque = Vec::<ByteRange>::new();
        let mut until = 0;
        // A proved standard statement changes no names. Use the same proof
        // for nested calls, later calls and expression admission.
        let mut transparent = BTreeSet::new();
        for call in calls {
            while let Some(row) = rows.next_if(|row| row.item.start < call.range.start) {
                if row.expands && transparent.remove(&row.item.start) {
                    continue;
                }
                if row.expands || row.macro_use.is_some() {
                    until = until.max(scope_end(row.scope));
                }
                changes.push(row);
            }
            if call.expressions == RustPreludeMacros::NONE
                || opaque
                    .last()
                    .is_some_and(|outer| outer.encloses(call.range))
            {
                continue;
            }
            let name = file.text(call.name).unwrap_or_default();
            if call.expressions.intersects(replaced)
                || call.range.start < until
                || (!name.starts_with("::")
                    && hoisted
                        .get_or_insert_with(|| Hoisted::new(file))
                        .shadows(call))
                || definitions
                    .get(plain(name))
                    .is_some_and(|defs| defs.resolve(call.range.start, call.range.end).is_some())
            {
                if let Some(tree) = call.arguments {
                    opaque.push(tree);
                }
            } else {
                transparent.insert(call.range.start);
            }
        }
        changes.extend(rows.filter(|row| !row.expands || !transparent.contains(&row.item.start)));
        let changes = EnclosingDefinitions::new(
            changes
                .into_iter()
                .map(|row| (row.item.start + 1, scope_end(row.scope), row)),
        );
        Self {
            definitions,
            changes,
            opaque,
        }
    }
}

/// Named imports and modules apply from the start of their block or
/// module, but a nested module has its own namespace.
struct Hoisted {
    modules: EnclosingDefinitions<ByteRange>,
    scopes: BTreeMap<Option<ByteRange>, EnclosingDefinitions<RustPreludeMacros>>,
}

impl Hoisted {
    fn new(file: &File<'_>) -> Self {
        let items = || {
            file.document
                .facts
                .symbols()
                .iter()
                .filter(|item| RustSymbolKind::Module.matches(item.kind))
        };
        let modules = EnclosingDefinitions::new(items().filter_map(|item| {
            let body = item.body_range?;
            Some((body.start, body.end, body))
        }));
        let mut scopes = BTreeMap::<_, BTreeMap<ByteRange, RustPreludeMacros>>::new();
        let mut add = |site: ByteRange, block: Option<ByteRange>, shadow| {
            if file.item_admission(site.start).admitted() != Some(false) {
                let owner = modules.resolve(site.start, site.end).copied();
                let scope = block.or(owner).unwrap_or(ByteRange {
                    start: 0,
                    end: u64::MAX,
                });
                scopes
                    .entry(owner)
                    .or_default()
                    .entry(scope)
                    .or_default()
                    .insert(shadow);
            }
        };
        let mut blocks = None;
        for item in items().filter(|item| plain(&item.name) == "std") {
            let blocks = blocks.get_or_insert_with(|| {
                file.facts
                    .rust_local_types()
                    .iter()
                    .copied()
                    .collect::<BTreeMap<_, _>>()
            });
            add(
                item.item_range,
                blocks.get(&item.item_range).copied(),
                RustPreludeMacros::named("std"),
            );
        }
        for import in file.facts.rust_uses() {
            if import.shadow != RustPreludeMacros::NONE {
                add(
                    import.range,
                    import.scope.resolve(file.document.source),
                    import.shadow,
                );
            }
        }
        let scopes = scopes
            .into_iter()
            .map(|(owner, rows)| {
                let spans = rows
                    .into_iter()
                    .map(|(scope, shadow)| (scope.start, scope.end, shadow));
                (owner, EnclosingDefinitions::new(spans))
            })
            .collect();
        Self { modules, scopes }
    }

    fn shadows(&self, call: &rift_syntax::StaticRustMacroCall) -> bool {
        let site = call.range;
        let owner = self.modules.resolve(site.start, site.end).copied();
        self.scopes.get(&owner).is_some_and(|scopes| {
            scopes
                .containing(site.start, site.end)
                .is_none_or(|mut rows| rows.any(|shadow| shadow.intersects(call.expressions)))
        })
    }
}

/// A token tree can conceal any number and kind of edges. Count one
/// unresolved site for it, separately from the invocation's own call.
fn count_opaque_arguments(
    file: &File<'_>,
    call: &rift_syntax::StaticRustMacroCall,
    result: &mut StaticResolution,
) {
    if let Some(tree) = call.arguments
        && (call.expressions == rift_syntax::RustPreludeMacros::NONE
            || file.rust_opaque_argument(tree.start))
    {
        result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::References);
        if call.expressions != rift_syntax::RustPreludeMacros::NONE
            && let Some(coverage) = result.edge_calls.get_mut(file.document.placement.unit())
        {
            coverage.unresolved.push(call.range);
        }
    }
}

impl<'source> Index<'source> {
    pub(in crate::static_resolution) fn rust_root_macro_calls(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for call in file.facts.rust_root_macro_calls() {
            work.charge();
            if file.skip_site(call.range) {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Calls);
                continue;
            }
            count_opaque_arguments(file, call, result);
            let occurrence = file.text(call.name).and_then(|name| {
                let target = self
                    .rust()
                    .root_macro_target(file, call.range, name, work)?;
                self.occurrence(file, call.range, call.name, ReferenceRole::Call, target)
            });
            result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Calls);
        }
    }
    pub(in crate::static_resolution) fn rust_textual_macro_calls(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for call in file.facts.rust_textual_macro_calls() {
            work.charge();
            if file.skip_site(call.range) {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Calls);
                continue;
            }
            count_opaque_arguments(file, call, result);
            let occurrence = file.text(call.name).and_then(|name| {
                if file.blocked_at(call.range.start, Some(call.range)) {
                    return None;
                }
                let target = self
                    .rust()
                    .textual_macro_target(file, call.range, name, work)?;
                self.occurrence(file, call.range, call.name, ReferenceRole::Call, target)
            });
            result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Calls);
        }
    }
    pub(in crate::static_resolution) fn rust_macro_imports(
        &self,
        file: &File<'source>,
        sites: &[ByteRange],
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let found = self.rust_macro_import_rows(file, sites, work);
        if let Some(left) = admit_macro_imports(result, found) {
            work.used = left;
        }
    }

    /// Resolves the named macro imports in site order, each with the work left once it
    /// is resolved.
    pub(in crate::static_resolution) fn rust_macro_import_rows(
        &self,
        file: &File<'source>,
        sites: &[ByteRange],
        work: &mut Work,
    ) -> Vec<(StaticOccurrence, usize)> {
        let mut found = Vec::new();
        for &site in sites {
            work.charge();
            let occurrence = self
                .rust()
                .macro_import_target(file, site, work)
                .and_then(|target| self.rust_import_occurrence(file, site, target, work));

            if let Some(occurrence) = occurrence {
                found.push((occurrence, work.used));
            }
        }
        found
    }
}

enum Export<'source> {
    Absent,
    Defined(Target<'source>),
}

impl<'source> Namespaces<'source> {
    fn textual_macro_target(
        &self,
        file: &File<'source>,
        site: ByteRange,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.module(file, site.start, work)?;
        let scopes = file.macro_scopes();
        let selected = scopes
            .definitions
            .get(plain(name))
            .and_then(|defs| defs.resolve(site.start, site.end));
        for barrier in scopes.changes.containing(site.start, site.end)? {
            work.charge();
            if selected.is_some_and(|definition| barrier.item.end <= definition.item.start) {
                break;
            }
            let item = barrier.item;
            if barrier.expands || item.end > site.start || file.conditional(item) {
                return None;
            }
            let mut module = self.module(file, item.start, work)?.to_vec();
            // Inline imports remain opaque. Their file is the current one.
            module.push(file.text(barrier.macro_use?)?.to_owned());
            if let Export::Defined(target) = self.module_macro(&module, name, work)? {
                return Some(target);
            }
        }
        if let Some(definition) = selected {
            return self.macro_definition(file, definition, work);
        }
        // Path-based scope follows textual scope. Only a direct crate
        // export is proved here, never a guess by the alias's spelling.
        let Binding::Found(binding) = file.binding(
            name,
            site.start,
            |kind| matches!(kind, StaticBindingKind::RustUse { .. }),
            work,
        ) else {
            return None;
        };
        let StaticBindingKind::RustUse { path } = binding.kind else {
            return None;
        };
        let parts = file.use_parts(path, work)?;
        let [root, exported] = parts.as_slice() else {
            return None;
        };
        if !RustKeyword::Crate.matches(root)
            || file.conditional(path)
            || file.blocked(path.start)
            || self.module(file, path.start, work)? != self.module(file, site.start, work)?
        {
            return None;
        }
        self.root_macro_target(file, path, exported, work)
    }

    /// The outer option distinguishes an uncertain export set from a
    /// proved absence. Only absence lets an earlier import supply the name.
    fn module_macro(
        &self,
        module: &[String],
        name: &str,
        work: &mut Work,
    ) -> Option<Export<'source>> {
        let file = self.glob_module_file(module)?;
        if self.file_module_paths(file)?.base != module {
            return None;
        }
        let scopes = file.macro_scopes();
        let definition = scopes
            .definitions
            .get(plain(name))
            .and_then(|defs| defs.resolve(u64::MAX, u64::MAX));
        if let Some(change) = scopes.changes.resolve(u64::MAX, u64::MAX)
            && definition.is_none_or(|definition| change.item.end > definition.item.start)
        {
            return None;
        }
        match definition {
            Some(definition) => Some(Export::Defined(
                self.macro_definition(file, definition, work)?,
            )),
            None => Some(Export::Absent),
        }
    }

    fn macro_definition(
        &self,
        file: &File<'source>,
        definition: &StaticRustMacroDefinition,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.blocked(definition.item.start) || file.conditional(definition.item) {
            return None;
        }
        self.module(file, definition.item.start, work)?;
        file.target_at(definition.name).filter(|target| {
            RustSymbolKind::Macro.matches(target.symbol.kind)
                && target.symbol.item_range == definition.item
                && self.available(*target)
        })
    }

    fn macro_import_target(
        &self,
        file: &File<'source>,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.skip_site(written) || file.blocked(written.start) {
            return None;
        }
        let parts = file.use_parts(written, work)?;
        if let [name] = parts.as_slice() {
            return self.textual_macro_import(file, written, name, work);
        }
        let [head, .., name] = parts.as_slice() else {
            return None;
        };
        if !RustKeyword::Crate.matches(head) {
            return None;
        }
        if parts.len() == 2
            && let Some(target) = self.root_macro_target(file, written, name, work)
        {
            return Some(target);
        }

        let source = self.module(file, written.start, work)?;
        let mut path = source.get(..1)?.to_vec();
        path.extend(parts.into_iter().skip(1));
        let reexport = self.imports.at(&path)?.one()?;
        if !namespace_visible(source, &reexport.module, reexport.visibility.as_deref())
            || !self.module_path_visible(source, &reexport.module)
        {
            return None;
        }
        let exporting_file = self.source_files.get(reexport.file.as_str())?;
        let written = exporting_file.facts.rust_uses().get(reexport.place)?.range;
        let original = exporting_file.use_parts(written, work)?;
        let [original] = original.as_slice() else {
            return None;
        };
        let (name, namespace) = reexport.target.split_last()?;
        if namespace != reexport.module.as_slice() || name != original {
            return None;
        }
        self.textual_macro_import(exporting_file, written, original, work)
    }

    fn textual_macro_import(
        &self,
        file: &File<'source>,
        written: ByteRange,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.document.facts.has_errors()
            || file.text(written) != Some(name)
            || file.skip_site(written)
            || file.blocked(written.start)
        {
            return None;
        }
        self.textual_macro_target(file, written, name, work)
    }

    fn root_macro_target(
        &self,
        file: &File<'source>,
        written: ByteRange,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let crate_name = self.module(file, written.start, work)?.first()?;
        self.single_roots
            .get(crate_name)
            .filter(|single| single.0)?;
        let path = [crate_name.clone(), name.to_owned()];
        let target = self
            .stated(TableName::ExportedMacros, path.as_slice())
            .target()?;
        let definition = self.source_files.of(target)?;
        let defining_crate = self
            .module(definition, target.symbol.item_range.start, work)?
            .first()?;
        (defining_crate == crate_name && self.available(target)).then_some(target)
    }
}
