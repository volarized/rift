use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolNamespace, parse_local_scope};
use rift_protocol::read::Language;
use rift_syntax::SyntaxLimits;

use super::{
    ArchiveMemberKind, ExactPackageInput, ExactPackageLimits, PackageImportRoot, PackageSource,
    RustTarget,
};

use crate::analyzer::module::CargoManifests;

/// Names of the files and folders directly in one folder of the tree a request reads: none
/// when the tree holds no such folder.
pub type FolderNames<'read> = dyn Fn(&str) -> Result<Vec<String>, RiftError> + 'read;

/// The files a request for the module sources of selected files names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedSources {
    /// The files that place the modules of the selected ones.
    Modules,
    /// These, and the files that declare or import the types which Rust implementations in
    /// the selected files write.
    ModulesAndTypes,
}

/// The tree the documents of one build are a part of. Their modules are placed in the
/// whole of it: a file's module can come from a file the build takes unchanged.
#[derive(Debug, Clone, Copy)]
pub struct ModuleTree<'input> {
    /// Every parsed file of the tree in path order: the files of the input.
    pub documents: &'input [&'input crate::IndexedFile],
    /// The publication the build takes the unchanged files from.
    pub base: &'input crate::WorkspaceSemantics,
}

/// The publications the static resolution of an overlay's whole tree follows.
#[derive(Debug, Clone, Copy)]
pub struct OverlaidResolution<'input> {
    /// The publication of the base, which the build is built after. It answers for every
    /// file the overlay does not.
    pub base: &'input crate::WorkspaceSemantics,
    /// The resolution of an earlier build of the overlay. The build takes over its recorded
    /// passes in place of the base's when it lies over the same base.
    pub earlier: Option<&'input crate::WorkspaceSemantics>,
}

#[derive(Clone, Copy)]
struct Cancellation<'a>(&'a (dyn Fn() -> bool + Sync));

impl std::fmt::Debug for Cancellation<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancellation")
    }
}

/// Captured namespace, selected sources, and metadata used to place logical declarations.
#[derive(Debug, Clone, Copy)]
pub struct ModulePlacementInput<'input> {
    cancellation: Option<Cancellation<'input>>,
    /// Sources already validated and placed by the unchanged base.
    shared_sources: usize,
    shared_bytes: u64,
    shared_tree: Option<&'input crate::WorkspaceSemantics>,
    pub(crate) package_cancellation: Option<&'input std::sync::atomic::AtomicBool>,
    namespace: &'input SymbolNamespace,
    release_version: Option<&'input str>,
    rust_configuration: Option<(&'input ProjectPath, &'input [&'input str])>,
    rust_target: Option<RustTarget>,
    language: &'input Language,
    files: &'input [PackageSource<'input>],
    context_sources: &'input [PackageSource<'input>],
    import_roots: &'input [PackageImportRoot],
    files_max: usize,
    bytes_max: u64,
    syntax: SyntaxLimits,
    library: Option<(PackageSource<'input>, PackageSource<'input>)>,
    modules: &'input [ModuleObservation<'input>],
    dependencies: &'input [super::PackageDependency<'input>],
    pub(crate) python_imports: &'input [(String, Vec<(String, String)>)],
    build_paths:
        Option<&'input BTreeMap<rift_protocol::read::ProjectPath, Option<ArchiveMemberKind>>>,
    resolution_paths: Option<&'input BTreeSet<ProjectPath>>,
    overlaid: Option<OverlaidResolution<'input>>,
    module_preparation: Option<&'input crate::WorkspaceSemantics>,
    typescript_resolution:
        Option<&'input Arc<crate::analyzer::module::typescript::ResolutionModes>>,
    cargo_manifests: Option<&'input Arc<CargoManifests>>,
    tree: Option<ModuleTree<'input>>,
    /// The bytes the recorded passes may take, where a test leaves them less room.
    #[cfg(test)]
    retained_bytes_max: Option<usize>,
}

impl<'input> ModulePlacementInput<'input> {
    /// Stops static resolution between files and discards the incomplete pass.
    #[must_use]
    pub fn with_cancellation(mut self, cancelled: &'input (dyn Fn() -> bool + Sync)) -> Self {
        self.cancellation = Some(Cancellation(cancelled));
        self
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancellation.is_some_and(|check| (check.0)())
            || self
                .package_cancellation
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Adds each project directory and its import names and distribution owners.
    /// An empty import name marks a declared distribution with unknown roots.
    #[must_use]
    pub const fn with_python_imports(
        mut self,
        imports: &'input [(String, Vec<(String, String)>)],
    ) -> Self {
        self.python_imports = imports;
        self
    }

    /// The identity key one of this input's sources stands under.
    pub(crate) fn source_identity(&self, source: PackageSource<'_>) -> rift_core::FileKey {
        source.release_identity(self.namespace, self.release_version.unwrap_or_default())
    }

    pub(super) fn from_package(input: &ExactPackageInput<'input>) -> Self {
        Self {
            namespace: input.namespace,
            release_version: Some(input.release_version),
            rust_configuration: input.rust_configuration,
            rust_target: input.rust_target,
            language: input.language,
            files: input.files,
            context_sources: input.context_sources,
            import_roots: input.import_roots,
            files_max: input.limits.files_max() as usize,
            bytes_max: input.limits.bytes_max(),
            syntax: input.limits.syntax(),
            library: input.library,
            modules: input.modules,
            package_cancellation: input.cancellation,
            dependencies: input.dependencies,
            python_imports: &[],
            build_paths: input.build_paths,
            cancellation: None,
            resolution_paths: None,
            overlaid: None,
            module_preparation: None,
            typescript_resolution: None,
            cargo_manifests: None,
            tree: None,
            shared_sources: 0,
            shared_bytes: 0,
            shared_tree: None,
            #[cfg(test)]
            retained_bytes_max: None,
        }
    }

    /// Accepts a fixed local namespace and its captured source and metadata inventory.
    ///
    /// The caller supplies the namespace from the selected root or accepted registration.
    /// Metadata and selected source bytes share the input count and byte bounds.
    ///
    /// # Errors
    /// Returns the existing input refusal for invalid scope, sources, or import roots.
    pub fn project(
        namespace: &'input SymbolNamespace,
        language: &'input Language,
        files: &'input [PackageSource<'input>],
        context_sources: &'input [PackageSource<'input>],
        import_roots: &'input [PackageImportRoot],
        limits: ExactPackageLimits,
    ) -> Result<Self, RiftError> {
        Self::workspace(
            namespace,
            language,
            files,
            context_sources,
            import_roots,
            (
                limits.files_max() as usize,
                limits.bytes_max(),
                limits.syntax(),
            ),
        )
    }

    /// Accepts captured local sources under the workspace count, byte, and syntax bounds.
    ///
    /// # Errors
    /// Returns the existing input refusal for invalid scope, sources, roots, or zero bounds.
    pub fn workspace(
        namespace: &'input SymbolNamespace,
        language: &'input Language,
        files: &'input [PackageSource<'input>],
        context_sources: &'input [PackageSource<'input>],
        import_roots: &'input [PackageImportRoot],
        bounds: (usize, u64, SyntaxLimits),
    ) -> Result<Self, RiftError> {
        let (files_max, bytes_max, syntax) = bounds;
        if files_max == 0 || bytes_max == 0 {
            return Err(invalid());
        }
        let scope = match namespace {
            SymbolNamespace::Local => "local".to_owned(),
            SymbolNamespace::NamedLocal { name } => {
                namespace.validate().map_err(|_| invalid())?;
                format!("local@{name}")
            }
            SymbolNamespace::ProfileLocal { .. } | SymbolNamespace::NamedProfileLocal { .. } => {
                namespace.local_scope().map_err(|_| invalid())?
            }
            _ => return Err(invalid()),
        };
        if parse_local_scope(&scope).map_err(|_| invalid())? != *namespace {
            return Err(invalid());
        }
        super::validate_source_count_at_bound(
            files.len().saturating_add(context_sources.len()),
            files_max,
        )?;
        let combined = files
            .iter()
            .chain(context_sources)
            .copied()
            .collect::<Vec<_>>();
        super::validate_source_bytes_and_units(&combined, bytes_max, |file| match file.physical {
            Some(_) => super::released_source_unit(namespace, file),
            None => rift_syntax::source_unit_for_path(file.path),
        })?;
        super::import_root::validate_roots(import_roots)?;
        super::import_root::validate_runtime_roots(namespace, language, files, import_roots)?;
        Ok(Self {
            namespace,
            release_version: None,
            rust_configuration: None,
            rust_target: RustTarget::host(),
            language,
            files,
            context_sources,
            import_roots,
            files_max,
            bytes_max,
            syntax,
            library: None,
            modules: &[],
            package_cancellation: None,
            dependencies: &[],
            python_imports: &[],
            build_paths: None,
            cancellation: None,
            resolution_paths: None,
            overlaid: None,
            module_preparation: None,
            typescript_resolution: None,
            cargo_manifests: None,
            tree: None,
            shared_sources: 0,
            shared_bytes: 0,
            shared_tree: None,
            #[cfg(test)]
            retained_bytes_max: None,
        })
    }

    /// Resolves the static uses of `paths` and leaves the other files to the publication this
    /// input is built after, retaining every source as lookup context.
    ///
    /// A file outside `paths` is left out only when the rows of every pass over it are known
    /// to be those of that publication: it holds the same record of the pass, or the record
    /// had no room and nothing the pass asked has changed. When neither is known, or a pass
    /// ran again since, the file is resolved here too.
    #[must_use]
    pub const fn with_resolution_paths(
        mut self,
        paths: Option<&'input BTreeSet<ProjectPath>>,
    ) -> Self {
        self.resolution_paths = paths;
        self
    }

    /// Resolves the input as the whole tree of an overlay. The files whose recorded passes
    /// are the base's own can be left to the base ([`Self::with_resolution_paths`]), and the
    /// publication can be the earlier one of the overlay's next build.
    #[must_use]
    pub const fn with_overlaid(mut self, overlaid: Option<OverlaidResolution<'input>>) -> Self {
        self.overlaid = overlaid;
        self
    }

    pub(crate) const fn overlaid(&self) -> Option<OverlaidResolution<'input>> {
        self.overlaid
    }

    /// Leaves the recorded passes of the build `maximum` bytes in place of the usual ones.
    #[cfg(test)]
    pub(crate) const fn with_retained_bytes_max(mut self, maximum: Option<usize>) -> Self {
        self.retained_bytes_max = maximum;
        self
    }

    #[cfg(test)]
    pub(crate) const fn retained_bytes_max(&self) -> Option<usize> {
        self.retained_bytes_max
    }

    /// Takes the prepared modules of `publication` as the first ones this input prepares
    /// from, before those of the publication it is built after. A preparation is kept only
    /// when every input it read is as it was, so an earlier publication of another tree
    /// answers no worse than the one the build follows.
    #[must_use]
    pub const fn with_module_preparation_of(
        mut self,
        publication: Option<&'input crate::WorkspaceSemantics>,
    ) -> Self {
        self.module_preparation = publication;
        self
    }

    pub(crate) const fn module_preparation(&self) -> Option<&'input crate::WorkspaceSemantics> {
        self.module_preparation
    }

    /// Places the documents of the build in `tree`, the files of this input. Without one
    /// the documents are the whole tree.
    #[must_use]
    pub const fn with_tree(mut self, tree: Option<ModuleTree<'input>>) -> Self {
        self.tree = tree;
        self
    }

    pub(crate) const fn tree(&self) -> Option<ModuleTree<'input>> {
        self.tree
    }

    pub(crate) const fn with_typescript_resolution(
        mut self,
        resolution: &'input Arc<crate::analyzer::module::typescript::ResolutionModes>,
    ) -> Self {
        self.typescript_resolution = Some(resolution);
        self
    }

    pub(crate) const fn typescript_resolution(
        &self,
    ) -> Option<&'input Arc<crate::analyzer::module::typescript::ResolutionModes>> {
        self.typescript_resolution
    }

    /// Takes the Cargo manifests of this input's sources from `manifests`.
    #[must_use]
    pub(crate) const fn with_cargo_manifests(
        mut self,
        manifests: &'input Arc<CargoManifests>,
    ) -> Self {
        self.cargo_manifests = Some(manifests);
        self
    }

    /// The Cargo manifests of this input's sources: those a publication holds, or else
    /// read from the sources.
    pub(crate) fn cargo_manifests(&self) -> Arc<CargoManifests> {
        self.cargo_manifests
            .map_or_else(|| CargoManifests::updated(None, self), Arc::clone)
    }

    pub(crate) fn resolves(&self, path: &ProjectPath) -> bool {
        self.resolution_paths
            .is_none_or(|paths| paths.contains(path))
    }

    /// Supplies the complete configuration flags captured for one selected Cargo manifest.
    ///
    /// The caller captures these flags with the same selected source build. An empty
    /// list establishes absent flags; other manifests retain unknown custom flags.
    ///
    /// # Errors
    /// Returns the input refusal for a missing manifest, malformed flags, or exceeded bounds.
    pub fn with_rust_configuration(
        mut self,
        manifest: &'input ProjectPath,
        flags: &'input [&'input str],
    ) -> Result<Self, RiftError> {
        let original = self
            .files
            .iter()
            .chain(self.context_sources)
            .find(|file| file.path() == manifest);
        self.validate_count(flags.len())?;
        let bytes = self
            .files
            .iter()
            .chain(self.context_sources)
            .try_fold(0_u64, |bytes, file| {
                counted_bytes(bytes, file.text().len(), self.bytes_max)
            })?;
        let _bytes = flags.iter().try_fold(bytes, |bytes, flag| {
            counted_bytes(bytes, flag.len(), self.bytes_max)
        })?;
        if ShippedLanguage::of(self.language) != Some(ShippedLanguage::Rust)
            || !(manifest.as_str() == "Cargo.toml" || manifest.as_str().ends_with("/Cargo.toml"))
            || original.is_none()
            || !crate::analyzer::module::rust_configuration_is_valid(flags)
        {
            return Err(invalid());
        }
        self.rust_configuration = Some((manifest, flags));
        Ok(self)
    }

    /// Selects the target whose predicates decide conditional Rust items.
    ///
    /// A local workspace starts with the host target and a package with
    /// [`RustTarget::PACKAGE`]. `None` keeps every target predicate unknown.
    #[must_use]
    pub const fn with_rust_target(mut self, target: Option<RustTarget>) -> Self {
        self.rust_target = target;
        self
    }

    pub(crate) const fn rust_target(self) -> Option<RustTarget> {
        self.rust_target
    }

    pub(crate) const fn rust_configuration(
        self,
    ) -> Option<(&'input ProjectPath, &'input [&'input str])> {
        self.rust_configuration
    }

    /// Adds dependency witnesses without copying their foreign objects.
    ///
    /// Each selector must occur in an original admitted Cargo manifest. Missing or
    /// conflicting target declarations remain unresolved during requested lookup.
    ///
    /// # Errors
    /// Returns the existing input refusal for invalid witnesses or exceeded bounds.
    pub fn with_dependencies(
        mut self,
        dependencies: &'input [super::PackageDependency<'input>],
    ) -> Result<Self, RiftError> {
        self.validate_count(dependencies.len())?;
        let mut names = BTreeSet::new();
        let mut sources = self
            .files
            .len()
            .checked_add(self.context_sources.len())
            .ok_or_else(invalid)?;
        let mut bytes = self
            .files
            .iter()
            .chain(self.context_sources)
            .try_fold(0_u64, |bytes, source| {
                counted_bytes(bytes, source.text.len(), self.bytes_max)
            })?;
        for dependency in dependencies {
            bytes = counted_bytes(bytes, dependency.name().len(), self.bytes_max)?;
            if !names.insert(dependency.name()) {
                return Err(invalid());
            }
            sources = sources
                .checked_add(dependency.sources().len())
                .ok_or_else(invalid)?;
            self.validate_count(sources)?;
            for source in dependency.sources() {
                bytes = counted_bytes(bytes, source.text().len(), self.bytes_max)?;
            }
            dependency.validate(&self)?;
        }
        self.dependencies = dependencies;
        Ok(self)
    }

    /// Borrowed admitted dependency publications, in caller order.
    #[must_use]
    pub const fn dependencies(self) -> &'input [super::PackageDependency<'input>] {
        self.dependencies
    }

    /// Adds selected module observations without combining their export conditions.
    ///
    /// Every source must match the admitted selected inventory. Observation strings
    /// share the source byte bound; references and conditions share the source count bound.
    /// Language helpers validate the supplied observation against captured metadata and syntax.
    ///
    /// # Errors
    /// Returns the existing input refusal for missing witnesses or exceeded bounds.
    pub fn with_modules(
        mut self,
        modules: &'input [ModuleObservation<'input>],
    ) -> Result<Self, RiftError> {
        validate_modules(&self, modules)?;
        self.modules = modules;
        Ok(self)
    }

    /// Selected module observations and their separate export conditions.
    #[must_use]
    pub const fn modules(self) -> &'input [ModuleObservation<'input>] {
        self.modules
    }

    /// Includes the inventory already admitted by the base in the same
    /// size bounds as newly supplied files.
    ///
    /// # Errors
    /// Returns the ordinary input refusal if the combined inventory is too large.
    pub fn with_shared_sources(mut self, count: usize, bytes: usize) -> Result<Self, RiftError> {
        self.shared_sources = count;
        self.shared_bytes = u64::try_from(bytes).map_err(|_| invalid())?;
        let count = self
            .files
            .len()
            .saturating_add(self.context_sources.len())
            .saturating_add(count);
        self.validate_count(count)?;
        self.files
            .iter()
            .chain(self.context_sources)
            .try_fold(self.shared_bytes, |total, file| {
                counted_bytes(total, file.text.len(), self.bytes_max)
            })?;
        Ok(self)
    }

    pub(crate) const fn with_shared_tree(
        mut self,
        base: &'input crate::WorkspaceSemantics,
    ) -> Self {
        self.shared_tree = Some(base);
        self
    }

    pub(crate) const fn shared_tree(&self) -> Option<&'input crate::WorkspaceSemantics> {
        self.shared_tree
    }

    pub(crate) const fn shared_sources(&self) -> usize {
        self.shared_sources
    }

    /// Adds captured build-path observations under the input count and byte bounds.
    ///
    /// An absent key is unknown. `None` records a verified missing path; other values
    /// retain the file type observed without following a symbolic link.
    ///
    /// # Errors
    /// Returns the existing input refusal for invalid paths or exceeded bounds.
    pub fn with_build_paths(
        mut self,
        paths: &'input BTreeMap<rift_protocol::read::ProjectPath, Option<ArchiveMemberKind>>,
    ) -> Result<Self, RiftError> {
        let count = self
            .files
            .len()
            .checked_add(self.context_sources.len())
            .and_then(|count| count.checked_add(self.shared_sources))
            .and_then(|count| count.checked_add(paths.len()))
            .ok_or_else(invalid)?;
        self.validate_count(count)?;
        let mut bytes = self
            .files
            .iter()
            .chain(self.context_sources)
            .try_fold(self.shared_bytes, |bytes, source| {
                counted_bytes(bytes, source.text.len(), self.bytes_max)
            })?;
        for path in paths.keys() {
            rift_core::ProjectPath::new(path.0.as_str()).map_err(|_| invalid())?;
            bytes = counted_bytes(bytes, path.0.len(), self.bytes_max)?;
        }
        self.build_paths = Some(paths);
        Ok(self)
    }

    /// Captures an explicitly selected non-test Cargo library acquisition.
    ///
    /// # Errors
    /// Returns the existing input refusal unless namespace, manifest, and library root
    /// match the original admitted sources and parsed library target.
    pub fn with_library(
        mut self,
        namespace: &SymbolNamespace,
        manifest: PackageSource<'input>,
        root: PackageSource<'input>,
    ) -> Result<Self, RiftError> {
        if namespace != self.namespace
            || ShippedLanguage::of(self.language) != Some(ShippedLanguage::Rust)
            || self.language.dialect.is_some()
        {
            return Err(invalid());
        }
        for (source, admitted) in [
            (
                manifest,
                self.files
                    .iter()
                    .chain(self.context_sources)
                    .find(|file| file.path == manifest.path),
            ),
            (root, self.files.iter().find(|file| file.path == root.path)),
        ] {
            let Some(admitted) = admitted else {
                return Err(invalid());
            };
            if source.text != admitted.text || source.physical != admitted.physical {
                return Err(invalid());
            }
        }
        let files = [root];
        let context = [manifest];
        let selected = ModulePlacementInput {
            files: &files,
            context_sources: &context,
            library: None,
            typescript_resolution: None,
            cargo_manifests: None,
            tree: None,
            ..self
        };
        if crate::analyzer::module::library(&selected)
            .is_none_or(|(path, _)| path != root.path.as_str())
        {
            return Err(invalid());
        }
        self.library = Some((manifest, root));
        Ok(self)
    }

    /// Explicitly selected non-test library sources, or unknown acquisition context.
    #[must_use]
    pub const fn library(self) -> Option<(PackageSource<'input>, PackageSource<'input>)> {
        self.library
    }

    /// Captured build-path observations, or no supplied observations.
    #[must_use]
    pub const fn build_paths(
        self,
    ) -> Option<&'input BTreeMap<rift_protocol::read::ProjectPath, Option<ArchiveMemberKind>>> {
        self.build_paths
    }

    /// Logical namespace selected before module placement.
    #[must_use]
    pub const fn namespace(self) -> &'input SymbolNamespace {
        self.namespace
    }

    /// Version of the package or runtime release the input analyzes; absent for a project.
    #[must_use]
    pub const fn release_version(self) -> Option<&'input str> {
        self.release_version
    }

    /// Language selected by the caller.
    #[must_use]
    pub const fn language(self) -> &'input Language {
        self.language
    }

    /// Captured selected source files.
    #[must_use]
    pub const fn files(self) -> &'input [PackageSource<'input>] {
        self.files
    }

    /// Captured metadata sources.
    #[must_use]
    pub const fn context_sources(self) -> &'input [PackageSource<'input>] {
        self.context_sources
    }

    /// Validated import roots.
    #[must_use]
    pub const fn import_roots(self) -> &'input [PackageImportRoot] {
        self.import_roots
    }

    /// Syntax bounds used for selected sources and captured metadata.
    #[must_use]
    pub const fn syntax(self) -> SyntaxLimits {
        self.syntax
    }

    /// Returns module sources and package entries needed by selected declarations.
    ///
    /// The supplied inventory contains paths from the same committed tree, and `names` lists
    /// its folders, where Cargo discovers the crate roots of a project. Returned paths
    /// request source witnesses; they do not establish object identities.
    ///
    /// # Errors
    /// Returns the existing input refusal when requested source paths exceed the input bound,
    /// and the error of a folder that cannot be listed.
    pub fn module_source_paths(
        self,
        documents: &[&crate::IndexedFile],
        (contains, names): (&dyn Fn(&str) -> bool, &FolderNames<'_>),
        selected: &std::collections::BTreeSet<rift_core::ProjectPath>,
        requested: RequestedSources,
    ) -> Result<std::collections::BTreeSet<rift_core::ProjectPath>, RiftError> {
        self.validate_count(documents.len())?;
        crate::analyzer::module::module_source_paths(
            &self,
            documents,
            (contains, names),
            (selected, requested),
            self.files_max,
        )
    }

    fn validate_count(self, observed: usize) -> Result<(), RiftError> {
        super::validate_source_count_at_bound(observed, self.files_max)
    }
}

/// One selected module observation with its original source witnesses.
#[derive(Debug, Clone, Copy)]
pub struct ModuleObservation<'input> {
    module: &'input str,
    implementation: PackageSource<'input>,
    declarations: &'input [PackageSource<'input>],
    export_conditions: &'input [&'input str],
}

impl<'input> ModuleObservation<'input> {
    /// Records one observation; `ModulePlacementInput::with_modules` validates its witnesses.
    #[must_use]
    pub const fn new(
        module: &'input str,
        implementation: PackageSource<'input>,
        declarations: &'input [PackageSource<'input>],
        export_conditions: &'input [&'input str],
    ) -> Self {
        Self {
            module,
            implementation,
            declarations,
            export_conditions,
        }
    }

    /// Module name supplied by the captured package or runtime policy.
    #[must_use]
    pub const fn module(self) -> &'input str {
        self.module
    }

    /// Selected implementation source.
    #[must_use]
    pub const fn implementation(self) -> PackageSource<'input> {
        self.implementation
    }

    /// Selected declaration sources.
    #[must_use]
    pub const fn declarations(self) -> &'input [PackageSource<'input>] {
        self.declarations
    }

    /// Conditions for this observation only.
    #[must_use]
    pub const fn export_conditions(self) -> &'input [&'input str] {
        self.export_conditions
    }
}

fn validate_modules(
    input: &ModulePlacementInput<'_>,
    modules: &[ModuleObservation<'_>],
) -> Result<(), RiftError> {
    input.validate_count(modules.len())?;
    let files = input
        .files
        .iter()
        .map(|source| (source.path, source))
        .collect::<BTreeMap<_, _>>();
    let mut references = 0_usize;
    let mut conditions = 0_usize;
    let mut bytes = input
        .files
        .iter()
        .chain(input.context_sources)
        .try_fold(0_u64, |bytes, source| {
            counted_bytes(bytes, source.text.len(), input.bytes_max)
        })?;
    for module in modules {
        bytes = counted_bytes(bytes, module.module.len(), input.bytes_max)?;
        crate::PackageAnalyzer::symbol_address(
            &(input.namespace.clone()),
            input.language,
            &rift_protocol::identity::SymbolPath::module_specifier(module.module, Vec::new()),
        )
        .map_err(|_| invalid())?;
        references = references
            .checked_add(1)
            .and_then(|count| count.checked_add(module.declarations.len()))
            .ok_or_else(invalid)?;
        conditions = conditions
            .checked_add(module.export_conditions.len())
            .ok_or_else(invalid)?;
        input.validate_count(references)?;
        input.validate_count(conditions)?;
        let mut selected = BTreeSet::new();
        for source in std::iter::once(&module.implementation).chain(module.declarations) {
            let admitted = files.get(source.path).ok_or_else(invalid)?;
            if !selected.insert(source.path)
                || source.text != admitted.text
                || source.physical != admitted.physical
            {
                return Err(invalid());
            }
        }
        let mut selected_conditions = BTreeSet::new();
        for condition in module.export_conditions {
            if condition.is_empty() || !selected_conditions.insert(condition) {
                return Err(invalid());
            }
            bytes = counted_bytes(bytes, condition.len(), input.bytes_max)?;
        }
    }
    Ok(())
}

fn counted_bytes(bytes: u64, length: usize, bytes_max: u64) -> Result<u64, RiftError> {
    let observed = bytes
        .checked_add(u64::try_from(length).unwrap_or(u64::MAX))
        .ok_or_else(|| {
            errors::analysis::package_input_too_many_bytes()
                .field("package_bytes_max")
                .bound(bytes_max)
                .observed(u64::MAX)
                .error()
        })?;
    if observed > bytes_max {
        return errors::analysis::package_input_too_many_bytes()
            .field("package_bytes_max")
            .bound(bytes_max)
            .observed(observed)
            .fail();
    }
    Ok(observed)
}

fn invalid() -> RiftError {
    errors::analysis::package_input_identity_invalid().error()
}

#[cfg(test)]
mod tests;
