//! Standard library entries: the packages a language's code calls without a manifest
//! naming them.
//!
//! [`standard_library_answer`] names one entry per standard library the caller asks
//! for. The version comes from static pins first, then, under `resolution = "auto"`,
//! from one version probe run with `RUSTUP_AUTO_INSTALL=0` and `MISE_AUTO_INSTALL=0`
//! laid over its environment, so no toolchain manager installs what a pin names. A
//! failed version command records the cause for reads of that library. A successful
//! Rust probe also records the
//! standard library's install folder below `rustc --print sysroot`, and one folder for
//! each registry package the standard library source vendors.
//! Java and Kotlin versions come from Gradle, Maven, and pin files read as text.

use rift_protocol::language::ShippedLanguage;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_core::line::{lines_inclusive, without_ending};
use rift_protocol::dependencies::{
    PackageAvailability, PackageContextEntry, PackageSelector, REQUIREMENT_ANY,
};
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::ProjectPath;

use crate::context::{InstallFolder, InstallLocation, is_whole_version};
use crate::jvm::{VERSION_FILES as JVM_VERSION_FILES, declared_versions};
use crate::manifest::{WorkspacePaths, read_static_file};
use crate::node::{
    NPM_MANAGER, PACKAGE_MANIFEST_FILE_NAME, npm_selector, parse_package_manifest,
    version_availability,
};
use crate::reading::InputReading;
use crate::resolver::{
    CommandOutput, ContextInputs, FileObservation, ResolverName, StaticInputs, ToolchainCommand,
};
use crate::uv::{PROJECT_ENVIRONMENT_DIRECTORY, PROJECT_ENVIRONMENT_MARKER};

/// The manager every standard library entry names, as local reads minted it.
pub const STANDARD_LIBRARY_MANAGER: &str = "stdlib";
/// The arguments of the version probe every program answers.
const VERSION_ARGUMENTS: [&str; 1] = ["--version"];
/// The arguments naming the toolchain's sysroot, which holds the standard library source.
const SYSROOT_ARGUMENTS: [&str; 2] = ["--print", "sysroot"];
/// The standard library source below the sysroot, as the `rust-src` component installs it.
const SYSROOT_LIBRARY_SEGMENTS: [&str; 5] = ["lib", "rustlib", "src", "rust", "library"];
/// The first rustup release that honors `RUSTUP_AUTO_INSTALL=0`.
const RUSTUP_AUTO_INSTALL_FLOOR: [u64; 3] = [1, 28, 1];
/// Laid over every probe's environment so no rustup proxy installs a toolchain.
const RUSTUP_AUTO_INSTALL_OFF: (&str, &str) = ("RUSTUP_AUTO_INSTALL", "0");
/// Laid over every probe's environment so no mise shim installs a pinned runtime.
const MISE_AUTO_INSTALL_OFF: (&str, &str) = ("MISE_AUTO_INSTALL", "0");
/// The file asdf reads tool versions from, in the working folder and every folder above it.
const TOOL_VERSIONS_FILE: &str = ".tool-versions";
/// Starts a `.tool-versions` entry that names a tool by its folder instead of a version.
const TOOL_FOLDER_PREFIX: &str = "path:";
/// Removed from every probe's environment: rustup prefers it over the project's
/// toolchain file, so a server started under `cargo` would report its own toolchain.
const RUSTUP_TOOLCHAIN_VARIABLE: &str = "RUSTUP_TOOLCHAIN";
/// The npm package whose `lib.*.d.ts` files declare the ECMAScript built-ins.
pub(crate) const TYPESCRIPT_PACKAGE: &str = "typescript";
/// The npm package whose major version names the Node.js release it declares.
const NODE_TYPES_PACKAGE: &str = "@types/node";

/// The Rust toolchain files rustup reads, in the order it prefers them.
const RUST_TOOLCHAIN_FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];
/// The `pyvenv.cfg` keys naming the interpreter version: uv's, then `venv`'s.
const PYVENV_VERSION_KEYS: [&str; 2] = ["version_info", "version"];
static PYVENV_FILE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!("{PROJECT_ENVIRONMENT_DIRECTORY}/{PROJECT_ENVIRONMENT_MARKER}")
});
/// The Python pin pyenv and uv read.
const PYTHON_VERSION_FILE: &str = ".python-version";
/// The project manifest naming `requires-python`.
const PYPROJECT_FILE: &str = "pyproject.toml";
/// The Node.js pins read before any probe runs, in order.
const NODE_PIN_FILES: [&str; 5] = [
    ".nvmrc",
    ".node-version",
    "package.json",
    TOOL_VERSIONS_FILE,
    "mise.toml",
];
/// Whether `path` is a pin some standard library version read takes at the workspace
/// root, read or not.
pub(crate) fn is_pin_file(path: &ProjectPath) -> bool {
    RUST_TOOLCHAIN_FILES
        .iter()
        .chain(NODE_PIN_FILES.iter())
        .chain(JVM_VERSION_FILES.iter())
        .chain([PYTHON_VERSION_FILE, PYPROJECT_FILE, PYVENV_FILE.as_str()].iter())
        .any(|file| path.0 == *file)
}

/// The tool names `.tool-versions` and `mise.toml` spell Node.js with.
const NODE_TOOL_NAMES: [&str; 2] = ["nodejs", "node"];

/// One standard library a language's code relies on.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum StandardLibrary {
    /// `stdlib/rust`, for Rust.
    Rust,
    /// `stdlib/node` and npm `typescript`, for JavaScript, TypeScript, and TSX.
    Node,
    /// `stdlib/python`, for Python.
    Python,
    /// `stdlib/java`, for the JDK.
    Java,
    /// `stdlib/kotlin`, for Kotlin.
    Kotlin,
}

impl StandardLibrary {
    /// The standard library a shipped language's code relies on, by its exact
    /// identity segment; `None` for a language that has none, such as `markdown`.
    #[must_use]
    pub fn for_language(identity: &str) -> Option<Self> {
        match ShippedLanguage::from_identity_segment(identity) {
            Some(ShippedLanguage::Rust) => Some(Self::Rust),
            Some(language) if language.is_ecmascript() => Some(Self::Node),
            Some(ShippedLanguage::Python) => Some(Self::Python),
            Some(ShippedLanguage::Java) => Some(Self::Java),
            Some(ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript) => Some(Self::Kotlin),
            _ => None,
        }
    }

    /// The entry name under [`STANDARD_LIBRARY_MANAGER`], such as `python`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rust => ShippedLanguage::Rust.name(),
            Self::Node => "node",
            Self::Python => ShippedLanguage::Python.name(),
            Self::Java => ShippedLanguage::Java.name(),
            Self::Kotlin => ShippedLanguage::Kotlin.name(),
        }
    }

    /// Recognizes a standard library entry name from the workspace dependency context.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match (ShippedLanguage::from_identity_segment(name), name) {
            (Some(ShippedLanguage::Rust), _) => Some(Self::Rust),
            (_, "node") => Some(Self::Node),
            (Some(ShippedLanguage::Python), _) => Some(Self::Python),
            (Some(ShippedLanguage::Java), _) => Some(Self::Java),
            (Some(ShippedLanguage::Kotlin), _) => Some(Self::Kotlin),
            _ => None,
        }
    }

    /// The canonical runtime owner of this library's exact published releases.
    #[must_use]
    pub const fn runtime(self) -> &'static str {
        match self {
            Self::Rust => ShippedLanguage::Rust.name(),
            Self::Node => "node",
            Self::Python => "cpython",
            Self::Java => "java",
            Self::Kotlin => "kotlin",
        }
    }

    /// Recognizes the runtime owner of an exact published release, such as `rust`.
    #[must_use]
    pub fn from_runtime(runtime: &str) -> Option<Self> {
        [
            Self::Rust,
            Self::Node,
            Self::Python,
            Self::Java,
            Self::Kotlin,
        ]
        .into_iter()
        .find(|library| library.runtime() == runtime)
    }

    /// Recognizes the runtime that owns symbol identities, such as `rust`.
    #[must_use]
    pub fn from_symbol_runtime(runtime: &str) -> Option<Self> {
        [
            Self::Rust,
            Self::Node,
            Self::Python,
            Self::Java,
            Self::Kotlin,
        ]
        .into_iter()
        .find(|library| library.symbol_runtime() == runtime)
    }

    /// The runtime symbol identities name as this library's owner.
    #[must_use]
    pub const fn symbol_runtime(self) -> &'static str {
        self.runtime()
    }

    /// The defining namespace of this library's symbols, such as `stdlib/rust`.
    #[must_use]
    pub fn symbol_namespace(self) -> SymbolNamespace {
        SymbolNamespace::Runtime {
            runtime: self.symbol_runtime().to_owned(),
        }
    }

    /// The language this library's own sources define its symbols in.
    #[must_use]
    pub const fn symbol_language(self) -> &'static str {
        match self {
            Self::Rust => ShippedLanguage::Rust.name(),
            Self::Node => ShippedLanguage::JavaScript.name(),
            Self::Python => ShippedLanguage::Python.name(),
            Self::Java => ShippedLanguage::Java.name(),
            Self::Kotlin => ShippedLanguage::Kotlin.name(),
        }
    }

    /// The name a degradation carries: `stdlib/<name>`.
    pub(crate) const fn resolver(self) -> ResolverName {
        match self {
            Self::Rust => ResolverName::StdlibRust,
            Self::Node => ResolverName::StdlibNode,
            Self::Python => ResolverName::StdlibPython,
            Self::Java => ResolverName::StdlibJava,
            Self::Kotlin => ResolverName::StdlibKotlin,
        }
    }
}

/// What the standard library pass reads: the root, the libraries the workspace's
/// languages rely on with their `stdlib` key on, and whether a probe may run.
#[derive(Clone, Copy, Debug)]
pub struct StandardLibraryRequest<'a> {
    /// The workspace root, absolute.
    pub root: &'a Path,
    /// The libraries to name, each once.
    pub libraries: &'a [StandardLibrary],
    /// Whether a version probe may run: `resolution = "auto"`.
    pub execution: bool,
}

/// What a language version read establishes about the standard library.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LanguageVersionKind {
    /// A release version.
    Version,
    /// A range of releases.
    Requirement,
    /// The oldest supported release.
    Minimum,
    /// A named toolchain channel, such as `stable`.
    Channel,
}

/// A language version and the file that declares it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanguageVersion {
    /// Whether the value names a release, a range, a minimum, or a channel.
    pub kind: LanguageVersionKind,
    /// The version value, with requirement operators only for a requirement.
    pub value: String,
    /// The declaring path relative to the workspace root. Absent for a version probe.
    pub file: Option<ProjectPath>,
}

impl LanguageVersion {
    /// The selector the context entry carries for this version: a whole release exact,
    /// a partial release or range as a requirement, a minimum as `>=` that release,
    /// and a channel as the requirement every release admits.
    #[must_use]
    pub fn selector(&self) -> PackageSelector {
        match self.kind {
            LanguageVersionKind::Version if is_whole_version(&self.value) => {
                PackageSelector::Version(self.value.clone())
            }
            LanguageVersionKind::Minimum => {
                PackageSelector::Requirement(format!(">={}", self.value))
            }
            LanguageVersionKind::Version | LanguageVersionKind::Requirement => {
                PackageSelector::Requirement(self.value.clone())
            }
            LanguageVersionKind::Channel => any(),
        }
    }
}

/// One library's entries, the pin files it read, and why its version fell back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StandardLibraryAnswer {
    /// The entries, one per package.
    pub entries: Vec<PackageContextEntry>,
    /// Where a library whose exact version the probe read is installed: the Rust
    /// standard library below the sysroot, and each registry package it vendors below
    /// its `vendor` folder.
    pub install_folders: Vec<InstallFolder>,
    /// The workspace paths the pass read or would read; a change to any makes the
    /// answer stale.
    pub inputs: Vec<ProjectPath>,
    /// Failed version commands, keyed by the library whose release is unknown.
    pub failed_versions: Vec<(StandardLibrary, String)>,
    /// Other observations the resolver could not complete.
    pub degradations: Vec<(ResolverName, String)>,
    /// The libraries named by the entries, including the JDK for Kotlin.
    pub libraries: Vec<StandardLibrary>,
    /// The language versions read, with their kind and origin file.
    pub versions: BTreeMap<StandardLibrary, LanguageVersion>,
    /// The TypeScript library version and the file that declares it.
    pub typescript_version: Option<LanguageVersion>,
    /// What the version files this pass alone reads state, by path.
    pub readings: BTreeMap<ProjectPath, Arc<InputReading>>,
}

/// Names every requested library's entries.
pub fn standard_library_answer(
    request: &StandardLibraryRequest<'_>,
    inputs: &mut dyn ContextInputs,
) -> StandardLibraryAnswer {
    let mut answer = StandardLibraryAnswer {
        libraries: request.libraries.to_vec(),
        ..StandardLibraryAnswer::default()
    };
    let jvm = request
        .libraries
        .iter()
        .any(|library| matches!(library, StandardLibrary::Java | StandardLibrary::Kotlin))
        .then(|| {
            declared_versions(
                request.root,
                inputs,
                &mut answer.inputs,
                &mut answer.readings,
            )
        });
    // Kotlin uses the JDK as well as its own library.
    if request.libraries.contains(&StandardLibrary::Kotlin)
        && !answer.libraries.contains(&StandardLibrary::Java)
    {
        answer.libraries.push(StandardLibrary::Java);
    }
    let libraries = answer.libraries.clone();
    for library in &libraries {
        let node_packages = if *library == StandardLibrary::Node {
            locked_node_packages(request.root, inputs, &mut answer.inputs)
        } else {
            BTreeMap::new()
        };
        let outcome = match library {
            StandardLibrary::Rust => rust_version(request, inputs, &mut answer.inputs),
            StandardLibrary::Node => node_version(
                request,
                inputs,
                &mut answer.inputs,
                node_packages.get(NODE_TYPES_PACKAGE),
            ),
            StandardLibrary::Python => Ok(python_version(request.root, inputs, &mut answer.inputs)),
            StandardLibrary::Java => Ok(VersionOutcome::from_version(jvm.as_ref().and_then(
                |versions| {
                    if request.libraries.contains(&StandardLibrary::Kotlin) {
                        versions.kotlin_jdk.clone()
                    } else {
                        versions.java.clone()
                    }
                },
            ))),
            StandardLibrary::Kotlin => Ok(VersionOutcome::from_version(
                jvm.as_ref().and_then(|versions| versions.kotlin.clone()),
            )),
        };
        match outcome {
            Err(reason) => answer.failed_versions.push((*library, reason)),
            Ok(outcome) => answer.add_library(*library, outcome),
        }
        if *library == StandardLibrary::Node {
            let typescript = typescript_version(
                request.root,
                inputs,
                &mut answer.inputs,
                node_packages.get(TYPESCRIPT_PACKAGE),
            );
            answer.typescript_version = typescript.version;
            answer.entries.push(PackageContextEntry::new(
                NPM_MANAGER,
                TYPESCRIPT_PACKAGE,
                typescript.selector,
                PackageAvailability::Canonical,
            ));
        }
    }
    answer
}

impl StandardLibraryAnswer {
    fn add_library(&mut self, library: StandardLibrary, outcome: VersionOutcome) {
        if let Some(version) = outcome.version {
            self.versions.insert(library, version);
        }
        self.degradations.extend(
            outcome
                .degradations
                .into_iter()
                .map(|reason| (library.resolver(), reason)),
        );
        if let (PackageSelector::Version(version), Some(folder)) =
            (&outcome.selector, outcome.install_folder)
        {
            self.install_folders.push(InstallFolder {
                origin: rift_protocol::read::SourceLocation::Stdlib {
                    runtime: Some(rift_protocol::read::RuntimeIdentity {
                        runtime: library.runtime().to_owned(),
                        version: version.clone(),
                    }),
                },
                location: InstallLocation::Path(folder),
            });
        }
        self.install_folders.extend(outcome.vendored_folders);
        self.entries.push(PackageContextEntry::new(
            STANDARD_LIBRARY_MANAGER,
            library.name(),
            outcome.selector,
            PackageAvailability::Canonical,
        ));
    }
}

/// One library's selector, where it is installed when the probe found it, the packages
/// it vendors, and why the probe fell short when it did.
struct VersionOutcome {
    selector: PackageSelector,
    version: Option<LanguageVersion>,
    install_folder: Option<PathBuf>,
    vendored_folders: Vec<InstallFolder>,
    degradations: Vec<String>,
}

impl VersionOutcome {
    fn from_version(version: Option<LanguageVersion>) -> Self {
        let selector = version.as_ref().map_or_else(any, LanguageVersion::selector);
        Self {
            version,
            ..Self::read(selector)
        }
    }

    fn declared(pin: Pin, file: &str) -> Self {
        let (kind, value) = match &pin {
            Pin::Exact(value) => (LanguageVersionKind::Version, value),
            Pin::Requirement(value) => (LanguageVersionKind::Requirement, value),
            Pin::Named(value) => (LanguageVersionKind::Channel, value),
        };
        let version = LanguageVersion {
            kind,
            value: value.clone(),
            file: Some(ProjectPath(file.to_owned())),
        };
        let mut outcome = Self::read(pin.selector());
        outcome.version = Some(version);
        outcome
    }

    const fn read(selector: PackageSelector) -> Self {
        Self {
            selector,
            version: None,
            install_folder: None,
            vendored_folders: Vec::new(),
            degradations: Vec::new(),
        }
    }

    /// Records the Rust standard library source at `library`, with the registry packages
    /// its `Cargo.lock` vendors below it. A lockfile the pass cannot read keeps the
    /// library's folder and names the failure.
    fn locate_rust_library(&mut self, library: PathBuf, inputs: &mut dyn StaticInputs) {
        match crate::cargo::vendored_folders(&library, inputs) {
            Ok(folders) => self.vendored_folders = folders,
            Err(failure) => self.degradations.push(format!(
                "{}: {failure}; no install folder for the packages it vendors",
                library.display()
            )),
        }
        self.install_folder = Some(library);
    }
}

/// A version pin as its file spells it, sorted into what goes out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Pin {
    /// A whole version: goes out exact.
    Exact(String),
    /// A partial version or a range: goes out as a requirement.
    Requirement(String),
    /// A named channel or alias no version rule parses: goes out as `>=0`.
    Named(String),
}

impl Pin {
    fn selector(self) -> PackageSelector {
        match self {
            Self::Exact(version) => PackageSelector::Version(version),
            Self::Requirement(requirement) => PackageSelector::Requirement(requirement),
            Self::Named(_) => any(),
        }
    }
}

fn any() -> PackageSelector {
    PackageSelector::Requirement(REQUIREMENT_ANY.to_owned())
}

// Rust

/// The Rust version: `rustc --version` under the rustup gate, else the toolchain file,
/// then the manifest's minimum.
fn rust_version(
    request: &StandardLibraryRequest<'_>,
    inputs: &mut dyn ContextInputs,
    read: &mut Vec<ProjectPath>,
) -> Result<VersionOutcome, String> {
    let pinned = RUST_TOOLCHAIN_FILES.iter().find_map(|file| {
        read.push(ProjectPath((*file).to_owned()));
        let text = pin_text(inputs, &request.root.join(file))?;
        let pin = rust_toolchain_pin(&text, *file == RUST_TOOLCHAIN_FILES[1])?;
        Some(VersionOutcome::declared(pin, file))
    });
    let toolchain_file = pinned
        .as_ref()
        .and_then(|outcome| outcome.version.as_ref())
        .and_then(|version| version.file.clone());
    let pinned = pinned.or_else(|| {
        let file = crate::cargo::CARGO_MANIFEST_FILE_NAME;
        read.push(ProjectPath(file.to_owned()));
        let maximum = inputs.collection().project_size.bytes();
        let text = file_text(inputs, &request.root.join(file), maximum)?;
        let value = crate::cargo::rust_version_minimum(&text)?;
        let mut outcome = VersionOutcome::read(PackageSelector::Requirement(format!(">={value}")));
        outcome.version = Some(LanguageVersion {
            kind: LanguageVersionKind::Minimum,
            value,
            file: Some(ProjectPath(file.to_owned())),
        });
        Some(outcome)
    });
    if !request.execution {
        return Ok(pinned.unwrap_or_else(|| VersionOutcome::read(any())));
    }
    if let Err(reason) = check_rust_toolchain(request.root, inputs) {
        let mut declared = pinned.unwrap_or_else(|| VersionOutcome::read(any()));
        declared.degradations.push(reason);
        return Ok(declared);
    }
    let version = probe_rustc(request.root, inputs)?;
    let mut outcome = VersionOutcome::read(PackageSelector::Version(version.clone()));
    outcome.version = Some(LanguageVersion {
        kind: LanguageVersionKind::Version,
        value: version,
        file: toolchain_file,
    });
    match probe_sysroot(request.root, inputs) {
        Ok(sysroot) => outcome.locate_rust_library(
            SYSROOT_LIBRARY_SEGMENTS
                .iter()
                .fold(sysroot, |folder, segment| folder.join(segment)),
            inputs,
        ),
        Err(reason) => outcome.degradations.push(reason),
    }
    Ok(outcome)
}

/// Runs `rustc --print sysroot` in the root, under the same install guards as the
/// version probe: the folder below it holds the standard library source.
fn probe_sysroot(root: &Path, inputs: &mut dyn ContextInputs) -> Result<PathBuf, String> {
    let rustc = probe_command("rustc", &SYSROOT_ARGUMENTS, root.to_path_buf());
    let output = inputs.run(&rustc).map_err(|failure| failure.to_string())?;
    let sysroot = first_line(&output.stdout);
    if !output.succeeded() || sysroot.is_empty() {
        return Err(format!(
            "rustc --print sysroot: {}; no install folder",
            first_line(&output.stderr)
        ));
    }
    Ok(PathBuf::from(sysroot))
}

/// The toolchain file that has rustup run a compiler from a folder: the nearest one above
/// `root`, `root` included, when it names a folder or holds more bytes than a pin may.
/// Like rustup, a file that is no UTF-8 text is passed over.
fn toolchain_folder_file(root: &Path, inputs: &mut dyn StaticInputs) -> Option<&'static str> {
    let maximum = inputs.collection().pin_size.bytes();
    let root = inputs
        .canonical_path(root)
        .unwrap_or_else(|| root.to_path_buf());
    for folder in root.ancestors() {
        let mut governed = false;
        for file in RUST_TOOLCHAIN_FILES {
            match inputs.read_file(&folder.join(file), maximum) {
                FileObservation::Absent => {}
                FileObservation::OverBound { .. } => return Some(file),
                FileObservation::Bytes { bytes, .. } => {
                    let Ok(text) = String::from_utf8(bytes) else {
                        continue;
                    };
                    if names_toolchain_folder(&text) {
                        return Some(file);
                    }
                    governed = true;
                }
            }
        }
        if governed {
            return None;
        }
    }
    None
}

/// Whether a toolchain file selects a toolchain by its folder instead of a channel: the
/// `path` of the TOML form, or an absolute path as the one line of the legacy form.
fn names_toolchain_folder(text: &str) -> bool {
    match text.parse::<toml::Table>() {
        Ok(table) => table
            .get("toolchain")
            .is_some_and(|toolchain| toolchain.get("path").is_some()),
        Err(_) => Path::new(text.trim()).is_absolute(),
    }
}

/// Refuses to run `program` in `root` while a `.tool-versions` file there or above names a
/// tool by its folder: a version manager's `program` on `PATH` would start the file in that
/// folder. A file past the pin bound is refused unread.
fn refuse_tool_folder(
    program: &str,
    root: &Path,
    inputs: &mut dyn StaticInputs,
) -> Result<(), String> {
    let maximum = inputs.collection().pin_size.bytes();
    let root = inputs
        .canonical_path(root)
        .unwrap_or_else(|| root.to_path_buf());
    for folder in root.ancestors() {
        match inputs.read_file(&folder.join(TOOL_VERSIONS_FILE), maximum) {
            FileObservation::Bytes { bytes, .. }
                if !names_tool_folder(&String::from_utf8_lossy(&bytes)) => {}
            FileObservation::Absent => {}
            FileObservation::Bytes { .. } => {
                return Err(format!(
                    "{TOOL_VERSIONS_FILE} selects a tool by its folder; {program} not run"
                ));
            }
            FileObservation::OverBound { .. } => {
                return Err(format!(
                    "{TOOL_VERSIONS_FILE} is larger than a pin file may be; {program} not run"
                ));
            }
        }
    }
    Ok(())
}

/// Refuses to run a Rust toolchain `program` in `root` while a toolchain file or a
/// `.tool-versions` file there or above names a tool by its folder: the program that starts
/// would be a file the project chose, not an installed one.
///
/// # Errors
/// Returns the reason, which names the file.
pub fn refuse_project_toolchain(
    program: &str,
    root: &Path,
    inputs: &mut dyn StaticInputs,
) -> Result<(), String> {
    if let Some(file) = toolchain_folder_file(root, inputs) {
        return Err(format!(
            "{file} selects a toolchain by its folder; {program} not run"
        ));
    }
    refuse_tool_folder(program, root, inputs)
}

/// Whether a line of `.tool-versions` names a tool by its folder.
fn names_tool_folder(text: &str) -> bool {
    lines_inclusive(text).any(|line| {
        uncommented(without_ending(line))
            .split_whitespace()
            .skip(1)
            .any(|version| version.starts_with(TOOL_FOLDER_PREFIX))
    })
}

/// Runs `rustup --version` from a folder no toolchain file governs, then, when rustup
/// is absent or honors `RUSTUP_AUTO_INSTALL`, permits `rustc --version` in the root. Under a
/// toolchain file that names a folder nothing runs: the compiler there is a file the
/// project chose, not an installed toolchain.
fn check_rust_toolchain(root: &Path, inputs: &mut dyn ContextInputs) -> Result<(), String> {
    refuse_project_toolchain("rustc", root, inputs)?;
    let neutral = root.ancestors().last().unwrap_or(root).to_path_buf();
    let rustup = probe_command("rustup", &VERSION_ARGUMENTS, neutral);
    // rustup exits 0 whether or not it reached the active toolchain, so its output
    // decides, never its exit code.
    if let Ok(output) = inputs.run(&rustup) {
        let version = rustup_version(&output.stdout);
        if version.is_none_or(|version| version < RUSTUP_AUTO_INSTALL_FLOOR) {
            let seen = first_line(&output.stdout);
            return Err(format!(
                "rustup below 1.28.1 ignores RUSTUP_AUTO_INSTALL ({seen}); rustc not run"
            ));
        }
    }
    Ok(())
}

fn failed_version_command(command: &str, output: &CommandOutput) -> String {
    let status = output.exit_code.map_or_else(
        || "terminated without an exit code".to_owned(),
        |code| format!("exit status {code}"),
    );
    let mut cause = format!("{command}: {status}");
    for stream in [&output.stderr, &output.stdout] {
        let line = first_line(stream.trim());
        if !line.is_empty() {
            cause.push_str(": ");
            cause.push_str(line);
        }
    }
    cause
}

fn probe_rustc(root: &Path, inputs: &mut dyn ContextInputs) -> Result<String, String> {
    let rustc = probe_command("rustc", &VERSION_ARGUMENTS, root.to_path_buf());
    let output = inputs
        .run(&rustc)
        .map_err(|failure| format!("rustc --version: {}", failure.reason))?;
    if output.exit_code != Some(0) {
        return Err(failed_version_command("rustc --version", &output));
    }
    rustc_version(&output.stdout).ok_or_else(|| {
        format!(
            "rustc --version printed no version: {}",
            first_line(&output.stdout)
        )
    })
}

/// The version triple of `rustup --version`'s first line, `rustup 1.29.1 (...)`.
#[must_use]
pub(crate) fn rustup_version(stdout: &str) -> Option<[u64; 3]> {
    let word = first_line(stdout).strip_prefix("rustup ")?;
    let version = word.split_whitespace().next()?;
    let mut numbers = version.split('.').map(|number| number.parse::<u64>().ok());
    let triple = [numbers.next()??, numbers.next()??, numbers.next()??];
    numbers.next().is_none().then_some(triple)
}

/// The version word of `rustc --version`'s first line, `rustc 1.98.1 (...)`.
#[must_use]
pub(crate) fn rustc_version(stdout: &str) -> Option<String> {
    let version = first_line(stdout)
        .strip_prefix("rustc ")?
        .split_whitespace()
        .next()?;
    is_whole_version(version).then(|| version.to_owned())
}

/// The channel a toolchain file names, sorted: `1.98.0` exact, `1.98` as `~1.98`, a
/// named channel such as `stable` or `nightly-2026-09-01` as named. A `path` toolchain
/// names no channel. `legacy` reads a plain `rust-toolchain` file, which holds either
/// the TOML form or one bare channel line.
#[must_use]
pub(crate) fn rust_toolchain_pin(text: &str, legacy: bool) -> Option<Pin> {
    rust_toolchain_channel(text, legacy)
        .filter(|channel| !channel.is_empty())
        .map(|channel| rust_channel_pin(&channel))
}

/// The unmodified channel selected by a TOML or legacy Rust toolchain file.
#[must_use]
pub fn rust_toolchain_channel(text: &str, legacy: bool) -> Option<String> {
    let channel = match text.parse::<toml::Table>() {
        Ok(table) => table
            .get("toolchain")?
            .get("channel")?
            .as_str()?
            .trim()
            .to_owned(),
        Err(_) if legacy => first_line(text).trim().to_owned(),
        Err(_) => return None,
    };
    Some(channel)
}

/// A rustup channel sorted, its host suffix dropped: `1.98-aarch64-apple-darwin` is `1.98`.
fn rust_channel_pin(channel: &str) -> Pin {
    if !channel.starts_with(|first: char| first.is_ascii_digit()) {
        return Pin::Named(channel.to_owned());
    }
    let release = channel.split('-').next().unwrap_or(channel);
    match release.split('.').count() {
        3 if is_whole_version(release) => Pin::Exact(release.to_owned()),
        2 => Pin::Requirement(format!("~{release}")),
        _ => Pin::Named(channel.to_owned()),
    }
}

// Node.js

/// Exact TypeScript and Node.js type package versions, in resolver order.
fn locked_node_packages(
    root: &Path,
    inputs: &mut dyn StaticInputs,
    read: &mut Vec<ProjectPath>,
) -> BTreeMap<&'static str, LanguageVersion> {
    let names = [TYPESCRIPT_PACKAGE, NODE_TYPES_PACKAGE];
    let mut packages = BTreeMap::new();
    for file in [
        crate::npm::PACKAGE_LOCK_FILE_NAME,
        crate::bun::BUN_LOCK_FILE_NAME,
    ] {
        read.push(ProjectPath(file.to_owned()));
        let Ok(bytes) = read_static_file(root, file, inputs) else {
            continue;
        };
        let versions = if file == crate::npm::PACKAGE_LOCK_FILE_NAME {
            crate::npm::parse_lockfile(&bytes)
                .map(|lockfile| names.map(|name| lockfile.version(name).map(str::to_owned)))
        } else {
            crate::bun::parse_lockfile(&bytes)
                .map(|lockfile| names.map(|name| lockfile.version(name).map(str::to_owned)))
        };
        let Ok(versions) = versions else {
            continue;
        };
        for (name, value) in names.into_iter().zip(versions) {
            if let Some(value) = value {
                packages.entry(name).or_insert_with(|| LanguageVersion {
                    kind: LanguageVersionKind::Version,
                    value,
                    file: Some(ProjectPath(file.to_owned())),
                });
            }
        }
    }
    packages
}

/// The TypeScript version: the lockfile, then the manifest's dependency range.
fn typescript_version(
    root: &Path,
    inputs: &mut dyn StaticInputs,
    read: &mut Vec<ProjectPath>,
    locked: Option<&LanguageVersion>,
) -> VersionOutcome {
    if let Some(locked) = locked {
        let mut outcome = VersionOutcome::read(PackageSelector::Version(locked.value.clone()));
        outcome.version = Some(locked.clone());
        return outcome;
    }
    read.push(ProjectPath(PACKAGE_MANIFEST_FILE_NAME.to_owned()));
    let maximum = inputs.collection().project_size.bytes();
    let declared = file_text(inputs, &root.join(PACKAGE_MANIFEST_FILE_NAME), maximum)
        .and_then(|text| parse_package_manifest(text.as_bytes()).ok())
        .and_then(|manifest| {
            let value = manifest.dependency_version(TYPESCRIPT_PACKAGE)?.trim();
            (!value.is_empty()).then(|| value.to_owned())
        });
    match declared {
        Some(value) => {
            let workspace = WorkspacePaths::new(root, inputs);
            if version_availability(&value, root, &workspace, inputs)
                != Some(PackageAvailability::Canonical)
            {
                return VersionOutcome::read(any());
            }
            let pin = match npm_selector(&value) {
                PackageSelector::Version(version) => Pin::Exact(version),
                PackageSelector::Requirement(requirement) if requirement == value => {
                    Pin::Requirement(requirement)
                }
                PackageSelector::Requirement(_) => return VersionOutcome::read(any()),
            };
            VersionOutcome::declared(pin, PACKAGE_MANIFEST_FILE_NAME)
        }
        None => VersionOutcome::read(any()),
    }
}

/// The Node.js version: the first pin, then `node --version` under `auto`, then
/// `engines.node`, then the major version of the locked `@types/node` package.
fn node_version(
    request: &StandardLibraryRequest<'_>,
    inputs: &mut dyn ContextInputs,
    read: &mut Vec<ProjectPath>,
    types: Option<&LanguageVersion>,
) -> Result<VersionOutcome, String> {
    let mut engines = None;
    for file in NODE_PIN_FILES {
        read.push(ProjectPath(file.to_owned()));
        let bytes_max = if file == "package.json" {
            inputs.collection().project_size.bytes()
        } else {
            inputs.collection().pin_size.bytes()
        };
        let Some(text) = file_text(inputs, &request.root.join(file), bytes_max) else {
            continue;
        };
        let pin = match file {
            ".nvmrc" | ".node-version" => node_pin_line(&text),
            "package.json" => {
                engines = package_engines_node(&text);
                package_volta_node(&text)
            }
            TOOL_VERSIONS_FILE => tool_versions_node(&text),
            _ => mise_toml_node(&text),
        };
        if let Some(pin) = pin {
            return Ok(VersionOutcome::declared(pin, file));
        }
    }
    let guard = request
        .execution
        .then(|| refuse_tool_folder("node", request.root, inputs));
    if matches!(guard, Some(Ok(()))) {
        let node = probe_command("node", &VERSION_ARGUMENTS, request.root.to_path_buf());
        let output = inputs
            .run(&node)
            .map_err(|failure| format!("node --version: {}", failure.reason))?;
        let version = node_probe_version(&output)?;
        let mut outcome = VersionOutcome::read(PackageSelector::Version(version.clone()));
        outcome.version = Some(LanguageVersion {
            kind: LanguageVersionKind::Version,
            value: version,
            file: None,
        });
        return Ok(outcome);
    }
    let mut declared = match engines {
        Some(range) => {
            VersionOutcome::declared(Pin::Requirement(range), PACKAGE_MANIFEST_FILE_NAME)
        }
        None => types.map_or_else(
            || VersionOutcome::read(any()),
            |types| {
                let major = types.value.split('.').next().unwrap_or(&types.value);
                let mut outcome =
                    VersionOutcome::read(PackageSelector::Requirement(major.to_owned()));
                outcome.version = Some(LanguageVersion {
                    kind: LanguageVersionKind::Requirement,
                    value: major.to_owned(),
                    file: types.file.clone(),
                });
                outcome
            },
        ),
    };
    if let Some(Err(reason)) = guard {
        declared.degradations.push(reason);
    }
    Ok(declared)
}

fn node_probe_version(output: &CommandOutput) -> Result<String, String> {
    if output.exit_code != Some(0) {
        return Err(failed_version_command("node --version", output));
    }
    match node_version_word(first_line(&output.stdout)) {
        Pin::Exact(version) => Ok(version),
        _ => Err(format!(
            "node --version printed no version: {}",
            first_line(&output.stdout)
        )),
    }
}

/// One Node.js version word sorted: `v22.3.0` exact, `22` or `v22.3` a requirement,
/// `lts/*`, `lts/iron`, `node`, or `system` named.
#[must_use]
pub(crate) fn node_version_word(word: &str) -> Pin {
    let word = word.trim();
    let version = word.strip_prefix('v').unwrap_or(word);
    let numeric = !version.is_empty()
        && version
            .split('.')
            .all(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()));
    match version.split('.').count() {
        3 if numeric => Pin::Exact(version.to_owned()),
        1 | 2 if numeric => Pin::Requirement(version.to_owned()),
        _ => Pin::Named(word.to_owned()),
    }
}

/// The version `.nvmrc` or `.node-version` names: its first line that is not blank
/// or a `#` comment, with a trailing comment cut.
#[must_use]
pub(crate) fn node_pin_line(text: &str) -> Option<Pin> {
    lines_inclusive(text)
        .map(|line| uncommented(without_ending(line)))
        .find(|line| !line.is_empty())
        .map(node_version_word)
}

/// The version `.tool-versions` names for `nodejs` or `node`: the first of the
/// versions its line lists.
#[must_use]
pub(crate) fn tool_versions_node(text: &str) -> Option<Pin> {
    lines_inclusive(text).find_map(|line| {
        let mut words = uncommented(without_ending(line)).split_whitespace();
        let tool = words.next()?;
        NODE_TOOL_NAMES
            .contains(&tool)
            .then(|| words.next().map(node_version_word))
            .flatten()
    })
}

/// The version `mise.toml` names under `[tools]`: a string, the first of an array, or
/// a table's `version`.
#[must_use]
pub(crate) fn mise_toml_node(text: &str) -> Option<Pin> {
    let table = text.parse::<toml::Table>().ok()?;
    let tools = table.get("tools")?.as_table()?;
    let value = NODE_TOOL_NAMES.iter().find_map(|name| tools.get(*name))?;
    let word = match value {
        toml::Value::String(word) => word.as_str(),
        toml::Value::Array(words) => words.first()?.as_str()?,
        toml::Value::Table(table) => table.get("version")?.as_str()?,
        _ => return None,
    };
    Some(node_version_word(word))
}

/// `package.json`'s `volta.node`.
#[must_use]
pub(crate) fn package_volta_node(text: &str) -> Option<Pin> {
    let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
    let word = manifest.get("volta")?.get("node")?.as_str()?;
    Some(node_version_word(word))
}

/// `package.json`'s `engines.node` range, as the requirement it spells.
#[must_use]
pub(crate) fn package_engines_node(text: &str) -> Option<String> {
    let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
    let range = manifest.get("engines")?.get("node")?.as_str()?.trim();
    (!range.is_empty()).then(|| range.to_owned())
}

/// What the Node.js version read takes from a root `package.json`: the `engines.node` range,
/// and the whole `volta` and `devEngines` values, which the version managers a `node` probe
/// runs under read too.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct NodeSettings {
    engines: Option<String>,
    volta: Option<serde_json::Value>,
    dev_engines: Option<serde_json::Value>,
}

impl NodeSettings {
    /// The settings `text` states; none when it is no JSON document.
    pub(crate) fn of(text: &str) -> Self {
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(text) else {
            return Self::default();
        };
        Self {
            engines: package_engines_node(text),
            volta: manifest.get("volta").cloned(),
            dev_engines: manifest.get("devEngines").cloned(),
        }
    }
}

// Python

/// The Python version: the project environment's `pyvenv.cfg`, then `.python-version`,
/// then `requires-python`. No interpreter runs.
fn python_version(
    root: &Path,
    inputs: &mut dyn StaticInputs,
    read: &mut Vec<ProjectPath>,
) -> VersionOutcome {
    read.extend(
        [PYVENV_FILE.as_str(), PYTHON_VERSION_FILE, PYPROJECT_FILE]
            .map(|file| ProjectPath(file.to_owned())),
    );
    if let Some(marker) = python_environment_declaration(root, inputs) {
        return marker;
    }
    let declared = pin_text(inputs, &root.join(PYTHON_VERSION_FILE))
        .and_then(|text| python_pin_line(&text))
        .map(|pin| (pin, PYTHON_VERSION_FILE))
        .or_else(|| {
            let maximum = inputs.collection().project_size.bytes();
            file_text(inputs, &root.join(PYPROJECT_FILE), maximum)
                .and_then(|text| requires_python(&text))
                .map(|pin| (pin, PYPROJECT_FILE))
        });
    declared.map_or_else(
        || VersionOutcome::read(any()),
        |(pin, file)| VersionOutcome::declared(pin, file),
    )
}

fn python_environment_declaration(
    root: &Path,
    inputs: &mut dyn StaticInputs,
) -> Option<VersionOutcome> {
    let file = PYVENV_FILE.as_str();
    let text = pin_text(inputs, &root.join(file))?;
    Some(VersionOutcome::declared(pyvenv_version(&text)?, file))
}

impl LanguageVersion {
    /// Whether this Python declaration still agrees with its project environment marker.
    /// Other version sources are tracked by the workspace. A version pin establishes
    /// no interpreter ownership, so it needs no explicit implementation field.
    #[must_use]
    pub fn python_environment_current(&self, root: &Path, inputs: &mut dyn StaticInputs) -> bool {
        if self
            .file
            .as_ref()
            .is_none_or(|file| file.0 != PYVENV_FILE.as_str())
        {
            return true;
        }
        python_environment_declaration(root, inputs)
            .and_then(|outcome| outcome.version)
            .as_ref()
            == Some(self)
    }
}

/// The interpreter version `pyvenv.cfg` names: `version_info`, which uv writes, else
/// `version`, which `python3 -m venv` writes.
#[must_use]
pub(crate) fn pyvenv_version(text: &str) -> Option<Pin> {
    let pairs: Vec<(&str, &str)> = lines_inclusive(text)
        .filter_map(|line| {
            let (key, value) = without_ending(line).split_once('=')?;
            Some((key.trim(), value.trim()))
        })
        .collect();
    PYVENV_VERSION_KEYS.iter().find_map(|wanted| {
        pairs
            .iter()
            .find(|(key, _)| key == wanted)
            .map(|(_, value)| python_version_word(value))
    })
}

/// Reads an exact `CPython` version from one selected environment's marker.
/// Partial versions and other implementations establish no runtime owner.
#[must_use]
pub fn python_environment_runtime(
    path: &Path,
    inputs: &mut dyn StaticInputs,
) -> Option<rift_protocol::read::RuntimeIdentity> {
    let text = pin_text(inputs, &path.join(crate::PROJECT_ENVIRONMENT_MARKER))?;
    let mut implementations = lines_inclusive(&text).filter_map(|line| {
        let (key, value) = without_ending(line).split_once('=')?;
        (key.trim() == "implementation").then_some(value.trim())
    });
    if implementations.next()? != "CPython" || implementations.next().is_some() {
        return None;
    }
    let Pin::Exact(version) = pyvenv_version(&text)? else {
        return None;
    };
    for key in PYVENV_VERSION_KEYS {
        let mut values = lines_inclusive(&text).filter_map(|line| {
            let (name, value) = without_ending(line).split_once('=')?;
            (name.trim() == key).then_some(value.trim())
        });
        if let Some(value) = values.next()
            && (values.next().is_some()
                || python_version_word(value) != Pin::Exact(version.clone()))
        {
            return None;
        }
    }
    Some(rift_protocol::read::RuntimeIdentity {
        runtime: "cpython".to_owned(),
        version,
    })
}

/// The version `.python-version` names: its first line that is not blank or a comment.
#[must_use]
pub(crate) fn python_pin_line(text: &str) -> Option<Pin> {
    lines_inclusive(text)
        .map(|line| uncommented(without_ending(line)))
        .find(|line| !line.is_empty())
        .map(python_version_word)
}

/// One Python version word sorted: `3.12.3` exact, `3.12` as `==3.12.*`, and
/// `pypy@3.10`, `3.14t`, or `cpython-3.12` named.
#[must_use]
pub(crate) fn python_version_word(word: &str) -> Pin {
    let numeric = word
        .split('.')
        .all(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()));
    match word.split('.').count() {
        3 if numeric => Pin::Exact(word.to_owned()),
        2 if numeric => Pin::Requirement(format!("=={word}.*")),
        _ => Pin::Named(word.to_owned()),
    }
}

/// `pyproject.toml`'s `[project] requires-python`, as the requirement it spells.
#[must_use]
pub(crate) fn requires_python(text: &str) -> Option<Pin> {
    let table = text.parse::<toml::Table>().ok()?;
    let range = table
        .get("project")?
        .get("requires-python")?
        .as_str()?
        .trim();
    (!range.is_empty()).then(|| Pin::Requirement(range.to_owned()))
}

// Shared

/// A probe command: `<program> <arguments>` with both install guards laid over its
/// environment and `RUSTUP_TOOLCHAIN` removed from it.
fn probe_command(
    program: &'static str,
    arguments: &[&str],
    working_directory: PathBuf,
) -> ToolchainCommand {
    ToolchainCommand {
        program,
        arguments: arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        working_directory,
        environment: vec![RUSTUP_AUTO_INSTALL_OFF, MISE_AUTO_INSTALL_OFF],
        environment_removed: vec![RUSTUP_TOOLCHAIN_VARIABLE],
    }
}

fn pin_text(inputs: &mut dyn StaticInputs, path: &Path) -> Option<String> {
    let maximum = inputs.collection().pin_size.bytes();
    file_text(inputs, path, maximum)
}

pub(crate) fn file_text(
    inputs: &mut dyn StaticInputs,
    path: &Path,
    bytes_max: u64,
) -> Option<String> {
    match inputs.read_file(path, bytes_max) {
        FileObservation::Bytes { bytes, .. } => String::from_utf8(bytes).ok(),
        FileObservation::Absent | FileObservation::OverBound { .. } => None,
    }
}

fn first_line(text: &str) -> &str {
    lines_inclusive(text)
        .next()
        .map_or("", without_ending)
        .trim()
}

/// `line` with a `#` comment cut and its blanks trimmed.
fn uncommented(line: &str) -> &str {
    line.split_once('#').map_or(line, |(kept, _)| kept).trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::RecordedInspector;

    const ROOT: &str = "/workspace";

    #[test]
    fn symbol_namespaces_are_one_table_beside_release_runtimes() {
        for (library, release, owner, language) in [
            (StandardLibrary::Rust, "rust", "rust", "rust"),
            (StandardLibrary::Node, "node", "node", "javascript"),
            (StandardLibrary::Python, "cpython", "cpython", "python"),
        ] {
            assert_eq!(library.runtime(), release);
            assert_eq!(StandardLibrary::from_runtime(release), Some(library));
            assert_eq!(StandardLibrary::from_symbol_runtime(owner), Some(library));
            assert_eq!(library.symbol_language(), language);
            assert_eq!(
                library.symbol_namespace(),
                SymbolNamespace::Runtime {
                    runtime: owner.to_owned()
                }
            );
        }
    }

    fn exact(version: &str) -> Pin {
        Pin::Exact(version.to_owned())
    }

    fn requirement(requirement: &str) -> Pin {
        Pin::Requirement(requirement.to_owned())
    }

    fn named(name: &str) -> Pin {
        Pin::Named(name.to_owned())
    }

    fn answer(
        libraries: &[StandardLibrary],
        execution: bool,
        inputs: &mut RecordedInspector,
    ) -> StandardLibraryAnswer {
        let request = StandardLibraryRequest {
            root: Path::new(ROOT),
            libraries,
            execution,
        };
        standard_library_answer(&request, inputs)
    }

    fn selector_of(answer: &StandardLibraryAnswer, name: &str) -> (Option<String>, Option<String>) {
        let entry = answer
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} named"));
        (entry.version.clone(), entry.requirement.clone())
    }

    fn version(text: &str) -> (Option<String>, Option<String>) {
        (Some(text.to_owned()), None)
    }

    fn range(text: &str) -> (Option<String>, Option<String>) {
        (None, Some(text.to_owned()))
    }

    #[test]
    fn test_rust_toolchain_files_record_kind_and_origin() {
        for (file, text, kind, value, selector) in [
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = '1.98.1'\n",
                LanguageVersionKind::Version,
                "1.98.1",
                version("1.98.1"),
            ),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = '1.98'\n",
                LanguageVersionKind::Requirement,
                "~1.98",
                range("~1.98"),
            ),
            (
                "rust-toolchain",
                "1.98.1\n",
                LanguageVersionKind::Version,
                "1.98.1",
                version("1.98.1"),
            ),
            (
                "rust-toolchain",
                "[toolchain]\nchannel = '1.98'\n",
                LanguageVersionKind::Requirement,
                "~1.98",
                range("~1.98"),
            ),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = 'stable'\n",
                LanguageVersionKind::Channel,
                "stable",
                range(REQUIREMENT_ANY),
            ),
            (
                "rust-toolchain",
                "nightly-2026-09-01\n",
                LanguageVersionKind::Channel,
                "nightly-2026-09-01",
                range(REQUIREMENT_ANY),
            ),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), text)
                .with_file(
                    format!("{ROOT}/Cargo.toml"),
                    "[package]\nrust-version = '1.90'\n",
                );
            let answer = answer(&[StandardLibrary::Rust], false, &mut inputs);
            assert_eq!(selector_of(&answer, "rust"), selector, "{file}: {text}");
            assert_eq!(
                answer.versions.get(&StandardLibrary::Rust),
                Some(&LanguageVersion {
                    kind,
                    value: value.to_owned(),
                    file: Some(ProjectPath(file.to_owned())),
                }),
                "{file}: {text}"
            );
        }
    }

    #[test]
    fn test_rust_toolchain_toml_precedes_the_bare_file() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/rust-toolchain.toml"),
                "[toolchain]\nchannel = 'stable'\n",
            )
            .with_file(format!("{ROOT}/rust-toolchain"), "1.98.1\n");
        let answer = answer(&[StandardLibrary::Rust], false, &mut inputs);
        assert_eq!(
            answer.versions[&StandardLibrary::Rust],
            LanguageVersion {
                kind: LanguageVersionKind::Channel,
                value: "stable".to_owned(),
                file: Some(ProjectPath("rust-toolchain.toml".to_owned())),
            }
        );
    }

    #[test]
    fn test_rust_manifest_minimum_records_kind_origin_and_input() {
        for text in [
            "[package]\nrust-version = '1.90'\n",
            "[workspace.package]\nrust-version = '1.90'\n",
            "[package]\nrust-version.workspace = true\n[workspace.package]\nrust-version = '1.90'\n",
        ] {
            let mut inputs =
                RecordedInspector::default().with_file(format!("{ROOT}/Cargo.toml"), text);
            let answer = answer(&[StandardLibrary::Rust], false, &mut inputs);
            assert_eq!(selector_of(&answer, "rust"), range(">=1.90"));
            assert_eq!(
                answer.versions[&StandardLibrary::Rust],
                LanguageVersion {
                    kind: LanguageVersionKind::Minimum,
                    value: "1.90".to_owned(),
                    file: Some(ProjectPath("Cargo.toml".to_owned())),
                }
            );
            assert!(
                answer
                    .inputs
                    .contains(&ProjectPath("Cargo.toml".to_owned()))
            );
        }
    }

    #[test]
    fn test_empty_rust_toolchain_channel_falls_through_to_manifest_minimum() {
        for (file, text) in [
            ("rust-toolchain.toml", "[toolchain]\nchannel = ''\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = '  '\n"),
            ("rust-toolchain", "[toolchain]\nchannel = ''\n"),
            ("rust-toolchain", "  \n"),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), text)
                .with_file(
                    format!("{ROOT}/Cargo.toml"),
                    "[package]\nrust-version = '1.90'\n",
                );
            let answer = answer(&[StandardLibrary::Rust], false, &mut inputs);
            assert_eq!(selector_of(&answer, "rust"), range(">=1.90"));
            assert_eq!(
                answer.versions[&StandardLibrary::Rust],
                LanguageVersion {
                    kind: LanguageVersionKind::Minimum,
                    value: "1.90".to_owned(),
                    file: Some(ProjectPath("Cargo.toml".to_owned())),
                },
                "{file}: {text:?}"
            );
        }
    }

    #[test]
    fn test_rust_probe_keeps_toolchain_origin() {
        for (file, text, origin) in [
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = 'stable'\n",
                Some("rust-toolchain.toml"),
            ),
            ("rust-toolchain", "1.98.1\n", Some("rust-toolchain")),
            ("Cargo.toml", "[package]\nrust-version = '1.90'\n", None),
        ] {
            let mut inputs =
                rust_probed(RecordedInspector::default().with_file(format!("{ROOT}/{file}"), text));
            let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);
            assert_eq!(selector_of(&answer, "rust"), version("1.98.1"));
            assert_eq!(
                answer.versions[&StandardLibrary::Rust],
                LanguageVersion {
                    kind: LanguageVersionKind::Version,
                    value: "1.98.1".to_owned(),
                    file: origin.map(|file| ProjectPath(file.to_owned())),
                },
                "{file}"
            );
        }
    }

    /// The nearest toolchain file decides, in the root or above it, and one that names a
    /// folder runs no compiler.
    #[test]
    fn test_rust_probe_runs_no_compiler_a_toolchain_file_names_by_folder() {
        let folder = "[toolchain]\npath = '/opt/rust'\n";
        let channel = "[toolchain]\nchannel = 'stable'\n";
        let line = if cfg!(windows) {
            "C:\\opt\\rust\n"
        } else {
            "/opt/rust\n"
        };
        for (files, runs) in [
            (vec![("/workspace/rust-toolchain.toml", folder)], false),
            (vec![("/workspace/rust-toolchain", folder)], false),
            (vec![("/workspace/rust-toolchain", line)], false),
            (vec![("/rust-toolchain.toml", folder)], false),
            (
                vec![
                    ("/workspace/rust-toolchain.toml", channel),
                    ("/rust-toolchain.toml", folder),
                ],
                true,
            ),
        ] {
            let mut inputs = rust_probed(RecordedInspector::default());
            for (path, text) in &files {
                inputs = inputs.with_file(*path, *text);
            }
            let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);
            let expected = if runs {
                version("1.98.1")
            } else {
                range(">=0")
            };
            assert_eq!(selector_of(&answer, "rust"), expected, "{files:?}");
            assert_eq!(
                answer
                    .degradations
                    .iter()
                    .any(|(_, reason)| reason.contains("rustc not run")),
                !runs,
                "{files:?}: {:?}",
                answer.degradations
            );
            assert_eq!(
                inputs
                    .asked
                    .iter()
                    .any(|asked| asked.starts_with("run rustc")),
                runs,
                "{files:?}: {:?}",
                inputs.asked
            );
        }
    }

    /// Rustup passes over a toolchain file it can't read as text, and so does the check
    /// before the probe.
    #[test]
    fn test_rust_probe_passes_over_a_toolchain_file_that_is_no_text() {
        let mut inputs = rust_probed(RecordedInspector::default())
            .with_file("/workspace/rust-toolchain", vec![0xff, 0xfe])
            .with_file("/rust-toolchain", "[toolchain]\npath = '/opt/rust'\n");
        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);
        assert_eq!(selector_of(&answer, "rust"), range(">=0"));
        assert!(
            !inputs
                .asked
                .iter()
                .any(|asked| asked.starts_with("run rustc")),
            "{:?}",
            inputs.asked
        );
    }

    /// A `.tool-versions` file in the root or above it that names a tool by its folder, or that
    /// is too large to read, starts neither `rustc` nor `node`: the version stays the declared
    /// one, and the answer names the reason.
    #[test]
    fn test_probes_run_no_tool_a_version_file_names_by_folder() {
        let large = format!("{}\n", "#".repeat(1 << 21));
        let named = b"\xff 1\nrust path:/opt/tools\n".to_vec();
        for (path, text, runs) in [
            (
                "/workspace/.tool-versions",
                b"rust path:/opt/tools\n".to_vec(),
                false,
            ),
            (
                "/workspace/.tool-versions",
                b"ruby 3.4.1 path:./tools\r\n".to_vec(),
                false,
            ),
            ("/workspace/.tool-versions", named, false),
            ("/workspace/.tool-versions", large.into_bytes(), false),
            (
                "/.tool-versions",
                b"nodejs path:/opt/tools\n".to_vec(),
                false,
            ),
            (
                "/.tool-versions",
                b"nodejs 24.5.0 # path:/opt/tools\n".to_vec(),
                true,
            ),
            (
                "/other/.tool-versions",
                b"nodejs path:/opt/tools\n".to_vec(),
                true,
            ),
        ] {
            let mut inputs = rust_probed(RecordedInspector::default())
                .with_command("node --version", RecordedInspector::succeeded("v24.5.0\n"))
                .with_file(
                    format!("{ROOT}/package.json"),
                    r#"{"engines": {"node": ">=20"}}"#,
                )
                .with_file(path, text);
            let libraries = [StandardLibrary::Rust, StandardLibrary::Node];
            let answer = answer(&libraries, true, &mut inputs);
            let (rust, node) = if runs {
                (version("1.98.1"), version("24.5.0"))
            } else {
                (range(">=0"), range(">=20"))
            };
            assert_eq!(selector_of(&answer, "rust"), rust, "{path}");
            assert_eq!(selector_of(&answer, "node"), node, "{path}");
            for program in ["rustc", "node"] {
                let run = format!("run {program}");
                assert_eq!(
                    inputs.asked.iter().any(|asked| asked.starts_with(&run)),
                    runs,
                    "{path}: {:?}",
                    inputs.asked
                );
                let reason = format!("{program} not run");
                assert_eq!(
                    answer
                        .degradations
                        .iter()
                        .any(|(_, given)| given.contains(&reason)),
                    !runs,
                    "{path}: {:?}",
                    answer.degradations
                );
            }
        }
    }

    #[test]
    fn test_rust_toolchain_channel_keeps_empty_channel() {
        assert_eq!(
            rust_toolchain_channel("[toolchain]\nchannel = '  '\n", false),
            Some(String::new())
        );
    }

    #[test]
    fn version_failures_report_exit_status_even_with_empty_stderr() {
        for (library, command) in [
            (StandardLibrary::Rust, "rustc --version"),
            (StandardLibrary::Node, "node --version"),
        ] {
            for stdout in ["", "toolchain unavailable"] {
                let mut inputs = RecordedInspector::default().with_command(
                    command,
                    Ok(super::CommandOutput {
                        exit_code: Some(7),
                        stdout: stdout.to_owned(),
                        stderr: String::new(),
                        stdout_truncated: false,
                    }),
                );
                let result = answer(&[library], true, &mut inputs);
                let [(failed, cause)] = result.failed_versions.as_slice() else {
                    panic!("{result:?}")
                };
                assert_eq!(*failed, library);
                assert!(
                    cause.contains(command) && cause.contains("exit status 7"),
                    "{cause}"
                );
                assert!(cause.contains(stdout), "{cause}");
            }
        }
    }

    #[test]
    fn failed_rust_version_reports_command_and_cause() {
        for (file, text) in [
            ("rust-toolchain.toml", "[toolchain]\nchannel = 'stable'\n"),
            ("Cargo.toml", "[package]\nrust-version = '1.90'\n"),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), text)
                .with_command(
                    "rustc --version",
                    RecordedInspector::failed("toolchain not installed\n"),
                );
            let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);
            assert_eq!(
                answer.failed_versions,
                [(
                    StandardLibrary::Rust,
                    "rustc --version: exit status 101: toolchain not installed".to_owned()
                )]
            );
        }
    }

    // Spellings from real toolchain files under ~/projects and ~/sources, and from
    // rustup's documented forms.
    #[test]
    fn test_rust_toolchain_pin_sorts_every_channel_spelling() {
        let cases: [(&str, bool, Option<Pin>); 16] = [
            (
                "[toolchain]\nchannel = '1.78.0'\n",
                false,
                Some(exact("1.78.0")),
            ),
            (
                "[toolchain]\nprofile = \"minimal\"\nchannel = 'stable'",
                false,
                Some(named("stable")),
            ),
            (
                "[toolchain]\nchannel = \"miri\"\n",
                false,
                Some(named("miri")),
            ),
            ("[toolchain]\ncomponents = [\"rustfmt\"]\n", false, None),
            ("nightly\n", true, Some(named("nightly"))),
            (
                "[toolchain]\nchannel = \"1.98.0\"\n",
                false,
                Some(exact("1.98.0")),
            ),
            (
                "[toolchain]\nchannel = \"1.98\"\n",
                false,
                Some(requirement("~1.98")),
            ),
            (
                "[toolchain]\nchannel = \"stable\"\n",
                false,
                Some(named("stable")),
            ),
            (
                "[toolchain]\nchannel = \"nightly-2026-09-01\"\ncomponents = [\"rust-src\"]\n",
                false,
                Some(named("nightly-2026-09-01")),
            ),
            (
                "[toolchain]\nchannel = \"1.98-aarch64-apple-darwin\"\n",
                false,
                Some(requirement("~1.98")),
            ),
            (
                "[toolchain]\nchannel = \"1.80.0-aarch64-apple-darwin\"\n",
                false,
                Some(exact("1.80.0")),
            ),
            ("[toolchain]\npath = \"/opt/my-toolchain\"\n", false, None),
            (
                "nightly-2020-07-10\n",
                true,
                Some(named("nightly-2020-07-10")),
            ),
            ("1.45.0\n", true, Some(exact("1.45.0"))),
            (
                "[toolchain]\nchannel = \"1.70.0\"\n",
                true,
                Some(exact("1.70.0")),
            ),
            ("1.45.0\n", false, None),
        ];
        for (text, legacy, expected) in cases {
            assert_eq!(rust_toolchain_pin(text, legacy), expected, "{text:?}");
        }
    }

    /// A channel rustup does not spell, such as a bare major or a four-part release,
    /// names no version rule, so it goes out named.
    #[test]
    fn test_a_channel_rustup_does_not_spell_goes_out_named() {
        assert_eq!(
            rust_toolchain_pin("[toolchain]\nchannel = \"1\"\n", false),
            Some(named("1"))
        );
        assert_eq!(
            rust_toolchain_pin("1.98.0.1\n", true),
            Some(named("1.98.0.1"))
        );
    }

    #[test]
    fn test_rustup_and_rustc_version_lines_parse() {
        assert_eq!(
            rustup_version("rustup 1.29.1 (d95a37b6a 2026-08-13)\n"),
            Some([1, 29, 1])
        );
        assert_eq!(
            rustup_version("rustup 1.27.1 (54dd3d00f 2024-04-24)"),
            Some([1, 27, 1])
        );
        assert_eq!(rustup_version("info: no rustc"), None);
        assert_eq!(
            rustc_version("rustc 1.98.1 (48a229cea 2026-09-01)\n").as_deref(),
            Some("1.98.1")
        );
        assert_eq!(
            rustc_version("rustc 1.99.0-nightly (0123abcd 2026-09-20)").as_deref(),
            Some("1.99.0-nightly")
        );
        assert_eq!(rustc_version("error: toolchain not installed"), None);
    }

    #[test]
    fn test_rust_probe_carries_both_install_guards_and_reads_rustc() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/rust-toolchain.toml"),
                "[toolchain]\nchannel = 'stable'\n",
            )
            .with_command(
                "rustup --version",
                RecordedInspector::succeeded("rustup 1.29.1 (d95a37b6a 2026-08-13)\n"),
            )
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc 1.98.1 (48a229cea 2026-09-01)\n"),
            )
            .with_command(
                "rustc --print sysroot",
                RecordedInspector::succeeded("/toolchains/1.98-aarch64-apple-darwin\n"),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(selector_of(&answer, "rust"), version("1.98.1"));
        assert_eq!(
            answer.versions[&StandardLibrary::Rust],
            LanguageVersion {
                kind: LanguageVersionKind::Version,
                value: "1.98.1".to_owned(),
                file: Some(ProjectPath("rust-toolchain.toml".to_owned())),
            }
        );
        assert!(answer.degradations.is_empty());
        for probe in ["rustc --version", "rustc --print sysroot"] {
            assert!(inputs.asked.contains(&format!(
                "run {probe} in {ROOT} with RUSTUP_AUTO_INSTALL=0 with MISE_AUTO_INSTALL=0 without RUSTUP_TOOLCHAIN"
            )));
        }
        assert!(
            inputs.asked.contains(
                &"run rustup --version in / with RUSTUP_AUTO_INSTALL=0 with MISE_AUTO_INSTALL=0 without RUSTUP_TOOLCHAIN"
                    .to_owned()
            )
        );
        assert_eq!(
            answer.install_folders,
            [InstallFolder {
                origin: rift_protocol::read::SourceLocation::Stdlib {
                    runtime: Some(rift_protocol::read::RuntimeIdentity {
                        runtime: "rust".to_owned(),
                        version: "1.98.1".to_owned(),
                    })
                },
                location: InstallLocation::Path(PathBuf::from(
                    "/toolchains/1.98-aarch64-apple-darwin/lib/rustlib/src/rust/library"
                )),
            }],
            "the folder below the sysroot holds the standard library source"
        );
    }

    /// The standard library source below the sysroot [`rust_probed`] prints.
    const LIBRARY: &str = "/toolchains/1.98-aarch64-apple-darwin/lib/rustlib/src/rust/library";

    /// The standard library's own `Cargo.lock` as `rust-src` ships it: members without a
    /// source, registry packages whose names and versions carry `-` and `+`, and a git
    /// package.
    const LIBRARY_LOCKFILE: &str = "\
version = 4

[[package]]
name = \"hashbrown\"
version = \"0.17.1\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"rustc-literal-escaper\"
version = \"0.0.8\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"std\"
version = \"0.0.0\"

[[package]]
name = \"unwinding\"
version = \"0.2.8\"
source = \"git+https://github.com/nbdd0121/unwinding?rev=1a2b3c#1a2b3c\"

[[package]]
name = \"wasip2\"
version = \"1.0.3+wasi-0.2.9\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
";

    /// `inputs` answering the Rust probes with 1.98.1 and a sysroot holding [`LIBRARY`].
    fn rust_probed(inputs: RecordedInspector) -> RecordedInspector {
        inputs
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc 1.98.1 (48a229cea 2026-09-01)\n"),
            )
            .with_command(
                "rustc --print sysroot",
                RecordedInspector::succeeded("/toolchains/1.98-aarch64-apple-darwin\n"),
            )
    }

    #[test]
    fn test_rust_release_and_source_use_rust_runtime() {
        let mut inputs = rust_probed(RecordedInspector::default());
        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);
        let rift_protocol::read::SourceLocation::Stdlib {
            runtime: Some(runtime),
        } = &answer.install_folders[0].origin
        else {
            panic!("Rust standard library runtime");
        };
        let release = runtime.release().expect("Rust release");
        assert_eq!(release.to_string(), "pkg:stdlib/rust@1.98.1");
        let owner = runtime.namespace().expect("Rust runtime namespace");
        assert_eq!(owner, StandardLibrary::Rust.symbol_namespace());
        assert_eq!(
            rift_protocol::identity::SourceAddress::released_file(&owner, "std/src/fs.rs")
                .expect("Rust source address")
                .to_string(),
            "rift://source?namespace=stdlib&runtime=rust&path=std/src/fs.rs"
        );
        let mut context = crate::DependencyContext::default();
        context.add_standard_libraries(answer);
        assert_eq!(
            context
                .select_release(&owner.address_namespace(), None)
                .expect("Rust release selection"),
            Some(release)
        );
    }

    fn folder(manager: &str, name: &str, version: &str, path: &str) -> InstallFolder {
        InstallFolder {
            origin: if manager == "stdlib" {
                rift_protocol::read::SourceLocation::Stdlib {
                    runtime: Some(rift_protocol::read::RuntimeIdentity {
                        runtime: match name {
                            "python" => "cpython",
                            other => other,
                        }
                        .to_owned(),
                        version: version.to_owned(),
                    }),
                }
            } else {
                rift_protocol::read::SourceLocation::Dependency {
                    package: rift_protocol::read::PackageIdentity {
                        manager: manager.to_owned(),
                        registry: "crates.io".to_owned(),
                        name: name.to_owned(),
                        version: version.to_owned(),
                    },
                }
            },
            location: InstallLocation::Path(PathBuf::from(path)),
        }
    }

    #[test]
    fn test_each_registry_package_the_library_lockfile_pins_is_vendored_below_it() {
        let mut inputs = rust_probed(
            RecordedInspector::default()
                .with_file(format!("{LIBRARY}/Cargo.lock"), LIBRARY_LOCKFILE)
                .with_directory(format!("{LIBRARY}/vendor/stray")),
        );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert!(answer.degradations.is_empty(), "{:?}", answer.degradations);
        assert_eq!(
            answer.install_folders,
            [
                folder("stdlib", "rust", "1.98.1", LIBRARY),
                folder(
                    "cargo",
                    "hashbrown",
                    "0.17.1",
                    &format!("{LIBRARY}/vendor/hashbrown-0.17.1")
                ),
                folder(
                    "cargo",
                    "rustc-literal-escaper",
                    "0.0.8",
                    &format!("{LIBRARY}/vendor/rustc-literal-escaper-0.0.8")
                ),
                folder(
                    "cargo",
                    "wasip2",
                    "1.0.3+wasi-0.2.9",
                    &format!("{LIBRARY}/vendor/wasip2-1.0.3+wasi-0.2.9")
                ),
            ],
            "a member without a source and a git package vendor nothing"
        );
        assert!(
            !inputs.asked.iter().any(|asked| asked.starts_with("list ")),
            "the lockfile names every folder, so no folder name is read: {:?}",
            inputs.asked
        );
    }

    #[test]
    fn test_an_unreadable_library_lockfile_keeps_the_library_folder_and_names_the_failure() {
        let mut inputs = rust_probed(
            RecordedInspector::default().with_file(format!("{LIBRARY}/Cargo.lock"), "[[package]"),
        );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(
            answer.install_folders,
            [folder("stdlib", "rust", "1.98.1", LIBRARY)]
        );
        assert_eq!(answer.degradations.len(), 1, "{:?}", answer.degradations);
        let (resolver, reason) = &answer.degradations[0];
        assert_eq!(*resolver, ResolverName::StdlibRust);
        let names_the_library = reason.starts_with("/toolchains/1.98-aarch64-apple-darwin");
        let names_the_failure = reason.contains(": Cargo.lock could not be parsed: ");
        let names_the_loss = reason.ends_with("; no install folder for the packages it vendors");
        assert!(
            names_the_library && names_the_failure && names_the_loss,
            "{reason}"
        );
    }

    #[test]
    fn test_a_library_lockfile_past_the_bound_vendors_nothing() {
        let bytes_max = usize::try_from(crate::LOCKFILE_BYTES_MAX).expect("bound fits");
        let mut inputs = rust_probed(
            RecordedInspector::default()
                .with_file(format!("{LIBRARY}/Cargo.lock"), vec![b'#'; bytes_max + 1]),
        );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(
            answer.install_folders,
            [folder("stdlib", "rust", "1.98.1", LIBRARY)]
        );
        let expected = format!(
            ": Cargo.lock holds {} bytes, past the {} byte bound; no install folder for the \
             packages it vendors",
            crate::LOCKFILE_BYTES_MAX + 1,
            crate::LOCKFILE_BYTES_MAX
        );
        assert_eq!(answer.degradations.len(), 1, "{:?}", answer.degradations);
        assert!(
            answer.degradations[0].1.ends_with(&expected),
            "{:?}",
            answer.degradations
        );
    }

    #[test]
    fn test_a_failed_sysroot_probe_keeps_the_version_and_records_no_folder() {
        let mut inputs = RecordedInspector::default()
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc 1.98.1 (48a229cea 2026-09-01)\n"),
            )
            .with_command(
                "rustc --print sysroot",
                RecordedInspector::failed("error: unknown print request\n"),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(selector_of(&answer, "rust"), version("1.98.1"));
        assert!(answer.install_folders.is_empty());
        assert_eq!(
            answer.degradations,
            [(
                ResolverName::StdlibRust,
                "rustc --print sysroot: error: unknown print request; no install folder".to_owned()
            )]
        );
    }

    #[test]
    fn test_rust_probe_without_rustup_runs_the_distro_rustc() {
        let mut inputs = RecordedInspector::default()
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc 1.85.0 (4d91de4e4 2025-02-17) (Debian)\n"),
            )
            .with_command(
                "rustc --print sysroot",
                RecordedInspector::succeeded("/usr\n"),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(selector_of(&answer, "rust"), version("1.85.0"));
        assert!(answer.degradations.is_empty());
    }

    #[test]
    fn test_rust_probe_under_old_rustup_skips_rustc_and_reads_the_toolchain_file() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/rust-toolchain.toml"),
                "[toolchain]\nchannel = \"1.80\"\n",
            )
            .with_command(
                "rustup --version",
                RecordedInspector::succeeded("rustup 1.27.1 (54dd3d00f 2024-04-24)\n"),
            )
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc 1.80.0 (x 2024-07-21)\n"),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(selector_of(&answer, "rust"), range("~1.80"));
        assert_eq!(answer.degradations.len(), 1);
        assert_eq!(answer.degradations[0].0, ResolverName::StdlibRust);
        assert!(answer.degradations[0].1.contains("rustup 1.27.1"));
        assert!(
            !inputs
                .asked
                .iter()
                .any(|asked| asked.starts_with("run rustc"))
        );
    }

    #[test]
    fn test_absent_toolchain_reports_the_failed_rust_command() {
        let mut inputs = RecordedInspector::default()
            .with_command(
                "rustup --version",
                RecordedInspector::succeeded("rustup 1.29.1 (d95a37b6a 2026-08-13)\n"),
            )
            .with_command(
                "rustc --version",
                RecordedInspector::failed(
                    "error: toolchain '1.80.0-aarch64-apple-darwin' is not installed\n",
                ),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(answer.failed_versions[0].0, StandardLibrary::Rust);
        assert!(answer.failed_versions[0].1.contains("is not installed"));
    }

    #[test]
    fn test_a_rustc_printing_no_version_reports_its_output() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/rust-toolchain.toml"),
                "[toolchain]\nchannel = \"1.80\"\n",
            )
            .with_command(
                "rustc --version",
                RecordedInspector::succeeded("rustc-wrapper 0.4\n"),
            );

        let answer = answer(&[StandardLibrary::Rust], true, &mut inputs);

        assert_eq!(
            answer.failed_versions,
            [(
                StandardLibrary::Rust,
                "rustc --version printed no version: rustc-wrapper 0.4".to_owned()
            )]
        );
        assert!(answer.install_folders.is_empty());
    }

    #[test]
    fn test_static_resolution_runs_nothing_and_reads_the_channel() {
        let mut inputs = RecordedInspector::default()
            .with_file(format!("{ROOT}/rust-toolchain"), "nightly-2026-09-01\n");

        let answer = answer(
            &[StandardLibrary::Rust, StandardLibrary::Node],
            false,
            &mut inputs,
        );

        assert_eq!(selector_of(&answer, "rust"), range(">=0"));
        assert_eq!(selector_of(&answer, "node"), range(">=0"));
        assert!(answer.degradations.is_empty());
        assert!(!inputs.asked.iter().any(|asked| asked.starts_with("run ")));
    }

    #[test]
    fn test_node_pin_spellings_sort() {
        let cases: [(&str, Option<Pin>); 10] = [
            ("v10.12.0", Some(exact("10.12.0"))),
            ("12.22.11\n", Some(exact("12.22.11"))),
            ("22.3.0\n", Some(exact("22.3.0"))),
            ("v22\n", Some(requirement("22"))),
            ("v20.11\n", Some(requirement("20.11"))),
            ("lts/*\n", Some(named("lts/*"))),
            ("lts/iron # the LTS line\n", Some(named("lts/iron"))),
            ("# pinned for CI\n\nnode\n", Some(named("node"))),
            ("  v24.5.0  \r\n", Some(exact("24.5.0"))),
            ("\n\n", None),
        ];
        for (text, expected) in cases {
            assert_eq!(node_pin_line(text), expected, "{text:?}");
        }
    }

    #[test]
    fn test_tool_versions_mise_and_volta_name_node() {
        assert_eq!(
            tool_versions_node("python 3.12.3\nnodejs 22.3.0 20.1.0\n"),
            Some(exact("22.3.0"))
        );
        assert_eq!(
            tool_versions_node("# tools\nnode lts\n"),
            Some(named("lts"))
        );
        assert_eq!(tool_versions_node("ruby 3.3.0\n"), None);
        assert_eq!(
            mise_toml_node("[tools]\nnode = \"22\"\n"),
            Some(requirement("22"))
        );
        assert_eq!(
            mise_toml_node("[tools]\nnode = [\"22.3.0\", \"20\"]\npython = \"3.12\"\n"),
            Some(exact("22.3.0"))
        );
        assert_eq!(
            mise_toml_node("[tools]\nnode = { version = \"lts\" }\n"),
            Some(named("lts"))
        );
        assert_eq!(mise_toml_node("[env]\nNODE_ENV = \"dev\"\n"), None);
        assert_eq!(
            mise_toml_node("[tools]\nnode = 22\n"),
            None,
            "a bare number is no version word mise reads"
        );
        assert_eq!(
            package_volta_node(r#"{"volta": {"node": "22.3.0", "npm": "10.8.1"}}"#),
            Some(exact("22.3.0"))
        );
        assert_eq!(
            package_engines_node(r#"{"engines": {"node": ">=20.9.0"}}"#).as_deref(),
            Some(">=20.9.0")
        );
    }

    #[test]
    fn test_node_pin_goes_first_and_no_probe_runs() {
        let mut inputs = RecordedInspector::default()
            .with_file(format!("{ROOT}/.nvmrc"), "v22\n")
            .with_command("node --version", RecordedInspector::succeeded("v24.5.0\n"));

        let answer = answer(&[StandardLibrary::Node], true, &mut inputs);

        assert_eq!(selector_of(&answer, "node"), range("22"));
        assert_eq!(selector_of(&answer, "typescript"), range(">=0"));
        assert!(!inputs.asked.iter().any(|asked| asked.starts_with("run ")));
    }

    #[test]
    fn test_typescript_lockfile_version_keeps_its_file_before_the_manifest_range() {
        for (file, lockfile) in [
            (
                "package-lock.json",
                r#"{"packages":{"node_modules/typescript":{"version":"5.9.3"}}}"#,
            ),
            (
                "bun.lock",
                r#"{
                    // Bun writes JSONC.
                    "overrides": {"typescript": "5.9.3",},
                    "packages": {"typescript": ["typescript@5.9.3", "", {}, "",],},
                }"#,
            ),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), lockfile)
                .with_file(
                    format!("{ROOT}/package.json"),
                    r#"{"devDependencies":{"typescript":"^5.8.0"}}"#,
                );

            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

            assert_eq!(
                selector_of(&answer, "typescript"),
                version("5.9.3"),
                "{file}"
            );
            assert_eq!(
                answer.typescript_version,
                Some(LanguageVersion {
                    kind: LanguageVersionKind::Version,
                    value: "5.9.3".to_owned(),
                    file: Some(ProjectPath(file.to_owned())),
                }),
                "{file}"
            );
            assert!(answer.inputs.contains(&ProjectPath(file.to_owned())));
        }
    }

    #[test]
    fn test_typescript_manifest_range_keeps_its_file() {
        for manifest in [
            r#"{"dependencies":{"typescript":"^5.9.0"}}"#,
            r#"{"devDependencies":{"typescript":"^5.9.0"}}"#,
            r#"{"optionalDependencies":{"typescript":"^5.9.0"}}"#,
            r#"{"devDependencies":{"ts":"npm:typescript@^5.9.0"}}"#,
        ] {
            let mut inputs =
                RecordedInspector::default().with_file(format!("{ROOT}/package.json"), manifest);

            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

            assert_eq!(selector_of(&answer, "typescript"), range("^5.9.0"));
            assert_eq!(
                answer.typescript_version,
                Some(LanguageVersion {
                    kind: LanguageVersionKind::Requirement,
                    value: "^5.9.0".to_owned(),
                    file: Some(ProjectPath("package.json".to_owned())),
                })
            );
            for file in ["package.json", "package-lock.json", "bun.lock"] {
                assert!(answer.inputs.contains(&ProjectPath(file.to_owned())));
            }
        }
    }

    #[test]
    fn test_typescript_manifest_version_uses_npm_classification() {
        for (value, selector, kind) in [
            (
                "5.9.3",
                version("5.9.3"),
                Some(LanguageVersionKind::Version),
            ),
            (
                "latest",
                range("latest"),
                Some(LanguageVersionKind::Requirement),
            ),
            ("catalog:", range(">=0"), None),
            ("catalog:tools", range(">=0"), None),
            ("workspace:*", range(">=0"), None),
            ("file:./typescript", range(">=0"), None),
            ("link:./typescript", range(">=0"), None),
            ("https://example.test/typescript.tgz", range(">=0"), None),
            ("git+https://example.test/typescript", range(">=0"), None),
        ] {
            let manifest = serde_json::json!({"devDependencies": {"typescript": value}});
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/package.json"), manifest.to_string());

            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

            assert_eq!(selector_of(&answer, "typescript"), selector, "{value}");
            assert_eq!(
                answer.typescript_version,
                kind.map(|kind| LanguageVersion {
                    kind,
                    value: value.to_owned(),
                    file: Some(ProjectPath("package.json".to_owned())),
                }),
                "{value}"
            );
        }
    }

    #[test]
    fn test_typescript_unreadable_or_unpinned_lockfile_uses_the_manifest_range() {
        for (file, lockfile) in [
            ("package-lock.json", "{"),
            ("bun.lock", "{"),
            (
                "package-lock.json",
                r#"{"packages":{"node_modules/typescript":{"version":"5.9.3","link":true}}}"#,
            ),
            (
                "package-lock.json",
                r#"{"packages":{"node_modules/typescript":{"version":"^5.9"}}}"#,
            ),
            (
                "bun.lock",
                r#"{"packages":{"typescript":["typescript@workspace:."]}}"#,
            ),
            (
                "bun.lock",
                r#"{"packages":{"typescript":["typescript@git+https://example.test/typescript"]}}"#,
            ),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), lockfile)
                .with_file(
                    format!("{ROOT}/package.json"),
                    r#"{"devDependencies":{"typescript":"~5.9.0"}}"#,
                );

            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

            assert_eq!(selector_of(&answer, "typescript"), range("~5.9.0"));
            assert_eq!(
                answer
                    .typescript_version
                    .as_ref()
                    .and_then(|version| version.file.as_ref()),
                Some(&ProjectPath("package.json".to_owned()))
            );
        }
    }

    #[test]
    fn test_node_types_lockfile_fallback_reports_only_the_major_requirement() {
        for (file, lockfile) in [
            (
                "package-lock.json",
                r#"{"packages":{"node_modules/@types/node":{"version":"22.10.2"}}}"#,
            ),
            (
                "bun.lock",
                r#"{"packages":{"@types/node":["@types/node@22.10.2", ""]}}"#,
            ),
        ] {
            for execution in [false, true] {
                let mut inputs = RecordedInspector::default()
                    .with_file(format!("{ROOT}/{file}"), lockfile)
                    .with_command("node --version", RecordedInspector::unavailable("node"));

                let answer = answer(&[StandardLibrary::Node], execution, &mut inputs);

                if execution {
                    assert!(answer.failed_versions[0].1.contains("node --version"));
                    continue;
                }
                assert_eq!(selector_of(&answer, "node"), range("22"));
                assert_eq!(
                    answer.versions[&StandardLibrary::Node],
                    LanguageVersion {
                        kind: LanguageVersionKind::Requirement,
                        value: "22".to_owned(),
                        file: Some(ProjectPath(file.to_owned())),
                    }
                );
                assert!(answer.degradations.is_empty());
            }
        }
    }

    #[test]
    fn test_node_types_lockfile_fallback_follows_every_existing_version_source() {
        for (file, text, expected, kind, value) in [
            (
                ".nvmrc",
                "v20.11.0",
                version("20.11.0"),
                LanguageVersionKind::Version,
                "20.11.0",
            ),
            (
                ".node-version",
                "v20",
                range("20"),
                LanguageVersionKind::Requirement,
                "20",
            ),
            (
                "package.json",
                r#"{"volta":{"node":"20.11.0"}}"#,
                version("20.11.0"),
                LanguageVersionKind::Version,
                "20.11.0",
            ),
            (
                ".tool-versions",
                "nodejs 20.11.0",
                version("20.11.0"),
                LanguageVersionKind::Version,
                "20.11.0",
            ),
            (
                "mise.toml",
                "[tools]\nnode='20.11.0'",
                version("20.11.0"),
                LanguageVersionKind::Version,
                "20.11.0",
            ),
            (
                "package.json",
                r#"{"engines":{"node":">=20"}}"#,
                range(">=20"),
                LanguageVersionKind::Requirement,
                ">=20",
            ),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), text)
                .with_file(
                    format!("{ROOT}/bun.lock"),
                    r#"{"packages":{"@types/node":["@types/node@22.10.2", ""]}}"#,
                );

            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

            assert_eq!(selector_of(&answer, "node"), expected, "{file}");
            assert_eq!(
                answer.versions[&StandardLibrary::Node],
                LanguageVersion {
                    kind,
                    value: value.to_owned(),
                    file: Some(ProjectPath(file.to_owned())),
                }
            );
        }

        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/package.json"),
                r#"{"engines":{"node":">=20"}}"#,
            )
            .with_file(
                format!("{ROOT}/bun.lock"),
                r#"{"packages":{"@types/node":["@types/node@22.10.2", ""]}}"#,
            )
            .with_command("node --version", RecordedInspector::succeeded("v24.5.0\n"));

        let answer = answer(&[StandardLibrary::Node], true, &mut inputs);

        assert_eq!(selector_of(&answer, "node"), version("24.5.0"));
        assert_eq!(
            answer.versions[&StandardLibrary::Node],
            LanguageVersion {
                kind: LanguageVersionKind::Version,
                value: "24.5.0".to_owned(),
                file: None,
            }
        );
    }

    #[test]
    fn test_node_lockfile_versions_prefer_hoisted_packages_then_resolver_order() {
        let mut inputs = RecordedInspector::default()
            .with_file(
                format!("{ROOT}/package-lock.json"),
                r#"{"packages":{
                "node_modules/typescript":{"version":"5.9.3"},
                "node_modules/agent-a/node_modules/typescript":{"version":"5.8.3"}
            }}"#,
            )
            .with_file(
                format!("{ROOT}/bun.lock"),
                r#"{"packages":{
                "typescript":["typescript@5.7.3", ""],
                "agent-a/@types/node":["@types/node@20.10.0", ""],
                "@types/node":["@types/node@22.10.2", ""]
            }}"#,
            );

        let answer = answer(&[StandardLibrary::Node], false, &mut inputs);

        assert_eq!(selector_of(&answer, "typescript"), version("5.9.3"));
        assert_eq!(selector_of(&answer, "node"), range("22"));
    }

    #[test]
    fn test_node_probe_runs_without_a_pin_and_reports_a_missing_command() {
        let mut probed = RecordedInspector::default()
            .with_command("node --version", RecordedInspector::succeeded("v24.5.0\n"));
        let answer_probed = answer(&[StandardLibrary::Node], true, &mut probed);
        assert_eq!(selector_of(&answer_probed, "node"), version("24.5.0"));

        let mut absent = RecordedInspector::default().with_file(
            format!("{ROOT}/package.json"),
            r#"{"engines": {"node": ">=20"}}"#,
        );
        let answer_absent = answer(&[StandardLibrary::Node], true, &mut absent);
        assert!(
            answer_absent.failed_versions[0]
                .1
                .contains("node --version")
        );
    }

    /// `.tool-versions` and `mise.toml` pin Node.js when no earlier file does, and no
    /// probe runs.
    #[test]
    fn test_tool_versions_and_mise_pins_name_the_node_entry() {
        let mut tool_versions = RecordedInspector::default()
            .with_file(format!("{ROOT}/.tool-versions"), "nodejs 22.3.0\n");
        let answer_tool_versions = answer(&[StandardLibrary::Node], true, &mut tool_versions);
        assert_eq!(
            selector_of(&answer_tool_versions, "node"),
            version("22.3.0")
        );

        let mut mise = RecordedInspector::default()
            .with_file(format!("{ROOT}/mise.toml"), "[tools]\nnode = \"22\"\n");
        let answer_mise = answer(&[StandardLibrary::Node], true, &mut mise);
        assert_eq!(selector_of(&answer_mise, "node"), range("22"));

        for asked in [&tool_versions.asked, &mise.asked] {
            assert!(!asked.iter().any(|asked| asked.starts_with("run ")));
        }
    }

    #[test]
    fn failed_node_version_reports_command_and_cause() {
        let engines = r#"{"engines": {"node": ">=20"}}"#;
        let mut failed = RecordedInspector::default()
            .with_file(format!("{ROOT}/package.json"), engines)
            .with_command(
                "node --version",
                RecordedInspector::failed("node: bad option\n"),
            );
        let answer_failed = answer(&[StandardLibrary::Node], true, &mut failed);
        assert_eq!(
            answer_failed.failed_versions,
            [(
                StandardLibrary::Node,
                "node --version: exit status 101: node: bad option".to_owned()
            )]
        );

        let mut partial = RecordedInspector::default()
            .with_file(format!("{ROOT}/package.json"), engines)
            .with_command("node --version", RecordedInspector::succeeded("v22\n"));
        let answer_partial = answer(&[StandardLibrary::Node], true, &mut partial);
        assert_eq!(
            answer_partial.failed_versions,
            [(
                StandardLibrary::Node,
                "node --version printed no version: v22".to_owned()
            )]
        );
    }

    #[test]
    fn test_python_reads_both_pyvenv_spellings_then_the_pins() {
        let uv = "home = /x/bin\nimplementation = CPython\nuv = 0.9.5\nversion_info = 3.12.3\n";
        let venv = "home = /opt/bin\ninclude-system-site-packages = false\nversion = 3.14.7\n";
        assert_eq!(pyvenv_version(uv), Some(exact("3.12.3")));
        assert_eq!(pyvenv_version(venv), Some(exact("3.14.7")));
        assert_eq!(pyvenv_version("home = /x\n"), None);
        assert_eq!(python_pin_line("3.12\n"), Some(requirement("==3.12.*")));
        assert_eq!(python_pin_line("# pin\n3.13.1\n"), Some(exact("3.13.1")));
        assert_eq!(python_pin_line("pypy@3.10\n"), Some(named("pypy@3.10")));
        assert_eq!(python_pin_line("3.14t\n"), Some(named("3.14t")));
        assert_eq!(
            requires_python("[project]\nname = \"x\"\nrequires-python = \">=3.10\"\n"),
            Some(requirement(">=3.10"))
        );
        assert_eq!(
            requires_python("[project]\nrequires-python = '>=3.13'\n"),
            Some(requirement(">=3.13"))
        );
        assert_eq!(
            requires_python("[project]\nrequires-python = \">=3.10.6\"  # floor\n"),
            Some(requirement(">=3.10.6"))
        );
        assert_eq!(
            requires_python("[project]\nrequires-python = \">=3.11,<3.12\"\n"),
            Some(requirement(">=3.11,<3.12"))
        );

        let mut inputs = RecordedInspector::default()
            .with_file(format!("{ROOT}/.python-version"), "3.12\n")
            .with_file(format!("{ROOT}/.venv/pyvenv.cfg"), venv);
        let answer = answer(&[StandardLibrary::Python], true, &mut inputs);
        assert_eq!(selector_of(&answer, "python"), version("3.14.7"));
        assert!(!inputs.asked.iter().any(|asked| asked.starts_with("run ")));
    }

    #[test]
    fn test_language_identities_map_to_their_library() {
        assert_eq!(
            StandardLibrary::for_language("rust"),
            Some(StandardLibrary::Rust)
        );
        assert_eq!(
            StandardLibrary::for_language("typescript:tsx"),
            Some(StandardLibrary::Node)
        );
        assert_eq!(StandardLibrary::for_language("markdown"), None);
        assert_eq!(
            StandardLibrary::for_language("java"),
            Some(StandardLibrary::Java)
        );
        assert_eq!(
            StandardLibrary::for_language("kotlin"),
            Some(StandardLibrary::Kotlin)
        );
        assert_eq!(
            StandardLibrary::for_language("kotlin:kts"),
            Some(StandardLibrary::Kotlin)
        );
    }

    #[test]
    fn test_java_context_keeps_declared_version_and_minimum() {
        for (text, expected, kind) in [
            (
                "java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }",
                range("21"),
                LanguageVersionKind::Version,
            ),
            (
                "sourceCompatibility = JavaVersion.VERSION_17",
                range(">=17"),
                LanguageVersionKind::Minimum,
            ),
        ] {
            let mut inputs =
                RecordedInspector::default().with_file(format!("{ROOT}/build.gradle.kts"), text);
            let answer = answer(&[StandardLibrary::Java], true, &mut inputs);
            assert_eq!(selector_of(&answer, "java"), expected);
            assert_eq!(answer.versions[&StandardLibrary::Java].kind, kind);
            assert_eq!(
                answer.versions[&StandardLibrary::Java].file,
                Some(ProjectPath("build.gradle.kts".to_owned()))
            );
            for file in JVM_VERSION_FILES {
                assert!(answer.inputs.contains(&ProjectPath(file.to_owned())));
                assert!(is_pin_file(&ProjectPath(file.to_owned())));
            }
        }
    }

    #[test]
    fn test_partial_jvm_versions_use_requirement_selectors() {
        for (library, file, text, name, value) in [
            (StandardLibrary::Java, ".java-version", "21", "java", "21"),
            (
                StandardLibrary::Java,
                "pom.xml",
                "<project><properties><maven.compiler.release>17</maven.compiler.release></properties></project>",
                "java",
                "17",
            ),
            (
                StandardLibrary::Kotlin,
                "build.gradle.kts",
                "plugins { kotlin(\"jvm\") version \"2.1\" }",
                "kotlin",
                "2.1",
            ),
        ] {
            let mut inputs = RecordedInspector::default().with_file(format!("{ROOT}/{file}"), text);
            let answer = answer(&[library], false, &mut inputs);
            assert_eq!(selector_of(&answer, name), range(value));
            assert_eq!(answer.versions[&library].kind, LanguageVersionKind::Version);
            assert_eq!(answer.versions[&library].value, value);
            let declared = answer.versions[&library].clone();
            let mut context = crate::context::DependencyContext::default();
            context.add_standard_libraries(answer);
            let entry = context
                .entries()
                .iter()
                .find(|entry| entry.name == name)
                .expect("standard library entry");
            assert_eq!(context.declared_version(entry), Some(&declared));
        }
    }

    #[test]
    fn test_nested_node_packages_fall_through_to_manifest_ranges() {
        for (file, lockfile) in [
            (
                "package-lock.json",
                r#"{"packages":{"node_modules/agent-a/node_modules/typescript":{"version":"3.9.10"},"node_modules/agent-a/node_modules/@types/node":{"version":"16.0.0"}}}"#,
            ),
            (
                "bun.lock",
                r#"{"packages":{"agent-a/typescript":["typescript@3.9.10", ""],"agent-a/@types/node":["@types/node@16.0.0", ""]}}"#,
            ),
        ] {
            let mut inputs = RecordedInspector::default()
                .with_file(format!("{ROOT}/{file}"), lockfile)
                .with_file(
                    format!("{ROOT}/package.json"),
                    r#"{"devDependencies":{"typescript":"~5.9.0"}}"#,
                );
            let answer = answer(&[StandardLibrary::Node], false, &mut inputs);
            assert_eq!(selector_of(&answer, "typescript"), range("~5.9.0"));
            assert_eq!(selector_of(&answer, "node"), range(">=0"));
        }
    }

    #[test]
    fn test_java_context_uses_sdkman_release() {
        let mut inputs =
            RecordedInspector::default().with_file(format!("{ROOT}/.sdkmanrc"), "java=21.0.2-tem");
        let answer = answer(&[StandardLibrary::Java], false, &mut inputs);
        assert_eq!(selector_of(&answer, "java"), version("21.0.2"));
        assert_eq!(
            answer.versions[&StandardLibrary::Java].file,
            Some(ProjectPath(".sdkmanrc".to_owned()))
        );
    }

    #[test]
    fn test_kotlin_context_records_library_and_jdk() {
        let mut inputs = RecordedInspector::default().with_file(
            format!("{ROOT}/build.gradle.kts"),
            "plugins { kotlin(\"jvm\") version \"2.1.0\" }; kotlin { jvmToolchain(21) }",
        );
        let answer = answer(
            &[StandardLibrary::Kotlin, StandardLibrary::Java],
            true,
            &mut inputs,
        );
        assert_eq!(selector_of(&answer, "kotlin"), version("2.1.0"));
        assert_eq!(selector_of(&answer, "java"), range("21"));
        for library in [StandardLibrary::Java, StandardLibrary::Kotlin] {
            assert_eq!(
                answer.versions[&library].file,
                Some(ProjectPath("build.gradle.kts".to_owned()))
            );
        }
        assert_eq!(answer.entries.len(), 2);
    }

    #[test]
    fn test_kotlin_alone_adds_jdk_to_context() {
        let mut inputs =
            RecordedInspector::default().with_file(format!("{ROOT}/.java-version"), "21");
        let answer = answer(&[StandardLibrary::Kotlin], false, &mut inputs);
        assert_eq!(selector_of(&answer, "java"), range("21"));
        assert_eq!(selector_of(&answer, "kotlin"), range(">=0"));
        assert_eq!(
            answer.libraries,
            [StandardLibrary::Kotlin, StandardLibrary::Java]
        );
    }

    /// Each library's degradations carry `stdlib/<name>`, the entry name its entries go
    /// out under.
    #[test]
    fn test_each_library_names_its_degradations_after_its_entry() {
        for library in [
            StandardLibrary::Rust,
            StandardLibrary::Node,
            StandardLibrary::Python,
            StandardLibrary::Java,
            StandardLibrary::Kotlin,
        ] {
            assert_eq!(
                library.resolver().as_str(),
                format!("stdlib/{}", library.name()),
                "{library:?}"
            );
        }
    }
}
