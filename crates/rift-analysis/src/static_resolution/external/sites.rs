//! Records the sites resolution against the selected sources left without a target.

use rift_core::ReferenceRole;
use rift_protocol::identity::SymbolFqdn;
use rift_protocol::read::EdgeKind;
use rift_syntax::{
    ByteRange, StaticBinding, StaticBindingKind, StaticReference, StaticRustUse,
    SyntaxExportBinding,
};

use super::super::{Binding, File, Index, StaticOccurrence, StaticResolution, Work};
use super::ExternalOccurrence;
use crate::edge::role_kind;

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

    pub(in crate::static_resolution) fn resolve_external_references(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.external.len();
        for (path, references) in std::mem::take(&mut result.external_references) {
            let Some(file) = self.files.get(path.as_str()) else {
                continue;
            };
            for reference in references {
                if !work.charge() {
                    break;
                }
                self.resolve_external_reference(file, &reference, work, result);
            }
            if work.exhausted {
                break;
            }
        }
        if result.external.len() > start {
            result.late_external_start = Some(start);
        }
    }

    fn resolve_external_reference(
        &self,
        file: &File<'source>,
        reference: &StaticReference,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let language = file.document.facts.language().name.as_str();
        if rift_syntax::EcmaScriptLanguage::parse(language).is_some()
            && reference.role == ReferenceRole::Type
            && file
                .text(reference.target)
                .is_some_and(Self::javascript_lib_type)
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
            })
        {
            return;
        }
        let occurrence = (language != "rust" && reference.role != ReferenceRole::Type)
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
        } else if !(language == "python" && reference.role == ReferenceRole::Read)
            && self.names_external_declaration(file, reference, work)
        {
            // Python's written root already accounts for an unresolved read.
            result.record_unit_omission(file.document.placement.unit(), role_kind(reference.role));
        } else if reference.role == ReferenceRole::Type
            && (Self::names_local_declaration(file, reference, work)
                || (rift_syntax::EcmaScriptLanguage::parse(language)
                    == Some(rift_syntax::EcmaScriptLanguage::JavaScript)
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

    /// These lib declarations have the same treatment in TypeScript and `JSDoc`.
    fn javascript_lib_type(name: &str) -> bool {
        use rift_syntax::EcmaScriptWellKnownName;
        matches!(
            EcmaScriptWellKnownName::parse(name),
            Some(
                EcmaScriptWellKnownName::Object
                    | EcmaScriptWellKnownName::ArrayType
                    | EcmaScriptWellKnownName::Promise
                    | EcmaScriptWellKnownName::Error
            )
        )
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
        (range, module): (ByteRange, ByteRange),
        occurrence: Option<StaticOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let external = occurrence
            .is_none()
            .then(|| self.javascript_module_target(file, file.text(module)?))
            .flatten()
            .and_then(|target| {
                Self::external_site(file, range, range, ReferenceRole::Import, target)
            });
        if external.is_some() {
            self.push_module_import(file, external, work, result);
        } else {
            result.record_kind(occurrence, EdgeKind::Imports);
        }
    }

    /// Records the module one reexport is written against and, for a named reexport of a
    /// dependency or standard-library module, the name it exports.
    pub(in crate::static_resolution) fn record_reexport(
        &self,
        file: &File<'source>,
        (export, module): (&SyntaxExportBinding, ByteRange),
        occurrence: Option<StaticOccurrence>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        if occurrence.is_none() {
            let external = export.local.and_then(|name| {
                let import = (file.text(module)?, Some(file.text(name)?));
                let target = self.javascript_import_target(file, import, &[])?;
                Self::external_site(file, name, name, ReferenceRole::Import, target)
            });
            self.push_module_import(file, external, work, result);
        }
        self.record_module_import(file, (export.range, module), occurrence, work, result);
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
        let rust = file.document.facts.language().name == "rust";
        if rust && text.contains(['.', ':']) {
            return true;
        }
        let name = text.split(['.', ':']).next().unwrap_or_default();
        let accepts = |kind| !rust || super::super::rust::is_type_binding(kind);
        match file.binding(name, reference.target.start, accepts, work) {
            Binding::Found(binding) => self.binding_names_external(file, binding, text),
            Binding::Blocked if reference.role == ReferenceRole::Type && !work.exhausted => {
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
                found == Some(true) && count > 1 && external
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
                .is_some_and(|root| !root.is_empty() && !self.edge_python.declares_root(root)),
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
        target: SymbolFqdn,
        work: &mut Work,
    ) -> Option<ExternalOccurrence> {
        let mut occurrence = Self::external_site(file, range, callee_range, role, target)?;
        occurrence.edge_from = self.external_from(file, range, role, work);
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
    ) -> Option<SymbolFqdn> {
        match (file.document.facts.language().name.as_str(), role) {
            ("javascript" | "typescript", ReferenceRole::Call) => {
                self.javascript_call_from(file, range, work)
            }
            ("javascript" | "typescript", ReferenceRole::Import) => {
                self.javascript_module_from(file, range, work)
            }
            ("javascript" | "typescript", _) => self
                .javascript_assignment_reference_from(file, range, role, work)
                .or_else(|| self.javascript_module_from(file, range, work)),
            ("python", ReferenceRole::Call) => {
                let caller = file.python_caller(range)?;
                self.python_identity(file, range, caller)
            }
            ("python", ReferenceRole::Import) => {
                self.python_identity(file, range, file.qualified_target(".")?)
            }
            ("python", ReferenceRole::Read | ReferenceRole::Write) => {
                let caller = file.enclosing_callable(range)?;
                self.python_identity(file, range, caller)
            }
            ("rust", ReferenceRole::Import) => self.rust_module_from(file, range, work),
            _ => None,
        }
    }
}
