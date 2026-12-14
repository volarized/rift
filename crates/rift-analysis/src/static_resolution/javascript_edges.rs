//! ECMAScript containment, access, type usage, and override facts.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptExtension;
use rift_syntax::EcmaScriptKeyword;
use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ReferenceRole, SourceLocation, SourceRange};
use rift_protocol::identity::SymbolFqdn;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_provider::NormalizedTarget;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticCall, StaticCallee, StaticReference,
    SyntaxExportBinding, SyntaxExportKind, SyntaxSymbol, TypeScriptDialect,
    TypeScriptSyntaxProvider,
};

use super::javascript::{AssignedMemberSite, ImportKind, MemberMode, ModuleMode, js_binding};
use super::javascript_exports::{self, is_declaration_file, matches_export_form};
use super::javascript_parameters::ParameterReads;
use super::{Binding, File, Index, StaticOccurrence, StaticResolution, Target, Work};
use crate::analyzer::module::typescript::Loader;

impl<'source> Index<'source> {
    /// References local export names at their written declaration namespace sites.
    pub(super) fn resolve_typescript_namespace_local_exports(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        'files: for file in self.files.values() {
            let facts = file.document.facts;
            if !ShippedLanguage::of(facts.language()).is_some_and(ShippedLanguage::is_typescript)
                || !facts.declaration_syntax_complete()
                || !is_declaration_file(file.document.path.as_str())
            {
                continue;
            }
            for export in facts
                .export_bindings()
                .unwrap_or_default()
                .iter()
                .filter(|export| export.container.is_some())
            {
                if !work.charge() {
                    break 'files;
                }
                result.record(self.typescript_namespace_local_export(file, export, work));
            }
        }
        result.typescript_namespace_local_export_start =
            (result.occurrences.len() != start).then_some(start);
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
            || file.blocked(range.start, work)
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
    pub(super) fn resolve_typescript_enum_qualifiers(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        'files: for file in self.files.values() {
            if !ShippedLanguage::of(file.document.facts.language())
                .is_some_and(ShippedLanguage::is_typescript)
            {
                continue;
            }
            for reference in file
                .facts
                .references()
                .iter()
                .filter(|reference| reference.role == ReferenceRole::Type)
            {
                let range = reference.target;
                let Some((qualifier, member)) =
                    file.text(range).and_then(|text| text.split_once('.'))
                else {
                    continue;
                };
                if member.contains('.') {
                    continue;
                }
                if !work.charge() {
                    break 'files;
                }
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
        result.typescript_enum_qualifier_start =
            (result.occurrences.len() != start).then_some(start);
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
    pub(super) fn resolve_typescript_local_exports(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        'files: for file in self.files.values() {
            let facts = file.document.facts;
            if !ShippedLanguage::of(facts.language()).is_some_and(ShippedLanguage::is_typescript)
                || !facts.declaration_syntax_complete()
            {
                continue;
            }
            for export in facts.export_bindings().unwrap_or_default() {
                if !work.charge() {
                    break 'files;
                }
                if let Some((reference, _)) =
                    self.typescript_local_export_reference(file, export, work)
                {
                    result.record(Some(reference));
                }
            }
        }
        result.typescript_local_export_start = (result.occurrences.len() != start).then_some(start);
    }

    /// Checks local selectors independently in declaration files with parser recovery.
    pub(super) fn resolve_incomplete_typescript_local_exports(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        let provider = TypeScriptSyntaxProvider::new(TypeScriptDialect::TypeScript);
        for file in self.files.values() {
            let facts = file.document.facts;
            if !ShippedLanguage::of(facts.language()).is_some_and(ShippedLanguage::is_typescript)
                || facts.declaration_syntax_complete()
                || !is_declaration_file(file.document.path.as_str())
            {
                continue;
            }
            let Some(limits) = facts.syntax_limits() else {
                continue;
            };
            let mut candidates = Vec::new();
            let mut references = Vec::new();
            for export in facts.export_bindings().unwrap_or_default() {
                if !work.charge() {
                    break;
                }
                if let Some((reference, target)) =
                    self.typescript_local_export_reference(file, export, work)
                {
                    candidates.push((export, target));
                    references.push(reference);
                }
            }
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
            if work.exhausted {
                break;
            }
        }
        result.typescript_incomplete_local_export_start =
            (result.occurrences.len() != start).then_some(start);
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
            && !file.blocked(range.start, work);
        if !(local || signature) {
            return None;
        }
        let owner = self.javascript_module_from(file, range, work)?;
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        occurrence.edge_from = Some(owner);
        Some((occurrence, target.symbol))
    }

    /// Retains selectors of already resolved relative imports after established edges.
    pub(super) fn resolve_typescript_imported_export_selectors(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        'files: for file in self.files.values().filter(|file| {
            ShippedLanguage::of(file.document.facts.language())
                .is_some_and(ShippedLanguage::is_typescript)
                && file.document.facts.declaration_syntax_complete()
                && self.javascript_has_file_module(file)
        }) {
            for export in file.document.facts.export_bindings().unwrap_or_default() {
                if !work.charge() {
                    break 'files;
                }
                if let Some(reference) =
                    self.typescript_imported_export_selector(file, export, work)
                {
                    result.record(Some(reference));
                }
            }
        }
        result.typescript_imported_export_start =
            (result.occurrences.len() != start).then_some(start);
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
    ) -> Option<SymbolFqdn> {
        let scopes = self.javascript.scopes.get(file.document.path.as_str())?;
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
                        matches!(
                            file.document.placement.origin().location(),
                            Some(SourceLocation::Dependency { .. })
                        ) && symbol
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
            if !work.charge() {
                return;
            }
            result.record(self.javascript_module_specifier(
                file,
                module,
                ImportKind::Dynamic,
                work,
            ));
        }
        if work.exhausted {
            return;
        }
        for binding in file.facts.bindings() {
            if !work.charge() {
                return;
            }
            if let StaticBindingKind::JavaScriptEdgeNamespace { module } = binding.kind {
                let imported = self.javascript_namespace_import(file, binding.name, module, work);
                let site = (binding.name, module);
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
                let imported = self.javascript_namespace_import(file, binding.name, module, work);
                let site = (binding.name, module);
                self.record_module_import(file, site, imported, work, result);
            }
        }
        for export in file.document.facts.export_bindings().unwrap_or_default() {
            if !work.charge() {
                return;
            }
            if let Some(module) = export.source {
                let text = file.text(module).unwrap_or_default();
                if text.len() < 2 {
                    continue;
                }
                let module = ByteRange {
                    start: module.start + 1,
                    end: module.end - 1,
                };
                let imported = self.javascript_reexport_module(file, export, module, work);
                self.record_reexport(file, (export, module), imported, work, result);
            }
        }
        for alias in file.facts.member_aliases() {
            if !work.charge() {
                return;
            }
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

    fn javascript_references(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
        parameter_reads: &mut ParameterReads,
    ) {
        for reference in file.facts.references() {
            if !work.charge() {
                return;
            }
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
            if let Some(occurrence) = &mut occurrence {
                occurrence.edge_from = self
                    .javascript_assignment_reference_from(
                        file,
                        reference.target,
                        reference.role,
                        work,
                    )
                    .or_else(|| self.javascript_module_from(file, reference.target, work));
            } else if local.is_none()
                && reference.role == ReferenceRole::Type
                && self
                    .record_external_javascript_type_use(file, reference.target, work, result)
                    .is_some()
            {
                continue;
            }
            if target.is_some_and(Target::is_scoped_javascript_lexical_binding)
                && let Some(occurrence) = occurrence
            {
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
                        .entry(file.document.placement.unit().clone())
                        .or_default()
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
                    .entry(file.document.placement.unit().clone())
                    .or_default()
                    .push(reference.target);
            }
            Self::record_reference(file, reference, (occurrence, local.is_some()), result);
        }
    }

    /// Resolves a plain type name when a checked type and namespace share its identity.
    pub(super) fn resolve_typescript_namespace_type_uses(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        let pending = std::mem::take(&mut result.typescript_namespace_type_sites);
        'files: for file in self.files.values() {
            let Some(sites) = pending.get(file.document.placement.unit()) else {
                continue;
            };
            for &range in sites {
                if !work.charge() {
                    break 'files;
                }
                if let Some(occurrence) = self.typescript_namespace_type_use(file, range, work) {
                    result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
                    Self::settle_type_site(file, range, result);
                    result.record(Some(occurrence));
                }
            }
        }
        result.typescript_namespace_type_start =
            (result.occurrences.len() > start).then_some(start);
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
        if file.blocked(range.start, work) {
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
                .typescript_direct_namespace_export_pair(file.text(export)?, work)?
        } else {
            file.typescript_local_namespace_pair(name, range.start, work, |kind| {
                matches!(
                    kind,
                    StaticBindingKind::Local | StaticBindingKind::JavaScriptClassValue { .. }
                )
            })?
        };
        let [left, right] = pair;
        let (typed, namespace) = match (
            left.symbol.syntax_element_kind,
            right.symbol.syntax_element_kind,
        ) {
            (_, Some(left_kind)) if EcmaScriptNodeKind::InternalModule.matches(left_kind) => {
                (left, right)
            }
            (Some(left_kind), _) if EcmaScriptNodeKind::InternalModule.matches(left_kind) => {
                (right, left)
            }
            _ => return None,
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
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Type, typed)?;
        occurrence.edge_from = self
            .javascript_assignment_reference_from(file, range, ReferenceRole::Type, work)
            .or_else(|| self.javascript_module_from(file, range, work));
        Some(occurrence)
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
        if file.by_name.get(name)?.len() < 2 || file.blocked(position, work) {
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
    ) -> Option<SymbolFqdn> {
        if !matches!(role, ReferenceRole::Read | ReferenceRole::Write) {
            return None;
        }
        let scopes = self.javascript.scopes.get(file.document.path.as_str())?;
        let symbol = scopes.definition(file, range.start, range.end)?;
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

    /// The source of an occurrence written outside every declaration of its file: the
    /// file's own module. A file can declare into another module (an ambient module
    /// declaration), so its declarations alone do not always name one module.
    pub(super) fn javascript_module_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<SymbolFqdn> {
        let scopes = self.javascript.scopes.get(file.document.path.as_str())?;
        if scopes.definition(file, range.start, range.end).is_some() {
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
        for symbol in file.document.facts.symbols() {
            if symbol.is_ecmascript_package_binding() {
                continue;
            }
            if !work.charge() {
                return;
            }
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
                .or_else(|| module.clone());
            if let Some(from) = from {
                let occurrence =
                    self.javascript_declaration_edge(file, target, from, EdgeKind::Contains);
                if let Some(occurrence) = occurrence {
                    if target.is_scoped_javascript_lexical_binding() {
                        result.deferred_scoped_javascript_lexical.push(occurrence);
                    } else if target.is_physical_only_javascript_package_symbol() {
                        result.deferred_literal_containment.push(occurrence);
                    } else if target.is_scoped_typescript_union_property() {
                        result.deferred_typescript_union_properties.push(occurrence);
                    } else {
                        result.record(Some(occurrence));
                    }
                } else {
                    result.record(None);
                }
            }
            if matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(
                    EcmaScriptSymbolKind::Method
                        | EcmaScriptSymbolKind::Property
                        | EcmaScriptSymbolKind::Field
                )
            ) {
                self.javascript_overrides(file, symbol, work, result);
            }
        }
    }

    /// A property written inside the alias contribution of one local namespace and type alias.
    fn javascript_merged_alias_property_parent(
        &self,
        file: &File<'source>,
        child: Target<'source>,
        work: &mut Work,
    ) -> Option<SymbolFqdn> {
        if child.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::PropertySignature.as_str())
        {
            return None;
        }
        let mut parents = file.named(child.symbol.container.as_deref()?);
        let (Some(left), Some(right), None) = (parents.next(), parents.next(), parents.next())
        else {
            return None;
        };
        if !work.charge() || !work.charge() {
            return None;
        }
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
                    .unwrap_or("default");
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
                    self.files.get(imported.path.as_str())?,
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
            self.files.get(imported.path.as_str())?,
            role,
            work,
        )
    }

    fn javascript_alias_edges(
        &self,
        file: &File<'source>,
        module: Option<&SymbolFqdn>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let Some(source_identity) = file.document.facts.source_identity().copied() else {
            return;
        };
        for alias in file.document.placement.aliases() {
            if !work.charge() {
                return;
            }
            let Ok(range) = SourceRange::new(alias.range.start, alias.range.end) else {
                continue;
            };
            if let Some(module) = module {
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
                    source_identity,
                    callee_range: alias.range,
                    role: ReferenceRole::Unknown,
                    edge_from: Some(module.clone()),
                    edge_kind: Some(EdgeKind::Contains),
                }));
            }
            let Some(target_path) = alias.module_target.as_deref() else {
                continue;
            };
            let imported = self.files.values().find(|candidate| {
                work.charge() && candidate.document.placement.identity_path() == target_path
            });
            let Some(imported) = imported else {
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
        from: SymbolFqdn,
        kind: EdgeKind,
    ) -> Option<StaticOccurrence> {
        let range = target.symbol.name_range.unwrap_or(target.symbol.item_range);
        let mut occurrence = self.occurrence(file, range, range, ReferenceRole::Unknown, target)?;
        occurrence.edge_kind = Some(kind);
        occurrence.edge_from = Some(from);
        Some(occurrence)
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
        let imported = self.edge_javascript_module(&path)?;
        self.javascript_import_module_occurrence(file, range, imported, work)
    }

    fn javascript_reexport_module(
        &self,
        file: &File<'source>,
        export: &SyntaxExportBinding,
        module: ByteRange,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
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
        if file.inactive(binding.name, work) {
            return None;
        }
        let terminal = self.javascript_import(file, binding, work)?;
        let path = super::javascript_exports::relative_path(
            file.document.path.as_str(),
            file.text(module)?,
            work,
        )?;
        let written = match self.edge_javascript_module(&path) {
            Some(written) if written.document.path == terminal.file.path => return None,
            Some(written) => written,
            None if file
                .document
                .path
                .as_str()
                .ends_with(EcmaScriptExtension::Dts.as_str()) =>
            {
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
            source_identity: *file.document.facts.source_identity()?,
            callee_range: range,
            role,
            edge_kind: None,
            edge_from: None,
        })
    }

    pub(super) fn javascript_identity(&self, target: Target<'source>) -> Option<SymbolFqdn> {
        let file = self.files.get(target.file.path.as_str())?;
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
    ) -> Option<SymbolFqdn> {
        if let Some(identity) = file.document.placement.logical_identity(".") {
            return Some(identity.clone());
        }
        for symbol in file.document.facts.symbols() {
            if symbol.is_ecmascript_package_binding() {
                continue;
            }
            if !work.charge() {
                return None;
            }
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
        SymbolFqdn::new(
            self.javascript.owner.clone(),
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
        result: &mut StaticResolution,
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
            if !work.charge() {
                return;
            }
            // An implemented interface is fulfilled, not inherited: only `extends` passes
            // a member down for the declaration to replace.
            if Some(edge.from) != class.symbol.name_range || edge.kind != EdgeKind::Extends {
                continue;
            }
            let base = self.javascript_heritage_target(file, edge, work);
            let target = base.and_then(|base| {
                self.javascript_class_member(base, &symbol.name, mode, ReferenceRole::Type, work)
            });
            if let Some(target) = target {
                let range = symbol.name_range.unwrap_or(symbol.item_range);
                let mut occurrence =
                    self.occurrence(file, range, range, ReferenceRole::Unknown, target);
                if let Some(occurrence) = &mut occurrence {
                    occurrence.edge_kind = Some(EdgeKind::Overrides);
                    occurrence.edge_from = Some(from.clone());
                }
                result.record(occurrence);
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

    /// Adds checked literal requires occupying an immediate argument expression.
    pub(super) fn resolve_commonjs_argument_imports(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        'files: for file in self.files.values().filter(|file| {
            (ShippedLanguage::of(file.document.facts.language())
                == Some(ShippedLanguage::JavaScript))
                && self.javascript_has_file_module(file)
                && file.document.facts.declaration_syntax_complete()
        }) {
            let mut sites = BTreeSet::new();
            for reference in file.facts.references().iter().filter(|reference| {
                reference.role == ReferenceRole::Import
                    && commonjs_argument_call(file, reference.target)
            }) {
                if !work.charge() {
                    break 'files;
                }
                sites.insert(reference.target);
            }
            if sites.is_empty() {
                continue;
            }
            for call in file.facts.calls() {
                if !work.charge() {
                    break 'files;
                }
                if sites.remove(&call.range)
                    && let Some(module) = commonjs_literal_require(file.document.source, call)
                    && self.builtin_require(file, call.callee_range.start, work)
                    && let Some(imported) =
                        self.javascript_module_specifier(file, module, ImportKind::Require, work)
                {
                    result.record(Some(imported));
                }
                if sites.is_empty() {
                    break;
                }
            }
        }
        result.commonjs_argument_import_start = (result.occurrences.len() > start).then_some(start);
    }

    /// Retains literal requires written directly in a checked `CommonJS` export object.
    pub(super) fn resolve_commonjs_export_imports(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        result.commonjs_export_import_start = Some(result.occurrences.len());
        for file in self.files.values().filter(|file| {
            (ShippedLanguage::of(file.document.facts.language())
                == Some(ShippedLanguage::JavaScript))
                && self.javascript_has_file_module(file)
                && file.document.facts.declaration_syntax_complete()
        }) {
            let Some(export) = file.facts.commonjs_export() else {
                continue;
            };
            let Some(literal) = export.literal else {
                continue;
            };
            let mut pairs = BTreeSet::new();
            for member in file.facts.body_members() {
                if !work.charge() {
                    return;
                }
                if member.body == literal && member.holder == export.assignment {
                    pairs.insert(member.member);
                }
            }
            if pairs.is_empty() {
                continue;
            }
            let mut calls = BTreeMap::new();
            for call in file.facts.calls() {
                if !work.charge() {
                    return;
                }
                if literal.encloses(call.range) {
                    calls
                        .entry(call.range)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(call));
                }
            }
            for symbol in file.document.facts.symbols() {
                if !work.charge() {
                    return;
                }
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
            if !work.charge() {
                return;
            }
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
            if file.inactive(binding.name, work) || !selected.insert(module) {
                continue;
            }
            let occurrence = self.javascript_module_specifier(file, module, kind, work);
            if occurrence.is_some() {
                result.record(occurrence);
            }
        }
        for binding in file.document.facts.export_bindings().unwrap_or_default() {
            if !work.charge() {
                return;
            }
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
        let current = file.document.path.as_str();
        let specifier = file.text(module)?;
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
        if kind != ImportKind::Require
            && let Some(imported) = javascript_exports::workspace_import_file(
                &self.files,
                &self.javascript,
                file,
                specifier,
                kind,
                work,
            )
        {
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
                .then(|| self.files.get(&path))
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
                    .then(|| self.files.get(&path))
                    .flatten()
            })
        } else {
            if kind != ImportKind::Require
                && !kind.is_esm_dynamic(&self.javascript, current)
                && self.javascript.mode(current, work) == ModuleMode::CommonJs
            {
                return None;
            }
            javascript_exports::module_file_with_runtime_observations(
                &self.files,
                &self.javascript,
                &path,
                false,
                kind == ImportKind::Require,
            )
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
        )?;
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
