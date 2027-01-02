//! Resolves captured ECMAScript exports without a normalized graph.

use super::javascript::{
    ImportKind, ModuleMode, PackageModes, javascript_or_typescript, js_binding,
};
use super::javascript_workspaces::{PackageEntry, PackagePlace};
use super::replay::{record_export, record_file};
use super::{File, Target, Work};
use crate::analyzer::module::typescript::{
    Loader, binding_name_from_token, folder_path, package_file_candidates,
};
use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptToken;
use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{
    ByteRange, JavaScriptSyntaxProvider, StaticBindingKind, SyntaxExportBinding, SyntaxExportKind,
};
use rift_syntax::{EcmaScriptExtension, EcmaScriptKeyword};
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ExportSlot<'source> {
    Default,
    Named(&'source str),
    Unknown,
}

enum ExportName<'source> {
    Value(Cow<'source, str>),
    Written(&'source str),
}

impl<'source> ExportName<'source> {
    fn selector(name: &'source str, mode: ModuleMode) -> Self {
        if mode != ModuleMode::Esm {
            Self::Written(name)
        } else if name.starts_with(['"', '\'']) {
            binding_name_from_token(name)
                .map_or(Self::Written(name), |name| Self::Value(Cow::Owned(name)))
        } else {
            Self::Value(Cow::Borrowed(name))
        }
    }

    /// A string value that itself starts with a quote can match only a decoded token.
    fn written(&self) -> Option<&str> {
        match self {
            Self::Value(value) => (!value.starts_with(['"', '\''])).then_some(value.as_ref()),
            Self::Written(name) => Some(name),
        }
    }

    fn value(&self) -> Option<&str> {
        match self {
            Self::Value(value) => Some(value.as_ref()),
            Self::Written(_) => None,
        }
    }

    fn is_default(&self) -> bool {
        self.written() == Some(EcmaScriptKeyword::Default.as_str())
    }
}

fn literal_binding_name(
    file: &File<'_>,
    binding: &SyntaxExportBinding,
    name: &str,
) -> Option<String> {
    if name.starts_with(['"', '\''])
        && matches_export_form(file.text(binding.range)?, ModuleMode::Esm)
    {
        binding_name_from_token(name)
    } else {
        None
    }
}

/// Records that a step asks the module at `path` for the export `slot`. A name that is not
/// known as the module writes it stands for the whole file.
fn record_slot(path: &str, slot: ExportSlot<'_>, mode: ModuleMode) {
    let name = match slot {
        ExportSlot::Default => Some(Cow::Borrowed(EcmaScriptKeyword::Default.as_str())),
        ExportSlot::Named(name) => match ExportName::selector(name, mode) {
            ExportName::Value(name) => Some(name),
            ExportName::Written(name) => Some(Cow::Borrowed(name)),
        },
        ExportSlot::Unknown => None,
    };
    match name.filter(|name| !name.contains(['\\', '"', '\'', '.'])) {
        Some(name) => record_export(path, &name),
        None => record_file(path),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ResolvedExport<'source> {
    Declaration {
        target: Target<'source>,
        member: Option<&'source str>,
    },
    Module(&'source super::StaticSource<'source>),
}

impl ResolvedExport<'_> {
    pub(super) fn key(&self) -> (&rift_core::ProjectPath, Option<&str>, Option<&str>) {
        match self {
            Self::Declaration { target, member } => (
                target.file.path,
                Some(&target.symbol.qualified_name),
                *member,
            ),
            Self::Module(file) => (file.path, None, None),
        }
    }
}

pub(super) trait ExportFiles<'source> {
    fn get(&self, path: &str) -> Option<&File<'source>>;
}

impl<'source> ExportFiles<'source> for super::replay::Files<'source> {
    /// The place alone: what the resolver reads of a module it records by name
    /// ([`record_slot`]).
    fn get(&self, path: &str) -> Option<&File<'source>> {
        self.place(path)
    }
}

pub(super) struct Exports<'index, 'source> {
    pub(super) files: &'index dyn ExportFiles<'source>,
    pub(super) modes: &'index PackageModes<'source>,
    /// The names files export, for a caller that resolves every one of them.
    pub(super) names: Option<&'index NameIndex<'source>>,
}

/// What a file holds by its path, read once.
type ByPath<'source, Held> = RefCell<BTreeMap<&'source str, Option<Rc<Held>>>>;

#[cfg(test)]
thread_local! {
    pub(super) static MAPPING_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// The stars that lookups with a [`NameIndex`] asked for a name.
    pub(crate) static STARS_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What each file exports, for a caller that asks every file for every name.
#[derive(Default)]
pub(super) struct NameIndex<'source> {
    /// The names of a file. `None` for one whose module value is open.
    names: ByPath<'source, Names<'source>>,
    /// The stars of a file by the names they give. `None` for one that writes its module
    /// value, whose stars depend on that write.
    stars: ByPath<'source, StarsByName<'source>>,
}

/// The stars of one file that can give each name, as positions among all its stars.
#[derive(Default)]
struct StarsByName<'source> {
    written: BTreeMap<&'source str, Vec<usize>>,
    literals: BTreeMap<String, Vec<usize>>,
    /// Stars over a module that leaves open what it exports.
    open: Vec<usize>,
}

impl<'source> StarsByName<'source> {
    fn add(&mut self, position: usize, names: &Names<'source>) {
        for name in &names.written {
            self.written.entry(*name).or_default().push(position);
        }
        for name in &names.literals {
            let stars = self.literals.entry(name.clone()).or_default();
            stars.push(position);
        }
    }

    /// The stars that can give `name`, in the order the file writes them.
    fn giving(&self, name: &ExportName<'_>) -> BTreeSet<usize> {
        let written = name.written().and_then(|name| self.written.get(name));
        let literal = name.value().and_then(|name| self.literals.get(name));
        let named = written.into_iter().chain(literal).flatten();
        named.chain(&self.open).copied().collect()
    }
}

#[derive(Default)]
pub(super) struct Names<'source> {
    pub(super) written: BTreeSet<&'source str>,
    literals: BTreeSet<String>,
}

impl Names<'_> {
    fn contains(&self, name: &str, mode: ModuleMode) -> bool {
        let name = ExportName::selector(name, mode);
        name.written()
            .is_some_and(|name| self.written.contains(name))
            || name
                .value()
                .is_some_and(|name| self.literals.contains(name))
    }

    /// Whether `name` is one of them, however the file writes it.
    pub(super) fn has(&self, name: &str) -> bool {
        self.written.contains(name) || self.literals.contains(name)
    }
}

impl<'source> Exports<'_, 'source> {
    pub(super) fn imported(
        &self,
        from: &File<'source>,
        module: &str,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        self.imported_with_loader(
            from,
            module,
            self.modes.typescript_loader(from.document.path.as_str()),
            work,
        )
    }

    fn imported_with_loader(
        &self,
        from: &File<'source>,
        module: &str,
        loader: Loader,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        if let Some(mapped) = mapped_file(self.files, self.modes, from, module) {
            return Some(mapped);
        }
        if module.starts_with('#') {
            return package_import_file(
                self.files,
                self.modes,
                from,
                module,
                ImportKind::Static,
                work,
            );
        }
        if loader == Loader::CommonJs
            && let Some(file) = package_module_file(
                self.files,
                self.modes,
                from,
                module,
                ImportKind::Require,
                work,
            )
        {
            return Some(file);
        }
        let path = relative_path(from.document.path.as_str(), module, work)?;
        path_file(self.files, self.modes, from, &path, loader, work)
    }

    /// A comment import selects types with the reading file's conditions. The target's
    /// runtime format cannot refuse a type, including a package declaration file.
    pub(super) fn imported_type(
        &self,
        from: &File<'source>,
        module: &str,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        if let Some(mapped) = mapped_file(self.files, self.modes, from, module) {
            return Some(mapped);
        }
        if module.starts_with('#') {
            return package_import_file(
                self.files,
                self.modes,
                from,
                module,
                ImportKind::Type,
                work,
            );
        }
        if let Some(imported) =
            package_module_file(self.files, self.modes, from, module, ImportKind::Type, work)
        {
            return Some(imported);
        }
        let path = relative_path(from.document.path.as_str(), module, work)?;
        declared_file(
            self.files,
            self.modes,
            &path,
            Spelling::Relative,
            ImportKind::Type.loader(self.modes, from.document.path.as_str()),
        )
        .or_else(|| module_file(self.files, self.modes, &path, false))
    }

    /// The module an ES import or export names: by the manifests of the project, by a path, or
    /// as a private import.
    pub(super) fn imported_module(
        &self,
        from: &File<'source>,
        module: &str,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        package_module_file(
            self.files,
            self.modes,
            from,
            module,
            ImportKind::Static,
            work,
        )
        .or_else(|| self.imported(from, module, work))
    }

    /// The file a specifier names for one export: in a declaration file the declaration file
    /// it reaches, and the written runtime file for a name that one does not declare.
    pub(super) fn imported_for(
        &self,
        from: &File<'source>,
        module: &str,
        name: &str,
        mode: ModuleMode,
        work: &mut Work,
    ) -> Option<&File<'source>> {
        let imported = if mode == ModuleMode::CommonJs {
            self.imported_with_loader(from, module, Loader::CommonJs, work)
        } else {
            self.imported_module(from, module, work)
        };
        let typescript = ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript);
        let from = from.document.path.as_str();
        let (name, _) = split_export_name(name, mode);
        if module.starts_with('#')
            || !is_declaration_file(from)
            || imported.is_some_and(|imported| self.declares(imported, name, mode, work))
        {
            return imported;
        }
        let path = relative_path(from, module, work)?;
        if typescript
            && mode != ModuleMode::CommonJs
            && self.modes.typescript_loader(from) == Loader::Module
        {
            return module_extension(&path)
                .then(|| self.files.get(&path))
                .flatten()
                .or(imported);
        }
        module_file(self.files, self.modes, &path, false).or(imported)
    }

    /// Whether the file exports `name`, itself or through a star.
    fn declares(
        &self,
        file: &File<'source>,
        name: &str,
        mode: ModuleMode,
        work: &mut Work,
    ) -> bool {
        if !ExportName::selector(name, mode).is_default() {
            return self
                .names(file, Some((name, mode)), work)
                .is_none_or(|names| names.contains(name, mode));
        }
        record_slot(file.document.path.as_str(), ExportSlot::Default, mode);
        file.document
            .facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .any(|binding| {
                binding.container.is_none()
                    && (binding.kind == SyntaxExportKind::Default
                        || binding
                            .exported
                            .and_then(|range| file.text(range))
                            .is_some_and(|name| {
                                name == EcmaScriptKeyword::Default.as_str()
                                    || (mode == ModuleMode::Esm
                                        && literal_binding_name(file, binding, name).as_deref()
                                            == Some(EcmaScriptKeyword::Default.as_str()))
                            }))
            })
    }

    pub(super) fn resolve(
        &self,
        from: &File<'source>,
        module: &str,
        name: &'source str,
        mode: ModuleMode,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        let imported = if mode == ModuleMode::CommonJs
            && self
                .modes
                .exact_import(from.document.path.as_str(), module, work)
        {
            package_import_file(
                self.files,
                self.modes,
                from,
                module,
                ImportKind::Require,
                work,
            )?
        } else {
            self.imported_for(from, module, name, mode, work)?
        };
        self.resolve_imported(
            (from, module),
            imported,
            name,
            (mode, ImportKind::Static),
            role,
            work,
        )
    }

    pub(super) fn resolve_imported(
        &self,
        origin: (&File<'source>, &str),
        imported: &File<'source>,
        name: &'source str,
        loading: (ModuleMode, ImportKind),
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        let (from, module) = origin;
        let (mode, kind) = loading;
        let package_commonjs = mode == ModuleMode::Esm
            && (kind == ImportKind::Dynamic || !module.starts_with(['.', '/', '#']))
            && self.modes.mode(imported.document.path.as_str(), work) == ModuleMode::CommonJs;
        let mode = if package_commonjs {
            // Node exposes the module value as default, and only statically named exports.
            if name == EcmaScriptKeyword::Default.as_str() {
                return self.resolve_value(imported, role, work);
            }
            if !Self::direct_commonjs_export(imported, name, work) {
                return None;
            }
            ModuleMode::CommonJs
        } else if mode == ModuleMode::Esm
            && module.starts_with('#')
            && (ShippedLanguage::of(from.document.facts.language())
                == Some(ShippedLanguage::JavaScript))
            && self.named_private_commonjs_export(imported, module, name, work)
        {
            ModuleMode::CommonJs
        } else {
            mode
        };
        let mode = if mode == ModuleMode::CommonJs
            && ShippedLanguage::of(imported.document.facts.language())
                .is_some_and(ShippedLanguage::is_typescript)
            && imported.facts.has_javascript_module_syntax()
        {
            ModuleMode::Esm
        } else {
            mode
        };
        self.resolve_file(imported, name, mode, role, work)
    }

    fn named_private_commonjs_export(
        &self,
        file: &File<'source>,
        module: &str,
        name: &'source str,
        work: &mut Work,
    ) -> bool {
        let path = file.document.path.as_str();
        if name == EcmaScriptKeyword::Default.as_str()
            || !self.modes.exact_nested_import(module, path, work)
            || self.modes.mode(path, work) != ModuleMode::CommonJs
        {
            return false;
        }
        Self::direct_commonjs_export(file, name, work)
    }

    /// `CommonJS` names that Node can see without evaluating the module.
    fn direct_commonjs_export(file: &File<'source>, name: &'source str, work: &mut Work) -> bool {
        record_file(file.document.path.as_str());
        let Some(exports) = file.exports.as_ref() else {
            return false;
        };
        // An ESM import can use a directly written, named CommonJS export at this checked entry.
        for binding in exports.candidates(Some(&ExportName::Written(name)), false, &[]) {
            work.charge();
            if binding.kind == SyntaxExportKind::Named
                && binding.container.is_none()
                && binding.source.is_none()
                && file.text(binding.range).is_some_and(|written| {
                    written
                        .strip_prefix(EcmaScriptWellKnownName::Exports.as_str())
                        .is_some_and(|tail| tail.starts_with('.'))
                        || written
                            .strip_prefix(EcmaScriptWellKnownName::ModuleExports.as_str())
                            .is_some_and(|tail| tail.starts_with('.'))
                })
            {
                return true;
            }
        }
        false
    }

    pub(super) fn resolve_file(
        &self,
        file: &File<'source>,
        name: &'source str,
        mode: ModuleMode,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        self.resolve_slot(file, ExportSlot::Named(name), mode, role, work)
    }

    pub(super) fn resolve_module_value(
        &self,
        from: &File<'source>,
        module: &str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        self.resolve_value(self.imported(from, module, work)?, role, work)
    }

    /// The one file a forward of the whole module reaches. A condition that selects between
    /// modules leaves one only when the others are relative paths that name no file.
    fn forwarded_file(&self, file: &File<'source>, work: &mut Work) -> Option<&File<'source>> {
        let mut found: Option<&File<'source>> = None;
        for (module, member) in &file.module_value.modules {
            if member.is_some() {
                return None;
            }
            match self.imported(file, module, work) {
                Some(imported)
                    if found.is_some_and(|found| found.document.path != imported.document.path) =>
                {
                    return None;
                }
                Some(imported) => found = Some(imported),
                None if names_source(module) => {}
                None => return None,
            }
        }
        found
    }

    /// The settled pair of the object literal a `CommonJS` file forwards: `name`, or for the
    /// module value the member it takes from the module.
    pub(super) fn literal_member(
        &self,
        file: &File<'source>,
        name: Option<&'source str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut path = file.document.path.as_str();
        let mut name = name;
        let mut visited = std::collections::BTreeSet::new();
        while visited.insert(path) {
            record_file(path);
            let file = self.files.get(path)?;
            work.charge();
            if file.module_value.value == ModuleValue::Forward {
                path = match (name, file.module_value.modules.as_slice()) {
                    (None, &[(module, Some(member))]) => {
                        name = Some(member);
                        self.imported(file, module, work)?
                    }
                    (_, _) => self.forwarded_file(file, work)?,
                }
                .document
                .path
                .as_str();
                continue;
            }
            let literal = file.facts.commonjs_export()?.literal?;
            let owner = file.qualified_target(EcmaScriptKeyword::Default.as_str())?;
            return (owner.symbol.kind == EcmaScriptSymbolKind::Object.as_str()
                && owner.symbol.body_range == Some(literal))
            .then(|| {
                file.qualified_target(&format!(
                    "{}.{}",
                    EcmaScriptKeyword::Default.as_str(),
                    name?
                ))
            })?
            .filter(|member| {
                member.symbol.syntax_element_kind == Some(EcmaScriptNodeKind::Pair.as_str())
                    && file.exported_pair_is_settled(*member)
            });
        }
        None
    }

    /// What the module value of a `CommonJS` file is.
    pub(super) fn resolve_value(
        &self,
        file: &File<'source>,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        self.resolve_slot(file, ExportSlot::Default, ModuleMode::CommonJs, role, work)
    }

    fn resolve_slot(
        &self,
        file: &File<'source>,
        slot: ExportSlot<'source>,
        mode: ModuleMode,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        let (name, member) = match slot {
            ExportSlot::Named(name) => {
                let (head, tail) = split_export_name(name, mode);
                (ExportSlot::Named(head), tail)
            }
            ExportSlot::Default => (ExportSlot::Default, None),
            ExportSlot::Unknown => return None,
        };
        let mut pending = vec![(file, name, member)];
        let mut visited = std::collections::BTreeSet::new();
        let mut found: Option<ResolvedExport<'source>> = None;
        while let Some((file, name, member)) = pending.pop() {
            work.charge();
            if !visited.insert((file.document.path.as_str(), name, member)) {
                continue;
            }
            record_slot(file.document.path.as_str(), name, mode);
            let mode = if role == rift_core::ReferenceRole::Type {
                if file.facts.has_javascript_module_syntax() {
                    ModuleMode::Esm
                } else {
                    ModuleMode::CommonJs
                }
            } else {
                if !self.accepts(file, mode, work) {
                    continue;
                }
                mode
            };
            let (direct, stars) = self.export_candidates(file, name, mode, role, work)?;
            let Some(export) = direct else {
                let default = match name {
                    ExportSlot::Default => true,
                    ExportSlot::Named(name) => ExportName::selector(name, mode).is_default(),
                    ExportSlot::Unknown => false,
                };
                // A forward another value can replace establishes no target.
                if stars.iter().any(|star| !star.settled) {
                    return None;
                }
                for star in stars {
                    // Only `module.exports = require(..)` passes the module value on.
                    if default && !star.replaces_module {
                        continue;
                    }
                    let imported = if star.conditional {
                        Some(self.forwarded_file(file, work)?)
                    } else {
                        self.imported_module(file, star.module, work)
                    };
                    let imported = imported.filter(|imported| match name {
                        ExportSlot::Named(name) => {
                            default || self.supplies(imported, name, mode, work)
                        }
                        ExportSlot::Default | ExportSlot::Unknown => true,
                    });
                    pending.extend(imported.map(|imported| (imported, name, member)));
                }
                continue;
            };
            let export = self.local_export(file, export, role, work)?;
            let candidate = match export {
                Export::Declaration(range) => Some(ResolvedExport::Declaration {
                    target: file.target_at(range)?,
                    member,
                }),
                Export::Reexport { module, name } => {
                    if let Some(imported) = self.imported_for(file, module, name, mode, work) {
                        pending.push((imported, ExportSlot::Named(name), member));
                    }
                    None
                }
                Export::Module { module } => {
                    let imported = self.imported_module(file, module, work)?;
                    if let Some(member) = member {
                        let (name, tail) = split_name(member);
                        pending.push((imported, ExportSlot::Named(name), tail));
                        None
                    } else {
                        Some(ResolvedExport::Module(imported.document))
                    }
                }
                Export::Local { .. } => None,
            };
            if let Some(candidate) = candidate {
                if found.is_some_and(|previous| previous.key() != candidate.key()) {
                    return None;
                }
                found = Some(candidate);
            }
        }
        found
    }

    fn accepts(&self, file: &File<'source>, mode: ModuleMode, work: &mut Work) -> bool {
        let actual = self.modes.mode(file.document.path.as_str(), work);
        match mode {
            ModuleMode::Esm => actual != ModuleMode::CommonJs,
            ModuleMode::CommonJs => {
                actual == ModuleMode::CommonJs
                    || super::javascript::typescript_commonjs(file.document.path.as_str())
            }
            ModuleMode::Unknown | ModuleMode::NodeDefault => false,
        }
    }

    fn local_export(
        &self,
        file: &File<'source>,
        export: Export<'source>,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Export<'source>> {
        let Export::Local { name, position } = export else {
            return Some(export);
        };
        // `get: function () { return module.name }` exports a member of a required module.
        let (name, member) = split_name(name);
        if member.is_none()
            && let Some(signature) = file.declared_signature(name)
        {
            return Some(Export::Declaration(signature));
        }
        let binding = js_binding(file, self.modes, name, position, role, work)?;
        if let Some(member) = member {
            return self.required_member(file, binding, member, work);
        }
        match binding.kind {
            StaticBindingKind::Local
            | StaticBindingKind::JavaScriptClassValue { .. }
            | StaticBindingKind::JavaScriptInstance { .. }
            | StaticBindingKind::JavaScriptConstInstance { .. } => {
                Some(Export::Declaration(binding.name))
            }
            StaticBindingKind::JavaScriptImport { module, export } => Some(Export::Reexport {
                module: file.text(module)?,
                name: export
                    .and_then(|range| file.text(range))
                    .unwrap_or(EcmaScriptKeyword::Default.as_str()),
            }),
            StaticBindingKind::JavaScriptEdgeNamespace { module } => Some(Export::Module {
                module: file.text(module)?,
            }),
            // A required name exported again is a reexport of that module's export.
            StaticBindingKind::JavaScriptRequire {
                require,
                module,
                export,
            } if super::javascript::builtin_commonjs_name(
                file,
                self.modes,
                EcmaScriptWellKnownName::Require.as_str(),
                require.start,
                work,
            ) =>
            {
                let module = file.text(module)?;
                Some(match export {
                    Some(export) => Export::Reexport {
                        module,
                        name: file.text(export)?,
                    },
                    None => Export::Module { module },
                })
            }
            _ => None,
        }
    }

    fn required_member(
        &self,
        file: &File<'source>,
        binding: &rift_syntax::StaticBinding,
        member: &'source str,
        work: &mut Work,
    ) -> Option<Export<'source>> {
        let StaticBindingKind::JavaScriptRequire {
            require,
            module,
            export: None,
        } = binding.kind
        else {
            return None;
        };
        (!file.javascript_binding_reassigned(binding)
            && super::javascript::builtin_commonjs_name(
                file,
                self.modes,
                EcmaScriptWellKnownName::Require.as_str(),
                require.start,
                work,
            ))
        .then_some(())?;
        Some(Export::Reexport {
            module: file.text(module)?,
            name: member,
        })
    }

    /// Whether every computed key written on the file's exports is a symbol value: such a
    /// key replaces no named export. A key whose value is not established replaces any.
    fn export_keys_are_symbols(&self, file: &File<'source>, work: &mut Work) -> bool {
        file.export_keys
            .iter()
            .all(|&(name, position)| self.is_symbol_value(file, name, position, work))
    }

    /// Whether `name` is bound to a `const` whose initializer is a `Symbol(..)` value, in
    /// this file or, through `require`, in another file of the package.
    fn is_symbol_value(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> bool {
        work.charge();
        let role = rift_core::ReferenceRole::Read;
        // The write runs after the key's declaration or fails: source order decides nothing.
        let super::Binding::Found(binding) = file.binding(name, position, |_| true, work) else {
            return false;
        };
        if file.javascript_binding_reassigned(binding) {
            return false;
        }
        match binding.kind {
            StaticBindingKind::Local => file
                .target_at(binding.name)
                .is_some_and(|target| file.is_symbol_declaration(target)),
            StaticBindingKind::JavaScriptRequire {
                require,
                module,
                export: Some(export),
            } => {
                super::javascript::builtin_commonjs_name(
                    file,
                    self.modes,
                    EcmaScriptWellKnownName::Require.as_str(),
                    require.start,
                    work,
                ) && file
                    .text(module)
                    .zip(file.text(export))
                    .is_some_and(|(module, export)| {
                        self.exports_symbol(file, module, export, role, work)
                    })
            }
            _ => false,
        }
    }

    /// Whether the required module exports `name` as a symbol value: an exported `const`,
    /// or a property of the object literal the module exports.
    fn exports_symbol(
        &self,
        from: &File<'source>,
        module: &str,
        name: &'source str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> bool {
        let Some(supplied) = self.imported(from, module, work) else {
            return false;
        };
        record_file(supplied.document.path.as_str());
        if !supplied.named_export_is_written_once(name) {
            return false;
        }
        if let Some(resolved) = self.resolve_file(supplied, name, ModuleMode::CommonJs, role, work)
        {
            let ResolvedExport::Declaration {
                target,
                member: None,
            } = resolved
            else {
                return false;
            };
            let path = target.file.path.as_str();
            record_file(path);
            return self
                .files
                .get(path)
                .is_some_and(|file| file.is_symbol_declaration(target));
        }
        let value = self.resolve_slot(
            supplied,
            ExportSlot::Default,
            ModuleMode::CommonJs,
            role,
            work,
        );
        let owner = match value {
            Some(ResolvedExport::Declaration {
                target,
                member: None,
            }) => Some(target),
            Some(_) => return false,
            None => supplied
                .facts
                .commonjs_export()
                .and_then(|export| export.literal)
                .and_then(|_| supplied.qualified_target(EcmaScriptKeyword::Default.as_str())),
        };
        let Some(owner) = owner else {
            return false;
        };
        let path = owner.file.path.as_str();
        record_file(path);
        let Some(file) = self.files.get(path) else {
            return false;
        };
        let property = file.qualified_target(&format!("{}.{}", owner.symbol.qualified_name, name));
        property.is_some_and(|property| file.is_symbol_property(owner, property))
    }

    fn export_candidates(
        &self,
        file: &File<'source>,
        name: ExportSlot<'source>,
        mode: ModuleMode,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<ExportCandidates<'source>> {
        if mode == ModuleMode::CommonJs
            && role == rift_core::ReferenceRole::Call
            && let ExportSlot::Named(name) = name
            && let Some(binding) = file.commonjs_class_initializations.get(name)
            && let Some(class) = self.commonjs_initialized_class(file, binding, work)
        {
            return Some((Some(class), Vec::new()));
        }
        let mut found: Option<Export<'source>> = None;
        let mut stars = Vec::new();
        let mut keys_are_symbols = None;
        let named = match name {
            ExportSlot::Named(name) => Some(ExportName::selector(name, mode)),
            ExportSlot::Default | ExportSlot::Unknown => None,
        };
        let default =
            name == ExportSlot::Default || named.as_ref().is_some_and(ExportName::is_default);
        let exports = file.exports.as_ref()?;
        let asked = self.stars_for(file, exports, named.as_ref(), work);
        for binding in exports.candidates(named.as_ref(), default, &asked) {
            work.charge();
            let written = file.text(binding.range)?;
            if !matches_export_form(written, mode)
                || binding.container.is_some()
                || !file.javascript_export_role(binding, role)
                || file.exported_pair(binding).is_some()
            {
                continue;
            }
            if binding.kind == SyntaxExportKind::All {
                let module = literal_contents(file.text(binding.source?)?)?;
                let values = &file.module_value;
                let value = values.forwarded(binding.range);
                let settled = match value {
                    ModuleValue::Forward if !values.modules.contains(&(module, None)) => continue,
                    ModuleValue::Replaced => continue,
                    ModuleValue::Unsettled => false,
                    ModuleValue::Forward | ModuleValue::Unwritten => true,
                };
                stars.push(ExportStar {
                    module,
                    replaces_module: written
                        .starts_with(EcmaScriptWellKnownName::ModuleExports.as_str()),
                    settled,
                    conditional: value == ModuleValue::Forward && values.modules.len() > 1,
                });
                continue;
            }
            if binding.kind == SyntaxExportKind::Default
                && ((mode == ModuleMode::CommonJs) != (name == ExportSlot::Default))
            {
                continue;
            }
            if mode == ModuleMode::CommonJs && role == rift_core::ReferenceRole::Call {
                let symbols = match keys_are_symbols {
                    Some(symbols) => symbols,
                    None => *keys_are_symbols.insert(self.export_keys_are_symbols(file, work)),
                };
                if !symbols
                    || !file.javascript_written_export_is_stable(binding)
                    || !file.javascript_alias_write_is_stable(binding, work)
                {
                    return None;
                }
            }
            // `module.exports = require(..).name` gives the value as a whole forward does.
            if binding.kind == SyntaxExportKind::Default
                && let Some(module) = file.required_module(binding)
            {
                match file.module_value.forwarded(binding.range) {
                    ModuleValue::Forward if !file.module_value.modules.contains(&module) => {
                        continue;
                    }
                    ModuleValue::Replaced => continue,
                    ModuleValue::Unsettled => return None,
                    ModuleValue::Forward | ModuleValue::Unwritten => {}
                }
            }
            let target = file.javascript_export_candidate(binding, role, work)?;
            found = Some(match found {
                Some(previous) => previous.merge(target, file)?,
                None => target,
            });
        }
        Some((found, stars))
    }

    /// The final write uses a unique module-scope class binding at its actual position.
    fn commonjs_initialized_class(
        &self,
        file: &File<'source>,
        assignment: &SyntaxExportBinding,
        work: &mut Work,
    ) -> Option<Export<'source>> {
        let use_site = assignment.local?;
        let role = rift_core::ReferenceRole::Call;
        let binding = js_binding(
            file,
            self.modes,
            file.text(use_site)?,
            use_site.start,
            role,
            work,
        )?;
        let target = file.target_at(binding.name)?;
        (binding.kind == StaticBindingKind::Local
            && target.symbol.kind == EcmaScriptSymbolKind::Class.as_str()
            && target.symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::ClassDeclaration.as_str())
            && target.symbol.container.is_none()
            && target.symbol.item_range.end <= assignment.range.start)
            .then_some(Export::Declaration(binding.name))
    }

    fn collect_names<'index>(
        &'index self,
        file: &File<'source>,
        names: &mut Names<'source>,
        pending: &mut Vec<&'index File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for binding in file.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            if binding.container.is_some() {
                continue;
            }
            if binding.kind == SyntaxExportKind::All {
                if let Some(imported) =
                    self.imported_module(file, literal_contents(file.text(binding.source?)?)?, work)
                {
                    pending.push(imported);
                }
            } else if let Some(name) = binding
                .exported
                .and_then(|range| file.text(range))
                .filter(|name| *name != EcmaScriptKeyword::Default.as_str())
            {
                names.written.insert(name);
                if let Some(name) = literal_binding_name(file, binding, name) {
                    names.literals.insert(name);
                }
            }
        }
        Some(())
    }

    /// The names a file exports, itself and through its stars. `None` when the work bound is
    /// spent or a forward leaves open what the file exports. A step that looks for one name
    /// states it as `asked`, and records it at each file read.
    pub(super) fn names(
        &self,
        file: &File<'source>,
        asked: Option<(&str, ModuleMode)>,
        work: &mut Work,
    ) -> Option<Rc<Names<'source>>> {
        let path = file.document.path.as_str();
        let known = self
            .names
            .and_then(|index| index.names.borrow().get(path).cloned());
        if let Some(names) = known {
            return names;
        }
        let names = self.read_names(file, asked, work).map(Rc::new);
        if let Some(index) = self.names {
            index.names.borrow_mut().insert(path, names.clone());
        }
        names
    }

    /// The stars of `exports` to ask for `name`: the ones that can give it when the names of
    /// the files are held, else every one.
    fn stars_for(
        &self,
        file: &File<'source>,
        exports: &ExportBindings<'source>,
        name: Option<&ExportName<'_>>,
        work: &mut Work,
    ) -> Vec<&'source SyntaxExportBinding> {
        let giving = name
            .filter(|name| !name.is_default())
            .and_then(|name| Some(self.stars_by_name(file, exports, work)?.giving(name)));
        let stars = match giving {
            Some(giving) => giving.iter().map(|star| exports.stars[*star]).collect(),
            None => exports.stars.clone(),
        };
        #[cfg(test)]
        if self.names.is_some() {
            STARS_ASKED.set(STARS_ASKED.get() + stars.len());
        }
        stars
    }

    fn stars_by_name(
        &self,
        file: &File<'source>,
        exports: &ExportBindings<'source>,
        work: &mut Work,
    ) -> Option<Rc<StarsByName<'source>>> {
        let index = self.names?;
        let path = file.document.path.as_str();
        let known = index.stars.borrow().get(path).cloned();
        if let Some(stars) = known {
            return stars;
        }
        let stars = self.read_stars(file, exports, work).map(Rc::new);
        index.stars.borrow_mut().insert(path, stars.clone());
        stars
    }

    fn read_stars(
        &self,
        file: &File<'source>,
        exports: &ExportBindings<'source>,
        work: &mut Work,
    ) -> Option<StarsByName<'source>> {
        if file.module_value.value != ModuleValue::Unwritten {
            return None;
        }
        let mut stars = StarsByName::default();
        for (position, star) in exports.stars.iter().enumerate() {
            work.charge();
            let module = literal_contents(file.text(star.source?)?)?;
            let Some(imported) = self.imported(file, module, work) else {
                continue;
            };
            match self.names(imported, None, work) {
                Some(names) => stars.add(position, &names),
                None => stars.open.push(position),
            }
        }
        Some(stars)
    }

    /// The names that `from` passes on when it exports everything of each of `modules`, and
    /// the paths of the files that state them, without `from`. This asks what a step asks
    /// that looks there for a name, but for the name itself. `None` when a module on the way
    /// is not found, or it is open what one exports.
    pub(super) fn star_names<'module>(
        &self,
        from: &File<'source>,
        modules: impl Iterator<Item = &'module str>,
        work: &mut Work,
    ) -> Option<(Names<'source>, BTreeSet<&'source str>)> {
        let mut pending = Vec::new();
        for module in modules {
            pending.push(self.imported_module(from, module, work)?);
        }
        let from = from.document.path.as_str();
        let mut names = Names::default();
        let mut paths = BTreeSet::new();
        while let Some(file) = pending.pop() {
            work.charge();
            let path = file.document.path.as_str();
            // The step has asked `from` itself before it comes here.
            if path == from || !paths.insert(path) {
                continue;
            }
            // Whether the module takes part depends on its mode. Its names count in any.
            self.accepts(file, ModuleMode::Esm, work);
            if file.module_value.value != ModuleValue::Unwritten {
                return None;
            }
            let stars = file.exports.as_ref()?.stars.iter();
            let stars = stars.filter(|star| star.container.is_none()).count();
            let found = pending.len();
            self.collect_names(file, &mut names, &mut pending, work)?;
            if pending.len() - found != stars {
                return None;
            }
        }
        Some((names, paths))
    }

    /// Whether the file can export `name`.
    fn supplies(
        &self,
        file: &File<'source>,
        name: &str,
        mode: ModuleMode,
        work: &mut Work,
    ) -> bool {
        self.names.is_none()
            || self
                .names(file, Some((name, mode)), work)
                .is_none_or(|names| names.contains(name, mode))
    }

    fn read_names(
        &self,
        file: &File<'source>,
        asked: Option<(&str, ModuleMode)>,
        work: &mut Work,
    ) -> Option<Names<'source>> {
        let mut pending = vec![file];
        let mut visited = std::collections::BTreeSet::new();
        let mut names = Names::default();
        while let Some(file) = pending.pop() {
            work.charge();
            let path = file.document.path.as_str();
            if !visited.insert(path) {
                continue;
            }
            if let Some((name, mode)) = asked {
                record_slot(path, ExportSlot::Named(name), mode);
            }
            if file.module_value.value == ModuleValue::Unsettled {
                return None;
            }
            self.collect_names(file, &mut names, &mut pending, work)?;
        }
        Some(names)
    }
}

fn split_export_name(name: &str, mode: ModuleMode) -> (&str, Option<&str>) {
    if mode == ModuleMode::Esm && name.starts_with(['"', '\'']) {
        (name, None)
    } else {
        split_name(name)
    }
}

fn split_name(name: &str) -> (&str, Option<&str>) {
    name.split_once('.')
        .map_or((name.trim(), None), |(head, tail)| {
            (head.trim(), Some(tail.trim()))
        })
}

/// Whether a specifier is a relative path that can only name a JavaScript file.
fn names_source(module: &str) -> bool {
    (module.starts_with("./") || module.starts_with("../"))
        && std::path::Path::new(module)
            .extension()
            .is_none_or(|extension| {
                [
                    EcmaScriptExtension::Js,
                    EcmaScriptExtension::Cjs,
                    EcmaScriptExtension::Mjs,
                ]
                .iter()
                .any(|known| extension == &known.as_str()[1..])
            })
}

/// Resolves a checked package import alias under its own manifest. A declaration
/// consumer can use typed source substitution, while runtime reads keep the selected file.
pub(super) fn package_import_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    specifier: &str,
    kind: ImportKind,
    work: &mut Work,
) -> Option<&'index File<'source>> {
    if let Some(mapped) = mapped_file(files, modes, from, specifier) {
        return Some(mapped);
    }
    let typescript = kind == ImportKind::Type
        || ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript);
    let current = from.document.path.as_str();
    if !typescript && kind.is_refused(modes, current, work) {
        return None;
    }
    let reader = kind.reader(modes, current, typescript)?;
    let path = modes.import_alias(current, specifier, reader, work)?;
    let path = path.as_str();
    let loader = kind.loader(modes, current);
    let imported = typescript
        .then(|| declared_file(files, modes, path, Spelling::PackageTarget, loader))
        .flatten()
        .or_else(|| {
            files.get(path).filter(|file| {
                ShippedLanguage::of(file.document.facts.language())
                    == Some(ShippedLanguage::JavaScript)
            })
        })?;
    if typescript && !stands_after_mapped_paths(files, modes, current, specifier, imported) {
        return None;
    }
    imported.document.placement.logical_identity(".")?;
    Some(imported)
}

/// The first served file selected by paths or baseUrl, before manifest lookup. Every missing
/// candidate is read through `ExportFiles` so creation or removal invalidates its users.
pub(super) fn mapped_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    specifier: &str,
) -> Option<&'index File<'source>> {
    if super::external::is_node_module(specifier)
        || crate::analyzer::module::typescript::relative_specifier(specifier)
    {
        return None;
    }
    super::replay::mapped_file(files, from.document.path.as_str(), specifier, || {
        probe_mapping(files, modes, from, specifier)
    })
}

fn probe_mapping<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    specifier: &str,
) -> Option<&'index File<'source>> {
    #[cfg(test)]
    MAPPING_READS.set(MAPPING_READS.get() + 1);
    let mapped = modes.mapped(from.document.path.as_str(), specifier);
    if !mapped.javascript
        && !ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript)
    {
        return None;
    }
    if !mapped.selectable {
        return None;
    }
    if modes.takes_typed_folders_first(from.document.path.as_str()) {
        let typed = mapped
            .paths
            .iter()
            .zip(&mapped.written_extensions)
            .find_map(|(path, written_extension)| {
                written_extension
                    .then(|| files.get(path))
                    .flatten()
                    .or_else(|| {
                        declared_file(files, modes, path, Spelling::Relative, Loader::CommonJs)
                    })
            });
        if typed.is_some() {
            return typed;
        }
    }
    mapped
        .paths
        .iter()
        .zip(&mapped.written_extensions)
        .find_map(|(path, written_extension)| {
            written_extension
                .then(|| files.get(path))
                .flatten()
                .or_else(|| declared_file(files, modes, path, Spelling::Relative, Loader::CommonJs))
                .or_else(|| module_file(files, modes, path, false))
        })
}

/// Unread configurations keep the captured package decision.
fn stands_after_mapped_paths<'source>(
    files: &dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &str,
    specifier: &str,
    imported: &File<'source>,
) -> bool {
    let mapped = modes.mapped(from, specifier);
    if mapped.selectable {
        return true;
    }
    let first = mapped.paths.iter().find_map(|path| {
        declared_file(files, modes, path, Spelling::Relative, Loader::CommonJs)
            .or_else(|| files.get(path))
    });
    first.map_or(!mapped.is_exact, |first| {
        first.document.path == imported.document.path
    })
}

/// The file `from` loads for a path without a manifest's `exports`.
fn path_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    path: &str,
    loader: Loader,
    work: &mut Work,
) -> Option<&'index File<'source>> {
    let from_path = from.document.path.as_str();
    // TypeScript applies Node ESM file lookup to JavaScript only under node16 or
    // nodenext. Bundler and node10 projects keep extension and folder probing.
    if (ShippedLanguage::of(from.document.facts.language()) == Some(ShippedLanguage::JavaScript))
        && loader == Loader::Module
    {
        return javascript_esm_extension(path)
            .then(|| files.get(path))
            .flatten();
    }
    if is_declaration_file(from_path)
        || (loader == Loader::Module
            && ShippedLanguage::of(from.document.facts.language())
                .is_some_and(ShippedLanguage::is_typescript))
    {
        return declared_file(files, modes, path, Spelling::Relative, loader).or_else(|| {
            (loader == Loader::Module && module_extension(path))
                .then(|| files.get(path))
                .flatten()
        });
    }
    let commonjs = modes
        .folder(path.strip_suffix('/').unwrap_or(path))
        .is_some_and(|folder| {
            (folder.observes_explicit_main
                || (folder.observed_entry.is_some()
                    && (path.ends_with('/') || folder.earlier_file == Some(false))))
                && !from.facts.has_javascript_module_syntax()
                && modes.mode(from_path, work) == ModuleMode::CommonJs
        });

    if ShippedLanguage::of(from.document.facts.language())
        .is_some_and(ShippedLanguage::is_typescript)
        && let Some(typed) = typed_module(files, modes, from, path)
    {
        return Some(typed);
    }
    module_file_with_runtime_observations(files, modes, path, false, commonjs)
}

/// The source or declaration file TypeScript takes for a path written in `from` before the
/// JavaScript file of that name: beside the file, or as the index of a folder whose manifest
/// names no entry.
pub(super) fn typed_module<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    path: &str,
) -> Option<&'index File<'source>> {
    let folder = path.strip_suffix('/').unwrap_or(path);
    if folder == path {
        if let Some(exact) = typed_file(files, path) {
            return Some(exact);
        }
        let (stem, sources, declarations) =
            declared_extensions(path, Spelling::Relative).unwrap_or((path, SOURCES, DECLARATIONS));
        let beside = first_declared(files, &[stem.to_owned()], sources, declarations);
        let has_file =
            |extensions| !matches!(one_file(files, stem, extensions), Candidate::Missing);
        if beside.is_some() || has_file(sources) {
            return beside;
        }
        // Any other file of the name stands before a folder of it, except where TypeScript
        // looks for types alone first.
        if (files.get(path).is_some() || has_file(MODULES))
            && !modes.takes_typed_folders_first(from.document.path.as_str())
        {
            return None;
        }
    }
    let names_entry = modes.folder(folder).is_some_and(|manifest| {
        !manifest.known || manifest.types.is_some() || manifest.main.is_some()
    });
    if names_entry {
        return None;
    }
    first_declared(
        files,
        &[folder_path(folder, "index")?],
        SOURCES,
        DECLARATIONS,
    )
}

/// The ES module a package specifier names, by the manifests of the project: the package of
/// `from` itself, or a workspace package it depends on.
pub(super) fn package_module_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    specifier: &str,
    kind: ImportKind,
    work: &mut Work,
) -> Option<&'index File<'source>> {
    if specifier.starts_with(['.', '/', '#']) {
        return None;
    }
    if let Some(mapped) = mapped_file(files, modes, from, specifier) {
        return Some(mapped);
    }
    let current = from.document.path.as_str();
    let typescript = kind == ImportKind::Type
        || ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript);
    let reader = kind.reader(modes, current, typescript)?;
    let place = modes.package_place(from, specifier, reader, work)?;
    if !typescript && kind.is_refused(modes, current, work) {
        return None;
    }
    let imported = placed_file(files, modes, from, kind, &place, work)?;
    if let PackagePlace::Exported {
        unread: Some(unread),
        ..
    } = &place
        && placed_file(files, modes, from, kind, unread, work)
            .is_some_and(|other| other.document.path != imported.document.path)
    {
        return None;
    }
    if typescript && !stands_after_mapped_paths(files, modes, current, specifier, imported) {
        return None;
    }
    let path = imported.document.path.as_str();
    let actual = modes.mode(path, work);
    if (!typescript && is_declaration_file(path))
        || (!typescript && kind == ImportKind::Require && actual != ModuleMode::CommonJs)
        || (kind != ImportKind::Require
            && !matches!(actual, ModuleMode::Esm | ModuleMode::CommonJs))
    {
        return None;
    }
    imported.document.placement.logical_identity(".")?;
    Some(imported)
}

/// The file `from` loads at the place of a package.
fn placed_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    from: &File<'source>,
    kind: ImportKind,
    place: &PackagePlace<'_>,
    work: &mut Work,
) -> Option<&'index File<'source>> {
    let current = from.document.path.as_str();
    let typescript = kind == ImportKind::Type
        || ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript);
    match place {
        PackagePlace::Redirected { paths } => paths.iter().find_map(|path| {
            files
                .get(path)
                .filter(|_| module_extension(path))
                .or_else(|| declared_file(files, modes, path, Spelling::Relative, Loader::CommonJs))
        }),
        PackagePlace::Exported { path, .. } => {
            let path = path.as_str();
            // A target names its file exactly, and TypeScript loads the types beside a runtime
            // file before the file itself.
            typescript
                .then(|| {
                    declared_file(
                        files,
                        modes,
                        path,
                        Spelling::PackageTarget,
                        kind.loader(modes, current),
                    )
                })
                .flatten()
                .or_else(|| files.get(path))
        }
        PackagePlace::Folder { directory, entry } if typescript => {
            let loader = if entry.is_module {
                kind.loader(modes, current)
            } else {
                Loader::CommonJs
            };
            declared_entry(files, directory, entry, loader)
        }
        PackagePlace::Folder { directory, entry } => runtime_entry(files, directory, entry),
        PackagePlace::Below { path, .. } => {
            path_file(files, modes, from, path, kind.loader(modes, current), work)
        }
    }
}

/// The file TypeScript loads for a package without `exports`, in the order of its
/// `loadNodeModuleFromDirectoryWorker`: the file the manifest names, then the index, and
/// JavaScript after both. A missing named file leaves the index lookup in place.
fn declared_entry<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    directory: &str,
    entry: &PackageEntry,
    loader: Loader,
) -> Option<&'index File<'source>> {
    let named = match entry.types.as_ref().or(entry.main.as_ref()) {
        Some(written) => Some(folder_path(directory, written)?).filter(|path| path != directory),
        None => None,
    };
    if let Some(named) = &named
        && let Some(file) = package_file_candidates(named, false, loader)
            .iter()
            .find_map(|candidate| typed_file(files, candidate))
    {
        return Some(file);
    }
    let runtime = runtime_entry(files, directory, entry);
    let index = folder_path(directory, "index")?;
    [SOURCES, DECLARATIONS]
        .into_iter()
        .flatten()
        .find_map(|extension| typed_file(files, &format!("{index}{}", extension.as_str())))
        .or(runtime)
        // TypeScript tries a JavaScript index when the package's named
        // main and both source and declaration indexes are missing.
        .or_else(|| files.get(&format!("{index}{}", EcmaScriptExtension::Js.as_str())))
}

/// The source Node loads for a package without `exports`: the file `main` names, or the index
/// of the package without one.
fn runtime_entry<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    directory: &str,
    entry: &PackageEntry,
) -> Option<&'index File<'source>> {
    let source = |path: &str| {
        files
            .get(path)
            .filter(|file| javascript_or_typescript(file.document.facts.language()))
    };
    let js = EcmaScriptExtension::Js.as_str();
    let main = match &entry.main {
        Some(main) => Some(folder_path(directory, main)?).filter(|path| path != directory),
        None => None,
    };
    match main {
        Some(main) => source(&main)
            .or_else(|| source(&format!("{main}{js}")))
            .or_else(|| source(&format!("{main}/index{js}"))),
        None => source(&format!("{}{js}", folder_path(directory, "index")?)),
    }
}

/// Whether the file declares types alone.
pub(crate) fn is_declaration_file(path: &str) -> bool {
    [
        EcmaScriptExtension::Dts,
        EcmaScriptExtension::Dmts,
        EcmaScriptExtension::Dcts,
    ]
    .iter()
    .any(|extension| path.ends_with(extension.as_str()))
}

/// The file a declaration specifier names. Prefer the exact TypeScript source, the source
/// substituted for a runtime spelling, or the corresponding shipped declaration. Two of one
/// rank name none. A folder names its manifest's types or `main` entry, else its index, and
/// stands behind a file of its name.
pub(super) fn declared_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    path: &str,
    spelling: Spelling,
    loader: Loader,
) -> Option<&'index File<'source>> {
    let directory = path.strip_suffix('/');
    let mut stems = Vec::new();
    if directory.is_none() {
        if let Some(file) = typed_file(files, path) {
            return Some(file);
        }
        if let Some((stem, sources, declarations)) = declared_extensions(path, spelling) {
            return first_declared(files, &[stem.to_owned()], sources, declarations);
        }
        if written_typescript(path) {
            return None;
        }
        stems.push(path.to_owned());
    }
    if loader == Loader::Module {
        return None;
    }
    let folder = directory.unwrap_or(path);
    let manifest = modes.folder(folder);
    if manifest.is_some_and(|manifest| !manifest.known) {
        return None;
    }
    // TypeScript's `loadNodeModuleFromDirectoryWorker` reads `typings`, `types`, then `main`.
    let written = manifest.and_then(|manifest| manifest.types.as_ref().or(manifest.main.as_ref()));
    if let Some(written) = written
        && stems.iter().all(|stem| {
            first_declared(files, std::slice::from_ref(stem), SOURCES, DECLARATIONS).is_none()
        })
        && let Some(file) = folder_path(folder, written).and_then(|written| {
            package_file_candidates(&written, false, loader)
                .into_iter()
                .find_map(|candidate| typed_file(files, &candidate))
        })
    {
        return Some(file);
    }
    stems.push(folder_path(folder, "index")?);
    first_declared(files, &stems, SOURCES, DECLARATIONS)
}

/// TypeScript `tryAddingExtensions`, TypeScript flag, for a JS/TS or extensionless spelling.
const SOURCES: &[EcmaScriptExtension] = &[EcmaScriptExtension::Ts, EcmaScriptExtension::Tsx];
/// TypeScript `tryAddingExtensions`, TypeScript flag, for a JSX/TSX spelling.
const JSX_SOURCES: &[EcmaScriptExtension] = &[EcmaScriptExtension::Tsx, EcmaScriptExtension::Ts];
/// TypeScript `tryAddingExtensions`, Declaration flag, for a JS/TS/JSX/TSX spelling.
const DECLARATIONS: &[EcmaScriptExtension] = &[EcmaScriptExtension::Dts];

/// How a module path was written. TypeScript substitutes a written TypeScript extension only
/// for a relative specifier; a package `exports` or `imports` target names its file exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spelling {
    Relative,
    PackageTarget,
}

/// A written extension with the source and declaration extensions TypeScript tries for it.
type Substitution = (
    EcmaScriptExtension,
    &'static [EcmaScriptExtension],
    &'static [EcmaScriptExtension],
);

/// TypeScript `tryAddingExtensions` substitutions; declaration suffixes precede the source
/// suffixes they end with so matching retains the whole extension.
const TYPESCRIPT_SUBSTITUTIONS: &[Substitution] = &[
    (EcmaScriptExtension::Dts, SOURCES, DECLARATIONS),
    (EcmaScriptExtension::Ts, SOURCES, DECLARATIONS),
    (EcmaScriptExtension::Tsx, JSX_SOURCES, DECLARATIONS),
    (
        EcmaScriptExtension::Dmts,
        &[EcmaScriptExtension::Mts],
        &[EcmaScriptExtension::Dmts],
    ),
    (
        EcmaScriptExtension::Mts,
        &[EcmaScriptExtension::Mts],
        &[EcmaScriptExtension::Dmts],
    ),
    (
        EcmaScriptExtension::Dcts,
        &[EcmaScriptExtension::Cts],
        &[EcmaScriptExtension::Dcts],
    ),
    (
        EcmaScriptExtension::Cts,
        &[EcmaScriptExtension::Cts],
        &[EcmaScriptExtension::Dcts],
    ),
];

/// TypeScript `tryAddingExtensions`, TypeScript and Declaration flags, for runtime spellings.
const RUNTIME_SUBSTITUTIONS: &[Substitution] = &[
    (EcmaScriptExtension::Js, SOURCES, DECLARATIONS),
    (EcmaScriptExtension::Jsx, JSX_SOURCES, DECLARATIONS),
    (
        EcmaScriptExtension::Mjs,
        &[EcmaScriptExtension::Mts],
        &[EcmaScriptExtension::Dmts],
    ),
    (
        EcmaScriptExtension::Cjs,
        &[EcmaScriptExtension::Cts],
        &[EcmaScriptExtension::Dcts],
    ),
];

/// The stem of a written path, with the extensions of its sources and declarations. A written
/// TypeScript extension is substituted only in a relative spelling.
pub(crate) fn declared_extensions(
    path: &str,
    spelling: Spelling,
) -> Option<(
    &str,
    &'static [EcmaScriptExtension],
    &'static [EcmaScriptExtension],
)> {
    let typescript = match spelling {
        Spelling::Relative => TYPESCRIPT_SUBSTITUTIONS,
        Spelling::PackageTarget => &[],
    };
    typescript
        .iter()
        .chain(RUNTIME_SUBSTITUTIONS)
        .find_map(|(written, sources, declarations)| {
            Some((
                path.strip_suffix(written.as_str())?,
                *sources,
                *declarations,
            ))
        })
}

/// Whether the path ends with an extension TypeScript loads as written.
pub(crate) fn written_typescript(path: &str) -> bool {
    TYPESCRIPT_SUBSTITUTIONS
        .iter()
        .any(|(written, _, _)| path.ends_with(written.as_str()))
}

fn typed_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    path: &str,
) -> Option<&'index File<'source>> {
    files.get(path).filter(|file| {
        ShippedLanguage::of(file.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript)
    })
}

/// The one source of the first stem that has a file, else its one declaration file.
fn first_declared<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    stems: &[String],
    sources: &[EcmaScriptExtension],
    declarations: &[EcmaScriptExtension],
) -> Option<&'index File<'source>> {
    for stem in stems {
        for extensions in [sources, declarations] {
            let mut found = None;
            for extension in extensions {
                if let Some(file) = typed_file(files, &format!("{stem}{}", extension.as_str()))
                    && found.replace(file).is_some()
                {
                    return None;
                }
            }
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// Whether the written path has a supported module extension.
pub(super) fn module_extension(path: &str) -> bool {
    path.rfind('.')
        .and_then(|start| EcmaScriptExtension::parse(&path[start..]))
        .is_some_and(|extension| !matches!(extension, EcmaScriptExtension::Node))
}

/// Node ESM runtime files. Node loads JSON only with a `type: 'json'` import attribute.
/// This resolver does not record import attributes yet, so it admits JSON for every import.
pub(super) fn javascript_esm_extension(path: &str) -> bool {
    path.rfind('.')
        .and_then(|start| EcmaScriptExtension::parse(&path[start..]))
        .is_some_and(|extension| {
            matches!(
                extension,
                EcmaScriptExtension::Js
                    | EcmaScriptExtension::Mjs
                    | EcmaScriptExtension::Cjs
                    | EcmaScriptExtension::Json
            )
        })
}

pub(super) fn module_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    path: &str,
    declarations: bool,
) -> Option<&'index File<'source>> {
    module_file_with_runtime_observations(files, modes, path, declarations, false)
}

pub(super) fn module_file_with_runtime_observations<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    path: &str,
    declarations: bool,
    commonjs: bool,
) -> Option<&'index File<'source>> {
    if path.ends_with('/') {
        let found = match folder_file(files, modes, path, commonjs) {
            Candidate::File(file) => Some(file),
            Candidate::Open => return None,
            Candidate::Missing => None,
        };
        return found.or_else(|| {
            declarations
                .then(|| {
                    files.get(format!("{path}index{}", EcmaScriptExtension::Dts.as_str()).as_str())
                })
                .flatten()
        });
    }
    if let Some(file) = files
        .get(path)
        .filter(|file| javascript_or_typescript(file.document.facts.language()))
    {
        return Some(file);
    }
    let stem = path
        .strip_suffix(EcmaScriptExtension::Js.as_str())
        .unwrap_or(path);
    if let Some(stem) = path.strip_suffix(EcmaScriptExtension::Mjs.as_str()) {
        return files.get(format!("{stem}{}", EcmaScriptExtension::Mts.as_str()).as_str());
    }
    if let Some(stem) = path.strip_suffix(EcmaScriptExtension::Cjs.as_str()) {
        return files.get(format!("{stem}{}", EcmaScriptExtension::Cts.as_str()).as_str());
    }
    let direct = one_file(files, stem, MODULES);
    let candidate = match direct {
        // Node and TypeScript load the file before the folder of that name. Where TypeScript
        // takes `x/index.ts` before `x.js`, `typed_module` has found it already.
        Candidate::File(_) => direct,
        Candidate::Open => return None,
        // `./x.js` never names a folder by its manifest.
        Candidate::Missing if stem != path => folder_index(files, stem),
        Candidate::Missing => folder_file(files, modes, stem, commonjs),
    };
    let found = match candidate {
        Candidate::File(file) => Some(file),
        Candidate::Open => return None,
        Candidate::Missing => None,
    };
    if found.is_some() || !declarations || std::path::Path::new(path).extension().is_some() {
        return found;
    }
    let declaration =
        |stem: &str| files.get(format!("{stem}{}", EcmaScriptExtension::Dts.as_str()).as_str());
    declaration(path).or_else(|| declaration(&format!("{path}/index")))
}

/// TypeScript `tryAddingExtensions` with TypeScript | JavaScript flags and no extension.
const MODULES: &[EcmaScriptExtension] = &[
    EcmaScriptExtension::Ts,
    EcmaScriptExtension::Tsx,
    EcmaScriptExtension::Js,
    EcmaScriptExtension::Jsx,
];
/// TypeScript `loadModuleFromFile` uses the same extensionless order for an index.
const INDEXES: &[EcmaScriptExtension] = MODULES;
/// Node `Module._findPath` / `tryExtensions`: the source before JSON and native candidates.
const COMMONJS_SOURCES: &[EcmaScriptExtension] = &[EcmaScriptExtension::Js];

/// What the files of the analysis hold for a path.
enum Candidate<'index, 'source> {
    File(&'index File<'source>),
    /// Several files, or one that is not read here.
    Open,
    Missing,
}

/// The one file of a stem.
fn one_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    stem: &str,
    extensions: &[EcmaScriptExtension],
) -> Candidate<'index, 'source> {
    let mut found = Candidate::Missing;
    for extension in extensions {
        if let Some(file) = files.get(format!("{stem}{}", extension.as_str()).as_str()) {
            if matches!(found, Candidate::File(_)) {
                return Candidate::Open;
            }
            found = Candidate::File(file);
        }
    }
    found
}

fn folder_index<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    directory: &str,
) -> Candidate<'index, 'source> {
    folder_path(directory, "index")
        .map_or(Candidate::Missing, |stem| one_file(files, &stem, INDEXES))
}

/// The file Node loads for a folder: what `main` of its manifest names, as a file or as a
/// folder with an index, else the folder's index.
fn folder_file<'index, 'source>(
    files: &'index dyn ExportFiles<'source>,
    modes: &PackageModes<'source>,
    specifier: &str,
    commonjs: bool,
) -> Candidate<'index, 'source> {
    let directory = specifier.strip_suffix('/').unwrap_or(specifier);
    let index = |directory: &str| folder_index(files, directory);
    let Some(manifest) = modes.folder(directory) else {
        return index(directory);
    };
    if !manifest.known {
        return Candidate::Open;
    }
    let Some(main) = &manifest.main else {
        return index(directory);
    };
    let Some(path) = folder_path(directory, main) else {
        return Candidate::Open;
    };
    let observed = || {
        if !commonjs || !(specifier.ends_with('/') || manifest.earlier_file == Some(false)) {
            return None;
        }
        files.get(manifest.observed_entry.as_ref()?.as_str())
    };
    if commonjs && manifest.observes_explicit_main {
        let entry = if !specifier.ends_with('/') && manifest.earlier_file.is_none() {
            // A bounded observation can leave earlier paths unknown. Keep the already
            // selected written source, while requiring complete observations for any fallback.
            files.get(path.as_str())
        } else {
            observed()
        };
        return entry
            .filter(|file| {
                ShippedLanguage::of(file.document.facts.language())
                    == Some(ShippedLanguage::JavaScript)
            })
            .map_or(Candidate::Open, Candidate::File);
    }
    if let Some(file) = files.get(path.as_str()) {
        return Candidate::File(file);
    }
    let extension = std::path::Path::new(&path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|extension| {
            EcmaScriptExtension::parse(&path[path.len() - extension.len() - 1..])
        });
    match extension {
        // A data or native file is no source of the analysis, and Node loads it when it exists.
        Some(EcmaScriptExtension::Json | EcmaScriptExtension::Node | EcmaScriptExtension::Wasm) => {
            return Candidate::Open;
        }
        // Node reads no TypeScript source for a file the package does not ship.
        Some(EcmaScriptExtension::Js | EcmaScriptExtension::Cjs | EcmaScriptExtension::Mjs) => {}
        _ => {
            if let found @ Candidate::File(_) = one_file(files, &path, COMMONJS_SOURCES) {
                return found;
            }
        }
    }
    match index(&path) {
        // Node tries a data or native file of this name before the folder's index, and the
        // selected files of a package name none.
        Candidate::Missing
            if !matches!(
                extension,
                Some(EcmaScriptExtension::Js | EcmaScriptExtension::Cjs | EcmaScriptExtension::Mjs)
            ) =>
        {
            observed().map_or(Candidate::Open, Candidate::File)
        }
        Candidate::Missing => index(directory),
        found => found,
    }
}

enum Export<'source> {
    Local {
        name: &'source str,
        position: u64,
    },
    Declaration(rift_syntax::ByteRange),
    Reexport {
        module: &'source str,
        name: &'source str,
    },
    Module {
        module: &'source str,
    },
}

/// A file's export bindings, read once: a lookup charges only the bindings that can answer.
pub(super) struct ExportBindings<'source> {
    named: BTreeMap<&'source str, Vec<&'source SyntaxExportBinding>>,
    literals: BTreeMap<String, Vec<&'source SyntaxExportBinding>>,
    defaults: Vec<&'source rift_syntax::SyntaxExportBinding>,
    stars: Vec<&'source rift_syntax::SyntaxExportBinding>,
}

impl<'source> ExportBindings<'source> {
    fn read(
        file: &File<'source>,
        bindings: &'source [rift_syntax::SyntaxExportBinding],
        work: &mut Work,
    ) -> Self {
        let mut read = Self {
            named: BTreeMap::new(),
            literals: BTreeMap::new(),
            defaults: Vec::new(),
            stars: Vec::new(),
        };
        for binding in bindings {
            work.charge();
            match binding.kind {
                SyntaxExportKind::All => read.stars.push(binding),
                SyntaxExportKind::Default => read.defaults.push(binding),
                SyntaxExportKind::Named | SyntaxExportKind::Namespace => {
                    if let Some(name) = binding.exported.and_then(|range| file.text(range)) {
                        read.named.entry(name).or_default().push(binding);
                        if let Some(value) = literal_binding_name(file, binding, name) {
                            read.literals.entry(value).or_default().push(binding);
                        }
                    }
                }
            }
        }
        read
    }

    /// The bindings that can answer for `name`, then `stars`.
    fn candidates<'read>(
        &'read self,
        name: Option<&ExportName<'_>>,
        default: bool,
        stars: &'read [&'source SyntaxExportBinding],
    ) -> impl Iterator<Item = &'source SyntaxExportBinding> {
        let written = name
            .and_then(ExportName::written)
            .and_then(|name| self.named.get(name));
        let literal = name
            .and_then(ExportName::value)
            .and_then(|name| self.literals.get(name));
        written
            .into_iter()
            .flatten()
            .chain(literal.into_iter().flatten())
            .chain(self.defaults.iter().filter(move |_| default))
            .chain(stars)
            .copied()
    }
}

/// A whole-module export: `export * from`, `module.exports = require(..)` or a copy of
/// another module's exports onto `exports`.
struct ExportStar<'source> {
    module: &'source str,
    replaces_module: bool,
    /// Whether no other write of the file can give the module another value.
    settled: bool,
    /// Whether a condition selects between this module and another.
    conditional: bool,
}

/// What the writes of `module.exports` leave the module with.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ModuleValue {
    /// The value the module starts with.
    #[default]
    Unwritten,
    /// What a forward requires.
    Forward,
    /// A value the file writes itself, after every forward.
    Replaced,
    /// The value depends on a condition, a call or a computed key.
    Unsettled,
}

/// A required module by the contents of its specifier, and the one export taken from it.
type Required<'source> = (&'source str, Option<&'source str>);

/// The writes of `module.exports` in one file and what they leave the module with.
#[derive(Default)]
pub(super) struct ModuleValues<'source> {
    /// Start offsets of the written targets, in source order.
    writes: Vec<u64>,
    value: ModuleValue,
    /// What the deciding forward selects between.
    modules: Vec<Required<'source>>,
}

impl ModuleValues<'_> {
    /// The value of the module for an export binding that writes it, and the value before
    /// every write for any other binding.
    fn forwarded(&self, binding: rift_syntax::ByteRange) -> ModuleValue {
        let first = self.writes.partition_point(|start| *start < binding.start);
        if self
            .writes
            .get(first)
            .is_some_and(|start| binding.contains(*start))
        {
            self.value
        } else {
            ModuleValue::Unwritten
        }
    }
}

type ExportCandidates<'source> = (Option<Export<'source>>, Vec<ExportStar<'source>>);

impl<'source> Export<'source> {
    fn merge(self, incoming: Self, file: &File<'source>) -> Option<Self> {
        if self.key(file)? == incoming.key(file)? {
            return Some(incoming);
        }
        let (Self::Declaration(previous), Self::Declaration(next)) = (&self, &incoming) else {
            return None;
        };
        let previous = file.target_at(*previous)?.symbol;
        let next = file.target_at(*next)?.symbol;
        if previous.qualified_name != next.qualified_name
            || [previous, next].iter().any(|symbol| {
                symbol.kind != EcmaScriptSymbolKind::Function.as_str()
                    || symbol.syntax_element_kind
                        == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
            })
            || (previous.body_range.is_some() && next.body_range.is_some())
        {
            return None;
        }
        // Retain the implementation so any later second body remains ambiguous.
        Some(if previous.body_range.is_some() {
            self
        } else {
            incoming
        })
    }

    fn key(
        &self,
        file: &File<'source>,
    ) -> Option<(
        Option<&'source str>,
        &'source str,
        Option<rift_syntax::ByteRange>,
    )> {
        match self {
            Self::Local { name, .. } => Some((None, name, None)),
            Self::Declaration(range) => Some((
                None,
                file.target_at(*range)?.symbol.qualified_name.as_str(),
                Some(*range),
            )),
            Self::Reexport { module, name } => Some((Some(module), name, None)),
            Self::Module { module } => Some((Some(module), "*", None)),
        }
    }
}

impl<'source> File<'source> {
    /// Reads two declarations exported directly under one checked TypeScript name.
    pub(super) fn typescript_direct_namespace_export_pair(
        &self,
        name: &str,
    ) -> Option<[Target<'source>; 2]> {
        let path = self.document.path.as_str();
        record_slot(path, ExportSlot::Named(name), ModuleMode::Esm);
        if !ShippedLanguage::of(self.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript)
            || !self.document.facts.declaration_syntax_complete()
        {
            return None;
        }
        let [left, right] = self.exports.as_ref()?.named.get(name)?.as_slice() else {
            return None;
        };
        let declaration = |written: &rift_syntax::SyntaxExportBinding| {
            let local = written.local?;
            if written.exported != Some(local)
                || written.source.is_some()
                || written.container.is_some()
                || !matches_export_form(self.text(written.range)?, ModuleMode::Esm)
                || self.blocked(local.start)
            {
                return None;
            }
            self.target_at(local)
                .filter(|target| target.symbol.container.is_none())
        };
        Some([declaration(left)?, declaration(right)?])
    }

    pub(super) fn index_javascript_members(&mut self, work: &mut Work) -> Option<()> {
        self.exports = self
            .document
            .facts
            .export_bindings()
            .map(|bindings| ExportBindings::read(self, bindings, work));
        if self.facts.members().is_empty() {
            return Some(());
        }
        let mut declared = None;
        self.index_member_ranges(work);
        let mut repeated = BTreeMap::new();
        for &range in self.facts.assignments() {
            work.charge();
            let member = self.members.get(&range).copied().flatten();
            let written = member
                .and_then(|member| member.member)
                .and_then(|key| self.text(key));
            let key = written.and_then(rift_syntax::ecmascript_property_name);
            if self.text(range)?.contains('\\')
                && !member.is_some_and(|member| {
                    key.is_some()
                        && written.is_some_and(|name| name.starts_with(['\'', '"']))
                        && self
                            .text(member.receiver)
                            .is_some_and(|text| !text.contains('\\'))
                })
            {
                self.unknown_member_writes.insert(None);
            }
            let Some(member) = member else {
                continue;
            };
            let mut member = *member;
            while let Some(value) = self
                .javascript_values()
                .get(&member.receiver)
                .filter(|value| {
                    matches!(
                        value.kind,
                        rift_syntax::StaticValueKind::Parenthesized
                            | rift_syntax::StaticValueKind::NonNull
                    )
                })
            {
                work.charge();
                member.receiver = value.value;
            }
            if let Some(key) = &key {
                let receiver = self.text(member.receiver)?;
                self.assignments.members.insert((receiver, key.clone()));
            }
            let member = &member;
            self.index_javascript_object_write(member, key.clone(), work);
            self.index_exported_object_write(member, key, &mut declared, work);
            let Some((receiver, slot)) = self.javascript_export_slot(member) else {
                if self.commonjs_object_alias(member.receiver, work) {
                    let slot = member
                        .member
                        .and_then(|key| self.text(key))
                        .map_or(ExportSlot::Unknown, ExportSlot::Named);
                    self.record_export_write(slot, range.start, &mut repeated);
                }
                continue;
            };
            if matches!(
                self.binding(self.text(receiver)?, receiver.start, |_| true, work),
                super::Binding::Missing
            ) {
                if receiver == member.receiver
                    && self.text(receiver) == Some(EcmaScriptWellKnownName::Module.as_str())
                    && self
                        .written_key(member)
                        .and_then(literal_contents)
                        .is_none_or(|key| key == EcmaScriptWellKnownName::Exports.as_str())
                {
                    self.module_value.writes.push(range.start);
                }
                // A key bound to a symbol value names no export (D41); the exports that
                // supply the key decide it.
                if slot == ExportSlot::Unknown
                    && let Some(key) = self.javascript_export_key(member)
                {
                    self.export_keys.push((key, member.range.start));
                    continue;
                }
                self.record_export_write(slot, range.start, &mut repeated);
            }
        }
        self.index_commonjs_object_writes(&mut repeated, work);
        self.index_commonjs_class_initializations(&repeated);
        self.module_value.writes.sort_unstable();
        let (value, modules) = self.module_value(work);
        self.module_value.value = value;
        self.module_value.modules = modules;
        Some(())
    }

    fn index_member_ranges(&mut self, work: &mut Work) {
        for member in self.facts.members() {
            work.charge();
            self.members
                .entry(member.range)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(member));
        }
    }

    fn index_commonjs_object_writes(
        &mut self,
        repeated: &mut BTreeMap<&'source str, [u64; 2]>,
        work: &mut Work,
    ) {
        for &(call, receiver, key) in self.facts.object_writes() {
            work.charge();
            if !matches!(
                self.binding(
                    EcmaScriptWellKnownName::Object.as_str(),
                    call.start,
                    |_| true,
                    work
                ),
                super::Binding::Missing
            ) || !(self.commonjs_object(receiver, work)
                || self.commonjs_object_alias(receiver, work))
            {
                continue;
            }
            let slot = key
                .and_then(|key| self.text(key))
                .map_or(ExportSlot::Unknown, ExportSlot::Named);
            // A checked defineProperty binding owns the write at its own call.
            self.record_export_write(slot, call.start, repeated);
        }
    }

    fn commonjs_object(&self, receiver: ByteRange, work: &mut Work) -> bool {
        let name = match self.text(receiver).and_then(EcmaScriptWellKnownName::parse) {
            Some(EcmaScriptWellKnownName::Exports) => EcmaScriptWellKnownName::Exports,
            Some(EcmaScriptWellKnownName::ModuleExports) => EcmaScriptWellKnownName::Module,
            _ => return false,
        };
        matches!(
            self.binding(name.as_str(), receiver.start, |_| true, work),
            super::Binding::Missing
        )
    }

    fn commonjs_object_alias(&self, mut receiver: ByteRange, work: &mut Work) -> bool {
        // An initializer must precede the read that uses it. Following earlier
        // reads also fixes the value of b = a before a later reassignment of a.
        while let Some(name) = self.text(receiver) {
            work.charge();
            let super::Binding::Found(binding) = self.binding(name, receiver.start, |_| true, work)
            else {
                break;
            };
            let Some(value) = self
                .target_at(binding.name)
                .and_then(super::Index::javascript_alias_initializer)
            else {
                break;
            };
            if value.end > receiver.start || binding.available_from > receiver.start {
                break;
            }
            if let Some(writes) = self.assignments.name_writes.get(name) {
                for &position in writes {
                    work.charge();
                    if position >= binding.available_from
                        && position < receiver.start
                        && matches!(self.binding(name,position, |_| true,work),super::Binding::Found(target) if target.name == binding.name)
                    {
                        return false;
                    }
                }
            }
            if self.commonjs_object(value, work) {
                return true;
            }
            receiver = value;
        }
        false
    }

    /// Retains exactly two named writes for checking an initial placeholder.
    fn record_export_write(
        &mut self,
        slot: ExportSlot<'source>,
        position: u64,
        repeated: &mut BTreeMap<&'source str, [u64; 2]>,
    ) {
        use std::collections::btree_map::Entry;
        match self.export_writes.entry(slot) {
            Entry::Vacant(entry) => {
                entry.insert(Some(position));
            }
            Entry::Occupied(mut entry) if *entry.get() != Some(position) => {
                let previous = entry.insert(None);
                if let ExportSlot::Named(name) = slot {
                    if let Some(first) = previous {
                        repeated.insert(name, [first, position]);
                    } else {
                        repeated.remove(name);
                    }
                }
            }
            Entry::Occupied(_) => {}
        }
    }

    /// Checks exact original bytes without changing the ordinary export stability rules.
    fn index_commonjs_class_initializations(
        &mut self,
        repeated: &BTreeMap<&'source str, [u64; 2]>,
    ) {
        let facts = self.document.facts;
        let Some(exports) = self.exports.as_ref() else {
            return;
        };
        if repeated.is_empty()
            || ShippedLanguage::of(facts.language()) != Some(ShippedLanguage::JavaScript)
            || !facts.declaration_syntax_complete()
            || facts.left_out_declaration_count() != 0
            || self.facts.has_javascript_module_syntax()
            || !exports.defaults.is_empty()
            || !exports.stars.is_empty()
            || !self.export_keys.is_empty()
            || self.unknown_member_writes.contains(&None)
            || self.export_writes.contains_key(&ExportSlot::Default)
            || self.export_writes.contains_key(&ExportSlot::Unknown)
        {
            return;
        }
        let candidates = repeated
            .iter()
            .filter_map(|(&name, &[first, last])| {
                let [binding] = exports.named.get(name)?.as_slice() else {
                    return None;
                };
                if binding.range.start != last
                    || binding.local.is_none()
                    || binding.source.is_some()
                    || binding.container.is_some()
                    || binding.type_only
                    || binding.kind != SyntaxExportKind::Named
                {
                    return None;
                }
                let mut earlier = self
                    .members
                    .range(
                        ByteRange {
                            start: first,
                            end: first,
                        }..,
                    )
                    .take_while(|(range, _)| range.start == first);
                let (&write, member) = earlier.next()?;
                (member.is_some() && earlier.next().is_none())
                    .then_some((binding.range, (write, name, *binding)))
            })
            .collect::<BTreeMap<_, _>>();
        let ranges = candidates
            .iter()
            .map(|(&later, &(earlier, _, _))| (later, earlier))
            .collect();
        let established = JavaScriptSyntaxProvider::commonjs_class_export_initializations(
            self.document.source,
            facts.syntax_limits().unwrap_or_default(),
            &ranges,
        );
        self.commonjs_class_initializations = candidates
            .into_iter()
            .filter_map(|(later, (_, name, binding))| {
                established.contains(&later).then_some((name, binding))
            })
            .collect();
    }

    /// The name of a module-scope function a declaration file writes by signatures alone.
    pub(super) fn declared_signature(&self, name: &str) -> Option<rift_syntax::ByteRange> {
        let mut declarations = self.named(name);
        (is_declaration_file(self.document.path.as_str())
            && declarations.clone().all(|symbol| {
                symbol.syntax_element_kind == Some(EcmaScriptNodeKind::FunctionSignature.as_str())
            }))
        .then(|| declarations.next()?.name_range)?
    }

    /// The module a binding of the module value requires.
    fn required_module(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
    ) -> Option<Required<'source>> {
        let module = literal_contents(self.text(binding.source?)?)?;
        match binding.kind {
            SyntaxExportKind::All => Some((module, None)),
            SyntaxExportKind::Default => Some((module, Some(self.text(binding.local?)?))),
            SyntaxExportKind::Named | SyntaxExportKind::Namespace => None,
        }
    }

    /// What the writes of `module.exports` leave the module with, or `None` once the work
    /// bound is spent. The last write that always runs decides, unless a later one that can run
    /// or not gives another value. A forward of the same module gives the same value.
    fn module_value(&self, work: &mut Work) -> (ModuleValue, Vec<Required<'source>>) {
        let writes = &self.module_value.writes;
        if writes.is_empty() {
            return (ModuleValue::Unwritten, Vec::new());
        }
        let mut forwards = BTreeMap::<rift_syntax::ByteRange, Vec<Required<'source>>>::new();
        for binding in self.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            if binding.container.is_none()
                && let Some(module) = self.required_module(binding)
            {
                forwards.entry(binding.range).or_default().push(module);
            }
        }
        let forward = |start: u64| {
            let after = rift_syntax::ByteRange {
                start: start.saturating_add(1),
                end: 0,
            };
            forwards
                .range(..after)
                .next_back()
                .filter(|(range, _)| range.contains(start))
                .map(|(_, modules)| modules)
        };
        // The end of the source a `return` can skip, for each place where more of it starts.
        let mut skipped = self.facts.skippable().to_vec();
        skipped.sort_unstable();
        let mut end = 0;
        for range in &mut skipped {
            end = range.end.max(end);
            range.end = end;
        }
        let skippable = |write: &rift_syntax::ByteRange| {
            let after = skipped.partition_point(|range| range.start <= write.start);
            skipped[..after]
                .last()
                .is_some_and(|range| write.start < range.end)
        };
        let runs = self
            .facts
            .commonjs_writes()
            .iter()
            .map(|(write, always)| (write.start, (write.end, *always && !skippable(write))))
            .collect::<BTreeMap<_, _>>();
        // A write runs once its value is read, so the one that ends last runs last.
        let last = writes
            .iter()
            .filter_map(|start| {
                let (end, always) = *runs.get(start)?;
                always.then_some((end, *start))
            })
            .max();
        let Some((last_end, last)) = last else {
            return (ModuleValue::Unsettled, Vec::new());
        };
        let last = forward(last);
        // A write in a function called later, or under a condition after the last one.
        let replaced = writes
            .iter()
            .filter(|start| runs.get(start).is_none_or(|(end, _)| *end > last_end))
            .map(|start| forward(*start))
            .any(|value| value.is_none() || value != last);
        match last {
            _ if replaced => (ModuleValue::Unsettled, Vec::new()),
            Some(modules) => (ModuleValue::Forward, modules.clone()),
            None => (ModuleValue::Replaced, Vec::new()),
        }
    }

    /// Records a write to a member of the value an export assignment declares:
    /// `module.exports.helpers.add = value`. `declared` holds the exports the file declares
    /// this way, read once.
    fn index_exported_object_write(
        &mut self,
        member: &rift_syntax::StaticMember,
        written: Option<Cow<'source, str>>,
        declared: &mut Option<BTreeMap<&'source str, Option<rift_syntax::ByteRange>>>,
        work: &mut Work,
    ) {
        let Some(name) = self.text(member.receiver).and_then(|receiver| {
            receiver
                .strip_prefix(EcmaScriptWellKnownName::ModuleExports.as_str())
                .and_then(|tail| tail.strip_prefix('.'))
                .or_else(|| {
                    receiver
                        .strip_prefix(EcmaScriptWellKnownName::Exports.as_str())
                        .and_then(|tail| tail.strip_prefix('.'))
                })
                .filter(|name| !name.contains(['.', '[', '(']))
        }) else {
            return;
        };
        let declared = match declared {
            Some(declared) => declared,
            None => declared.insert(self.declared_exports(work)),
        };
        // An export declared twice is stable for no call.
        if let Some(Some(declaration)) = declared.get(name) {
            self.member_writes
                .entry((*declaration, written))
                .and_modify(|position| *position = None)
                .or_insert(Some(member.range.start));
        }
    }

    /// Each name an export assignment declares, with its one declaration.
    fn declared_exports(
        &self,
        work: &mut Work,
    ) -> BTreeMap<&'source str, Option<rift_syntax::ByteRange>> {
        let mut declared = BTreeMap::new();
        for binding in self.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            let Some(exported) = binding
                .exported
                .filter(|&exported| binding.local == Some(exported))
            else {
                continue;
            };
            if let Some(name) = self.text(exported) {
                declared
                    .entry(name)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(exported));
            }
        }
        declared
    }

    fn javascript_export_slot(
        &self,
        member: &rift_syntax::StaticMember,
    ) -> Option<(rift_syntax::ByteRange, ExportSlot<'source>)> {
        let receiver = self.text(member.receiver)?;
        let name = member.member.and_then(|range| self.text(range));
        let slot = match receiver {
            text if EcmaScriptWellKnownName::Exports.matches(text) => {
                name.map_or(ExportSlot::Unknown, ExportSlot::Named)
            }
            text if EcmaScriptWellKnownName::Module.matches(text) => match name {
                Some(text) if EcmaScriptWellKnownName::Exports.matches(text) => ExportSlot::Default,
                None => ExportSlot::Unknown,
                _ => return None,
            },
            _ => return self.javascript_nested_export_slot(member),
        };
        Some((member.receiver, slot))
    }

    /// The source between the brackets of `receiver[key]`.
    fn written_key(&self, member: &rift_syntax::StaticMember) -> Option<&'source str> {
        if member.member.is_some() {
            return None;
        }
        self.text(rift_syntax::ByteRange {
            start: member.receiver.end,
            end: member.range.end,
        })
        .map(str::trim)
        .and_then(|key| key.strip_prefix('['))
        .and_then(|key| key.strip_suffix(']'))
        .map(str::trim)
    }

    /// The name written as the key of `exports[key]` or `module.exports[key]`.
    fn javascript_export_key(&self, member: &rift_syntax::StaticMember) -> Option<&'source str> {
        if !matches!(
            self.text(member.receiver)
                .and_then(EcmaScriptWellKnownName::parse),
            Some(EcmaScriptWellKnownName::Exports | EcmaScriptWellKnownName::ModuleExports)
        ) {
            return None;
        }
        self.written_key(member).filter(|key| {
            !key.is_empty()
                && key
                    .chars()
                    .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$'))
        })
    }

    /// Whether `target` is a `const` declaring one name with a `Symbol(..)` value.
    fn is_symbol_declaration(&self, target: Target<'source>) -> bool {
        target.symbol.kind == EcmaScriptSymbolKind::Variable.as_str()
            && self
                .text(rift_syntax::ByteRange {
                    start: 0,
                    end: target.symbol.item_range.start,
                })
                .is_some_and(|before| {
                    before
                        .trim_end()
                        .ends_with(EcmaScriptKeyword::Const.as_str())
                })
            && self.is_symbol_initializer(target)
    }

    fn is_symbol_initializer(&self, target: Target<'source>) -> bool {
        target
            .symbol
            .body_range
            .and_then(|range| self.text(range))
            .is_some_and(|value| {
                // The call is the whole value: a member of it, or an operator, gives another.
                ["Symbol(", "Symbol.for("]
                    .iter()
                    .find_map(|call| value.trim().strip_prefix(call)?.strip_suffix(')'))
                    .is_some_and(|argument| !argument.contains(['(', ')']))
            })
            && !self
                .by_name
                .contains_key(EcmaScriptWellKnownName::Symbol.as_str())
            && !self.javascript_reassigned(EcmaScriptWellKnownName::Symbol.as_str(), None)
    }

    /// Whether `property` is a `name: Symbol(..)` pair of the object literal `owner` holds
    /// and no write of this file changes it.
    fn is_symbol_property(&self, owner: Target<'source>, property: Target<'source>) -> bool {
        let Some(literal) = owner.symbol.body_range else {
            return false;
        };
        let unwritten = owner.symbol.name_range.is_some_and(|name| {
            !self.member_writes.contains_key(&(name, None))
                && !self
                    .member_writes
                    .contains_key(&(name, Some(Cow::Borrowed(property.symbol.name.as_str()))))
        });
        self.text(literal)
            .is_some_and(|value| value.starts_with('{'))
            && literal.encloses(property.symbol.item_range)
            && property.symbol.syntax_element_kind == Some(EcmaScriptNodeKind::Pair.as_str())
            && self.property_is_settled(literal, property)
            && !self.unknown_member_writes.contains(&None)
            && !self
                .unknown_member_writes
                .contains(&Some(owner.symbol.name.as_str()))
            && !self.javascript_reassigned(&owner.symbol.name, None)
            && unwritten
            && self.is_symbol_initializer(property)
    }

    /// Whether no spread and no computed key written after the property can replace it.
    fn property_is_settled(
        &self,
        literal: rift_syntax::ByteRange,
        property: Target<'source>,
    ) -> bool {
        self.text(rift_syntax::ByteRange {
            start: property.symbol.item_range.end,
            end: literal.end,
        })
        .is_some_and(|later| {
            !later.contains(EcmaScriptToken::Spread.as_str()) && !later.contains('[')
        })
    }

    /// Whether no write through `exports` can give the export `name` a second value.
    fn named_export_is_written_once(&self, name: &str) -> bool {
        self.export_keys.is_empty()
            && !self.unknown_member_writes.contains(&None)
            && !self.export_writes.contains_key(&ExportSlot::Unknown)
            && [ExportSlot::Named(name), ExportSlot::Default]
                .iter()
                .all(|slot| self.export_writes.get(slot).is_none_or(Option::is_some))
    }

    /// The pair of an exported object literal a binding names. Its use is judged with the
    /// object that holds it, never as a free-standing export.
    pub(super) fn exported_pair(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
    ) -> Option<Target<'source>> {
        if binding.kind != SyntaxExportKind::Named || binding.container.is_some() {
            return None;
        }
        self.target_at(binding.exported?).filter(|target| {
            target.symbol.syntax_element_kind == Some(EcmaScriptNodeKind::Pair.as_str())
        })
    }

    /// Whether no later property of the exported literal can replace `pair`.
    pub(super) fn exported_pair_is_settled(&self, pair: Target<'source>) -> bool {
        pair.symbol
            .name_range
            .and_then(|range| self.text(range))
            .zip(self.exports.as_ref())
            .and_then(|(name, exports)| exports.named.get(name))
            .into_iter()
            .flatten()
            .any(|binding| {
                binding.exported == pair.symbol.name_range && self.exported_pair(binding).is_some()
            })
    }

    fn javascript_nested_export_slot(
        &self,
        member: &rift_syntax::StaticMember,
    ) -> Option<(rift_syntax::ByteRange, ExportSlot<'source>)> {
        let parent = self.members.get(&member.receiver).copied().flatten()?;
        if self.text(parent.receiver)? != EcmaScriptWellKnownName::Module.as_str() {
            return None;
        }
        let name = parent.member.and_then(|range| self.text(range));
        let slot = match name {
            Some(text) if EcmaScriptWellKnownName::Exports.matches(text) => member
                .member
                .and_then(|range| self.text(range))
                .map_or(ExportSlot::Unknown, ExportSlot::Named),
            None => ExportSlot::Unknown,
            _ => return None,
        };
        Some((parent.receiver, slot))
    }

    /// Whether no other write of the file gives the export another value. A computed key
    /// of unknown value counts as such a write.
    pub(super) fn javascript_export_is_stable(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
    ) -> bool {
        self.export_keys.is_empty() && self.javascript_written_export_is_stable(binding)
    }

    /// The same, with every computed key established as a symbol value.
    fn javascript_written_export_is_stable(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
    ) -> bool {
        if self.unknown_member_writes.contains(&None) {
            return false;
        }
        let slot = match binding.kind {
            SyntaxExportKind::Default => ExportSlot::Default,
            SyntaxExportKind::Named => match binding.exported.and_then(|range| self.text(range)) {
                Some(name) => ExportSlot::Named(name),
                None => return false,
            },
            SyntaxExportKind::All | SyntaxExportKind::Namespace => return true,
        };
        let replaced = |slot: &ExportSlot<'_>| {
            self.export_writes
                .get(slot)
                .is_some_and(|start| start.is_none_or(|start| !binding.range.contains(start)))
        };
        if replaced(&ExportSlot::Unknown) || replaced(&slot) {
            return false;
        }
        // `module.exports = value` followed by `module.exports.name = ...` at the top
        // level adds `name` to that value: the earlier write does not replace the later.
        !replaced(&ExportSlot::Default)
            || (slot != ExportSlot::Default
                && binding.container.is_none()
                && self
                    .export_writes
                    .get(&ExportSlot::Default)
                    .is_some_and(|start| {
                        start.is_some_and(|start| {
                            start < binding.range.start && self.top_level_default_export(start)
                        })
                    }))
    }

    /// Whether a default export binding outside every declaration starts at `start`.
    fn top_level_default_export(&self, start: u64) -> bool {
        self.document
            .facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .any(|binding| {
                binding.kind == SyntaxExportKind::Default
                    && binding.container.is_none()
                    && binding.range.contains(start)
            })
    }

    /// Whether an export written through an alias of the exported object
    /// (`app.name = value`) has no other write through that alias.
    fn javascript_alias_write_is_stable(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
        work: &mut Work,
    ) -> bool {
        let Some((written, name)) = self
            .text(binding.range)
            .zip(binding.exported.and_then(|range| self.text(range)))
        else {
            return true;
        };
        // Only a whole leading name is the module's own object, not `exportsApi`.
        if written
            .strip_prefix(EcmaScriptWellKnownName::ObjectDefineProperty.as_str())
            .is_some_and(|tail| tail.starts_with('('))
            || [
                EcmaScriptWellKnownName::Exports.as_str(),
                EcmaScriptWellKnownName::ModuleExports.as_str(),
            ]
            .iter()
            .any(|name| {
                written.strip_prefix(name).is_some_and(|rest| {
                    !rest.starts_with(|next: char| {
                        next.is_alphanumeric() || matches!(next, '_' | '$')
                    })
                })
            })
        {
            return true;
        }
        let Some((alias, _)) = written.split_once('.') else {
            return true;
        };
        let super::Binding::Found(alias) =
            self.binding(alias.trim(), binding.range.start, |_| true, work)
        else {
            return false;
        };
        !self.member_writes.contains_key(&(alias.name, None))
            && self
                .member_writes
                .get(&(alias.name, Some(Cow::Borrowed(name))))
                .is_some_and(Option::is_some)
    }

    /// Whether the binding exports what its own assignment declares. Such a name is no
    /// reference: a lexical declaration of the same name is another one.
    pub(super) fn declares_its_export(&self, binding: &rift_syntax::SyntaxExportBinding) -> bool {
        binding.local.is_some()
            && binding.local == binding.exported
            && self
                .text(binding.range)
                .is_some_and(|written| matches_export_form(written, ModuleMode::CommonJs))
            && !binding.local.is_some_and(|local| {
                self.target_at(local).is_some_and(|target| {
                    target.symbol.syntax_element_kind
                        == Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
                })
            })
    }

    fn javascript_export_role(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
        role: rift_core::ReferenceRole,
    ) -> bool {
        if binding.type_only && role != rift_core::ReferenceRole::Type {
            return false;
        }
        let declaration = binding.local.and_then(|local| self.target_at(local));
        match declaration.and_then(|target| EcmaScriptSymbolKind::parse(target.symbol.kind)) {
            Some(EcmaScriptSymbolKind::Interface | EcmaScriptSymbolKind::TypeAlias) => {
                role == rift_core::ReferenceRole::Type
            }
            // A value declaration is never a type; an interface of the same name is.
            Some(EcmaScriptSymbolKind::Variable | EcmaScriptSymbolKind::Function) => {
                role != rift_core::ReferenceRole::Type
            }
            _ => true,
        }
    }

    fn javascript_export_candidate(
        &self,
        binding: &rift_syntax::SyntaxExportBinding,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Export<'source>> {
        if binding.kind == SyntaxExportKind::Namespace {
            return Some(Export::Module {
                module: literal_contents(self.text(binding.source?)?)?,
            });
        }
        let local = binding.local?;
        let declaration = self.target_at(local);
        if declaration.is_none() && self.declares_its_export(binding) {
            return None;
        }
        let local_name = declaration
            .map(|target| target.symbol.name.as_str())
            .or_else(|| self.text(local))?;
        let shorthand = declaration.is_some_and(|target| {
            target.symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
        });
        match binding.source {
            Some(source) => Some(Export::Reexport {
                module: literal_contents(self.text(source)?)?,
                name: local_name,
            }),
            None if !(declaration.is_none()
                || shorthand
                || self.blocked(local.start)
                || role == rift_core::ReferenceRole::Call
                    && self.javascript_local_written(local, local_name, work)) =>
            {
                Some(Export::Declaration(local))
            }
            None => Some(Export::Local {
                name: local_name,
                position: local.start,
            }),
        }
    }
}

impl File<'_> {
    /// Whether the exported local declaration `local` is written with a value that may not
    /// be callable. A name without its own binding falls back to any write of the name.
    fn javascript_local_written(
        &self,
        local: rift_syntax::ByteRange,
        name: &str,
        work: &mut Work,
    ) -> bool {
        match self
            .by_name
            .get(name)
            .and_then(|bindings| bindings.iter().find(|binding| binding.name == local))
        {
            Some(binding) => self.javascript_binding_written(binding, work),
            None => self.javascript_reassigned(name, None),
        }
    }
}

pub(super) fn matches_export_form(source: &str, mode: ModuleMode) -> bool {
    let source = source.trim_start();
    let esm = source
        .strip_prefix(EcmaScriptKeyword::Export.as_str())
        .is_some_and(|rest| {
            rest.starts_with(|character: char| {
                character.is_whitespace() || matches!(character, '{' | '*' | '/')
            })
        });
    match mode {
        ModuleMode::Esm => esm,
        ModuleMode::CommonJs => !esm,
        ModuleMode::Unknown | ModuleMode::NodeDefault => false,
    }
}

pub(super) fn literal_contents(source: &str) -> Option<&str> {
    let quote = source.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    source.strip_prefix(quote)?.strip_suffix(quote)
}

/// The project path a relative specifier names from `from`. A specifier ending in `/`,
/// and `.` or `..` alone, names a directory: the path then ends in `/`.
pub(super) fn relative_path(from: &str, module: &str, work: &mut Work) -> Option<String> {
    let directory = module.ends_with('/') || matches!(module, "." | "..");
    let relative = module.starts_with("./") || module.starts_with("../") || directory;
    if !relative || module.contains(['\\', '?', '#', '%']) || module.starts_with('/') {
        return None;
    }
    let mut segments = from
        .rsplit_once('/')
        .map_or_else(Vec::new, |(directory, _)| directory.split('/').collect());
    for segment in module.strip_suffix('/').unwrap_or(module).split('/') {
        work.charge();
        match segment {
            "." => {}
            ".." => {
                segments.pop()?;
            }
            "" => return None,
            name => segments.push(name),
        }
    }
    let mut path = segments.join("/");
    if directory {
        path.push('/');
    }
    Some(path)
}
