//! Resolves explicit JavaScript module paths and lexical bindings.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptSymbolKind;
use rift_syntax::EcmaScriptWellKnownName;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use rift_core::ReferenceRole;
use rift_protocol::read::EdgeKind;
use rift_provider::NormalizedTarget;
use rift_syntax::{
    ByteRange, HeritageEdge, StaticBinding, StaticBindingKind, StaticCall, StaticCallee,
};
use rift_syntax::{EcmaScriptExtension, EcmaScriptKeyword, EcmaScriptNodeKind};

use super::javascript_lookups::Site;
use super::javascript_scopes::Scopes;
use super::javascript_workspaces::{PackageManifests, PackagePlace, WorkspacePackages};
use super::manifest_files::ManifestFiles;
use super::replay::packages::{PackageQuestion, record_package};
use super::replay::{record_file, record_module_form};
use super::{Binding, File, Index, StaticOccurrence, StaticReplay, StaticResolution, Target, Work};
use crate::ModulePlacementInput;
use crate::analyzer::module::typescript::{
    ConfiguredConditions, Loader, Manifest, MappedPaths, ModuleReader, ModuleType,
    PackageFileField, PackageFileFields, PackageFiles, PackageLookup, PackageOptions,
    PackageRoutes, ResolutionModes, folder_path, manifest_directory, nested_runtime_candidates,
};

/// A member site awaiting proof of its receiver's call-result assignment.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AssignedMemberSite {
    /// A written member invocation.
    Call(StaticCall),
    /// A written member access.
    Read(ByteRange),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(super) enum ModuleMode {
    Esm,
    CommonJs,
    NodeDefault,
    Unknown,
}

pub(super) use crate::analyzer::module::typescript::ImportKind;

impl ImportKind {
    /// JavaScript import calls use Node's ESM loader; TypeScript also accounts for emit.
    pub(super) fn is_esm_dynamic(self, modes: &PackageModes<'_>, from: &str) -> bool {
        self == Self::Dynamic && modes.dynamic_import_mode(from) == Loader::Module
    }

    /// Whether `from` is a `CommonJS` file in which this import names no module. A file that
    /// is one only by the default of Node loads an ES module with `import()`.
    pub(super) fn is_refused(self, modes: &PackageModes<'_>, from: &str, work: &mut Work) -> bool {
        match self {
            Self::Require | Self::Type => false,
            Self::Static => modes.mode(from, work) == ModuleMode::CommonJs,
            Self::Dynamic => !self.is_esm_dynamic(modes, from) && modes.states_commonjs(from, work),
        }
    }

    pub(super) fn loader(self, modes: &PackageModes<'_>, from: &str) -> Loader {
        match self {
            Self::Static | Self::Type => modes.typescript_loader(from),
            Self::Require => Loader::CommonJs,
            Self::Dynamic => modes.dynamic_import_mode(from),
        }
    }

    /// Who loads a package named in `from`, a TypeScript file or a JavaScript one. `None`
    /// where the options look for no package in the project.
    pub(super) fn reader(
        self,
        modes: &PackageModes<'_>,
        from: &str,
        typescript: bool,
    ) -> Option<ModuleReader> {
        let written = match self {
            Self::Static | Self::Dynamic => Loader::Module,
            Self::Require => Loader::CommonJs,
            Self::Type => self.loader(modes, from),
        };
        if !typescript && self != Self::Type {
            return Some(ModuleReader::Node(written));
        }
        Some(match modes.package_lookup(from) {
            PackageLookup::Node => ModuleReader::TypeScript(self.loader(modes, from)),
            PackageLookup::Bundler => ModuleReader::Bundler(if typescript_commonjs(from) {
                self.loader(modes, from)
            } else {
                written
            }),
            PackageLookup::Folders => ModuleReader::Folders,
            PackageLookup::Nowhere => return None,
            PackageLookup::Unstated => ModuleReader::Unstated(written),
        })
    }
}

/// The package manifests of one selection as the passes read them, with the scopes of its
/// files. Each lookup records what the running step asked.
pub(super) struct PackageModes<'source> {
    context: Arc<ModuleContext>,
    /// The work of reading the manifests.
    pub(super) manifest_work: usize,
    module_syntax: std::collections::BTreeSet<&'source str>,
    pub(super) owner: rift_protocol::identity::SymbolNamespace,
    /// The function scopes of each ECMAScript file. Those of a file that is as the previous
    /// publication captured it are built when a lookup reads them.
    pub(super) scopes: BTreeMap<&'source str, OnceLock<Arc<Scopes>>>,
    pub(super) reused_scopes: usize,
}

/// What the `package.json` of a folder names for a specifier of the folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Folder {
    /// Whether the manifest could be read.
    pub(super) known: bool,
    /// The file a runtime loads, as the manifest writes it.
    pub(super) main: Option<String>,
    /// The explicit script entry, or the extensionless entry's outer JavaScript index.
    pub(super) observed_entry: Option<rift_core::ProjectPath>,
    /// Captured path observations decide the full runtime order for this explicit script entry.
    pub(super) observes_explicit_main: bool,
    /// Whether an observed file wins before the folder for a bare specifier.
    pub(super) earlier_file: Option<bool>,
    /// The declaration file, as the manifest writes it: `typings`, else `types`.
    pub(super) types: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// How often the manifests and the compiler configurations of a selection were read.
    pub(crate) static MANIFEST_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SCOPE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Captured manifest decisions used by the static resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModuleContext {
    /// The module format each manifest states for its folder.
    modes: Arc<BTreeMap<String, ModuleMode>>,
    typescript: Arc<ResolutionModes>,
    /// What the manifest of each folder names for a specifier of the folder.
    folders: Arc<BTreeMap<String, Folder>>,
    /// The private imports each manifest states for the files of its own scope.
    imports: Arc<BTreeMap<String, PackageRoutes>>,
    workspace: Arc<WorkspacePackages>,
    owner: String,
    source_bytes_max: usize,
}

impl ModuleContext {
    /// Reads every manifest and compiler configuration, and returns the work it took beside
    /// one unit for each file. What the paths of other files decide is left to
    /// [`Self::observe_entries`].
    fn read(namespace: &ModulePlacementInput<'_>, previous: Option<&Self>) -> (Self, usize) {
        let sources = || namespace.files().iter().chain(namespace.context_sources());
        if let Some(previous) = previous.filter(|previous| {
            previous.source_bytes_max == namespace.syntax().source_bytes_max()
                && previous.owner == namespace.namespace().local_scope().unwrap_or_default()
                && previous.typescript.same_manifests(sources().copied())
        }) {
            let mut context = previous.clone();
            context.typescript = namespace
                .typescript_resolution()
                .cloned()
                .unwrap_or_else(|| {
                    ResolutionModes::publication(namespace, Some(&previous.typescript))
                });
            return (context, 0);
        }
        #[cfg(test)]
        MANIFEST_READS.set(MANIFEST_READS.get() + 1);
        let mut work = Work::new();
        let mut modes = BTreeMap::new();
        let mut folders = BTreeMap::new();
        let mut packages = PackageManifests::new(namespace);
        let is_local = namespace.namespace().is_local();
        let mut imports = BTreeMap::new();
        let own = !is_local && crate::analyzer::module::typescript::has_self_reference(namespace);
        for source in sources() {
            let Some(directory) = manifest_directory(source.path().as_str()) else {
                continue;
            };
            let manifest: Option<Manifest> = (source.text().len()
                <= namespace.syntax().source_bytes_max())
            .then(|| serde_json::from_str(source.text()).ok())
            .flatten();
            if let Some(manifest) = manifest
                .as_ref()
                .filter(|_| is_local || (own && directory.is_empty()))
            {
                packages.record(directory, source.text(), manifest, &mut work);
            }
            if let Some(manifest) = manifest.as_ref().filter(|_| is_local)
                && manifest.get("imports").is_some()
                && let Some(routes) = PackageRoutes::stated_imports(source.text())
            {
                imports.entry(directory.to_owned()).or_insert(routes);
            }
            modes
                .entry(directory.to_owned())
                .or_insert_with(|| package_mode(manifest.as_ref()));
            folders
                .entry(directory.to_owned())
                .or_insert_with(|| folder(manifest.as_ref()));
        }
        if !is_local && let Some(routes) = PackageRoutes::captured(namespace) {
            imports.insert(String::new(), routes);
        }
        let context = Self {
            modes: Arc::new(modes),
            typescript: namespace
                .typescript_resolution()
                .cloned()
                .unwrap_or_else(|| {
                    ResolutionModes::publication(namespace, previous.map(|held| &held.typescript))
                }),
            folders: Arc::new(folders),
            imports: Arc::new(imports),
            workspace: Arc::new(packages.linked()),
            owner: namespace.namespace().local_scope().unwrap_or_default(),
            source_bytes_max: namespace.syntax().source_bytes_max(),
        };
        (context, work.used)
    }

    /// Whether a folder below the root names an entry, which [`Self::observe_entries`] looks
    /// for.
    fn has_nested_entries(&self) -> bool {
        let mut folders = self.folders.iter();
        folders.any(|(directory, folder)| !directory.is_empty() && folder.main.is_some())
    }

    /// States for each folder which of its candidate entries the captured and observed
    /// paths of `namespace` establish.
    fn observe_entries(&mut self, namespace: &ModulePlacementInput<'_>) {
        let mut observed_files = None;
        for (directory, folder) in Arc::make_mut(&mut self.folders) {
            folder.observed_entry = None;
            folder.observes_explicit_main = false;
            folder.earlier_file = None;
            if namespace.build_paths().is_some()
                && !directory.is_empty()
                && let Some(main) = folder.main.as_deref()
                && let Some(candidates) = nested_runtime_candidates(main, directory)
            {
                let files = observed_files.get_or_insert_with(|| {
                    PackageFiles::configured(namespace, Arc::clone(&self.typescript))
                });
                folder.observes_explicit_main = candidates.explicit_script;
                folder.observed_entry =
                    files
                        .observed_folder_entry(candidates.paths)
                        .filter(|path| {
                            folder.observes_explicit_main
                                || path.as_str()
                                    == format!(
                                        "{directory}/index{}",
                                        EcmaScriptExtension::Js.as_str()
                                    )
                        });
                if folder.observed_entry.is_some() {
                    folder.earlier_file = files.file_before_folder(directory);
                }
            }
        }
    }

    pub(super) fn changed_configurations<'context>(
        &self,
        now: &'context Self,
    ) -> Option<&'context BTreeSet<String>> {
        // Manifest decisions are shared unchanged by a compiler-only publication.
        (self.modes == now.modes
            && self.folders == now.folders
            && self.imports == now.imports
            && self.workspace == now.workspace)
            .then(|| now.typescript.changes_after(&self.typescript))
            .flatten()
    }

    pub(super) fn has_owner_of(&self, other: &Self) -> bool {
        self.owner == other.owner
    }

    /// The module format the nearest manifest states for the files of `directory`. Without a
    /// manifest it is the default of Node, as with one that states no `type`.
    pub(super) fn format(&self, directory: &str, work: &mut Work) -> ModuleMode {
        let stated = directories(directory).find_map(|directory| {
            work.charge();
            self.modes.get(directory).copied()
        });
        stated.unwrap_or(ModuleMode::NodeDefault)
    }

    /// How TypeScript loads what the files of `directory` name: an import call, a static
    /// import, and a package.
    pub(super) fn loaders(&self, from: &str) -> (Loader, Loader, PackageLookup) {
        let (dynamic, stated) = self.typescript.loaders(from);
        let dynamic = if javascript_source(from) {
            Loader::Module
        } else {
            dynamic
        };
        let lookup = self.typescript.package_lookup(from);
        (dynamic, stated, lookup)
    }

    fn package_options(&self, from: &str) -> Option<&PackageOptions> {
        self.typescript.package_options(from)
    }

    /// Who reads the private imports of the root manifest from `directory`. Where a
    /// configuration that is not there can ask for the lookup of Node, they are read so.
    fn root_reader(&self, from: &str, reader: ModuleReader) -> ModuleReader {
        match reader {
            ModuleReader::Unstated(loader) | ModuleReader::Bundler(loader)
                if self
                    .package_options(from)
                    .is_some_and(|options| options.can_ask_for_node) =>
            {
                ModuleReader::TypeScript(loader)
            }
            stated => stated,
        }
    }

    /// The conditions the configuration of `directory` adds for `reader`.
    pub(super) fn added_conditions(
        &self,
        from: &str,
        reader: ModuleReader,
    ) -> ConfiguredConditions<'_> {
        if !reader.language().is_typescript() {
            return ConfiguredConditions::Known(&[]);
        }
        let names = self
            .package_options(from)
            .map_or(&[][..], |options| options.conditions.as_slice());
        if self.typescript.owns(from) {
            ConfiguredConditions::Known(names)
        } else {
            ConfiguredConditions::Unknown(names)
        }
    }

    /// The paths the configuration of `from` has for a specifier before any package.
    pub(super) fn mapped(&self, from: &str, specifier: &str) -> MappedPaths {
        let mut mapped = self
            .package_options(from)
            .map(|options| options.mapped(specifier))
            .unwrap_or_default();
        mapped.selectable &= self.typescript.owns(from);
        mapped
    }

    pub(super) fn mappings_alike(&self, now: &Self, from: &str, specifier: &str) -> bool {
        match (
            self.typescript.mapped_answer(from, specifier),
            now.typescript.mapped_answer(from, specifier),
        ) {
            (Some(before), Some(after)) => before == after,
            _ => self.mapped(from, specifier) == now.mapped(from, specifier),
        }
    }

    pub(super) fn folder(&self, directory: &str) -> Option<&Folder> {
        self.folders.get(directory)
    }

    /// The directories up to the root without the root itself.
    fn nested(directory: &str) -> impl Iterator<Item = &str> {
        directories(directory).take_while(|directory| !directory.is_empty())
    }

    /// The folder of the nearest manifest, which is the package scope of `directory`.
    fn scope<'a>(&self, directory: &'a str, work: &mut Work) -> Option<&'a str> {
        #[cfg(test)]
        SCOPE_READS.set(SCOPE_READS.get() + 1);
        directories(directory).find(|&directory| {
            work.charge();
            self.folders.contains_key(directory)
        })
    }

    /// Where a package specifier leads from the files of `directory`.
    pub(super) fn package_place(
        &self,
        from: &str,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
    ) -> Option<PackagePlace<'_>> {
        let owner = self.scope(directory_of(from), work)?;
        self.place_in(owner, from, specifier, reader, work)
    }

    fn place_in(
        &self,
        owner: &str,
        from: &str,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
    ) -> Option<PackagePlace<'_>> {
        let added = self.added_conditions(from, reader);
        self.workspace.place(owner, specifier, reader, added, work)
    }

    /// The file a private import names by the manifest of its package scope.
    pub(super) fn import_alias(
        &self,
        from: &str,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
    ) -> Option<rift_core::ProjectPath> {
        let scope = self.scope(directory_of(from), work)?;
        let imports = self.imports.get(scope)?;
        let reader = if scope.is_empty() {
            self.root_reader(from, reader)
        } else {
            reader
        };
        let added = self.added_conditions(from, reader);
        let path = imports.destination(specifier, reader, added, || work.charge())?;
        if scope.is_empty() {
            return Some(path);
        }
        rift_core::ProjectPath::new(folder_path(scope, path.as_str())?).ok()
    }

    /// Whether the package scope of `directory` spells a private import in full.
    pub(super) fn exact_import(&self, directory: &str, specifier: &str, work: &mut Work) -> bool {
        self.scope(directory, work)
            .and_then(|scope| self.imports.get(scope))
            .is_some_and(|imports| imports.has_exact(specifier))
    }

    pub(super) fn exact_nested_import(
        &self,
        directory: &str,
        specifier: &str,
        work: &mut Work,
    ) -> bool {
        self.imports
            .get("")
            .is_some_and(|imports| imports.has_exact(specifier))
            && Self::nested(directory)
                .find_map(|directory| {
                    work.charge();
                    self.folder(directory)
                })
                .is_some_and(|folder| folder.known)
    }

    pub(super) fn configuration_witness(&self, from: &str) -> Option<serde_json::Value> {
        serde_json::to_value(self.typescript.file_options(from)).ok()
    }

    pub(super) fn mapping_witness(&self, from: &str, specifier: &str) -> Option<serde_json::Value> {
        match self.typescript.mapped_answer(from, specifier) {
            Some(answer) => serde_json::to_value(answer).ok(),
            None => serde_json::to_value(self.mapped(from, specifier)).ok(),
        }
    }

    pub(super) fn witness(&self) -> impl serde::Serialize + '_ {
        let folders = self
            .folders
            .iter()
            .map(|(path, folder)| {
                (
                    path,
                    folder.known,
                    &folder.main,
                    folder
                        .observed_entry
                        .as_ref()
                        .map(rift_core::ProjectPath::as_str),
                    folder.observes_explicit_main,
                    folder.earlier_file,
                    &folder.types,
                )
            })
            .collect::<Vec<_>>();
        (
            &self.modes,
            folders,
            &self.imports,
            self.workspace.witness(),
            &self.owner,
        )
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        use rift_protocol::{btree_material_bytes, retained_map_material};
        let (modes, tracker) =
            self.modes
                .keys()
                .fold((0usize, tracker), |(total, tracker), key| {
                    let (bytes, tracker) = key.get_heap_size_with_tracker(tracker);
                    (total.saturating_add(bytes), tracker)
                });
        let modes =
            modes.saturating_add(btree_material_bytes::<String, ModuleMode>(self.modes.len()));
        let (folders, tracker) =
            retained_map_material(&self.folders, tracker, |folder, tracker| {
                let (main, tracker) = folder.main.get_heap_size_with_tracker(tracker);
                let (types, tracker) = folder.types.get_heap_size_with_tracker(tracker);
                let (entry, tracker) = folder.observed_entry.get_heap_size_with_tracker(tracker);
                (main.saturating_add(types).saturating_add(entry), tracker)
            });
        let (typescript, tracker) = rift_protocol::retained_arc_material(
            &self.typescript,
            tracker,
            ResolutionModes::retained_size,
        );
        let (imports, tracker) =
            retained_map_material(&self.imports, tracker, PackageRoutes::retained_size);
        let (workspace, tracker) = self.workspace.retained_size(tracker);
        let bytes = modes
            .saturating_add(typescript)
            .saturating_add(folders)
            .saturating_add(imports)
            .saturating_add(workspace)
            .saturating_add(self.owner.capacity());
        (bytes, tracker)
    }
}

impl<'source> PackageModes<'source> {
    pub(super) fn new(
        namespace: &ModulePlacementInput<'_>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&StaticReplay>,
        manifests: Option<&Arc<ManifestFiles>>,
    ) -> Self {
        let sources = namespace.files().len()
            + namespace.context_sources().len()
            + namespace.shared_sources();
        work.used = work.used.saturating_add(sources);
        let held = previous.zip(manifests);
        let held = held.and_then(|(previous, files)| previous.module_context(files));
        let (mut context, manifest_work) = if let Some((context, used)) = held {
            (Arc::clone(context), used)
        } else {
            let (context, used) = ModuleContext::read(
                namespace,
                previous
                    .and_then(StaticReplay::previous_module_context)
                    .map(Arc::as_ref),
            );
            (Arc::new(context), used)
        };
        if let Some(resolution) = namespace.typescript_resolution()
            && !Arc::ptr_eq(&context.typescript, resolution)
        {
            Arc::make_mut(&mut context).typescript = Arc::clone(resolution);
        }
        work.used = work.used.saturating_add(manifest_work);
        if context.has_nested_entries() {
            Arc::make_mut(&mut context).observe_entries(namespace);
        }
        let mut scopes = BTreeMap::new();
        let mut reused_scopes = 0;
        let mut module_syntax = std::collections::BTreeSet::new();
        for file in files
            .values()
            .filter(|file| javascript_or_typescript(file.document.facts.language()))
        {
            if file.facts.has_javascript_module_syntax() {
                module_syntax.insert(file.document.path.as_str());
            }
            let prior = previous.and_then(|previous| previous.scopes_for(file, work));
            reused_scopes += usize::from(prior.is_some());
            let scope = match (prior, &file.carried) {
                (Some(scope), _) => OnceLock::from(Arc::clone(scope)),
                (None, Some(carried)) => {
                    work.used = work.used.saturating_add(carried.source.scopes);
                    OnceLock::new()
                }
                (None, None) => OnceLock::from(Arc::new(Scopes::new(file, work))),
            };
            scopes.insert(file.document.path.as_str(), scope);
        }
        Self {
            context,
            manifest_work,
            module_syntax,
            owner: namespace.namespace().clone(),
            scopes,
            reused_scopes,
        }
    }

    /// The function scopes of an ECMAScript file.
    pub(super) fn scopes_of(&self, file: &File<'_>) -> Option<&Arc<Scopes>> {
        let scopes = self.scopes.get(file.document.path.as_str())?;
        Some(scopes.get_or_init(|| Arc::new(Scopes::new(file, &mut Work::new()))))
    }

    pub(super) fn context(&self) -> Arc<ModuleContext> {
        Arc::clone(&self.context)
    }

    pub(super) fn typescript_loader(&self, from: &str) -> Loader {
        record_configuration(from);
        self.context.typescript.mode(from)
    }

    fn dynamic_import_mode(&self, from: &str) -> Loader {
        record_configuration(from);
        if javascript_source(from) {
            Loader::Module
        } else {
            self.context.typescript.dynamic_import_mode(from)
        }
    }

    /// How TypeScript looks for a package that `from` names.
    fn package_lookup(&self, from: &str) -> PackageLookup {
        record_configuration(from);
        self.context.typescript.package_lookup(from)
    }

    /// Whether a relative path of `from` names a folder with types before a JavaScript file.
    /// TypeScript looks for types in the file and the folder before any JavaScript with
    /// node10 alone. Where the options do not say, the default of version 6 holds, which
    /// takes a file of any kind first.
    pub(super) fn takes_typed_folders_first(&self, from: &str) -> bool {
        self.package_lookup(from) == PackageLookup::Folders
    }

    /// The paths TypeScript tries for a specifier of `from` before any package.
    pub(super) fn mapped(&self, from: &str, specifier: &str) -> MappedPaths {
        record_configuration(from);
        record_package(|| PackageQuestion::Mapped(from.into(), specifier.into()));
        self.context.mapped(from, specifier)
    }

    /// What the manifest of a folder names, or `None` for a folder without one.
    pub(super) fn folder(&self, directory: &str) -> Option<&Folder> {
        record_package(|| PackageQuestion::Folder(directory.into()));
        self.context.folder(directory)
    }

    /// Where a package specifier leads by the manifests of the project itself.
    pub(super) fn package_place(
        &self,
        file: &File<'source>,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
    ) -> Option<PackagePlace<'_>> {
        // No package has such a name.
        if specifier.starts_with(['.', '/', '#']) {
            return None;
        }
        let from = file.document.path.as_str();
        record_configuration(from);
        record_package(|| PackageQuestion::PackagePlace {
            directory: from.into(),
            specifier: specifier.into(),
            reader,
        });
        let owner = (*file
            .javascript_package
            .get_or_init(|| self.context.scope(directory_of(from), work)))?;
        self.context.place_in(owner, from, specifier, reader, work)
    }

    /// The imports map of a manifest applies only to the files of its own scope.
    pub(super) fn import_alias(
        &self,
        from: &str,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
    ) -> Option<rift_core::ProjectPath> {
        record_configuration(from);
        record_package(|| PackageQuestion::ImportAlias {
            directory: from.into(),
            specifier: specifier.into(),
            reader,
        });
        self.context.import_alias(from, specifier, reader, work)
    }

    pub(super) fn exact_import(&self, from: &str, specifier: &str, work: &mut Work) -> bool {
        // Every key of the map starts so.
        if !specifier.starts_with('#') {
            return false;
        }
        let directory = directory_of(from);
        record_package(|| PackageQuestion::ExactImport(directory.into(), specifier.into()));
        self.context.exact_import(directory, specifier, work)
    }

    /// Whether the exact root import points inside a checked nested package scope.
    pub(super) fn exact_nested_import(&self, specifier: &str, path: &str, work: &mut Work) -> bool {
        if !specifier.starts_with('#') {
            return false;
        }
        let directory = directory_of(path);
        record_package(|| PackageQuestion::NestedImport(directory.into(), specifier.into()));
        self.context.exact_nested_import(directory, specifier, work)
    }

    pub(super) fn mode(&self, path: &str, work: &mut Work) -> ModuleMode {
        match path
            .rfind('.')
            .and_then(|dot| EcmaScriptExtension::parse(&path[dot..]))
        {
            Some(
                EcmaScriptExtension::Mjs
                | EcmaScriptExtension::Ts
                | EcmaScriptExtension::Tsx
                | EcmaScriptExtension::Mts
                | EcmaScriptExtension::Cts,
            ) => return ModuleMode::Esm,
            Some(EcmaScriptExtension::Cjs) => return ModuleMode::CommonJs,
            Some(EcmaScriptExtension::Js) => {}
            _ => return ModuleMode::Unknown,
        }
        let directory = directory_of(path);
        record_package(|| PackageQuestion::Format(directory.into()));
        match self.context.format(directory, work) {
            ModuleMode::NodeDefault => {
                record_module_form(path);
                if self.module_syntax.contains(path) {
                    ModuleMode::Esm
                } else {
                    ModuleMode::CommonJs
                }
            }
            mode => mode,
        }
    }

    /// Whether the extension or the nearest manifest states that the file is `CommonJS`.
    fn states_commonjs(&self, path: &str, work: &mut Work) -> bool {
        self.mode(path, work) == ModuleMode::CommonJs
            && (path.ends_with(EcmaScriptExtension::Cjs.as_str())
                || self.context.format(directory_of(path), work) != ModuleMode::NodeDefault)
    }
}

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// `directory` and every directory above it, up to the root.
pub(super) fn directories(directory: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(directory), |&directory| {
        (!directory.is_empty()).then(|| directory_of(directory))
    })
}

/// Whether the file is JavaScript source, whose types documentation comments write.
pub(super) fn javascript_source(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| {
            [
                EcmaScriptExtension::Js,
                EcmaScriptExtension::Cjs,
                EcmaScriptExtension::Mjs,
                EcmaScriptExtension::Jsx,
            ]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(&known.as_str()[1..]))
        })
}

pub(super) fn typescript_commonjs(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case(&EcmaScriptExtension::Cts.as_str()[1..])
        })
}

/// Whether `new` can construct the target: in JavaScript every function written with the
/// `function` keyword is a constructor; an arrow function, a method and a generator are not.
pub(super) fn javascript_constructor_function(target: Target<'_>) -> bool {
    javascript_source(target.file.path.as_str())
        && EcmaScriptSymbolKind::Function.matches(target.symbol.kind)
        && matches!(
            target
                .symbol
                .syntax_element_kind
                .and_then(EcmaScriptNodeKind::parse),
            Some(
                EcmaScriptNodeKind::FunctionDeclaration
                    | EcmaScriptNodeKind::FunctionExpression
                    | EcmaScriptNodeKind::AssignmentExpression
            )
        )
}

fn package_mode(manifest: Option<&Manifest>) -> ModuleMode {
    match manifest.map(|manifest| manifest.module_type) {
        Some(Some(ModuleType::Module)) => ModuleMode::Esm,
        Some(Some(ModuleType::CommonJs)) => ModuleMode::CommonJs,
        Some(None) => ModuleMode::NodeDefault,
        Some(Some(ModuleType::Other)) | None => ModuleMode::Unknown,
    }
}

fn folder(manifest: Option<&Manifest>) -> Folder {
    let Some(manifest) = manifest else {
        return Folder::default();
    };
    Folder {
        known: true,
        main: manifest.path(PackageFileField::Main).map(str::to_owned),
        observed_entry: None,
        observes_explicit_main: false,
        earlier_file: None,
        types: manifest.declared_types().map(str::to_owned),
    }
}

impl<'source> Index<'source> {
    pub(super) fn edge_javascript_target(
        &self,
        file: &File<'source>,
        range: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let name = file.text(range)?.trim();
        if name.split_once('.').is_some_and(|(receiver, _)| {
            let receiver = receiver.trim();
            EcmaScriptKeyword::This.matches(receiver) || EcmaScriptKeyword::Super.matches(receiver)
        }) {
            return None;
        }
        self.javascript_target(file, range, rift_core::ReferenceRole::Type, work)
    }

    /// A class extends a constructor value. Keep the normal type path for
    /// interfaces and implements, and admit an authored class value only for extends.
    pub(super) fn javascript_heritage_target(
        &self,
        file: &File<'source>,
        edge: &HeritageEdge,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.edge_javascript_target(file, edge.target, work)
            .or_else(|| {
                if edge.kind != EdgeKind::Extends
                    || !EcmaScriptSymbolKind::Class.matches(file.target_at(edge.from)?.symbol.kind)
                {
                    return None;
                }
                let base = self.javascript_target(
                    file,
                    edge.target,
                    rift_core::ReferenceRole::Read,
                    work,
                )?;
                self.javascript_stable_class_value(base).then_some(base)
            })
    }

    pub(super) fn javascript_target(
        &self,
        file: &File<'source>,
        range: rift_syntax::ByteRange,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.javascript_answer(file, Site::Name(range, role), work)
    }

    pub(super) fn read_javascript_target(
        &self,
        file: &File<'source>,
        range: rift_syntax::ByteRange,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if role != ReferenceRole::Type
            && let Some(target) = self.javascript_dynamic_target(file, range, role, work)
        {
            return Some(target);
        }
        if let Some(member) = file.members.get(&range) {
            let member = (*member)?;
            let name = file.text(member.member?)?;
            if role != ReferenceRole::Type
                && let Some(target) = self.javascript_checked_member(file, member, role, work)
            {
                return Some(target);
            }
            let between = file.text(ByteRange {
                start: member.receiver.end,
                end: member.member?.start,
            })?;
            // Resolve one key at a time through the cached receiver. A dot
            // inside a quoted key is never a separator, even before another read.
            if between.contains('[')
                || file.members.contains_key(&member.receiver)
                    && file.text(member.receiver)?.contains('[')
            {
                let decoded = rift_syntax::ecmascript_property_name(name)?;
                let owner =
                    self.javascript_target(file, member.receiver, ReferenceRole::Read, work);
                if let Some(target) =
                    owner.and_then(|owner| self.javascript_object_key(owner, &decoded, role, work))
                {
                    return Some(target);
                }
            }
            if role != ReferenceRole::Type {
                if let Some(target) = self.javascript_generic_chain(file, range, role, work) {
                    return target;
                }
                let chain = file.javascript_member_chain(range, work)?;
                // An index read starts its own chain and has no name behind it.
                if !chain.names.is_empty()
                    && (!chain.plain || file.javascript_holds_value(chain.root))
                {
                    return self.javascript_chained_member(file, &chain, role, work);
                }
            }
            if !file.members.contains_key(&member.receiver) {
                return self.javascript_named_member(
                    file,
                    file.text(member.receiver)?,
                    name,
                    range.start,
                    role,
                    work,
                );
            }
        }
        let name = file.text(range)?.trim();
        if let Some((receiver, member)) = name.split_once('.') {
            return self.javascript_named_member(
                file,
                receiver.trim(),
                member.trim(),
                range.start,
                role,
                work,
            );
        }
        let binding = js_binding(file, &self.javascript, name, range.start, role, work)?;
        self.javascript_binding_target(file, binding, role, work)
    }

    /// The member at the end of a chain that starts with a value, or that is not written as
    /// names with dots between them. The names behind a class are looked up together, so a
    /// field on the way keeps the rules for its writes.
    fn javascript_chained_member(
        &self,
        file: &File<'source>,
        chain: &MemberChain<'source>,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        // A quoted key with a dot is one member, which a joined name cannot state.
        if chain.names.len() > 1 && chain.names.iter().any(|name| name.contains('.')) {
            return None;
        }
        let names = chain.names.join(".");
        let member = chain.names.first().copied();
        if file.javascript_holds_value(chain.root) {
            let owner = self.javascript_value_class(file, chain.root, member, work)?;
            return self.javascript_class_member(owner, &names, MemberMode::Instance, role, work);
        }
        let root = file.text(chain.root)?.trim();
        let position = chain.root.start;
        if EcmaScriptKeyword::This.matches(root) || EcmaScriptKeyword::Super.matches(root) {
            return self.javascript_receiver_member(file, position, root, &names, role, work);
        }
        let (&first, rest) = chain.names.split_first()?;
        if !rest.is_empty()
            && let Some(owner) = self.javascript_value_class(file, chain.root, member, work)
        {
            return self.javascript_class_member(owner, &names, MemberMode::Instance, role, work);
        }
        let owner = self.javascript_named_member(file, root, first, position, role, work)?;
        if rest.is_empty() {
            return Some(owner);
        }
        self.javascript_object_member(owner, &rest.join("."), role, work)
    }

    pub(super) fn javascript_named_member(
        &self,
        file: &File<'source>,
        receiver: &str,
        member: &'source str,
        position: u64,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if EcmaScriptKeyword::This.matches(receiver) || EcmaScriptKeyword::Super.matches(receiver) {
            return self.javascript_receiver_member(file, position, receiver, member, role, work);
        }
        // A receiver with a declared type keeps it when the binding is assigned again: the
        // call is refused only for a callee named by the binding itself. So does a
        // TypeScript binding typed by its initializer: by the spread that ends it, a class it
        // constructs, a call or another name.
        let binding = js_binding_for_use(
            file,
            &self.javascript,
            receiver,
            position,
            NameUse::Member(role),
            work,
        )
        .or_else(|| {
            (role == rift_core::ReferenceRole::Call)
                .then(|| {
                    js_binding(
                        file,
                        &self.javascript,
                        receiver,
                        position,
                        rift_core::ReferenceRole::Read,
                        work,
                    )
                })
                .flatten()
                .filter(|binding| {
                    file.declared_types
                        .get(&binding.name)
                        .copied()
                        .flatten()
                        .is_some()
                        || (!javascript_source(file.document.path.as_str())
                            && (file.spread_values.contains_key(&binding.name)
                                || file.callbacks.takes_call_result(binding.name)
                                || matches!(
                                    binding.kind,
                                    StaticBindingKind::JavaScriptInstance { .. }
                                )
                                || self.javascript_copied_name(file, binding, work).is_some()))
                })
        });
        match binding {
            Some(binding) => self.javascript_member(file, binding, member, role, work),
            None => self.javascript_commonjs_member(file, receiver, member, position, role, work),
        }
    }

    pub(super) fn javascript_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.javascript_answer(file, Site::Call(*call), work)
    }

    pub(super) fn read_javascript_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if call.callee == StaticCallee::Unsupported {
            return None;
        }
        if call.callee == StaticCallee::Constructor
            && EcmaScriptKeyword::Super.matches(file.text(call.callee_range)?)
        {
            return self.javascript_super_constructor(file, call.range.start, work);
        }
        let target = self.javascript_target(
            file,
            call.callee_range,
            rift_core::ReferenceRole::Call,
            work,
        )?;
        // A tag constructs a class component and calls any other one.
        if call.callee == StaticCallee::Constructor || call.is_tag() {
            let constructs = EcmaScriptSymbolKind::Class.matches(target.symbol.kind)
                || target
                    .symbol
                    .kinds
                    .contains(&rift_protocol::read::SymbolKind::Constructible)
                || javascript_constructor_function(target)
                || self.javascript_declared_signature(target, true, work)
                || self.javascript_stable_class_value(target);
            if constructs || call.callee == StaticCallee::Constructor {
                return constructs.then_some(target);
            }
        }
        target
            .callable()
            .or_else(|| {
                self.javascript_declared_signature(target, false, work)
                    .then_some(target)
            })
            .or_else(|| {
                self.javascript_callable_result(target, work)
                    .then_some(target)
            })
            .or_else(|| {
                self.javascript_shorthand_callable(target, work)
                    .then_some(target)
            })
    }

    /// Follows an unchanged local alias for an authored direct invocation after earlier facts.
    pub(super) fn javascript_lexical_alias_calls(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let candidates = std::mem::take(&mut result.javascript_lexical_alias_candidates);
        if !result.answers_late_calls(file) {
            return;
        }
        let mut resolved = BTreeSet::new();
        for call in &candidates {
            work.charge();
            if let Some(found) = self.javascript_lexical_alias_call(file, call, work) {
                result.occurrences.push(found);
                resolved.insert(call.range);
            }
        }
        result.unresolved_sites = result.unresolved_sites.saturating_sub(resolved.len());
        result.recover_calls(file.document.placement.unit(), &resolved);
    }

    fn javascript_lexical_alias_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let alias = self.javascript_unchanged_local(file, call.callee_range, work)?;
        let value = Self::javascript_alias_initializer(alias)?;
        let target = self.javascript_lexical_callable(file, value, work)?;
        let mut found = self.occurrence(
            file,
            call.range,
            call.callee_range,
            ReferenceRole::Call,
            target,
        )?;
        if !matches!(found.target, NormalizedTarget::Symbol(_)) {
            return None;
        }
        found.edge_from = Some(self.javascript_call_from(file, call.range, work)?);
        Some(found)
    }

    /// Follows direct identifiers, stopping at a repeated binding.
    fn javascript_lexical_callable(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        work.javascript_chain(file, value, |work, value, next| {
            let target = self.javascript_unchanged_local(file, value, work)?;
            if target.symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::FunctionDeclaration.as_str())
            {
                target.symbol.body_range?;
                return target.callable();
            }
            *next = Self::javascript_alias_initializer(target);
            None
        })
    }

    fn javascript_unchanged_local(
        &self,
        file: &File<'source>,
        name: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(name)?,
            name.start,
            ReferenceRole::Call,
            work,
        )?;
        if file.javascript_binding_reassigned(binding) {
            return None;
        }
        match binding.kind {
            StaticBindingKind::Local => file.target_at(binding.name),
            StaticBindingKind::JavaScriptImport { .. } => {
                let target =
                    self.javascript_binding_target(file, binding, ReferenceRole::Call, work)?;
                (target.symbol.syntax_element_kind
                    == Some(EcmaScriptNodeKind::FunctionDeclaration.as_str())
                    && target.symbol.body_range.is_some())
                .then_some(target)
            }
            _ => None,
        }
    }

    pub(super) fn javascript_alias_initializer(target: Target<'source>) -> Option<ByteRange> {
        (EcmaScriptSymbolKind::Variable.matches(target.symbol.kind)
            && target.symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::VariableDeclarator.as_str()))
        .then_some(target.symbol.body_range)
        .flatten()
    }

    /// Adds the checked member facts after the previously resolved package edges.
    pub(super) fn javascript_assigned_members(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let candidates = std::mem::take(&mut result.javascript_assigned_members);
        if !result.answers_late_calls(file) {
            return;
        }
        let mut resolved = BTreeSet::new();
        let mut assignments = BTreeMap::new();
        for site in &candidates {
            work.charge();
            if let Some(found) = self.javascript_assigned_member(file, site, &mut assignments, work)
            {
                if let AssignedMemberSite::Call(call) = site {
                    resolved.insert(call.range);
                }
                result.occurrences.push(found);
                result.unresolved_sites = result.unresolved_sites.saturating_sub(1);
            }
        }
        result.recover_calls(file.document.placement.unit(), &resolved);
    }

    fn javascript_assigned_member(
        &self,
        file: &File<'source>,
        site: &AssignedMemberSite,
        assignments: &mut BTreeMap<ByteRange, Option<ByteRange>>,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let (range, callee, receiver, member, role) = match site {
            AssignedMemberSite::Call(call) => {
                let StaticCallee::Member { receiver, member } = call.callee else {
                    return None;
                };
                (
                    call.range,
                    call.callee_range,
                    receiver,
                    member,
                    ReferenceRole::Call,
                )
            }
            AssignedMemberSite::Read(range) => {
                let member = (*file.members.get(range)?)?;
                (
                    *range,
                    *range,
                    member.receiver,
                    member.member?,
                    ReferenceRole::Read,
                )
            }
        };
        let member = file.text(member)?;
        let assignment = (*assignments
            .entry(receiver)
            .or_insert_with(|| self.javascript_settled_call_assignment(file, receiver, work)))?;
        let target =
            self.javascript_member_of_returned_call(file, assignment, member, role, true, work)?;
        if role == ReferenceRole::Call
            && target.callable().is_none()
            && !self.javascript_shorthand_callable(target, work)
        {
            return None;
        }
        let mut occurrence = self.occurrence(file, range, callee, role, target)?;
        if !matches!(occurrence.target, NormalizedTarget::Symbol(_)) {
            return None;
        }
        occurrence.edge_from = Some(self.javascript_call_from(file, range, work)?);
        Some(occurrence)
    }

    /// Proves that the first use follows one direct assignment in its lexical block.
    fn javascript_settled_call_assignment(
        &self,
        file: &File<'source>,
        receiver: ByteRange,
        work: &mut Work,
    ) -> Option<ByteRange> {
        let name = file.text(receiver)?;
        let binding = js_binding(
            file,
            &self.javascript,
            name,
            receiver.start,
            ReferenceRole::Read,
            work,
        )?;
        let local = file.target_at(binding.name)?;
        if binding.kind != StaticBindingKind::Local
            || local.symbol.syntax_element_kind
                != Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
            || local.symbol.body_range.is_some()
        {
            return None;
        }
        let mut writes = file
            .assignments
            .name_writes
            .get(name)?
            .iter()
            .copied()
            .filter(|write| binding.scope.contains(*write));
        let write = writes.next()?;
        if writes.next().is_some() {
            return None;
        }
        let assignments = file.facts.assigned_calls();
        let index = assignments
            .binary_search_by_key(&write, |assignment| assignment.target.start)
            .ok()?;
        let site = assignments[index];
        if site.block != binding.scope
            || binding.name.end > site.target.start
            || site.call.end > receiver.start
            || !site.block.encloses(receiver)
        {
            return None;
        }
        let scopes = self.javascript.scopes_of(file)?;
        if scopes.deferred.resolve(site.target.start, site.target.end)
            != scopes.deferred.resolve(receiver.start, receiver.end)
        {
            return None;
        }
        for reference in file.facts.references() {
            work.charge();
            if site.call.end <= reference.target.start
                && reference.target.start < receiver.start
                && reference.role == ReferenceRole::Read
                && file.text(reference.target) == Some(name)
            {
                return None;
            }
        }
        Some(site.call)
    }

    /// Whether a shorthand object member (`{ verify }`) holds a callable value: the name it
    /// is written with resolves, in the member's own file, to a callable declaration. The
    /// call targets the member itself.
    fn javascript_shorthand_callable(&self, target: Target<'source>, work: &mut Work) -> bool {
        self.javascript_shorthand_target(target, work).is_some()
    }

    pub(super) fn javascript_shorthand_target(
        &self,
        target: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if target.symbol.syntax_element_kind
            != Some(EcmaScriptNodeKind::ShorthandPropertyIdentifier.as_str())
        {
            return None;
        }
        let (file, name) = self.files.of(target).zip(target.symbol.name_range)?;
        work.javascript_lookup(file, name, |work| {
            let binding = js_binding(
                file,
                &self.javascript,
                file.text(name)?,
                name.start,
                rift_core::ReferenceRole::Call,
                work,
            )?;
            self.javascript_binding_target(file, binding, rift_core::ReferenceRole::Call, work)?
                .callable()
        })
    }

    /// The immutable local function named by a direct property of an object literal that no
    /// later property can replace.
    pub(super) fn javascript_final_pair_callable(
        &self,
        file: &File<'source>,
        member: Target<'source>,
        object: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if member.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::Pair.as_str())
            || member.callable().is_some()
            || !(javascript_final_pair(file, member, object, work)
                || file.exported_pair_is_settled(member))
        {
            return None;
        }
        self.javascript_local_pair_callable(file, member, work)
    }

    /// The callable named by the value of an independently checked literal pair.
    pub(super) fn javascript_local_pair_callable(
        &self,
        file: &File<'source>,
        member: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if member.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::Pair.as_str()) {
            return None;
        }
        let value = member.symbol.body_range?;
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(value)?,
            value.start,
            rift_core::ReferenceRole::Call,
            work,
        )?;
        if binding.kind != StaticBindingKind::Local || file.javascript_binding_reassigned(binding) {
            return None;
        }
        let function = file.target_at(binding.name)?.callable()?;
        (EcmaScriptSymbolKind::Function.matches(function.symbol.kind)
            && function.symbol.body_range.is_some())
        .then_some(function)
    }

    /// Whether the binding's declared type states that its value can be called or constructed.
    ///
    /// The annotation must name, through its aliases, a type
    /// declaration whose own shape is the signature: a function or constructor type alias,
    /// or an interface with a call or construct signature. The call then targets the
    /// binding itself; no function body is chosen for it.
    pub(super) fn javascript_declared_signature(
        &self,
        target: Target<'source>,
        constructs: bool,
        work: &mut Work,
    ) -> bool {
        let Some(file) = self.files.of(target) else {
            return false;
        };
        // A declaration written with a function type, `run: () => number`, is callable.
        if !constructs
            && target
                .symbol
                .name_range
                .is_some_and(|name| file.callbacks.has_function_type(name))
        {
            return true;
        }
        let Some(annotation) = target
            .symbol
            .name_range
            .and_then(|name| file.declared_types.get(&name).copied().flatten())
        else {
            return false;
        };
        self.javascript_written_signature(file, annotation, constructs, work)
    }

    /// Whether the written type `annotation` names, through its aliases, a type whose own
    /// shape is a call or construct signature, or the global `Function` type. An alias cycle
    /// names none.
    pub(super) fn javascript_written_signature<'index>(
        &'index self,
        mut file: &'index File<'source>,
        mut annotation: rift_syntax::ByteRange,
        constructs: bool,
        work: &mut Work,
    ) -> bool {
        let declared = |file: &File<'source>, name: rift_syntax::ByteRange| {
            file.declared_types.get(&name).copied().flatten()
        };
        let mut visited = BTreeSet::new();
        while visited.insert((file.document.path.as_str(), annotation)) {
            work.charge();
            let Some(named) =
                self.javascript_target(file, annotation, rift_core::ReferenceRole::Type, work)
            else {
                // The global `Function` type, which no declaration of the workspace takes,
                // is callable and constructs nothing.
                return !constructs
                    && file
                        .text(annotation)
                        .is_some_and(|text| EcmaScriptWellKnownName::FunctionType.matches(text));
            };
            let Some((owner, name)) = self.files.of(named).zip(named.symbol.name_range) else {
                return false;
            };
            if owner.type_signatures.contains(&(name, constructs)) {
                return true;
            }
            if !EcmaScriptSymbolKind::TypeAlias.matches(named.symbol.kind) {
                return false;
            }
            let Some(next) = declared(owner, name) else {
                return false;
            };
            file = owner;
            annotation = next;
        }
        false
    }

    pub(super) fn javascript_import(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.blocked(binding.name.start) {
            return None;
        }
        if let StaticBindingKind::JavaScriptRequire { export, .. } = binding.kind {
            export?;
            return self
                .javascript_require_value(file, binding, rift_core::ReferenceRole::Type, work)
                .or_else(|| {
                    self.javascript_require_value(
                        file,
                        binding,
                        rift_core::ReferenceRole::Read,
                        work,
                    )
                });
        }
        self.javascript_binding_target(file, binding, rift_core::ReferenceRole::Type, work)
            .or_else(|| {
                self.javascript_binding_target(file, binding, rift_core::ReferenceRole::Read, work)
            })
    }

    /// Whether the selected physical variable still holds its written class.
    pub(super) fn javascript_stable_class_value(&self, target: Target<'source>) -> bool {
        self.files
            .of(target)
            .and_then(|file| file.javascript_class_value_body(target.symbol))
            .is_some()
    }

    fn javascript_binding_target(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match binding.kind {
            StaticBindingKind::Shadow
                if matches!(
                    role,
                    rift_core::ReferenceRole::Read | rift_core::ReferenceRole::Write
                ) =>
            {
                file.target_at(binding.name)
                    .filter(|target| target.is_scoped_javascript_lexical_binding())
            }
            StaticBindingKind::Local => file.target_at(binding.name).or_else(|| {
                let scopes = self.javascript.scopes_of(file)?;
                let symbol = scopes.value_owner(file, binding.scope)?;
                Some(Target {
                    file: file.document,
                    symbol,
                })
            }),
            StaticBindingKind::JavaScriptClassValue { .. }
            | StaticBindingKind::JavaScriptInstance { .. }
            | StaticBindingKind::JavaScriptConstInstance { .. } => file.target_at(binding.name),
            StaticBindingKind::JavaScriptImport { module, export } => {
                let name = match export {
                    Some(range) => file.text(range)?,
                    None => EcmaScriptKeyword::Default.as_str(),
                };
                if self.javascript.mode(file.document.path.as_str(), work) == ModuleMode::CommonJs {
                    return None;
                }
                self.javascript_export(file, file.text(module)?, name, ModuleMode::Esm, role, work)
            }
            StaticBindingKind::JavaScriptRequire { .. }
                if matches!(
                    role,
                    rift_core::ReferenceRole::Read | rift_core::ReferenceRole::Write
                ) =>
            {
                file.target_at(binding.name)
            }
            StaticBindingKind::JavaScriptRequire { .. } => {
                self.javascript_require_value(file, binding, role, work)
            }
            StaticBindingKind::JavaScriptTypeImport { module, export }
                if role == rift_core::ReferenceRole::Type =>
            {
                self.javascript_documented_import(file, module, export, work)
            }
            _ => None,
        }
    }

    /// Comment types follow type package conditions and the target's written exports.
    fn javascript_documented_import(
        &self,
        file: &File<'source>,
        module: ByteRange,
        export: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let resolver = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let imported = resolver.imported_type(file, file.text(module)?, work)?;
        let target = resolver.resolve_file(
            imported,
            file.text(export)?,
            ModuleMode::Esm,
            ReferenceRole::Type,
            work,
        )?;
        self.javascript_export_value(target, ReferenceRole::Type, work)
    }

    fn javascript_require_value(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let StaticBindingKind::JavaScriptRequire {
            module,
            export,
            require,
        } = binding.kind
        else {
            return None;
        };
        if !self.builtin_require(file, require.start, work) {
            return None;
        }
        if let Some(export) = export {
            let module = file.text(module)?;
            let export = file.text(export)?;
            // `const { name } = require(module)` reads what `require(module).name` reads.
            return self
                .javascript_export(file, module, export, ModuleMode::CommonJs, role, work)
                .or_else(|| {
                    self.javascript_module_value_member(file, binding, module, export, role, work)
                });
        }
        let value = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        }
        .resolve_module_value(file, file.text(module)?, role, work)?;
        self.javascript_export_value(value, role, work)
    }

    fn javascript_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        member: &'source str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if role != ReferenceRole::Type
            && let Some(written) = file.asserted_literal_member(binding.name, member, work)
        {
            return Some(written);
        }
        if role != rift_core::ReferenceRole::Type
            && let Some(&Some(annotation)) = file.declared_types.get(&binding.name)
        {
            let owner = self.javascript_declared_type(file, annotation, work)?;
            return self.javascript_class_member(owner, member, MemberMode::Instance, role, work);
        }
        if role != rift_core::ReferenceRole::Type
            && binding.kind == StaticBindingKind::Shadow
            && let Some(owner) = self
                .javascript_callback_parameter(file, binding, work)
                .or_else(|| self.javascript_destructured_name(file, binding, work))
        {
            return self.javascript_class_member(owner, member, MemberMode::Instance, role, work);
        }
        // A member the last spread value of an object literal declares is that value's
        // member (D35); members it does not declare stay the literal's own.
        if role != rift_core::ReferenceRole::Type
            && binding.kind == StaticBindingKind::Local
            && let Some(target) =
                self.javascript_spread_owner(file, binding, work)
                    .and_then(|owner| {
                        self.javascript_class_member(
                            owner,
                            member,
                            MemberMode::Instance,
                            role,
                            work,
                        )
                    })
        {
            return Some(target);
        }
        let written = match binding.kind {
            StaticBindingKind::JavaScriptEdgeNamespace { module } => self.javascript_export(
                file,
                file.text(module)?,
                member,
                ModuleMode::Esm,
                role,
                work,
            ),
            StaticBindingKind::JavaScriptInstance { constructor }
            | StaticBindingKind::JavaScriptConstInstance { constructor } => {
                let class = self.javascript_target(
                    file,
                    constructor,
                    rift_core::ReferenceRole::Call,
                    work,
                )?;
                self.javascript_class_member(class, member, MemberMode::Instance, role, work)
            }
            StaticBindingKind::JavaScriptImport { .. } => {
                self.javascript_imported_member(file, binding, member, role, work)
            }
            StaticBindingKind::JavaScriptClassValue { .. } => self
                .javascript_binding_target(file, binding, role, work)
                .and_then(|target| self.javascript_object_member(target, member, role, work)),
            StaticBindingKind::Local => self
                .javascript_binding_target(file, binding, role, work)
                .and_then(|target| self.javascript_object_member(target, member, role, work))
                .or_else(|| {
                    if role == rift_core::ReferenceRole::Type {
                        return None;
                    }
                    self.javascript_destructured_name(file, binding, work)
                        .and_then(|owner| {
                            self.javascript_class_member(
                                owner,
                                member,
                                MemberMode::Instance,
                                role,
                                work,
                            )
                        })
                        .or_else(|| {
                            self.javascript_returned_member(file, binding, member, role, work)
                        })
                        .or_else(|| {
                            self.javascript_copied_member(file, binding, member, role, work)
                        })
                }),
            StaticBindingKind::JavaScriptRequire {
                module,
                export: None,
                require,
            } if self.builtin_require(file, require.start, work) => {
                let module = file.text(module)?;
                self.javascript_export(file, module, member, ModuleMode::CommonJs, role, work)
                    .or_else(|| {
                        self.javascript_module_value_member(
                            file, binding, module, member, role, work,
                        )
                    })
            }
            _ => None,
        };
        // The class of the value answers where nothing written for the variable does.
        written.or_else(|| self.javascript_value_member(file, binding, member, role, work))
    }

    /// The member of the class of the value that `binding` holds.
    fn javascript_value_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        member: &str,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let holds_value = matches!(
            binding.kind,
            StaticBindingKind::Local | StaticBindingKind::Shadow
        );
        if role == ReferenceRole::Type || !holds_value {
            return None;
        }
        let owner = self.javascript_value_class(file, binding.name, Some(member), work)?;
        self.javascript_class_member(owner, member, MemberMode::Instance, role, work)
    }

    /// The member of the value that the variable `binding` takes from another name, as in
    /// `const next = first`, read where the first name of the chain gives its value.
    fn javascript_copied_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        member: &'source str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let first = member.split('.').next()?.trim();
        let mut binding = binding;
        let mut origin = None;
        // A name met twice copies itself, which gives no value.
        let mut visited = BTreeSet::new();
        while let Some((name, source)) = self.javascript_copied_name(file, binding, work) {
            if !visited.insert(binding.name) || file.javascript_member_written(binding, first) {
                return None;
            }
            origin = Some(name);
            let Some(source) = source else {
                break;
            };
            binding = source;
        }
        let origin = origin?;
        self.javascript_named_member(file, file.text(origin)?, member, origin.start, role, work)
    }

    /// The name a variable is initialized with, and its binding, or none for `this`. A
    /// JavaScript variable that is written again holds no known value; a TypeScript one keeps
    /// the type of its initializer.
    fn javascript_copied_name(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<(ByteRange, Option<&'source StaticBinding>)> {
        if binding.kind != StaticBindingKind::Local
            || javascript_source(file.document.path.as_str())
                && file.javascript_binding_reassigned(binding)
        {
            return None;
        }
        let value = Self::javascript_alias_initializer(file.target_at(binding.name)?)?;
        if !file.takes_type_of(binding.name, value) {
            return None;
        }
        let name = file.text(value)?;
        if EcmaScriptKeyword::This.matches(name) {
            return Some((value, None));
        }
        let source = js_binding(
            file,
            &self.javascript,
            name,
            value.start,
            ReferenceRole::Read,
            work,
        )?;
        Some((value, Some(source)))
    }

    /// The declared type of the name an object literal initializer spreads last, when that
    /// literal initializes `binding`: the spread name's written type or the type its place
    /// as a callback parameter gives it. In TypeScript a `let` keeps the type of its
    /// initializer through later writes; in JavaScript a binding written again has none.
    fn javascript_spread_owner(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let spread = *file.spread_values.get(&binding.name)?;
        if javascript_source(file.document.path.as_str())
            && file.javascript_binding_written(binding, work)
        {
            return None;
        }
        let spread_binding = js_binding(
            file,
            &self.javascript,
            file.text(spread)?,
            spread.start,
            rift_core::ReferenceRole::Read,
            work,
        )?;
        match file
            .declared_types
            .get(&spread_binding.name)
            .copied()
            .flatten()
        {
            Some(annotation) => self.javascript_declared_type(file, annotation, work),
            None => self.javascript_callback_parameter(file, spread_binding, work),
        }
    }

    /// A member of a required module's value: `module.exports = name` with `name` an object
    /// declared in that module, or `module.exports = { ... }`.
    fn javascript_module_value_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        module: &'source str,
        member: &'source str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let exports = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        if let Some(value) = exports.resolve_module_value(file, module, role, work) {
            let owner = self.javascript_export_value(value, role, work)?;
            return self.javascript_object_member(owner, member, role, work);
        }
        if member.contains('.') {
            return None;
        }
        let supplied = exports.imported(file, module, work)?;
        self.javascript_commonjs_literal_member(file, binding, supplied, member, role, work)
    }

    /// Reads a checked direct export's property or calls the local function its settled pair
    /// names.
    fn javascript_commonjs_literal_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        supplied: &File<'source>,
        member: &str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !matches!(
            role,
            rift_core::ReferenceRole::Read | rift_core::ReferenceRole::Call
        ) || ShippedLanguage::of(file.document.facts.language())
            != Some(ShippedLanguage::JavaScript)
            || self.javascript.mode(supplied.document.path.as_str(), work) != ModuleMode::CommonJs
            || supplied.facts.has_javascript_module_syntax()
        {
            return None;
        }
        record_file(supplied.document.path.as_str());
        let literal = supplied.facts.commonjs_export()?.literal?;
        let owner = supplied.qualified_target(EcmaScriptKeyword::Default.as_str())?;
        if !EcmaScriptSymbolKind::Object.matches(owner.symbol.kind)
            || owner.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::Object.as_str())
            || owner.symbol.body_range != Some(literal)
        {
            return None;
        }
        // A new literal member can be used only while the selected receiver stays unchanged.
        let target =
            self.javascript_object_member(owner, member, rift_core::ReferenceRole::Call, work)?;
        if target.symbol.syntax_element_kind != Some(EcmaScriptNodeKind::Pair.as_str()) {
            return None;
        }
        let selected = if role == rift_core::ReferenceRole::Read {
            (javascript_final_pair(supplied, target, literal, work)
                || supplied.exported_pair_is_settled(target))
            .then_some(target)
        } else if file.javascript_binding_reassigned(binding) {
            None
        } else {
            self.javascript_final_pair_callable(supplied, target, literal, work)
        }?;
        self.javascript_direct_require_calls(file, supplied, member, work)
            .then_some(selected)
    }

    /// A whole-module binding can mutate the selected literal. Every such alias in the
    /// caller must stay inside direct named calls of known properties.
    fn javascript_direct_require_calls(
        &self,
        file: &File<'source>,
        supplied: &File<'source>,
        property: &str,
        work: &mut Work,
    ) -> bool {
        let exports = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let mut receiver_names = BTreeSet::new();
        let mut receiver_ranges = BTreeSet::new();
        let mut requires = BTreeSet::new();
        for binding in file.facts.bindings() {
            work.charge();
            let StaticBindingKind::JavaScriptRequire {
                module,
                export,
                require,
            } = binding.kind
            else {
                continue;
            };
            requires.insert(require);
            if export.is_some() {
                continue;
            }
            let Some(module) = file.text(module) else {
                return false;
            };
            if exports
                .imported(file, module, work)
                .is_none_or(|other| other.document.path != supplied.document.path)
            {
                continue;
            }
            let Some(name) = file.text(binding.name) else {
                return false;
            };
            if !self.builtin_require(file, require.start, work)
                || file.javascript_binding_reassigned(binding)
                || file.javascript_reassigned(name, Some(property))
            {
                return false;
            }
            receiver_names.insert(name);
            receiver_ranges.insert(binding.name);
        }
        file.javascript_closed_require_uses(
            &receiver_names,
            &receiver_ranges,
            &requires,
            |name| {
                if name == property {
                    return true;
                }
                // A different function may replace a member through its receiver.
                // Both calls must still refer to the checked literal.
                let receiver = EcmaScriptKeyword::This.as_str();
                !supplied.javascript_reassigned(receiver, Some(property))
                    && !supplied.javascript_reassigned(receiver, Some(name))
                    && supplied
                        .qualified_target(&rift_syntax::ecmascript_qualified_name(
                            EcmaScriptKeyword::Default.as_str(),
                            name,
                        ))
                        .is_some_and(|pair| {
                            pair.callable().is_some() && supplied.exported_pair_is_settled(pair)
                        })
            },
            work,
        )
    }

    fn javascript_imported_member(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        member: &'source str,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let StaticBindingKind::JavaScriptImport { module, export } = binding.kind else {
            return None;
        };
        let name = export
            .and_then(|range| file.text(range))
            .unwrap_or(EcmaScriptKeyword::Default.as_str());
        let resolver = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        };
        let specifier = file.text(module)?;
        let Some(export) = resolver.resolve(file, specifier, name, ModuleMode::Esm, role, work)
        else {
            // A class and a namespace of one name are no single export. A qualified type reads
            // the namespace.
            let namespace = (role == rift_core::ReferenceRole::Type)
                .then(|| self.typescript_imported_namespace(file, specifier, name, work))
                .flatten()?;
            return self.javascript_object_member(namespace, member, role, work);
        };
        match export {
            super::javascript_exports::ResolvedExport::Module(imported) => {
                let imported = self.files.place(imported.path.as_str())?;
                self.javascript_export_value(
                    resolver.resolve_file(imported, member, ModuleMode::Esm, role, work)?,
                    role,
                    work,
                )
            }
            value @ super::javascript_exports::ResolvedExport::Declaration { .. } => {
                let target = self.javascript_export_value(value, role, work)?;
                self.javascript_object_member(target, member, role, work)
            }
        }
    }

    pub(super) fn builtin_require(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> bool {
        self.builtin_commonjs_name(
            file,
            EcmaScriptWellKnownName::Require.as_str(),
            position,
            work,
        )
    }

    fn builtin_commonjs_name(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> bool {
        builtin_commonjs_name(file, &self.javascript, name, position, work)
    }

    fn javascript_commonjs_member(
        &self,
        file: &File<'source>,
        receiver: &str,
        member: &'source str,
        position: u64,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let name = match EcmaScriptWellKnownName::parse(receiver)? {
            EcmaScriptWellKnownName::Exports => member,
            EcmaScriptWellKnownName::Module => member
                .strip_prefix(EcmaScriptWellKnownName::Exports.as_str())
                .and_then(|tail| tail.strip_prefix('.'))?,
            _ => return None,
        };
        if !self.builtin_commonjs_name(file, receiver, position, work) {
            return None;
        }
        let export = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        }
        .resolve_file(file, name, ModuleMode::CommonJs, role, work)?;
        self.javascript_export_value(export, role, work)
    }

    /// The module `from` names by a written path.
    pub(super) fn edge_javascript_module(
        &self,
        from: &File<'source>,
        path: &str,
    ) -> Option<&File<'source>> {
        use super::javascript_exports::{module_file, typed_module};
        ShippedLanguage::of(from.document.facts.language())
            .is_some_and(ShippedLanguage::is_typescript)
            .then(|| typed_module(&self.files, &self.javascript, from, path))
            .flatten()
            .or_else(|| module_file(&self.files, &self.javascript, path, false))
    }

    pub(super) fn javascript_export(
        &self,
        from: &File<'source>,
        module: &'source str,
        name: &'source str,
        mode: ModuleMode,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let resolved = super::javascript_exports::Exports {
            files: &self.files,
            modes: &self.javascript,
            names: None,
        }
        .resolve(from, module, name, mode, role, work)?;
        self.javascript_export_value(resolved, role, work)
    }

    pub(super) fn javascript_export_value(
        &self,
        resolved: super::javascript_exports::ResolvedExport<'source>,
        role: rift_core::ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match resolved {
            super::javascript_exports::ResolvedExport::Declaration {
                target,
                member: Some(member),
            } if EcmaScriptSymbolKind::Class.matches(target.symbol.kind) => {
                self.javascript_class_member(target, member, MemberMode::Static, role, work)
            }
            super::javascript_exports::ResolvedExport::Declaration {
                target,
                member: Some(member),
            } => self.javascript_object_member(target, member, role, work),
            super::javascript_exports::ResolvedExport::Declaration {
                target,
                member: None,
            } => Some(target),
            super::javascript_exports::ResolvedExport::Module(_) => None,
        }
    }
}

/// Proves this written key is direct and no later property can replace it.
fn javascript_final_pair(
    file: &File<'_>,
    member: Target<'_>,
    object: ByteRange,
    work: &mut Work,
) -> bool {
    let Some(name) = member.symbol.name_range.and_then(|range| file.text(range)) else {
        return false;
    };
    if name != member.symbol.name {
        return false;
    }
    let Some(tail) = file
        .text(ByteRange {
            start: member.symbol.item_range.end,
            end: object.end,
        })
        .and_then(|tail| tail.strip_suffix('}'))
    else {
        return false;
    };
    let mut comma = false;
    tail.chars().all(|character| {
        work.charge();
        if character == ',' && !comma {
            comma = true;
            return true;
        }
        character.is_whitespace()
    })
}

impl File<'_> {
    pub(super) fn javascript_reassigned(&self, name: &str, member: Option<&str>) -> bool {
        self.assignments.names.contains(name)
            || member.is_some_and(|member| {
                self.assignments.unknown
                    || self
                        .assignments
                        .members
                        .contains(&(name, std::borrow::Cow::Borrowed(member)))
            })
    }

    /// Every reference to a checked receiver must be a direct named call.
    fn javascript_closed_require_uses(
        &self,
        names: &BTreeSet<&str>,
        receivers: &BTreeSet<ByteRange>,
        requires: &BTreeSet<ByteRange>,
        accepts: impl Fn(&str) -> bool,
        work: &mut Work,
    ) -> bool {
        for reference in self.facts.references() {
            work.charge();
            let range = reference.target;
            let Some(name) = self.text(range) else {
                return false;
            };
            // An unsupported use can acquire and mutate the same module value.
            if EcmaScriptWellKnownName::Require.matches(name) && !requires.contains(&range) {
                return false;
            }
            if !names.contains(name) {
                continue;
            }
            match self.binding(name, range.start, |_| true, work) {
                Binding::Found(other) if !receivers.contains(&other.name) => continue,
                Binding::Found(_) => {}
                _ => return false,
            }
            if !self
                .callbacks
                .has_named_member_call(range, |member| self.text(member).is_some_and(&accepts))
            {
                return false;
            }
        }
        true
    }
}

impl File<'_> {
    /// Whether an assignment writes `binding` with a value that may not be callable: a write
    /// of its name inside its scope that no inner binding of the same name takes, whose
    /// value is not a function written in place. A write whose binding is ambiguous counts.
    pub(super) fn javascript_binding_written(
        &self,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> bool {
        let Some(name) = self.text(binding.name) else {
            return true;
        };
        let Some(writes) = self.assignments.name_writes.get(name) else {
            return false;
        };
        let bindings = self.by_name.get(name).map_or(&[][..], Vec::as_slice);
        writes.iter().any(|&start| {
            // A function written in place keeps the binding callable (D35).
            if !binding.scope.contains(start) || self.function_writes.contains(&start) {
                return false;
            }
            // The innermost scope holding the write decides which binding it writes.
            let mut innermost: Option<rift_syntax::ByteRange> = None;
            let mut takes = false;
            for candidate in bindings {
                work.charge();
                if !candidate.scope.contains(start) {
                    continue;
                }
                match innermost {
                    Some(scope) if scope == candidate.scope => {
                        takes |= candidate.name == binding.name;
                    }
                    Some(scope) if !scope.encloses(candidate.scope) => {}
                    _ => {
                        innermost = Some(candidate.scope);
                        takes = candidate.name == binding.name;
                    }
                }
            }
            takes
        })
    }
}

impl File<'_> {
    /// Whether an assignment gives the member `member` of the object `binding` holds another
    /// value. A write through another variable of the same name counts too.
    pub(super) fn javascript_member_written(&self, binding: &StaticBinding, member: &str) -> bool {
        self.text(binding.name).is_none_or(|name| {
            self.assignments
                .members
                .contains(&(name, std::borrow::Cow::Borrowed(member)))
        })
    }

    /// Whether an assignment inside the scope of `binding` writes its name again. A
    /// write to an inner binding of the same name counts too: the check only refuses.
    pub(super) fn javascript_binding_reassigned(&self, binding: &StaticBinding) -> bool {
        self.text(binding.name)
            .and_then(|name| self.assignments.name_writes.get(name))
            .is_some_and(|writes| writes.iter().any(|&start| binding.scope.contains(start)))
    }
}

/// The members read one after the other from one start, as in `start.first?.second`.
pub(super) struct MemberChain<'source> {
    pub(super) root: ByteRange,
    pub(super) names: Vec<&'source str>,
    /// Whether the chain is written as names with dots between them and nothing else.
    plain: bool,
}

impl<'source> File<'source> {
    /// Whether the expression at `range` gives a value of its own: a call, or a form that
    /// selects a value.
    pub(super) fn javascript_holds_value(&self, range: ByteRange) -> bool {
        self.callbacks.is_call(range) || self.javascript_values().contains_key(&range)
    }

    /// The chain of the member expression at `range`; `None` when a key is computed.
    /// Parentheses and non-null assertions on the way keep the value they hold.
    pub(super) fn javascript_member_chain(
        &self,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<MemberChain<'source>> {
        use rift_syntax::{EcmaScriptToken, StaticValueKind};
        let mut names = Vec::new();
        let mut plain = true;
        let mut root = range;
        // Each step descends within the admitted syntax depth.
        loop {
            work.charge();
            if let Some(value) = self.javascript_values().get(&root) {
                if !matches!(
                    value.kind,
                    StaticValueKind::Parenthesized | StaticValueKind::NonNull
                ) {
                    break;
                }
                plain = false;
                root = value.value;
                continue;
            }
            let Some(member) = self.members.get(&root) else {
                break;
            };
            let member = (*member)?;
            let name = member.member?;
            let between = ByteRange {
                start: member.receiver.end,
                end: name.start,
            };
            plain &= self
                .text(between)
                .is_some_and(|text| EcmaScriptToken::Dot.matches(text.trim()));
            names.push(self.text(name)?);
            root = member.receiver;
        }
        names.reverse();
        Some(MemberChain { root, names, plain })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberMode {
    Instance,
    Static,
}

/// Whether `name` at `position` is the `CommonJS` builtin: the file runs as `CommonJS` and
/// no binding in scope takes the name.
pub(super) fn builtin_commonjs_name<'source>(
    file: &File<'source>,
    modes: &PackageModes<'source>,
    name: &str,
    position: u64,
    work: &mut Work,
) -> bool {
    (modes.mode(file.document.path.as_str(), work) == ModuleMode::CommonJs
        || typescript_commonjs(file.document.path.as_str()))
        && !file.blocked(position)
        && matches!(
            file.binding(name, position, |_| true, work),
            Binding::Missing
        )
        && !file.javascript_reassigned(name, None)
}

pub(super) fn js_binding<'source>(
    file: &File<'source>,
    modes: &PackageModes<'source>,
    name: &str,
    position: u64,
    role: rift_core::ReferenceRole,
    work: &mut Work,
) -> Option<&'source StaticBinding> {
    js_binding_for_use(file, modes, name, position, NameUse::Direct(role), work)
}

#[derive(Clone, Copy)]
enum NameUse {
    Direct(ReferenceRole),
    Member(ReferenceRole),
}

fn js_binding_for_use<'source>(
    file: &File<'source>,
    modes: &PackageModes<'source>,
    name: &str,
    position: u64,
    usage: NameUse,
    work: &mut Work,
) -> Option<&'source StaticBinding> {
    let role = match usage {
        NameUse::Direct(role) | NameUse::Member(role) => role,
    };
    if file.blocked(position) {
        return None;
    }
    let mut best: Option<&StaticBinding> = None;
    let mut ambiguous = false;
    let mut namespace_merge = false;
    let bound = file.innermost_bindings(
        name,
        position,
        work,
        |binding| {
            if binding.kind == StaticBindingKind::TypeScriptInference {
                return role == ReferenceRole::Type && binding.available_from <= position;
            }
            // A type a documentation comment imports names no value.
            if role != rift_core::ReferenceRole::Type
                && matches!(
                    binding.kind,
                    StaticBindingKind::JavaScriptTypeImport { .. }
                        | StaticBindingKind::JavaScriptTypeDeclaration
                )
            {
                return false;
            }
            let symbol = file.target_at(binding.name).map(|target| target.symbol);
            if role == rift_core::ReferenceRole::Type {
                let javascript = javascript_source(file.document.path.as_str());
                // A JavaScript type names a class value; a name bound by `require` can hold one.
                let required_value =
                    matches!(binding.kind, StaticBindingKind::JavaScriptRequire { .. })
                        && javascript;
                // A TypeScript function names no type: an interface of the same name does.
                required_value
                    || symbol.is_none_or(|symbol| {
                        !EcmaScriptSymbolKind::Variable.matches(symbol.kind)
                            && (javascript || !EcmaScriptSymbolKind::Function.matches(symbol.kind))
                    })
            } else {
                symbol.is_none_or(|symbol| {
                    !(EcmaScriptSymbolKind::Interface.matches(symbol.kind)
                        || EcmaScriptSymbolKind::TypeAlias.matches(symbol.kind))
                })
            }
        },
        |binding, first| {
            if first {
                best = Some(binding);
                ambiguous = false;
                namespace_merge = false;
            } else {
                // Repeated `var` declarations in one function declare one binding.
                // Lexical declarations bind in blocks, not in this function scope.
                let same_variable = best.is_some_and(|previous| {
                    shared_variable_binding(file, modes, previous, binding)
                });
                let namespace = (matches!(usage, NameUse::Member(ReferenceRole::Type))
                    && !namespace_merge)
                    .then(|| typescript_namespace_binding(file, best?, binding))
                    .flatten();
                ambiguous |= !same_variable && namespace.is_none();
                if let Some(namespace) = namespace {
                    best = Some(namespace);
                    namespace_merge = true;
                }
                if same_variable && binding.kind == StaticBindingKind::Shadow {
                    best = Some(binding);
                }
            }
        },
    );
    if !bound {
        return None;
    }
    let binding = best?;
    let deferred = modes
        .scopes_of(file)
        .and_then(|scopes| scopes.deferred.resolve(position, position.checked_add(1)?))
        .is_some_and(|function| !function.encloses(binding.name));
    let available =
        binding.available_from <= position || role == rift_core::ReferenceRole::Type || deferred;
    let written =
        role == rift_core::ReferenceRole::Call && file.javascript_binding_written(binding, work);
    (!ambiguous && available && !written).then_some(binding)
}

/// A qualified type reads the namespace contribution of a class or enum merged in its scope.
fn typescript_namespace_binding<'source>(
    file: &File<'source>,
    left: &'source StaticBinding,
    right: &'source StaticBinding,
) -> Option<&'source StaticBinding> {
    if !ShippedLanguage::of(file.document.facts.language())
        .is_some_and(ShippedLanguage::is_typescript)
        || left.kind != StaticBindingKind::Local
        || right.kind != StaticBindingKind::Local
        || left.scope != right.scope
    {
        return None;
    }
    let left_symbol = file.target_at(left.name)?.symbol;
    let right_symbol = file.target_at(right.name)?.symbol;
    let (namespace, typed) = match (
        EcmaScriptSymbolKind::parse(left_symbol.kind),
        EcmaScriptSymbolKind::parse(right_symbol.kind),
    ) {
        (
            Some(EcmaScriptSymbolKind::Namespace),
            Some(EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Enum),
        ) => (left, right_symbol),
        (
            Some(EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Enum),
            Some(EcmaScriptSymbolKind::Namespace),
        ) => (right, left_symbol),
        _ => return None,
    };
    let namespace_symbol = file.target_at(namespace.name)?.symbol;
    (namespace_symbol.qualified_name == typed.qualified_name
        && namespace_symbol.container == typed.container
        && (namespace_symbol.item_range.end <= typed.item_range.start
            || typed.item_range.end <= namespace_symbol.item_range.start))
        .then_some(namespace)
}

/// A parameter and `var`, or repeated `var`s, share a function or module binding.
fn shared_variable_binding(
    file: &File<'_>,
    modes: &PackageModes<'_>,
    previous: &StaticBinding,
    binding: &StaticBinding,
) -> bool {
    let symbol_at = |binding: &StaticBinding| {
        file.target_at(binding.name)
            .map(|target| target.symbol)
            .or_else(|| {
                let name = file.text(binding.name)?;
                [
                    &file.ecmascript_parameters,
                    &file.typescript_method_parameters,
                ]
                .into_iter()
                .find_map(|parameters| parameters.get(name)?.get(&binding.name))
                .map(|parameter| parameter.symbol)
                .or_else(|| {
                    [
                        &file.javascript_callback_parameters,
                        &file.javascript_callback_patterns,
                        &file.typescript_overload_parameters,
                        &file.javascript_method_parameters,
                        &file.scoped_javascript_parameters,
                        &file.javascript_shorthand_parameters,
                    ]
                    .into_iter()
                    .find_map(|parameters| parameters.get(&binding.name))
                    .map(|parameter| parameter.symbol)
                })
                .or_else(|| {
                    [
                        &file.javascript_wrapped_parameters,
                        &file.javascript_arrow_wrapped_parameters,
                        &file.javascript_destructured_parameters,
                        &file.typescript_destructured_parameters,
                    ]
                    .into_iter()
                    .find_map(|parameters| parameters.get(&binding.name).copied())
                })
            })
    };
    let local = |kind| matches!(kind, StaticBindingKind::Local | StaticBindingKind::Shadow);
    local(previous.kind)
        && local(binding.kind)
        && previous.scope == binding.scope
        && modes.scopes_of(file).is_some_and(|scopes| {
            usize::try_from(binding.scope.start)
                .ok()
                .zip(usize::try_from(binding.scope.end).ok())
                .is_some_and(|(start, end)| {
                    file.document
                        .source
                        .get(..start)
                        .is_some_and(|text| text.trim().is_empty())
                        && file
                            .document
                            .source
                            .get(end..)
                            .is_some_and(|text| text.trim().is_empty())
                })
                || scopes
                    .functions
                    .resolve(binding.scope.start, binding.scope.end)
                    == Some(&binding.scope)
                || scopes
                    .function_values
                    .resolve(binding.scope.start, binding.scope.end)
                    == Some(&binding.scope)
                || scopes
                    .callable(file, binding.scope.start, binding.scope.end)
                    .is_some_and(|symbol| symbol.item_range == binding.scope)
        })
        && symbol_at(previous)
            .zip(symbol_at(binding))
            .is_some_and(|(left, right)| {
                let variable = |symbol: &rift_syntax::SyntaxSymbol| {
                    EcmaScriptSymbolKind::Variable.matches(symbol.kind)
                        || symbol.is_ecmascript_parameter()
                };
                variable(left)
                    && variable(right)
                    && (EcmaScriptSymbolKind::Variable.matches(left.kind)
                        || EcmaScriptSymbolKind::Variable.matches(right.kind))
                    && left.qualified_name == right.qualified_name
            })
}

/// Whether a syntax facts language name is JavaScript or TypeScript.
pub(super) fn javascript_or_typescript(language: &rift_protocol::read::Language) -> bool {
    ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript)
}

/// Records that the answer depends on the configuration that owns the file `from`.
fn record_configuration(from: &str) {
    record_package(|| PackageQuestion::Configuration(from.into()));
}

#[cfg(test)]
mod manifest_tests {
    #[test]
    fn folder_manifest_1723_reads_typings_before_types() {
        for (manifest, types, main) in [
            (
                r#"{"types":"b.d.ts","typings":"a.d.ts"}"#,
                Some("a.d.ts"),
                None,
            ),
            (r#"{"typings":"","types":"b.d.ts"}"#, Some("b.d.ts"), None),
            (
                r#"{"typings":1,"types":null,"main":"c.js"}"#,
                None,
                Some("c.js"),
            ),
        ] {
            let manifest: super::Manifest = serde_json::from_str(manifest).expect("manifest");
            let folder = super::folder(Some(&manifest));
            assert_eq!(folder.types.as_deref(), types);
            assert_eq!(folder.main.as_deref(), main);
        }
    }
}
