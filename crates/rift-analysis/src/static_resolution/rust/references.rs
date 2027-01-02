//! Rust containment, field accesses, overrides, and type uses.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use rift_core::ReferenceRole;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::{
    ByteRange, RustKeyword, RustStdName, RustSymbolKind, StaticBindingKind, StaticCall,
    StaticCallee, StaticRustUse, SyntaxSymbol,
};

use super::receivers::{ArgumentSite, split_references};
use super::{
    Around, Namespace, Namespaces, ReadCrate, TableName, inherent_member, inner_value,
    is_type_binding, is_value_binding, path_segments, record_declaration, replaced_item_use,
    same_declaration, structural_owner,
};
use crate::analyzer::module::RustConfigurations;
use crate::static_resolution::replay::SharedUses;
use crate::static_resolution::{
    Binding, File, Index, StaticOccurrence, StaticResolution, StaticSource, Target, Work,
    admitted_facts, each_site,
};
use crate::{EnclosingDefinitions, ModulePlacementInput};

/// Whether no local binding can be proved to hold the value read at `read`: it lies in
/// an unsupported region, or in a scope where a replaced prelude attribute
/// expands and an added item can take the name.
fn unproved_read(file: &File<'_>, read: ByteRange) -> bool {
    file.skip_site(read)
        || file.blocked(read.start)
        || file.document.placement.rust_replaced_scope_encloses(read)
}

/// The parent written in the same project file. Its containment does not depend on
/// whether the configuration admits either declaration.
fn authored_parent<'source>(
    file: &File<'source>,
    physical: &OnceLock<crate::EnclosingDefinitions<&'source SyntaxSymbol>>,
    symbol: &SyntaxSymbol,
) -> Option<Target<'source>> {
    if !matches!(
        file.document.placement.origin().location(),
        Some(rift_core::SourceLocation::Project { .. })
    ) || RustSymbolKind::Impl.matches(symbol.kind)
        || inherent_member(file, symbol).is_some()
    {
        return None;
    }
    let container = symbol.container.as_deref()?;
    // Inactive declarations are absent from name lookup. Use physical
    // nesting so a different branch with the same name cannot own this item.
    let parent = if file.inactive(symbol.item_range) {
        let spans = physical.get_or_init(|| {
            crate::EnclosingDefinitions::new(
                file.document
                    .facts
                    .symbols()
                    .iter()
                    .map(|item| (item.item_range.start, item.item_range.end, item)),
            )
        });
        let range = symbol.item_range;
        let parent = *spans.resolve(range.start.checked_sub(1)?, range.end)?;
        if parent.qualified_name != container {
            return None;
        }
        Target {
            file: file.document,
            symbol: parent,
        }
    } else {
        file.parent_callable(symbol)
            .or_else(|| file.qualified_target(container))?
    };
    (!RustSymbolKind::Impl.matches(parent.symbol.kind)).then_some(parent)
}

#[derive(Clone, Copy)]
pub(super) enum ReceiverOwner<'source> {
    /// The owner of a value, with the crate that declares it for the value.
    Target(Target<'source>, ReadCrate<'source>),
    TypePath(ByteRange),
}

#[derive(Default)]
struct ImportQualifierSites {
    seen: BTreeSet<ByteRange>,
    sources: BTreeMap<rift_syntax::ScopeRange, Option<SymbolAddress>>,
}

impl<'source> Index<'source> {
    /// Adds the references with each shared source's written module owner:
    /// those the earlier publication holds when it carries every Rust result, else resolved
    /// here and held for the next one.
    pub(in crate::static_resolution) fn resolve_rust_shared_sources(
        &self,
        shared: &'source [StaticSource<'source>],
        namespace: &ModulePlacementInput<'_>,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) {
        if shared.is_empty() {
            return;
        }
        let (uses, limited) = self.rust_shared_uses.as_ref().map_or_else(
            || self.rust_shared_uses_of(shared, namespace),
            |held| (held.clone(), false),
        );
        work.used = work.used.saturating_add(uses.used);
        if !uses.rows.is_empty() {
            // The rows of the files other crates declare come before these.
            let start = resolution.occurrences.len();
            resolution.rust_shared_start.get_or_insert(start);
            resolution.occurrences.append_shared(&uses.rows);
        }
        resolution.external.append_shared(&uses.external);
        if limited {
            resolution.note_limited_rust();
        } else if let Some(replay) = &resolution.replay {
            replay.hold_shared_uses(uses);
        }
    }

    fn rust_shared_uses_of(
        &self,
        shared: &'source [StaticSource<'source>],
        namespace: &ModulePlacementInput<'_>,
    ) -> (SharedUses, bool) {
        let mut rows = StaticResolution::default();
        let mut work = Work::new();
        let configurations = RustConfigurations::new(namespace);
        let admitted = |target| {
            Self::admitted_binding(
                self.graph,
                Some((&self.provider, self.syntax_publication)),
                target,
            )
        };
        for document in shared {
            if self.leaves_to_base(document.path) {
                continue;
            }
            work.charge();
            let Some(facts) = admitted_facts(document) else {
                continue;
            };
            let configuration =
                configurations.for_file(document.path.as_str(), document.placement.rust_package());
            let file = File::new(document, facts, Some(&configuration), &admitted, &mut work);
            let Some(file) = file else {
                break;
            };
            self.rust_shared_references(&file, &mut work, &mut rows);
        }
        let uses = SharedUses {
            rows: Arc::new(rows.occurrences.take_unsealed()),
            external: Arc::new(rows.external.take_unsealed()),
            used: work.used,
        };
        (uses, rows.limited)
    }

    /// Resolves the calls of a module file several crates of one package declare in each
    /// other crate's module tree, receiver calls included, as Cargo compiles the file once
    /// per crate. A call whose
    /// declaration there differs from the one in the file's own crate adds that declaration.
    pub(super) fn rust_crate_context_calls(
        &self,
        primary: &File<'source>,
        configurations: &OnceLock<RustConfigurations<'source>>,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) {
        let path = primary.document.path.as_str();
        let contexts = self.rust().crate_contexts_of(path);
        if contexts == 0 {
            return;
        }
        let configuration = configurations
            .get_or_init(|| RustConfigurations::new(&self.rust_input))
            .for_file(path, primary.document.placement.rust_package());
        let admitted = |target| {
            Self::admitted_binding(
                self.graph,
                Some((&self.provider, self.syntax_publication)),
                target,
            )
        };
        for context in 0..contexts {
            let Some(mut file) = File::new(
                primary.document,
                primary.facts,
                Some(&configuration),
                &admitted,
                work,
            ) else {
                return;
            };
            file.rust_crate_context = Some(context);
            self.rust_shared_references(&file, work, resolution);
        }
    }

    fn rust_shared_references(
        &self,
        file: &File<'source>,
        work: &mut Work,
        rows: &mut StaticResolution,
    ) {
        self.rust().select_build(file);
        file.place_guards();
        let symbols = file.document.facts.symbols().iter();
        let declared = symbols.filter(|symbol| {
            !(symbol.is_rust_local_binding()
                || symbol.is_rust_module_source()
                || symbol.is_rust_library_root())
        });
        let declarations = EnclosingDefinitions::new(declared.map(|symbol| {
            let range = symbol.item_range;
            (range.start, range.end, symbol)
        }));
        let mut references = StaticResolution::default();
        let mut next = self.resolve_file(file, work, &mut references);
        while let Some(sites) = next {
            next = self.resolve_deferred_sites(file, sites, work, &mut references);
        }
        let inputs = super::RustLateInputs::take(file, &mut references);
        self.rust_extern_aliases(file, &inputs.extern_candidates, work, &mut references);
        self.rust_receivers(file, work, &mut references);
        self.rust_generic_uses(file, work, &mut references);
        self.rust_argument_values(file, work, &mut references);
        self.rust_import_qualifier_reads(file, work, &mut references);
        self.rust_local_bindings(file, true, work, &mut references);
        self.rust_parent_modules(file, &inputs.call_parent_sites, work, &mut references);
        rows.limited |= references.limited;
        let mut owner =
            |range, role| self.rust_shared_owner(file, &declarations, range, role, work);
        for mut occurrence in references.occurrences.into_unsealed() {
            if !matches!(
                occurrence.target,
                rift_provider::NormalizedTarget::Symbol(_)
            ) {
                continue;
            }
            occurrence.edge_from = occurrence
                .edge_from
                .or_else(|| owner(occurrence.callee_range, occurrence.role));
            if occurrence.edge_from.is_some() {
                rows.record(Some(occurrence));
            }
        }
        for mut occurrence in references.external.into_unsealed() {
            occurrence.edge_from = occurrence
                .edge_from
                .or_else(|| owner(occurrence.callee_range, occurrence.role));
            if occurrence.edge_from.is_some() {
                rows.external.push(occurrence);
            }
        }
    }

    /// The innermost declaration around `range` at this placement. The header of an
    /// implementation belongs to the type it is written for.
    fn rust_shared_owner(
        &self,
        file: &File<'source>,
        declarations: &EnclosingDefinitions<&'source SyntaxSymbol>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        let around = declarations.containing(range.start, range.end);
        let around = around.into_iter().flatten().copied();
        let callable = file.enclosing_callable(range).map(|owner| owner.symbol);
        around.chain(callable).find_map(|symbol| {
            let written = Target {
                file: file.document,
                symbol,
            };
            // A projected header still has its written name. Resolve it in this
            // crate, where a use item may give the type another name.
            let owner = if RustSymbolKind::Impl.matches(symbol.kind)
                && let Some(header) = super::enclosing_inherent_impl(file, range.start)
            {
                self.rust()
                    .edge_type_target(file, header.type_path, work)
                    .unwrap_or(written)
            } else {
                written
            };
            let source = self.occurrence(file, range, range, role, owner)?;
            match source.target {
                rift_provider::NormalizedTarget::Symbol(owner) => Some(owner),
                rift_provider::NormalizedTarget::Contribution(_) => None,
            }
        })
    }

    /// Adds authored Rust local definitions and reads on the work left by other references.
    pub(in crate::static_resolution) fn rust_local_bindings(
        &self,
        file: &File<'source>,
        shorthand: bool,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut locals = BTreeMap::new();
        for symbol in file.document.facts.symbols() {
            if symbol.is_rust_shorthand_binding() != shorthand
                || symbol.is_rust_receiver_binding()
                || symbol.is_rust_generic_parameter()
                || symbol.is_rust_library_root()
                || symbol.is_rust_explicit_local_binding()
            {
                continue;
            }
            work.charge();
            if !symbol.is_rust_local_binding() {
                continue;
            }
            let Some(identity) = file
                .document
                .placement
                .logical_identity(&symbol.qualified_name)
            else {
                continue;
            };
            // Under an attribute that the crate replaces, a `let mut` local is placed with
            // its explicit identity: a declaration without proved reads, as in a file
            // that holds the macro itself.
            if file
                .facts
                .rust_mutable_locals()
                .binary_search(&symbol.item_range)
                .is_ok()
                && identity.path().declarations().last().map(String::as_str)
                    != symbol.rust_local_binding_component()
            {
                continue;
            }
            if file.skip_site(symbol.item_range) {
                continue;
            }
            let Some(range) = symbol.name_range else {
                continue;
            };
            let Some(parent) = file.parent_callable(symbol) else {
                continue;
            };
            let target = Target {
                file: file.document,
                symbol,
            };
            if self.rust().imported_pattern(file, range, work) {
                if let Some(identity) = file
                    .document
                    .placement
                    .logical_identity(&symbol.qualified_name)
                {
                    result.rust_pattern_locals.insert(identity.clone());
                }
                continue;
            }
            if let Some(occurrence) =
                self.rust_edge(file, range, EdgeKind::Contains, parent, target)
            {
                locals.insert(range, (target, parent.symbol.item_range));
                result.record(Some(occurrence));
            }
        }
        if locals.is_empty() {
            return;
        }
        let references = &file.facts.references()[file.primary_reference_count..];
        for reference in references.iter().take_while(|reference| {
            file.text(reference.target) != Some(RustKeyword::SelfValue.as_str())
        }) {
            work.charge();
            let read = reference.target;
            let Some(name) = file.text(read) else {
                continue;
            };
            if unproved_read(file, read) {
                continue;
            }
            let Binding::Found(binding) = file.binding(name, read.start, is_value_binding, work)
            else {
                continue;
            };
            let Some(&(target, holder)) = locals.get(&binding.name) else {
                continue;
            };
            if file
                .enclosing_callable(read)
                .is_none_or(|caller| caller.symbol.item_range != holder)
            {
                continue;
            }
            if let Some(occurrence) = self.occurrence(file, read, read, ReferenceRole::Read, target)
            {
                result.record(Some(occurrence));
            }
        }
    }

    /// Adds receiver occurrences after the earlier declaration and reference classes.
    pub(super) fn rust_receivers(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if file.rust_receivers.is_empty() {
            return;
        }
        let mut receivers = BTreeMap::new();
        for &symbol in &file.rust_receivers {
            work.charge();
            let Some((name, method)) = symbol.name_range.zip(file.parent_callable(symbol)) else {
                continue;
            };
            let target = Target {
                file: file.document,
                symbol,
            };
            if let Some(edge) = self.rust_edge(file, name, EdgeKind::Contains, method, target) {
                result.record(Some(edge));
                receivers.insert(method.symbol.item_range, target);
            }
        }
        let references = &file.facts.references()[file.primary_reference_count..];
        for reference in references.iter().rev().take_while(|reference| {
            file.text(reference.target) == Some(RustKeyword::SelfValue.as_str())
        }) {
            work.charge();
            let read = reference.target;
            let Some(method) = file.enclosing_callable(read) else {
                continue;
            };
            let Some(&target) = receivers.get(&method.symbol.item_range) else {
                continue;
            };
            if !method
                .symbol
                .body_range
                .is_some_and(|body| body.encloses(read))
                || file.skip_site(read)
            {
                continue;
            }
            if let Some(occurrence) = self.occurrence(file, read, read, ReferenceRole::Read, target)
            {
                result.record(Some(occurrence));
            }
        }
    }

    /// Adds direct type annotation uses after the earlier occurrence classes.
    pub(super) fn rust_generic_uses(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if file.rust_generics.is_empty() {
            return;
        }
        for reference in file.facts.rust_generic_references() {
            work.charge();
            let Some(&symbol) = file.rust_generics.get(&reference.binding) else {
                continue;
            };
            if file.text(reference.range) != Some(symbol.name.as_str())
                || file.skip_site(reference.range)
                || replaced_item_use(file, reference.range)
            {
                continue;
            }
            let target = Target {
                file: file.document,
                symbol,
            };
            if let Some(occurrence) = self.occurrence(
                file,
                reference.range,
                reference.range,
                reference.role,
                target,
            ) {
                result.record(Some(occurrence));
            }
        }
    }

    /// Retains containment from the selected Cargo file to its authored items.
    pub(super) fn rust_library_root_items(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let Some(root) = file.library_root() else {
            return;
        };
        let from = Target {
            file: file.document,
            symbol: root,
        };
        for symbol in file.document.facts.symbols() {
            work.charge();
            if symbol.container.is_some()
                || symbol.is_package_binding()
                || RustSymbolKind::Impl.matches(symbol.kind)
            {
                continue;
            }
            let Some(name) = symbol.name_range else {
                continue;
            };
            let to = Target {
                file: file.document,
                symbol,
            };
            if let Some(edge) = self.rust_edge(file, name, EdgeKind::Contains, from, to) {
                result.record(Some(edge));
            }
        }
    }

    /// Resolves the written crate tokens at `sites` to the selected library declaration.
    pub(super) fn rust_crate_references(
        &self,
        file: &File<'source>,
        sites: &[ByteRange],
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if sites.is_empty() || file.document.placement.module().is_none() {
            return;
        }
        let Some(root) = self.rust_library_root_target(file) else {
            return;
        };
        let Some(crate_name) = self.rust_root_key(
            root.file.path.as_str(),
            root.file.placement.module_path(),
            None,
        ) else {
            return;
        };
        for &range in sites {
            work.charge();
            if file.text(range) != Some(RustKeyword::Crate.as_str())
                || file.skip_site(range)
                || file.blocked(range.start)
                || self
                    .rust()
                    .module(file, range.start, work)
                    .and_then(|module| module.first())
                    .map(|name| name.strip_suffix(super::test_build::TEST).unwrap_or(name))
                    != Some(crate_name)
            {
                continue;
            }
            if let Some(occurrence) = self.occurrence(file, range, range, ReferenceRole::Read, root)
            {
                result.record(Some(occurrence));
            }
        }
    }

    /// Reads the parent module named by each checked, written relative qualifier but those
    /// at `call_sites`, which the qualified calls resolved.
    pub(super) fn rust_parent_modules(
        &self,
        file: &File<'source>,
        call_sites: &BTreeSet<ByteRange>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let sites = file.facts.rust_parent_module_references();
        if sites.is_empty() {
            return;
        }
        let root = self.rust_library_root_target(file);
        for &range in sites {
            work.charge();
            if call_sites.contains(&range)
                || file.text(range) != Some(RustKeyword::Super.as_str())
                || file.skip_site(range)
                || file.blocked(range.start)
            {
                continue;
            }
            let Some(path) =
                self.rust()
                    .absolute_path(file, range.start, &[RustKeyword::Super.as_str()], work)
            else {
                continue;
            };
            let target = root
                .filter(|target| matches!(path.as_slice(), [name] if self.rust_root_key(target.file.path.as_str(),target.file.placement.module_path(),None) == Some(name.strip_suffix(super::test_build::TEST).unwrap_or(name))))
                .or_else(|| {
                    self.rust()
                        .lookup(file, range.start, &path, Namespace::Type, work)
                        .filter(|target| {
                            RustSymbolKind::Module.matches(target.symbol.kind)
                                && self.rust().key_path(*target).as_deref() == Some(path.as_slice())
                        })
                });
            if let Some(target) = target {
                result.record(self.occurrence(file, range, range, ReferenceRole::Read, target));
            }
        }
    }

    /// Reads the established qualifiers of authored Rust imports after prior references.
    pub(super) fn rust_import_qualifier_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if file.facts.rust_uses().is_empty() {
            return;
        }
        let root = self.rust_library_root_target(file);
        let mut sites = ImportQualifierSites::default();
        for imported in file.facts.rust_uses() {
            work.charge();
            if file.skip_site(imported.range) || file.blocked(imported.range.start) {
                continue;
            }
            self.rust_import_qualifiers(file, imported, root, &mut sites, work, result);
        }
    }

    fn rust_import_qualifiers(
        &self,
        file: &File<'source>,
        imported: &StaticRustUse,
        root: Option<Target<'source>>,
        sites: &mut ImportQualifierSites,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let Some(segments) = import_segments(file, imported, work) else {
            return;
        };
        let names = segments.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        let qualifier_count = segments.len().saturating_sub(usize::from(!imported.glob));
        let position = imported.range.start;
        for (index, &(_, token)) in segments.iter().take(qualifier_count).enumerate() {
            // Grouped leaves share the same physical prefix and lexical scope.
            if !sites.seen.insert(token) {
                continue;
            }
            let prefix = &names[..=index];
            for _ in prefix {
                work.charge();
            }
            let Some(path) = self.rust().absolute_path(file, position, prefix, work) else {
                continue;
            };
            let Some(target) = self
                .rust()
                .lookup(file, position, &path, Namespace::Type, work)
                .filter(|target| qualifier_kind(*target))
                .or_else(|| {
                    if !prefix.first().is_some_and(|head| {
                        RustKeyword::Crate.matches(head)
                            || RustKeyword::SelfValue.matches(head)
                            || RustKeyword::Super.matches(head)
                    }) {
                        return None;
                    }
                    root.filter(|target| matches!(path.as_slice(), [name] if self.rust_root_key(target.file.path.as_str(),target.file.placement.module_path(),None) == Some(name.strip_suffix(super::test_build::TEST).unwrap_or(name))))
                })
            else {
                continue;
            };
            let Some(mut occurrence) =
                self.occurrence(file, token, token, ReferenceRole::Read, target)
            else {
                continue;
            };
            if !matches!(
                occurrence.target,
                rift_provider::NormalizedTarget::Symbol(_)
            ) {
                continue;
            }
            let source = sites
                .sources
                .entry(imported.scope)
                .or_insert_with(|| self.rust_module_from(file, imported.range, work));
            occurrence.edge_from.clone_from(source);
            result.record(Some(occurrence));
        }
    }

    /// Reads the module and type tokens written before a qualified callee's final name.
    pub(in crate::static_resolution) fn rust_call_qualifiers(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for call in file.facts.calls() {
            work.charge();
            if call.callee == StaticCallee::Qualified
                && !file.skip_site(call.range)
                && !file.blocked(call.range.start)
                && !replaced_item_use(file, call.callee_range)
            {
                let _ = self.rust_qualified_callee(file, call, work, result);
            }
        }
    }

    fn rust_qualified_callee(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> Option<()> {
        let position = call.range.start;
        let text = file.text(call.callee_range)?;
        let parts = path_segments(text, work)?;
        let head = *parts.first()?;
        // Associated paths through a trait's Self need an implementing type, even when
        // the final name resolves to a trait item.
        if parts.len() < 2 || RustKeyword::SelfType.matches(head) {
            return None;
        }
        // A body-local item can shadow a module declaration without itself being in the
        // module index. No path through that body-local item is admitted here.
        if !(RustKeyword::Crate.matches(head)
            || RustKeyword::SelfValue.matches(head)
            || RustKeyword::Super.matches(head))
            && Namespaces::local_named(file, position, head, work, qualifier_kind).is_some()
        {
            return None;
        }
        for (index, part) in parts.iter().take(parts.len().saturating_sub(1)).enumerate() {
            let prefix = &parts[..=index];
            // Resolving and copying the prefix takes work for every written segment.
            for _ in prefix {
                work.charge();
            }
            let Some(target) = self
                .rust()
                .resolved_path(file, position, prefix, work)
                .and_then(|path| {
                    self.rust()
                        .lookup(file, position, &path, Namespace::Type, work)
                })
                .filter(|target| qualifier_kind(*target))
            else {
                continue;
            };
            let token = text.as_bytes().subslice_range(part.as_bytes())?;
            let range = ByteRange {
                start: call
                    .callee_range
                    .start
                    .checked_add(u64::try_from(token.start).ok()?)?,
                end: call
                    .callee_range
                    .start
                    .checked_add(u64::try_from(token.end).ok()?)?,
            };
            if let Some(occurrence) =
                self.occurrence(file, range, range, ReferenceRole::Read, target)
                && matches!(
                    occurrence.target,
                    rift_provider::NormalizedTarget::Symbol(_)
                )
            {
                if RustKeyword::Super.matches(part) {
                    result
                        .rust_call_parent_sites
                        .entry(file.document.placement.unit().clone())
                        .or_default()
                        .insert(range);
                }
                result.occurrences.push(occurrence);
            }
        }
        Some(())
    }

    /// The local target of one captured Rust reference.
    fn rust_reference_occurrence(
        &self,
        file: &File<'source>,
        reference: &rift_syntax::StaticReference,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let target = if reference.role == ReferenceRole::Type {
            self.rust().edge_type_target(file, reference.target, work)
        } else {
            self.rust()
                .access(file, reference.target, work)
                .filter(|target| {
                    reference.role != ReferenceRole::Write
                        || RustSymbolKind::Field.matches(target.symbol.kind)
                })
        };
        target.and_then(|target| {
            let mut occurrence = self.occurrence(
                file,
                reference.target,
                reference.target,
                reference.role,
                target,
            )?;
            // The self type names the owner of a nominal impl. A blanket
            // impl owns its block separately from its type parameter.
            if reference.role == ReferenceRole::Type
                && super::enclosing_inherent_impl(file, reference.target.start)
                    .is_some_and(|header| header.type_path == reference.target)
                && self
                    .rust_implementation_source(file, reference.target, work)
                    .is_some_and(|owner| same_declaration(owner, target))
            {
                occurrence.role = ReferenceRole::Unknown;
            }
            if reference.role != ReferenceRole::Type
                && let Some(caller) = file.enclosing_callable(reference.target)
            {
                let source = self.occurrence(
                    file,
                    reference.target,
                    reference.target,
                    reference.role,
                    caller,
                )?;
                if let rift_provider::NormalizedTarget::Symbol(from) = source.target {
                    occurrence.edge_from = Some(from);
                }
            }
            Some(occurrence)
        })
    }

    pub(in crate::static_resolution) fn rust_references(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let references = &file.facts.references()[..file.primary_reference_count];
        let found = each_site(file, references.len(), work, |at, work| {
            let reference = &references[at];
            work.charge();
            if (reference.role == ReferenceRole::Type
                && file
                    .facts
                    .rust_generic_references()
                    .binary_search_by_key(&reference.target, |generic| generic.range)
                    .is_ok())
                || file.skip_site(reference.target)
                || replaced_item_use(file, reference.target)
                || self
                    .rust()
                    .module(file, reference.target.start, work)
                    .is_none()
            {
                return None;
            }
            let occurrence = self.rust_reference_occurrence(file, reference, work);
            if occurrence.is_some() || reference.role != ReferenceRole::Type {
                return Some((occurrence, None));
            }
            let (range, role) = (reference.target, reference.role);
            let external = self.external_type(file, range, work);
            let external =
                external.and_then(|target| Self::external_site(file, range, range, role, target));
            Some((None, external))
        });
        for (reference, found) in references.iter().zip(found) {
            match found {
                Some((_, Some(external))) => result.external.push(external),
                Some((occurrence, None)) => {
                    Self::record_reference(file, reference, (occurrence, false), result);
                }
                None => {}
            }
        }
        self.rust_declaration_edges(file, work, result);
        self.rust_operators(file, work, result);
        let uses = file.facts.rust_uses();
        let found = each_site(file, uses.len(), work, |at, work| {
            let imported = &uses[at];
            work.charge();
            let target = if imported.glob {
                self.rust().import(file, imported.range, work)
            } else {
                self.rust().written_import(file, imported.range, work)
            };
            target
                .and_then(|target| self.rust_import_occurrence(file, imported.range, target, work))
        });
        for (imported, occurrence) in uses.iter().zip(found) {
            if imported.glob {
                self.record_glob_import(file, imported, occurrence, work, result);
            } else {
                result.record(occurrence);
            }
        }
    }

    /// Local types own their implementations. When the self type belongs to
    /// another owner or is a type parameter, the block itself owns the edges.
    pub(in crate::static_resolution) fn rust_implementation_source(
        &self,
        file: &File<'source>,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let rust = self.rust();
        let name = file.text(written)?;
        let header = file.target_at(written).filter(|target| {
            RustSymbolKind::Impl.matches(target.symbol.kind) && rust.available(*target)
        });
        if file.skip_site(written) || replaced_item_use(file, written) {
            return None;
        }
        if let Binding::Found(binding) = file.binding(name, written.start, is_type_binding, work)
            && binding.kind == StaticBindingKind::RustTypeParameter
        {
            return header;
        }
        // The grammar also calls a shadowed primitive a primitive.
        if rift_syntax::RustPrimitive::parse(name).is_some()
            && let Some(path) = rust.resolved_path(file, written.start, &[name], work)
            && let Some(local) = rust.lookup(file, written.start, &path, Namespace::Type, work)
        {
            return Some(local);
        }
        if let Some(owner) = rust.edge_type_target(file, written, work) {
            return Some(owner);
        }
        let header = header?;
        if rift_syntax::RustPrimitive::parse(name).is_some()
            || self.external_type(file, written, work).is_some()
        {
            return Some(header);
        }
        None
    }

    /// The edges from each container and to each overridden trait member.
    fn rust_declaration_edges(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let symbols = file.document.facts.symbols();
        let physical = OnceLock::new();
        let found = each_site(file, symbols.len(), work, |at, work| {
            let symbol = &symbols[at];
            let mut edges = Vec::new();
            if symbol.is_rust_local_binding() || symbol.is_rust_library_root() {
                return edges;
            }
            work.charge();
            let target = Target {
                file: file.document,
                symbol,
            };
            let range = symbol.name_range.unwrap_or(symbol.item_range);
            let written = authored_parent(file, &physical, symbol);
            if let Some(parent) = written {
                edges.push(self.rust_edge(file, range, EdgeKind::Contains, parent, target));
            }
            if file.skip_site(symbol.item_range)
                || self
                    .rust()
                    .module(file, symbol.item_range.start, work)
                    .is_none()
            {
                return edges;
            }
            if written.is_none() {
                let parent = if let Some(block) = inherent_member(file, symbol) {
                    self.rust_implementation_source(file, block.type_path, work)
                } else {
                    self.rust().container(file, symbol, work)
                };
                if let Some(parent) = parent {
                    edges.push(self.rust_edge(file, range, EdgeKind::Contains, parent, target));
                }
            }
            if (symbol.kinds.contains(&SymbolKind::Callable)
                || RustSymbolKind::Constant.matches(symbol.kind)
                || RustSymbolKind::TypeAlias.matches(symbol.kind))
                && let Some(base) = self.rust().trait_member(file, symbol, work)
            {
                edges.push(self.rust_edge(file, range, EdgeKind::Overrides, target, base));
            }
            edges
        });
        for edge in found.into_iter().flatten() {
            result.record(edge);
        }
    }

    pub(in crate::static_resolution) fn rust_import_occurrence(
        &self,
        file: &File<'source>,
        range: ByteRange,
        target: Target<'source>,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Import, target)?;
        occurrence.edge_from = self.rust_module_from(file, range, work);
        Some(occurrence)
    }

    /// The module whose `use` declaration stands at `range`. A reexport declares its name
    /// there as well, and that name imports nothing.
    pub(in crate::static_resolution) fn rust_module_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<rift_protocol::identity::SymbolAddress> {
        let imported = file.rust_imports().at(range)?;
        if imported.scope == rift_syntax::ScopeRange::File {
            return file.document.placement.module().cloned();
        }
        let source = self.rust().import_source(file, range, work)?;
        let source = self.occurrence(file, range, range, ReferenceRole::Import, source)?;
        match source.target {
            rift_provider::NormalizedTarget::Symbol(from) => Some(from),
            rift_provider::NormalizedTarget::Contribution(_) => None,
        }
    }

    fn rust_edge(
        &self,
        file: &File<'source>,
        range: ByteRange,
        kind: EdgeKind,
        from: Target<'source>,
        to: Target<'source>,
    ) -> Option<StaticOccurrence> {
        // These are declaration edges with their own kind. The declaration
        // token is not a value read, even when a glob imports the same name.
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, to)?;
        let source = self.occurrence(file, range, range, ReferenceRole::Unknown, from)?;
        let rift_provider::NormalizedTarget::Symbol(from) = source.target else {
            return None;
        };
        occurrence.edge_kind = Some(kind);
        occurrence.edge_from = Some(from);
        Some(occurrence)
    }
}

/// The token spans of an import, including the prefixes inherited from enclosing groups.
fn import_segments<'source>(
    file: &File<'source>,
    imported: &StaticRustUse,
    work: &mut Work,
) -> Option<Vec<(&'source str, ByteRange)>> {
    let mut segments = Vec::new();
    for &range in &imported.path {
        work.charge();
        let text = file.text(range)?;
        for name in path_segments(text, work)? {
            let token = text.as_bytes().subslice_range(name.as_bytes())?;
            segments.push((
                name,
                ByteRange {
                    start: range.start.checked_add(u64::try_from(token.start).ok()?)?,
                    end: range.start.checked_add(u64::try_from(token.end).ok()?)?,
                },
            ));
        }
    }
    Some(segments)
}

fn qualifier_kind(target: Target<'_>) -> bool {
    target.symbol.kinds.contains(&SymbolKind::Module)
        || target.symbol.kinds.contains(&SymbolKind::Type)
}

impl<'source> Namespaces<'source> {
    pub(super) fn access(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let member = self.member_call(file, range);
        if !matches!(member, rift_syntax::StaticCallMatch::Missing) {
            let rift_syntax::StaticCallee::Member { receiver, member } = member.unique()?.callee
            else {
                return None;
            };
            return self.receiver_method(file, receiver, file.text(member)?, work);
        }
        let (receiver, member) = file.text(range)?.rsplit_once('.')?;
        let receiver = ByteRange {
            start: range.start,
            end: range
                .start
                .checked_add(u64::try_from(receiver.len()).ok()?)?,
        };
        let ReceiverOwner::Target(owner, declared) = self.receiver_owner(file, receiver, work)?
        else {
            return None;
        };
        let mut path = self.key_path(self.field_owner(owner))?;
        path.push(member.trim().to_owned());
        self.field_at(file, range.start, &path).filter(|target| {
            RustSymbolKind::Field.matches(target.symbol.kind)
                && self.declaration_visible_in_crate(file, range.start, *target, declared, work)
        })
    }

    pub(super) fn field_at(
        &self,
        file: &File<'source>,
        position: u64,
        path: &[String],
    ) -> Option<Target<'source>> {
        match self.guarded(file, position, path, TableName::Fields) {
            super::Stated::Missing => self
                .stated(TableName::Fields, path)
                .target()
                .filter(|field| self.available(*field)),
            other => other.target(),
        }
    }

    pub(super) fn receiver_method(
        &self,
        file: &File<'source>,
        receiver: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.receiver_method_in_crate(file, receiver, member, work)
            .map(|(method, _)| method)
    }

    /// The method `member` of the value at `receiver`, with the crate that declares it for
    /// the call: the crate of the receiver's owner.
    pub(super) fn receiver_method_in_crate(
        &self,
        file: &File<'source>,
        receiver: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let method = self.receiver_method_at_owner(file, receiver, member, work);
        // A suspended owner is still being resolved. Following its written
        // return type here would re-enter the very same chain of calls.
        // The same applies to reference walks that are unwinding at their limit.
        if method.is_some() || work.rust_owners.waits() || work.rust_owners.references_cut() {
            return method;
        }
        // A written pointer type can itself come from a method call.
        if !work.rust_owners.enter_references() {
            return None;
        }
        let method = self.pointer_method(file, receiver, member, work);
        if work.rust_owners.leave_references() {
            work.rust_owners.end_walk(file, "pointer receivers");
            return None;
        }
        method
    }

    fn receiver_method_at_owner(
        &self,
        file: &File<'source>,
        receiver: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let type_path = match self.receiver_owner(file, receiver, work)? {
            ReceiverOwner::Target(owner, declared) => {
                return self
                    .receiver_method_of(
                        file,
                        (Some(receiver), ArgumentSite::Receiver(receiver)),
                        receiver.start,
                        (owner, member),
                        work,
                    )
                    .or_else(|| self.returned_deref_member(file, receiver, owner, member, work))
                    .map(|method| (method, declared));
            }
            ReceiverOwner::TypePath(type_path) => type_path,
        };
        let name = file.text(type_path)?;
        let Binding::Found(parameter) = file.binding(name, type_path.start, is_type_binding, work)
        else {
            return None;
        };
        if parameter.kind != StaticBindingKind::RustTypeParameter {
            return None;
        }
        self.bound_member(
            file,
            (receiver.start, Some(receiver)),
            parameter,
            member,
            work,
        )
        .map(|method| (method, ReadCrate::reader(file)))
    }

    /// Collect all bounds before choosing a receiver form, including
    /// methods inherited from a supertrait of a directly named bound.
    pub(super) fn bound_member(
        &self,
        file: &File<'source>,
        (position, receiver): (u64, Option<ByteRange>),
        parameter: &rift_syntax::StaticBinding,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        use super::trait_objects::{Bound, BoundReceiver};
        let bounds = self
            .bounds
            .get(&(file.document.path.as_str(), parameter.name))?;
        let mut owners = Vec::new();
        for &bound in bounds {
            work.charge();
            if let Bound::Trait(owner) = self.method_bound(file, bound, member, work)? {
                owners.push(owner);
            }
        }
        let read = receiver.map(|receiver| self.value_references(file, receiver, work));
        let site = read.as_ref().map_or(BoundReceiver::Path, |read| {
            BoundReceiver::Method(read.known())
        });
        self.trait_bound_method((file, position), owners, member, site, work)
    }

    /// Reads the owner of the value at `range`. Each owner it follows from is asked for with
    /// [`Self::receiver_owner`], which ends this read when it has to wait for one.
    pub(super) fn read_receiver_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let call = self.initializer(file, range);
        if !matches!(call, rift_syntax::StaticCallMatch::Missing) {
            return self.call_owner(file, call.unique()?, work);
        }
        if let Some(operation) = super::operators::operation_at(file, range) {
            let ((declaring, written), _) = self.operation_result(file, operation, work)?;
            let (owner, declared) = self.edge_type_target_in_crate(declaring, written, work)?;
            return Some(ReceiverOwner::Target(owner, declared));
        }
        if let Some(branches) = file.facts.rust_branch_values(range) {
            return self.branches_owner(file, branches, work);
        }
        if let Some((around, value)) = inner_value(file, range) {
            return match around {
                Around::Try => self.tried_owner(file, value, work),
                Around::Reference(_) | Around::Parentheses => {
                    self.receiver_owner(file, value, work)
                }
            };
        }
        if let Some((receiver, member)) = file.text(range)?.rsplit_once('.') {
            if member.trim().starts_with(|c: char| c.is_ascii_digit()) {
                let written = self.numbered_field_type(file, range, work)?;
                let (declaring, ty) = self.type_behind(written, work)?.written;
                let (owner, ended) = self.edge_type_target_in_crate(declaring, ty, work)?;
                return (!structural_owner(owner)).then_some(ReceiverOwner::Target(owner, ended));
            }
            let receiver = ByteRange {
                start: range.start,
                end: range
                    .start
                    .checked_add(u64::try_from(receiver.len()).ok()?)?,
            };
            let ReceiverOwner::Target(target, declared) =
                self.receiver_owner(file, receiver, work)?
            else {
                return None;
            };
            let holder = self.field_owner(target);
            let mut path = self.key_path(holder)?;
            path.push(member.trim().to_owned());
            let field = self
                .stated(TableName::Fields, &path)
                .target()
                .filter(|target| {
                    self.available(*target)
                        && self.declaration_visible_in_crate(
                            file,
                            range.start,
                            *target,
                            declared,
                            work,
                        )
                })?;
            // The field's type is read in the crate that declares the field for the
            // value; its members belong to the crate that type resolves in.
            let found = self.field_type(declared, field, &path)?;
            let written = |work: &mut Work| self.written_field(declared, (holder, field), work);
            return self
                .behind_alias(found, written, work)
                .map(|(owner, ended)| ReceiverOwner::Target(owner, ended));
        }
        let receiver = file.text(range)?.trim();
        let read = |owner| ReceiverOwner::Target(owner, ReadCrate::reader(file));
        match file.binding(receiver, range.start, is_value_binding, work) {
            Binding::Found(binding) => match binding.kind {
                // The members of the value are read in the crate its type path ends in.
                StaticBindingKind::RustReceiver { type_path } => {
                    let Some(found) = self.edge_type_target_in_crate(file, type_path, work) else {
                        return Some(ReceiverOwner::TypePath(type_path));
                    };
                    self.behind_alias(found, |_| Some((file, type_path)), work)
                        .map(|(owner, ended)| ReceiverOwner::Target(owner, ended))
                }
                StaticBindingKind::RustValue { initializer, .. } => {
                    self.receiver_owner(file, initializer, work)
                }
                StaticBindingKind::Shadow => self
                    .pattern_owner(file, binding, work)
                    .or_else(|| self.closure_parameter_owner(file, binding, work)),
                StaticBindingKind::Local | StaticBindingKind::RustUse { .. } => {
                    self.unit_value_owner(file, range, work).map(read)
                }
                _ => None,
            },
            Binding::Missing => self.unit_value_owner(file, range, work).map(read),
            Binding::Blocked => None,
        }
    }

    /// A unit struct constructor is a value of the struct type. Value bindings have
    /// precedence over a name in the type namespace.
    pub(super) fn unit_value_owner(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let written = file.text(range)?;
        let unit = |target: &Target<'_>| {
            RustSymbolKind::Struct.matches(target.symbol.kind) && target.symbol.body_range.is_none()
        };
        match file.binding(written, range.start, is_value_binding, work) {
            Binding::Found(binding) if binding.kind == StaticBindingKind::Local => {
                if self
                    .module_scope(file, range.start, work)
                    .is_some_and(|scope| binding.scope != scope && binding.scope.encloses(scope))
                {
                    return None;
                }
                return file
                    .target_at(binding.name)
                    .filter(unit)
                    .filter(|target| self.available(*target));
            }
            Binding::Found(binding)
                if !matches!(binding.kind, StaticBindingKind::RustUse { .. }) =>
            {
                return None;
            }
            Binding::Blocked => return None,
            _ => {}
        }
        let parts = path_segments(written, work)?;
        let path = self.resolved_path(file, range.start, &parts, work)?;
        if self.claimed(Namespace::ConstantOrStatic, &path) || self.claimed(Namespace::Value, &path)
        {
            return None;
        }
        self.lookup(file, range.start, &path, Namespace::Type, work)
            .filter(unit)
    }

    /// The owner every branch of an `if` or `match` agrees on.
    fn branches_owner(
        &self,
        file: &File<'source>,
        branches: &[ByteRange],
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let mut agreed: Option<(Target<'source>, ReadCrate<'source>)> = None;
        for &branch in branches {
            let ReceiverOwner::Target(owner, declared) = self.receiver_owner(file, branch, work)?
            else {
                return None;
            };
            // A branch can reach a structural type by a coercion that the others show.
            let differs = agreed.is_some_and(|(agreed, first)| {
                !same_declaration(agreed, owner) || first != declared
            });
            if differs || structural_owner(owner) {
                return None;
            }
            agreed = Some((owner, declared));
        }
        agreed.map(|(owner, declared)| ReceiverOwner::Target(owner, declared))
    }

    /// The owner of the value `call` returns.
    fn call_owner(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        if let Some((owner, declared)) = self.cloned_owner(file, call, work) {
            return Some(ReceiverOwner::Target(owner, declared));
        }
        let resolved = self.call_in_crate(file, call, work);
        if resolved.is_none()
            && let StaticCallee::Member { receiver, member } = call.callee
            && rift_syntax::RustStdName::Unwrap.matches(file.text(member)?)
            && file.facts.rust_list(call.range)?.is_empty()
        {
            return self.tried_owner(file, receiver, work);
        }
        let (callable, declared) = resolved.or_else(|| {
            if call.callee != StaticCallee::Unsupported {
                return None;
            }
            self.function_field(file, call.callee_range, work)
        })?;
        // A struct expression or tuple struct constructor makes a value of that struct.
        if RustSymbolKind::Struct.matches(callable.symbol.kind) {
            return Some(ReceiverOwner::Target(callable, declared));
        }
        // The declared type is read in the crate of the callable; its owner belongs to
        // the crate that type resolves in.
        let Some(returned) = self.returned(declared, callable) else {
            let written = self.written_return(declared, callable)?;
            return self.generic_result(file, call, callable, written, work);
        };
        let found = (returned.owner, returned.owner_crate(declared));
        let written = |_: &mut Work| self.written_return(declared, callable);
        self.behind_alias(found, written, work)
            .map(|(owner, ended)| ReceiverOwner::Target(owner, ended))
    }

    /// The owner of a closure parameter passed to a local function: the callee declares
    /// the argument with a type parameter bounded by `Fn`, `FnMut` or `FnOnce`, the
    /// bound's parameter at the closure parameter's position is (a reference to) another
    /// type parameter of the callee, and the argument for the callee parameter declared
    /// with that type parameter has a known owner. A tuple pattern takes the element of a
    /// tuple argument. A method of a standard iterator gives the item of the container the
    /// iterator is made from. Any other shape leaves the parameter unresolved.
    fn closure_parameter_owner(
        &self,
        file: &File<'source>,
        binding: &rift_syntax::StaticBinding,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let closure = binding.scope;
        // The call around a closure is among the last ones that start before it.
        let calls = file.facts.closure_calls();
        let before = calls.partition_point(|(call, _)| call.start <= closure.start);
        let (call_range, arguments) = calls
            .get(..before)?
            .iter()
            .rev()
            .find(|(_, arguments)| arguments.contains(&closure))?;
        let index = arguments.iter().position(|argument| *argument == closure)?;
        let offset = usize::try_from(binding.name.start.checked_sub(closure.start)?).ok()?;
        let (parameter, element) = closure_parameter_position(file.text(closure)?, offset)?;
        let call = self.initializer(file, *call_range).unique()?;
        let member = matches!(call.callee, rift_syntax::StaticCallee::Member { .. });
        let Some((callee, _)) = self.call_in_crate(file, call, work) else {
            return self.iterated_owner(file, call, (arguments, binding), work);
        };
        if !callee.symbol.kinds.contains(&SymbolKind::Callable) {
            return None;
        }
        record_declaration(callee);
        let facts = callee.file.facts.static_facts()?;
        let text = |range: ByteRange| source_text(callee.file.source, range);
        let parameters = callee_parameters(callee, member)?;
        let declared = |parameter: &rift_syntax::StaticBinding| match parameter.kind {
            StaticBindingKind::RustReceiver { type_path } => text(type_path),
            _ => None,
        };
        let type_parameter = |name: &str| {
            facts.bindings().iter().find(|candidate| {
                candidate.kind == StaticBindingKind::RustTypeParameter
                    && candidate.scope.encloses(callee.symbol.item_range)
                    && text(candidate.name) == Some(name)
            })
        };
        let bound_parameter = type_parameter(declared(parameters.get(index)?)?)?;
        let mut selected = None;
        for &bound in self
            .bounds
            .get(&(callee.file.path.as_str(), bound_parameter.name))?
        {
            work.charge();
            let Some(written) = closure_bound_parameter(text(bound)?, parameter) else {
                continue;
            };
            if selected.replace(written).is_some() {
                return None;
            }
        }
        let mut written = strip_reference(selected?);
        if let Some(element) = element
            && written.starts_with('(')
        {
            written = strip_reference(tuple_elements(written)?.get(element)?);
        }
        type_parameter(written)?;
        let position = parameters
            .iter()
            .position(|candidate| declared(candidate).map(strip_reference) == Some(written))?;
        let mut argument = *arguments.get(position)?;
        if let Some(element) = element
            && !selected?.contains('(')
        {
            argument = tuple_element_range(file, argument, element)?;
        }
        let argument = dereferenced(file, super::reference_operand(file, argument))?;
        self.receiver_owner(file, argument, work)
    }

    /// `value.clone()` without a local `clone` for the receiver's type: the standard
    /// `Clone::clone` returns the receiver's type (`T` for a `T: Clone` receiver, else the
    /// reference itself), whose members are the same.
    pub(super) fn cloned_owner(
        &self,
        file: &File<'source>,
        call: &rift_syntax::StaticCall,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        const CLONE_CALL: &str = ".clone()";

        let rift_syntax::StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        let written = file.text(call.range)?;
        if !RustStdName::Clone.matches(file.text(member)?)
            || !written
                .chars()
                .rev()
                .filter(|character| !character.is_whitespace())
                .take(CLONE_CALL.len())
                .eq(CLONE_CALL.chars().rev())
        {
            return None;
        }
        let ReceiverOwner::Target(owner, declared) = self.receiver_owner(file, receiver, work)?
        else {
            return None;
        };
        let mut path = self.key_path(self.field_owner(owner))?;
        path.push(RustStdName::Clone.as_str().to_owned());
        (!self.has_method(&path) && !self.has_member(&path)).then_some((owner, declared))
    }

    /// The function-pointer field a parenthesized callee reads, with the crate that
    /// declares it for the call: the crate of the value that holds the field.
    fn function_field(
        &self,
        file: &File<'source>,
        mut range: ByteRange,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        // Only a captured field expression can supply a function-pointer return.
        // Parenthesized invocation syntax keeps the field's original inner range.
        while file
            .text(range)
            .is_some_and(|text| text.starts_with('(') && text.ends_with(')'))
        {
            range.start = range.start.checked_add(1)?;
            range.end = range.end.checked_sub(1)?;
            let text = file.text(range)?;
            range.start = range
                .start
                .checked_add(u64::try_from(text.len() - text.trim_start().len()).ok()?)?;
            range.end = range
                .end
                .checked_sub(u64::try_from(text.len() - text.trim_end().len()).ok()?)?;
        }
        if !file
            .facts
            .references()
            .iter()
            .any(|reference| reference.target == range && reference.role == ReferenceRole::Read)
        {
            return None;
        }
        let (receiver, member) = file.text(range)?.rsplit_once('.')?;
        let receiver = ByteRange {
            start: range.start,
            end: range
                .start
                .checked_add(u64::try_from(receiver.len()).ok()?)?,
        };
        let ReceiverOwner::Target(owner, declared) = self.receiver_owner(file, receiver, work)?
        else {
            return None;
        };
        let mut path = self.key_path(self.field_owner(owner))?;
        path.push(member.trim().to_owned());
        self.stated(TableName::Fields, &path)
            .target()
            .filter(|target| {
                self.available(*target)
                    && self.declaration_visible(file, range.start, *target, work)
            })
            .map(|field| (field, declared))
    }

    /// The declaration that contains `symbol`. The header of an implementation is a contribution of
    /// the type it names, so a module holding it contains it only when it declares the type.
    fn container(
        &self,
        file: &File<'source>,
        symbol: &'source SyntaxSymbol,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let parent = self.parent(file, symbol, work)?;
        if !RustSymbolKind::Impl.matches(symbol.kind) {
            return Some(parent);
        }
        let path = self.key_path(Target {
            file: file.document,
            symbol,
        })?;
        let holder = self.key_path(parent)?;
        let declares = path
            .split_last()
            .is_some_and(|(_, owner)| owner == holder.as_slice());
        // The written path of a foreign type keeps its header below the module of the block.
        let foreign = path.len() > holder.len()
            && path.starts_with(&holder)
            && !self.has_item(TableName::Types, &path);
        (declares || foreign).then_some(parent)
    }

    fn parent(
        &self,
        file: &File<'source>,
        symbol: &SyntaxSymbol,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if let Some(container) = symbol.container.as_deref() {
            if let Some(target) = file
                .parent_callable(symbol)
                .or_else(|| file.qualified_target(container))
            {
                return Some(target);
            }
            if container.contains("@block") {
                return None;
            }
            let implementation = file.first_implementation_around(symbol.item_range, |_| true)?;
            return self.edge_type_target(file, implementation.type_path, work);
        }
        let path = self.module(file, symbol.item_range.start, work)?;
        self.guarded(file, symbol.item_range.start, path, TableName::Types)
            .target()
            .or_else(|| self.item(TableName::Types, path).target())
            .filter(|target| {
                target.symbol.item_range != symbol.item_range
                    || target.file.path != file.document.path
            })
    }

    pub(super) fn trait_member(
        &self,
        file: &File<'source>,
        symbol: &SyntaxSymbol,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let implementation = inherent_member(file, symbol)?;
        let edge = file.heritage_from(implementation.type_path).next()?;
        let owner = self.edge_type_target(file, edge.target, work)?;
        let mut path = self.key_path(owner)?;
        path.push(symbol.name.clone());
        self.guarded(file, symbol.item_range.start, &path, TableName::Members)
            .target()
            .or_else(|| self.member_at(&path))
    }
}

/// The closure parameter at byte `offset` of a closure's text: its position, and the element
/// position when the parameter is a tuple pattern. Annotated or nested patterns give none.
fn closure_parameter_position(closure: &str, offset: usize) -> Option<(usize, Option<usize>)> {
    let open = closure.find('|')?;
    let close = open
        .checked_add(1)?
        .checked_add(closure.get(open + 1..)?.find('|')?)?;
    if offset <= open || offset >= close {
        return None;
    }
    let mut start = open + 1;
    for (index, parameter) in split_top_level(closure.get(open + 1..close)?)?
        .into_iter()
        .enumerate()
    {
        let end = start + parameter.len();
        if (start..end).contains(&offset) {
            let trimmed = parameter.trim();
            if trimmed.contains(':') {
                return None;
            }
            let Some(inner) = trimmed
                .strip_prefix('(')
                .and_then(|rest| rest.strip_suffix(')'))
            else {
                return Some((index, None));
            };
            let inner_start = start + parameter.find('(')? + 1;
            let mut element_start = inner_start;
            for (element, written) in split_top_level(inner)?.into_iter().enumerate() {
                let element_end = element_start + written.len();
                if (element_start..element_end).contains(&offset) {
                    return (!written.contains(['(', '[', '{'])).then_some((index, Some(element)));
                }
                element_start = element_end + 1;
            }
            return None;
        }
        start = end + 1;
    }
    None
}

/// Comma-separated parts at nesting depth zero; unbalanced text gives none.
pub(super) fn split_top_level(text: &str) -> Option<Vec<&str>> {
    split_top_level_on(text, b',')
}

/// Parts separated by `separator` outside balanced type and expression groups.
pub(super) fn split_top_level_on(text: &str, separator: u8) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' | b'<' => depth = depth.checked_add(1)?,
            b'>' if index > 0 && bytes[index - 1] == b'-' => {}
            b')' | b']' | b'}' | b'>' => depth = depth.checked_sub(1)?,
            byte if *byte == separator && depth == 0 => {
                parts.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    if !text[start..].trim().is_empty() {
        parts.push(&text[start..]);
    }
    Some(parts)
}

/// The parameter type at `position` of an `Fn(..)`, `FnMut(..)` or `FnOnce(..)` bound.
fn closure_bound_parameter(bound: &str, position: usize) -> Option<&str> {
    let bound = bound.trim();
    let rest = ["FnOnce", "FnMut", "Fn"]
        .iter()
        .find_map(|name| bound.strip_prefix(name))?
        .trim_start()
        .strip_prefix('(')?;
    let mut depth = 1_usize;
    let mut close = None;
    for (index, byte) in rest.bytes().enumerate() {
        match byte {
            b'(' => depth = depth.checked_add(1)?,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            _ => {}
        }
    }
    split_top_level(&rest[..close?])?
        .get(position)
        .map(|written| written.trim())
}

/// A written type without leading `&`, `&mut` and lifetime references.
fn strip_reference(written: &str) -> &str {
    split_references(written).1
}

/// The elements of a parenthesized tuple type or expression with at least one comma.
fn tuple_elements(written: &str) -> Option<Vec<&str>> {
    let inner = written.trim().strip_prefix('(')?.strip_suffix(')')?;
    let elements = split_top_level(inner)?;
    (elements.len() > 1 || inner.trim_end().ends_with(','))
        .then(|| elements.into_iter().map(str::trim).collect())
}

/// The range of element `element` of the tuple expression at `range`.
fn tuple_element_range(file: &File<'_>, range: ByteRange, element: usize) -> Option<ByteRange> {
    let text = file.text(range)?;
    let inner = text.trim_end().strip_prefix('(')?.strip_suffix(')')?;
    let mut start = 1;
    for (index, written) in split_top_level(inner)?.into_iter().enumerate() {
        if index == element {
            let leading = written.len() - written.trim_start().len();
            let begin = range
                .start
                .checked_add(u64::try_from(start + leading).ok()?)?;
            return Some(ByteRange {
                start: begin,
                end: begin.checked_add(u64::try_from(written.trim().len()).ok()?)?,
            });
        }
        start += written.len() + 1;
    }
    None
}

/// What `calls` holds for `call`. The calls are in the order of the source, one around another
/// before it.
pub(super) fn call_arguments<T>(calls: &[(ByteRange, T)], call: ByteRange) -> Option<&T> {
    let order = |range: ByteRange| (range.start, Reverse(range.end));
    let at = calls.binary_search_by_key(&order(call), |(range, _)| order(*range));
    calls.get(at.ok()?).map(|(_, arguments)| arguments)
}

pub(super) fn source_text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

/// The declared parameters of a callee in order, without `self` for a method call.
pub(super) fn callee_parameters(
    callee: Target<'_>,
    member: bool,
) -> Option<Vec<&rift_syntax::StaticBinding>> {
    record_declaration(callee);
    let facts = callee.file.facts.static_facts()?;
    let body = callee.symbol.body_range?;
    let mut parameters = facts
        .bindings()
        .iter()
        .filter(|candidate| {
            candidate.scope == callee.symbol.item_range
                && candidate.name.start < body.start
                && matches!(
                    candidate.kind,
                    StaticBindingKind::RustReceiver { .. }
                        | StaticBindingKind::Shadow
                        | StaticBindingKind::RustValue { .. }
                )
        })
        .collect::<Vec<_>>();
    parameters.sort_by_key(|candidate| candidate.name.start);
    if member {
        parameters.retain(|candidate| {
            source_text(callee.file.source, candidate.name) != Some(RustKeyword::SelfValue.as_str())
        });
    }
    Some(parameters)
}

/// The operand of a written `*value`, else the range itself.
pub(super) fn dereferenced(file: &File<'_>, range: ByteRange) -> Option<ByteRange> {
    let Some(rest) = file.text(range)?.strip_prefix('*') else {
        return Some(range);
    };
    Some(ByteRange {
        start: range
            .end
            .checked_sub(u64::try_from(rest.trim_start().len()).ok()?)?,
        end: range.end,
    })
}

#[cfg(test)]
mod written_parameter_tests {
    use super::{closure_bound_parameter, closure_parameter_position, split_top_level};

    #[test]
    fn top_level_parts_skip_nested_groups_and_return_arrows() {
        assert_eq!(
            split_top_level("fn(u8) -> u8, &mut T, [u8; 2]"),
            Some(vec!["fn(u8) -> u8", " &mut T", " [u8; 2]"])
        );
        assert_eq!(
            split_top_level("Vec<(A, B)>, C"),
            Some(vec!["Vec<(A, B)>", " C"])
        );
        assert_eq!(split_top_level("A, (B"), None);
        assert_eq!(split_top_level("A)"), None);
    }

    #[test]
    fn closure_parameters_name_their_position_and_tuple_element() {
        let closure = "|index, (left, right), typed: u8| left";
        let at = |name: &str| closure.find(name).expect("written parameter");
        assert_eq!(
            closure_parameter_position(closure, at("index")),
            Some((0, None))
        );
        assert_eq!(
            closure_parameter_position(closure, at("left")),
            Some((1, Some(0)))
        );
        assert_eq!(
            closure_parameter_position(closure, at("right")),
            Some((1, Some(1)))
        );
        // An annotated parameter states its own type; the bound gives it none.
        assert_eq!(closure_parameter_position(closure, at("typed")), None);
        // A name in the closure body is no parameter.
        assert_eq!(closure_parameter_position(closure, closure.len() - 2), None);
    }

    #[test]
    fn closure_bounds_name_the_written_parameter_type() {
        assert_eq!(
            closure_bound_parameter("FnMut(fn(u8) -> u8, &mut T) -> bool", 1),
            Some("&mut T")
        );
        assert_eq!(closure_bound_parameter("Fn((A, B))", 0), Some("(A, B)"));
        assert_eq!(closure_bound_parameter("Send", 0), None);
        assert_eq!(closure_bound_parameter("FnOnce(T)", 1), None);
    }
}
