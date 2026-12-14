use rift_protocol::identity::{PROFILE_SEPARATOR, SymbolNamespace};

/// The owner a backend key names: `sdk`, `:docs`, or `sdk:docs`.
pub(crate) fn backend_owner(backend: &str) -> Option<SymbolNamespace> {
    if ["local", "global"].contains(&backend) {
        return None;
    }
    Some(match backend.split_once(PROFILE_SEPARATOR) {
        Some(("", name)) => SymbolNamespace::ProfileLocal {
            name: name.to_owned(),
        },
        Some((project, name)) => SymbolNamespace::NamedProfileLocal {
            project: project.to_owned(),
            name: name.to_owned(),
        },
        None => SymbolNamespace::NamedLocal {
            name: backend.to_owned(),
        },
    })
}

pub(super) fn backend_key<RegistryField>(owner: &SymbolNamespace<RegistryField>) -> Option<String> {
    match owner {
        SymbolNamespace::NamedLocal { name } => Some(name.clone()),
        SymbolNamespace::ProfileLocal { name } => Some(profile_key(name)),
        SymbolNamespace::NamedProfileLocal { project, name } => {
            Some(project_profile_key(project, name))
        }
        _ => None,
    }
}

/// The backend key a project scope selects, absent for `local`, `global`, and `all`.
pub(super) fn scope_key(scope: &rift_protocol::read::SearchScope) -> Option<String> {
    scope.project_namespace().as_ref().and_then(backend_key)
}

/// The backend key of a registered profile defined by the registered project `project`.
pub(super) fn project_profile_key(project: &str, name: &str) -> String {
    format!("{project}{PROFILE_SEPARATOR}{name}")
}

/// The backend key of a profile defined by the primary project's configuration.
pub(super) fn profile_key(name: &str) -> String {
    format!("{PROFILE_SEPARATOR}{name}")
}
