//! Records the sites resolution against the selected sources left without a target.

use std::collections::BTreeSet;

use rift_core::ReferenceRole;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;
use rift_syntax::ShippedLanguage;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticReference, StaticRustUse,
    SyntaxExportBinding,
};

use super::super::python_edges::PythonStage;
use super::super::{Binding, File, Index, StaticOccurrence, StaticResolution, Work};
use super::ExternalOccurrence;
use crate::static_resolution::role_kind;

impl<'source> Index<'source> {
    /// Retains unanswered references for the work left after the established passes.
    ///
    /// A type use whose name a local declaration binds and that gives no occurrence, such
    /// as a type naming a value, stays a type use left without a target: it is counted now,
    /// and a later pass that gives it a target takes the count back.
    pub(in crate::static_resolution) fn record_reference(
        file: &File<'source>,
        reference: &StaticReference,
        (occurrence, declared): (Option<StaticOccurrence>, bool),
        result: &mut StaticResolution,
    ) {
        if occurrence.is_none() && declared && reference.role == ReferenceRole::Type {
            result.record_unit_omission(file.document.placement.unit(), role_kind(reference.role));
        }
        if occurrence.is_none()
            && !declared
            && matches!(
                reference.role,
                ReferenceRole::Read | ReferenceRole::Write | ReferenceRole::Type
            )
        {
            result
                .external_references
                .entry(file.document.path.clone())
                .or_default()
                .push(*reference);
        }
        result.record(occurrence);
    }

    /// Resolves what the established passes left without an answer, file by file. The passes
    /// of a Python, JavaScript or TypeScript file have done so already.
    pub(in crate::static_resolution) fn resolve_external_references(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.external.len();
        let mut references = std::mem::take(&mut result.external_references);
        let mut python = std::mem::take(&mut result.python_passes);
        let mut ecmascript = std::mem::take(&mut result.ecmascript_passes);
        let paths = references
            .keys()
            .chain(python.keys())
            .chain(ecmascript.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        for path in paths {
            if let Some(passes) = python.get_mut(&path) {
                result.append_python_step(passes, PythonStage::ExternalReferences);
            }
            if let Some(passes) = ecmascript.get_mut(&path) {
                result.append_ecmascript_external(passes);
            }
            let Some(file) = self.files.get(path.as_str()) else {
                continue;
            };
            for reference in references.remove(&path).into_iter().flatten() {
                work.charge();
                self.resolve_external_reference(file, &reference, work, result);
            }
        }
        result.python_passes = python;
        result.ecmascript_passes = ecmascript;
        if result.external.len() > start {
            result.late_external_start = Some(start);
        }
    }

    pub(in crate::static_resolution) fn resolve_external_reference(
        &self,
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let language = file.language;
        let occurrence = (language != Some(ShippedLanguage::Rust)
            && reference.role != ReferenceRole::Type)
            .then(|| self.external_type(file, reference.target, work))
            .flatten()
            .and_then(|target| {
                self.external_occurrence(
                    file,
                    reference.target,
                    reference.target,
                    reference.role,
                    target,
                    work,
                )
            });
        if let Some(external) = occurrence {
            result.external.push(external);
            result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
        } else if !(language == Some(ShippedLanguage::Python)
            && reference.role == ReferenceRole::Read)
            && self.names_external_declaration(file, reference, work)
        {
            // Python's written root already accounts for an unresolved read.
            result.record_unit_omission(file.document.placement.unit(), role_kind(reference.role));
        } else if reference.role == ReferenceRole::Type
            && (Self::names_local_declaration(file, reference, work)
                || (language == Some(ShippedLanguage::JavaScript)
                    && file.facts.is_javascript_documented_type(reference.target)
                    && file.text(reference.target).is_some_and(|name| {
                        matches!(
                            file.binding(
                                name.split('.').next().unwrap_or_default(),
                                reference.target.start,
                                |_| true,
                                work
                            ),
                            Binding::Missing
                        )
                    })))
        {
            // JavaScript documentation types without bindings are unresolved type sites.
            // So is a type naming a declared value, such as `type Held = plain`
            // after `const plain = 1`.
            result.record_unit_omission(file.document.placement.unit(), role_kind(reference.role));
        }
    }

    /// Whether the name an unresolved reference starts with binds a declaration of the
    /// selected sources other than an import.
    fn names_local_declaration(
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
    ) -> bool {
        let Some(text) = file.text(reference.target) else {
            return false;
        };
        let name = text.split(['.', ':']).next().unwrap_or_default();
        // The innermost binding decides, as TypeScript binds a name to its innermost
        // declaration: a type parameter shadows an outer value or type of the same name.
        matches!(
            file.binding(name, reference.target.start, |_| true, work),
            Binding::Found(binding)
                if matches!(binding.kind, StaticBindingKind::Local)
                    && file.target_at(binding.name).is_some()
        )
    }

    /// Records one import of a whole module: the selected module it names, else the
    /// dependency or standard-library module its specifier spells, else a counted omission.
    pub(in crate::static_resolution) fn record_module_import(
        &self,
        file: &File<'source>,
        (range, module, kind): (ByteRange, ByteRange, super::ImportKind),
        occurrence: Option<StaticOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let external = occurrence
            .is_none()
            .then(|| self.javascript_module_target(file, file.text(module)?, kind, work))
            .flatten()
            .and_then(|target| {
                Self::external_site(file, range, range, ReferenceRole::Import, target)
            });
        let from = if kind == super::ImportKind::Dynamic {
            self.javascript_site_from(file, range, work, true)
        } else {
            self.javascript_module_identity(file, work)
        };
        if let Some(mut external) = external {
            external.edge_from = from;
            result.external.push(external);
        } else {
            result.record_kind(
                occurrence.map(|mut occurrence| {
                    // A re-export inside a declared module already names its owner.
                    if kind == super::ImportKind::Dynamic || occurrence.edge_from.is_none() {
                        occurrence.edge_from = from;
                    }
                    occurrence
                }),
                EdgeKind::Imports,
            );
        }
    }

    /// Records the module one reexport is written against and, for a named reexport, the
    /// declaration it exports.
    pub(in crate::static_resolution) fn record_reexport(
        &self,
        file: &File<'source>,
        (export, module): (&SyntaxExportBinding, ByteRange),
        occurrence: Option<StaticOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if export.kind == rift_syntax::SyntaxExportKind::Named
            && let Some(name) = export.local
        {
            let named = (|| {
                let module = file.text(module)?;
                let exported = file.text(name)?;
                let mode = super::super::javascript::ModuleMode::Esm;
                let target = self
                    .javascript_export(file, module, exported, mode, ReferenceRole::Type, work)
                    .or_else(|| {
                        (!export.type_only)
                            .then(|| {
                                self.javascript_export(
                                    file,
                                    module,
                                    exported,
                                    mode,
                                    ReferenceRole::Read,
                                    work,
                                )
                            })
                            .flatten()
                    })?;
                let mut named = self.occurrence(file, name, name, ReferenceRole::Import, target)?;
                named.edge_from = self.javascript_module_identity(file, work);
                Some(named)
            })();
            // An external name is recorded below; only a resolved project name joins here.
            if let Some(named) = named {
                result.record(Some(named));
            }
        }
        if occurrence.is_none() {
            let external = export.local.and_then(|name| {
                let import = (file.text(module)?, Some(file.text(name)?));
                let target = self.javascript_import_target(
                    file,
                    import,
                    &[],
                    super::ImportKind::Static,
                    work,
                )?;
                Self::external_site(file, name, name, ReferenceRole::Import, target)
            });
            self.push_module_import(file, external, work, result);
        }
        self.record_module_import(
            file,
            (export.range, module, super::ImportKind::Static),
            occurrence,
            work,
            result,
        );
    }

    /// Records one Rust glob import: the selected declaration its path names, else the
    /// dependency or standard-library path it spells, else a counted omission.
    pub(in crate::static_resolution) fn record_glob_import(
        &self,
        file: &File<'source>,
        imported: &StaticRustUse,
        occurrence: Option<StaticOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let external = occurrence
            .is_none()
            .then(|| self.external_use(file, imported.range, work))
            .flatten()
            .and_then(|target| {
                let range = imported.range;
                self.external_occurrence(file, range, range, ReferenceRole::Import, target, work)
            });
        if let Some(external) = external {
            result.external.push(external);
        } else {
            result.record_kind(occurrence, EdgeKind::Imports);
        }
    }

    /// Records one import the file's module itself holds, whatever declaration it is
    /// written in.
    fn push_module_import(
        &self,
        file: &File<'source>,
        external: Option<ExternalOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if let Some(mut external) = external {
            external.edge_from = self.javascript_module_identity(file, work);
            result.external.push(external);
        }
    }

    /// Whether an unresolved reference can name a declaration outside the selected sources.
    fn names_external_declaration(
        &self,
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
    ) -> bool {
        let Some(text) = file.text(reference.target) else {
            return false;
        };
        let rust = file.language == Some(ShippedLanguage::Rust);
        if rust && text.contains(['.', ':']) {
            return true;
        }
        let name = text.split(['.', ':']).next().unwrap_or_default();
        let accepts = |kind| !rust || super::super::rust::is_type_binding(kind);
        match file.binding(name, reference.target.start, accepts, work) {
            Binding::Found(binding) => self.binding_names_external(file, binding, text),
            Binding::Blocked if reference.role == ReferenceRole::Type => {
                // Ambiguous imports establish an omitted type use without selecting a target.
                let mut count = 0_usize;
                let mut external = true;
                let found = file.innermost_bindings(
                    name,
                    reference.target.start,
                    work,
                    |binding| accepts(binding.kind),
                    |binding, first| {
                        if first {
                            count = 0;
                            external = true;
                        }
                        count = count.saturating_add(1);
                        external &= self.binding_names_external(file, binding, text);
                    },
                );
                found && count > 1 && external
            }
            Binding::Missing | Binding::Blocked => false,
        }
    }

    fn binding_names_external(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        spelling: &str,
    ) -> bool {
        match binding.kind {
            StaticBindingKind::PythonImport { module, .. }
            | StaticBindingKind::PythonModule { module } => file
                .text(module)
                .filter(|module| *module != spelling)
                .and_then(|module| module.split('.').next())
                .is_some_and(|root| !root.is_empty() && !self.python.declares_root(root)),
            StaticBindingKind::JavaScriptImport { module, .. }
            | StaticBindingKind::JavaScriptEdgeNamespace { module }
            | StaticBindingKind::JavaScriptRequire { module, .. }
            | StaticBindingKind::JavaScriptTypeImport { module, .. } => {
                file.text(module).is_some_and(super::dependency_specifier)
            }
            StaticBindingKind::RustUse { .. } => true,
            _ => false,
        }
    }

    /// One external occurrence, attributed to the declaration a local target at the same
    /// site would be attributed to.
    pub(in crate::static_resolution) fn external_occurrence(
        &self,
        file: &File<'source>,
        range: ByteRange,
        callee_range: ByteRange,
        role: ReferenceRole,
        target: super::ExternalTarget,
        work: &mut Work,
    ) -> Option<ExternalOccurrence> {
        let mut occurrence = Self::external_site(file, range, callee_range, role, target)?;
        occurrence.edge_from = self.external_from(file, range, role, work);
        occurrence.role = self.occurrence_role(file, range, role);
        Some(occurrence)
    }

    /// The declaration a site belongs to when the language states one other than the
    /// innermost declaration around it.
    fn external_from(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<SymbolAddress> {
        match (file.language, role) {
            (Some(language), ReferenceRole::Call) if language.is_ecmascript() => {
                self.javascript_call_from(file, range, work)
            }
            (Some(language), ReferenceRole::Import) if language.is_ecmascript() => {
                self.javascript_module_from(file, range, work)
            }
            (Some(language), _) if language.is_ecmascript() => self
                .javascript_assignment_reference_from(file, range, role, work)
                .or_else(|| self.javascript_module_from(file, range, work)),
            (Some(ShippedLanguage::Python), ReferenceRole::Call) => {
                let caller = file.python_caller(range)?;
                self.python_identity(file, range, caller)
            }
            (Some(ShippedLanguage::Python), ReferenceRole::Import) => {
                self.python_identity(file, range, file.qualified_target(".")?)
            }
            (Some(ShippedLanguage::Python), ReferenceRole::Read | ReferenceRole::Write) => {
                let caller = file.enclosing_callable(range)?;
                self.python_identity(file, range, caller)
            }
            (Some(ShippedLanguage::Rust), ReferenceRole::Import) => {
                self.rust_module_from(file, range, work)
            }
            _ => None,
        }
    }
}
