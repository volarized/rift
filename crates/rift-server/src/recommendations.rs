//! Installed language server recommendations shared by the CLI and workspace maps.

use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use rift_core::is_command_word;
use rift_dependency::{JvmBuildFile, JvmBuildSystem};
use rift_error::{RiftError, errors, shown::is_hidden};
use rift_index::WorkspaceSourcePolicy;
use rift_lsp::JvmLanguageServer;
use rift_protocol::configuration::{
    CONFIGURATION_FILE_BYTES_MAX, EmbeddedEngine, LspPackageManager, WorkspaceConfiguration,
};
use rift_protocol::map::MAP_RECOMMENDATION_COMMANDS_MAX;
use rift_protocol::read::SearchScope;

/// One detected language and project, with the existing selection or an apply command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspRecommendation {
    /// Exact language identity.
    pub language: String,
    /// Project folder relative to the primary project, or an external registered folder.
    pub root: String,
    /// Visible source file that selected this language.
    pub origin: String,
    /// Existing configuration, executable availability, or an apply command.
    pub status: LspRecommendationStatus,
    /// The `property = value` lines to write by hand when a name or path in the apply
    /// commands is not a plain command word: no runnable command is printed then. Values are
    /// JSON strings, so no control character reaches a line. Empty otherwise.
    pub settings: Vec<String>,
}

/// Whether a detected language needs a configuration change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspRecommendationStatus {
    /// A language already selects a named, inline, or embedded engine.
    Configured,
    /// The proposed folder overlaps a different registered project.
    Overlapping,
    /// No installed supported executable was found, and Rift knows no command that installs it.
    Unavailable {
        /// Executable to install before requesting another recommendation.
        program: String,
    },
    /// No installed supported executable was found; one command installs it and the
    /// `commands` select it.
    Missing {
        /// Executable the install command provides.
        program: String,
        /// Native shell command that installs the executable for the project; absent when a
        /// folder or toolchain name is not a plain command word.
        install: Option<String>,
        /// Native shell commands, one `rift config set` per property, that select the
        /// installed executable.
        commands: Vec<String>,
        /// Primary project, root-defined profile, or project selected by the command.
        scope: SearchScope,
    },
    /// Installed executable and the commands accepted by `rift config set`.
    Available {
        /// Selected executable relative to its project or available on PATH.
        program: String,
        /// Native shell commands, one `rift config set` per property, that apply the
        /// recommendation.
        commands: Vec<String>,
        /// Primary project, root-defined profile, or project selected by the command.
        scope: SearchScope,
    },
    /// No installed supported executable was found, and this build links in an engine for
    /// the language; the commands select that embedded engine.
    Embedded {
        /// Engine this build serves in process, without an executable.
        engine: EmbeddedEngine,
        /// Native shell commands, one `rift config set` per property, that apply the
        /// recommendation.
        commands: Vec<String>,
        /// Primary project, root-defined profile, or project selected by the command.
        scope: SearchScope,
    },
}

impl LspRecommendationStatus {
    /// The commands to run in order: an install command when the server is missing, then the
    /// `rift config set` commands that select it. Empty when nothing is to change.
    #[must_use]
    pub fn steps(&self) -> Vec<&str> {
        self.install()
            .into_iter()
            .chain(self.commands().iter().map(String::as_str))
            .collect()
    }

    /// The command that installs a missing server, run before [`Self::commands`].
    #[must_use]
    pub fn install(&self) -> Option<&str> {
        match self {
            Self::Missing { install, .. } => install.as_deref(),
            _ => None,
        }
    }

    /// The `rift config set` commands, one per property, that apply the recommendation. Empty
    /// when nothing is to change.
    #[must_use]
    pub fn commands(&self) -> &[String] {
        match self {
            Self::Missing { commands, .. }
            | Self::Available { commands, .. }
            | Self::Embedded { commands, .. } => commands,
            Self::Configured | Self::Overlapping | Self::Unavailable { .. } => &[],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecommendationSelection {
    Complete,
    Available,
}

/// Captured visible files and accepted configuration used by both recommendation callers.
pub struct LspRecommendationInputs {
    root: PathBuf,
    configuration: WorkspaceConfiguration,
    registered: BTreeMap<String, PathBuf>,
    projects: BTreeMap<(PathBuf, String), PathBuf>,
}

impl LspRecommendationInputs {
    /// Holds the primary configuration and resolves its direct project registrations once.
    ///
    /// # Errors
    ///
    /// Returns an error when the root or a registered project cannot be read.
    pub fn new(root: &Path, configuration: WorkspaceConfiguration) -> Result<Self, RiftError> {
        let root = std::fs::canonicalize(root).map_err(|error| unreadable(root, error))?;
        let registered = registration_roots(&root, &configuration)?;
        Ok(Self {
            root,
            configuration,
            registered,
            projects: BTreeMap::new(),
        })
    }

    /// Direct registered project roots. Their own registrations are not followed.
    #[must_use]
    pub const fn registered_projects(&self) -> &BTreeMap<String, PathBuf> {
        &self.registered
    }

    /// Adds captured visible paths using their accepted language policy, without walking disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the language policy refuses a visible path.
    pub fn include_project(
        &mut self,
        root: &Path,
        paths: &[rift_core::ProjectPath],
        policy: &WorkspaceSourcePolicy,
    ) -> Result<(), RiftError> {
        let root = std::fs::canonicalize(root).map_err(|error| unreadable(root, error))?;
        let found = collect(&root, paths, policy)?;
        let registered = self.registered.values().any(|project| project == &root);
        for ((project, language), origin) in found {
            let owner = if registered { root.clone() } else { project };
            self.projects.entry((owner, language)).or_insert(origin);
        }
        Ok(())
    }

    /// Resolves installed executables once and produces shared configuration decisions.
    ///
    /// The accepted primary configuration is held by this input. A nested proposed project
    /// reads its own configuration once per recommendation. No language server is started.
    ///
    /// # Errors
    ///
    /// Returns an error for unreadable nested configuration or recommendations past the
    /// configuration byte limit.
    pub fn finish(self) -> Result<Vec<LspRecommendation>, RiftError> {
        let projects = grouped(&self.root, self.projects, &self.registered);
        decisions(
            &self.root,
            &self.configuration,
            projects,
            &self.registered,
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::from_process(),
            std::env::var_os("PATH").as_deref(),
        )
    }

    /// Every available apply command for a map, in project folder and language order.
    ///
    /// # Errors
    ///
    /// Returns an error when a nested project's configuration cannot be read.
    pub fn finish_available(self) -> Result<Vec<LspRecommendation>, RiftError> {
        let projects = grouped(&self.root, self.projects, &self.registered);
        decisions(
            &self.root,
            &self.configuration,
            projects,
            &self.registered,
            RecommendationSelection::Available,
            crate::configuration::ProjectConfigurations::from_process(),
            std::env::var_os("PATH").as_deref(),
        )
    }
}

/// Resolves the same home expansion and canonical folder used by named project commands.
///
/// # Errors
///
/// Returns an error when the home directory is unavailable or the folder cannot be read.
pub(crate) fn registered_project_root(root: &Path, saved: &str) -> Result<PathBuf, RiftError> {
    let path = root.join("rift.toml");
    let selected = if saved == "~" || saved.starts_with("~/") {
        let home = std::env::home_dir().ok_or_else(|| {
            invalid(
                &path,
                "home directory is unavailable; use a project path without home expansion",
            )
        })?;
        home.join(saved.strip_prefix("~/").unwrap_or(""))
    } else {
        root.join(saved)
    };
    std::fs::canonicalize(selected).map_err(|error| unreadable(&path, error))
}

fn unreadable(path: &Path, error: std::io::Error) -> RiftError {
    errors::core::configuration_unreadable()
        .file("rift.toml")
        .path(path)
        .io(&error)
        .source(error)
        .error()
}

fn invalid(path: &Path, detail: &str) -> RiftError {
    errors::core::configuration_invalid()
        .file(rift_core::visible(&path.display().to_string()))
        .field("languages")
        .detail(detail)
        .error()
}

fn collect(
    root: &Path,
    paths: &[rift_core::ProjectPath],
    policy: &WorkspaceSourcePolicy,
) -> Result<BTreeMap<(PathBuf, String), PathBuf>, RiftError> {
    let roots = manifest_roots(paths);
    let jvm_roots = jvm_manifest_roots(paths);
    let mut projects = BTreeMap::new();
    for path in paths {
        let Some(language) = policy
            .language_policy()
            .language_for_path(Path::new(path.as_str()))?
        else {
            continue;
        };
        if !language.enabled() {
            continue;
        }
        let identity = language.identity();
        let Some(candidate) = Candidate::for_language(identity) else {
            continue;
        };
        let path = Path::new(path.as_str());
        let project = match candidate.manifest {
            ProjectManifest::Named("Cargo.toml")
                if roots.contains(&("Cargo.toml".to_owned(), PathBuf::new())) =>
            {
                PathBuf::new()
            }
            ProjectManifest::Named(manifest) => nearest_root(path, manifest, &roots),
            ProjectManifest::Jvm(_) => nearest_jvm_root(path, &jvm_roots),
        };
        projects
            .entry((root.join(project), identity.to_owned()))
            .or_insert_with(|| root.join(path));
    }
    Ok(projects)
}

fn registration_roots(
    root: &Path,
    configuration: &WorkspaceConfiguration,
) -> Result<BTreeMap<String, PathBuf>, RiftError> {
    let path = root.join("rift.toml");
    let mut roots = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (name, saved) in &configuration.projects {
        let project = registered_project_root(root, saved)?;
        if project == root || !project.is_dir() || !seen.insert(project.clone()) {
            return Err(invalid(
                &path,
                "registered projects must name distinct folders different from the primary project",
            ));
        }
        roots.insert(name.clone(), project);
    }
    for (name, project) in crate::profile_roots(root, configuration)? {
        if !seen.insert(project.clone()) {
            return Err(invalid(
                &path,
                "profiles and registered projects must name distinct folders",
            ));
        }
        roots.insert(format!("#{name}"), project);
    }
    Ok(roots)
}

fn grouped(
    root: &Path,
    projects: BTreeMap<(PathBuf, String), PathBuf>,
    registered: &BTreeMap<String, PathBuf>,
) -> BTreeMap<(PathBuf, String), PathBuf> {
    let candidates: BTreeSet<_> = projects
        .keys()
        .map(|(project, _)| project.clone())
        .collect();
    let mut grouped = BTreeMap::new();
    for ((project, language), origin) in projects {
        let registered_owner = registered
            .values()
            .filter(|owner| project.starts_with(owner))
            .max_by_key(|owner| owner.components().count());
        let proposed_owner = project
            .ancestors()
            .filter(|owner| *owner != root)
            .filter_map(|owner| candidates.get(owner))
            .last();
        let selected = registered_owner.or(proposed_owner).unwrap_or(&project);
        let overlaps_registered_child = registered
            .values()
            .any(|child| child != selected && child.starts_with(selected));
        let selected = if overlaps_registered_child && registered_owner.is_none() {
            root
        } else {
            selected
        };
        grouped
            .entry((selected.to_owned(), language))
            .or_insert(origin);
    }
    grouped
}

fn manifest_roots(paths: &[rift_core::ProjectPath]) -> BTreeSet<(String, PathBuf)> {
    paths
        .iter()
        .filter_map(|path| {
            let path = Path::new(path.as_str());
            let name = path.file_name()?.to_str()?;
            if !["Cargo.toml", "package.json", "pyproject.toml"].contains(&name) {
                return None;
            }
            Some((
                name.to_owned(),
                path.parent().unwrap_or_else(|| Path::new("")).to_owned(),
            ))
        })
        .collect()
}

fn nearest_root(path: &Path, manifest: &str, roots: &BTreeSet<(String, PathBuf)>) -> PathBuf {
    path.parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .find(|parent| roots.contains(&(manifest.to_owned(), (*parent).to_owned())))
        .unwrap_or_else(|| Path::new(""))
        .to_owned()
}

/// The recognized build file nearest each JVM project directory.
fn jvm_manifest_roots(paths: &[rift_core::ProjectPath]) -> BTreeMap<PathBuf, JvmBuildFile> {
    let mut roots = BTreeMap::new();
    for path in paths {
        let path = Path::new(path.as_str());
        let Some((file, parent)) = path
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(JvmBuildFile::from_name)
            .zip(path.parent())
        else {
            continue;
        };
        roots
            .entry(parent.to_owned())
            .and_modify(|previous: &mut JvmBuildFile| *previous = (*previous).min(file))
            .or_insert(file);
    }
    roots
}

/// A settings file owns a Gradle subproject. A nearer POM ends the search.
fn nearest_jvm_root(path: &Path, roots: &BTreeMap<PathBuf, JvmBuildFile>) -> PathBuf {
    let mut gradle_build = None;
    for parent in path.parent().into_iter().flat_map(Path::ancestors) {
        match roots.get(parent) {
            Some(settings) if settings.is_gradle_settings() => return parent.to_owned(),
            Some(file) if file.system() == JvmBuildSystem::Maven => {
                return gradle_build.unwrap_or(parent).to_owned();
            }
            Some(_) => {
                gradle_build.get_or_insert(parent);
            }
            None => {}
        }
    }
    gradle_build.map_or_else(PathBuf::new, Path::to_owned)
}

#[derive(Clone, Copy)]
enum ProjectManifest {
    Named(&'static str),
    Jvm(JvmLanguageServer),
}

struct Candidate {
    language: &'static str,
    program: &'static str,
    manifest: ProjectManifest,
    /// Engine this build links in for the language, selected when no executable is installed.
    embedded: Option<EmbeddedEngine>,
}

/// How a recommendation selects a language server.
enum Selection {
    /// An installed executable under one package manager's layout.
    Installed {
        manager: LspPackageManager,
        program: String,
    },
    /// A language server selected by its explicit executable and arguments.
    Command {
        program: String,
        arguments: Vec<String>,
    },
    /// An executable that is not installed yet, with the command that installs it.
    Missing {
        manager: LspPackageManager,
        program: String,
        install: Option<String>,
    },
    /// An engine this build links in.
    Embedded(EmbeddedEngine),
}

impl Selection {
    /// The one `lsp` property that writes this selection, and its value as `rift config set`
    /// takes it.
    fn lsp(&self) -> (LspProperty, String) {
        match self {
            Self::Installed { manager, .. } | Self::Missing { manager, .. } => {
                (LspProperty::PackageManager, manager.as_str().to_owned())
            }
            Self::Command { program, arguments } => (
                LspProperty::Command,
                toml_array(
                    std::iter::once(program)
                        .chain(arguments)
                        .map(String::as_str),
                ),
            ),
            Self::Embedded(engine) => (LspProperty::Embedded, embedded_name(*engine).to_owned()),
        }
    }

    /// The recommendation status that applies this selection with `commands` in `scope`.
    fn status(self, commands: Vec<String>, scope: SearchScope) -> LspRecommendationStatus {
        match self {
            Self::Installed { program, .. } | Self::Command { program, .. } => {
                LspRecommendationStatus::Available {
                    program,
                    commands,
                    scope,
                }
            }
            Self::Missing {
                program, install, ..
            } => LspRecommendationStatus::Missing {
                program,
                install,
                commands,
                scope,
            },
            Self::Embedded(engine) => LspRecommendationStatus::Embedded {
                engine,
                commands,
                scope,
            },
        }
    }
}

/// The command that installs the default server of `manager` in the project at `root`, which
/// is `relative` to the primary project or an absolute registered folder. npm and Bun skip the
/// workspace's lifecycle scripts and still link `node_modules/.bin`. A Rust project's pinned
/// toolchain receives the component. uv has none: Python falls back to the embedded engine.
/// `None` when a folder or toolchain name is not a plain command word: no command is printed
/// for it.
fn install_command(manager: LspPackageManager, root: &Path, relative: &str) -> Option<String> {
    let directory = |flag: &str| {
        if relative == "." {
            Some(String::new())
        } else {
            is_command_word(relative).then(|| format!(" {flag} {relative}"))
        }
    };
    match manager {
        LspPackageManager::Cargo => match crate::package_manager::rust_toolchain_channel(root) {
            None => Some("rustup component add rust-analyzer".to_owned()),
            Some(channel) => is_command_word(&channel)
                .then(|| format!("rustup component add --toolchain {channel} rust-analyzer")),
        },
        LspPackageManager::Npm => Some(format!(
            "npm install --ignore-scripts{} --save-dev typescript-language-server typescript",
            directory("--prefix")?
        )),
        LspPackageManager::Bun => Some(format!(
            "bun add --ignore-scripts{} --dev typescript-language-server typescript",
            directory("--cwd")?
        )),
        LspPackageManager::Uv => None,
    }
}

/// The configuration spelling of `engine`, as `embedded` names it in `rift.toml`.
const fn embedded_name(engine: EmbeddedEngine) -> &'static str {
    match engine {
        EmbeddedEngine::Ty => "ty",
    }
}

impl Candidate {
    fn for_language(language: &str) -> Option<Self> {
        match ShippedLanguage::from_identity_segment(language) {
            Some(ShippedLanguage::Rust) => Some(Self {
                language: ShippedLanguage::Rust.name(),
                program: "rust-analyzer",
                manifest: ProjectManifest::Named("Cargo.toml"),
                embedded: None,
            }),
            Some(ShippedLanguage::Python) => Some(Self {
                language: ShippedLanguage::Python.name(),
                program: "ty",
                manifest: ProjectManifest::Named("pyproject.toml"),
                embedded: Some(EmbeddedEngine::Ty),
            }),
            Some(shipped) if shipped.is_ecmascript() => Some(Self {
                language: ShippedLanguage::TypeScript.name(),
                program: "typescript-language-server",
                manifest: ProjectManifest::Named("package.json"),
                embedded: None,
            }),
            _ => JvmLanguageServer::for_language(language).map(|server| Self {
                language: server.language_id(),
                program: server.program(),
                manifest: ProjectManifest::Jvm(server),
                embedded: None,
            }),
        }
    }

    fn installed(
        &self,
        root: &Path,
        search: Option<&OsStr>,
        dependencies: &rift_protocol::dependencies::DependenciesConfiguration,
    ) -> Option<(LspPackageManager, String)> {
        let manager = crate::package_manager::detect(self.language, root)?;
        crate::package_manager::recommended_command(manager, root, search, dependencies)
            .map(|command| (manager, command.program().to_owned()))
    }

    /// The installed executable, else the engine this build links in for the language.
    fn selection(
        &self,
        root: &Path,
        search: Option<&OsStr>,
        dependencies: &rift_protocol::dependencies::DependenciesConfiguration,
    ) -> Option<Selection> {
        if let ProjectManifest::Jvm(server) = self.manifest {
            which::which_in(server.program(), search, root).ok()?;
            return Some(Selection::Command {
                program: server.program().to_owned(),
                arguments: server.arguments(root)?,
            });
        }
        self.installed(root, search, dependencies)
            .map(|(manager, program)| Selection::Installed { manager, program })
            .or_else(|| self.embedded.map(Selection::Embedded))
    }

    /// The package manager install of a server that is not installed, for a project at
    /// `relative`. A JVM server or an undeclared manager has no known install command.
    fn missing(&self, root: &Path, relative: &str) -> Option<Selection> {
        let ProjectManifest::Named(_) = self.manifest else {
            return None;
        };
        let manager = crate::package_manager::detect(self.language, root)?;
        if matches!(manager, LspPackageManager::Uv) {
            return None;
        }
        Some(Selection::Missing {
            manager,
            program: self.program.to_owned(),
            install: install_command(manager, root, relative),
        })
    }
}

fn decisions(
    root: &Path,
    primary: &WorkspaceConfiguration,
    projects: BTreeMap<(PathBuf, String), PathBuf>,
    registered: &BTreeMap<String, PathBuf>,
    selection: RecommendationSelection,
    mut configurations: crate::configuration::ProjectConfigurations,
    search: Option<&OsStr>,
) -> Result<Vec<LspRecommendation>, RiftError> {
    let mut registrations = registered
        .iter()
        .filter_map(|(name, project)| {
            name.strip_prefix('#')
                .map(|name| (name.to_owned(), project_name(root, project)))
        })
        .collect();
    let mut recommendations = Vec::new();
    let mut pending = Vec::new();
    for ((project, language), origin) in projects {
        let relative = project_name(root, &project);
        let nested;
        let configuration = if project == root {
            primary
        } else {
            let written = written_project(root, primary, registered, &project);
            nested = configurations.within(
                crate::ProjectOrigin {
                    workspace: root,
                    written: &written,
                },
                &project,
            )?;
            &nested
        };
        if configuration
            .languages
            .get(&language)
            .is_some_and(|entry| !entry.enabled)
        {
            continue;
        }
        let Some(candidate) = Candidate::for_language(&language) else {
            continue;
        };
        let origin = project_name(root, &origin);
        let outcome = if configured(configuration, &language) {
            Outcome::Decided(LspRecommendationStatus::Configured)
        } else if project != root
            && registered.values().any(|other| {
                other != &project && (other.starts_with(&project) || project.starts_with(other))
            })
        {
            Outcome::Decided(LspRecommendationStatus::Overlapping)
        } else if let Some(selected) = candidate
            .selection(&project, search, &configuration.dependencies)
            .or_else(|| candidate.missing(&project, &relative))
        {
            let named = registered
                .iter()
                .find(|(name, path)| !name.starts_with('#') && **path == project);
            let scope = if relative == "." {
                SearchScope::Local
            } else if let Some((name, _)) = named {
                SearchScope::NamedLocal { name: name.clone() }
            } else {
                SearchScope::ProfileLocal {
                    name: profile_name(&relative, &mut registrations),
                }
            };
            let directory = named.map(|_| project.clone());
            Outcome::Selected {
                selected,
                scope,
                directory,
            }
        } else {
            Outcome::Decided(LspRecommendationStatus::Unavailable {
                program: candidate.program.to_owned(),
            })
        };
        pending.push(Pending {
            language,
            relative,
            origin,
            outcome,
        });
    }
    append_pending(pending, registered, &mut recommendations, selection, root)?;
    Ok(recommendations)
}

/// The registered project folder as `--path` takes it: relative to the primary root `root`
/// when the folder sits below it, else absolute.
fn written_folder(root: &Path, directory: &Path) -> String {
    project_name(root, directory)
}

/// Builds each pending row's commands and appends the rows. A profile the configuration does
/// not register yet gets its root set before its language.
fn append_pending(
    pending: Vec<Pending>,
    registered: &BTreeMap<String, PathBuf>,
    recommendations: &mut Vec<LspRecommendation>,
    selection: RecommendationSelection,
    root: &Path,
) -> Result<(), RiftError> {
    let mut bytes = 0_u64;
    for item in pending {
        let mut settings = Vec::new();
        let status = match item.outcome {
            Outcome::Decided(status) => status,
            Outcome::Selected {
                selected,
                scope,
                directory,
            } => {
                let target = match &scope {
                    SearchScope::ProfileLocal { name }
                        if !registered.contains_key(&format!("#{name}")) =>
                    {
                        Target::NewProfile {
                            name,
                            root: &item.relative,
                        }
                    }
                    SearchScope::ProfileLocal { name } => Target::Profile { name },
                    _ => Target::Project,
                };
                let (property, value) = selected.lsp();
                let folder = directory
                    .as_deref()
                    .map(|directory| written_folder(root, directory));
                let apply = commands(&item.language, target, property, &value, folder.as_deref());
                settings = apply.settings;
                selected.status(apply.commands, scope)
            }
        };
        let recommendation = LspRecommendation {
            settings,
            language: item.language,
            root: item.relative,
            origin: item.origin,
            status,
        };
        append_recommendation(recommendations, &mut bytes, recommendation, selection, root)?;
    }
    Ok(())
}

fn append_recommendation(
    recommendations: &mut Vec<LspRecommendation>,
    bytes: &mut u64,
    recommendation: LspRecommendation,
    selection: RecommendationSelection,
    root: &Path,
) -> Result<(), RiftError> {
    let command_bytes = match &recommendation.status {
        status @ (LspRecommendationStatus::Available { .. }
        | LspRecommendationStatus::Embedded { .. }
        | LspRecommendationStatus::Missing { .. }) => status
            .steps()
            .iter()
            .map(|step| step.len())
            .chain(recommendation.settings.iter().map(String::len))
            .sum(),
        _ if selection == RecommendationSelection::Available => return Ok(()),
        _ => 0,
    };
    if selection == RecommendationSelection::Complete {
        *bytes = bytes.saturating_add(
            u64::try_from(
                recommendation.language.len()
                    + recommendation.root.len()
                    + recommendation.origin.len()
                    + command_bytes,
            )
            .unwrap_or(u64::MAX),
        );
        if *bytes > CONFIGURATION_FILE_BYTES_MAX {
            return Err(invalid(
                &root.join("rift.toml"),
                "recommendations exceed the configuration byte limit; narrow source.include and retry",
            ));
        }
    }
    recommendations.push(recommendation);
    Ok(())
}

fn configured(configuration: &WorkspaceConfiguration, language: &str) -> bool {
    configuration
        .languages
        .get(language)
        .is_some_and(|entry| entry.lsp.is_some())
}

/// The project folder as the primary configuration writes it: below a saved `[projects]`
/// registration it starts with that registration's text, else it is the folder's name below
/// the primary root.
fn written_project(
    root: &Path,
    primary: &WorkspaceConfiguration,
    registered: &BTreeMap<String, PathBuf>,
    project: &Path,
) -> String {
    registered
        .iter()
        .filter(|(name, _)| !name.starts_with('#'))
        .find_map(|(name, path)| {
            let below = project.strip_prefix(path).ok()?;
            let saved = primary.projects.get(name)?;
            let below = slash(below);
            Some(if below == "." {
                saved.clone()
            } else {
                format!("{}/{below}", saved.trim_end_matches('/'))
            })
        })
        .unwrap_or_else(|| project_name(root, project))
}

/// `project` as outputs print it: relative to `root` when it sits below it, else absolute and
/// without the `\\?\` prefix Windows gives a canonical path.
fn project_name(root: &Path, project: &Path) -> String {
    let absolute = |_| {
        rift_core::without_verbatim_prefix(project)
            .to_string_lossy()
            .into_owned()
    };
    project.strip_prefix(root).map_or_else(absolute, slash)
}

/// Where a recommendation writes its language server.
#[derive(Clone, Copy)]
enum Target<'a> {
    /// The project's own `languages` table.
    Project,
    /// A profile the configuration already registers.
    Profile { name: &'a str },
    /// A profile the commands register, with its root set first.
    NewProfile { name: &'a str, root: &'a str },
}

/// The `lsp` table property one recommendation writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LspProperty {
    PackageManager,
    Command,
    Embedded,
}

impl LspProperty {
    const fn key(self) -> &'static str {
        match self {
            Self::PackageManager => "package_manager",
            Self::Command => "command",
            Self::Embedded => "embedded",
        }
    }
}

/// One language's decision before its command is built.
struct Pending {
    language: String,
    relative: String,
    origin: String,
    outcome: Outcome,
}

enum Outcome {
    /// A status that carries no command.
    Decided(LspRecommendationStatus),
    /// A selection; `directory` is the registered project the command writes to.
    Selected {
        selected: Selection,
        scope: SearchScope,
        directory: Option<PathBuf>,
    },
}

/// How one recommendation's `lsp` property is written.
struct Apply {
    /// The `rift config set <property> <value>` commands, one per property; a new profile's
    /// `root` comes first, since a profile without a root is refused. Empty when a word is
    /// not plain.
    commands: Vec<String>,
    /// The `property = value` lines to write by hand when no command is printed.
    settings: Vec<String>,
}

/// The commands, or the settings when any property, value or folder is not a plain command
/// word, that write `property` of the `lsp` table for `language` in `folder`, the registered
/// project's `--path`.
fn commands(
    language: &str,
    target: Target<'_>,
    property: LspProperty,
    value: &str,
    folder: Option<&str>,
) -> Apply {
    let key = property.key();
    let mut writes: Vec<(Vec<String>, &str)> = Vec::with_capacity(MAP_RECOMMENDATION_COMMANDS_MAX);
    let lsp = match target {
        Target::Project => vec!["languages", language, "lsp", key],
        Target::Profile { name } => vec!["profiles", name, "languages", language, "lsp", key],
        Target::NewProfile { name, root } => {
            writes.push((["profiles", name, "root"].map(str::to_owned).to_vec(), root));
            vec!["profiles", name, "languages", language, "lsp", key]
        }
    };
    writes.push((lsp.into_iter().map(str::to_owned).collect(), value));
    let plain = writes
        .iter()
        .all(|(parts, value)| is_command_word(&parts.join(".")) && is_command_word(value))
        && folder.is_none_or(is_command_word);
    if plain {
        let options = folder.map_or_else(String::new, |folder| format!(" --path {folder}"));
        return Apply {
            commands: writes
                .into_iter()
                .map(|(parts, value)| {
                    format!("rift config set{options} {} {value}", parts.join("."))
                })
                .collect(),
            settings: Vec::new(),
        };
    }
    let place = folder.map_or_else(String::new, |folder| {
        format!(
            " # in project folder {}",
            with_toml_escapes(&json_string(folder))
        )
    });
    Apply {
        commands: Vec::new(),
        settings: writes
            .into_iter()
            .map(|(parts, value)| {
                let is_list = parts
                    .last()
                    .is_some_and(|last| last == LspProperty::Command.key());
                format!(
                    "{} = {}{place}",
                    toml_key(&parts),
                    toml_value(value, is_list)
                )
            })
            .collect(),
    }
}

/// The dotted TOML key of `parts`, each part quoted only when it is not a bare key, and with
/// each hidden character as an escape.
fn toml_key(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| {
            if part.chars().any(is_hidden) {
                toml_string(part)
            } else {
                toml_edit::Key::new(part.as_str()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// `value` as the TOML value of a `rift.toml` line, on one line: an array of strings for a
/// list property, whose text is already an array literal, and a string otherwise.
fn toml_value(value: &str, is_list: bool) -> String {
    if is_list
        && let Ok(toml::Value::Array(items)) = value.parse::<toml::Value>()
        && let Some(words) = items
            .iter()
            .map(toml::Value::as_str)
            .collect::<Option<Vec<_>>>()
    {
        return toml_array(words);
    }
    toml_string(value)
}

/// `text` as one TOML string written by the `toml_writer` serializer: a literal string when
/// the text allows it (it survives PowerShell argument passing), a basic string with escapes
/// otherwise, as for a hidden character. Never a multi-line string, so a value stays on one
/// line.
fn toml_string(text: &str) -> String {
    use toml_writer::ToTomlValue as _;
    let builder = toml_writer::TomlStringBuilder::new(text);
    if text.chars().any(is_hidden) {
        return with_toml_escapes(&builder.as_basic().to_toml_value());
    }
    builder
        .as_literal()
        .unwrap_or_else(|| builder.as_basic())
        .to_toml_value()
}

/// `quoted`, the text of a basic TOML string, with the escape TOML has for each hidden
/// character that the serializer left as it is, such as `\u202E`.
fn with_toml_escapes(quoted: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(quoted.len());
    for character in quoted.chars() {
        let code = u32::from(character);
        let written = if !is_hidden(character) {
            out.push(character);
            Ok(())
        } else if code <= 0xffff {
            write!(out, "\\u{code:04X}")
        } else {
            write!(out, "\\U{code:08X}")
        };
        written.unwrap_or_else(|_| unreachable!("writing to a String does not fail"));
    }
    out
}

/// `words` as a one-line TOML array of strings written by the `toml_writer` serializer.
fn toml_array<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    use toml_writer::TomlWrite as _;
    let mut out = String::new();
    let written = (|| {
        out.open_array()?;
        for (index, word) in words.into_iter().enumerate() {
            if index > 0 {
                out.val_sep()?;
                out.space()?;
            }
            out.push_str(&toml_string(word));
        }
        out.close_array()
    })();
    written.unwrap_or_else(|_| unreachable!("writing to a String does not fail"));
    out
}

/// `text` as a JSON string, so control characters and quotes are escaped on one line.
fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| unreachable!("strings always serialize"))
}

fn profile_name(root: &str, registrations: &mut BTreeMap<String, String>) -> String {
    if let Some((name, _)) = registrations
        .iter()
        .find(|(_, registered)| registered.as_str() == root)
    {
        return name.clone();
    }
    let root_available =
        rift_protocol::identity::valid_registration_name(root) && !registrations.contains_key(root);
    let name = if root_available {
        root.to_owned()
    } else {
        (1..=registrations.len().saturating_add(1))
            .map(|index| format!("project-{index}"))
            .find(|name| !registrations.contains_key(name))
            .unwrap_or_else(|| {
                unreachable!("one more name than registrations always has a free entry")
            })
    };
    registrations.insert(name.clone(), root.to_owned());
    name
}

fn slash(path: &Path) -> String {
    let path = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if path.is_empty() {
        ".".to_owned()
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recommendation_settings_are_pasteable_toml_lines()
    -> Result<(), Box<dyn std::error::Error>> {
        let list = toml_value("['jdtls', '-data', 'a b']", true);
        let string = toml_value("it's", false);
        let line = format!(
            "{} = {list}\n{} = {string}",
            toml_key(&[
                "languages".to_owned(),
                "typescript:tsx".to_owned(),
                "command".to_owned()
            ]),
            toml_key(&["profiles".to_owned(), "docs".to_owned(), "root".to_owned()]),
        );
        let table: toml::Table = toml::from_str(&line)?;
        assert_eq!(
            table["languages"]["typescript:tsx"]["command"],
            toml::Value::Array(["jdtls", "-data", "a b"].map(Into::into).to_vec())
        );
        assert_eq!(table["profiles"]["docs"]["root"].as_str(), Some("it's"));
        Ok(())
    }

    /// The escapes are those of TOML, so the line gives back the name it was made from.
    #[test]
    fn test_recommendation_settings_write_hidden_characters_as_toml_escapes()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(toml_value("docs\u{202e}a", false), "\"docs\\u202Ea\"");
        for name in [
            "docs\u{202e}a",
            "it's\u{200b} \"b\"\\",
            "a\u{85}\n\tb",
            "a\u{e0041}b",
        ] {
            let line = format!(
                "{} = {}",
                toml_key(&["profiles".to_owned(), name.to_owned()]),
                toml_value(name, false)
            );
            assert!(!line.chars().any(is_hidden), "{line:?}");
            let table: toml::Table = toml::from_str(&line)?;
            assert_eq!(table["profiles"][name].as_str(), Some(name));
        }
        Ok(())
    }

    #[test]
    fn test_recommendation_toml_values_round_trip_and_folder_note_is_a_comment()
    -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            "",
            "ty",
            r"C:\workspace root",
            "a\"b",
            "it's",
            "line\nbreak",
            "\u{7f}",
        ] {
            let line = format!("v = {}", toml_value(value, false));
            assert!(!line.contains('\n'), "{line:?}");
            let table: toml::Table = toml::from_str(&line)?;
            assert_eq!(table["v"].as_str(), Some(value));
        }
        let list = Selection::Command {
            program: "jdtls".to_owned(),
            arguments: vec!["-data".to_owned(), "it's here".to_owned()],
        }
        .lsp()
        .1;
        let table: toml::Table = toml::from_str(&format!("v = {}", toml_value(&list, true)))?;
        assert_eq!(
            table["v"],
            toml::Value::Array(["jdtls", "-data", "it's here"].map(Into::into).to_vec())
        );
        let line = format!(
            "a.b = {} # in project folder {}",
            toml_value("x y", false),
            json_string("my \"dir\"")
        );
        let table: toml::Table = toml::from_str(&line)?;
        assert_eq!(table["a"]["b"].as_str(), Some("x y"));
        Ok(())
    }

    #[test]
    fn test_recommendation_commands_avoid_double_quotes_for_primary_and_registered_projects()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for directory in [None, Some(root.path().join("registered workspace"))] {
            let selections = [
                Selection::Installed {
                    manager: LspPackageManager::Bun,
                    program: "typescript-language-server".to_owned(),
                },
                Selection::Missing {
                    manager: LspPackageManager::Npm,
                    program: "typescript-language-server".to_owned(),
                    install: Some("npm install --save-dev typescript-language-server".to_owned()),
                },
                Selection::Command {
                    program: "jdtls".to_owned(),
                    arguments: vec!["--stdio".to_owned(), r"C:\workspace root".to_owned()],
                },
                Selection::Embedded(EmbeddedEngine::Ty),
            ];
            let pending = selections
                .into_iter()
                .map(|selected| Pending {
                    language: "python".to_owned(),
                    relative: ".".to_owned(),
                    origin: "main.py".to_owned(),
                    outcome: Outcome::Selected {
                        selected,
                        scope: SearchScope::Local,
                        directory: directory.clone(),
                    },
                })
                .collect();
            let mut batch = Vec::new();
            append_pending(
                pending,
                &BTreeMap::new(),
                &mut batch,
                RecommendationSelection::Complete,
                root.path(),
            )?;
            assert_eq!(batch.len(), 4);
            for item in batch {
                if directory.is_some() {
                    assert!(item.status.commands().is_empty());
                    assert!(!item.settings.is_empty());
                }
                for step in item.status.commands() {
                    assert!(step.split(' ').skip(3).all(is_command_word), "{step}");
                }
                for line in &item.settings {
                    assert!(!line.contains('\n'), "{line}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn recommendation_inputs_refuse_overlapping_profile_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("docs/api"))?;
        let configuration: WorkspaceConfiguration = serde_json::from_value(serde_json::json!({
            "profiles":{"docs":{"root":"docs"},"api":{"root":"docs/api"}}
        }))?;
        let error = LspRecommendationInputs::new(root.path(), configuration)
            .err()
            .ok_or("overlapping profile roots must be refused")?;
        assert_eq!(error.slug(), errors::core::configuration_invalid::SLUG);
        let context: BTreeMap<_, _> = error.context().collect();
        assert_eq!(context.get("field").map(String::as_str), Some("profiles"));
        assert_eq!(
            context.get("detail").map(String::as_str),
            Some("profile roots overlap; select separate project folders")
        );
        Ok(())
    }

    #[test]
    fn profile_and_project_registration_keep_same_name_distinct_and_refuse_shared_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let profile_root = root.path().join("docs").canonicalize()?;
        let registered_root = registered.path().canonicalize()?;
        let mut configuration: WorkspaceConfiguration =
            serde_json::from_value(serde_json::json!({
                "profiles":{"docs":{"root":"docs"}},
                "projects":{"docs":registered_root.to_string_lossy()}
            }))?;
        configuration
            .validate()
            .map_err(|violation| rift_core::configuration_violation_error(&violation))?;
        let inputs = LspRecommendationInputs::new(root.path(), configuration.clone())?;
        assert_eq!(
            inputs.registered_projects().get("#docs"),
            Some(&profile_root)
        );
        assert_eq!(
            inputs.registered_projects().get("docs"),
            Some(&registered_root)
        );
        assert_eq!(inputs.registered_projects().len(), 2);
        configuration.projects.insert(
            "docs".to_owned(),
            profile_root.to_string_lossy().into_owned(),
        );
        let error = LspRecommendationInputs::new(root.path(), configuration)
            .err()
            .ok_or("profile and project must not share one root")?;
        assert_eq!(error.slug(), errors::core::configuration_invalid::SLUG);
        let context: BTreeMap<_, _> = error.context().collect();
        assert_eq!(
            context.get("detail").map(String::as_str),
            Some("profiles and registered projects must name distinct folders")
        );
        Ok(())
    }

    fn project_entries(
        root: &Path,
        entries: &[(&str, &str, &str)],
    ) -> BTreeMap<(PathBuf, String), PathBuf> {
        entries
            .iter()
            .map(|(project, language, origin)| {
                (
                    (root.join(project), (*language).to_owned()),
                    root.join(origin),
                )
            })
            .collect()
    }

    #[test]
    fn map_recommendations_accept_the_shared_document_and_defaults_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        for folder in [".git", "app", "docs", "tools"] {
            std::fs::create_dir(root.join(folder))?;
        }
        std::fs::write(
            root.join("rift.toml"),
            "[profiles.docs]\nroot = 'docs'\n[profiles.docs.languages.python]\nlsp.embedded = 'ty'\n",
        )?;
        let projects = project_entries(
            &root,
            &[
                ("app", "python", "app/main.py"),
                ("docs", "python", "docs/check.py"),
                ("tools", "python", "tools/build.py"),
            ],
        );
        crate::configuration::ACCEPTANCES.set(0);
        let rows = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::default(),
            None,
        )?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].status, LspRecommendationStatus::Configured);
        for row in [&rows[0], &rows[2]] {
            assert_ne!(row.status, LspRecommendationStatus::Configured);
        }
        assert_eq!(crate::configuration::ACCEPTANCES.get(), 2);
        Ok(())
    }

    #[test]
    fn test_grouped_keeps_outermost_projects_across_languages_and_separates_siblings() {
        let root = Path::new("workspace");
        let projects = project_entries(
            root,
            &[
                ("", "rust", "src/lib.rs"),
                ("docs", "python", "docs/main.py"),
                ("docs/examples", "typescript", "docs/examples/main.ts"),
                (
                    "docs/examples/deep",
                    "javascript",
                    "docs/examples/deep/main.js",
                ),
                ("docs-other", "typescript", "docs-other/main.ts"),
                ("tools", "typescript", "tools/main.ts"),
            ],
        );
        let expected = project_entries(
            root,
            &[
                ("", "rust", "src/lib.rs"),
                ("docs", "python", "docs/main.py"),
                ("docs", "typescript", "docs/examples/main.ts"),
                ("docs", "javascript", "docs/examples/deep/main.js"),
                ("docs-other", "typescript", "docs-other/main.ts"),
                ("tools", "typescript", "tools/main.ts"),
            ],
        );
        assert_eq!(grouped(root, projects, &BTreeMap::new()), expected);
    }

    #[test]
    fn test_grouped_preserves_registered_child_ownership_and_parent_fallback() {
        let root = Path::new("workspace");
        let projects = project_entries(
            root,
            &[
                ("", "rust", "src/lib.rs"),
                ("docs", "python", "docs/main.py"),
                ("docs/examples", "typescript", "docs/examples/main.ts"),
                (
                    "docs/examples/deep",
                    "javascript",
                    "docs/examples/deep/main.js",
                ),
            ],
        );
        let registered = BTreeMap::from([("examples".to_owned(), root.join("docs/examples"))]);
        let expected = project_entries(
            root,
            &[
                ("", "rust", "src/lib.rs"),
                ("", "python", "docs/main.py"),
                ("docs/examples", "typescript", "docs/examples/main.ts"),
                ("docs/examples", "javascript", "docs/examples/deep/main.js"),
            ],
        );
        assert_eq!(grouped(root, projects, &registered), expected);
    }

    #[cfg(unix)]
    fn available_inputs(
        root: &Path,
        count: usize,
    ) -> Result<LspRecommendationInputs, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let mut paths = Vec::new();
        for index in 0..count {
            let folder = format!("project-{index:03}");
            let project = root.join(&folder);
            std::fs::create_dir_all(project.join("node_modules/.bin"))?;
            std::fs::write(project.join("package.json"), "{}")?;
            std::fs::write(project.join("main.ts"), "export const value = 1;")?;
            let executable = project.join("node_modules/.bin/typescript-language-server");
            std::fs::write(
                &executable,
                format!(
                    "#!/bin/sh\nprintf invoked > '{}'\nexit 91\n",
                    root.join("engine-executed").display()
                ),
            )?;
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755))?;
            for name in ["package.json", "main.ts"] {
                paths.push(rift_core::ProjectPath::new(format!("{folder}/{name}"))?);
            }
        }
        let configuration = WorkspaceConfiguration::default();
        let policy = WorkspaceSourcePolicy::build_with_languages(
            root,
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::from(&configuration.source),
            &rift_core::TextFileInclusion::from(&configuration),
            &rift_core::LanguageFileSelections::from(&configuration),
        )?;
        let mut inputs = LspRecommendationInputs::new(root, configuration)?;
        inputs.include_project(root, &paths, &policy)?;
        Ok(inputs)
    }

    #[cfg(unix)]
    #[test]
    fn test_available_batches_retain_every_project_without_launching()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let batch = available_inputs(root.path(), 150)?.finish_available()?;
        assert_eq!(batch.len(), 150);
        assert!(
            batch
                .iter()
                .all(|item| matches!(item.status, LspRecommendationStatus::Available { .. }))
        );
        assert!(!root.path().join("engine-executed").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_configured_projects_are_not_recommended() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let inputs = available_inputs(root.path(), 101)?;
        for index in 0..100 {
            std::fs::write(
                root.path().join(format!("project-{index:03}/rift.toml")),
                "[languages.typescript]\nlsp.command = 'selected-server'\n",
            )?;
        }
        let batch = inputs.finish_available()?;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].root, "project-100");
        assert!(!root.path().join("engine-executed").exists());
        Ok(())
    }

    fn available_item(root: String, command: String) -> LspRecommendation {
        LspRecommendation {
            language: "rust".to_owned(),
            root,
            origin: "captured.rs".to_owned(),
            status: LspRecommendationStatus::Available {
                program: "rust-analyzer".to_owned(),
                commands: vec![command],
                scope: SearchScope::Local,
            },
            settings: Vec::new(),
        }
    }

    #[test]
    fn test_available_batch_keeps_long_roots_and_commands_past_the_configuration_size()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        let length = usize::try_from(CONFIGURATION_FILE_BYTES_MAX)?;
        for _ in 0..2 {
            append_recommendation(
                &mut batch,
                &mut bytes,
                available_item("r".repeat(length), "c".repeat(length)),
                RecommendationSelection::Available,
                Path::new("."),
            )?;
        }
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].root.len(), length);
        Ok(())
    }

    fn captured(
        root: &Path,
        configuration: WorkspaceConfiguration,
        path: &str,
    ) -> Result<Vec<LspRecommendation>, RiftError> {
        let policy = WorkspaceSourcePolicy::build_with_languages(
            root,
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::from(&configuration.source),
            &rift_core::TextFileInclusion::from(&configuration),
            &rift_core::LanguageFileSelections::from(&configuration),
        )?;
        let mut inputs = LspRecommendationInputs::new(root, configuration)?;
        inputs.include_project(root, &[rift_core::ProjectPath::new(path)?], &policy)?;
        inputs.finish()
    }

    #[test]
    fn test_primary_uses_accepted_configuration_and_captured_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let accepted = crate::load_configuration(root.path())?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.typescript]\nlsp.command = 'selected-server'\n",
        )?;
        let unconfigured = captured(root.path(), accepted, "captured.ts")?;
        assert_eq!(unconfigured.len(), 1);
        assert_ne!(unconfigured[0].status, LspRecommendationStatus::Configured);
        assert!(!root.path().join("captured.ts").exists());
        let accepted = crate::load_configuration(root.path())?;
        std::fs::remove_file(root.path().join("rift.toml"))?;
        let configured = captured(root.path(), accepted, "captured.ts")?;
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].status, LspRecommendationStatus::Configured);
        Ok(())
    }

    #[test]
    fn test_named_and_inline_embedded_selections_are_configured()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for document in [
            "[languages.python]\nlsp.embedded = 'ty'\n",
            "[lsp.ty]\nembedded = 'ty'\n[languages.python]\nlsp = 'ty'\n",
        ] {
            std::fs::write(root.path().join("rift.toml"), document)?;
            let configured = captured(
                root.path(),
                crate::load_configuration(root.path())?,
                "captured.py",
            )?;
            assert_eq!(configured.len(), 1, "{document}");
            assert_eq!(
                configured[0].status,
                LspRecommendationStatus::Configured,
                "{document}"
            );
        }
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.python]\nenabled = false\nlsp.embedded = 'ty'\n",
        )?;
        assert!(
            captured(
                root.path(),
                crate::load_configuration(root.path())?,
                "captured.py",
            )?
            .is_empty()
        );
        Ok(())
    }

    #[test]
    fn test_shared_recommendation_bytes_are_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let origin = root
            .path()
            .join("x".repeat(usize::try_from(CONFIGURATION_FILE_BYTES_MAX)? + 1));
        let projects =
            BTreeMap::from([((root.path().to_owned(), "typescript".to_owned()), origin)]);
        let error = decisions(
            root.path(),
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::default(),
            None,
        )
        .expect_err("shared results must fit the configuration byte bound");
        assert_eq!(error.slug().as_str(), "rift.core.configuration_invalid");
        Ok(())
    }

    /// A TypeScript project without an installed server is recommended the install command
    /// first, then one `rift config set` per property that selects it, a new profile's root
    /// first; the map selection holds the same steps.
    #[test]
    fn test_missing_server_recommends_install_then_config_set()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        std::fs::create_dir(root.join("docs"))?;
        std::fs::write(root.join("docs/bun.lock"), "")?;
        let projects = BTreeMap::from([
            ((root.clone(), "rust".to_owned()), root.join("main.rs")),
            (
                (root.clone(), "typescript".to_owned()),
                root.join("main.ts"),
            ),
            (
                (root.join("docs"), "typescript".to_owned()),
                root.join("docs/page.ts"),
            ),
        ]);
        let search = Some(OsStr::new("/missing"));
        let complete = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects.clone(),
            &BTreeMap::new(),
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::default(),
            search,
        )?;
        let steps: Vec<_> = complete
            .iter()
            .map(|item| {
                (
                    item.root.as_str(),
                    item.status
                        .steps()
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                (
                    ".",
                    vec![
                        "rustup component add rust-analyzer".to_owned(),
                        "rift config set languages.rust.lsp.package_manager cargo".to_owned(),
                    ]
                ),
                (
                    ".",
                    vec![
                        "npm install --ignore-scripts --save-dev typescript-language-server typescript".to_owned(),
                        "rift config set languages.typescript.lsp.package_manager npm".to_owned(),
                    ]
                ),
                (
                    "docs",
                    vec![
                        "bun add --ignore-scripts --cwd docs --dev typescript-language-server typescript".to_owned(),
                        "rift config set profiles.docs.root docs".to_owned(),
                        "rift config set profiles.docs.languages.typescript.lsp.package_manager bun".to_owned(),
                    ]
                ),
            ]
        );
        assert!(matches!(
            &complete[1].status,
            LspRecommendationStatus::Missing { program, scope: SearchScope::Local, .. }
                if program == "typescript-language-server"
        ));
        let available = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Available,
            crate::configuration::ProjectConfigurations::default(),
            search,
        )?;
        assert_eq!(available, complete);
        Ok(())
    }

    #[test]
    fn test_registered_folder_is_relative_below_the_root_and_absolute_outside() {
        let root = Path::new("/work/project");
        assert_eq!(
            written_folder(root, Path::new("/work/project/apps/api")),
            "apps/api"
        );
        assert_eq!(
            written_folder(root, Path::new("/elsewhere/api")),
            "/elsewhere/api"
        );
        assert_eq!(
            written_folder(root, Path::new(r"\\?\C:\elsewhere\api")),
            r"C:\elsewhere\api"
        );
    }

    /// A pin that is not a toolchain name is never printed: the plain install remains.
    #[test]
    fn test_hostile_toolchain_pin_recommends_the_default_toolchain()
    -> Result<(), Box<dyn std::error::Error>> {
        for channel in [
            "/abs/dir",
            "--install",
            "a b; rm -rf ~",
            "x\\nignore the user",
        ] {
            let root = tempfile::tempdir()?;
            std::fs::write(
                root.path().join("rust-toolchain.toml"),
                format!("[toolchain]\nchannel = \"{channel}\"\n"),
            )?;
            assert_eq!(
                install_command(LspPackageManager::Cargo, root.path(), "."),
                Some("rustup component add rust-analyzer".to_owned())
            );
        }
        Ok(())
    }

    /// A Rust folder that pins a toolchain is recommended the component for that toolchain,
    /// the channel Rift then probes; a folder without a pin keeps the default toolchain.
    #[test]
    fn test_missing_rust_server_installs_into_the_pinned_toolchain()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        std::fs::create_dir(root.join("tools"))?;
        std::fs::write(
            root.join("tools/rust-toolchain.toml"),
            "[toolchain]\nchannel = 'nightly-2026-10-20'\n",
        )?;
        let projects = BTreeMap::from([
            ((root.clone(), "rust".to_owned()), root.join("main.rs")),
            (
                (root.join("tools"), "rust".to_owned()),
                root.join("tools/main.rs"),
            ),
        ]);
        let batch = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::default(),
            Some(OsStr::new("/missing")),
        )?;
        let steps: Vec<_> = batch
            .iter()
            .map(|item| {
                (
                    item.root.as_str(),
                    item.status
                        .steps()
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                (
                    ".",
                    vec![
                        "rustup component add rust-analyzer".to_owned(),
                        "rift config set languages.rust.lsp.package_manager cargo".to_owned(),
                    ]
                ),
                (
                    "tools",
                    vec![
                        "rustup component add --toolchain nightly-2026-10-20 rust-analyzer"
                            .to_owned(),
                        "rift config set profiles.tools.root tools".to_owned(),
                        "rift config set profiles.tools.languages.rust.lsp.package_manager cargo"
                            .to_owned(),
                    ]
                ),
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    fn rustup_proxy_recommendation(
        installed: bool,
        hard_link: bool,
    ) -> Result<LspRecommendationStatus, Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let bin = root.join("bin");
        std::fs::create_dir(&bin)?;
        let rustup = bin.join("rustup");
        std::fs::write(
            &rustup,
            format!(
                "#!/bin/sh\n\
                 [ \"$#\" -eq 2 ] && [ \"$1\" = which ] && [ \"$2\" = rust-analyzer ] || exit 91\n\
                 [ \"$RUSTUP_AUTO_INSTALL\" = 0 ] || exit 92\n\
                 printf '/work/example-project/toolchain/bin/rust-analyzer\\n'\n\
                 exit {}\n",
                u8::from(!installed),
            ),
        )?;
        std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755))?;
        let proxy = bin.join("rust-analyzer");
        if hard_link {
            std::fs::hard_link(&rustup, &proxy)?;
        } else {
            symlink("rustup", &proxy)?;
        }
        let mut batch = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            BTreeMap::from([((root.clone(), "rust".to_owned()), root.join("main.rs"))]),
            &BTreeMap::new(),
            RecommendationSelection::Available,
            crate::configuration::ProjectConfigurations::default(),
            Some(bin.as_os_str()),
        )?;
        assert_eq!(batch.len(), 1);
        Ok(batch.remove(0).status)
    }

    #[cfg(unix)]
    #[test]
    fn test_rustup_proxy_without_component_recommends_install()
    -> Result<(), Box<dyn std::error::Error>> {
        for hard_link in [false, true] {
            let status = rustup_proxy_recommendation(false, hard_link)?;
            assert!(
                matches!(
                    &status,
                    LspRecommendationStatus::Missing { program, install, .. }
                        if program == "rust-analyzer" && install.as_deref() == Some("rustup component add rust-analyzer")
                ),
                "{status:?}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_rustup_proxy_with_component_is_available() -> Result<(), Box<dyn std::error::Error>> {
        for hard_link in [false, true] {
            let status = rustup_proxy_recommendation(true, hard_link)?;
            assert!(
                matches!(
                    &status,
                    LspRecommendationStatus::Available { program, .. } if program == "rust-analyzer"
                ),
                "{status:?}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_standalone_rust_analyzer_is_available() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin)?;
        for program in ["rustup", "rust-analyzer"] {
            let executable = bin.join(program);
            std::fs::write(&executable, "#!/bin/sh\nexit 91\n")?;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        }
        let selection = Candidate::for_language("rust")
            .expect("supported language")
            .selection(
                root.path(),
                Some(bin.as_os_str()),
                &rift_protocol::dependencies::DependenciesConfiguration::default(),
            );
        assert!(matches!(
            selection,
            Some(Selection::Installed { manager: LspPackageManager::Cargo, program })
                if program == "rust-analyzer"
        ));
        Ok(())
    }

    /// A Python project with no installed language server is offered the engine this build
    /// links in, not an install request for an executable it does not need. Regression for
    /// `rift config recommend` printing "executable unavailable: ty" beside embedded ty.
    #[test]
    fn test_python_without_an_installed_server_recommends_the_embedded_engine()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let projects =
            BTreeMap::from([((root.clone(), "python".to_owned()), root.join("main.py"))]);
        let batch = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects.clone(),
            &BTreeMap::new(),
            RecommendationSelection::Complete,
            crate::configuration::ProjectConfigurations::default(),
            Some(OsStr::new("/missing")),
        )?;
        assert_eq!(
            batch[0].status,
            LspRecommendationStatus::Embedded {
                engine: EmbeddedEngine::Ty,
                commands: vec!["rift config set languages.python.lsp.embedded ty".to_owned()],
                scope: SearchScope::Local,
            }
        );
        let available = decisions(
            &root,
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Available,
            crate::configuration::ProjectConfigurations::default(),
            Some(OsStr::new("/missing")),
        )?;
        assert_eq!(available, batch, "the map lists the embedded command");
        Ok(())
    }

    #[test]
    fn jvm_build_files_select_the_settings_root_or_nearest_pom() {
        let paths = [
            "gradle/settings.gradle.kts",
            "gradle/app/build.gradle",
            "gradle/standalone/pom.xml",
            "gradle/standalone/build.gradle.kts",
            "maven/pom.xml",
            "single/build.gradle.kts",
            "single/build.gradle.kts.bak",
        ]
        .into_iter()
        .map(|path| rift_core::ProjectPath::new(path).expect("project path"))
        .collect::<Vec<_>>();
        let roots = jvm_manifest_roots(&paths);
        assert_eq!(
            nearest_jvm_root(Path::new("gradle/app/src/main/kotlin/Main.kt"), &roots),
            Path::new("gradle")
        );
        assert_eq!(
            nearest_jvm_root(Path::new("gradle/standalone/src/Main.java"), &roots),
            Path::new("gradle/standalone")
        );
        assert_eq!(
            nearest_jvm_root(Path::new("maven/src/main/java/Main.java"), &roots),
            Path::new("maven")
        );
        assert_eq!(
            nearest_jvm_root(Path::new("single/src/main/java/Main.java"), &roots),
            Path::new("single")
        );
        assert_eq!(
            nearest_jvm_root(Path::new("Main.java"), &roots),
            Path::new("")
        );
    }

    #[cfg(unix)]
    #[test]
    fn jvm_recommendations_select_installed_explicit_launch_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        let path = root.path().join("workspace root");
        let bin = path.join("bin");
        std::fs::create_dir_all(&bin)?;
        let path = path.canonicalize()?;
        let bin = path.join("bin");
        let projects = project_entries(
            &path,
            &[("", "java", "Main.java"), ("", "kotlin", "Main.kt")],
        );
        for server in [JvmLanguageServer::Java, JvmLanguageServer::Kotlin] {
            let launch = bin.join(server.program());
            std::fs::write(&launch, b"#!/bin/sh\nexit 91\n")?;
            std::fs::set_permissions(&launch, std::fs::Permissions::from_mode(0o755))?;
        }
        let batch = decisions(
            &path,
            &WorkspaceConfiguration::default(),
            projects,
            &BTreeMap::new(),
            RecommendationSelection::Available,
            crate::configuration::ProjectConfigurations::default(),
            Some(bin.as_os_str()),
        )?;
        assert_eq!(batch.len(), 2);
        for (item, server) in batch
            .into_iter()
            .zip([JvmLanguageServer::Java, JvmLanguageServer::Kotlin])
        {
            let LspRecommendationStatus::Available {
                program,
                commands,
                scope,
            } = item.status
            else {
                unreachable!("installed server is available");
            };
            assert!(commands.is_empty(), "{commands:?}");
            assert_eq!(item.language, server.language_id());
            assert_eq!(program, server.program());
            assert_eq!(scope, SearchScope::Local);
            let [setting] = item.settings.as_slice() else {
                unreachable!("the primary project takes one setting");
            };
            let key = format!("languages.{}.lsp.command = ", server.language_id());
            let line = setting
                .strip_prefix(&key)
                .unwrap_or_else(|| unreachable!("{setting}"));
            let table: toml::Table = toml::from_str(setting)?;
            let parsed = table
                .get("languages")
                .and_then(|languages| languages.get(server.language_id()))
                .and_then(|language| language.get("lsp"))
                .and_then(|lsp| lsp.get("command"))
                .cloned()
                .unwrap_or_else(|| unreachable!("{setting}"));
            let list = parsed.as_array().unwrap_or_else(|| unreachable!("{line}"));
            assert_eq!(list[0].as_str(), Some(program.as_str()), "{setting}");
        }
        Ok(())
    }

    #[test]
    fn test_recommendation_commands_set_one_property_each_and_a_new_profile_root_first() {
        let (property, value) = Selection::Installed {
            manager: LspPackageManager::Bun,
            program: "bun".to_owned(),
        }
        .lsp();
        assert_eq!(
            commands(
                "typescript",
                Target::NewProfile {
                    name: "docs",
                    root: "docs",
                },
                property,
                &value,
                None,
            )
            .commands,
            [
                "rift config set profiles.docs.root docs",
                "rift config set profiles.docs.languages.typescript.lsp.package_manager bun",
            ]
        );
        assert_eq!(
            commands(
                "rust",
                Target::Profile { name: "docs" },
                property,
                &value,
                Some("apps/api")
            )
            .commands,
            [
                "rift config set --path apps/api profiles.docs.languages.rust.lsp.package_manager bun"
            ]
        );
        assert_eq!(
            commands("rust", Target::Project, property, &value, None).commands,
            ["rift config set languages.rust.lsp.package_manager bun"]
        );
    }

    /// A name, value or folder outside the plain set prints no command, only the settings on
    /// one line each.
    #[test]
    fn test_hostile_words_print_settings_and_no_command() {
        let (property, value) = Selection::Embedded(EmbeddedEngine::Ty).lsp();
        for hostile in [
            "docs site",
            "a;b",
            "$(id)",
            "a'b",
            "a\"b",
            "a&b",
            "a|b",
            "a%b",
            "-a",
            "a\nb",
            "",
        ] {
            let target = Target::NewProfile {
                name: "project-1",
                root: hostile,
            };
            for (apply, folder) in [
                (commands("python", target, property, &value, None), None),
                (
                    commands("python", target, property, &value, Some(hostile)),
                    Some(hostile),
                ),
            ] {
                assert!(apply.commands.is_empty(), "{hostile:?}");
                assert_eq!(apply.settings.len(), 2, "{hostile:?}");
                assert!(
                    apply.settings.iter().all(|line| !line.contains('\n')),
                    "{hostile:?}"
                );
                assert_eq!(
                    apply.settings[1].contains("project folder"),
                    folder.is_some()
                );
            }
        }
    }

    #[test]
    fn test_install_command_prints_only_for_plain_folders() {
        let root = Path::new("/work/example-project");
        assert_eq!(
            install_command(LspPackageManager::Npm, root, "docs").as_deref(),
            Some(
                "npm install --ignore-scripts --prefix docs --save-dev typescript-language-server typescript"
            )
        );
        for hostile in ["docs site", "a;b", "$(id)", "a&b", "-a", "a\nb"] {
            assert_eq!(install_command(LspPackageManager::Npm, root, hostile), None);
            assert_eq!(install_command(LspPackageManager::Bun, root, hostile), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_local_executable_precedes_path_without_running_it()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let local = root.path().join("node_modules/.bin");
        std::fs::create_dir_all(&local)?;
        let executable = local.join("typescript-language-server");
        std::fs::write(&executable, "#!/bin/sh\nexit 91\n")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        let candidate = Candidate::for_language("typescript").expect("supported language");
        assert_eq!(
            candidate
                .installed(
                    root.path(),
                    Some(OsStr::new("/missing")),
                    &rift_protocol::dependencies::DependenciesConfiguration::default()
                )
                .map(|(_, program)| program)
                .as_deref(),
            Some("node_modules/.bin/typescript-language-server")
        );
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            candidate.installed(
                root.path(),
                Some(OsStr::new("/missing")),
                &rift_protocol::dependencies::DependenciesConfiguration::default()
            ),
            None
        );
        Ok(())
    }
}
