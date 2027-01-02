//! Callees outside the project: the installed packages an outgoing walk finds them in, and
//! the callee a walk holds until the global API names the declaration at its position.
//!
//! A language engine names each callee by its file and the range of its name. A file below
//! the served tree maps to the project declaration holding that range. A file below an
//! installed package's root is one of the package's files: the local index holds no
//! declaration there, so the walk records the package, the file's path in it, and the
//! position, and the server asks the global API which declaration holds each position, once
//! per walk. The embedded ty engine names a Python standard library callee by its typeshed
//! stub, `vendored://stdlib/<path>`, which the global index holds as `stdlib/python` at
//! `<path>`.

use rift_protocol::language::ShippedLanguage;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lsp_types::{Position, Uri};
use rift_core::{PackageIdentity, ProjectPath};
use rift_dependency::{
    DependencyContext, InstallFolder, InstallLocation, LOCKFILE_BYTES_MAX,
    STANDARD_LIBRARY_MANAGER, StandardLibrary,
};
use rift_error::{ErrorContext, ErrorValue, RiftError, errors};
use rift_lsp::capabilities::PositionEncoding;
use rift_lsp::uri::{EngineAddress, EngineRoots, PackageRoot, TreeRoot};
use rift_protocol::read::{
    ExactKind, SourceAddress, SourceKind, SourceLocationKind, Symbol, SymbolAddress, SymbolOrigin,
};

use crate::engine::EnginePool;
use crate::read::ReadService;

/// The scheme and authority the embedded ty engine names a typeshed stub by, before the
/// stub's path below typeshed's `stdlib` folder.
const VENDORED_STDLIB_PREFIX: &str = "vendored://stdlib/";

/// The npm package whose `lib.*.d.ts` files declare the ECMAScript built-ins.
const TYPESCRIPT_PACKAGE: &str = "typescript";

/// The npm package manager name.
const NPM_MANAGER: &str = "npm";

/// The folder Node.js resolves a package name below, at every ancestor of the module
/// asking for it.
const NODE_MODULES_DIRECTORY_NAME: &str = "node_modules";

/// The manifest naming an npm package's version.
const PACKAGE_MANIFEST_FILE_NAME: &str = "package.json";

/// The installed packages an outgoing walk addresses a callee's file through.
///
/// Built from the dependency context's accepted install folders and the `typescript`
/// package a TypeScript engine runs. A package root nested in the
/// served tree, an install under `node_modules` or `.venv`, answers before the tree.
#[derive(Clone, Debug, Default)]
pub struct CalleeRoots {
    packages: Arc<[PackageRoot]>,
    registry_unresolved: bool,
}

impl CalleeRoots {
    /// Reads where this machine installed the packages `reads`' dependency context names,
    /// blocking.
    ///
    /// Each install folder becomes one root, and a folder below the root the index reads
    /// the tree by also becomes one below each engine's own spelling of the workspace
    /// root, since an engine names the files it reads by the root it was started at. An
    /// import folder also becomes a root below the folder its `site-packages` really
    /// stands in. A Cargo cache folder without an accepted defining registry remains
    /// unresolved. A TypeScript engine adds the `typescript` package its program resolves
    /// when an accepted install folder establishes its owner.
    ///
    /// The work is one directory listing per configured Rust cache and the default cache,
    /// one resolved path per `site-packages`, one program lookup and at most one ancestor
    /// walk per TypeScript engine, and one pass over the context's bounded install folders.
    #[must_use]
    pub fn read(reads: &ReadService, engines: &EnginePool) -> Self {
        let context: &DependencyContext = reads.dependency_context();
        let index_root = reads.index().root();
        let mut engine_roots: Vec<&Path> = engines
            .served_slots()
            .map(|(_, slot)| slot.workspace_root())
            .filter(|root| *root != index_root)
            .collect();
        engine_roots.sort_unstable();
        engine_roots.dedup();
        let spellings = RootSpellings {
            index_root,
            engine_roots: &engine_roots,
        };
        let registries = engine_registry_sources(engines);
        let mut packages: Vec<PackageRoot> = context
            .install_folders()
            .flat_map(|folder| folder_roots(folder, &registries, spellings))
            .chain(linked_import_roots(context.install_folders()))
            .collect();
        packages.extend(engine_typescript_roots(engines, &packages));
        let node = context
            .select_release(
                &StandardLibrary::Node.symbol_namespace().address_namespace(),
                None,
            )
            .ok()
            .flatten();
        if let Some(revision) = node
            && let rift_protocol::revision::RevisionPoint::Release(_, version) = revision.point()
        {
            place_node_types(&mut packages, version);
        }
        packages.sort_by(|left, right| root_order(left).cmp(&root_order(right)));
        packages.dedup();
        Self {
            packages: packages.into(),
            registry_unresolved: context.install_folders().any(|folder| {
                matches!(folder.location, InstallLocation::CargoRegistry(_))
                    && folder_roots(folder, &registries, spellings).is_empty()
            }),
        }
    }

    /// Roots holding `packages` alone, for a test that names its own.
    #[cfg(test)]
    pub(crate) fn from_packages(packages: Vec<PackageRoot>) -> Self {
        Self {
            packages: packages.into(),
            registry_unresolved: false,
        }
    }

    pub(crate) const fn registry_unresolved(&self) -> bool {
        self.registry_unresolved
    }

    /// Where `uri` points: a project file below one of `trees`, the first spelling
    /// holding it winning, or an installed package's file. `None` for a URI under no root.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a URI or root the rules refuse other than one falling
    /// outside every root.
    pub(crate) fn address(
        &self,
        trees: &[&Path],
        uri: &Uri,
    ) -> Result<Option<EngineAddress>, RiftError> {
        for tree in trees {
            let roots =
                EngineRoots::new(TreeRoot::new(tree)?).with_packages(Arc::clone(&self.packages));
            match roots.address(uri) {
                Ok(address) => return Ok(Some(address)),
                Err(error) if error.slug() == errors::lsp::uri_outside_root::SLUG => {}
                Err(error) => return error.fail(),
            }
        }
        Ok(None)
    }
    /// Captures a package or runtime target's admitted file and npm namespace manifest.
    ///
    /// # Errors
    /// Refuses an unadmitted source, changed owner, unreadable bytes or a file over the bound.
    pub fn capture_package_call(
        &self,
        callee: &PackageCallee,
        trees: &[&Path],
        bytes_max: u64,
    ) -> Result<(rift_lsp::uri::PackageFile, String, Option<String>), RiftError> {
        let unavailable = installed_source_unavailable;
        let file = self.package_file(callee, trees)?;
        let uri = callee.document().ok_or_else(unavailable)?;
        let relative = file.root().project_path(uri)?;
        let root = file
            .root()
            .filesystem_path()
            .canonicalize()
            .map_err(|_| unavailable())?;
        let (folder, name) = admitted_file(&root, relative.as_str())?;
        let text = capture_admitted_text(folder, name, bytes_max)?;
        let metadata = if matches!(callee.package(), CalleePackage::Installed(package) if package.manager == NPM_MANAGER)
        {
            Some(capture_admitted_text(
                &root,
                PACKAGE_MANIFEST_FILE_NAME,
                bytes_max,
            )?)
        } else {
            None
        };
        Ok((*file, text, metadata))
    }

    /// Captures a namespace source below the same admitted root as an engine target.
    ///
    /// # Errors
    /// Refuses a changed owner, escaped path, unreadable source or exceeded byte bound.
    pub fn capture_package_source(
        &self,
        callee: &PackageCallee,
        trees: &[&Path],
        path: &ProjectPath,
        bytes_max: u64,
    ) -> Result<String, RiftError> {
        let file = self.package_file(callee, trees)?;
        let root = file
            .root()
            .filesystem_path()
            .canonicalize()
            .map_err(|_| installed_source_unavailable())?;
        capture_admitted_text(&root, path.as_str(), bytes_max)
    }

    /// The stat records of `paths`, sources of `callee`'s package, in their order. Its own file
    /// is the one the engine named.
    ///
    /// # Errors
    /// Refuses a changed owner, an escaped path or a source that is no file.
    pub fn package_stats<'path>(
        &self,
        callee: &PackageCallee,
        trees: &[&Path],
        paths: impl IntoIterator<Item = &'path ProjectPath>,
    ) -> Result<Vec<rift_core::FileStat>, RiftError> {
        Ok(self
            .package_file_stats(callee, trees, paths)?
            .into_iter()
            .map(|(_, stat)| stat)
            .collect())
    }

    /// Captured stat records paired with the admitted physical paths, including an import's own file.
    ///
    /// # Errors
    /// Refuses the same paths as [`Self::package_stats`].
    pub fn package_file_stats<'path>(
        &self,
        callee: &PackageCallee,
        trees: &[&Path],
        paths: impl IntoIterator<Item = &'path ProjectPath>,
    ) -> Result<Vec<(PathBuf, rift_core::FileStat)>, RiftError> {
        let unavailable = installed_source_unavailable;
        let file = self.package_file(callee, trees)?;
        let uri = callee.document().ok_or_else(unavailable)?;
        let own = file.root().project_path(uri)?;
        let root = file
            .root()
            .filesystem_path()
            .canonicalize()
            .map_err(|_| unavailable())?;
        paths
            .into_iter()
            .map(|path| {
                let (folder, name) = if path == callee.path() {
                    admitted_file(&root, own.as_str())?
                } else {
                    (root.as_path(), path.as_str())
                };
                let (path, metadata) = admitted_path(folder, name)?;
                Ok((path, rift_core::FileStat::of(&metadata)))
            })
            .collect()
    }

    /// The one admitted root needed to read this target again, with no engine lookup.
    ///
    /// # Errors
    /// Refuses targets outside the accepted package roots.
    pub fn target_roots(&self, callee: &PackageCallee, trees: &[&Path]) -> Result<Self, RiftError> {
        let file = self.package_file(callee, trees)?;
        Ok(Self {
            packages: self
                .packages
                .iter()
                .filter(|root| root.root() == file.root() && root.origin() == file.origin())
                .cloned()
                .collect::<Vec<_>>()
                .into(),
            registry_unresolved: false,
        })
    }

    /// Retained material of the admitted roots, charging path storage in full.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.packages
            .iter()
            .fold(std::mem::size_of::<Self>(), |bytes, root| {
                bytes
                    .saturating_add(std::mem::size_of::<PackageRoot>())
                    .saturating_add(
                        root.root()
                            .filesystem_path()
                            .as_os_str()
                            .len()
                            .saturating_mul(2),
                    )
                    .saturating_add(rift_protocol::retained_bytes([root.origin()]))
            })
    }

    fn package_file(
        &self,
        callee: &PackageCallee,
        trees: &[&Path],
    ) -> Result<Box<rift_lsp::uri::PackageFile>, RiftError> {
        let unavailable = installed_source_unavailable;
        let uri = callee.document().ok_or_else(unavailable)?;
        let Some(EngineAddress::Package(file)) = self.address(trees, uri)? else {
            return Err(unavailable());
        };
        let origin = match callee.package() {
            CalleePackage::Installed(package) => rift_core::SourceLocation::Dependency {
                package: package.clone(),
            },
            CalleePackage::Runtime(runtime) => rift_core::SourceLocation::Stdlib {
                runtime: Some(runtime.clone()),
            },
            CalleePackage::StandardLibrary(_) => return Err(unavailable()),
        };
        if file.origin() != &origin || file.path() != callee.path() {
            return Err(unavailable());
        }
        Ok(file)
    }
}

fn installed_source_unavailable() -> RiftError {
    rift_error::errors::server::search_coverage_unavailable()
        .operation("installed dependency source")
        .error()
}

/// The folder and the name to read `relative` below `root` by, whose root can be the one file
/// of a package.
fn admitted_file<'path>(
    root: &'path Path,
    relative: &'path str,
) -> Result<(&'path Path, &'path str), RiftError> {
    if !relative.is_empty() || !root.is_file() {
        return Ok((root, relative));
    }
    root.parent()
        .zip(root.file_name().and_then(std::ffi::OsStr::to_str))
        .ok_or_else(installed_source_unavailable)
}

/// The real path of the file `relative` below `root`, and its metadata.
fn admitted_path(root: &Path, relative: &str) -> Result<(PathBuf, fs::Metadata), RiftError> {
    let unavailable = || installed_source_unavailable().with(ErrorContext::new("path", relative));
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|_| unavailable())?;
    if path == root || !path.starts_with(root) {
        return Err(unavailable());
    }
    let observed = fs::metadata(&path).map_err(|_| unavailable())?;
    if !observed.is_file() {
        return Err(unavailable());
    }
    Ok((path, observed))
}

/// The text of `relative` below `root`. Every refusal names the file, and one over the byte
/// bound names its size and the bound.
fn capture_admitted_text(root: &Path, relative: &str, bytes_max: u64) -> Result<String, RiftError> {
    let unavailable = || installed_source_unavailable().with(ErrorContext::new("path", relative));
    let too_large = |bytes: u64| {
        unavailable()
            .with(ErrorContext::new(
                "source_bytes",
                ErrorValue::unsigned(bytes),
            ))
            .with(ErrorContext::new(
                "source_bytes_max",
                ErrorValue::unsigned(bytes_max),
            ))
    };
    let (path, observed) = admitted_path(root, relative)?;
    if observed.len() > bytes_max {
        return Err(too_large(observed.len()));
    }
    let mut bytes = Vec::new();
    let source = fs::File::open(&path).map_err(|_| unavailable())?;
    if !source.metadata().map_err(|_| unavailable())?.is_file() {
        return Err(unavailable());
    }
    source
        .take(bytes_max.checked_add(1).ok_or_else(unavailable)?)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())?;
    let length = u64::try_from(bytes.len()).map_err(|_| unavailable())?;
    if length > bytes_max {
        return Err(too_large(length));
    }
    let read = root.join(relative).canonicalize();
    if read.map_err(|_| unavailable())? != path {
        return Err(unavailable());
    }
    rift_core::source_text::decode(&path, &bytes)
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| unavailable())
}

/// The order source roots keep: root, then defining origin.
fn root_order(root: &PackageRoot) -> (&TreeRoot, &rift_protocol::read::SourceLocation) {
    (root.root(), root.origin())
}

/// The spellings one workspace root takes: the one the index reads the tree by, and each
/// one an engine was started at.
#[derive(Clone, Copy)]
struct RootSpellings<'roots> {
    index_root: &'roots Path,
    engine_roots: &'roots [&'roots Path],
}

impl RootSpellings<'_> {
    /// `folder`, then the same folder below each engine's spelling when it lies below the
    /// index root.
    fn of(self, folder: &Path) -> Vec<PathBuf> {
        let mut spelled = vec![folder.to_path_buf()];
        if let Ok(below) = folder.strip_prefix(self.index_root) {
            spelled.extend(self.engine_roots.iter().map(|root| root.join(below)));
        }
        spelled
    }
}

fn node_types(package: &PackageIdentity) -> bool {
    package.manager == NPM_MANAGER && package.name == "@types/node"
}

/// Only the context's exact Node release can own these ambient declarations.
/// The npm version identifies the type package, not the runtime.
fn place_node_types(roots: &mut [PackageRoot], version: &str) {
    for root in roots {
        if matches!(root.origin(), rift_core::SourceLocation::Dependency { package } if node_types(package))
        {
            *root = PackageRoot::with_origin(
                root.root().clone(),
                rift_core::SourceLocation::Stdlib {
                    runtime: Some(rift_protocol::read::RuntimeIdentity {
                        runtime: StandardLibrary::Node.runtime().to_owned(),
                        version: version.to_owned(),
                    }),
                },
            );
        }
    }
}

/// The package roots an accepted install folder names, one per spelling.
fn folder_roots(
    folder: &InstallFolder,
    registries: &[PathBuf],
    spellings: RootSpellings<'_>,
) -> Vec<PackageRoot> {
    let origin = &folder.origin;
    match &folder.location {
        InstallLocation::Path(path) => spellings
            .of(path)
            .iter()
            .filter_map(|spelled| TreeRoot::new(spelled).ok())
            .map(|root| PackageRoot::with_origin(root, origin.clone()))
            .collect(),
        InstallLocation::ImportRoot {
            site_packages,
            root,
        } => {
            let Ok(within) = ProjectPath::new(root.as_str()) else {
                return Vec::new();
            };
            spellings
                .of(site_packages)
                .iter()
                .filter_map(|spelled| TreeRoot::new(spelled).ok())
                .map(|base| PackageRoot::within_origin(&base, within.clone(), origin.clone()))
                .collect()
        }
        InstallLocation::CargoRegistry(directory) => {
            let rift_core::SourceLocation::Dependency { package } = &origin else {
                return Vec::new();
            };
            // The dependency context accepts this owner from the lockfile's registry
            // endpoint. The cache spelling must independently name that same endpoint.
            if package.manager != "cargo"
                || package.registry != "crates.io"
                || directory != &format!("{}-{}", package.name, package.version)
            {
                return Vec::new();
            }
            registries
                .iter()
                .filter(|root| crates_io_source(root))
                .flat_map(|root| spellings.of(&root.join(directory)))
                .filter_map(|root| TreeRoot::new(&root).ok())
                .map(|root| PackageRoot::with_origin(root, origin.clone()))
                .collect()
        }
    }
}

/// The import folders of `folders` below the real folder their `site-packages` stands in,
/// each `site-packages` resolved once.
///
/// A worktree often links its `.venv` to the one of the main checkout, and the embedded ty
/// engine names an installed file by its real path. An environment that no link leads to
/// repeats the roots [`folder_roots`] already names, and one that does not resolve adds none.
fn linked_import_roots<'folder>(
    folders: impl Iterator<Item = &'folder InstallFolder>,
) -> Vec<PackageRoot> {
    let mut resolved: BTreeMap<&Path, Option<TreeRoot>> = BTreeMap::new();
    folders
        .filter_map(|folder| {
            let InstallLocation::ImportRoot {
                site_packages,
                root,
            } = &folder.location
            else {
                return None;
            };
            let base = resolved
                .entry(site_packages.as_path())
                .or_insert_with(|| TreeRoot::new(&site_packages.canonicalize().ok()?).ok())
                .as_ref()?;
            let within = ProjectPath::new(root.as_str()).ok()?;
            let origin = folder.origin.clone();
            Some(PackageRoot::within_origin(base, within, origin))
        })
        .collect()
}

/// Cargo's crates.io source directory, directly below `registry/src`.
fn crates_io_source(root: &Path) -> bool {
    root.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("src"))
        && root
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            == Some(std::ffi::OsStr::new("registry"))
        && root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|name| name.strip_prefix("index.crates.io-"))
            .is_some_and(|hash| {
                hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
}

/// Rust engines may select a different Cargo cache in their accepted environment.
fn engine_registry_sources(engines: &EnginePool) -> Vec<PathBuf> {
    let mut sources = registry_sources(cargo_home().as_deref());
    for (_, slot) in engines.served_slots().filter(|(language, _)| {
        ShippedLanguage::from_identity_segment(language) == Some(ShippedLanguage::Rust)
    }) {
        if let Some(home) = slot.configuration().environment.get("CARGO_HOME") {
            let home = Path::new(home);
            let home = if home.is_absolute() {
                home.to_path_buf()
            } else {
                slot.workspace_root().join(home)
            };
            sources.extend(registry_sources(Some(&home)));
        }
    }
    sources.sort();
    sources.dedup();
    registry_spellings(sources)
}

/// Retains the configured and canonical spelling of each registry root.
fn registry_spellings(sources: Vec<PathBuf>) -> Vec<PathBuf> {
    let canonical = sources
        .iter()
        .filter_map(|source| source.canonicalize().ok())
        .collect::<Vec<_>>();
    let mut spellings = sources;
    spellings.extend(canonical);
    spellings.sort();
    spellings.dedup();
    spellings
}

/// `$CARGO_HOME`, or `.cargo` below the home folder when it is unset, as Cargo reads it.
fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")))
}

/// The registry source folders below `cargo_home`, in name order. Cargo unpacks a registry package below one per registry,
/// `registry/src/index.crates.io-<hash>` for crates.io.
fn registry_sources(cargo_home: Option<&Path>) -> Vec<PathBuf> {
    let Some(sources) = cargo_home.map(|home| home.join("registry").join("src")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&sources) else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    folders
}

/// The `typescript` package each engine serving JavaScript or TypeScript runs, as a root.
///
/// typescript-language-server answers from the workspace's own `typescript` when that
/// package ships a server, and from the one its own program resolves otherwise, such as
/// 5.9.3 beside a workspace pinning 7.0.2. The workspace's copy is an install folder the
/// context already names; this names the other.
fn engine_typescript_roots(engines: &EnginePool, known: &[PackageRoot]) -> Vec<PackageRoot> {
    engines
        .served_slots()
        .filter(|(language, _)| {
            StandardLibrary::for_language(language) == Some(StandardLibrary::Node)
        })
        .filter_map(|(_, slot)| {
            let command = slot.configuration().command.as_ref()?;
            let search_path = slot
                .configuration()
                .environment
                .get("PATH")
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os("PATH"));
            let program =
                which::which_in(command.program(), search_path, slot.workspace_root()).ok()?;
            node_package_root(&fs::canonicalize(program).ok()?, TYPESCRIPT_PACKAGE, known)
        })
        .collect()
}

/// The package `name` Node.js resolves for a module at `module`: the first
/// `node_modules/<name>` among `known` whose `package.json` names the known version, over
/// the module's ancestors. The walk is bounded by the module path's own depth, and only the
/// manifest of a known package is read.
fn node_package_root(module: &Path, name: &str, known: &[PackageRoot]) -> Option<PackageRoot> {
    module.ancestors().skip(1).find_map(|folder| {
        let package = folder.join(NODE_MODULES_DIRECTORY_NAME).join(name);
        let root = TreeRoot::new(&package).ok()?;
        let mut installed = known
            .iter()
            .filter_map(|candidate| match candidate.origin() {
                rift_core::SourceLocation::Dependency { package }
                    if candidate.root() == &root
                        && package.manager == NPM_MANAGER
                        && package.name == name =>
                {
                    Some((candidate, &package.version))
                }
                _ => None,
            })
            .peekable();
        installed.peek()?;
        let version = package_version(&package.join(PACKAGE_MANIFEST_FILE_NAME))?;
        installed
            .find(|(_, known_version)| **known_version == version)
            .map(|(candidate, _)| candidate.clone())
    })
}

/// The `version` one `package.json` names, when it is a regular file of at most
/// [`LOCKFILE_BYTES_MAX`] bytes naming one.
fn package_version(manifest: &Path) -> Option<String> {
    // Asked before the file is opened: opening a named pipe waits for its writer.
    let observed = fs::metadata(manifest).ok()?;
    if !observed.is_file() || observed.len() > LOCKFILE_BYTES_MAX {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(manifest)
        .ok()?
        .take(LOCKFILE_BYTES_MAX)
        .read_to_end(&mut bytes)
        .ok()?;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = manifest.get("version")?.as_str()?;
    (!version.is_empty()).then(|| version.to_owned())
}

/// The package a callee sits in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CalleePackage {
    /// An installed package, at the exact version its install folder names.
    Installed(PackageIdentity),
    /// An exact runtime or compiler release holding the callee.
    Runtime(rift_protocol::read::RuntimeIdentity),
    /// A standard library whose release the global API resolves from the context's
    /// requirement: Python's, whose typeshed stubs every supported release shares.
    StandardLibrary(StandardLibrary),
}

impl CalleePackage {
    /// The package manager the callee's package belongs to.
    #[must_use]
    pub fn manager(&self) -> &str {
        match self {
            Self::Installed(package) => &package.manager,
            Self::Runtime(_) | Self::StandardLibrary(_) => STANDARD_LIBRARY_MANAGER,
        }
    }

    /// The package's name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Installed(package) => &package.name,
            Self::Runtime(runtime) => &runtime.runtime,
            Self::StandardLibrary(library) => library.name(),
        }
    }

    /// The identity owner of the callee's declarations; `None` for invalid coordinates.
    #[must_use]
    pub fn namespace(&self) -> Option<rift_protocol::identity::SymbolNamespace> {
        match self {
            Self::Installed(package) => package.namespace().ok(),
            Self::Runtime(runtime) => runtime.namespace().ok(),
            Self::StandardLibrary(library) => {
                Some(rift_protocol::identity::SymbolNamespace::Runtime {
                    runtime: library.runtime().to_owned(),
                })
            }
        }
    }
}

/// One callee a walk found in a package file, waiting for the global API to name the
/// declaration at its position.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageCallee {
    provider: rift_protocol::read::EdgeProvider,
    caller: SymbolAddress,
    package: CalleePackage,
    path: ProjectPath,
    position: Position,
    encoding: PositionEncoding,
    name: String,
    captured_source: Option<Arc<CapturedStub>>,
    document: Option<Arc<Uri>>,
}

#[derive(Debug, PartialEq)]
struct CapturedStub {
    source: Arc<str>,
    environments: BTreeMap<PathBuf, PathBuf>,
}

/// The declaration the global API named at one package callee's position.
#[derive(Clone, Debug, PartialEq)]
pub struct CalleeDeclaration {
    /// The declaration's identity, the one `symbols` reads under `scope: "global"`.
    pub id: SymbolAddress,
    /// What the declaration is in its provider's vocabulary, as package analysis stored
    /// it, such as `function`.
    pub kind: ExactKind,
    /// The defining package or runtime release holding the declaration.
    pub origin: rift_core::SourceLocation,
    /// The release of the declaration's own owner that `fqdn` answers in.
    pub revision: rift_protocol::revision::Revision,
    /// Exact declaration span when the position read established one.
    pub target_source: Option<rift_protocol::read::SourceUnitSpan>,
    /// Origin selected for the logical declaration's package release.
    pub target_origin: Option<rift_protocol::identity::ReleaseOrigin>,
}

impl PackageCallee {
    /// Bytes retained by the callee, charging shared text and document names in full.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let package = match &self.package {
            CalleePackage::Installed(package) => rift_protocol::retained_bytes([package]),
            CalleePackage::Runtime(runtime) => rift_protocol::retained_bytes([runtime]),
            CalleePackage::StandardLibrary(_) => 0,
        };
        [
            std::mem::size_of::<Self>(),
            package,
            rift_protocol::retained_bytes([&self.caller]),
            self.name.capacity(),
            self.path.as_str().len(),
            self.captured_source.as_ref().map_or(0, |stub| {
                stub.environments.iter().fold(
                    stub.source.len()
                        + std::mem::size_of::<CapturedStub>()
                        + rift_protocol::btree_material_bytes::<PathBuf, PathBuf>(
                            stub.environments.len(),
                        ),
                    |bytes, (root, environment)| {
                        bytes
                            .saturating_add(root.capacity())
                            .saturating_add(environment.capacity())
                    },
                )
            }),
            self.document.as_ref().map_or(0, |uri| uri.as_str().len()),
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
    }

    /// Which analysis produced this call.
    #[must_use]
    pub const fn edge_provider(&self) -> rift_protocol::read::EdgeProvider {
        self.provider
    }

    /// The original document addressed by this engine result, when observed.
    #[must_use]
    pub fn document(&self) -> Option<&Uri> {
        self.document.as_deref()
    }

    /// A Node release identifies the runtime, but cannot establish the bytes of its
    /// independently installed declaration package.
    #[must_use]
    pub fn needs_installed_position(&self) -> bool {
        matches!(self.package(), CalleePackage::Runtime(runtime) if runtime.runtime == StandardLibrary::Node.runtime())
            && [".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|suffix| self.path().as_str().ends_with(suffix))
    }

    /// Complete embedded stub bytes held with the observed runtime owner.
    #[must_use]
    pub fn captured_source(&self) -> Option<&str> {
        self.captured_source
            .as_ref()
            .map(|stub| stub.source.as_ref())
    }

    /// The environment that supplied this tree's captured Python stub.
    #[must_use]
    pub fn captured_environment(&self, tree: &Path) -> Option<&Path> {
        self.captured_source
            .as_ref()?
            .environments
            .get(tree)
            .map(PathBuf::as_path)
    }

    /// Whether the project's selected Python runtime still names this embedded stub.
    /// The stub is immutable during a server process. The environment can change between reads.
    #[must_use]
    pub fn captured_source_is_current(&self, tree: &Path) -> bool {
        let (Some(environment), CalleePackage::Runtime(expected)) =
            (self.captured_environment(tree), self.package())
        else {
            return false;
        };
        let mut inputs = crate::dependency::FilesystemInputs::new(
            crate::dependency::ResolutionPolicy::default(),
        );
        rift_dependency::python_environment_runtime(environment, &mut inputs).as_ref()
            == Some(expected)
    }

    /// The package holding the callee.
    #[must_use]
    pub const fn package(&self) -> &CalleePackage {
        &self.package
    }

    /// The observed declaration position converted against captured exact bytes.
    ///
    /// # Errors
    /// Refuses a position outside the captured source.
    pub fn byte_offset(&self, text: &str) -> Result<usize, RiftError> {
        rift_lsp::position::LineIndex::new(text).byte_offset(self.encoding, self.position)
    }

    /// The callee's file, below the package's root, such as `src/lib.rs`.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// The start of the callee's name in its file, counted in [`Self::encoding`].
    #[must_use]
    pub const fn position(&self) -> Position {
        self.position
    }

    /// How the engine that named the callee counts characters within a line.
    #[must_use]
    pub const fn encoding(&self) -> PositionEncoding {
        self.encoding
    }

    /// The declaration whose call the engine named.
    pub(crate) const fn caller(&self) -> &SymbolAddress {
        &self.caller
    }

    /// The symbol a walk's hit for this callee carries, once the global API named its
    /// `declaration`: the name is the engine's, and the kind the one package analysis
    /// stored, as every other hit carries its provider's kind. The logical origin comes
    /// from the canonical identity at its answered release. A mapped stub keeps its physical
    /// declaration origin separately for source reads. `None` for an invalid or local
    /// identity, or a release of another owner.
    pub(crate) fn symbol(&self, declaration: &CalleeDeclaration) -> Option<Symbol> {
        let CalleeDeclaration {
            id,
            kind,
            origin: _,
            revision,
            target_origin,
            ..
        } = declaration;
        let parsed = rift_protocol::identity::SymbolAddress::parse(id.as_str()).ok()?;
        let language = parsed.language().clone();
        let rift_protocol::revision::RevisionPoint::Release(owner, version) = revision.point()
        else {
            return None;
        };
        let version = version.to_owned();
        let origin = match owner {
            rift_protocol::identity::SymbolNamespace::Package { manager, name, .. } => {
                let registry = target_origin.as_ref()?.registry()?;
                SymbolOrigin {
                    location: Some(SourceLocationKind::Dependency),
                    package: Some(PackageIdentity {
                        manager: manager.clone(),
                        registry: registry.as_str().to_owned(),
                        name: name.clone(),
                        version,
                    }),
                    runtime: None,
                    source_kind: SourceKind::Authored,
                }
            }
            rift_protocol::identity::SymbolNamespace::Runtime { runtime } => SymbolOrigin {
                location: Some(SourceLocationKind::Stdlib),
                package: None,
                runtime: Some(rift_protocol::read::RuntimeIdentity {
                    runtime: runtime.clone(),
                    version,
                }),
                source_kind: SourceKind::Authored,
            },
            _ => return None,
        };
        Some(Symbol {
            fqdn: Some(id.clone()),
            registry: origin.package.as_ref().and_then(|package| {
                rift_protocol::identity::Registry::parse(&package.registry).ok()
            }),
            kind: kind.clone(),
            language,
            name: self.name.clone(),
            kinds: Vec::new(),
            origin,
            container: None,
            modifiers: Vec::new(),
            visibility: None,
            types: Vec::new(),
            signatures: Vec::new(),
            documentation: Vec::new(),
            extensions: rift_protocol::read::Extensions::default(),
            document_local: false,
        })
    }

    /// The source unit of the callee's file in its defining origin.
    pub(crate) fn unit(&self, origin: &rift_core::SourceLocation) -> Option<SourceAddress> {
        rift_core::SourceUnitId::for_origin(origin, &self.path)
            .ok()
            .map(|unit| unit.address())
    }
}

/// One callee's file and name as the engine named them.
#[derive(Clone, Copy)]
pub(crate) struct NamedCallee<'call> {
    pub(crate) provider: rift_protocol::read::EdgeProvider,
    pub(crate) uri: &'call Uri,
    pub(crate) name: &'call str,
    pub(crate) position: Position,
    pub(crate) encoding: PositionEncoding,
}

/// Where one callee's file stands.
pub(crate) enum CalleeFile {
    /// A file below the served tree.
    Project(rift_core::ProjectPath),
    /// A package's file, held until the global API names the declaration.
    Package(PackageCallee),
    /// A file under no root, or a scheme no root reads.
    Unaddressed,
}

/// Classifies one callee's file: a typeshed stub the embedded engine names, a file below
/// the served tree or an installed package's root, or neither.
///
/// # Errors
///
/// Returns [`RiftError`] for a `file` URI the rules refuse other than one outside every
/// root.
pub(crate) fn callee_file(
    roots: &CalleeRoots,
    trees: &[&Path],
    caller: &SymbolAddress,
    call: NamedCallee<'_>,
) -> Result<CalleeFile, RiftError> {
    let held = |package: CalleePackage, path: ProjectPath| {
        CalleeFile::Package(PackageCallee {
            provider: call.provider,
            caller: caller.clone(),
            package,
            path,
            position: call.position,
            encoding: call.encoding,
            name: call.name.to_owned(),
            captured_source: None,
            document: Some(Arc::new(call.uri.clone())),
        })
    };
    if let Some(stub) = call.uri.as_str().strip_prefix(VENDORED_STDLIB_PREFIX) {
        if let Ok(path) = ProjectPath::new(stub) {
            let mut captures = trees.iter().filter_map(|root| {
                let (runtime, source, environment) =
                    crate::embedded::python_standard_library(root, &path)?;
                Some((runtime, source, (*root).to_path_buf(), environment))
            });
            if let Some((runtime, source, root, environment)) = captures.next() {
                let mut environments = BTreeMap::from([(root, environment)]);
                for (other, text, root, environment) in captures {
                    if other != runtime || text != source {
                        return Ok(CalleeFile::Unaddressed);
                    }
                    environments.insert(root, environment);
                }
                if let CalleeFile::Package(mut callee) = held(CalleePackage::Runtime(runtime), path)
                {
                    callee.captured_source = Some(Arc::new(CapturedStub {
                        source,
                        environments,
                    }));
                    return Ok(CalleeFile::Package(callee));
                }
            }
        }
        return Ok(
            ProjectPath::new(stub).map_or(CalleeFile::Unaddressed, |path| {
                held(
                    CalleePackage::StandardLibrary(StandardLibrary::Python),
                    path,
                )
            }),
        );
    }
    let file_scheme = call
        .uri
        .scheme()
        .is_some_and(|scheme| scheme.as_str().eq_ignore_ascii_case("file"));
    if !file_scheme {
        return Ok(CalleeFile::Unaddressed);
    }
    Ok(match roots.address(trees, call.uri)? {
        Some(EngineAddress::Project(path))
            if path.as_str().starts_with("node_modules/@types/node/")
                || path.as_str().contains("/node_modules/@types/node/") =>
        {
            CalleeFile::Unaddressed
        }
        Some(EngineAddress::Project(path)) => CalleeFile::Project(path),
        Some(EngineAddress::Package(file)) => held(
            match file.origin() {
                rift_core::SourceLocation::Dependency { package } if node_types(package) => {
                    return Ok(CalleeFile::Unaddressed);
                }
                rift_core::SourceLocation::Dependency { package } => {
                    CalleePackage::Installed(package.clone())
                }
                rift_core::SourceLocation::Stdlib {
                    runtime: Some(runtime),
                } => CalleePackage::Runtime(runtime.clone()),
                _ => return Ok(CalleeFile::Unaddressed),
            },
            file.path().clone(),
        ),
        None => CalleeFile::Unaddressed,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use lsp_types::{Position, Uri};
    use rift_core::{PackageIdentity, ProjectPath};
    use rift_dependency::{InstallFolder, InstallLocation, StandardLibrary};
    use rift_lsp::capabilities::PositionEncoding;
    use rift_lsp::uri::{EngineAddress, PackageRoot, TreeRoot};
    use rift_protocol::read::{ExactKind, SymbolAddress};

    use super::{
        CalleeDeclaration, CalleeFile, CalleePackage, CalleeRoots, NamedCallee, PackageCallee,
        RootSpellings, callee_file, folder_roots, linked_import_roots, node_package_root,
        package_version, registry_sources,
    };
    use crate::EnginePool;
    #[cfg(unix)]
    use crate::LspProcessKey;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn identity(manager: &str, name: &str, version: &str) -> PackageIdentity {
        PackageIdentity {
            manager: manager.to_owned(),
            registry: match manager {
                "cargo" => "crates.io",
                "npm" => "npmjs.org",
                "pypi" => "pypi.org",
                _ => "registry.example",
            }
            .to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    fn installed(package: PackageIdentity, location: InstallLocation) -> InstallFolder {
        InstallFolder {
            origin: rift_core::SourceLocation::Dependency { package },
            location,
        }
    }

    fn runtime_installed(runtime: &str, version: &str, location: InstallLocation) -> InstallFolder {
        InstallFolder {
            origin: rift_core::SourceLocation::Stdlib {
                runtime: Some(rift_protocol::read::RuntimeIdentity {
                    runtime: runtime.to_owned(),
                    version: version.to_owned(),
                }),
            },
            location,
        }
    }

    /// Each root's slash form and the package it names, as `manager/name@version`.
    fn spelled(roots: &[PackageRoot]) -> Vec<(String, String)> {
        roots
            .iter()
            .map(|root| {
                let uri = root
                    .root()
                    .root_uri()
                    .expect("an absolute root forms a URI");
                let name = match root.origin() {
                    rift_core::SourceLocation::Dependency { package } => {
                        format!("{}/{}@{}", package.manager, package.name, package.version)
                    }
                    rift_core::SourceLocation::Stdlib {
                        runtime: Some(runtime),
                    } => format!("stdlib/{}@{}", runtime.runtime, runtime.version),
                    _ => panic!("released source root"),
                };
                (uri.as_str().to_owned(), name)
            })
            .collect()
    }

    #[test]
    fn an_install_folder_below_the_index_root_is_spelled_below_each_engine_root_too() {
        let engine_roots = [Path::new("/var/ws")];
        let spellings = RootSpellings {
            index_root: Path::new("/private/var/ws"),
            engine_roots: &engine_roots,
        };
        let npm = installed(
            identity("npm", "nanoid", "5.1.6"),
            InstallLocation::Path(PathBuf::from("/private/var/ws/node_modules/nanoid")),
        );
        let sysroot = runtime_installed(
            "rust",
            "1.98.1",
            InstallLocation::Path(PathBuf::from("/toolchain/lib/rustlib/src/rust/library")),
        );
        assert_eq!(
            spelled(&folder_roots(&npm, &[], spellings)),
            [
                (
                    "file:///private/var/ws/node_modules/nanoid".to_owned(),
                    "npm/nanoid@5.1.6".to_owned()
                ),
                (
                    "file:///var/ws/node_modules/nanoid".to_owned(),
                    "npm/nanoid@5.1.6".to_owned()
                ),
            ]
        );
        assert_eq!(
            spelled(&folder_roots(&sysroot, &[], spellings)),
            [(
                "file:///toolchain/lib/rustlib/src/rust/library".to_owned(),
                "stdlib/rust@1.98.1".to_owned()
            )],
            "a folder outside the tree has one spelling"
        );
    }

    #[test]
    fn registry_cache_folders_require_an_accepted_origin_while_paths_and_import_roots_serve() {
        let spellings = RootSpellings {
            index_root: Path::new("/ws"),
            engine_roots: &[],
        };
        let registries = [
            PathBuf::from("/cargo/registry/src/index.crates.io-1949cf8c6b5b557f"),
            PathBuf::from("/cargo/registry/src/mirror-0123"),
        ];
        let serde = installed(
            identity("cargo", "serde", "1.0.228"),
            InstallLocation::CargoRegistry("serde-1.0.228".to_owned()),
        );
        assert_eq!(
            spelled(&folder_roots(&serde, &registries, spellings)),
            [(
                "file:///cargo/registry/src/index.crates.io-1949cf8c6b5b557f/serde-1.0.228"
                    .to_owned(),
                "cargo/serde@1.0.228".to_owned()
            )],
            "the accepted owner and cache endpoint agree"
        );
        for root in [
            "/cargo/registry/src/index.crates.io-lookalike",
            "/cargo/registry/src/index.crates.io-1949cf8c6b5b557f.evil",
            "/cargo/other/src/index.crates.io-1949cf8c6b5b557f",
            "/cargo/registry/src/mirror-1949cf8c6b5b557f",
        ] {
            assert!(
                folder_roots(&serde, &[PathBuf::from(root)], spellings).is_empty(),
                "{root}"
            );
        }
        let mut wrong_directory = serde.clone();
        wrong_directory.location = InstallLocation::CargoRegistry("../serde-1.0.228".to_owned());
        assert!(folder_roots(&wrong_directory, &registries, spellings).is_empty());
        let mut private = serde.clone();
        private.origin = rift_core::SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "registry.example/team".to_owned(),
                name: "serde".to_owned(),
                version: "1.0.228".to_owned(),
            },
        };
        assert!(
            folder_roots(&private, &registries, spellings).is_empty(),
            "same name and version establish no shared owner"
        );
        let verified = installed(
            identity("cargo", "serde", "1.0.228"),
            InstallLocation::Path(PathBuf::from("/verified/serde")),
        );
        assert_eq!(
            folder_roots(&verified, &[], spellings).len(),
            1,
            "accepted path origin serves its root"
        );
        let jwt = installed(
            identity("pypi", "pyjwt", "2.10.1"),
            InstallLocation::ImportRoot {
                site_packages: PathBuf::from("/ws/.venv/lib/python3.12/site-packages"),
                root: "jwt".to_owned(),
            },
        );
        let roots = folder_roots(&jwt, &registries, spellings);
        assert_eq!(
            spelled(&roots),
            [(
                "file:///ws/.venv/lib/python3.12/site-packages/jwt".to_owned(),
                "pypi/pyjwt@2.10.1".to_owned()
            )]
        );
        let unrooted = installed(
            identity("pypi", "odd", "1.0.0"),
            InstallLocation::ImportRoot {
                site_packages: PathBuf::from("/ws/site-packages"),
                root: "../escape".to_owned(),
            },
        );
        assert!(
            folder_roots(&unrooted, &registries, spellings).is_empty(),
            "an import root the path rules refuse roots nothing"
        );
    }

    /// The roots a workspace's install folders name come in root order, whatever order
    /// the dependency context holds them in: the context lists `left-pad` before `zod`,
    /// while `left-pad` sits below `zod`'s own folder.
    #[test]
    fn read_roots_keep_the_install_folders_in_root_order() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = std::fs::canonicalize(directory.path())?;
        let manifest = r#"{"name": "probe", "dependencies": {"zod": "^4.0.0"}}"#;
        let lockfile = r#"{
  "name": "probe",
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "probe", "dependencies": { "zod": "^4.0.0" } },
    "node_modules/zod": {
      "version": "4.0.0",
      "resolved": "https://registry.npmjs.org/zod/-/zod-4.0.0.tgz"
    },
    "node_modules/zod/node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz"
    }
  }
}
"#;
        std::fs::write(root.join("package.json"), manifest)?;
        std::fs::write(root.join("package-lock.json"), lockfile)?;
        std::fs::write(root.join(".npmrc"), "registry=https://registry.npmjs.org\n")?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let visibility = rift_core::SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let history = rift_protocol::configuration::HistoryConfiguration::default();
        let reads = crate::ReadService::build(&root, limits, &visibility, &inclusion, history)?;
        let context: Vec<String> = reads
            .dependency_context()
            .install_folders()
            .filter_map(|folder| match &folder.origin {
                rift_core::SourceLocation::Dependency { package } => Some(package.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(context, ["left-pad", "zod"], "the context's package order");

        let engines = EnginePool::new(&root, BTreeMap::new(), BTreeMap::new());
        let roots = CalleeRoots::read(&reads, &engines);
        let zod = root.join("node_modules/zod");
        let left_pad = zod.join("node_modules/left-pad");
        assert_eq!(
            spelled(&roots.packages),
            [
                (
                    TreeRoot::new(&zod)?.root_uri()?.as_str().to_owned(),
                    "npm/zod@4.0.0".to_owned()
                ),
                (
                    TreeRoot::new(&left_pad)?.root_uri()?.as_str().to_owned(),
                    "npm/left-pad@1.3.0".to_owned()
                ),
            ]
        );
        Ok(())
    }

    #[test]
    fn registry_sources_list_the_folders_below_registry_src_in_name_order() -> TestResult {
        let home = tempfile::tempdir()?;
        let sources = home.path().join("registry").join("src");
        for folder in ["mirror-b", "index.crates.io-1949cf8c6b5b557f"] {
            std::fs::create_dir_all(sources.join(folder))?;
        }
        std::fs::write(sources.join("stray-file"), "")?;
        assert_eq!(
            registry_sources(Some(home.path())),
            [
                sources.join("index.crates.io-1949cf8c6b5b557f"),
                sources.join("mirror-b")
            ]
        );
        assert!(registry_sources(Some(&home.path().join("absent"))).is_empty());
        assert!(registry_sources(None).is_empty());
        Ok(())
    }

    #[test]
    fn registry_sources_list_every_folder() -> TestResult {
        let home = tempfile::tempdir()?;
        let sources = home.path().join("registry").join("src");
        for index in 0..100 {
            std::fs::create_dir_all(sources.join(format!("registry-{index:03}")))?;
        }
        let listed = registry_sources(Some(home.path()));
        assert_eq!(listed.len(), 100);
        assert_eq!(listed[99], sources.join("registry-099"));
        Ok(())
    }

    #[test]
    fn syntax_element_resolves_the_nearest_typescript_package_above_a_module() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let module = root.join("node_modules/typescript-language-server/lib/cli.mjs");
        std::fs::create_dir_all(module.parent().ok_or("module folder")?)?;
        std::fs::write(&module, "")?;
        let typescript = root.join("node_modules/typescript");
        std::fs::create_dir_all(&typescript)?;
        std::fs::write(typescript.join("package.json"), r#"{"version": "5.9.3"}"#)?;

        assert!(
            node_package_root(&module, "typescript", &[]).is_none(),
            "manifest alone establishes no registry"
        );
        let known = [PackageRoot::new(
            TreeRoot::new(&typescript)?,
            identity("npm", "typescript", "5.9.3"),
        )];
        let found =
            node_package_root(&module, "typescript", &known).ok_or("typescript resolves")?;
        assert_eq!(found.root(), &TreeRoot::new(&typescript)?);
        assert_eq!(found.origin(), known[0].origin());
        assert!(node_package_root(&module, "absent", &known).is_none());
        Ok(())
    }

    #[test]
    fn a_package_version_is_read_from_a_complete_manifest_naming_one() -> TestResult {
        let directory = tempfile::tempdir()?;
        let manifest = directory.path().join("package.json");
        std::fs::write(&manifest, r#"{"name": "typescript", "version": "5.9.3"}"#)?;
        assert_eq!(package_version(&manifest), Some("5.9.3".to_owned()));
        for text in [r#"{"version": ""}"#, r#"{"name": "x"}"#, "not json"] {
            std::fs::write(&manifest, text)?;
            assert_eq!(package_version(&manifest), None, "{text}");
        }
        let padding = " ".repeat(2 << 20);
        std::fs::write(&manifest, format!(r#"{{"version": "1.0.0"}}{padding}"#))?;
        assert_eq!(package_version(&manifest), Some("1.0.0".to_owned()));
        assert_eq!(package_version(&directory.path().join("absent.json")), None);
        Ok(())
    }

    #[test]
    fn a_package_manifest_past_the_byte_bound_names_no_version() -> TestResult {
        let directory = tempfile::tempdir()?;
        let manifest = directory.path().join("package.json");
        let version = r#"{"version": "1.0.0"}"#;
        let bound = usize::try_from(super::LOCKFILE_BYTES_MAX)?;
        let mut text = version.to_owned() + &" ".repeat(bound - version.len());
        std::fs::write(&manifest, &text)?;
        assert_eq!(package_version(&manifest), Some("1.0.0".to_owned()));
        text.push(' ');
        std::fs::write(&manifest, &text)?;
        assert_eq!(package_version(&manifest), None);
        Ok(())
    }

    /// A named pipe without a writer answers at once: it is no regular file.
    #[cfg(unix)]
    #[test]
    fn a_package_manifest_that_is_no_regular_file_names_no_version() -> TestResult {
        let directory = tempfile::tempdir()?;
        let manifest = directory.path().join("package.json");
        let made = std::process::Command::new("mkfifo")
            .arg(&manifest)
            .status()?;
        assert!(made.success(), "mkfifo must create the manifest");
        let (sender, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(package_version(&manifest)));
        assert_eq!(
            answered.recv_timeout(std::time::Duration::from_secs(10))?,
            None
        );
        Ok(())
    }

    /// A TypeScript engine's program resolves to the `typescript` package its own install
    /// holds, while an engine for another language adds no root.
    #[cfg(unix)]
    #[test]
    fn a_typescript_engine_adds_the_typescript_package_its_program_resolves() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let cli = root.join("node_modules/typescript-language-server/lib/cli.mjs");
        std::fs::create_dir_all(cli.parent().ok_or("cli folder")?)?;
        std::fs::write(&cli, "#!/usr/bin/env node\n")?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))?;
        let bin = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin)?;
        std::os::unix::fs::symlink(&cli, bin.join("typescript-language-server"))?;
        let typescript = root.join("node_modules/typescript");
        std::fs::create_dir_all(&typescript)?;
        std::fs::write(typescript.join("package.json"), r#"{"version": "5.9.3"}"#)?;

        let program = "node_modules/.bin/typescript-language-server";
        let configuration = serde_json::from_value(serde_json::json!({"command": [program]}))?;
        let definitions = BTreeMap::from([
            (LspProcessKey::named("typescript"), configuration),
            (
                LspProcessKey::named("rust"),
                serde_json::from_value(serde_json::json!({"command": [program]}))?,
            ),
        ]);
        let bindings = BTreeMap::from([
            ("typescript".to_owned(), LspProcessKey::named("typescript")),
            ("rust".to_owned(), LspProcessKey::named("rust")),
        ]);
        let engines = EnginePool::new(root, definitions, bindings);
        let known = [PackageRoot::new(
            TreeRoot::new(&std::fs::canonicalize(&typescript)?)?,
            identity("npm", "typescript", "5.9.3"),
        )];
        assert!(super::engine_typescript_roots(&engines, &[]).is_empty());
        let roots = super::engine_typescript_roots(&engines, &known);
        assert_eq!(
            spelled(&roots),
            [(
                TreeRoot::new(&std::fs::canonicalize(&typescript)?)?
                    .root_uri()?
                    .as_str()
                    .to_owned(),
                "npm/typescript@5.9.3".to_owned()
            )],
            "one root, for the engine serving TypeScript"
        );
        Ok(())
    }

    fn callee(package: CalleePackage, path: &str) -> PackageCallee {
        PackageCallee {
            provider: rift_protocol::read::EdgeProvider::Engine,
            caller: SymbolAddress::parse("rift://symbol/python/app#hello").expect("caller id"),
            package,
            path: ProjectPath::new(path).expect("callee path"),
            position: Position {
                line: 4,
                character: 8,
            },
            encoding: PositionEncoding::Utf16,
            name: "greet".to_owned(),
            captured_source: None,
            document: None,
        }
    }

    #[test]
    fn python_stat_records_keep_the_resolved_folder_and_single_module_paths() -> TestResult {
        let directory = tempfile::tempdir()?;
        let tree = directory.path().canonicalize()?;
        for (physical, logical, within) in [
            ("greeting/core.py", "greeting/core.py", "greeting"),
            ("six.py", "six.py", "six.py"),
        ] {
            let path = tree.join(physical);
            std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
            std::fs::write(&path, "def greet(): pass\n")?;
            let package = identity("pypi", "greeting", "1.0.0");
            let roots = CalleeRoots::from_packages(vec![PackageRoot::within(
                &TreeRoot::new(&tree)?,
                ProjectPath::new(within)?,
                package.clone(),
            )]);
            let mut target = callee(CalleePackage::Installed(package), logical);
            target.document = Some(std::sync::Arc::new(
                TreeRoot::new(&tree)?.document_uri(&ProjectPath::new(physical)?)?,
            ));
            let stats =
                roots.package_file_stats(&target, &[&tree], [&ProjectPath::new(logical)?])?;
            assert_eq!(stats.len(), 1);
            assert_eq!(stats[0].0, path.canonicalize()?);
            assert_eq!(
                stats[0].1,
                rift_core::FileStat::of(&std::fs::metadata(path)?)
            );
        }
        Ok(())
    }

    #[test]
    fn installed_capture_decodes_the_declared_python_codec_only() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        for file in ["mod.py", "mod.rs"] {
            std::fs::write(root.join(file), b"# coding: latin-1\n# \xe9\n")?;
            let result = super::capture_admitted_text(&root, file, 64);
            if file == "mod.py" {
                assert_eq!(result?, "# coding: latin-1\n# é\n");
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn installed_capture_refuses_a_manifest_outside_the_admitted_root() -> TestResult {
        use std::fs;
        use std::sync::Arc;

        let directory = tempfile::tempdir()?;
        let tree = directory.path().canonicalize()?;
        let folder = tree.join("node_modules/greeting");
        fs::create_dir_all(&folder)?;
        let package = identity("npm", "greeting", "1.0.0");
        let roots = CalleeRoots::from_packages(vec![PackageRoot::with_origin(
            TreeRoot::new(&folder)?,
            rift_core::SourceLocation::Dependency {
                package: package.clone(),
            },
        )]);
        let mut target = callee(CalleePackage::Installed(package), "index.ts");
        target.document = Some(Arc::new(
            TreeRoot::new(&tree)?
                .document_uri(&ProjectPath::new("node_modules/greeting/index.ts")?)?,
        ));
        let source = "export function greet() {}";
        let metadata = r#"{"name":"greeting","version":"1.0.0","main":"./index.ts"}"#;
        fs::write(folder.join("index.ts"), source)?;
        let manifest = folder.join("package.json");
        fs::write(&manifest, metadata)?;
        let (file, held, context) = roots.capture_package_call(&target, &[&tree], 1024)?;
        assert_eq!(file.path().as_str(), "index.ts");
        assert_eq!(held, source);
        assert_eq!(context.as_deref(), Some(metadata));
        let refused = roots
            .capture_package_call(&target, &[&tree], 4)
            .expect_err("a source over the byte bound");
        let named = refused
            .context()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(named["path"], "index.ts");
        assert_eq!(named["source_bytes"], source.len().to_string());
        assert_eq!(named["source_bytes_max"], "4");

        fs::remove_file(&manifest)?;
        let outside = tree.join("other.json");
        fs::write(&outside, metadata)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &manifest)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside, &manifest)?;
        assert!(roots.capture_package_call(&target, &[&tree], 1024).is_err());
        Ok(())
    }

    #[test]
    fn runtime_capture_keeps_namespace_sources_below_the_accepted_root() -> TestResult {
        let directory = tempfile::tempdir()?;
        let tree = directory.path().canonicalize()?;
        let library = tree.join("library");
        std::fs::create_dir_all(library.join("alloc/src/vec"))?;
        let path = ProjectPath::new("alloc/src/vec/mod.rs")?;
        let source = "pub struct Vec;";
        let manifest = "[package]\nname='alloc'\nversion='0.0.0'\n";
        std::fs::write(library.join(path.as_str()), source)?;
        std::fs::write(library.join("alloc/Cargo.toml"), manifest)?;
        let runtime = rift_protocol::read::RuntimeIdentity {
            runtime: "rust".to_owned(),
            version: "1.98.1".to_owned(),
        };
        let roots = CalleeRoots::from_packages(vec![PackageRoot::with_origin(
            TreeRoot::new(&library)?,
            rift_core::SourceLocation::Stdlib {
                runtime: Some(runtime.clone()),
            },
        )]);
        let mut target = callee(CalleePackage::Runtime(runtime), path.as_str());
        target.document = Some(std::sync::Arc::new(
            TreeRoot::new(&library)?.document_uri(&path)?,
        ));
        let (file, held, metadata) = roots.capture_package_call(&target, &[&tree], 1024)?;
        assert_eq!(file.path(), &path);
        assert_eq!(held, source);
        assert!(metadata.is_none());
        let manifest_path = ProjectPath::new("alloc/Cargo.toml")?;
        assert_eq!(
            roots.capture_package_source(&target, &[&tree], &manifest_path, 1024)?,
            manifest
        );
        assert!(
            roots
                .capture_package_source(&target, &[&tree], &manifest_path, 4)
                .is_err()
        );
        let stats = || roots.package_stats(&target, &[&tree], [&path, &manifest_path]);
        let before = stats()?;
        assert_eq!(before, stats()?);
        std::fs::write(
            library.join(manifest_path.as_str()),
            format!("{manifest}\n"),
        )?;
        let after = stats()?;
        assert_eq!(before[0], after[0]);
        assert_ne!(before[1], after[1]);
        std::fs::remove_file(library.join(path.as_str()))?;
        assert!(stats().is_err());
        std::fs::write(library.join(path.as_str()), source)?;
        target.package = CalleePackage::Runtime(rift_protocol::read::RuntimeIdentity {
            runtime: "rust".to_owned(),
            version: "1.97.0".to_owned(),
        });
        assert!(roots.capture_package_call(&target, &[&tree], 1024).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cargo_cache_aliases_address_the_engines_canonical_source_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let tree = directory.path().canonicalize()?;
        let physical = tree.join("cargo/registry/src/index.crates.io-1949cf8c6b5b557f");
        std::fs::create_dir_all(&physical)?;
        let alias = tree.join("cache");
        std::os::unix::fs::symlink(tree.join("cargo"), &alias)?;
        let registries = super::registry_spellings(vec![
            alias.join("registry/src/index.crates.io-1949cf8c6b5b557f"),
        ]);
        let folder = installed(
            identity("cargo", "serde", "1.0.228"),
            InstallLocation::CargoRegistry("serde-1.0.228".to_owned()),
        );
        let roots = CalleeRoots::from_packages(folder_roots(
            &folder,
            &registries,
            RootSpellings {
                index_root: &tree,
                engine_roots: &[],
            },
        ));
        for base in [
            &physical,
            &alias.join("registry/src/index.crates.io-1949cf8c6b5b557f"),
        ] {
            let uri = TreeRoot::new(base)?
                .document_uri(&ProjectPath::new("serde-1.0.228/src/lib.rs")?)?;
            let Some(EngineAddress::Package(file)) = roots.address(&[&tree], &uri)? else {
                return Err("admitted cache source".into());
            };
            assert_eq!(file.path().as_str(), "src/lib.rs");
            assert_eq!(file.origin(), &folder.origin);
        }
        Ok(())
    }

    /// An environment shared through a link answers by the written and by the real folder,
    /// and the next read follows the link to another environment.
    #[cfg(unix)]
    #[test]
    fn a_linked_environment_answers_by_its_real_folder() -> TestResult {
        use std::os::unix::fs::symlink;

        const SITE: &str = "lib/python3.12/site-packages";
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let (first, second) = (base.join("first"), base.join("second"));
        for environment in [&first, &second] {
            let site = environment.join(SITE);
            std::fs::create_dir_all(site.join("greeting"))?;
            std::fs::create_dir_all(site.join("greeting-1.0.0.dist-info"))?;
            std::fs::write(site.join("greeting/__init__.py"), "")?;
            std::fs::write(
                site.join("greeting-1.0.0.dist-info/RECORD"),
                "greeting/__init__.py,,\n",
            )?;
        }
        let root = base.join("worktree");
        std::fs::create_dir(&root)?;
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting']\n",
        )?;
        std::fs::write(
            root.join("uv.lock"),
            "version = 1\n[[package]]\nname = 'greeting'\nversion = '1.0.0'\n\
             source = {registry = 'https://pypi.org/simple'}\n",
        )?;
        let link = root.join(".venv");
        symlink(&first, &link)?;
        let reads = crate::ReadService::build(
            &root,
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )?;
        let engines = EnginePool::new(&root, BTreeMap::new(), BTreeMap::new());
        let module = ProjectPath::new("greeting/__init__.py")?;
        let owner = |environment: &Path| -> Result<_, Box<dyn std::error::Error>> {
            let uri = TreeRoot::new(&environment.join(SITE))?.document_uri(&module)?;
            let roots = CalleeRoots::read(&reads, &engines);
            Ok(match roots.address(&[&root], &uri)? {
                Some(EngineAddress::Package(file)) if file.path() == &module => {
                    Some(file.origin().clone())
                }
                _ => None,
            })
        };
        let greeting = Some(rift_core::SourceLocation::Dependency {
            package: identity("pypi", "greeting", "1.0.0"),
        });
        assert_eq!(owner(&link)?, greeting, "the written folder");
        assert_eq!(owner(&first)?, greeting, "the real folder");
        assert_eq!(owner(&second)?, None, "a folder no link leads to");
        std::fs::remove_file(&link)?;
        symlink(&second, &link)?;
        assert_eq!(owner(&link)?, greeting, "the written folder, linked anew");
        assert_eq!(owner(&second)?, greeting, "the new real folder");
        assert_eq!(owner(&first)?, None, "the folder it led to before");
        Ok(())
    }

    /// An engine that resolves links names the project's own environment by the real path
    /// although the project was opened through a link.
    #[cfg(unix)]
    #[test]
    fn a_project_opened_through_a_link_names_its_environment_by_the_real_folder() -> TestResult {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let site = base.join("project/.venv/lib/python3.12/site-packages");
        std::fs::create_dir_all(&site)?;
        std::os::unix::fs::symlink(base.join("project"), base.join("opened"))?;
        let import_root = |environment: &str, root: &str| {
            installed(
                identity("pypi", "greeting", "1.0.0"),
                InstallLocation::ImportRoot {
                    site_packages: base.join(environment).join("lib/python3.12/site-packages"),
                    root: root.to_owned(),
                },
            )
        };
        let folders = [
            import_root("opened/.venv", "greeting"),
            import_root("opened/.venv", "../escape"),
            import_root("absent/.venv", "greeting"),
        ];
        assert_eq!(
            spelled(&linked_import_roots(folders.iter())),
            [(
                TreeRoot::new(&site.join("greeting"))?
                    .root_uri()?
                    .as_str()
                    .to_owned(),
                "pypi/greeting@1.0.0".to_owned()
            )]
        );
        Ok(())
    }

    #[test]
    fn installed_capture_accepts_an_admitted_single_module_stub() -> TestResult {
        let directory = tempfile::tempdir()?;
        let tree = directory.path().canonicalize()?;
        let site = tree.join("site-packages");
        std::fs::create_dir_all(&site)?;
        let path = ProjectPath::new("greeting.pyi")?;
        let source = "def greet(name: str) -> str: ...\n";
        std::fs::write(site.join(path.as_str()), source)?;
        let package = identity("pypi", "greeting", "1.0.0");
        let roots = CalleeRoots::from_packages(vec![PackageRoot::within(
            &TreeRoot::new(&site)?,
            path.clone(),
            package.clone(),
        )]);
        let mut target = callee(CalleePackage::Installed(package), path.as_str());
        target.document = Some(std::sync::Arc::new(
            TreeRoot::new(&site)?.document_uri(&path)?,
        ));
        let (file, held, metadata) = roots.capture_package_call(&target, &[&tree], 1024)?;
        assert_eq!(file.path(), &path);
        assert_eq!(file.import_root(), Some(&path));
        assert_eq!(held, source);
        assert!(metadata.is_none());
        assert!(roots.capture_package_call(&target, &[&tree], 4).is_err());
        let stats = roots.package_stats(&target, &[&tree], [&path])?;
        assert_eq!(stats[0].length, u64::try_from(source.len())?);
        Ok(())
    }

    fn declaration(id: &str, kind: &str, package: &PackageIdentity) -> CalleeDeclaration {
        CalleeDeclaration {
            target_source: None,
            id: SymbolAddress::parse(id).expect("canonical symbol FQDN"),
            kind: ExactKind(kind.to_owned()),
            origin: rift_core::SourceLocation::Dependency {
                package: package.clone(),
            },
            revision: package.release().expect("fixture package release"),
            target_origin: Some(
                rift_protocol::identity::Registry::parse(&package.registry)
                    .expect("origin")
                    .into(),
            ),
        }
    }

    fn release(value: &str) -> rift_protocol::revision::Revision {
        rift_protocol::revision::Revision::parse(value).expect("fixture release")
    }

    #[test]
    fn a_named_callee_carries_the_engines_name_the_stored_kind_and_its_packages_origin()
    -> TestResult {
        let greeting = identity("pypi", "greeting", "1.0.0");
        let held = callee(
            CalleePackage::Installed(greeting.clone()),
            "greeting/core.py",
        );
        let id = "rift://symbol/python/greeting/core#greet";
        let symbol = held
            .symbol(&declaration(id, "function", &greeting))
            .ok_or("the id names a language")?;
        let wire = serde_json::to_value(&symbol)?;
        assert_eq!(
            wire,
            serde_json::json!({
                "fqdn": id,
                "registry": "pypi.org",
                "language": "python",
                "name": "greet",
                "kind": "function",
                "origin": {
                    "location": "dependency",
                    "package": {"manager": "pypi", "registry": "pypi.org", "name": "greeting", "version": "1.0.0"},
                    "source_kind": "authored"
                }
            })
        );
        assert_eq!(
            held.unit(&rift_core::SourceLocation::Dependency {
                package: greeting.clone()
            })
            .map(|unit| unit.to_string()),
            Some("rift://source?namespace=pypi&package=greeting&path=greeting/core.py".to_owned())
        );

        let python = rift_core::SourceLocation::Stdlib {
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "cpython".to_owned(),
                version: "3.12.9".to_owned(),
            }),
        };
        let stub = callee(
            CalleePackage::StandardLibrary(StandardLibrary::Python),
            "builtins.pyi",
        );
        let len = "rift://symbol/python/builtins#len";
        let symbol = stub
            .symbol(&CalleeDeclaration {
                target_source: None,
                id: SymbolAddress::parse(len).expect("canonical symbol FQDN"),
                kind: ExactKind("class".to_owned()),
                origin: python.clone(),
                revision: release("pkg:stdlib/cpython@3.12.9"),
                target_origin: None,
            })
            .ok_or("the id names a language")?;
        let wire = serde_json::to_value(&symbol)?;
        assert_eq!(wire["kind"], "class", "the stored kind, whatever it is");
        assert_eq!(
            wire["origin"],
            serde_json::json!({"location": "stdlib", "runtime": {"runtime": "cpython", "version": "3.12.9"}, "source_kind": "authored"})
        );
        assert_eq!(stub.package().manager(), "stdlib");
        assert_eq!(stub.package().name(), "python");

        assert!(
            SymbolAddress::parse("not an identity").is_err(),
            "an invalid FQDN is refused before a callee declaration is formed"
        );
        Ok(())
    }

    #[test]
    fn mapped_stub_keeps_physical_unit_and_logical_owner_separate() -> TestResult {
        let package = identity("pypi", "runtime-stubs", "1.0.0");
        let held = callee(CalleePackage::Installed(package.clone()), "sys.pyi");
        let physical = rift_core::SourceLocation::Dependency {
            package: package.clone(),
        };
        let runtime_id = "rift://symbol/python/sys#getsizeof";
        let symbol = held
            .symbol(&CalleeDeclaration {
                target_source: None,
                id: SymbolAddress::parse(runtime_id).expect("canonical symbol FQDN"),
                kind: ExactKind("function".to_owned()),
                origin: physical.clone(),
                revision: release("pkg:stdlib/python@3.14.3"),
                target_origin: None,
            })
            .ok_or("canonical runtime identity")?;
        assert_eq!(
            symbol
                .fqdn
                .as_ref()
                .map(rift_protocol::identity::SymbolAddress::as_str),
            Some(runtime_id)
        );
        assert_eq!(symbol.language.name, "python");
        assert_eq!(symbol.registry, None);
        assert_eq!(symbol.origin.package, None);
        assert_eq!(
            symbol.origin.runtime,
            Some(rift_protocol::read::RuntimeIdentity {
                runtime: "python".to_owned(),
                version: "3.14.3".to_owned(),
            })
        );
        assert_eq!(
            held.unit(&physical).map(|unit| unit.to_string()),
            Some("rift://source?namespace=pypi&package=runtime-stubs&path=sys.pyi".to_owned())
        );

        let runtime = rift_core::SourceLocation::Stdlib {
            runtime: symbol.origin.runtime.clone(),
        };
        let package_id = "rift://symbol/python/helpers#size";
        let inverse = held
            .symbol(&CalleeDeclaration {
                target_source: None,
                id: SymbolAddress::parse(package_id).expect("canonical symbol FQDN"),
                kind: ExactKind("function".to_owned()),
                origin: runtime.clone(),
                revision: package.release()?,
                target_origin: Some(
                    rift_protocol::identity::Registry::parse(&package.registry)
                        .expect("origin")
                        .into(),
                ),
            })
            .ok_or("canonical package identity")?;
        assert_eq!(
            inverse
                .registry
                .as_ref()
                .map(rift_protocol::identity::Registry::as_str),
            Some("pypi.org")
        );
        assert_eq!(inverse.origin.package, Some(package.clone()));
        assert_eq!(inverse.origin.runtime, None);
        assert_eq!(
            held.unit(&runtime).map(|unit| unit.to_string()),
            Some("rift://source?namespace=stdlib&runtime=python&path=sys.pyi".to_owned())
        );
        Ok(())
    }

    /// A Rust standard library callee reaches the sysroot's folder as an installed
    /// package, and its hit carries the origin package analysis gives the standard library:
    /// `stdlib`, naming no package.
    #[test]
    fn a_standard_library_callee_below_the_sysroot_carries_the_stdlib_origin() -> TestResult {
        let rust = rift_core::SourceLocation::Stdlib {
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "rust".to_owned(),
                version: "1.98.1".to_owned(),
            }),
        };
        let held = callee(
            CalleePackage::Runtime(rift_protocol::read::RuntimeIdentity {
                runtime: "rust".to_owned(),
                version: "1.98.1".to_owned(),
            }),
            "std/src/fs.rs",
        );
        let id = "rift://symbol/rust/std/fs#read_to_string";
        let symbol = held
            .symbol(&CalleeDeclaration {
                target_source: None,
                id: SymbolAddress::parse(id).expect("canonical symbol FQDN"),
                kind: ExactKind("function".to_owned()),
                origin: rust.clone(),
                revision: release("pkg:stdlib/rust@1.98.1"),
                target_origin: None,
            })
            .ok_or("the id names a language")?;
        let wire = serde_json::to_value(symbol)?;
        assert_eq!(
            wire["origin"],
            serde_json::json!({"location": "stdlib", "runtime": {"runtime": "rust", "version": "1.98.1"}, "source_kind": "authored"})
        );
        assert_eq!(wire["language"], "rust");
        assert_eq!(
            held.unit(&rust).map(|unit| unit.to_string()),
            Some("rift://source?namespace=stdlib&runtime=rust&path=std/src/fs.rs".to_owned())
        );
        Ok(())
    }

    /// A crate the standard library vendors has its own root inside the library's root,
    /// and the longer root answers: the callee is the crate's, at the version its folder
    /// names. A folder below `vendor` no install folder names stays the library's file.
    #[test]
    fn a_vendored_crate_addresses_as_its_cargo_package_ahead_of_the_standard_library() -> TestResult
    {
        let spellings = RootSpellings {
            index_root: Path::new("/ws"),
            engine_roots: &[],
        };
        let library = "/toolchain/lib/rustlib/src/rust/library";
        let installs = [
            runtime_installed(
                "rust",
                "1.98.1",
                InstallLocation::Path(PathBuf::from(library)),
            ),
            installed(
                identity("cargo", "hashbrown", "0.17.1"),
                InstallLocation::Path(PathBuf::from(format!("{library}/vendor/hashbrown-0.17.1"))),
            ),
        ];
        let roots = CalleeRoots::from_packages(
            installs
                .iter()
                .flat_map(|folder| folder_roots(folder, &[], spellings))
                .collect(),
        );
        let caller = SymbolAddress::parse("rift://symbol/rust/src/lib.rs#run")?;
        let trees = [Path::new("/ws")];
        let classify = |path: &str| -> Result<String, Box<dyn std::error::Error>> {
            let uri: Uri = format!("file://{library}/{path}").parse()?;
            Ok(match callee_file(&roots, &trees, &caller, call(&uri))? {
                CalleeFile::Package(PackageCallee {
                    package: CalleePackage::Installed(package),
                    path,
                    ..
                }) => format!(
                    "{}/{}@{} {path}",
                    package.manager, package.name, package.version
                ),
                CalleeFile::Package(PackageCallee {
                    package: CalleePackage::Runtime(runtime),
                    path,
                    ..
                }) => format!("stdlib/{}@{} {path}", runtime.runtime, runtime.version),
                CalleeFile::Package(_) | CalleeFile::Project(_) | CalleeFile::Unaddressed => {
                    "not an installed package".to_owned()
                }
            })
        };
        assert_eq!(
            classify("vendor/hashbrown-0.17.1/src/raw/mod.rs")?,
            "cargo/hashbrown@0.17.1 src/raw/mod.rs"
        );
        assert_eq!(
            classify("std/src/fs.rs")?,
            "stdlib/rust@1.98.1 std/src/fs.rs"
        );
        assert_eq!(
            classify("vendor/stray/src/lib.rs")?,
            "stdlib/rust@1.98.1 vendor/stray/src/lib.rs"
        );
        Ok(())
    }

    fn call(uri: &Uri) -> NamedCallee<'_> {
        NamedCallee {
            provider: rift_protocol::read::EdgeProvider::Lsp,
            uri,
            name: "greet",
            position: Position {
                line: 4,
                character: 8,
            },
            encoding: PositionEncoding::Utf8,
        }
    }

    #[test]
    fn node_types_need_an_exact_runtime_and_never_become_project_callees() -> TestResult {
        let caller = SymbolAddress::parse("rift://symbol/typescript/app#load")?;
        let tree = Path::new("/work/example-project");
        let uri: Uri = "file:///work/example-project/node_modules/@types/node/fs.d.ts".parse()?;
        let mut packages = vec![PackageRoot::new(
            TreeRoot::new(&tree.join("node_modules/@types/node"))?,
            identity("npm", "@types/node", "22.13.10"),
        )];
        for roots in [
            CalleeRoots::default(),
            CalleeRoots::from_packages(packages.clone()),
        ] {
            assert!(matches!(
                callee_file(&roots, &[tree], &caller, call(&uri))?,
                CalleeFile::Unaddressed
            ));
        }
        super::place_node_types(&mut packages, "22.14.0");
        let roots = CalleeRoots::from_packages(packages);
        let CalleeFile::Package(target) = callee_file(&roots, &[tree], &caller, call(&uri))? else {
            return Err("runtime callee".into());
        };
        assert!(
            matches!(target.package(), CalleePackage::Runtime(runtime) if runtime.runtime == "node" && runtime.version == "22.14.0")
        );
        assert_eq!(target.path().as_str(), "fs.d.ts");
        assert!(target.needs_installed_position());
        assert!(!callee(target.package().clone(), "fs.js").needs_installed_position());
        assert!(
            !callee(
                CalleePackage::Installed(identity("npm", "other", "1.0.0")),
                "fs.d.ts"
            )
            .needs_installed_position()
        );
        assert_eq!(
            target.package().namespace(),
            Some(StandardLibrary::Node.symbol_namespace())
        );
        let local: Uri = "file:///work/example-project/src/fs.d.ts".parse()?;
        assert!(
            matches!(callee_file(&roots, &[tree], &caller, call(&local))?, CalleeFile::Project(path) if path.as_str() == "src/fs.d.ts")
        );
        Ok(())
    }

    #[test]
    fn callee_files_split_by_the_root_holding_them() -> TestResult {
        let caller = SymbolAddress::parse("rift://symbol/python/app#hello")?;
        let roots = CalleeRoots::from_packages(vec![PackageRoot::within(
            &TreeRoot::from_slash_form("/ws/.venv/lib/python3.12/site-packages")?,
            ProjectPath::new("greeting")?,
            identity("pypi", "greeting", "1.0.0"),
        )]);
        let trees = [Path::new("/ws")];
        let classify = |text: &str| -> Result<String, Box<dyn std::error::Error>> {
            let uri: Uri = text.parse()?;
            Ok(match callee_file(&roots, &trees, &caller, call(&uri))? {
                CalleeFile::Project(path) => format!("project {path}"),
                CalleeFile::Package(held) => format!(
                    "{}/{} {}",
                    held.package().manager(),
                    held.package().name(),
                    held.path()
                ),
                CalleeFile::Unaddressed => "unaddressed".to_owned(),
            })
        };
        assert_eq!(classify("file:///ws/app.py")?, "project app.py");
        assert_eq!(
            classify("file:///ws/.venv/lib/python3.12/site-packages/greeting/core.py")?,
            "pypi/greeting greeting/core.py"
        );
        assert_eq!(
            classify("vendored://stdlib/json/__init__.pyi")?,
            "stdlib/python json/__init__.pyi"
        );
        assert_eq!(classify("vendored://stdlib/../escape.pyi")?, "unaddressed");
        assert_eq!(classify("untitled:scratch.py")?, "unaddressed");
        assert_eq!(classify("file:///elsewhere/lib.py")?, "unaddressed");
        let hosted: Uri = "file://build-host/ws/app.py".parse()?;
        assert!(
            callee_file(&roots, &trees, &caller, call(&hosted)).is_err(),
            "a URI the rules refuse is the engine's fault, not an absent root"
        );
        let address = roots.address(&trees, &"file:///ws/app.py".parse()?)?;
        assert!(matches!(address, Some(EngineAddress::Project(_))));
        Ok(())
    }
}
