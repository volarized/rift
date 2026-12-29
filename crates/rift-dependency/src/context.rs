//! The static dependency context: what a workspace's manifests and lockfiles state.
//!
//! [`resolve_context`] runs every shipped resolver's [`DependencyResolver::context`]
//! over one workspace and merges what they read into a [`DependencyContext`]. The pass
//! reads static files alone: it takes a [`StaticInputs`], which offers a file read and a
//! directory listing and nothing else, so no toolchain runs and no environment value is
//! read. The standard library pass adds its entries after, through
//! [`DependencyContext::add_standard_libraries`].

mod observations;
mod selection;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rift_protocol::dependencies::{
    ConfiguredPackage, PackageAvailability, PackageContextEntry, PackageSelector, RequestedPackage,
};
use rift_protocol::identity::{SymbolAddressNamespace, SymbolNamespace};
use rift_protocol::read::ProjectPath;

use crate::manifest::claimed_manifests;
use crate::reading::{InputReadings, bytes_max};
use crate::resolver::{
    ContextRequest, DependencyResolver, PACKAGES_MAX, ResolverName, StaticInputs,
};
use crate::stdlib::{LanguageVersion, StandardLibrary, StandardLibraryAnswer};
use crate::uv::SitePackages;

/// One thing a resolver or a standard library probe could not read, or the entries of
/// one package manager a read left out past its entry bound.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Degradation {
    /// What degraded, as the `resolver` field of a `package_context_degraded` warning
    /// names it.
    pub resolver: Degraded,
    /// What could not be read, and what the context carries instead.
    pub reason: String,
}

/// What one [`Degradation`] names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Degraded {
    /// A resolver, or a standard library entry's probe, read less than the workspace
    /// states.
    Resolver(ResolverName),
    /// The version command failed, so this library has no release selector.
    Version(StandardLibrary),
    /// A read left out this package manager's entries sorted last, past the entry bound
    /// [`DependencyContext::with_requested`] holds it to. The manager is spelled as the
    /// entries spell it, such as `pypi`.
    Manager(String),
    /// The read of the whole context failed: the context holds no entry until a later
    /// read answers.
    Context,
}

impl Degraded {
    /// The spelling a `package_context_degraded` warning carries: the resolver's name,
    /// or the package manager's.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Resolver(resolver) => resolver.as_str(),
            Self::Version(library) => library.resolver().as_str(),
            Self::Manager(manager) => manager,
            Self::Context => "context",
        }
    }
}

impl std::fmt::Display for Degraded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<ResolverName> for Degraded {
    fn from(resolver: ResolverName) -> Self {
        Self::Resolver(resolver)
    }
}

/// Where one package the workspace depends on is installed on this machine.
///
/// The context keeps install folders off the wire: the request to the global API carries
/// the entries alone. A caller maps a path below a folder to the package that owns it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallFolder {
    /// The defining package or runtime origin the lockfile or probe established.
    pub origin: rift_protocol::read::SourceLocation,
    /// Where the package's files stand.
    pub location: InstallLocation,
}

/// Where one installed package's files stand.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum InstallLocation {
    /// An absolute folder a package's files take their path below: an npm package's
    /// `node_modules/<name>` folder, nested copies included, resolved through any link the
    /// install made, the Rust standard library below the sysroot, or a registry package
    /// that library vendors, in its `vendor/<name>-<version>` folder.
    Path(PathBuf),
    /// One import folder or single-file module a Python distribution's `RECORD` lists,
    /// such as `jwt` or `six.py`. A file below it takes that path, then its own path below
    /// the folder, as its path in the package, so `site-packages/jwt/api_jwt.py` is
    /// `jwt/api_jwt.py` of `PyJWT`.
    ImportRoot {
        /// The absolute `site-packages` folder the distribution installed into.
        site_packages: PathBuf,
        /// The import root below `site_packages`, with forward slashes.
        root: String,
    },
    /// The `<name>-<version>` folder Cargo unpacks a registry package into, below each
    /// registry source folder, `~/.cargo/registry/src/<index>/`. Cargo names the index
    /// folder by a hash of the registry's URL, so the pass mints the folder name from the
    /// lockfile's name and version and reads no package cache to find the index.
    CargoRegistry(String),
}

/// What one resolver read from a workspace's manifests and lockfiles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextAnswer {
    /// The packages the resolver's manifests and lockfiles state.
    pub entries: Vec<PackageContextEntry>,
    /// Package namespaces these manifests declare for project source.
    pub package_namespaces: BTreeSet<SymbolAddressNamespace>,
    /// Where the pinned packages are installed on this machine, for those the answer
    /// could locate.
    pub install_folders: Vec<InstallFolder>,
    /// The visible workspace paths the resolver read. A change to any of them makes the
    /// answer stale.
    pub inputs: Vec<ProjectPath>,
    /// Everything the resolver could not read, in the order it met each.
    pub degradations: Vec<String>,
    /// The project environments the resolver listed for installed packages, one per
    /// lockfile, as they stood when it read them.
    pub environments: Vec<EnvironmentObservation>,
    /// The manifest or lockfile that states each entry, by the fields entries merge on;
    /// the first file to state an entry stands.
    pub files: BTreeMap<EntryKey, ProjectPath>,
}

impl ContextAnswer {
    /// Takes one entry `file` states.
    pub(crate) fn push_entry(&mut self, entry: PackageContextEntry, file: &ProjectPath) {
        self.files
            .entry(entry_key(&entry))
            .or_insert_with(|| file.clone());
        self.entries.push(entry);
    }

    pub(crate) fn declare_package_namespace(&mut self, manager: &str, name: &str) {
        let namespace = SymbolNamespace::Package {
            manager: manager.to_owned(),
            registry: (),
            name: name.to_owned(),
        };
        if namespace.namespace_iri().is_ok() {
            self.package_namespaces.insert(namespace);
        }
    }
}

/// One project environment as a resolver listed it: the folder holding the lockfile, and
/// what [`SitePackages::observe`] answered beside it.
///
/// The environment sits outside every visible path, `.venv` holding its own `.gitignore`,
/// so no changed path reports a distribution `uv sync` installs from an unchanged
/// lockfile. Observing the same folder again and comparing is what reports it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvironmentObservation {
    /// The folder holding the lockfile the environment sits beside.
    pub directory: PathBuf,
    /// The environment's `site-packages` and its listing; `None` when no layout stood.
    pub site_packages: Option<SitePackages>,
}

impl EnvironmentObservation {
    /// The project environment beside `directory`, observed through `inputs`.
    #[must_use]
    pub fn observe(directory: &Path, inputs: &mut dyn StaticInputs) -> Self {
        Self {
            directory: directory.to_path_buf(),
            site_packages: SitePackages::observe(directory, inputs),
        }
    }

    /// Whether the environment lists differently now than when this observation was made.
    #[must_use]
    pub fn moved(&self, inputs: &mut dyn StaticInputs) -> bool {
        SitePackages::observe(&self.directory, inputs) != self.site_packages
    }
}

/// The packages one workspace depends on, as its manifests, lockfiles, the `[dependencies]`
/// `packages` list, and its languages' standard libraries state them.
///
/// Entries carry an exact version a lockfile pins or a requirement a manifest declares,
/// never both and never neither. Two entries sharing a package manager, a name, and a
/// selector merge into one, and the first answer's availability stands. Where some input
/// pins an exact version of a package, the requirements declared for that package are
/// dropped: the pin is the stronger answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DependencyContext {
    observations: Option<rift_protocol::context::ResolverInputs>,
    entries_max: Option<usize>,
    entries: Vec<PackageContextEntry>,
    package_namespaces: BTreeSet<SymbolAddressNamespace>,
    install_folders: Vec<InstallFolder>,
    inputs: BTreeSet<ProjectPath>,
    degradations: Vec<Degradation>,
    libraries: BTreeSet<StandardLibrary>,
    versions: BTreeMap<StandardLibrary, LanguageVersion>,
    typescript_version: Option<LanguageVersion>,
    environments: Vec<EnvironmentObservation>,
    files: BTreeMap<EntryKey, ProjectPath>,
    readings: InputReadings,
}

impl DependencyContext {
    /// The context of a workspace whose read failed: no entry, and the one degradation
    /// that names the failed read with `reason`.
    #[must_use]
    pub fn unavailable(reason: String) -> Self {
        Self {
            degradations: vec![Degradation {
                resolver: Degraded::Context,
                reason,
            }],
            ..Self::default()
        }
    }

    /// Every package the workspace depends on, in manager, name, then selector order.
    #[must_use]
    pub fn entries(&self) -> &[PackageContextEntry] {
        &self.entries
    }

    /// The project package namespaces declared by the accepted manifests.
    #[must_use]
    pub const fn package_namespaces(&self) -> &BTreeSet<SymbolAddressNamespace> {
        &self.package_namespaces
    }

    /// The entries no public registry serves, in manager, name, then selector order.
    pub fn unavailable_entries(&self) -> impl Iterator<Item = &PackageContextEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.availability != PackageAvailability::Canonical)
    }

    /// Where the packages this context names are installed on this machine, in package
    /// then location order. The request to the global API never carries them.
    pub fn install_folders(&self) -> impl Iterator<Item = &InstallFolder> {
        self.install_folders.iter()
    }

    /// Takes `folders` beside the ones held, keeping each folder once, in package then
    /// location order.
    fn locate(&mut self, folders: impl IntoIterator<Item = InstallFolder>) {
        self.install_folders.extend(folders);
        self.install_folders
            .sort_by(|left, right| install_order(left).cmp(&install_order(right)));
        self.install_folders.dedup();
    }

    /// The visible workspace paths the context was read from, in path order.
    pub fn inputs(&self) -> impl Iterator<Item = &ProjectPath> {
        self.inputs.iter()
    }

    /// Identity and absence observations captured during static dependency discovery.
    #[must_use]
    pub const fn resolver_inputs(&self) -> Option<&rift_protocol::context::ResolverInputs> {
        self.observations.as_ref()
    }

    /// Whether resolver changes require resolving an occurrence again, including failed lookups.
    /// Without complete per-occurrence observations, any captured context input change invalidates it.
    #[must_use]
    pub fn invalidates_occurrence(
        &self,
        next: &Self,
        occurrence: Option<&rift_protocol::context::ResolverInputs>,
    ) -> bool {
        let bindings_changed = self.entries_max != next.entries_max
            || self.environments != next.environments
            || self.inputs != next.inputs
            || self.entries != next.entries
            || self.package_namespaces != next.package_namespaces
            || self.install_folders != next.install_folders
            || self.libraries != next.libraries
            || self.versions != next.versions
            || self.typescript_version != next.typescript_version
            || self.degradations != next.degradations;
        if bindings_changed {
            return true;
        }
        match (self.resolver_inputs(), next.resolver_inputs()) {
            (Some(before), Some(after)) => before.invalidates(after, occurrence),
            _ => true,
        }
    }

    /// Whether a change to `path` makes this context stale.
    ///
    /// An [unavailable](Self::unavailable) context read no input, so it depends on every
    /// path a read takes as one: each manifest and lockfile a resolver claims, and each
    /// standard library pin.
    #[must_use]
    pub fn depends_on(&self, path: &ProjectPath) -> bool {
        self.inputs.contains(path) || (self.is_unavailable() && crate::is_context_input(path))
    }

    /// This context after an edit to its inputs at `paths`, below `root`, or `None` when the
    /// edit moved a value the context was read from.
    ///
    /// Each input is read again through `inputs`, and the values its readers take are
    /// compared with the ones this context was read from: a comment, or a key no reader
    /// takes, leaves the context as it was, with the edited files' new identities. The values
    /// compared are the context's own, so an edit that landed while the context was read is
    /// judged by what that read saw. An input the context was not read from, one whose
    /// readers take the whole file, and one past its bound answer `None`.
    ///
    /// The work is one bounded read and one parse per path, up to the first that moved.
    #[must_use]
    pub fn after_edits_to(
        &self,
        root: &Path,
        paths: &[ProjectPath],
        inputs: &mut dyn StaticInputs,
    ) -> Option<Self> {
        let collection = inputs.collection();
        let mut observations = self.observations.clone()?;
        for path in paths {
            let held = self.readings.get(path)?;
            let mut observed = observations::ObservedInputs::new(root, inputs);
            let _ = observed.read_file(&root.join(&path.0), bytes_max(path, collection));
            let observed = observed.finish();
            if observed.readings.get(path) != Some(held) {
                return None;
            }
            observations = observations.observed_again(observed.observations?.inputs());
        }
        Some(Self {
            observations: Some(observations),
            ..self.clone()
        })
    }

    /// Whether this context stands for a read that failed.
    fn is_unavailable(&self) -> bool {
        self.degradations
            .iter()
            .any(|degradation| degradation.resolver == Degraded::Context)
    }

    /// Whether the context listed a project environment when it was read, which only a
    /// resolver that read a lockfile does.
    #[must_use]
    pub fn observes_project_environment(&self) -> bool {
        !self.environments.is_empty()
    }

    /// Whether some project environment the context listed lists differently now, which
    /// makes the context stale although no input path changed.
    ///
    /// The work is one [`SitePackages::observe`] per lockfile the context read, and none
    /// for a context that observes no environment.
    #[must_use]
    pub fn project_environment_moved(&self, inputs: &mut dyn StaticInputs) -> bool {
        self.environments
            .iter()
            .any(|observation| observation.moved(inputs))
    }

    /// The standard libraries the workspace's languages named when the context was
    /// read. A change that adds a language's first visible path or removes its last
    /// makes the context stale.
    #[must_use]
    pub const fn standard_libraries(&self) -> &BTreeSet<StandardLibrary> {
        &self.libraries
    }

    /// The failed version command and repair for a runtime.
    #[must_use]
    pub fn version_failure(&self, runtime: &str) -> Option<&str> {
        let library = StandardLibrary::from_runtime(runtime)?;
        self.degradations
            .iter()
            .find(|item| item.resolver == Degraded::Version(library))
            .map(|item| item.reason.as_str())
    }

    /// The language versions read for the standard libraries, with kind and origin file.
    #[must_use]
    pub const fn standard_library_versions(&self) -> &BTreeMap<StandardLibrary, LanguageVersion> {
        &self.versions
    }

    /// The TypeScript library version and the file that declares it.
    #[must_use]
    pub const fn typescript_version(&self) -> Option<&LanguageVersion> {
        self.typescript_version.as_ref()
    }

    /// The language version read for one entry: a standard library's own, or the
    /// TypeScript library version for the npm `typescript` package, when the entry states
    /// that version's selector. `None` for every other entry, for an entry stating another
    /// version, such as a second `typescript` release a lockfile pins, and for a library
    /// whose version no file states and no probe reported.
    #[must_use]
    pub fn declared_version(&self, entry: &PackageContextEntry) -> Option<&LanguageVersion> {
        let version = if entry.manager == crate::stdlib::STANDARD_LIBRARY_MANAGER {
            self.versions
                .iter()
                .find(|(library, _)| library.name() == entry.name)
                .map(|(_, version)| version)
        } else if entry.manager == crate::node::NPM_MANAGER
            && entry.name == crate::stdlib::TYPESCRIPT_PACKAGE
        {
            self.typescript_version.as_ref()
        } else {
            None
        }?;
        let (stated_version, stated_requirement) = match version.selector() {
            PackageSelector::Version(value) => (Some(value), None),
            PackageSelector::Requirement(value) => (None, Some(value)),
        };
        (entry.version == stated_version && entry.requirement == stated_requirement)
            .then_some(version)
    }

    /// The manifest or lockfile that states one entry, such as `Cargo.toml` for a
    /// requirement or `Cargo.lock` for a pinned version. `None` for a standard library,
    /// a configured or requested package, and an entry this context does not hold.
    #[must_use]
    pub fn file(&self, entry: &PackageContextEntry) -> Option<&ProjectPath> {
        self.files.get(&entry_key(entry))
    }

    /// Everything the resolvers and probes could not read, in resolver order.
    #[must_use]
    pub fn degradations(&self) -> &[Degradation] {
        &self.degradations
    }

    /// Whether any input went unread, invalid, or over its bound.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        !self.degradations.is_empty()
    }

    /// This context as one read sends it: every entry held for a package `requested`
    /// names leaves, and each requested package joins as the entry
    /// [`RequestedPackage::context_entry`] builds.
    ///
    /// A requested version replaces every version held for the same manager, name and
    /// registry. Entries with another registry or a nonregistry source remain distinct.
    /// A package the workspace lacks is added. Identical requested entries merge.
    ///
    /// The result stays within the smaller of `entries_max` and [`PACKAGES_MAX`]: a
    /// caller passes the entry bound the global API advertises for one resolution request,
    /// or [`PACKAGES_MAX`] before it knows one. Past the bound the held entries sorted last
    /// leave first, the standard library entries among the first, as they are the last the
    /// context itself takes; the requested entries leave only once every held entry has, the
    /// ones sorted last first, since the read names them. Each package manager whose held
    /// entries left gets one [`Degraded::Manager`] degradation counting them, then each
    /// whose requested entries left gets one more. The work is linear in the entries held
    /// plus the ones requested.
    #[must_use]
    pub fn with_requested(&self, requested: &[RequestedPackage], entries_max: usize) -> Self {
        let entries_max = entries_max.min(self.entries_max.unwrap_or(PACKAGES_MAX));
        let named: BTreeSet<(&str, &str, Option<&str>)> = requested
            .iter()
            .map(|package| {
                (
                    package.manager.as_str(),
                    package.name.as_str(),
                    package.registry.as_deref(),
                )
            })
            .collect();
        let mut added: Vec<PackageContextEntry> = requested
            .iter()
            .map(RequestedPackage::context_entry)
            .collect();
        added.sort();
        added.dedup();
        let mut kept: Vec<PackageContextEntry> = self
            .entries
            .iter()
            .filter(|entry| {
                !named.contains(&(
                    entry.manager.as_str(),
                    entry.name.as_str(),
                    entry.registry.as_deref(),
                ))
            })
            .cloned()
            .collect();
        let requested_displaced = added.split_off(entries_max.min(added.len()));
        let room = entries_max - added.len();
        let displaced = kept.split_off(room.min(kept.len()));
        let mut degradations = self.degradations.clone();
        degradations.extend(Displacement::Held.degradations(&kept, &displaced, entries_max));
        degradations.extend(Displacement::Requested.degradations(
            &added,
            &requested_displaced,
            entries_max,
        ));
        let mut entries = kept;
        entries.append(&mut added);
        entries.sort();
        Self {
            observations: self.observations.clone(),
            entries,
            entries_max: self.entries_max,
            package_namespaces: self.package_namespaces.clone(),
            install_folders: self.install_folders.clone(),
            inputs: self.inputs.clone(),
            degradations,
            libraries: self.libraries.clone(),
            versions: self.versions.clone(),
            typescript_version: self.typescript_version.clone(),
            environments: self.environments.clone(),
            files: self.files.clone(),
            readings: self.readings.clone(),
        }
    }

    /// Adds the standard library entries, one per package: an entry whose manager and
    /// name the context already holds is left out, so a lockfile's exact `typescript`
    /// wins over a manifest requirement, and the service never meets two entries for
    /// one package. Past [`PACKAGES_MAX`] an entry is dropped like any other.
    pub fn add_standard_libraries(&mut self, answer: StandardLibraryAnswer) {
        let held: BTreeSet<(String, String)> = self
            .entries
            .iter()
            .map(|entry| (entry.manager.clone(), entry.name.clone()))
            .collect();
        for entry in answer.entries {
            if held.contains(&(entry.manager.clone(), entry.name.clone()))
                || self.entries.len() >= self.entries_max.unwrap_or(PACKAGES_MAX)
            {
                continue;
            }
            self.entries.push(entry);
        }
        self.entries.sort();
        self.locate(answer.install_folders);
        self.inputs.extend(answer.inputs);
        self.readings.extend(answer.readings);
        self.libraries.extend(answer.libraries);
        self.versions.extend(answer.versions);
        self.degradations.extend(answer.failed_versions.into_iter().map(|(library, reason)| {
            Degradation {
                resolver: Degraded::Version(library),
                reason: format!("{reason}. Fix the toolchain so the version command succeeds in the project folder, then restart the workspace server."),
            }
        }));
        if let Some(version) = answer.typescript_version {
            self.typescript_version = Some(version);
        }
        self.degradations
            .extend(
                answer
                    .degradations
                    .into_iter()
                    .map(|(resolver, reason)| Degradation {
                        resolver: resolver.into(),
                        reason,
                    }),
            );
    }
}

// Under the compiled bound every requested entry stays in `with_requested`, with room
// for the context beside it; only a smaller advertised bound cuts requested entries.
const _: () = assert!(rift_protocol::dependencies::REQUESTED_PACKAGES_MAX < PACKAGES_MAX);

/// Which entries of a read left past its entry bound: the ones the context held, or the
/// ones the request named, which leave only after every held entry has.
#[derive(Clone, Copy, Debug)]
enum Displacement {
    Held,
    Requested,
}

impl Displacement {
    /// One degradation per package manager whose entries `displaced` holds, counting them
    /// against the entries of that manager the read `kept`, in manager order.
    fn degradations(
        self,
        kept: &[PackageContextEntry],
        displaced: &[PackageContextEntry],
        entries_max: usize,
    ) -> Vec<Degradation> {
        let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        for entry in displaced {
            counts.entry(entry.manager.as_str()).or_default().1 += 1;
        }
        for entry in kept {
            if let Some((kept_count, _)) = counts.get_mut(entry.manager.as_str()) {
                *kept_count += 1;
            }
        }
        counts
            .into_iter()
            .map(|(manager, (kept_count, dropped_count))| Degradation {
                resolver: Degraded::Manager(manager.to_owned()),
                reason: self.reason(dropped_count, kept_count + dropped_count, entries_max),
            })
            .collect()
    }

    /// Why `dropped_count` of `total_count` entries left under `entries_max`, for a reader.
    fn reason(self, dropped_count: usize, total_count: usize, entries_max: usize) -> String {
        match self {
            Self::Held => format!(
                "{dropped_count} of {total_count} packages were not reported: at most \
                 {entries_max} are carried per read, the requested packages first"
            ),
            Self::Requested => format!(
                "{dropped_count} of {total_count} requested packages were not reported: at \
                 most {entries_max} are carried per read, and every other package left first"
            ),
        }
    }
}

/// Reads the static dependency context of one workspace.
///
/// Each resolver receives every visible path carrying its manifest file name, in path
/// order. A resolver claiming no visible manifest does not run. `configured` merges first, so an entry the operator names keeps its place when
/// the whole list meets [`PACKAGES_MAX`]; a configured entry stating both selectors or
/// neither contributes nothing, the case configuration acceptance already refuses. The
/// work is proportional to the visible path count plus the bytes each resolver reads.
pub fn resolve_context(
    root: &Path,
    visible: &[ProjectPath],
    resolvers: &[&dyn DependencyResolver],
    inputs: &mut dyn StaticInputs,
    configured: &[ConfiguredPackage],
) -> DependencyContext {
    let collection = inputs.collection();
    let mut observed = observations::ObservedInputs::new(root, inputs);
    let mut merge = ContextMerge {
        entries_max: Some(usize::try_from(collection.packages).unwrap_or(usize::MAX)),
        ..ContextMerge::default()
    };
    merge.configured(configured);
    for resolver in resolvers {
        let manifests = claimed_manifests(visible, resolver.manifest_file_name());
        if manifests.is_empty() {
            continue;
        }
        let request = ContextRequest {
            root,
            manifests: &manifests,
        };
        merge.answer(resolver.name(), resolver.context(&request, &mut observed));
    }
    let observed = observed.finish();
    merge.inputs.extend(observed.paths);
    let mut context = merge.build();
    context.observations = observed.observations;
    context.readings = observed.readings;
    context
}

/// The order install folders keep: defining origin, then location.
fn install_order(
    folder: &InstallFolder,
) -> (&rift_protocol::read::SourceLocation, &InstallLocation) {
    (&folder.origin, &folder.location)
}

/// The separators that open a version's pre-release and build metadata.
const VERSION_METADATA: [char; 2] = ['-', '+'];
/// The release numbers a whole version states: major, minor, and patch.
const VERSION_NUMBERS: usize = 3;

/// Whether a version states all three release numbers and no wildcard.
///
/// Every ecosystem's pin rests on this: Cargo's `=1.2.3`, npm's bare `1.2.3`, and a PEP
/// 508 `==1.2.3` each name one release only when the version behind the operator is
/// whole.
pub(crate) fn is_whole_version(version: &str) -> bool {
    let release = version.split(VERSION_METADATA).next().unwrap_or(version);
    let numbers: Vec<&str> = release.split('.').collect();
    numbers.len() == VERSION_NUMBERS
        && numbers
            .iter()
            .all(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The fields two context entries merge on: manager, name, registry and selector.
pub type EntryKey = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The fields `entry` merges on.
fn entry_key(entry: &PackageContextEntry) -> EntryKey {
    (
        entry.manager.clone(),
        entry.name.clone(),
        entry.registry.clone(),
        entry.version.clone(),
        entry.requirement.clone(),
    )
}

/// Every resolver's answer folded into one context, under [`PACKAGES_MAX`].
#[derive(Default)]
struct ContextMerge {
    entries_max: Option<usize>,
    entries: BTreeMap<EntryKey, PackageContextEntry>,
    package_namespaces: BTreeSet<SymbolAddressNamespace>,
    install_folders: Vec<InstallFolder>,
    inputs: BTreeSet<ProjectPath>,
    degradations: Vec<Degradation>,
    environments: Vec<EnvironmentObservation>,
    files: BTreeMap<EntryKey, ProjectPath>,
}

impl ContextMerge {
    /// Takes the operator's own list.
    ///
    /// A validated explicit registry establishes the owner. Missing registry evidence
    /// retains the selector with `registry_unresolved` availability.
    fn configured(&mut self, configured: &[ConfiguredPackage]) {
        for package in configured {
            let Some(selector) = package.selector() else {
                continue;
            };
            let registry = package.registry.as_ref().filter(|_| {
                rift_protocol::dependencies::registry_valid(package.registry.as_deref())
            });
            let mut entry = PackageContextEntry::new(
                &package.manager,
                &package.name,
                selector,
                if registry.is_some() {
                    PackageAvailability::Canonical
                } else {
                    PackageAvailability::RegistryUnresolved
                },
            );
            entry.registry = registry.cloned();
            self.insert(entry);
        }
    }

    /// Takes one resolver's answer, reporting what the entry bound dropped.
    fn answer(&mut self, resolver: ResolverName, answer: ContextAnswer) {
        let mut dropped_count = 0_usize;
        let offered_count = answer.entries.len();
        for entry in answer.entries {
            if !self.insert(entry) {
                dropped_count += 1;
            }
        }
        for (key, file) in answer.files {
            if self.entries.contains_key(&key) {
                self.files.entry(key).or_insert(file);
            }
        }
        self.package_namespaces.extend(answer.package_namespaces);
        self.install_folders.extend(answer.install_folders);
        self.inputs.extend(answer.inputs);
        self.environments.extend(answer.environments);
        self.degradations
            .extend(answer.degradations.into_iter().map(|reason| Degradation {
                resolver: resolver.into(),
                reason,
            }));
        if dropped_count > 0 {
            let maximum = self.entries_max.unwrap_or(PACKAGES_MAX);
            self.degradations.push(Degradation {
                resolver: resolver.into(),
                reason: format!(
                    "{dropped_count} of {offered_count} packages were not reported: at most \
                     {maximum} are carried per workspace"
                ),
            });
        }
    }

    /// Takes one entry, or answers `false` once the accepted package bound is reached. An entry
    /// whose key already stands merges into it, and the standing availability wins.
    fn insert(&mut self, entry: PackageContextEntry) -> bool {
        let key = entry_key(&entry);
        if self.entries.contains_key(&key) {
            return true;
        }
        if self.entries.len() >= self.entries_max.unwrap_or(PACKAGES_MAX) {
            return false;
        }
        self.entries.insert(key, entry);
        true
    }

    /// The finished context: entries in manager, name, then selector order, with every
    /// requirement for a package some input pins already dropped.
    fn build(self) -> DependencyContext {
        let pinned: BTreeSet<(String, String, Option<String>)> = self
            .entries
            .values()
            .filter(|entry| entry.version.is_some())
            .map(|entry| {
                (
                    entry.manager.clone(),
                    entry.name.clone(),
                    entry.registry.clone(),
                )
            })
            .collect();
        let entries: Vec<PackageContextEntry> = self
            .entries
            .into_values()
            .filter(|entry| {
                entry.version.is_some()
                    || !pinned.contains(&(
                        entry.manager.clone(),
                        entry.name.clone(),
                        entry.registry.clone(),
                    ))
            })
            .collect();
        let mut files = self.files;
        let kept: BTreeSet<EntryKey> = entries.iter().map(entry_key).collect();
        files.retain(|key, _| kept.contains(key));
        let mut context = DependencyContext {
            observations: None,
            entries,
            entries_max: self.entries_max,
            package_namespaces: self.package_namespaces,
            install_folders: Vec::new(),
            inputs: self.inputs,
            degradations: self.degradations,
            libraries: BTreeSet::new(),
            versions: BTreeMap::new(),
            typescript_version: None,
            environments: self.environments,
            files,
            readings: InputReadings::new(),
        };
        context.locate(self.install_folders);
        context
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::fixture::RecordedInspector;

    const ROOT: &str = "/workspace";

    fn project(path: &str) -> ProjectPath {
        ProjectPath(path.to_owned())
    }

    fn pinned(name: &str, version: &str) -> PackageContextEntry {
        let mut entry = PackageContextEntry::new(
            "probe",
            name,
            PackageSelector::Version(version.to_owned()),
            PackageAvailability::Canonical,
        );
        entry.registry = Some("registry.example".to_owned());
        entry
    }

    fn declared(name: &str, requirement: &str) -> PackageContextEntry {
        PackageContextEntry::new(
            "probe",
            name,
            PackageSelector::Requirement(requirement.to_owned()),
            PackageAvailability::Path,
        )
    }

    #[test]
    fn test_registry_owners_remain_distinct_through_merge_and_requested_replacement() {
        let mut first = pinned("serde", "1.0.228");
        first.registry = Some("first.example".to_owned());
        let mut second = first.clone();
        second.registry = Some("second.example".to_owned());
        let mut second_requirement = second.clone();
        second_requirement.version = None;
        second_requirement.requirement = Some("^1".to_owned());
        let mut third_requirement = second_requirement.clone();
        third_requirement.registry = Some("third.example".to_owned());
        let context = resolve(
            &ProbeResolver {
                entries: vec![
                    second.clone(),
                    first.clone(),
                    second_requirement,
                    third_requirement.clone(),
                ],
                degradations: Vec::new(),
            },
            &[],
        );
        assert_eq!(
            context.entries(),
            &[first.clone(), second.clone(), third_requirement]
        );
        let mut replacement = requested("serde", Some("2.0.0"));
        replacement.registry = Some("first.example".to_owned());
        let read = context.with_requested(&[replacement], PACKAGES_MAX);
        assert_eq!(read.entries().len(), 3);
        assert!(
            read.entries()
                .iter()
                .any(|entry| entry.registry == first.registry
                    && entry.version.as_deref() == Some("2.0.0"))
        );
        assert!(read.entries().contains(&second));

        let mut configured_first = configured_package("same", Some("1.0.0"));
        configured_first.registry = Some("first.example".to_owned());
        let mut configured_second = configured_first.clone();
        configured_second.registry = Some("second.example".to_owned());
        let mut unresolved = configured_package("unknown", Some("1.0.0"));
        unresolved.registry = None;
        let mut invalid = configured_package("invalid", Some("1.0.0"));
        invalid.registry = Some("user:secret@registry.example".to_owned());
        let context = resolve(
            &ProbeResolver {
                entries: Vec::new(),
                degradations: Vec::new(),
            },
            &[configured_second, configured_first, unresolved, invalid],
        );
        assert_eq!(context.entries().len(), 4);
        for entry in context
            .entries()
            .iter()
            .filter(|entry| entry.name != "same")
        {
            assert_eq!(entry.availability, PackageAvailability::RegistryUnresolved);
            assert!(entry.registry.is_none());
        }
        assert_eq!(
            context.entries()[1].registry.as_deref(),
            Some("first.example")
        );
        assert_eq!(
            context.entries()[2].registry.as_deref(),
            Some("second.example")
        );
    }

    fn configured_package(name: &str, version: Option<&str>) -> ConfiguredPackage {
        ConfiguredPackage {
            manager: "probe".to_owned(),
            name: name.to_owned(),
            registry: Some("registry.example".to_owned()),
            version: version.map(str::to_owned),
            requirement: None,
        }
    }

    /// A resolver claiming `probe.toml` that answers the entries it was handed.
    #[derive(Debug)]
    struct ProbeResolver {
        entries: Vec<PackageContextEntry>,
        degradations: Vec<String>,
    }

    impl DependencyResolver for ProbeResolver {
        fn name(&self) -> ResolverName {
            ResolverName::Cargo
        }

        fn manifest_file_name(&self) -> &'static str {
            "probe.toml"
        }

        fn lockfile_file_name(&self) -> &'static str {
            "probe.lock"
        }

        fn context(
            &self,
            request: &ContextRequest<'_>,
            _inputs: &mut dyn StaticInputs,
        ) -> ContextAnswer {
            ContextAnswer {
                entries: self.entries.clone(),
                package_namespaces: BTreeSet::new(),
                install_folders: self
                    .entries
                    .iter()
                    .filter_map(|entry| {
                        let version = entry.version.clone()?;
                        Some(InstallFolder {
                            origin: rift_protocol::read::SourceLocation::Dependency {
                                package: rift_protocol::read::PackageIdentity {
                                    manager: entry.manager.clone(),
                                    registry: "crates.io".to_owned(),
                                    name: entry.name.clone(),
                                    version,
                                },
                            },
                            location: InstallLocation::Path(PathBuf::from(format!(
                                "/installed/{}",
                                entry.name
                            ))),
                        })
                    })
                    .collect(),
                inputs: request.manifests.to_vec(),
                degradations: self.degradations.clone(),
                environments: Vec::new(),
                files: self
                    .entries
                    .iter()
                    .map(|entry| (entry_key(entry), project("probe.toml")))
                    .collect(),
            }
        }
    }

    fn resolve(resolver: &ProbeResolver, configured: &[ConfiguredPackage]) -> DependencyContext {
        let visible = [project("probe.toml"), project("src/lib.rs")];
        let mut inputs = RecordedInspector::default();
        resolve_context(
            Path::new(ROOT),
            &visible,
            &[resolver],
            &mut inputs,
            configured,
        )
    }

    #[test]
    fn test_duplicates_merge_by_manager_name_and_selector_in_deterministic_order() {
        let resolver = ProbeResolver {
            entries: vec![
                pinned("tokio", "1.53.1"),
                pinned("serde", "1.0.228"),
                pinned("tokio", "1.53.1"),
                declared("itoa", "^1"),
                declared("itoa", "^1"),
            ],
            degradations: Vec::new(),
        };

        let context = resolve(&resolver, &[]);

        let spelled: Vec<String> = context
            .entries()
            .iter()
            .map(|entry| {
                let selector = entry
                    .version
                    .as_deref()
                    .or(entry.requirement.as_deref())
                    .unwrap_or_default();
                format!("{}@{selector}", entry.name)
            })
            .collect();
        assert_eq!(spelled, ["itoa@^1", "serde@1.0.228", "tokio@1.53.1"]);
        assert!(!context.is_degraded());
        assert!(context.depends_on(&project("probe.toml")));
        assert!(!context.depends_on(&project("src/lib.rs")));
        assert_eq!(
            context.inputs().collect::<Vec<_>>(),
            [&project("probe.toml")]
        );
    }

    #[test]
    fn test_a_requirement_is_dropped_where_an_input_pins_the_same_package() {
        let mut requirement = pinned("serde", "1.0.228");
        requirement.version = None;
        requirement.requirement = Some("^1.0".to_owned());
        let resolver = ProbeResolver {
            entries: vec![
                requirement,
                pinned("serde", "1.0.228"),
                declared("itoa", "^1"),
            ],
            degradations: Vec::new(),
        };

        let context = resolve(&resolver, &[]);

        let spelled: Vec<String> = context
            .entries()
            .iter()
            .map(|entry| {
                let selector = entry
                    .version
                    .as_deref()
                    .or(entry.requirement.as_deref())
                    .unwrap_or_default();
                format!("{}@{selector}", entry.name)
            })
            .collect();
        assert_eq!(spelled, ["itoa@^1", "serde@1.0.228"]);
    }

    #[test]
    fn test_configured_entries_merge_with_discovered_ones() {
        let resolver = ProbeResolver {
            entries: vec![pinned("serde", "1.0.228")],
            degradations: Vec::new(),
        };

        let context = resolve(
            &resolver,
            &[
                configured_package("serde", Some("1.0.228")),
                configured_package("itoa", Some("1.0.17")),
                configured_package("no-selector", None),
            ],
        );

        let names: Vec<&str> = context
            .entries()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["itoa", "serde"],
            "a configured entry the discovery also found merges into one, and an entry \
             stating no selector contributes nothing"
        );
        assert!(
            context
                .entries()
                .iter()
                .all(|entry| entry.availability == PackageAvailability::Canonical)
        );
    }

    #[test]
    fn test_a_degradation_names_the_resolver_that_met_it() {
        let resolver = ProbeResolver {
            entries: Vec::new(),
            degradations: vec!["probe.toml: no probe.lock beside it".to_owned()],
        };

        let context = resolve(&resolver, &[]);

        assert!(context.is_degraded());
        assert_eq!(
            context.degradations(),
            [Degradation {
                resolver: ResolverName::Cargo.into(),
                reason: "probe.toml: no probe.lock beside it".to_owned(),
            }]
        );
    }

    #[test]
    fn test_install_folders_merge_off_the_entries_and_unavailable_entries_filter() {
        let resolver = ProbeResolver {
            entries: vec![
                pinned("serde", "1.0.228"),
                pinned("serde", "1.0.228"),
                declared("helper", "^0.1"),
            ],
            degradations: Vec::new(),
        };

        let context = resolve(&resolver, &[]);

        let folders: Vec<(&str, &InstallLocation)> = context
            .install_folders()
            .filter_map(|folder| match &folder.origin {
                rift_protocol::read::SourceLocation::Dependency { package } => {
                    Some((package.name.as_str(), &folder.location))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            folders,
            [(
                "serde",
                &InstallLocation::Path(PathBuf::from("/installed/serde"))
            )],
            "one folder per package, and a declared requirement locates nothing"
        );
        let unavailable: Vec<&str> = context
            .unavailable_entries()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(unavailable, ["helper"]);
    }

    /// The configured list and the merged context share one ceiling. An operator who
    /// fills `packages` to its own bound leaves no room for a discovered entry, and the
    /// merge reports every dropped entry rather than dropping it silently.
    #[test]
    fn test_the_configured_bound_and_the_context_bound_are_one_number() {
        assert_eq!(
            PACKAGES_MAX,
            rift_protocol::dependencies::DEPENDENCIES_PACKAGES_MAX
        );
    }

    #[test]
    fn configured_package_bound_applies_to_merge_standard_libraries_and_requests() {
        let resolver = ProbeResolver {
            entries: vec![pinned("alpha", "1.0.0"), pinned("beta", "1.0.0")],
            degradations: Vec::new(),
        };
        let mut inputs = RecordedInspector::default().with_collection(
            rift_protocol::dependencies::DependenciesCollectionConfiguration {
                packages: 1,
                ..Default::default()
            },
        );
        let mut context = resolve_context(
            Path::new(ROOT),
            &[project("probe.toml")],
            &[&resolver],
            &mut inputs,
            &[],
        );
        assert_eq!(context.entries().len(), 1);
        assert!(context.degradations()[0].reason.contains("at most 1"));
        let answer = crate::stdlib::standard_library_answer(
            &crate::stdlib::StandardLibraryRequest {
                root: Path::new(ROOT),
                libraries: &[crate::StandardLibrary::Python],
                execution: false,
            },
            &mut inputs,
        );
        context.add_standard_libraries(answer);
        assert_eq!(context.entries().len(), 1);
        let requested = context.with_requested(
            &[requested("gamma", None), requested("delta", None)],
            PACKAGES_MAX,
        );
        assert_eq!(requested.entries().len(), 1);
        assert_eq!(requested.entries()[0].name, "delta");
    }

    #[test]
    fn configured_packages_at_capacity_stay_and_one_over_preserves_existing_drop_behavior() {
        let mut inputs = RecordedInspector::default().with_collection(
            rift_protocol::dependencies::DependenciesCollectionConfiguration {
                packages: 1,
                ..Default::default()
            },
        );
        let configured = [configured_package("alpha", Some("1.0.0"))];
        let exact = resolve_context(Path::new(ROOT), &[], &[], &mut inputs, &configured);
        assert_eq!(exact.entries().len(), 1);
        assert!(!exact.is_degraded());
        let over = resolve_context(
            Path::new(ROOT),
            &[],
            &[],
            &mut inputs,
            &[
                configured[0].clone(),
                configured_package("alpha", Some("1.0.0")),
                configured_package("beta", Some("1.0.0")),
                configured_package("gamma", Some("1.0.0")),
            ],
        );
        assert_eq!(over.entries().len(), 1);
        assert_eq!(over.entries()[0].name, "alpha");
        assert!(!over.is_degraded());
    }

    #[test]
    fn test_entries_past_the_bound_are_dropped_and_reported() {
        let entries: Vec<PackageContextEntry> = (0..=PACKAGES_MAX)
            .map(|index| pinned(&format!("pkg-{index:05}"), "1.0.0"))
            .collect();
        let resolver = ProbeResolver {
            entries,
            degradations: Vec::new(),
        };

        let context = resolve(&resolver, &[configured_package("aaa", Some("0.1.0"))]);

        assert_eq!(context.entries().len(), PACKAGES_MAX);
        assert_eq!(
            context.entries()[0].name,
            "aaa",
            "the configured entry keeps its place"
        );
        assert_eq!(
            context.degradations(),
            [Degradation {
                resolver: ResolverName::Cargo.into(),
                reason: format!(
                    "2 of {} packages were not reported: at most {PACKAGES_MAX} are carried \
                     per workspace",
                    PACKAGES_MAX + 1
                ),
            }]
        );
    }

    #[test]
    fn test_a_resolver_claiming_no_visible_manifest_reads_nothing() {
        let resolver = ProbeResolver {
            entries: vec![pinned("serde", "1.0.228")],
            degradations: Vec::new(),
        };
        let mut inputs = RecordedInspector::default();

        let context = resolve_context(
            Path::new(ROOT),
            &[project("Cargo.toml")],
            &[&resolver],
            &mut inputs,
            &[],
        );

        assert!(context.entries().is_empty());
        assert_eq!(context.inputs().count(), 0);
        assert!(!context.is_degraded());
    }

    #[test]
    fn test_standard_library_entries_leave_a_package_the_lockfile_names() {
        let lockfile_typescript = PackageContextEntry::new(
            "npm",
            "typescript",
            PackageSelector::Version("5.9.3".to_owned()),
            PackageAvailability::Canonical,
        );
        let resolver = ProbeResolver {
            entries: vec![lockfile_typescript.clone()],
            degradations: Vec::new(),
        };
        let mut context = resolve(&resolver, &[]);
        let mut inputs = RecordedInspector::default();
        let answer = crate::stdlib::standard_library_answer(
            &crate::stdlib::StandardLibraryRequest {
                root: Path::new(ROOT),
                libraries: &[crate::StandardLibrary::Node, crate::StandardLibrary::Rust],
                execution: false,
            },
            &mut inputs,
        );

        context.add_standard_libraries(answer.clone());
        context.add_standard_libraries(answer);

        let keys: Vec<(&str, &str, Option<&str>, Option<&str>)> = context
            .entries()
            .iter()
            .map(|entry| {
                (
                    entry.manager.as_str(),
                    entry.name.as_str(),
                    entry.version.as_deref(),
                    entry.requirement.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            [
                ("npm", "typescript", Some("5.9.3"), None),
                ("stdlib", "node", None, Some(">=0")),
                ("stdlib", "rust", None, Some(">=0")),
            ]
        );
        assert!(context.depends_on(&project("rust-toolchain.toml")));
        assert!(context.depends_on(&project(".nvmrc")));
    }

    #[test]
    fn test_standard_library_version_keeps_kind_and_file_in_the_context() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/Cargo.toml"),
                "[package]\nrust-version = '1.90'\n",
            )
            .with_file(
                format!("{ROOT}/bun.lock"),
                r#"{"packages":{"typescript":["typescript@5.9.3", ""]}}"#,
            );
        let answer = crate::stdlib::standard_library_answer(
            &crate::StandardLibraryRequest {
                root: Path::new(ROOT),
                libraries: &[StandardLibrary::Rust, StandardLibrary::Node],
                execution: false,
            },
            &mut inputs,
        );
        let expected = answer.versions.clone();
        let typescript = answer
            .typescript_version
            .clone()
            .expect("TypeScript version");
        let mut context = DependencyContext::default();
        context.add_standard_libraries(answer);

        assert_eq!(context.standard_library_versions(), &expected);
        assert_eq!(context.typescript_version(), Some(&typescript));
        assert!(context.depends_on(&project("Cargo.toml")));
        for file in ["package.json", "package-lock.json", "bun.lock"] {
            assert!(context.depends_on(&project(file)));
        }
        assert_eq!(
            context
                .with_requested(&[], PACKAGES_MAX)
                .standard_library_versions(),
            &expected
        );
        assert_eq!(
            context
                .with_requested(&[], PACKAGES_MAX)
                .typescript_version(),
            Some(&typescript)
        );
        context.add_standard_libraries(crate::stdlib::standard_library_answer(
            &crate::StandardLibraryRequest {
                root: Path::new(ROOT),
                libraries: &[StandardLibrary::Rust],
                execution: false,
            },
            &mut inputs,
        ));
        assert_eq!(context.typescript_version(), Some(&typescript));
    }

    #[test]
    fn test_the_typescript_version_names_only_the_release_it_states() {
        let typescript = |version: &str| {
            PackageContextEntry::new(
                "npm",
                "typescript",
                PackageSelector::Version(version.to_owned()),
                PackageAvailability::Canonical,
            )
        };
        let resolver = ProbeResolver {
            entries: vec![typescript("5.9.3"), typescript("5.8.3")],
            degradations: Vec::new(),
        };
        let mut context = resolve(&resolver, &[]);
        let mut inputs = RecordedInspector::default().with_file(
            format!("{ROOT}/bun.lock"),
            r#"{"packages":{"typescript":["typescript@5.9.3", ""]}}"#,
        );
        context.add_standard_libraries(crate::stdlib::standard_library_answer(
            &crate::StandardLibraryRequest {
                root: Path::new(ROOT),
                libraries: &[StandardLibrary::Node],
                execution: false,
            },
            &mut inputs,
        ));

        let stated = |version: &str| {
            context
                .declared_version(&typescript(version))
                .map(|declared| (declared.value.clone(), declared.file.clone()))
        };
        assert_eq!(
            stated("5.9.3"),
            Some(("5.9.3".to_owned(), Some(project("bun.lock"))))
        );
        assert_eq!(stated("5.8.3"), None);
        assert_eq!(
            context.file(&typescript("5.8.3")),
            Some(&project("probe.toml"))
        );
        assert_eq!(
            context
                .with_requested(&[], PACKAGES_MAX)
                .file(&typescript("5.8.3")),
            Some(&project("probe.toml"))
        );
    }

    #[test]
    fn test_each_entry_keeps_the_first_file_that_states_it() {
        let resolver = ProbeResolver {
            entries: vec![pinned("tokio", "1.53.1"), declared("tokio", "^1")],
            degradations: Vec::new(),
        };
        let context = resolve(&resolver, &[configured_package("serde", Some("1.0.228"))]);
        assert_eq!(
            context.file(&pinned("tokio", "1.53.1")),
            Some(&project("probe.toml"))
        );
        let serde = context
            .entries()
            .iter()
            .find(|entry| entry.name == "serde")
            .expect("configured entry");
        assert_eq!(context.file(serde), None);
    }

    fn requested(name: &str, version: Option<&str>) -> RequestedPackage {
        RequestedPackage {
            manager: "probe".to_owned(),
            name: name.to_owned(),
            registry: Some("registry.example".to_owned()),
            version: version.map(str::to_owned),
        }
    }

    /// Each entry as `name@selector availability`, in context order.
    fn spelled(context: &DependencyContext) -> Vec<String> {
        context
            .entries()
            .iter()
            .map(|entry| {
                let selector = entry
                    .version
                    .as_deref()
                    .or(entry.requirement.as_deref())
                    .unwrap_or_default();
                format!("{}@{selector} {:?}", entry.name, entry.availability)
            })
            .collect()
    }

    /// A requested version replaces versions with the same registry and preserves
    /// a distinct path source alongside the requested registry release.
    #[test]
    fn test_a_requested_version_replaces_every_entry_of_its_package() {
        let resolver = ProbeResolver {
            entries: vec![
                pinned("serde", "1.0.228"),
                pinned("serde", "1.0.100"),
                declared("helper", "^0.1"),
                pinned("tokio", "1.53.1"),
            ],
            degradations: vec!["one manifest was unreadable".to_owned()],
        };
        let context = resolve(&resolver, &[]);

        let read = context.with_requested(
            &[
                requested("serde", Some("1.0.200")),
                requested("helper", Some("0.1.4")),
            ],
            PACKAGES_MAX,
        );

        assert_eq!(
            spelled(&read),
            [
                "helper@^0.1 Path",
                "helper@0.1.4 Canonical",
                "serde@1.0.200 Canonical",
                "tokio@1.53.1 Canonical"
            ]
        );
        assert_eq!(read.unavailable_entries().count(), 1);
        assert_eq!(read.degradations(), context.degradations());
        assert_eq!(
            read.install_folders().collect::<Vec<_>>(),
            context.install_folders().collect::<Vec<_>>()
        );
        assert_eq!(
            spelled(&context),
            [
                "helper@^0.1 Path",
                "serde@1.0.100 Canonical",
                "serde@1.0.228 Canonical",
                "tokio@1.53.1 Canonical"
            ],
            "the snapshot's own context is left as it was"
        );
    }

    /// A package the context lacks joins, an entry without a version asks for `>=0`, and
    /// two identical requested entries merge into one.
    #[test]
    fn test_a_requested_package_the_context_lacks_is_added() {
        let resolver = ProbeResolver {
            entries: vec![pinned("serde", "1.0.228")],
            degradations: Vec::new(),
        };
        let context = resolve(&resolver, &[]);

        let read = context.with_requested(
            &[
                requested("anyhow", None),
                requested("itoa", Some("1.0.17")),
                requested("itoa", Some("1.0.17")),
            ],
            PACKAGES_MAX,
        );

        assert_eq!(
            spelled(&read),
            [
                "anyhow@>=0 Canonical",
                "itoa@1.0.17 Canonical",
                "serde@1.0.228 Canonical"
            ]
        );
    }

    /// Two requested versions of one package both go out, and an empty request leaves
    /// the context as it was.
    #[test]
    fn test_requested_versions_of_one_package_each_go_out() {
        let resolver = ProbeResolver {
            entries: vec![pinned("serde", "1.0.228")],
            degradations: Vec::new(),
        };
        let context = resolve(&resolver, &[]);

        let read = context.with_requested(
            &[
                requested("serde", Some("1.0.200")),
                requested("serde", None),
            ],
            PACKAGES_MAX,
        );

        assert_eq!(
            spelled(&read),
            ["serde@>=0 Canonical", "serde@1.0.200 Canonical"]
        );
        assert_eq!(context.with_requested(&[], PACKAGES_MAX), context);
    }

    /// A context `count` entries short of the bound, held by the probe resolver, with the
    /// standard library entry `stdlib/rust` sorted last.
    fn context_short_of_the_bound_by(count: usize) -> DependencyContext {
        let mut entries: Vec<PackageContextEntry> = (0..PACKAGES_MAX - 1 - count)
            .map(|index| pinned(&format!("pkg-{index:05}"), "1.0.0"))
            .collect();
        entries.push(PackageContextEntry::new(
            "stdlib",
            "rust",
            PackageSelector::Requirement(">=0".to_owned()),
            PackageAvailability::Canonical,
        ));
        resolve(
            &ProbeResolver {
                entries,
                degradations: Vec::new(),
            },
            &[],
        )
    }

    /// Requested packages that fill the context exactly to its bound displace nothing.
    #[test]
    fn test_requested_packages_at_the_bound_displace_nothing() {
        let context = context_short_of_the_bound_by(1);

        let read = context.with_requested(&[requested("anyhow", None)], PACKAGES_MAX);

        assert_eq!(read.entries().len(), PACKAGES_MAX);
        assert!(!read.is_degraded(), "{:?}", read.degradations());
    }

    /// Past the bound the requested packages stay and the held entries sorted last leave,
    /// the standard library entry first, with one degradation per package manager whose
    /// entries left.
    #[test]
    fn test_requested_packages_past_the_bound_displace_the_entries_sorted_last() {
        let context = context_short_of_the_bound_by(0);
        assert_eq!(context.entries().len(), PACKAGES_MAX);

        let read = context.with_requested(
            &[
                requested("anyhow", None),
                requested("pkg-00003", Some("2.0.0")),
                requested("zlib", Some("1.3.1")),
            ],
            PACKAGES_MAX,
        );

        assert_eq!(read.entries().len(), PACKAGES_MAX);
        let spelled = spelled(&read);
        for kept in [
            "anyhow@>=0 Canonical",
            "pkg-00003@2.0.0 Canonical",
            "zlib@1.3.1 Canonical",
        ] {
            assert!(spelled.iter().any(|entry| entry == kept), "{kept}");
        }
        let last_held = format!("pkg-{:05}", PACKAGES_MAX - 2);
        assert!(
            read.entries()
                .iter()
                .all(|entry| entry.manager != "stdlib" && entry.name != last_held),
            "the standard library entry and the last probe entry leave"
        );
        assert_eq!(
            read.degradations(),
            [
                Degradation {
                    resolver: Degraded::Manager("probe".to_owned()),
                    reason: format!(
                        "1 of {} packages were not reported: at most {PACKAGES_MAX} are \
                         carried per read, the requested packages first",
                        PACKAGES_MAX - 2
                    ),
                },
                Degradation {
                    resolver: Degraded::Manager("stdlib".to_owned()),
                    reason: format!(
                        "1 of 1 packages were not reported: at most {PACKAGES_MAX} are \
                         carried per read, the requested packages first"
                    ),
                },
            ]
        );
        assert!(
            !context.is_degraded(),
            "the snapshot's own context is left as it was"
        );
    }

    /// A bound below the context's own, such as the one the global API advertises, cuts the
    /// held entries sorted last with or without requested packages, and the requested
    /// entries stay.
    #[test]
    fn test_a_smaller_entry_bound_displaces_the_entries_sorted_last() {
        let resolver = ProbeResolver {
            entries: ["alpha", "beta", "gamma", "delta"]
                .into_iter()
                .map(|name| pinned(name, "1.0.0"))
                .collect(),
            degradations: Vec::new(),
        };
        let context = resolve(&resolver, &[]);

        let read = context.with_requested(&[requested("zlib", Some("1.3.1"))], 3);
        assert_eq!(
            spelled(&read),
            [
                "alpha@1.0.0 Canonical",
                "beta@1.0.0 Canonical",
                "zlib@1.3.1 Canonical"
            ]
        );
        assert_eq!(
            read.degradations(),
            [Degradation {
                resolver: Degraded::Manager("probe".to_owned()),
                reason: "2 of 4 packages were not reported: at most 3 are carried per read, \
                         the requested packages first"
                    .to_owned(),
            }]
        );

        let unrequested = context.with_requested(&[], 3);
        assert_eq!(
            spelled(&unrequested),
            [
                "alpha@1.0.0 Canonical",
                "beta@1.0.0 Canonical",
                "delta@1.0.0 Canonical"
            ]
        );
        assert_eq!(unrequested.degradations().len(), 1);
        assert_eq!(
            context.with_requested(&[], PACKAGES_MAX + 1),
            context,
            "a bound past the context's own cuts nothing"
        );
    }

    /// A bound below the requested count leaves out every held entry first, then the
    /// requested entries sorted last, and names both counts against the bound.
    #[test]
    fn test_a_bound_below_the_requested_count_cuts_the_requested_entries_sorted_last() {
        let resolver = ProbeResolver {
            entries: vec![pinned("alpha", "1.0.0"), pinned("beta", "1.0.0")],
            degradations: Vec::new(),
        };
        let context = resolve(&resolver, &[]);

        let read = context.with_requested(
            &[
                requested("zlib", Some("1.3.1")),
                requested("anyhow", None),
                requested("itoa", Some("1.0.17")),
            ],
            2,
        );

        assert_eq!(
            spelled(&read),
            ["anyhow@>=0 Canonical", "itoa@1.0.17 Canonical"]
        );
        assert_eq!(
            read.degradations(),
            [
                Degradation {
                    resolver: Degraded::Manager("probe".to_owned()),
                    reason: "2 of 2 packages were not reported: at most 2 are carried per read, \
                             the requested packages first"
                        .to_owned(),
                },
                Degradation {
                    resolver: Degraded::Manager("probe".to_owned()),
                    reason: "1 of 3 requested packages were not reported: at most 2 are carried \
                             per read, and every other package left first"
                        .to_owned(),
                },
            ]
        );
    }

    /// A degradation spells a resolver by its name and a displaced package manager as the
    /// entries spell it.
    #[test]
    fn test_degraded_spells_the_resolver_or_the_manager() {
        assert_eq!(
            Degraded::from(ResolverName::StdlibRust).as_str(),
            "stdlib/rust"
        );
        assert_eq!(Degraded::Manager("pypi".to_owned()).to_string(), "pypi");
    }
}
