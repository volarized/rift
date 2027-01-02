//! ECMAScript containment, access, type usage, and override facts.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptExtension;
use rift_syntax::EcmaScriptKeyword;
use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ReferenceRole, SourceLocation, SourceRange};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_provider::NormalizedTarget;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticCall, StaticCallee, StaticReference,
    SyntaxExportBinding, SyntaxExportKind, SyntaxSymbol, TypeScriptDialect,
    TypeScriptSyntaxProvider,
};

use super::external::ExternalTypeUse;
use super::javascript::{AssignedMemberSite, ImportKind, MemberMode, ModuleMode, js_binding};
use super::javascript_exports::{self, is_declaration_file, matches_export_form};
use super::javascript_parameters::ParameterReads;
use super::replay::module_name;
use super::{Binding, File, Index, StaticOccurrence, StaticResolution, Target, Work, each_site};
use crate::analyzer::module::typescript::{self, Loader};

/// What one use of a name leads to, before the result of its file takes it over.
struct ReferenceSite {
    occurrence: Option<StaticOccurrence>,
    /// Whether the name has a declaration in the selected sources.
    declared: bool,
    /// Whether that is a lexical binding, whose rows join at a later stage.
    lexical: bool,
    /// What a type without such a declaration names outside them.
    external: Option<ExternalTypeUse>,
}

impl<'source> Index<'source> {
    /// References local export names at their written declaration namespace sites.
    pub(super) fn typescript_namespace_local_exports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let facts = file.document.facts;
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || !facts.declaration_syntax_complete()
            || !is_declaration_file(file.document.path.as_str())
        {
            return;
        }
        for export in facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .filter(|export| export.container.is_some())
        {
            work.charge();
            result.record(self.typescript_namespace_local_export(file, export, work));
        }
    }

    fn typescript_namespace_local_export(
        &self,
        file: &File<'source>,
        export: &SyntaxExportBinding,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let range = export.local?;
        if export.kind != SyntaxExportKind::Named
            || export.source.is_some()
            || file.declaration_at(range)
            || file.blocked(range.start)
            || !matches_export_form(file.text(export.range)?, ModuleMode::Esm)
        {
            return None;
        }
        let mut scopes = file.named(export.container.as_deref()?).filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::InternalModule.as_str())
                && symbol.item_range.encloses(export.range)
                && symbol
                    .name_range
                    .and_then(|name| file.text(name))
                    .is_some_and(|name| name == symbol.name)
        });
        let scope = scopes.next()?;
        if scopes.next().is_some() {
            return None;
        }
        let name = file.text(range)?;
        let Binding::Found(binding) = file.binding(name, range.start, |_| true, work) else {
            return None;
        };
        let target = file.target_at(binding.name)?;
        if export.type_only && !target.symbol.kinds.contains(&SymbolKind::Type) {
            return None;
        }
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        if !matches!(occurrence.target, NormalizedTarget::Symbol(_)) {
            return None;
        }
        occurrence.edge_from = Some(self.javascript_identity(Target {
            file: file.document,
            symbol: scope,
        })?);
        Some(occurrence)
    }

    /// Records the enum named by the qualifier of a resolved member type.
    pub(super) fn typescript_enum_qualifiers(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if !file.language.is_some_and(ShippedLanguage::is_typescript) {
            return;
        }
        for reference in file
            .facts
            .references()
            .iter()
            .filter(|reference| reference.role == ReferenceRole::Type)
        {
            let range = reference.target;
            let Some((qualifier, member)) = file.text(range).and_then(|text| text.split_once('.'))
            else {
                continue;
            };
            if member.contains('.') {
                continue;
            }
            work.charge();
            let Ok(width) = u64::try_from(qualifier.trim_end().len()) else {
                continue;
            };
            let Some(end) = range.start.checked_add(width) else {
                continue;
            };
            let qualifier = ByteRange {
                start: range.start,
                end,
            };
            result.record(self.checked_typescript_enum_qualifier(file, range, qualifier, work));
        }
    }

    fn checked_typescript_enum_qualifier(
        &self,
        file: &File<'source>,
        written: ByteRange,
        qualifier: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let member = self.javascript_target(file, written, ReferenceRole::Type, work)?;
        if member.symbol.kind != EcmaScriptSymbolKind::EnumMember.as_str() {
            return None;
        }
        let enumeration = self.javascript_target(file, qualifier, ReferenceRole::Type, work)?;
        if enumeration.symbol.kind != EcmaScriptSymbolKind::Enum.as_str()
            || member.file.path != enumeration.file.path
            || member.symbol.container.as_deref()
                != Some(enumeration.symbol.qualified_name.as_str())
        {
            return None;
        }
        let occurrence = self.occurrence(
            file,
            qualifier,
            qualifier,
            ReferenceRole::Unknown,
            enumeration,
        )?;
        matches!(occurrence.target, NormalizedTarget::Symbol(_)).then_some(occurrence)
    }

    /// References named selectors after admitting the existing static facts.
    pub(super) fn typescript_local_exports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let facts = file.document.facts;
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || !facts.declaration_syntax_complete()
        {
            return;
        }
        for export in facts.export_bindings().unwrap_or_default() {
            work.charge();
            if let Some((reference, _)) = self.typescript_local_export_reference(file, export, work)
            {
                result.record(Some(reference));
            }
        }
    }

    /// Checks local selectors independently in declaration files with parser recovery.
    pub(super) fn incomplete_typescript_local_exports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let facts = file.document.facts;
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || facts.declaration_syntax_complete()
            || !is_declaration_file(file.document.path.as_str())
        {
            return;
        }
        let Some(limits) = facts.syntax_limits() else {
            return;
        };
        let mut candidates = Vec::new();
        let mut references = Vec::new();
        for export in facts.export_bindings().unwrap_or_default() {
            work.charge();
            if let Some((reference, target)) =
                self.typescript_local_export_reference(file, export, work)
            {
                candidates.push((export, target));
                references.push(reference);
            }
        }
        let provider = TypeScriptSyntaxProvider::new(TypeScriptDialect::TypeScript);
        if !candidates.is_empty()
            && let Ok(checked) = provider.checked_local_export_selectors(
                file.document.syntax_source(),
                limits,
                &candidates,
            )
        {
            result.occurrences.extend(
                references
                    .into_iter()
                    .filter(|reference| checked.contains(&reference.callee_range)),
            );
        }
    }

    fn typescript_local_export_reference(
        &self,
        file: &File<'source>,
        export: &SyntaxExportBinding,
        work: &mut Work,
    ) -> Option<(StaticOccurrence, &'source SyntaxSymbol)> {
        let range = export.local?;
        if export.kind != SyntaxExportKind::Named
            || export.source.is_some()
            || export.container.is_some()
            || file.declaration_at(range)
            || !matches_export_form(file.text(export.range)?, ModuleMode::Esm)
        {
            return None;
        }
        let name = file.text(range)?;
        let target = file.qualified_target(name)?;
        let written = target.symbol.name_range?;
        let is_type = target.symbol.kinds.contains(&SymbolKind::Type);
        if target.symbol.container.is_some() || written == range || (export.type_only && !is_type) {
            return None;
        }
        let role =
            if is_type && (export.type_only || !target.symbol.kinds.contains(&SymbolKind::Value)) {
                ReferenceRole::Type
            } else {
                ReferenceRole::Read
            };
        let local = js_binding(file, &self.javascript, name, range.start, role, work)
            .is_some_and(|binding| binding.name == written);
        let signature = role == ReferenceRole::Read
            && file.declared_signature(name) == Some(written)
            && !file.blocked(range.start);
        if !(local || signature) {
            return None;
        }
        let owner = self.javascript_module_from(file, range, work)?;
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        occurrence.edge_from = Some(owner);
        Some((occurrence, target.symbol))
    }

    /// Retains selectors of already resolved relative imports after established edges.
    pub(super) fn typescript_imported_export_selectors(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if !file.language.is_some_and(ShippedLanguage::is_typescript)
            || !file.document.facts.declaration_syntax_complete()
            || !self.javascript_has_file_module(file)
        {
            return;
        }
        for export in file.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            if let Some(reference) = self.typescript_imported_export_selector(file, export, work) {
                result.record(Some(reference));
            }
        }
    }

    fn typescript_imported_export_selector(
        &self,
        file: &File<'source>,
        export: &SyntaxExportBinding,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let range = export.local?;
        if export.kind != SyntaxExportKind::Named
            || export.source.is_some()
            || export.container.is_some()
            || !matches_export_form(file.text(export.range)?, ModuleMode::Esm)
        {
            return None;
        }
        let name = file.text(range)?;
        let typed = js_binding(
            file,
            &self.javascript,
            name,
            range.start,
            ReferenceRole::Type,
            work,
        );
        let read = (!export.type_only)
            .then(|| {
                js_binding(
                    file,
                    &self.javascript,
                    name,
                    range.start,
                    ReferenceRole::Read,
                    work,
                )
            })
            .flatten();
        if typed.zip(read).is_some_and(|(typed, read)| typed != read) {
            return None;
        }
        let binding = typed.or(read)?;
        let StaticBindingKind::JavaScriptImport { module, .. } = binding.kind else {
            return None;
        };
        let specifier = file.text(module)?;
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            return None;
        }
        let destination = self.javascript_specifier_file(file, module, ImportKind::Static, work)?;
        let type_target =
            typed.and_then(|_| self.javascript_target(file, range, ReferenceRole::Type, work));
        let value_target =
            read.and_then(|_| self.javascript_target(file, range, ReferenceRole::Read, work));
        if let Some((left, right)) = type_target.zip(value_target)
            && self.javascript_identity(left)? != self.javascript_identity(right)?
        {
            return None;
        }
        let target = type_target.or(value_target)?;
        if target.file.path != destination.document.path
            || (export.type_only && !target.symbol.kinds.contains(&SymbolKind::Type))
        {
            return None;
        }
        let owner = self.javascript_module_from(file, range, work)?;
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        occurrence.edge_from = Some(owner);
        Some(occurrence)
    }

    pub(super) fn javascript_call_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        self.javascript_site_from(file, range, work, false)
    }

    pub(super) fn javascript_site_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
        dynamic: bool,
    ) -> Option<SymbolAddress> {
        let scopes = self.javascript.scopes_of(file)?;
        let callable = scopes.callable(file, range.start, range.end);
        let value = scopes.function_values.resolve(range.start, range.end);
        let holder = match (value, callable) {
            // A callable declared inside the function value is the nearer caller.
            (Some(value), Some(symbol))
                if value.encloses(symbol.range) && *value != symbol.range =>
            {
                None
            }
            // The call runs when the function value does. The innermost declaration
            // holding that value is the caller: the callable it defines, or the
            // variable, field or object member whose initializer builds it.
            (Some(value), _) => scopes.definition(file, value.start, value.end),
            // Outside every function, fields own their initializer calls. In package
            // facts, variable and literal property initializers also name their holder.
            (None, None) => scopes
                .definition(file, range.start, range.end)
                .filter(|symbol| match symbol.syntax_element_kind {
                    Some(kind)
                        if EcmaScriptNodeKind::FieldDefinition.matches(kind)
                            || EcmaScriptNodeKind::PublicFieldDefinition.matches(kind) =>
                    {
                        true
                    }
                    Some(kind)
                        if EcmaScriptNodeKind::VariableDeclarator.matches(kind)
                            || EcmaScriptNodeKind::Pair.matches(kind) =>
                    {
                        (dynamic
                            || matches!(
                                file.document.placement.origin().location(),
                                Some(SourceLocation::Dependency { .. })
                            ))
                            && symbol
                                .name_range
                                .is_some_and(|name| name.end <= range.start)
                    }
                    _ => false,
                }),
            (None, Some(_)) => None,
        };
        for symbol in [holder, callable].into_iter().flatten() {
            let target = Target {
                file: file.document,
                symbol,
            };
            if target.is_scoped_javascript_lexical_binding() {
                continue;
            }
            let identity = self.javascript_identity(target);
            if identity.is_some() {
                return identity;
            }
        }
        self.javascript_module_identity(file, work)
    }

    pub(super) fn javascript_edges(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
        parameter_reads: &mut ParameterReads,
    ) {
        self.javascript_references(file, work, result, parameter_reads);
        for &module in file.facts.javascript_dynamic_imports() {
            work.charge();
            let literal = ByteRange {
                start: module.start.saturating_sub(1),
                end: module.end.saturating_add(1),
            };
            let imported =
                self.javascript_module_specifier(file, module, ImportKind::Dynamic, work);
            self.record_module_import(
                file,
                (literal, module, ImportKind::Dynamic),
                imported,
                work,
                result,
            );
        }

        // A relative TypeScript import can load a module without binding any name.
        // Leave named imports to the bindings that own their occurrences.
        self.javascript_import_edges(file, work, result);
        let mut ambient = None;
        for export in file.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            if let Some(module) = export.source {
                let text = file.text(module).unwrap_or_default();
                if text.len() < 2 {
                    continue;
                }
                let module = ByteRange {
                    start: module.start + 1,
                    end: module.end - 1,
                };
                let imported =
                    self.javascript_reexport_module(file, export, module, &mut ambient, work);
                self.record_reexport(file, (export, module), imported, work, result);
            }
        }
        for alias in file.facts.member_aliases() {
            work.charge();
            let occurrence = || {
                let source = file.target_at(alias.name)?.callable()?;
                let target = file.target_at(alias.target)?.callable()?;
                let from = self.javascript_identity(source)?;
                let mut occurrence =
                    self.occurrence(file, alias.name, alias.name, ReferenceRole::Unknown, target)?;
                occurrence.edge_from = Some(from);
                occurrence.edge_kind = Some(EdgeKind::Aliases);
                Some(occurrence)
            };
            result.record(occurrence());
        }
        self.javascript_contains(file, work, result);
    }

    fn javascript_import_edges(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut unbound = BTreeMap::new();
        if self.javascript.owner.is_local() {
            for &literal in file.facts.typescript_module_imports() {
                work.charge();
                let module = ByteRange {
                    start: literal.start + 1,
                    end: literal.end.saturating_sub(1),
                };
                if module.start < module.end {
                    unbound.insert(module, literal);
                }
            }
        }
        for binding in file.facts.bindings() {
            work.charge();
            if let StaticBindingKind::JavaScriptImport { module, .. }
            | StaticBindingKind::JavaScriptEdgeNamespace { module } = binding.kind
            {
                unbound.remove(&module);
            }
            if let StaticBindingKind::JavaScriptEdgeNamespace { module } = binding.kind {
                let imported = self.javascript_namespace_import(file, binding.name, module, work);
                let site = (binding.name, module, ImportKind::Static);
                self.record_module_import(file, site, imported, work, result);
            }
            if let StaticBindingKind::JavaScriptImport { module, .. } = binding.kind
                && let Some(written) = self.javascript_written_import(file, binding, module, work)
            {
                // An import without a separate written module is no unresolved site.
                result.record(Some(written));
            }
            if let StaticBindingKind::JavaScriptRequire {
                module,
                export: None,
                require,
            } = binding.kind
                && self.builtin_require(file, require.start, work)
            {
                let imported = self.javascript_require_import(file, binding.name, module, work);
                let site = (binding.name, module, ImportKind::Require);
                self.record_module_import(file, site, imported, work, result);
            }
        }
        for &(site, module, require) in file.facts.unbound_imports() {
            work.charge();
            if require && !self.builtin_require(file, site.start, work) {
                continue;
            }
            let Some(module) = module else {
                result.record_kind(None, EdgeKind::Imports);
                continue;
            };
            if require {
                let literal = ByteRange {
                    start: module.start.saturating_sub(1),
                    end: module.end.saturating_add(1),
                };
                let imported =
                    self.javascript_module_specifier(file, module, ImportKind::Require, work);
                self.record_module_import(
                    file,
                    (literal, module, ImportKind::Require),
                    imported,
                    work,
                    result,
                );
            } else {
                unbound.insert(module, site);
            }
        }
        for (module, literal) in unbound {
            let imported = self
                .javascript_module_specifier(file, module, ImportKind::Static, work)
                .or_else(|| {
                    (self.javascript.owner.is_local()
                        && file.language.is_some_and(ShippedLanguage::is_typescript))
                    .then(|| self.javascript_namespace_import(file, literal, module, work))
                    .flatten()
                });
            self.record_module_import(
                file,
                (literal, module, ImportKind::Static),
                imported,
                work,
                result,
            );
        }
    }

    fn javascript_references(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
        parameter_reads: &mut ParameterReads,
    ) {
        let references = file.facts.references();
        let found = each_site(file, references.len(), work, |at, work| {
            let attempt = crate::resolution_budget::Lookup::start();
            let site = self.javascript_reference_site(file, &references[at], work);
            (
                (!attempt.refused()).then_some(site),
                attempt.out_of_memory(),
            )
        });
        for (reference, (site, retry)) in references.iter().zip(found) {
            result.limited |= retry;
            let Some(site) = site else {
                result.record_unit_kind(
                    file.document.placement.unit(),
                    None,
                    super::role_kind(reference.role),
                );
                continue;
            };
            let ReferenceSite {
                occurrence,
                declared,
                lexical,
                external,
            } = site;
            match external {
                Some(ExternalTypeUse::Declared) => continue,
                Some(ExternalTypeUse::Found(occurrence)) => {
                    result.external.push(*occurrence);
                    continue;
                }
                Some(ExternalTypeUse::Missing) => {
                    result.record_kind(None, EdgeKind::HasType);
                    continue;
                }
                None => {}
            }
            if lexical && let Some(occurrence) = occurrence {
                result.deferred_scoped_javascript_lexical.push(occurrence);
                continue;
            }
            if occurrence.is_none() && reference.role == ReferenceRole::Read {
                file.record_parameter_read(reference.target, parameter_reads);
                if !file.facts.assigned_calls().is_empty()
                    && file.members.contains_key(&reference.target)
                {
                    result
                        .javascript_assigned_members
                        .push(AssignedMemberSite::Read(reference.target));
                }
            }
            if occurrence.is_none()
                && reference.role == ReferenceRole::Type
                && ShippedLanguage::of(file.document.facts.language())
                    .is_some_and(ShippedLanguage::is_typescript)
                && file.document.facts.declaration_syntax_complete()
                && !file.members.contains_key(&reference.target)
                && file
                    .text(reference.target)
                    .is_some_and(|name| file.by_name.contains_key(name))
            {
                result
                    .typescript_namespace_type_sites
                    .push(reference.target);
            }
            Self::record_reference(file, reference, (occurrence, declared), result);
        }
    }

    fn javascript_reference_site(
        &self,
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
    ) -> ReferenceSite {
        work.charge();
        let local = self.javascript_target(file, reference.target, reference.role, work);
        let target = local
            .filter(|target| {
                reference.role != ReferenceRole::Type
                    || target.symbol.kinds.contains(&SymbolKind::Type)
                    || target.symbol.kinds.contains(&SymbolKind::Variant)
            })
            .or_else(|| self.javascript_merged_alias_type(file, reference, work));
        let mut occurrence = target
            .and_then(|target| {
                self.occurrence(
                    file,
                    reference.target,
                    reference.target,
                    reference.role,
                    target,
                )
            })
            .or_else(|| {
                self.javascript_module_reference(file, reference.target, reference.role, work)
            });
        let mut external = None;
        if let Some(occurrence) = &mut occurrence {
            occurrence.edge_from = self
                .javascript_assignment_reference_from(file, reference.target, reference.role, work)
                .or_else(|| self.javascript_module_from(file, reference.target, work));
        } else if local.is_none() && reference.role == ReferenceRole::Type {
            external = self.external_javascript_type_use(file, reference.target, work);
        }
        ReferenceSite {
            occurrence,
            declared: local.is_some(),
            lexical: target.is_some_and(Target::is_scoped_javascript_lexical_binding),
            external,
        }
    }

    /// Resolves a plain type name when a checked type and namespace share its identity.
    pub(super) fn typescript_namespace_type_uses(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for range in std::mem::take(&mut result.typescript_namespace_type_sites) {
            work.charge();
            if let Some(occurrence) = self.typescript_namespace_type_use(file, range, work) {
                result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
                Self::settle_type_site(file, range, result);
                result.record(Some(occurrence));
            }
        }
    }

    /// Settles the count of a type use a later pass gave a target: a site still waiting
    /// for the external pass leaves that queue, and a declared site counted as a type use
    /// left without a target takes its count back.
    fn settle_type_site(file: &File<'source>, range: ByteRange, result: &mut StaticResolution) {
        let queued = result
            .external_references
            .get_mut(file.document.path)
            .and_then(|references| {
                let at = references.iter().position(|reference| {
                    reference.target == range && reference.role == ReferenceRole::Type
                })?;
                references.remove(at);
                Some(())
            });
        if queued.is_none() {
            result.recover_unit_omission(file.document.placement.unit(), EdgeKind::HasType);
        }
    }

    fn typescript_namespace_type_use(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        if file.blocked(range.start) {
            return None;
        }
        let name = file.text(range)?;
        let pair = if let Some(binding) = js_binding(
            file,
            &self.javascript,
            name,
            range.start,
            ReferenceRole::Type,
            work,
        ) {
            let StaticBindingKind::JavaScriptImport {
                module,
                export: Some(export),
            } = binding.kind
            else {
                return None;
            };
            if self.javascript.mode(file.document.path.as_str(), work) == ModuleMode::CommonJs {
                return None;
            }
            let specifier = file.text(module)?;
            if !(specifier.starts_with("./") || specifier.starts_with("../")) {
                return None;
            }
            self.javascript_specifier_file(file, module, ImportKind::Static, work)?
                .typescript_direct_namespace_export_pair(file.text(export)?)?
        } else {
            file.typescript_local_namespace_pair(name, range.start, work, |kind| {
                matches!(
                    kind,
                    StaticBindingKind::Local | StaticBindingKind::JavaScriptClassValue { .. }
                )
            })?
        };
        let (typed, _) = self.typescript_type_and_namespace(pair)?;
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Type, typed)?;
        occurrence.edge_from = self
            .javascript_assignment_reference_from(file, range, ReferenceRole::Type, work)
            .or_else(|| self.javascript_module_from(file, range, work));
        Some(occurrence)
    }

    /// The type and the namespace of a pair that shares one identity.
    fn typescript_type_and_namespace(
        &self,
        [left, right]: [Target<'source>; 2],
    ) -> Option<(Target<'source>, Target<'source>)> {
        let is_namespace = |target: Target<'_>| {
            let kind = target.symbol.syntax_element_kind;
            kind.is_some_and(|kind| EcmaScriptNodeKind::InternalModule.matches(kind))
        };
        let (typed, namespace) = if is_namespace(right) {
            (left, right)
        } else if is_namespace(left) {
            (right, left)
        } else {
            return None;
        };
        if !matches!(
            typed
                .symbol
                .syntax_element_kind
                .and_then(EcmaScriptNodeKind::parse),
            Some(
                EcmaScriptNodeKind::InterfaceDeclaration
                    | EcmaScriptNodeKind::TypeAliasDeclaration
                    | EcmaScriptNodeKind::ClassDeclaration
                    | EcmaScriptNodeKind::EnumDeclaration
            )
        ) || !typed.symbol.kinds.contains(&SymbolKind::Type)
            || typed.symbol.kinds.contains(&SymbolKind::Public)
                != namespace.symbol.kinds.contains(&SymbolKind::Public)
            || self.javascript_identity(typed)? != self.javascript_identity(namespace)?
        {
            return None;
        }
        Some((typed, namespace))
    }

    /// The namespace that the module `specifier` exports under `name` beside a type of that
    /// name, for a qualified type such as `Sheet.Options`.
    pub(super) fn typescript_imported_namespace(
        &self,
        file: &File<'source>,
        specifier: &str,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !ShippedLanguage::of(file.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript)
        {
            return None;
        }
        let exports = javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let pair = exports
            .imported_module(file, specifier, work)?
            .typescript_direct_namespace_export_pair(name)?;
        let (_, namespace) = self.typescript_type_and_namespace(pair)?;
        Some(namespace)
    }

    /// Selects the alias contribution for a direct TypeScript reference to an established
    /// alias and namespace pair in the same lexical scope.
    fn javascript_merged_alias_type(
        &self,
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if reference.role != ReferenceRole::Type
            || !matches!(
                file.document.path.as_str().rsplit_once('.'),
                Some((_, extension)) if extension == &EcmaScriptExtension::Ts.as_str()[1..]
            )
            || file.members.contains_key(&reference.target)
        {
            return None;
        }
        let name = file.text(reference.target)?;
        let position = reference.target.start;
        if file.by_name.get(name)?.len() < 2 || file.blocked(position) {
            return None;
        }

        let [left, right] = file.typescript_local_namespace_pair(name, position, work, |kind| {
            kind == StaticBindingKind::Local
        })?;
        let (alias, namespace) = match (
            left.symbol.syntax_element_kind,
            right.symbol.syntax_element_kind,
        ) {
            (Some(left_kind), Some(right_kind))
                if EcmaScriptNodeKind::TypeAliasDeclaration.matches(left_kind)
                    && EcmaScriptNodeKind::InternalModule.matches(right_kind) =>
            {
                (left, right)
            }
            (Some(left_kind), Some(right_kind))
                if EcmaScriptNodeKind::InternalModule.matches(left_kind)
                    && EcmaScriptNodeKind::TypeAliasDeclaration.matches(right_kind) =>
            {
                (right, left)
            }
            _ => return None,
        };
        if alias.symbol.kinds.contains(&SymbolKind::Public)
            != namespace.symbol.kinds.contains(&SymbolKind::Public)
        {
            return None;
        }
        (self.javascript_identity(alias)? == self.javascript_identity(namespace)?).then_some(alias)
    }

    pub(super) fn javascript_assignment_reference_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        if !matches!(role, ReferenceRole::Read | ReferenceRole::Write) {
            return None;
        }
        let scopes = self.javascript.scopes_of(file)?;
        let symbol = scopes.definition(file, range.start, range.end)?;
        // A nested default is evaluated by the callable binding the
        // parameter. A function value in the default executes separately.
        if file.facts.is_javascript_default_property(symbol.item_range) {
            return self.javascript_call_from(file, range, work);
        }
        // The shorthand reads in the enclosing function. A property with
        // an explicit value owns the read, even after qualification.
        if symbol.syntax_element_kind
            == Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
            && symbol.ecmascript_literal_scope().is_some()
            && let Some(parent) = symbol.container.as_deref()
        {
            return self.javascript_identity(file.qualified_target(parent)?);
        }
        let assignment =
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str());
        // The write of `this.name = value` belongs to the code that runs it, also when the
        // assignment declares the member (D46); so do the reads of a value that is no
        // function and no object literal.
        let written = role == ReferenceRole::Write
            && symbol.name_range.is_some_and(|name| range.encloses(name));
        let read = role == ReferenceRole::Read
            && symbol.kind == EcmaScriptSymbolKind::Property.as_str()
            && symbol.body_range.is_none();
        if assignment
            && (written || read)
            && matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(EcmaScriptSymbolKind::Method | EcmaScriptSymbolKind::Property)
            )
            && symbol.container.is_some()
            && file
                .text(symbol.range)
                .is_some_and(|text| text.starts_with(EcmaScriptKeyword::This.as_str()))
        {
            let outside = ByteRange {
                start: symbol.range.start.checked_sub(1)?,
                end: symbol.range.end,
            };
            return self
                .javascript_call_from(file, outside, work)
                .or_else(|| self.javascript_module_from(file, outside, work));
        }
        // So does the write of `exports.name = value`, when the assignment declares the name.
        if assignment
            && written
            && matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(EcmaScriptSymbolKind::Variable | EcmaScriptSymbolKind::Class)
            )
        {
            let outside = ByteRange {
                start: symbol.range.start,
                end: symbol.range.end.checked_add(1)?,
            };
            return self
                .javascript_call_from(file, outside, work)
                .or_else(|| self.javascript_module_from(file, outside, work));
        }
        let callable = matches!(
            EcmaScriptSymbolKind::parse(symbol.kind),
            Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method)
        );
        if assignment && callable {
            self.javascript_call_from(file, range, work)
        } else {
            None
        }
    }

    /// Documentation belongs to the symbol carrying it, when that symbol has an address of
    /// its own. Other occurrences outside every declaration belong to the file module,
    /// including files with ambient declarations.
    pub(super) fn javascript_module_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        let documented = file
            .declarations()
            .documentation
            .resolve(range.start, range.end)
            .map(|&ordinal| Target {
                file: file.document,
                symbol: &file.document.facts.symbols()[ordinal],
            })
            .filter(|target| !target.is_physical_only_javascript_package_symbol())
            .and_then(Target::admitted_identity);
        if documented.is_some() {
            return documented;
        }
        let scopes = self.javascript.scopes_of(file)?;
        if let Some(definition) = scopes.definition(file, range.start, range.end)
            && !definition.documentation_ranges.iter().any(|comment| {
                comment.encloses(range)
                    && super::declarations::declares_type(file.document.source, *comment)
            })
        {
            return None;
        }
        self.javascript_module_identity(file, work)
    }

    fn javascript_contains(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let module = self.javascript_module_identity(file, work);
        self.javascript_alias_edges(file, module.as_ref(), work, result);
        let symbols = file.document.facts.symbols();
        let found = each_site(file, symbols.len(), work, |at, work| {
            let attempt = crate::resolution_budget::Lookup::start();
            let edges =
                self.javascript_declaration_edges(file, &symbols[at], module.as_ref(), work);
            (edges, attempt.out_of_memory())
        });
        for (symbol, (edges, retry)) in symbols.iter().zip(found) {
            result.limited |= retry;
            let target = Target {
                file: file.document,
                symbol,
            };
            for edge in edges {
                match edge {
                    Some(edge) if edge.edge_kind == Some(EdgeKind::Contains) => {
                        if target.is_scoped_javascript_lexical_binding() {
                            result.deferred_scoped_javascript_lexical.push(edge);
                        } else if target.is_physical_only_javascript_package_symbol() {
                            result.deferred_literal_containment.push(edge);
                        } else if target.is_scoped_typescript_union_property() {
                            result.deferred_typescript_union_properties.push(edge);
                        } else {
                            result.record(Some(edge));
                        }
                    }
                    edge => result.record(edge),
                }
            }
        }
    }

    /// The edge from the container of one declaration, and those to the members it overrides.
    /// One without a target is a site left without an answer.
    fn javascript_declaration_edges(
        &self,
        file: &File<'source>,
        symbol: &'source SyntaxSymbol,
        module: Option<&SymbolAddress>,
        work: &mut Work,
    ) -> Vec<Option<StaticOccurrence>> {
        let mut edges = Vec::new();
        if symbol.is_ecmascript_package_binding() {
            return edges;
        }
        work.charge();
        let target = Target {
            file: file.document,
            symbol,
        };
        let from = symbol
            .container
            .as_deref()
            .and_then(|container| {
                file.javascript_container(container, work)
                    .or_else(|| file.qualified_target(container))
            })
            .and_then(|target| self.javascript_identity(target));
        let from = from
            .or_else(|| self.javascript_merged_alias_property_parent(file, target, work))
            .or_else(|| module.cloned());
        if let Some(from) = from {
            let edge = self.javascript_declaration_edge(file, target, from, EdgeKind::Contains);
            edges.push(edge);
        }
        if matches!(
            EcmaScriptSymbolKind::parse(symbol.kind),
            Some(
                EcmaScriptSymbolKind::Method
                    | EcmaScriptSymbolKind::Property
                    | EcmaScriptSymbolKind::Field
            )
        ) {
            self.javascript_overrides(file, symbol, work, &mut edges);
        }
        edges
    }

    /// A property written inside the alias contribution of one local namespace and type alias.
    fn javascript_merged_alias_property_parent(
        &self,
        file: &File<'source>,
        child: Target<'source>,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        if child.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::PropertySignature.as_str())
        {
            return None;
        }
        let mut parents = file.named(child.symbol.container.as_deref()?);
        let (Some(left), Some(right), None) = (parents.next(), parents.next(), parents.next())
        else {
            return None;
        };
        work.charge();
        let (alias, namespace) = match (left.syntax_element_kind, right.syntax_element_kind) {
            (Some(left_kind), Some(right_kind))
                if EcmaScriptNodeKind::TypeAliasDeclaration.matches(left_kind)
                    && EcmaScriptNodeKind::InternalModule.matches(right_kind) =>
            {
                (left, right)
            }
            (Some(left_kind), Some(right_kind))
                if EcmaScriptNodeKind::InternalModule.matches(left_kind)
                    && EcmaScriptNodeKind::TypeAliasDeclaration.matches(right_kind) =>
            {
                (right, left)
            }
            _ => return None,
        };
        if alias.container != namespace.container
            || !alias.item_range.encloses(child.symbol.item_range)
            || (alias.item_range.start < namespace.item_range.end
                && namespace.item_range.start < alias.item_range.end)
        {
            return None;
        }
        let target = |symbol| Target {
            file: file.document,
            symbol,
        };
        let identity = self.javascript_identity(target(alias))?;
        (self.javascript_identity(target(namespace))? == identity
            && self.javascript_identity(child)? != identity)
            .then_some(identity)
    }

    fn javascript_module_reference(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        if role != ReferenceRole::Read {
            return None;
        }
        let (name, member) = file.text(range)?.split_once('.')?;
        let binding = super::javascript::js_binding(
            file,
            &self.javascript,
            name.trim(),
            range.start,
            role,
            work,
        )?;
        let resolver = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let value = match binding.kind {
            StaticBindingKind::JavaScriptEdgeNamespace { module } => resolver.resolve(
                file,
                file.text(module)?,
                member.trim(),
                super::javascript::ModuleMode::Esm,
                role,
                work,
            )?,
            StaticBindingKind::JavaScriptImport { module, export } => {
                let name = export
                    .and_then(|range| file.text(range))
                    .unwrap_or(EcmaScriptKeyword::Default.as_str());
                let super::javascript_exports::ResolvedExport::Module(imported) = resolver
                    .resolve(
                        file,
                        file.text(module)?,
                        name,
                        super::javascript::ModuleMode::Esm,
                        role,
                        work,
                    )?
                else {
                    return None;
                };
                resolver.resolve_file(
                    self.files.place(imported.path.as_str())?,
                    member.trim(),
                    super::javascript::ModuleMode::Esm,
                    role,
                    work,
                )?
            }
            _ => return None,
        };
        let super::javascript_exports::ResolvedExport::Module(imported) = value else {
            return None;
        };
        self.javascript_module_occurrence(
            file,
            range,
            self.files.place(imported.path.as_str())?,
            role,
            work,
        )
    }

    fn javascript_alias_edges(
        &self,
        file: &File<'source>,
        module: Option<&SymbolAddress>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let Some(source_identity) = file.document.facts.source_identity().cloned() else {
            return;
        };
        for alias in file.document.placement.aliases() {
            work.charge();
            let Ok(range) = SourceRange::new(alias.range.start, alias.range.end) else {
                continue;
            };
            if let Some(module) =
                module.filter(|_| !alias.identity.path().declarations().is_empty())
            {
                result.record(Some(StaticOccurrence {
                    binding: rift_core::DeclarationBinding::new(
                        file.document.placement.unit().clone(),
                        range,
                    ),
                    target: NormalizedTarget::Symbol(alias.identity.clone()),
                    target_binding: Some(rift_core::DeclarationBinding::new(
                        file.document.placement.unit().clone(),
                        range,
                    )),
                    source_identity: source_identity.clone(),
                    callee_range: alias.range,
                    role: ReferenceRole::Unknown,
                    edge_from: Some(module.clone()),
                    edge_kind: Some(EdgeKind::Contains),
                }));
            }
            let Some(target_path) = alias.module_target.as_deref() else {
                continue;
            };
            let Some(imported) = self.files.place(target_path) else {
                continue;
            };
            let mut occurrence = self.javascript_module_occurrence(
                file,
                alias.range,
                imported,
                ReferenceRole::Unknown,
                work,
            );
            if let Some(occurrence) = &mut occurrence {
                occurrence.edge_kind = Some(EdgeKind::Aliases);
                occurrence.edge_from = Some(alias.identity.clone());
            }
            result.record(occurrence);
        }
    }

    fn javascript_declaration_edge(
        &self,
        file: &File<'source>,
        target: Target<'source>,
        from: SymbolAddress,
        kind: EdgeKind,
    ) -> Option<StaticOccurrence> {
        let range = target.symbol.name_range.unwrap_or(target.symbol.item_range);
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        occurrence.edge_kind = Some(kind);
        occurrence.edge_from = Some(from);
        Some(occurrence)
    }

    fn javascript_require_import(
        &self,
        file: &File<'source>,
        range: ByteRange,
        module: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let path = super::javascript_exports::relative_path(
            file.document.path.as_str(),
            file.text(module)?,
            work,
        )?;
        let imported = super::javascript_exports::module_file_with_runtime_observations(
            &self.files,
            &self.javascript,
            &path,
            false,
            true,
        )?;
        self.javascript_import_module_occurrence(file, range, imported, work)
    }

    fn javascript_namespace_import(
        &self,
        file: &File<'source>,
        range: ByteRange,
        module: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        // Node ESM file lookup applies to JavaScript only under node16 or nodenext.
        if (ShippedLanguage::of(file.document.facts.language())
            == Some(ShippedLanguage::JavaScript))
            && self
                .javascript
                .typescript_loader(file.document.path.as_str())
                == Loader::Module
        {
            let imported =
                self.javascript_specifier_file(file, module, ImportKind::Static, work)?;
            return self.javascript_import_module_occurrence(file, range, imported, work);
        }
        let path = super::javascript_exports::relative_path(
            file.document.path.as_str(),
            file.text(module)?,
            work,
        )?;
        let imported = self.edge_javascript_module(file, &path)?;
        self.javascript_import_module_occurrence(file, range, imported, work)
    }

    fn javascript_reexport_module(
        &self,
        file: &File<'source>,
        export: &SyntaxExportBinding,
        module: ByteRange,
        ambient: &mut Option<BTreeMap<String, Option<&'source SyntaxSymbol>>>,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        // A declaration file can declare both ends of a star export. The
        // exporting module owns the import, even when both share one file.
        if export.kind == SyntaxExportKind::All
            && let Some(container) = export.container.as_deref()
            && file.language.is_some_and(ShippedLanguage::is_typescript)
            && !typescript::relative_specifier(file.text(module)?)
        {
            let from = file.qualified_target(container)?;
            typescript::declared_module_name(from.symbol, file.document.source)?;
            let modules = ambient.get_or_insert_with(|| {
                let mut modules = BTreeMap::new();
                for symbol in file.document.facts.symbols() {
                    work.charge();
                    if let Some(name) =
                        typescript::declared_module_name(symbol, file.document.source)
                    {
                        modules
                            .entry(name)
                            .and_modify(|held| *held = None)
                            .or_insert(Some(symbol));
                    }
                }
                modules
            });
            let name = typescript::binding_name_from_token(file.text(export.source?)?)?;
            let symbol = modules.get(&name).copied().flatten()?;
            let target = Target {
                file: file.document,
                symbol,
            };
            let mut occurrence =
                self.occurrence(file, module, module, ReferenceRole::Import, target)?;
            occurrence.edge_from = Some(self.javascript_identity(from)?);
            return Some(occurrence);
        }
        if export.kind != SyntaxExportKind::All
            || !export.type_only
            || export.container.is_some()
            || !file
                .document
                .path
                .as_str()
                .ends_with(EcmaScriptExtension::Dts.as_str())
        {
            return self.javascript_namespace_import(file, export.range, module, work);
        }
        let path = super::javascript_exports::relative_path(
            file.document.path.as_str(),
            file.text(module)?,
            work,
        )?;
        let imported =
            super::javascript_exports::module_file(&self.files, &self.javascript, &path, true)?;
        self.javascript_import_module_occurrence(file, export.range, imported, work)
    }

    fn javascript_import_module_occurrence(
        &self,
        file: &File<'source>,
        range: ByteRange,
        imported: &File<'source>,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let mut occurrence =
            self.javascript_module_occurrence(file, range, imported, ReferenceRole::Import, work)?;
        occurrence.edge_from = self.javascript_module_identity(file, work);
        Some(occurrence)
    }

    /// The written module of a reexport or a relative declaration-only import.
    ///
    /// The terminal declaration is stored by the import itself. A name reached through a
    /// reexport also keeps the module the import is written against. Type resolution
    /// through a declaration-only module keeps the newly admitted module as well.
    fn javascript_written_import(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        module: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        if file.inactive(binding.name) {
            return None;
        }
        let terminal = self.javascript_import(file, binding, work)?;
        let path = super::javascript_exports::relative_path(
            file.document.path.as_str(),
            file.text(module)?,
            work,
        )?;
        let declaration = EcmaScriptExtension::Dts.as_str();
        let from_declaration = file.document.path.as_str().ends_with(declaration);
        let written = match self.edge_javascript_module(file, &path) {
            Some(written) => {
                let declaration_import =
                    from_declaration && written.document.path.as_str().ends_with(declaration);
                if written.document.path == terminal.file.path && !declaration_import {
                    return None;
                }
                written
            }
            None if from_declaration => {
                super::javascript_exports::module_file(&self.files, &self.javascript, &path, true)?
            }
            None => return None,
        };
        self.javascript_import_module_occurrence(file, binding.name, written, work)
    }

    pub(super) fn javascript_module_occurrence(
        &self,
        file: &File<'source>,
        range: ByteRange,
        imported: &File<'source>,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let identity = self.javascript_module_identity(imported, work)?;
        let source_range = SourceRange::new(range.start, range.end).ok()?;
        Some(StaticOccurrence {
            binding: rift_core::DeclarationBinding::new(
                file.document.placement.unit().clone(),
                source_range,
            ),
            target: NormalizedTarget::Symbol(identity),
            target_binding: None,
            source_identity: file.document.facts.source_identity()?.clone(),
            callee_range: range,
            role,
            edge_kind: None,
            edge_from: None,
        })
    }

    pub(super) fn javascript_identity(&self, target: Target<'source>) -> Option<SymbolAddress> {
        let file = self.files.of(target)?;
        let range = target.symbol.name_range.unwrap_or(target.symbol.item_range);
        match self
            .occurrence(file, range, range, ReferenceRole::Unknown, target)?
            .target
        {
            NormalizedTarget::Symbol(identity) => Some(identity),
            NormalizedTarget::Contribution(_) => None,
        }
    }

    pub(super) fn javascript_module_identity(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        module_name(file.document.path.as_str(), || {
            self.javascript_named_module(file, work)
        })
    }

    fn javascript_named_module(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        if let Some(identity) = file.document.placement.logical_identity(".") {
            return Some(identity.clone());
        }
        for symbol in file.document.facts.symbols() {
            if symbol.is_ecmascript_package_binding() {
                continue;
            }
            work.charge();
            if symbol.container.is_some() {
                continue;
            }
            let target = Target {
                file: file.document,
                symbol,
            };
            let Some(identity) = self.javascript_identity(target) else {
                continue;
            };
            let path = identity.path();
            if path.declarations().is_empty() {
                // An ambient module declaration is named outside the file's module.
                continue;
            }
            return identity.with_path(&path.with_declarations(Vec::new())).ok();
        }
        if !self.javascript.owner.is_local() {
            // A package names a module by its entry or package path, never by `./`.
            return None;
        }
        crate::PackageAnalyzer::symbol_address(
            &(self.javascript.owner.clone()),
            file.document.facts.language(),
            &rift_protocol::identity::SymbolPath::file(file.document.path.as_str(), Vec::new()),
        )
        .ok()
    }

    fn javascript_overrides(
        &self,
        file: &File<'source>,
        symbol: &'source SyntaxSymbol,
        work: &mut Work,
        edges: &mut Vec<Option<StaticOccurrence>>,
    ) {
        let Some(class) = symbol.container.as_deref().and_then(|container| {
            file.javascript_container(container, work)
                .or_else(|| file.qualified_target(container))
        }) else {
            return;
        };
        if !matches!(
            EcmaScriptSymbolKind::parse(class.symbol.kind),
            Some(EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Interface)
        ) || !class.symbol.range.encloses(symbol.range)
        {
            return;
        }
        // A constructor is invoked through `super`, never inherited and replaced. A member
        // assigned through `this` writes the inherited member; it declares no override.
        if symbol.name == EcmaScriptWellKnownName::Constructor.as_str()
            || symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
        {
            return;
        }
        let Some(from) = self.javascript_identity(Target {
            file: file.document,
            symbol,
        }) else {
            return;
        };
        let mode = if symbol.kinds.contains(&SymbolKind::Static) {
            MemberMode::Static
        } else {
            MemberMode::Instance
        };
        for edge in file.facts.heritage_edges() {
            work.charge();
            // An implemented interface is fulfilled, not inherited: only `extends` passes
            // a member down for the declaration to replace.
            if Some(edge.from) != class.symbol.name_range || edge.kind != EdgeKind::Extends {
                continue;
            }
            let attempt = crate::resolution_budget::Lookup::start();
            let base = self.javascript_heritage_target(file, edge, work);
            let target = base.and_then(|base| {
                self.javascript_class_member(base, &symbol.name, mode, ReferenceRole::Type, work)
            });
            if attempt.refused() {
                edges.push(None);
            } else if let Some(target) = target {
                let range = symbol.name_range.unwrap_or(symbol.item_range);
                let mut occurrence =
                    self.occurrence(file, range, range, ReferenceRole::Unknown, target);
                if let Some(occurrence) = &mut occurrence {
                    occurrence.edge_kind = Some(EdgeKind::Overrides);
                    occurrence.edge_from = Some(from.clone());
                }
                edges.push(occurrence);
            }
        }
    }
}

impl<'source> Index<'source> {
    pub(super) fn javascript_has_file_module(&self, file: &File<'source>) -> bool {
        matches!(
            &self.javascript.owner,
            rift_protocol::identity::SymbolNamespace::Package { manager, .. } if manager == "npm"
        ) && file.document.placement.logical_identity(".").is_some()
            && !file.document.facts.has_errors()
    }

    /// Whether `file` is a JavaScript module file whose literal requires name modules.
    fn has_checked_requires(&self, file: &File<'source>) -> bool {
        file.language == Some(ShippedLanguage::JavaScript)
            && self.javascript_has_file_module(file)
            && file.document.facts.declaration_syntax_complete()
    }

    /// Adds checked literal requires occupying an immediate argument expression.
    pub(super) fn commonjs_argument_imports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if !self.has_checked_requires(file) {
            return;
        }
        let mut sites = BTreeSet::new();
        for reference in file.facts.references().iter().filter(|reference| {
            reference.role == ReferenceRole::Import
                && commonjs_argument_call(file, reference.target)
        }) {
            work.charge();
            sites.insert(reference.target);
        }
        for call in file.facts.calls() {
            if sites.is_empty() {
                break;
            }
            work.charge();
            if sites.remove(&call.range)
                && let Some(module) = commonjs_literal_require(file.document.source, call)
                && self.builtin_require(file, call.callee_range.start, work)
                && let Some(imported) =
                    self.javascript_module_specifier(file, module, ImportKind::Require, work)
            {
                result.record(Some(imported));
            }
        }
    }

    /// Retains literal requires written directly in a checked `CommonJS` export object.
    pub(super) fn commonjs_export_imports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if !self.has_checked_requires(file) {
            return;
        }
        let Some((export, literal)) = file
            .facts
            .commonjs_export()
            .and_then(|export| Some((export, export.literal?)))
        else {
            return;
        };
        let mut pairs = BTreeSet::new();
        for member in file.facts.body_members() {
            work.charge();
            if member.body == literal && member.holder == export.assignment {
                pairs.insert(member.member);
            }
        }
        if pairs.is_empty() {
            return;
        }
        let mut calls = BTreeMap::new();
        for call in file.facts.calls() {
            work.charge();
            if literal.encloses(call.range) {
                calls
                    .entry(call.range)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(call));
            }
        }
        for symbol in file.document.facts.symbols() {
            work.charge();
            if symbol.syntax_element_kind == Some(EcmaScriptNodeKind::Pair.as_str())
                && pairs.contains(&symbol.item_range)
                && let Some(Some(call)) = symbol.body_range.and_then(|body| calls.get(&body))
                && let Some(module) = commonjs_literal_require(file.document.source, call)
                && self.builtin_require(file, call.callee_range.start, work)
                && let Some(imported) =
                    self.javascript_module_specifier(file, module, ImportKind::Require, work)
            {
                result.record(Some(imported));
            }
        }
    }

    /// Retains a checked relative import at the written module specifier.
    pub(super) fn javascript_module_specifiers(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut selected = std::collections::BTreeSet::new();
        for binding in file.facts.bindings() {
            work.charge();
            let (module, kind) = match binding.kind {
                StaticBindingKind::JavaScriptImport { module, .. }
                | StaticBindingKind::JavaScriptEdgeNamespace { module } => {
                    (module, ImportKind::Static)
                }
                StaticBindingKind::JavaScriptRequire {
                    module, require, ..
                } if self.builtin_require(file, require.start, work) => {
                    (module, ImportKind::Require)
                }
                _ => continue,
            };
            if file.inactive(binding.name) || !selected.insert(module) {
                continue;
            }
            let occurrence = self.javascript_module_specifier(file, module, kind, work);
            if occurrence.is_some() {
                result.record(occurrence);
            }
        }
        for binding in file.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            let Some(source) = binding.source else {
                continue;
            };
            let module = ByteRange {
                start: source.start + 1,
                end: source.end.saturating_sub(1),
            };
            if binding.container.is_some()
                || module.start >= module.end
                || !file
                    .text(binding.range)
                    .is_some_and(|written| matches_export_form(written, ModuleMode::Esm))
                || !selected.insert(module)
            {
                continue;
            }
            let occurrence =
                self.javascript_module_specifier(file, module, ImportKind::Static, work);
            if occurrence.is_some() {
                result.record(occurrence);
            }
        }
    }

    fn javascript_module_specifier(
        &self,
        file: &File<'source>,
        module: ByteRange,
        kind: ImportKind,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let range = ByteRange {
            start: module.start.checked_sub(1)?,
            end: module.end.checked_add(1)?,
        };
        let literal = file.text(range)?.as_bytes();
        if !matches!(literal.first().copied(), Some(b'\'' | b'"' | b'`'))
            || literal.first() != literal.last()
        {
            return None;
        }
        let imported = self.javascript_specifier_file(file, module, kind, work)?;
        self.javascript_import_module_occurrence(file, range, imported, work)
    }

    pub(super) fn javascript_specifier_file(
        &self,
        file: &File<'source>,
        module: ByteRange,
        kind: ImportKind,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        let imported = self.javascript_specifier_target(file, module, kind, work)?;
        // Apply the target format after every route, including paths and package maps.
        // Type-only lookups do not execute the destination.
        if matches!(kind, ImportKind::Dynamic | ImportKind::Require)
            && imported.language == Some(ShippedLanguage::JavaScript)
        {
            let path = imported.document.path.as_str();
            let mode = self.javascript.mode(path, work);
            if kind == ImportKind::Require && mode != ModuleMode::CommonJs {
                return None;
            }
            if mode == ModuleMode::CommonJs {
                super::replay::record_module_form(path);
                if imported.facts.has_javascript_module_syntax() {
                    return None;
                }
            }
        }
        Some(imported)
    }

    fn javascript_specifier_target(
        &self,
        file: &File<'source>,
        module: ByteRange,
        kind: ImportKind,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        let current = file.document.path.as_str();
        let specifier = file.text(module)?;
        if let Some(mapped) =
            javascript_exports::mapped_file(&self.files, &self.javascript, file, specifier)
        {
            return Some(mapped);
        }
        if specifier.starts_with('#') {
            return javascript_exports::package_import_file(
                &self.files,
                &self.javascript,
                file,
                specifier,
                kind,
                work,
            );
        }
        if let Some(imported) = javascript_exports::package_module_file(
            &self.files,
            &self.javascript,
            file,
            specifier,
            kind,
            work,
        ) {
            return Some(imported);
        }
        let path = javascript_exports::relative_path(current, specifier, work)?;
        let declaration_only = javascript_exports::is_declaration_file(current);
        let loader = kind.loader(&self.javascript, current);
        // TypeScript applies Node ESM file lookup to JavaScript only under node16 or
        // nodenext. Bundler and node10 projects keep extension and folder probing.
        if (ShippedLanguage::of(file.document.facts.language())
            == Some(ShippedLanguage::JavaScript))
            && loader == Loader::Module
        {
            let imported = javascript_exports::javascript_esm_extension(&path)
                .then(|| self.files.place(&path))
                .flatten()?;
            imported.document.placement.logical_identity(".")?;
            return Some(imported);
        }
        let imported = if declaration_only
            || (kind != ImportKind::Require
                && loader == Loader::Module
                && ShippedLanguage::of(file.document.facts.language())
                    .is_some_and(ShippedLanguage::is_typescript))
        {
            javascript_exports::declared_file(
                &self.files,
                &self.javascript,
                &path,
                javascript_exports::Spelling::Relative,
                loader,
            )
            .or_else(|| {
                (loader == Loader::Module && javascript_exports::module_extension(&path))
                    .then(|| self.files.place(&path))
                    .flatten()
            })
        } else {
            if kind.is_refused(&self.javascript, current, work) {
                return None;
            }
            ShippedLanguage::of(file.document.facts.language())
                .is_some_and(ShippedLanguage::is_typescript)
                .then(|| {
                    javascript_exports::typed_module(&self.files, &self.javascript, file, &path)
                })
                .flatten()
                .or_else(|| {
                    javascript_exports::module_file_with_runtime_observations(
                        &self.files,
                        &self.javascript,
                        &path,
                        false,
                        kind == ImportKind::Require,
                    )
                })
        }?;
        imported.document.placement.logical_identity(".")?;
        Some(imported)
    }
}

/// Recognizes the retained full call range in the import reference carrier.
fn commonjs_argument_call(file: &File<'_>, range: ByteRange) -> bool {
    file.text(range)
        .and_then(|text| text.strip_prefix(EcmaScriptWellKnownName::Require.as_str()))
        .is_some_and(|tail| tail.trim_ascii_start().starts_with('(') && tail.ends_with(')'))
}

impl<'source> File<'source> {
    /// Reads both contributions of one name from exactly one lexical scope.
    fn typescript_local_namespace_pair(
        &self,
        name: &str,
        position: u64,
        work: &mut Work,
        admits: impl Fn(StaticBindingKind) -> bool,
    ) -> Option<[Target<'source>; 2]> {
        let mut pair: [Option<&StaticBinding>; 2] = [None, None];
        let mut additional = false;
        self.innermost_bindings(
            name,
            position,
            work,
            |_| true,
            |binding, first| {
                if first {
                    pair = [Some(binding), None];
                    additional = false;
                } else if pair[1].is_none() {
                    pair[1] = Some(binding);
                } else {
                    additional = true;
                }
            },
        );
        let [Some(left), Some(right)] = pair else {
            return None;
        };
        if additional || left.scope != right.scope || !admits(left.kind) || !admits(right.kind) {
            return None;
        }
        Some([self.target_at(left.name)?, self.target_at(right.name)?])
    }
}

impl Target<'_> {
    /// A lexical variable added by the package's file module scope pass.
    pub(super) fn is_scoped_javascript_lexical_binding(self) -> bool {
        self.symbol.kind == EcmaScriptSymbolKind::Variable.as_str()
            && self.is_physical_only_javascript_package_symbol()
    }

    /// Package declarations admitted through a physical scope with no shared name anchor.
    pub(super) fn is_physical_only_javascript_package_symbol(self) -> bool {
        ShippedLanguage::of(self.file.facts.language()) == Some(ShippedLanguage::JavaScript)
            && self.is_physical_only_package_symbol()
    }

    fn is_scoped_typescript_union_property(self) -> bool {
        ShippedLanguage::of(self.file.facts.language()).is_some_and(ShippedLanguage::is_typescript)
            && self.symbol.kind == EcmaScriptSymbolKind::Property.as_str()
            && self.symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::PropertySignature.as_str())
            && self.is_physical_only_package_symbol()
    }

    fn is_physical_only_package_symbol(self) -> bool {
        let placement = self.file.placement;
        matches!(
            placement.origin().location(),
            Some(SourceLocation::Dependency { .. })
        ) && placement
            .logical_identity(&self.symbol.qualified_name)
            .is_none()
            && placement.logical_identity_for_symbol(self.symbol).is_some()
    }
}

/// The unquoted relative specifier in a captured direct call with one string argument.
pub(crate) fn commonjs_literal_require(source: &str, call: &StaticCall) -> Option<ByteRange> {
    let text = |range: ByteRange| {
        source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    };
    if call.callee != StaticCallee::Direct
        || text(call.callee_range)? != EcmaScriptWellKnownName::Require.as_str()
    {
        return None;
    }
    let start = call.callee_range.end;
    let tail = text(ByteRange {
        start,
        end: call.range.end,
    })?;
    let arguments = tail
        .trim_ascii_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let value = arguments.trim_ascii();
    let [quote, bytes @ .., close] = value.as_bytes() else {
        return None;
    };
    if quote != close
        || !matches!(quote, b'\'' | b'"')
        || !(bytes.starts_with(b"./") || bytes.starts_with(b"../"))
        || bytes
            .iter()
            .any(|byte| byte == quote || *byte == b'\\' || byte.is_ascii_control())
    {
        return None;
    }
    let opening =
        tail.len() - arguments.len() + arguments.len() - arguments.trim_ascii_start().len();
    let start = start.checked_add(u64::try_from(opening).ok()?)?;
    Some(ByteRange {
        start,
        end: start.checked_add(u64::try_from(bytes.len()).ok()?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::{EdgeKind, Work};
    use crate::static_resolution::{resolve_by, tests::resolution_by};

    #[test]
    fn parallel_override_shortage_reaches_the_file_pass() {
        use std::fmt::Write as _;
        let mut source =
            String::from("export class A { go() {} } export class B extends A { go() {} }\n");
        for i in 0..=crate::static_resolution::WHOLE_SITES_MAX {
            writeln!(source, "export function f{i}() {{}}").expect("fixture");
        }
        let read = |bytes| {
            resolution_by(
                "typescript",
                &[("src/index.ts", &source)],
                &[],
                &|graph, files, input| {
                    resolve_by(graph, (files, &[]), input, |index, _, result| {
                        let file = index.files.get("src/index.ts").expect("declarations");
                        // Run only containment. The ordinary heritage pass would also
                        // read the base, masking the refusal on a parallel worker.
                        crate::ResolutionBudget::new(bytes, || false).enter(|| {
                            index.javascript_contains(file, &mut Work::new(), result);
                        });
                    })
                },
            )
        };
        let count = |pass: &super::StaticResolution, kind| {
            pass.occurrences
                .iter()
                .filter(|edge| edge.edge_kind == Some(kind))
                .count()
        };
        let complete = read(8 << 20);
        assert_eq!(count(&complete, EdgeKind::Overrides), 1);
        assert!(!complete.limited);
        let short = read(1);
        assert!(short.limited);
        assert_eq!(count(&short, EdgeKind::Overrides), 0);
        assert_eq!(
            count(&short, EdgeKind::Contains),
            count(&complete, EdgeKind::Contains)
        );
    }
}
