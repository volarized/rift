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

/// The registered project and the profile whose backend `key` names, as a context writes
/// them: no project for the served project and its profiles.
pub(super) fn backend_context_owner(key: &str) -> (Option<String>, Option<String>) {
    match backend_owner(key) {
        Some(SymbolNamespace::NamedLocal { name }) => (Some(name), None),
        Some(SymbolNamespace::ProfileLocal { name }) => (None, Some(name)),
        Some(SymbolNamespace::NamedProfileLocal { project, name }) => (Some(project), Some(name)),
        _ => (None, None),
    }
}

use rift_error::{RiftError, errors};
use rift_protocol::symbol_read::SymbolCandidatesResult;
/// Qualifies the pair and every step of each flow with `backend`.
pub(super) fn qualify_flows(
    result: &mut rift_protocol::mcp_flows::FlowsToolResult,
    backend: &str,
) -> Result<(), RiftError> {
    use rift_protocol::mcp_flows::FlowsToolResult;
    let owner = backend_source_owner(backend);
    if let FlowsToolResult::Flows { flows, .. } = result {
        let steps = flows.iter_mut().flat_map(|flow| &mut flow.steps);
        for source in steps.filter_map(|step| step.source.as_mut()) {
            qualify_source(source, "flows", &owner)?;
        }
    }
    for edge in result.unresolved_mut() {
        qualify_candidate_edge(edge, "flows", &owner)?;
    }
    Ok(())
}

fn backend_source_owner(backend: &str) -> (String, Option<String>) {
    match backend_owner(backend) {
        Some(SymbolNamespace::NamedLocal { name }) => (name, None),
        Some(SymbolNamespace::ProfileLocal { name }) => ("local".into(), Some(name)),
        Some(SymbolNamespace::NamedProfileLocal { project, name }) => (project, Some(name)),
        _ => ("local".into(), None),
    }
}

/// Rewrites one local source a project answered to the proxy's selectors for that project.
/// The worktree the answer names, as a context writes it, stays. A source naming another
/// project or profile than the answering connection's own, or a worktree folder, is refused.
fn qualify_source(
    source: &mut rift_protocol::identity::SourceAddress,
    tool: &'static str,
    (project, profile): &(String, Option<String>),
) -> Result<(), RiftError> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace};
    if source.namespace() != SourceNamespace::Local {
        return Ok(());
    }
    if source
        .selector("project")
        .is_some_and(|value| value != "local")
        || source
            .selector("worktree")
            .is_some_and(|value| std::path::Path::new(value).is_absolute())
        || source.selector("profile").is_some()
    {
        return Err(errors::mcp::parameter_invalid()
            .tool(tool)
            .field("source")
            .accepted("the selected connection's local source context")
            .error());
    }
    let mut uri = SourceAddress::builder(SourceNamespace::Local, source.target().clone())
        .selector("project", project);
    for key in ["worktree", "submodule", "revision", "cached"] {
        if let Some(value) = source.selector(key) {
            uri = uri.selector(key, value);
        }
    }
    if let Some(profile) = profile {
        uri = uri.selector("profile", profile);
    }
    if let Some(range) = source.range() {
        uri = uri.range(range.clone());
    }
    *source = uri.build()?;
    Ok(())
}

pub(super) fn qualify_symbol_result(
    result: &mut SymbolCandidatesResult,
    backend: &str,
) -> Result<(), RiftError> {
    let owner = backend_source_owner(backend);
    let SymbolCandidatesResult { candidates, .. } = result;
    {
        for candidate in candidates {
            for source in &mut candidate.sources {
                qualify_source(&mut source.uri, "symbols", &owner)?;
            }
        }
    }
    Ok(())
}

/// Qualifies every local source of one candidate edge answer with `backend`.
pub(super) fn qualify_edges_result(
    result: &mut rift_protocol::mcp_edges::SymbolEdgesResult,
    backend: &str,
) -> Result<(), RiftError> {
    let owner = backend_source_owner(backend);
    let rift_protocol::mcp_edges::SymbolEdgesResult { candidates, .. } = result;
    {
        for candidate in candidates {
            for source in &mut candidate.sources {
                qualify_source(source, "edges", &owner)?;
            }
            for edge in &mut candidate.edges {
                qualify_candidate_edge(edge, "edges", &owner)?;
            }
        }
    }
    Ok(())
}

/// Qualifies all physical sources of a candidate edge for one connection.
fn qualify_candidate_edge(
    edge: &mut rift_protocol::mcp_edges::CandidateEdge,
    tool: &'static str,
    owner: &(String, Option<String>),
) -> Result<(), RiftError> {
    qualify_source(&mut edge.from, tool, owner)?;
    for entry in &mut edge.entries {
        for source in [
            entry.source.as_mut(),
            entry.target_source.as_mut(),
            entry
                .target_binding
                .as_mut()
                .and_then(|binding| binding.source.as_mut()),
        ]
        .into_iter()
        .flatten()
        {
            qualify_source(source, tool, owner)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::qualify_symbol_result;
    use rift_protocol::symbol_read::SymbolCandidatesResult;

    #[test]
    fn named_symbol_links_change_only_typed_identities() -> Result<(), Box<dyn std::error::Error>> {
        let mut result: SymbolCandidatesResult = serde_json::from_value(serde_json::json!({
            "fqdn":"rift://symbol/rust/app#load", "candidates":[{"symbol":{"fqdn":"rift://symbol/rust/app#load","name":"load","kind":"function"},
            "sources":[{"uri":"rift://source?namespace=local&project=local&worktree=local&path=lib.rs#0-9","language":"rust","origin":{"location":"project","source_kind":"authored"},
            "signatures":[{"display":"load()","language":"rust","links":[{"range":{"start":0,"end":4},"symbol":"rift://symbol/rust/app#load"}]}],
            "documentation":[{"format":"markdown","text":"rift://symbol/rust/app#load"}]}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}
        }))?;
        let original = result.clone();
        qualify_symbol_result(&mut result, "example:docs")?;
        let (
            SymbolCandidatesResult {
                fqdn, candidates, ..
            },
            SymbolCandidatesResult {
                fqdn: old_fqdn,
                candidates: old,
                ..
            },
        ) = (result, original);
        assert_eq!(fqdn, old_fqdn);
        let source = &candidates[0].sources[0];
        assert_eq!(source.uri.selector("project"), Some("example"));
        assert_eq!(source.uri.selector("profile"), Some("docs"));
        assert_eq!(source.uri.target(), old[0].sources[0].uri.target());
        assert_eq!(source.uri.range(), old[0].sources[0].uri.range());
        assert_eq!(
            source.signatures[0].links[0].symbol.as_str(),
            "rift://symbol/rust/app#load"
        );
        assert_eq!(
            source.signatures[0].display,
            old[0].sources[0].signatures[0].display
        );
        assert_eq!(source.documentation, old[0].sources[0].documentation);
        Ok(())
    }

    /// A source that names its worktree as a context writes it keeps that name next to the
    /// selectors of the answering connection.
    #[test]
    fn a_named_worktree_stays_in_a_qualified_source() -> Result<(), Box<dyn std::error::Error>> {
        let mut result: SymbolCandidatesResult = serde_json::from_value(serde_json::json!({
            "fqdn":"rift://symbol/rust/app#load", "candidates":[{"symbol":{"fqdn":"rift://symbol/rust/app#load","name":"load","kind":"function"},
            "sources":[{"uri":"rift://source?namespace=local&worktree=agent-a&path=lib.rs#0-9","language":"rust","origin":{"location":"project","source_kind":"authored"}}]}],
            "pagination":{"page":1,"pages":1,"max_results":10,"total":1}
        }))?;
        qualify_symbol_result(&mut result, "example:docs")?;
        let source = &result.candidates[0].sources[0].uri;
        assert_eq!(source.selector("worktree"), Some("agent-a"));
        assert_eq!(source.selector("project"), Some("example"));
        assert_eq!(source.selector("profile"), Some("docs"));
        Ok(())
    }
}
