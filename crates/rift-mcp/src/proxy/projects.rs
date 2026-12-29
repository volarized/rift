//! Named project roots accepted once for one proxy connection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rift_error::{ErrorContext, RiftError, errors};
use rift_protocol::configuration::ProjectsConfiguration;
use rift_protocol::identity::PROFILE_SEPARATOR;

use crate::index_management::IndexScope;
#[cfg(test)]
mod tests;

/// One backend name's root and what it serves, recorded together when it is registered.
#[derive(Debug)]
pub(super) struct Registered {
    pub(super) root: PathBuf,
    pub(super) scope: IndexScope,
}

/// A registered project's profile as its backend name, project, profile name, and root.
type ProjectProfile = (String, Option<String>, String, PathBuf);

/// Canonical roots retained for one connection, keyed by backend name.
///
/// A registered project's own profiles are registered beside it; the projects they register
/// are not followed. A registered project whose configuration is refused
/// stays registered without profiles, and the refusal answers its profile scopes.
#[derive(Debug, Default)]
pub(super) struct Registrations {
    roots: BTreeMap<String, Registered>,
    /// Each registered project's folder as its registration writes it.
    written: BTreeMap<String, String>,
    saved: BTreeSet<String>,
    primary: Option<PathBuf>,
    refused: BTreeMap<String, RiftError>,
    /// The table accepted with each project's profiles when this client connected.
    servers: BTreeMap<String, rift_protocol::configuration::ServerConfiguration>,
}

impl Registrations {
    pub(super) fn accept(
        root: &Path,
        saved: &ProjectsConfiguration,
        cli: &[String],
        home: Option<&Path>,
    ) -> Result<Self, RiftError> {
        let merged = merged(saved, cli)?;
        let primary = canonical_primary(root)?;
        let mut roots = BTreeMap::new();
        let mut written = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut saved_names = BTreeSet::new();
        for (name, path) in merged.0 {
            let saved_path = saved.get(&name);
            let resolved = registration_root(root, &name, &path, home)?;
            if resolved == primary {
                return Err(invalid(&name, "registration names the primary root"));
            }
            if saved_path != Some(&path) {
                let replaced =
                    saved_path.and_then(|saved| resolve_path(root, &name, saved, home).ok());
                if let Some(detail) = served_twice(&primary, &resolved, replaced.as_deref()) {
                    return Err(invalid(&name, detail));
                }
            }
            if saved_path == Some(&path) {
                saved_names.insert(name.clone());
            }
            written.insert(name.clone(), path);
            let path = resolved;
            if let Some(first) = names.insert(path.clone(), name.clone()) {
                return Err(errors::core::configuration_invalid()
                    .field("projects")
                    .name(name)
                    .first(first)
                    .detail("registrations name the same canonical root")
                    .error());
            }
            let scope = IndexScope::Project(name.clone());
            roots.insert(name, Registered { root: path, scope });
        }
        Ok(Self {
            roots,
            written,
            saved: saved_names,
            primary: Some(primary),
            refused: BTreeMap::new(),
            servers: BTreeMap::new(),
        })
    }

    /// Registers the primary project's profiles and each registered project's own profiles.
    ///
    /// A registered project's profiles come from the configuration its own server accepts at
    /// its root, so each profile is served with that profile's root and settings. A registered
    /// project whose configuration is refused keeps its registration and serves no profile.
    ///
    /// # Errors
    /// Returns a configuration refusal for an invalid primary profile root, a profile that
    /// names an already registered root or the primary root, a primary profile overlapping
    /// a registered project or its profile.
    pub(super) fn with_profiles(
        mut self,
        root: &Path,
        configuration: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Result<Self, RiftError> {
        let primary_profiles = rift_server::profile_roots(root, configuration)?;
        let project_profiles = self.project_profiles(root);
        let project_paths: Vec<&PathBuf> = self
            .roots
            .values()
            .map(|registered| &registered.root)
            .chain(project_profiles.iter().map(|(_, _, _, path)| path))
            .collect();
        if let Some(name) = overlapping_profile(&primary_profiles, &project_paths) {
            return errors::core::configuration_invalid()
                .field("profiles")
                .name(name)
                .detail("profile overlaps a registered project; select separate project folders")
                .fail();
        }
        let profiles = primary_profiles
            .into_iter()
            .map(|(name, path)| (super::identity::profile_key(&name), None, name, path))
            .chain(project_profiles);
        for (key, project, name, path) in profiles {
            self.register_profile(key, project, name, path)?;
        }
        Ok(self)
    }

    /// Each registered project's own profiles as backend key, profile name, and root. A registered
    /// project whose configuration is refused contributes none and keeps its refusal.
    fn project_profiles(&mut self, root: &Path) -> Vec<ProjectProfile> {
        let mut profiles = Vec::new();
        for (
            project,
            Registered {
                root: project_root, ..
            },
        ) in &self.roots
        {
            if !project_root.is_dir() {
                continue;
            }
            let origin = rift_server::ProjectOrigin {
                workspace: root,
                written: self.written.get(project).map_or("", String::as_str),
            };
            let configuration = match rift_server::load_configuration_within(origin, project_root) {
                Ok(configuration) => configuration,
                Err(error) => {
                    self.refused.insert(project.clone(), error);
                    continue;
                }
            };
            let roots = match rift_server::profile_roots(project_root, &configuration) {
                Ok(roots) => roots,
                Err(error) => {
                    self.refused.insert(project.clone(), error);
                    continue;
                }
            };
            let server = crate::repository::repository_serving(project_root)
                .map_or(configuration.server, |serving| serving.server);
            self.servers.insert(project.clone(), server);
            for (name, path) in roots {
                profiles.push((
                    super::identity::project_profile_key(project, &name),
                    Some(project.clone()),
                    name,
                    path,
                ));
            }
        }
        profiles
    }

    fn register_profile(
        &mut self,
        key: String,
        project: Option<String>,
        name: String,
        path: PathBuf,
    ) -> Result<(), RiftError> {
        let detail = if self.primary.as_ref() == Some(&path) {
            "profile names the primary project root"
        } else if self.roots.values().any(|other| other.root == path) {
            "profile and registered project name the same canonical root"
        } else if let std::collections::btree_map::Entry::Vacant(entry) = self.roots.entry(key) {
            entry.insert(Registered {
                root: path,
                scope: IndexScope::Profile {
                    project,
                    profile: name,
                },
            });
            return Ok(());
        } else {
            "profile scope names an already registered project"
        };
        errors::core::configuration_invalid()
            .field("profiles")
            .name(name)
            .detail(detail)
            .fail()
    }

    /// A profile and its project share one server.
    pub(super) fn server(
        &self,
        name: &str,
    ) -> Option<&rift_protocol::configuration::ServerConfiguration> {
        self.servers.get(self.roots.get(name)?.scope.project()?)
    }

    pub(super) fn primary_root(&self) -> Option<&Path> {
        self.primary.as_deref()
    }

    pub(super) fn root(&self, name: &str) -> Option<&Path> {
        self.roots
            .get(name)
            .map(|registered| registered.root.as_path())
    }

    /// How this workspace names the registered project of `name`, including its profiles;
    /// `None` for a profile of the primary project.
    pub(super) fn naming(&self, name: &str) -> Option<ProjectNaming> {
        let project = self.roots.get(name)?.scope.project()?;
        Some(ProjectNaming {
            name: project.to_owned(),
            saved: self.saved.contains(project),
            workspace: self.primary.clone()?,
            written: self.written.get(project)?.clone(),
            root: self.roots.get(project)?.root.clone(),
        })
    }

    /// The registered projects as the end of an error that lists them: one row each, such as
    /// `context: project=docs-site  | /work/docs-site`, or that there is none. A profile has
    /// no row.
    pub(super) fn listed_projects(&self) -> String {
        let cells: Vec<(String, String)> = self
            .roots
            .iter()
            .filter(|(_, registered)| matches!(registered.scope, IndexScope::Project(_)))
            .map(|(name, registered)| {
                (
                    format!("context: project={name}"),
                    rift_core::without_verbatim_prefix(&registered.root)
                        .display()
                        .to_string(),
                )
            })
            .collect();
        if cells.is_empty() {
            return "No project is registered there".to_owned();
        }
        let width = cells.iter().map(|cell| cell.0.len()).max().unwrap_or(0);
        let rows = cells
            .iter()
            .map(|(context, root)| format!("{context:<width$}  | {root}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("Registered projects are:\n\n{rows}")
    }

    /// The canonical root of the registered project `name`; `None` for a profile or a name
    /// no registration has.
    pub(super) fn project_root(&self, name: &str) -> Option<&Path> {
        self.roots
            .get(name)
            .filter(|registered| matches!(registered.scope, IndexScope::Project(_)))
            .map(|registered| registered.root.as_path())
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.roots.keys().map(String::as_str)
    }

    /// Each registered project and profile as what it serves and its root, by backend name.
    pub(super) fn scoped_entries(&self) -> impl Iterator<Item = (&IndexScope, &Path)> {
        self.roots
            .values()
            .map(|registered| (&registered.scope, registered.root.as_path()))
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.roots
            .iter()
            .map(|(name, registered)| (name.as_str(), registered.root.as_path()))
    }

    /// The refusal for a scope that selects no available backend.
    ///
    /// A profile of a registered project whose configuration was refused answers with that
    /// configuration refusal; another unknown scope lists the accepted ones.
    pub(super) fn refusal(&self, name: &str, tool: &str, field: &str) -> RiftError {
        let scope = scope_text(name);
        let refused = name
            .split_once(PROFILE_SEPARATOR)
            .and_then(|(project, _)| self.refused.get(project));
        match (self.root(name), refused) {
            (Some(_), _) => errors::server::read_unavailable()
                .operation(tool)
                .detail(format!(
                    "registered project {name} has no available backend"
                ))
                .error(),
            (None, Some(error)) => error.clone().with(ErrorContext::new("scope", scope)),
            (None, None) => errors::mcp::parameter_invalid()
                .tool(tool)
                .field(field)
                .accepted(self.accepted_scopes())
                .error()
                .with(ErrorContext::new("scope", scope)),
        }
    }

    fn accepted_scopes(&self) -> String {
        if self.roots.is_empty() {
            return "only the served project, because no other project and no profile is registered"
                .to_owned();
        }
        self.names().map(scope_text).collect::<Vec<_>>().join(", ")
    }
}

/// The scope that selects the backend `name`, such as `local:docs` or `local@web`.
fn scope_text(name: &str) -> String {
    if name.starts_with(PROFILE_SEPARATOR) {
        format!("local{name}")
    } else {
        format!("local@{name}")
    }
}

/// One registered project as the workspace sees it: the workspace root, the project folder as
/// its registration writes it, and the project's canonical root.
///
/// The project's own server is one process per root, shared by every workspace that registers
/// that root, so it names its refused `rift.toml` relative to the project. The proxy names it
/// as this workspace does.
#[derive(Debug)]
pub(super) struct ProjectNaming {
    name: String,
    saved: bool,
    workspace: PathBuf,
    written: String,
    root: PathBuf,
}

impl ProjectNaming {
    /// Checks that the registered folder still exists before resolving a context or
    /// connecting to its server. Restoring it makes the next request readable again.
    ///
    /// # Errors
    /// Returns a configuration refusal naming the project and its folder when it cannot
    /// be read as a directory.
    pub(super) fn accept_root(&self) -> Result<(), RiftError> {
        let reason = match std::fs::metadata(&self.root) {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => "is not a folder".to_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                "does not exist".to_owned()
            }
            Err(error) => format!("could not be read: {error}"),
        };
        let written = rift_core::visible(&self.written);
        let root = rift_core::without_verbatim_prefix(&self.root)
            .display()
            .to_string();
        let root = rift_core::visible(&root);
        let registration = if self.saved {
            "rift.toml [projects]".to_owned()
        } else {
            format!("rift mcp --project {}={written}", self.name)
        };
        invalid(
            &self.name,
            &format!(
                "the project {} registered by {registration} points to the folder `{written}` ({root}), which {reason}; restore the folder, or search one available project with its own scope",
                self.name,
            ),
        )
        .fail()
    }

    /// The project's current configuration refusal with its file named as the workspace sees
    /// it, when it has the registered `identity` the project's server refused with; `None`
    /// when the configuration is accepted or refused otherwise.
    pub(super) fn refusal(&self, identity: &str) -> Option<RiftError> {
        let origin = rift_server::ProjectOrigin {
            workspace: &self.workspace,
            written: &self.written,
        };
        let error = rift_server::load_configuration_within(origin, &self.root).err()?;
        (error.slug().as_str() == identity).then_some(error)
    }
}

/// The first primary profile whose root contains, or lies inside, another registered root.
fn overlapping_profile(primary: &BTreeMap<String, PathBuf>, others: &[&PathBuf]) -> Option<String> {
    primary.iter().find_map(|(name, profile)| {
        let overlaps = others.iter().any(|other| {
            *other != profile && (other.starts_with(profile) || profile.starts_with(other))
        });
        overlaps.then(|| name.clone())
    })
}

/// Why a CLI registration would leave source the primary project also serves, if it would.
///
/// The primary project leaves only saved `[projects]` folders to their registrations, so a
/// CLI entry below the primary root, or one replacing a saved entry below it, is refused.
fn served_twice(primary: &Path, resolved: &Path, replaced: Option<&Path>) -> Option<&'static str> {
    if resolved.starts_with(primary) {
        return Some(
            "a CLI registration below the primary root is also served by the primary project; save it under [projects]",
        );
    }
    replaced.filter(|saved| saved.starts_with(primary)).map(|_| {
        "a CLI registration replaces a saved project below the primary root; save the change under [projects]"
    })
}

fn merged(
    saved: &ProjectsConfiguration,
    cli: &[String],
) -> Result<ProjectsConfiguration, RiftError> {
    let mut supplied = BTreeMap::new();
    for entry in cli {
        let Some((name, path)) = entry.split_once('=') else {
            return Err(invalid("", "registration must have name=path form"));
        };
        if supplied.insert(name.to_owned(), path.to_owned()).is_some() {
            return Err(invalid(name, "CLI registrations repeat this name"));
        }
    }
    let mut merged = saved.clone();
    merged.extend(supplied);
    merged.validate()?;
    Ok(merged)
}

/// Refuses the registration `name` of `path` in the project at `root` when it names no
/// folder, or the project's own folder.
pub(super) fn accept_entry(
    root: &Path,
    entry: (&str, &str),
    home: Option<&Path>,
) -> Result<(), RiftError> {
    resolve_beside(root, &canonical_primary(root)?, entry, home).map(drop)
}

fn canonical_primary(root: &Path) -> Result<PathBuf, RiftError> {
    root.canonicalize()
        .map_err(|error| invalid("", &format!("primary root could not be resolved: {error}")))
}

/// The canonical folder the registration `name` of `path` names, other than `primary`.
fn resolve_beside(
    root: &Path,
    primary: &Path,
    (name, path): (&str, &str),
    home: Option<&Path>,
) -> Result<PathBuf, RiftError> {
    let resolved = resolve_path(root, name, path, home)?;
    if resolved == primary {
        return Err(invalid(name, "registration names the primary root"));
    }
    Ok(resolved)
}

fn resolve_path(
    root: &Path,
    name: &str,
    path: &str,
    home: Option<&Path>,
) -> Result<PathBuf, RiftError> {
    let resolved = expanded_path(root, name, path, home)?;
    let canonical = resolved.canonicalize().map_err(|error| {
        let detail = if error.kind() == std::io::ErrorKind::NotFound {
            format!("the folder `{path}` does not exist")
        } else {
            format!("the folder `{path}` could not be resolved: {error}")
        };
        invalid(name, &detail)
    })?;
    if !canonical.is_dir() {
        return Err(invalid(name, &format!("`{path}` is not a folder")));
    }
    Ok(canonical)
}

/// Keeps an unavailable registration addressable so other projects can be served.
/// Existing ancestors supply the canonical spelling of a folder not checked out yet.
fn registration_root(
    root: &Path,
    name: &str,
    path: &str,
    home: Option<&Path>,
) -> Result<PathBuf, RiftError> {
    let expanded = expanded_path(root, name, path, home)?;
    match expanded.canonicalize() {
        Ok(canonical) => Ok(canonical),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            expanded
                .ancestors()
                .find_map(|ancestor| {
                    let canonical = ancestor.canonicalize().ok()?;
                    Some(canonical.join(expanded.strip_prefix(ancestor).ok()?))
                })
                .ok_or_else(|| {
                    invalid(
                        name,
                        &format!("the folder `{path}` could not be resolved: {error}"),
                    )
                })
        }
        Err(error) => Err(invalid(
            name,
            &format!("the folder `{path}` could not be resolved: {error}"),
        )),
    }
}

fn expanded_path(
    root: &Path,
    name: &str,
    path: &str,
    home: Option<&Path>,
) -> Result<PathBuf, RiftError> {
    let resolved = if path == "~" {
        home.ok_or_else(|| invalid(name, "home directory is unavailable"))?
            .to_path_buf()
    } else if let Some(relative) = path.strip_prefix("~/") {
        home.ok_or_else(|| invalid(name, "home directory is unavailable"))?
            .join(relative)
    } else {
        let path = Path::new(path);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    };
    Ok(resolved)
}

fn invalid(name: &str, detail: &str) -> RiftError {
    errors::core::configuration_invalid()
        .field("projects")
        .name(name)
        .detail(detail)
        .error()
}
