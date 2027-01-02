//! Loads and validates the workspace's `rift.toml` and the environment
//! variables that override it.
//!
//! The document's shape and the variables naming its keys are accepted by
//! [`rift_core::acceptance`]; this module owns the filesystem half, reading
//! the file and treating a missing one as no document, and the workspace's
//! own value bounds.

use std::path::{Path, PathBuf};

pub use rift_core::acceptance::CONFIGURATION_FILE_BYTES_MAX;
use rift_core::acceptance::{ConfigurationEnvironment, NamedMembers, accept_configuration_naming};
use rift_core::constants::WORKSPACE_CONFIGURATION_FILE;
use rift_error::{ErrorContext, RiftError, errors};
use rift_protocol::configuration::{ConfigurationViolation, WorkspaceConfiguration};

use crate::history_fill::release_matcher;

pub(crate) const CONFIGURATION_PARENTS_MAX: usize =
    rift_protocol::configuration::PROFILE_ROOT_DEPTH_MAX + 1;

/// Reads the repository root's `rift.toml` and the process's `RIFT_*` variables
/// into the selected project's configuration. A profile uses its root-file
/// settings. A missing file uses defaults and any variable overriding them.
///
/// # Errors
///
/// Returns [`RiftError`] when the file cannot be read, is larger
/// than configuration can be, or is not the documented shape; when a
/// variable naming a key is malformed or names no key; or when a value breaks
/// a documented bound.
pub fn load_configuration(root: &Path) -> Result<WorkspaceConfiguration, RiftError> {
    load(None, root, &mut ProjectConfigurations::from_process())
}

/// Reads the settings that identify a linked checkout's history stores and select
/// their commits. Old checkouts can still set options unrelated to history.
///
/// # Errors
/// Reports an unreadable document or invalid history and index settings.
pub fn load_history_configuration(root: &Path) -> Result<WorkspaceConfiguration, RiftError> {
    let file = WORKSPACE_CONFIGURATION_FILE;
    let environment = ConfigurationEnvironment::from_process();
    let Some(raw) = read_document(root, file)? else {
        return accept_workspace(file, None, &environment);
    };
    if raw.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
        return errors::core::configuration_oversized()
            .file(file)
            .bytes(raw.len() as u64)
            .bytes_max(CONFIGURATION_FILE_BYTES_MAX)
            .fail();
    }
    let mut document = raw.parse::<toml_edit::DocumentMut>().map_err(|error| {
        errors::core::configuration_malformed()
            .diagnostic(error.to_string())
            .remedy("correct the TOML syntax, then retry")
            .file(file)
            .location(file)
            .error()
    })?;
    document.as_table_mut().retain(|key, _| {
        matches!(
            key,
            "projects"
                | "profiles"
                | "source"
                | "documentation"
                | "languages"
                | "lsp"
                | "providers"
                | "search"
        )
    });
    for (name, keys) in [
        ("search", ["text", "lexical"]),
        ("providers", ["syntax", "history"]),
    ] {
        if let Some(table) = document
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            keep_settings(table, &keys);
        }
    }
    if let Some(profiles) = document
        .get_mut("profiles")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (_, profile) in profiles.iter_mut() {
            if let Some(table) = profile.as_table_like_mut() {
                keep_settings(table, &["root", "source", "languages", "lsp"]);
            }
        }
    }
    let configuration = accept_workspace(file, Some(&document.to_string()), &environment)?;
    let nested = nested_project_folders(root, &configuration);
    Ok(configuration
        .with_profile_exclusions()
        .with_folder_exclusions(&nested))
}

fn keep_settings(table: &mut dyn toml_edit::TableLike, keys: &[&str]) {
    let unused: Vec<_> = table
        .iter()
        .filter(|(key, _)| !keys.contains(key))
        .map(|(key, _)| key.to_owned())
        .collect();
    for key in unused {
        table.remove(&key);
    }
}

/// Checks the file itself before starting a server. A refused variable is
/// reported by the running server on the requests it affects.
///
/// # Errors
/// As [`load_configuration`], without environment overrides.
pub fn validate_configuration_file(root: &Path) -> Result<(), RiftError> {
    load(None, root, &mut ProjectConfigurations::default()).map(drop)
}

/// Where a workspace sees one project it loads: the workspace root, and the
/// project folder as the workspace writes it, such as `app` or `../other`.
#[derive(Clone, Copy, Debug)]
pub struct ProjectOrigin<'a> {
    /// The workspace root a refusal is shown relative to.
    pub workspace: &'a Path,
    /// The project folder as the workspace writes it.
    pub written: &'a str,
}

/// [`load_configuration`] of the project at `root`, loaded on behalf of the
/// workspace in `origin`: a refusal names the file it read relative to the
/// workspace when the file lies inside it, else below the project folder as
/// the workspace writes it.
///
/// # Errors
///
/// As [`load_configuration`].
pub fn load_configuration_within(
    origin: ProjectOrigin<'_>,
    root: &Path,
) -> Result<WorkspaceConfiguration, RiftError> {
    ProjectConfigurations::from_process().within(origin, root)
}

/// One pass over projects, with one environment. Sibling projects often
/// inherit the same document. Keep just its last accepted contents and the
/// defaults. Paths, profile membership and the document itself are read live.
#[derive(Default)]
pub(crate) struct ProjectConfigurations {
    environment: ConfigurationEnvironment,
    parent: Option<(String, Box<WorkspaceConfiguration>)>,
    defaults: Option<Box<WorkspaceConfiguration>>,
}

impl ProjectConfigurations {
    pub(crate) fn from_process() -> Self {
        Self {
            environment: ConfigurationEnvironment::from_process(),
            ..Self::default()
        }
    }

    pub(crate) fn within(
        &mut self,
        origin: ProjectOrigin<'_>,
        root: &Path,
    ) -> Result<WorkspaceConfiguration, RiftError> {
        load(Some(origin), root, self)
    }

    fn inherited(
        &mut self,
        file: &str,
        document: Option<&str>,
    ) -> Result<&WorkspaceConfiguration, RiftError> {
        let Some(raw) = document else {
            return Ok(match &mut self.defaults {
                Some(settings) => settings,
                empty => empty.insert(Box::new(accept_workspace(file, None, &self.environment)?)),
            });
        };
        if self
            .parent
            .as_ref()
            .is_some_and(|(previous, _)| previous != raw)
        {
            self.parent = None;
        }
        let (_, settings) = match &mut self.parent {
            Some(accepted) => accepted,
            empty => {
                let settings = accept_workspace(file, document, &self.environment)?;
                empty.insert((raw.to_owned(), Box::new(settings)))
            }
        };
        Ok(settings)
    }
}

/// Loads the project at `root`; a refusal names its file as `origin` sees it,
/// or relative to the file's own folder without one.
fn load(
    origin: Option<ProjectOrigin<'_>>,
    root: &Path,
    projects: &mut ProjectConfigurations,
) -> Result<WorkspaceConfiguration, RiftError> {
    let normalized = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root = normalized.as_path();
    let file = configuration_file(root);
    let configuration_root = file.parent().unwrap_or(root);
    let named = origin.map_or_else(
        || WORKSPACE_CONFIGURATION_FILE.to_owned(),
        |origin| configuration_file_name(origin, root, &file),
    );
    let document = read_document(configuration_root, &named)?;
    let located = |error: RiftError| {
        if error.slug() != errors::core::configuration_malformed::SLUG {
            return error;
        }
        let error = error.with(ErrorContext::with_flags(
            "path",
            file.display().to_string(),
            false,
            false,
        ));
        if let Some(raw) = &document
            && let Some(revision) = committed_configuration(configuration_root, raw)
        {
            return error.with(ErrorContext::with_flags("revision", revision, false, false));
        }
        error
    };
    if configuration_root == root {
        return accept_root(root, &named, document.as_deref(), &projects.environment)
            .map_err(located);
    }
    let configuration = projects
        .inherited(&named, document.as_deref())
        .map_err(located)?;
    let selected =
        std::fs::canonicalize(root).map_err(|error| profile_invalid("", &error.to_string()))?;
    let profiles = profile_roots(configuration_root, configuration)?;
    profiles
        .into_iter()
        .find(|(_, path)| *path == selected)
        .and_then(|(name, _)| configuration.for_profile(&name))
        .map_or_else(|| projects.inherited(&named, None).cloned(), Ok)
}

/// A working copy edit must never be attributed to the commit it replaced.
fn committed_configuration(root: &Path, raw: &str) -> Option<String> {
    let repository = rift_history::Repository::open(root).ok()?;
    let head = repository.resolve("HEAD").ok()?;
    let file = repository
        .tree_file(&head, WORKSPACE_CONFIGURATION_FILE)
        .ok()??;
    let bytes = repository.blob_bytes(&file, raw.len()).ok()?;
    (bytes == raw.as_bytes()).then(|| head.commit_id())
}

/// Accepts `document` as the `rift.toml` of the project at `root` with every check
/// [`load_configuration`] and the index's language policy apply to that file, without
/// `RIFT_*` overrides, so a writer refuses a document the next load or index would refuse.
/// A refusal names the document as `file`.
///
/// # Errors
///
/// Returns [`RiftError`] for an undocumented shape, an unshipped language without an include
/// list, an unavailable, escaping, or overlapping profile root, or a value outside a
/// documented bound.
pub fn accept_root_document(root: &Path, file: &str, document: &str) -> Result<(), RiftError> {
    let normalized = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let configuration = accept_root(
        &normalized,
        file,
        Some(document),
        &ConfigurationEnvironment::default(),
    )?;
    rift_index::WorkspaceLanguagePolicy::build(
        &normalized,
        &rift_core::LanguageFileSelections::from(&configuration),
        &rift_core::TextFileInclusion::from(&configuration),
    )
    .map(drop)
}

/// [`load_configuration`] of the project at `root` as if its `rift.toml` held `document`,
/// with the process's `RIFT_*` overrides: the configuration the next load reads once the file
/// holds `document`. A refusal names the document as `rift.toml`.
///
/// # Errors
///
/// As [`load_configuration`], without the failure to read the file.
pub fn load_configuration_document(
    root: &Path,
    document: &str,
) -> Result<WorkspaceConfiguration, RiftError> {
    let normalized = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    accept_root(
        &normalized,
        WORKSPACE_CONFIGURATION_FILE,
        Some(document),
        &ConfigurationEnvironment::from_process(),
    )
}

/// The root project's configuration: shape, profile roots, exclusions, and bounds.
fn accept_root(
    root: &Path,
    file: &str,
    document: Option<&str>,
    environment: &ConfigurationEnvironment,
) -> Result<WorkspaceConfiguration, RiftError> {
    let configuration = accept_workspace(file, document, environment)?;
    validate_profile_roots(root, &configuration)?;
    let nested = nested_project_folders(root, &configuration);
    let configuration = configuration
        .with_profile_exclusions()
        .with_folder_exclusions(&nested);
    configuration
        .validate()
        .map_err(|violation| rift_core::configuration_violation_error(&violation))?;
    Ok(configuration)
}

/// Returns the repository root configuration file for one selected project.
/// At most 64 parent folders are inspected. Without Git metadata, the nearest
/// configuration file defines the root; an absent file uses the project defaults.
#[must_use]
pub fn configuration_file(root: &Path) -> PathBuf {
    let normalized = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root = normalized.as_path();
    let mut configuration = None;
    for candidate in root.ancestors().take(CONFIGURATION_PARENTS_MAX) {
        let path = candidate.join(WORKSPACE_CONFIGURATION_FILE);
        if candidate.join(".git").exists() {
            return path;
        }
        if configuration.is_none() && path.exists() {
            configuration = Some(path);
        }
    }
    configuration.unwrap_or_else(|| root.join(WORKSPACE_CONFIGURATION_FILE))
}

/// Resolves profiles to distinct folders below the root. Canonical paths cannot overlap.
///
/// # Errors
/// Returns a configuration refusal for an unavailable, escaping, or overlapping folder.
pub fn profile_roots(
    root: &Path,
    configuration: &WorkspaceConfiguration,
) -> Result<std::collections::BTreeMap<String, PathBuf>, RiftError> {
    if configuration.profiles.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }
    let primary =
        std::fs::canonicalize(root).map_err(|error| profile_invalid("", &error.to_string()))?;
    let mut roots = std::collections::BTreeMap::<String, PathBuf>::new();
    for (name, profile) in &configuration.profiles {
        let path = std::fs::canonicalize(primary.join(&profile.root))
            .map_err(|error| profile_invalid(name, &error.to_string()))?;
        if path == primary || !path.starts_with(&primary) || !path.is_dir() {
            return Err(profile_invalid(
                name,
                "profile root must name a folder below this project",
            ));
        }
        if path != primary.join(&profile.root) {
            return Err(profile_invalid(
                name,
                "profile root must use its canonical folder path",
            ));
        }
        if path
            .ancestors()
            .take(CONFIGURATION_PARENTS_MAX)
            .take_while(|folder| *folder != primary)
            .any(|folder| folder.join(".git").exists())
        {
            return Err(profile_invalid(
                name,
                "profile root crosses a repository boundary; register the project under [projects]",
            ));
        }
        if roots
            .values()
            .any(|other| other.starts_with(&path) || path.starts_with(other))
        {
            return Err(profile_invalid(
                name,
                "profile roots overlap; select separate project folders",
            ));
        }
        roots.insert(name.clone(), path);
    }
    Ok(roots)
}

/// Folders of saved `[projects]` registrations that lie below the primary root.
///
/// The primary project leaves these folders to their registrations, so each source
/// file is served once. A registration whose path does not resolve holds no folder
/// below the root; the proxy refuses it when it registers the connection.
fn nested_project_folders(root: &Path, configuration: &WorkspaceConfiguration) -> Vec<String> {
    let checkout = std::cell::OnceCell::new();
    configuration
        .projects
        .values()
        .filter_map(|saved| {
            let canonical = crate::recommendations::registered_project_root(root, saved).ok()?;
            let canonical = if canonical.starts_with(root) {
                canonical
            } else {
                // An absolute registration in another checkout of this repository names
                // the same project folder in the checkout being served.
                let checkout = checkout.get_or_init(|| rift_history::Repository::open(root).ok());
                let checkout = checkout.as_ref()?;
                let registered = rift_history::Repository::open(&canonical).ok()?;
                if registered.common_directory() != checkout.common_directory() {
                    return None;
                }
                let relative = canonical.strip_prefix(registered.worktree_root()).ok()?;
                std::fs::canonicalize(checkout.worktree_root().join(relative)).ok()?
            };
            let relative = canonical.strip_prefix(root).ok()?;
            let folder = relative
                .components()
                .map(|component| component.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()?
                .join("/");
            (!folder.is_empty()).then_some(folder)
        })
        .collect()
}

fn validate_profile_roots(
    root: &Path,
    configuration: &WorkspaceConfiguration,
) -> Result<(), RiftError> {
    profile_roots(root, configuration).map(|_| ())
}

fn profile_invalid(name: &str, detail: &str) -> RiftError {
    errors::core::configuration_invalid()
        .field("profiles")
        .name(name)
        .detail(detail)
        .error()
}

/// How `origin` sees the `file` of the project at `root`: relative to the
/// workspace when inside it, below the project folder as written when inside
/// the project, else with the home folder shown as `~`.
fn configuration_file_name(origin: ProjectOrigin<'_>, root: &Path, file: &Path) -> String {
    let workspace =
        std::fs::canonicalize(origin.workspace).unwrap_or_else(|_| origin.workspace.to_path_buf());
    if let Ok(relative) = file.strip_prefix(&workspace) {
        return slashed(relative);
    }
    if let Ok(relative) = file.strip_prefix(root) {
        return format!(
            "{}/{}",
            origin.written.trim_end_matches(['/', '\\']),
            slashed(relative)
        );
    }
    home_relative(file)
}

/// `path` with the home folder shown as `~`, so a message holds no home path.
#[must_use]
pub fn home_relative(path: &Path) -> String {
    std::env::home_dir()
        .and_then(|home| path.strip_prefix(home).ok().map(slashed))
        .map_or_else(
            || path.display().to_string(),
            |relative| format!("~/{relative}"),
        )
}

fn slashed(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Open a configuration document for reading or stat capture. Keep following
/// configuration symlinks, but never wait for a writer if the target is a pipe.
///
/// # Errors
/// Returns the open or metadata error, or refuses a non-regular file.
pub fn open_configuration_file(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok((file, metadata))
}

/// The file's text, or `None` when the workspace has no `rift.toml`; `named`
/// is how a refusal names the file.
fn read_document(root: &Path, named: &str) -> Result<Option<String>, RiftError> {
    let path = root.join(WORKSPACE_CONFIGURATION_FILE);
    match open_configuration_file(&path).and_then(|(file, _)| std::io::read_to_string(file)) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) if path.is_dir() => errors::core::configuration_is_directory()
            .file(named)
            .path(&path)
            .detail("directory")
            .fail(),
        Err(error) => errors::core::configuration_unreadable()
            .file(named)
            .path(&path)
            .io(&error)
            .source(error)
            .fail(),
    }
}

#[cfg(test)]
thread_local! {
    /// Workspace configurations this thread checked, including the defaults.
    pub(crate) static ACCEPTANCES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Accepts one workspace configuration: the document and variables, then
/// every value bound, the history release patterns, and the log capture
/// filter. A refusal of a bound names the variables that overrode a key, since
/// the broken value may be theirs.
///
/// The protocol model checks a release pattern's form alone; whether it
/// compiles is decided here, through the compile a `selective` fill runs, so
/// a pattern no fill could use refuses the file rather than leaving the
/// history store unfilled.
fn accept_workspace(
    file: &str,
    document: Option<&str>,
    environment: &ConfigurationEnvironment,
) -> Result<WorkspaceConfiguration, RiftError> {
    #[cfg(test)]
    ACCEPTANCES.set(ACCEPTANCES.get() + 1);
    let shipped: Vec<String> = rift_syntax::definitions()
        .iter()
        .map(|definition| definition.shipped().language().identity_segment())
        .collect();
    let languages: Vec<&str> = shipped.iter().map(String::as_str).collect();
    let members = [
        NamedMembers::Listed {
            table: "languages",
            names: &languages,
        },
        NamedMembers::Document {
            table: "lsp",
            section: "timeouts",
        },
    ];
    let (configuration, variables) = accept_configuration_naming::<WorkspaceConfiguration>(
        file,
        document,
        environment,
        &members,
    )?
    .into_parts();
    if let Err(violation) = configuration.validate() {
        let mut error = rift_core::configuration_violation_error(&violation)
            .with(ErrorContext::new("file", file));
        if !variables.is_empty() {
            error = error.with(ErrorContext::new("variables", variables.join(", ")));
        }
        return error.fail();
    }
    let releases = &configuration.providers.history.releases;
    if let Some((pattern, error)) = releases
        .iter()
        .find_map(|pattern| release_matcher(pattern).err().map(|error| (pattern, error)))
    {
        let violation = ConfigurationViolation::HistoryReleasePatternInvalid {
            pattern: pattern.clone(),
            detail: error.to_string(),
        };
        let mut error = rift_core::configuration_violation_error(&violation)
            .with(ErrorContext::new("file", file));
        if !variables.is_empty() {
            error = error.with(ErrorContext::new("variables", variables.join(", ")));
        }
        return error.fail();
    }
    if let Err(error) = rift_tracing::validate_log_filter(&configuration.logs.capture) {
        let violation = ConfigurationViolation::LogCaptureInvalid {
            capture: configuration.logs.capture.clone(),
            detail: error.to_string(),
        };
        let mut error = rift_core::configuration_violation_error(&violation)
            .with(ErrorContext::new("file", file));
        if !variables.is_empty() {
            error = error.with(ErrorContext::new("variables", variables.join(", ")));
        }
        return error.fail();
    }
    Ok(configuration)
}

/// Resolves local Source project, worktree and profile selectors under an accepted root.
/// A linked worktree retains the selected project's repository-relative root.
///
/// # Errors
/// Refuses unknown projects or profiles, unregistered Git worktrees and invalid configuration.
pub fn local_source_root(
    root: &Path,
    selector: &rift_protocol::change::LocalState,
) -> Result<(PathBuf, WorkspaceConfiguration), RiftError> {
    captured_source_root(root, selector, &|_| None)
}

/// As [`local_source_root`], with the configuration `captured` holds for a checkout. The file of
/// a checkout is read where it holds none.
pub(crate) fn captured_source_root(
    root: &Path,
    selector: &rift_protocol::change::LocalState,
    captured: &dyn Fn(&Path) -> Option<WorkspaceConfiguration>,
) -> Result<(PathBuf, WorkspaceConfiguration), RiftError> {
    let configured =
        |root: &Path| captured(root).map_or_else(|| crate::load_configuration(root), Ok);
    let unavailable = |path: &str| {
        errors::server::read_source_unavailable()
            .path(rift_core::excerpt(path))
            .error()
    };
    let mut selected = root.to_path_buf();
    let primary = configured(root)?;
    if let Some(project) = selector
        .project
        .as_deref()
        .filter(|project| *project != "local")
    {
        let path = primary
            .projects
            .get(project)
            .ok_or_else(|| unavailable(project))?;
        selected = root.join(path);
    }
    if let Some(worktree) = selector
        .worktree
        .as_deref()
        .filter(|worktree| *worktree != "local")
    {
        selected = selected
            .canonicalize()
            .map_err(|_| unavailable(&selected.to_string_lossy()))?;
        if !rift_history::Repository::may_resolve(&selected, Path::new(worktree)) {
            return Err(unavailable(worktree));
        }
        let worktree = Path::new(worktree)
            .canonicalize()
            .map_err(|_| unavailable(worktree))?;
        selected = if worktree == selected {
            worktree
        } else {
            let repository = rift_history::Repository::open(&selected)?;
            if !repository.worktree_roots()?.contains(&worktree) {
                return Err(unavailable(&worktree.to_string_lossy()));
            }
            let relative = repository
                .root()
                .strip_prefix(repository.worktree_root())
                .map_err(|_| unavailable(&worktree.to_string_lossy()))?;
            worktree.join(relative)
        };
    }
    let mut configuration = configured(&selected)?;
    if let Some(profile) = &selector.profile {
        selected = crate::profile_roots(&selected, &configuration)?
            .remove(profile)
            .ok_or_else(|| unavailable(profile))?;
        configuration = configuration
            .for_profile(profile)
            .ok_or_else(|| unavailable(profile))?;
    }
    let selected = selected
        .canonicalize()
        .map_err(|_| unavailable(&selected.to_string_lossy()))?;
    Ok((selected, configuration))
}

#[cfg(test)]
mod tests {
    /// Accepts one document with no variable overriding it.
    fn accept(raw: &str) -> Result<WorkspaceConfiguration, RiftError> {
        accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some(raw),
            &ConfigurationEnvironment::default(),
        )
    }

    #[test]
    fn a_second_timeout_section_is_an_unknown_key_of_the_declared_process() {
        let variable = "RIFT_LSP_SHARED_TIMEOUTS_UNKNOWN_TIMEOUTS_START";
        let result = accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some("[lsp.shared]\ncommand = ['engine']"),
            &ConfigurationEnvironment::from_variables([(variable, "12s")]),
        );
        let error = result.expect_err("the setting belongs to shared");
        assert_eq!(
            error.slug(),
            errors::core::configuration_variable_unknown::SLUG
        );
        assert!(error.to_string().contains(variable), "{error}");
    }

    #[test]
    fn process_variables_belong_to_projects_that_define_the_process() {
        let apply = |raw, variable| {
            accept_workspace(
                WORKSPACE_CONFIGURATION_FILE,
                Some(raw),
                &ConfigurationEnvironment::from_variables([(variable, "12s")]),
            )
        };
        let variable = "RIFT_LSP_SHARED_TIMEOUTS_START";
        let other = "[lsp.other]\ncommand = ['engine']";
        assert!(apply(other, variable).is_ok());
        let owner = "[lsp.shared]\ncommand = ['engine']";
        assert!(apply(owner, "RIFT_LSP_SHARED_TIMEOUTS_UNKNOWN").is_err());
        assert!(apply(owner, "RIFT_LSP_SHARED_ENGINE_TIMEOUTS_START").is_ok());
        assert_eq!(
            apply(owner, variable).expect("named").lsp["shared"]
                .timeouts
                .start
                .milliseconds(),
            12_000
        );
    }

    #[test]
    fn timeout_refusals_name_the_whole_process_setting() {
        for path in ["languages.python.lsp", "lsp.shared"] {
            for op in ["start", "request"] {
                let key = format!("{path}.timeouts.{op}");
                let error = accept(&format!(
                    "[{path}]\ncommand = ['engine']\ntimeouts.{op} = '1ms'"
                ))
                .expect_err("short");
                assert!(
                    error
                        .context()
                        .any(|(name, value)| name == "field" && value == key),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn lsp_timeout_variables_override_named_and_inline_processes()
    -> Result<(), Box<dyn std::error::Error>> {
        let settings = accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some(
                r#"
                [lsp.shared_engine]
                command = ["engine"]
                timeouts.start = "10s"
                [languages.python.lsp]
                embedded = "ty"
                timeouts.request = "11s"
            "#,
            ),
            &ConfigurationEnvironment::from_variables([
                ("RIFT_LSP_SHARED_ENGINE_TIMEOUTS_START", "12s"),
                ("RIFT_LSP_SHARED_ENGINE_TIMEOUTS_REQUEST", "13s"),
                ("RIFT_LANGUAGES_PYTHON_LSP_TIMEOUTS_START", "14s"),
                ("RIFT_LANGUAGES_PYTHON_LSP_TIMEOUTS_REQUEST", "15s"),
            ]),
        )?;
        let document = serde_json::to_value(settings)?;
        assert_eq!(
            document["lsp"]["shared_engine"]["timeouts"],
            serde_json::json!({"start":"12s", "request":"13s"})
        );
        assert_eq!(
            document["languages"]["python"]["lsp"]["timeouts"],
            serde_json::json!({"start":"14s", "request":"15s"})
        );
        Ok(())
    }

    #[test]
    fn misplaced_timeout_keys_are_unknown() {
        for (table, key) in [
            ("server", "readiness_timeout"),
            ("server", "version_control_timeout"),
            ("server", "idle_timeout"),
            ("global", "connect_timeout"),
            ("global", "request_timeout"),
            ("dependencies", "command_timeout"),
            ("execution", "max_timeout"),
            ("search", "busy_timeout"),
            ("lsp.ty", "startup_timeout"),
            ("lsp.ty", "request_timeout"),
            ("languages.python.lsp", "startup_timeout"),
            ("languages.python.lsp", "request_timeout"),
        ] {
            let engine = if table.contains("lsp") {
                "embedded = 'ty'\n"
            } else {
                ""
            };
            let raw = format!("[{table}]\n{engine}{key} = '5s'\n");
            let error = accept(&raw).expect_err(&raw);
            assert_eq!(
                error.slug(),
                errors::core::configuration_malformed::SLUG,
                "{raw}"
            );
            assert!(
                error.to_string().contains(&format!("key {table}.{key}")),
                "{error}"
            );
            assert_eq!(
                std::error::Error::source(&error)
                    .expect("key refusal")
                    .to_string(),
                "not a documented key",
                "{raw}"
            );
        }
    }

    #[test]
    fn registry_defaults_follow_environment_and_profile() -> Result<(), Box<dyn std::error::Error>>
    {
        let configuration = accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some(
                r#"
                [global.registries]
                cargo = "cargo.example/team"
                [profiles.docs]
                root = "docs"
                [profiles.docs.registries]
                npm = "npm.example/docs"
            "#,
            ),
            &ConfigurationEnvironment::from_variables([
                ("RIFT_GLOBAL_REGISTRIES_CARGO", "cargo.example/env"),
                ("RIFT_GLOBAL_REGISTRIES_NPM", "npm.example/env"),
            ]),
        )?;
        let endpoint = |settings: &WorkspaceConfiguration, manager| {
            settings
                .global
                .registries
                .for_manager(manager)
                .map(|registry| registry.to_string())
        };
        let docs = configuration.for_profile("docs").ok_or("missing docs")?;
        assert_eq!(
            endpoint(&configuration, "npm").as_deref(),
            Some("npm.example/env")
        );
        assert_eq!(endpoint(&docs, "npm").as_deref(), Some("npm.example/docs"));
        assert_eq!(
            endpoint(&docs, "cargo").as_deref(),
            Some("cargo.example/env")
        );
        assert_eq!(endpoint(&docs, "pypi").as_deref(), Some("pypi.org"));
        assert!(
            accept_workspace(
                WORKSPACE_CONFIGURATION_FILE,
                None,
                &ConfigurationEnvironment::from_variables([(
                    "RIFT_GLOBAL_REGISTRIES_NPM",
                    "https://npm.example"
                ),])
            )
            .is_err()
        );
        Ok(())
    }

    /// The repository's own `rift.toml`, exercised so the committed file accepts cleanly
    /// under the exact model this module validates against.
    #[test]
    fn test_repository_rift_toml_accepts_cleanly() {
        let raw = include_str!("../../../rift.toml");
        let configuration = accept(raw).expect("the repository's rift.toml must accept cleanly");
        assert!(configuration.source.include.is_empty());
        let excluded: Vec<&str> = configuration
            .source
            .exclude
            .iter()
            .map(|pattern| pattern.0.as_str())
            .collect();
        assert_eq!(
            excluded,
            [
                ".claude/**",
                ".agents/**",
                ".codex/**",
                "docs/public/**",
                "plugins/claude/skills/**",
                "dev/**",
                "docs/**"
            ]
        );
        assert!(configuration.source.respect_gitignore);
    }

    /// Every `rift.toml` the repository keeps, by its path from the repository root.
    const REPOSITORY_CONFIGURATIONS: [(&str, &str); 2] = [
        (
            "crates/rift-mcp/tests/fixtures/docs-example/rift.toml",
            include_str!("../../rift-mcp/tests/fixtures/docs-example/rift.toml"),
        ),
        ("rift.toml", include_str!("../../../rift.toml")),
    ];

    /// A server started in any directory of this repository that holds a `rift.toml` reads
    /// it under the model this module validates against, so each one accepts cleanly.
    #[test]
    fn test_every_repository_rift_toml_accepts_cleanly() {
        for (path, raw) in REPOSITORY_CONFIGURATIONS {
            if let Err(error) = accept(raw) {
                panic!("{path} must accept cleanly: {error}");
            }
        }
    }

    /// [`REPOSITORY_CONFIGURATIONS`] names every `rift.toml` below the repository root that
    /// `.gitignore` keeps, so a file added anywhere in the tree joins the acceptance check.
    #[test]
    fn test_the_repository_configurations_name_every_rift_toml_in_the_tree() {
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("cargo sets CARGO_MANIFEST_DIR for every test it runs");
        let root = std::path::Path::new(&manifest).join("../..");
        let mut walk = ignore::WalkBuilder::new(&root);
        walk.standard_filters(false)
            .git_ignore(true)
            .require_git(false)
            .follow_links(false)
            .filter_entry(|entry| entry.file_name() != ".git");
        let mut found: Vec<String> = walk
            .build()
            .map(|entry| entry.expect("the repository tree must be readable"))
            .filter(|entry| entry.file_name() == WORKSPACE_CONFIGURATION_FILE)
            .map(|entry| {
                let relative = entry
                    .path()
                    .strip_prefix(&root)
                    .expect("the walk stays below its root");
                relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect();
        found.sort();
        let listed: Vec<&str> = REPOSITORY_CONFIGURATIONS
            .iter()
            .map(|(path, _)| *path)
            .collect();
        assert_eq!(
            found, listed,
            "every rift.toml in the tree must be listed in REPOSITORY_CONFIGURATIONS"
        );
    }

    #[test]
    fn test_documented_example_file_is_accepted() {
        let directory = tempfile::tempdir().expect("tempdir");
        let contents = r#"
[execution]
max_code = "16kb"
timeouts.run = "30s"
max_output = "8kb"
max_concurrent = 2

[providers.history]
enabled = true

[search.ranking]
identifier_weight = 0.3
lexical_weight = 0.6

"#;
        std::fs::write(directory.path().join("rift.toml"), contents).expect("configuration");
        let configuration =
            load_configuration(directory.path()).expect("the documented example must be accepted");
        assert_eq!(
            configuration.execution.max_code,
            ByteSize::from_bytes(16 << 10)
        );
        let ranking = &configuration.search.ranking;
        assert!((ranking.identifier_weight - 0.3).abs() < f64::EPSILON);
        assert!((ranking.lexical_weight - 0.6).abs() < f64::EPSILON);
    }

    use super::*;
    use rift_protocol::configuration::{ByteSize, WorkspaceConfiguration};

    #[test]
    fn test_missing_file_is_the_default_configuration() {
        let directory = tempfile::tempdir().expect("tempdir");
        let configuration =
            load_configuration(directory.path()).expect("a missing file must accept defaults");
        assert_eq!(configuration, WorkspaceConfiguration::default());
    }

    #[test]
    fn test_unknown_key_is_refused_as_malformed() {
        let error = accept("[execution]\nmax_codes = \"16kb\"\n")
            .expect_err("an unknown key must refuse the file");
        assert_eq!(error.slug(), errors::core::configuration_malformed::SLUG);
        let message = error.to_string();
        assert!(
            message.contains("key execution") && message.contains("location rift.toml:2:1"),
            "the refusal names the table and the line the unknown key stands on: {message}"
        );
        assert!(
            message.contains("accepted max_code, max_concurrent, max_output, timeouts"),
            "the refusal names the keys that table accepts: {message}"
        );
        assert!(
            message.contains(r#"example {"max_code":"16kb""#),
            "the refusal shows a value that table takes: {message}"
        );
        assert!(
            !message.contains("unknown field") && !message.contains("expected one of"),
            "a refusal never speaks serde's grammar: {message}"
        );
    }

    #[test]
    fn test_toml_syntax_error_is_refused_as_malformed() {
        let error = accept("[execution\n").expect_err("a syntax error must refuse the file");
        assert_eq!(error.slug(), errors::core::configuration_malformed::SLUG);
        let message = error.to_string();
        assert!(
            message.contains("location rift.toml:1:"),
            "a syntax error names where the parser stopped: {message}"
        );
    }

    /// A value of the wrong shape is refused by its own key, with a value
    /// that key takes. The refusal never names a Rust type: `u64` and
    /// `Duration` are names only this repository holds.
    #[test]
    fn test_a_value_of_the_wrong_shape_names_its_key_and_a_value_it_takes() {
        let error = accept("[server]\nlimits.cpu = \"four\"\n")
            .expect_err("a value of the wrong shape must refuse the file");
        let message = error.to_string();
        assert!(
            message.contains("key server.limits.cpu"),
            "the refusal names the key: {message}"
        );
        assert!(
            message.contains("location rift.toml:2:"),
            "the refusal names where the parser stopped: {message}"
        );
        assert!(
            message.contains("example "),
            "the refusal shows a value the key takes: {message}"
        );
        assert!(
            !message.contains("invalid type") && !message.contains("u64"),
            "a refusal never speaks serde's grammar or names a Rust type: {message}"
        );
    }

    #[test]
    fn test_oversized_file_is_refused_before_parsing() {
        let oversized = "# padding\n".repeat(1 << 15);
        assert!(oversized.len() as u64 > CONFIGURATION_FILE_BYTES_MAX);
        let error = accept(&oversized).expect_err("an oversized file must be refused");
        assert_eq!(error.slug(), errors::core::configuration_oversized::SLUG);
        let message = error.to_string();
        assert!(
            message.contains("bytes") && message.contains("bytes_max 262144"),
            "the refusal must name the size and the accepted maximum: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_unreadable_file_is_a_storage_failure() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join(WORKSPACE_CONFIGURATION_FILE);
        fs::write(&path, "[server]\n").expect("test configuration must be writable");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))
            .expect("fixture permissions set");
        let error = load_configuration(directory.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .expect("fixture permissions restore");
        let error = error.expect_err("a file this process cannot read must fail to read");
        assert_eq!(error.slug(), errors::core::configuration_unreadable::SLUG);
        assert!(std::error::Error::source(&error).is_some());
        let message = error.to_string();
        assert!(
            message.contains("path ") && message.contains("io "),
            "the refusal must carry the path and the I/O account: {message}"
        );
    }

    #[test]
    fn test_directory_in_place_of_the_file_is_configuration_invalid() {
        let directory = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(directory.path().join(WORKSPACE_CONFIGURATION_FILE))
            .expect("a directory can shadow the configuration file");
        let error = load_configuration(directory.path())
            .expect_err("a directory in the file's place must be refused, not retried");
        assert_eq!(error.slug(), errors::core::configuration_is_directory::SLUG);
        let message = error.to_string();
        let expected_path = directory
            .path()
            .canonicalize()
            .expect("fixture root must resolve")
            .join(WORKSPACE_CONFIGURATION_FILE)
            .display()
            .to_string();
        let actual_path = error
            .context()
            .find_map(|(key, value)| (key == "path").then_some(value))
            .expect("directory refusal carries its path");
        assert_eq!(
            actual_path, expected_path,
            "the refusal must name the resolved configuration path"
        );
        assert!(
            message.contains("directory"),
            "the refusal must say the path is a directory: {message}"
        );
    }

    #[test]
    fn test_invalid_log_capture_filter_is_refused() {
        let error = accept("[logs]\ncapture = \"[\"\n")
            .expect_err("an invalid tracing filter must refuse the file");
        assert_eq!(
            error.slug(),
            errors::core::configuration_log_capture_invalid::SLUG
        );
        let context: Vec<_> = error.context().collect();
        assert!(context.contains(&("capture", "[".to_owned())));
        assert!(
            context
                .iter()
                .any(|(key, value)| *key == "detail" && !value.is_empty())
        );
    }

    #[test]
    fn test_a_release_pattern_that_does_not_compile_is_refused() {
        let document = concat!(
            "[providers.history]\n",
            "strategy = \"selective\"\n",
            "releases = [\"v*\", \"v[1\"]\n",
        );
        let error = accept(document).expect_err("an unclosed class compiles into no matcher");
        assert_eq!(
            error.slug(),
            errors::core::configuration_history_release_pattern_invalid::SLUG
        );
        let context: Vec<_> = error.context().collect();
        assert!(context.contains(&("pattern", "v[1".to_owned())));
        assert!(context.iter().any(|(key, value)| {
            *key == "detail" && value.contains("unclosed character class")
        }));
        let rendered = error.to_string();
        assert!(
            rendered.contains("providers.history.releases"),
            "{rendered}"
        );
        assert!(
            rendered.contains("unclosed character class"),
            "the refusal carries the glob parser's account: {rendered}"
        );
        let alternation = concat!(
            "[providers.history]\n",
            "strategy = \"selective\"\n",
            "releases = [\"v{1,2}.*\"]\n",
        );
        assert!(accept(alternation).is_ok(), "an alternation compiles");
    }

    #[test]
    fn test_a_bound_broken_by_a_variable_names_the_variable() {
        let environment = ConfigurationEnvironment::from_variables([(
            "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS",
            "0",
        )]);
        let error = accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some("[providers.history]\nenabled = true\n"),
            &environment,
        )
        .expect_err("zero syntax elements breaks the documented bound");
        assert_eq!(
            error.slug(),
            errors::core::configuration_limit_out_of_range::SLUG
        );
        assert!(error.context().any(|(key, value)| {
            key == "variables" && value == "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS"
        }));
    }

    #[test]
    fn test_a_variable_prevails_over_the_file() {
        let environment = ConfigurationEnvironment::from_variables([(
            "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS",
            "5000000",
        )]);
        let configuration = accept_workspace(
            WORKSPACE_CONFIGURATION_FILE,
            Some("[providers.syntax]\nmax_syntax_elements = 1000\n"),
            &environment,
        )
        .expect("the variable's value is in bounds");
        assert_eq!(
            configuration.providers.syntax.max_syntax_elements,
            5_000_000
        );
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn profiles_refuse_nested_repository_boundaries() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("docs/.git"))?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[profiles.docs]\nroot = 'docs'\n",
        )?;
        let error =
            load_configuration(root.path()).expect_err("nested repository must use projects");
        assert!(error.to_string().contains("repository boundary"), "{error}");
        Ok(())
    }

    #[test]
    fn deepest_accepted_profile_loads_its_root_file() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let relative =
            std::iter::repeat_n("d", rift_protocol::configuration::PROFILE_ROOT_DEPTH_MAX)
                .collect::<Vec<_>>()
                .join("/");
        std::fs::create_dir_all(root.path().join(&relative))?;
        std::fs::write(
            root.path().join("rift.toml"),
            format!("[telemetry]\ndisabled = true\n[profiles.docs]\nroot = '{relative}'\n"),
        )?;
        assert!(
            load_configuration(&root.path().join(&relative))?
                .telemetry
                .disabled
        );
        Ok(())
    }

    #[test]
    fn derived_profile_exclusions_refuse_source_pattern_overflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let patterns = (0..rift_protocol::source::SOURCE_PATTERNS_MAX)
            .map(|index| format!("'cache-{index}/**'"))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.path().join("rift.toml"),
            format!("[source]\nexclude = [{patterns}]\n[profiles.docs]\nroot = 'docs'\n"),
        )?;
        let error = load_configuration(root.path())
            .expect_err("derived exclusions must stay within source bounds");
        let context: std::collections::BTreeMap<_, _> = error.context().collect();
        assert_eq!(
            context.get("field").map(String::as_str),
            Some("source.exclude")
        );
        assert_eq!(context.get("value").map(String::as_str), Some("513"));
        Ok(())
    }

    #[test]
    fn primary_leaves_nested_project_folders_to_their_registrations()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("primary");
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::create_dir_all(root.join("vendor/app"))?;
        std::fs::create_dir_all(directory.path().join("outside"))?;
        let absolute = root.join("vendor/app").canonicalize()?;
        std::fs::write(
            root.join("rift.toml"),
            format!(
                "[projects]\nnested = 'vendor/app'\nsame = '{}'\noutside = '../outside'\nmissing = 'gone'\n",
                absolute.display()
            ),
        )?;
        let primary = load_configuration(&root)?;
        let excluded: Vec<&str> = primary
            .source
            .exclude
            .iter()
            .map(|pattern| pattern.0.as_str())
            .collect();
        assert_eq!(excluded, ["vendor/app/**"]);
        let nested = load_configuration(&root.join("vendor/app"))?;
        assert!(nested.source.exclude.is_empty());
        Ok(())
    }

    #[test]
    fn absolute_nested_registrations_leave_the_same_folder_out_in_each_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        std::fs::create_dir_all(main.join("packages/web"))?;
        std::fs::write(main.join("packages/web/lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&main);
        let web = main.join("packages/web").canonicalize()?;
        std::fs::write(
            main.join("rift.toml"),
            format!("[projects]\nweb = '{}'\n", web.display()),
        )?;
        rift_history::fixture::commit_all(&main, "register nested project");
        let linked = directory.path().join("linked");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("UTF-8 worktree path")?,
                "HEAD",
            ],
        );
        for root in [&main, &linked] {
            let configuration = load_configuration(root)?;
            let visibility = rift_core::SourceVisibility::from(&configuration.source);
            let index = rift_index::WorkspaceIndex::build(
                root,
                rift_index::WorkspaceIndexLimits::default(),
                &visibility,
                &rift_core::TextFileInclusion::default(),
            )?;
            // The primary contributes no copy of this file; its project contributes one.
            assert!(index.symbols("beacon")?.is_empty());
            let project = rift_index::WorkspaceIndex::build(
                &root.join("packages/web"),
                rift_index::WorkspaceIndexLimits::default(),
                &rift_core::SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )?;
            assert_eq!(project.symbols("beacon")?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn profiles_load_root_configuration_without_child_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join(".git"))?;
        std::fs::create_dir(root.path().join("docs"))?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[server]\nport = 39123\n[profiles.docs]\nroot = 'docs'\n[profiles.docs.languages.typescript]\nlsp.command = ['typescript-language-server', '--stdio']\n",
        )?;
        let primary = load_configuration(root.path())?;
        assert!(
            primary
                .source
                .exclude
                .iter()
                .any(|pattern| pattern.0 == "docs/**")
        );
        let profile = load_configuration(&root.path().join("docs"))?;
        assert!(profile.languages["typescript"].lsp.is_some());
        assert!(profile.source.exclude.is_empty());
        assert_eq!(profile.server.port, None);
        assert_eq!(profile.server.port_range, None);
        assert!(profile.profiles.is_empty());
        assert!(!root.path().join("docs/rift.toml").exists());
        assert_eq!(
            configuration_file(&root.path().join("docs")),
            root.path().canonicalize()?.join("rift.toml")
        );
        Ok(())
    }

    #[test]
    fn profile_configuration_changes_follow_root_file() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let path = root.path().join("rift.toml");
        for disabled in [true, false] {
            std::fs::write(
                &path,
                format!("[telemetry]\ndisabled = {disabled}\n[profiles.docs]\nroot = 'docs'\n"),
            )?;
            assert_eq!(
                load_configuration(&root.path().join("docs"))?
                    .telemetry
                    .disabled,
                disabled
            );
        }
        Ok(())
    }

    #[test]
    fn unrelated_child_folders_keep_defaults() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("docs/src"))?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[telemetry]\ndisabled = true\n[profiles.docs]\nroot = 'docs'\n",
        )?;
        assert_eq!(
            load_configuration(&root.path().join("docs/src"))?,
            WorkspaceConfiguration::default()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn profiles_refuse_symlink_escapes_and_alias_overlap() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        symlink(outside.path(), root.path().join("escape"))?;
        symlink(root.path().join("docs"), root.path().join("alias"))?;
        for text in [
            "[profiles.docs]\nroot = 'escape'\n",
            "[profiles.docs]\nroot = 'docs'\n[profiles.alias]\nroot = 'alias'\n",
        ] {
            std::fs::write(root.path().join("rift.toml"), text)?;
            assert!(load_configuration(root.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn profile_search_stops_at_repository_boundary() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("nested/.git"))?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[telemetry]\ndisabled = true\n",
        )?;
        assert_eq!(
            load_configuration(&root.path().join("nested"))?,
            WorkspaceConfiguration::default()
        );
        Ok(())
    }
}
