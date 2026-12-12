use rift_error::{RiftError, errors};
use rift_protocol::identity::{PROFILE_SEPARATOR, SymbolFqdn, SymbolNamespace};
use rift_protocol::read::{ReadWarning, SearchHit, SearchHitTarget, Symbol, TypeBinding};
use rift_protocol::symbol_read::SymbolCandidatesResult;

pub(super) fn public_owner(
    owner: &SymbolNamespace,
    backend: &str,
) -> Result<SymbolNamespace, RiftError> {
    let owner = match owner {
        SymbolNamespace::Local => backend_owner(backend).unwrap_or(SymbolNamespace::Local),
        _ => owner.clone(),
    };
    owner.validate()?;
    Ok(owner)
}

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

fn with_owner(identity: &SymbolFqdn, owner: SymbolNamespace) -> Result<SymbolFqdn, RiftError> {
    let translated = SymbolFqdn::new(owner, &identity.language(), &identity.path())?;
    Ok(translated.clone())
}

pub(super) fn dispatch_id(id: &SymbolFqdn, backend: &str) -> Result<SymbolFqdn, RiftError> {
    let identity = SymbolFqdn::parse(id.as_str())?;
    if !identity.namespace().is_local() || matches!(identity.namespace(), SymbolNamespace::Local) {
        Ok(id.clone())
    } else if backend_owner(backend).is_some_and(|owner| identity.matches_namespace(&owner)) {
        with_owner(&identity, SymbolNamespace::Local)
    } else {
        errors::server::read_invalid()
            .field("fqdn")
            .violation("symbol namespace does not match the accepted project")
            .fail()
    }
}

pub(super) fn qualify_id(id: &mut SymbolFqdn, backend: &str) -> Result<(), RiftError> {
    let identity = SymbolFqdn::parse(id.as_str())?;
    if matches!(identity.namespace(), SymbolNamespace::Local) {
        *id = with_owner(&identity, public_owner(&SymbolNamespace::Local, backend)?)?;
    }
    Ok(())
}

fn qualify_optional(id: &mut Option<SymbolFqdn>, backend: &str) -> Result<(), RiftError> {
    if let Some(id) = id {
        qualify_id(id, backend)?;
    }
    Ok(())
}

fn qualify_types(types: &mut [TypeBinding], backend: &str) -> Result<(), RiftError> {
    for binding in types {
        qualify_optional(&mut binding.r#type.resolved, backend)?;
    }
    Ok(())
}

fn qualify_symbol(symbol: &mut Symbol, backend: &str) -> Result<(), RiftError> {
    qualify_optional(&mut symbol.fqdn, backend)?;
    qualify_optional(&mut symbol.container, backend)?;
    qualify_types(&mut symbol.types, backend)?;
    for signature in &mut symbol.signatures {
        for link in &mut signature.links {
            qualify_id(&mut link.symbol, backend)?;
        }
        for id in &mut signature.type_parameters {
            qualify_id(id, backend)?;
        }
        for expression in &mut signature.throws {
            qualify_optional(&mut expression.resolved, backend)?;
        }
        qualify_types(&mut signature.returns, backend)?;
        if let Some(receiver) = &mut signature.receiver {
            qualify_types(&mut receiver.types, backend)?;
        }
        for parameter in &mut signature.parameters {
            qualify_types(&mut parameter.types, backend)?;
        }
    }
    Ok(())
}

pub(super) fn qualify_warnings(
    warnings: &mut [ReadWarning],
    backend: &str,
) -> Result<(), RiftError> {
    for warning in warnings {
        match warning {
            ReadWarning::SymbolDisagreement { symbol, .. } => qualify_id(symbol, backend)?,
            ReadWarning::SymbolNotFound { alternatives, .. } => {
                for id in alternatives {
                    qualify_id(id, backend)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn qualify_hit(hit: &mut SearchHit, backend: &str) -> Result<(), RiftError> {
    match &mut hit.hit {
        SearchHitTarget::Symbol { symbol } => qualify_symbol(symbol, backend)?,
        SearchHitTarget::Documentation { documentation } => {
            qualify_optional(&mut documentation.block.symbol, backend)?;
        }
        _ => {}
    }
    if let Some(path) = &mut hit.traversal_path {
        for hop in path {
            qualify_id(&mut hop.edge.from, backend)?;
            qualify_id(&mut hop.edge.to, backend)?;
        }
    }
    Ok(())
}

pub(super) fn qualify_search(
    result: &mut rift_protocol::search_read::SearchReadResult,
    backend: &str,
) -> Result<(), RiftError> {
    use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
    match result {
        SearchReadResult::Results(result) => {
            for hit in &mut result.results {
                qualify_hit(hit, backend)?;
            }
            qualify_warnings(&mut result.warnings, backend)
        }
        SearchReadResult::Unavailable(SearchUnavailable::Unavailable { warnings, .. }) => {
            qualify_warnings(warnings, backend)
        }
    }
}

/// Qualifies the identities of one symbol's edges with `backend`, keeping each edge once in
/// order.
pub(super) fn qualify_symbol_edges(
    entry: &mut rift_protocol::mcp_edges::SymbolEdges,
    backend: &str,
) -> Result<(), RiftError> {
    qualify_id(entry.fqdn_mut(), backend)?;
    if let rift_protocol::mcp_edges::SymbolEdges::Found { edges, .. } = entry {
        for edge in edges.iter_mut() {
            qualify_id(&mut edge.symbol, backend)?;
        }
        edges.sort_unstable();
        edges.dedup();
    }
    qualify_warnings(entry.warnings_mut(), backend)
}

/// Qualifies the pair and every step of each flow with `backend`.
pub(super) fn qualify_flows(
    result: &mut rift_protocol::mcp_flows::FlowsResult,
    backend: &str,
) -> Result<(), RiftError> {
    qualify_id(&mut result.from, backend)?;
    qualify_id(&mut result.to, backend)?;
    for flow in &mut result.flows {
        for step in &mut flow.steps {
            qualify_id(&mut step.symbol, backend)?;
        }
    }
    qualify_warnings(&mut result.warnings, backend)
}

pub(super) fn qualify_symbol_result(
    result: &mut SymbolCandidatesResult,
    backend: &str,
) -> Result<(), RiftError> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace};
    let (project, profile) = match backend_owner(backend) {
        Some(SymbolNamespace::NamedLocal { name }) => (name, None),
        Some(SymbolNamespace::ProfileLocal { name }) => ("local".into(), Some(name)),
        Some(SymbolNamespace::NamedProfileLocal { project, name }) => (project, Some(name)),
        _ => ("local".into(), None),
    };
    if let SymbolCandidatesResult::Candidates { candidates, .. } = result {
        for candidate in candidates {
            for source in &mut candidate.sources {
                if source.uri.namespace() == SourceNamespace::Local {
                    if ["project", "worktree"].iter().any(|key| {
                        source
                            .uri
                            .selector(key)
                            .is_some_and(|value| value != "local")
                    }) || source.uri.selector("profile").is_some()
                    {
                        return Err(errors::mcp::parameter_invalid()
                            .tool("symbols")
                            .field("source")
                            .accepted("the selected connection's local source context")
                            .error());
                    }
                    let mut uri =
                        SourceAddress::builder(SourceNamespace::Local, source.uri.target().clone())
                            .selector("project", &project);
                    for key in ["worktree", "submodule", "revision", "cached"] {
                        if let Some(value) = source.uri.selector(key) {
                            uri = uri.selector(key, value);
                        }
                    }
                    if let Some(profile) = &profile {
                        uri = uri.selector("profile", profile);
                    }
                    if let Some(range) = source.uri.range() {
                        uri = uri.range(range.clone());
                    }
                    source.uri = uri.build()?;
                }
                for signature in &mut source.signatures {
                    for link in &mut signature.links {
                        qualify_id(&mut link.symbol, backend)?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        SymbolNamespace, backend_key, backend_owner, dispatch_id, qualify_hit, qualify_id,
        qualify_symbol_result, scope_key,
    };
    use rift_protocol::read::{SearchHit, SymbolFqdn};
    use rift_protocol::symbol_read::SymbolCandidatesResult;

    #[test]
    fn named_identity_roundtrip_preserves_escaping() -> Result<(), Box<dyn std::error::Error>> {
        let original =
            SymbolFqdn::parse("rift://symbol/local/~/typescript/@file/src/main.ts#name%2Fpart~2")?;
        let mut qualified = original.clone();
        qualify_id(&mut qualified, "sdk")?;
        assert_eq!(
            qualified.as_str(),
            "rift://symbol/local@sdk/~/typescript/@file/src/main.ts#name%2Fpart~2"
        );
        assert_eq!(dispatch_id(&qualified, "sdk")?, original);
        assert!(dispatch_id(&qualified, "other").is_err());
        Ok(())
    }

    #[test]
    fn profile_identity_roundtrip_keeps_project_with_same_name_distinct()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = SymbolFqdn::parse("rift://symbol/local/~/rust/app#name%2Fpart~2")?;
        let mut profile = original.clone();
        let mut named = original.clone();
        qualify_id(&mut profile, ":docs")?;
        qualify_id(&mut named, "docs")?;
        assert!(profile.as_str().starts_with("rift://symbol/local:docs/~/"));
        assert!(named.as_str().starts_with("rift://symbol/local@docs/~/"));
        assert_ne!(profile, named);
        assert_eq!(dispatch_id(&profile, ":docs")?, original);
        assert_eq!(dispatch_id(&named, "docs")?, original);
        assert!(dispatch_id(&profile, "docs").is_err());
        assert!(dispatch_id(&named, ":docs").is_err());
        assert!(dispatch_id(&profile, ":other").is_err());
        Ok(())
    }

    #[test]
    fn project_profile_identity_roundtrip_keeps_project_and_root_profile_distinct()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = SymbolFqdn::parse("rift://symbol/local/~/rust/app#beacon")?;
        let mut project_profile = original.clone();
        qualify_id(&mut project_profile, "sdk:docs")?;
        assert_eq!(
            project_profile.as_str(),
            "rift://symbol/local@sdk:docs/~/rust/app#beacon"
        );
        assert_eq!(dispatch_id(&project_profile, "sdk:docs")?, original);
        for backend in ["sdk", ":docs", "sdk:api", "other:docs"] {
            assert!(dispatch_id(&project_profile, backend).is_err(), "{backend}");
        }
        let owner = SymbolNamespace::NamedProfileLocal {
            project: "sdk".to_owned(),
            name: "docs".to_owned(),
        };
        assert_eq!(backend_key(&owner).as_deref(), Some("sdk:docs"));
        assert_eq!(backend_owner("sdk:docs"), Some(owner));
        assert_eq!(backend_owner("global"), None);
        assert_eq!(
            scope_key(&rift_protocol::read::SearchScope::NamedProfileLocal {
                project: "sdk".to_owned(),
                name: "docs".to_owned(),
            })
            .as_deref(),
            Some("sdk:docs")
        );
        assert_eq!(scope_key(&rift_protocol::read::SearchScope::All), None);
        Ok(())
    }

    #[test]
    fn named_identity_keeps_package_runtime_and_raw_facts_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        for value in [
            "rift://symbol/cargo/serde/~/rust/serde#Serialize",
            "rift://symbol/stdlib/rust/~/rust/core#Option",
        ] {
            let mut id = SymbolFqdn::parse(value)?;
            let original = id.clone();
            qualify_id(&mut id, "sdk")?;
            assert_eq!(id, original);
            assert_eq!(dispatch_id(&id, "sdk")?, original);
        }
        let mut hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit":{"target":"symbol","symbol":{"language":"rust","name":"raw","kind":"function"}},
            "path":"lib.rs","range":{"start":0,"end":12},"line":1,"source":"fn raw() {}"
        }))?;
        let original = hit.clone();
        qualify_hit(&mut hit, "sdk")?;
        assert_eq!(hit, original);
        Ok(())
    }

    #[test]
    fn named_projects_keep_same_local_object_distinct_without_changing_physical_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let original: SearchHit = serde_json::from_value(serde_json::json!({
            "hit":{"target":"symbol","symbol":{"fqdn":"rift://symbol/local/~/rust/app#load", "language":"rust","name":"load","kind":"function"}},
            "path":"lib.rs","range":{"start":0,"end":12},"line":1,"source":"fn load() {}"
        }))?;
        let mut first = original.clone();
        let mut second = original.clone();
        qualify_hit(&mut first, "sdk")?;
        qualify_hit(&mut second, "other")?;
        let (
            rift_protocol::read::SearchHitTarget::Symbol {
                symbol: first_symbol,
            },
            rift_protocol::read::SearchHitTarget::Symbol {
                symbol: second_symbol,
            },
        ) = (&first.hit, &second.hit)
        else {
            return Err("symbol hits required".into());
        };
        assert_ne!(first_symbol.fqdn, second_symbol.fqdn);
        assert_eq!(
            dispatch_id(first_symbol.fqdn.as_ref().ok_or("first ID")?, "sdk")?,
            SymbolFqdn::parse("rift://symbol/local/~/rust/app#load")?
        );
        assert_eq!(first.path, original.path);
        assert_eq!(second.path, original.path);
        assert_eq!(first.range, original.range);
        assert_eq!(second.range, original.range);
        assert_eq!(first.source, original.source);
        assert_eq!(second.source, original.source);
        Ok(())
    }

    #[test]
    fn named_symbol_links_change_only_typed_identities() -> Result<(), Box<dyn std::error::Error>> {
        let mut result: SymbolCandidatesResult = serde_json::from_value(serde_json::json!({
            "fqdn":"rift://symbol/rust/app#load", "candidates":[{"symbol":{"fqdn":"rift://symbol/rust/app#load","name":"load","kind":"function"},
            "sources":[{"uri":"rift://source?namespace=local&project=local&worktree=local&path=lib.rs#0-9","language":"rust","origin":{"location":"project","source_kind":"authored"},
            "signatures":[{"display":"load()","language":"rust","links":[{"range":{"start":0,"end":4},"symbol":"rift://symbol/local/~/rust/app#load"}]}],
            "documentation":[{"format":"markdown","text":"rift://symbol/local/~/rust/app#load"}]}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}
        }))?;
        let original = result.clone();
        qualify_symbol_result(&mut result, "example:docs")?;
        let (
            SymbolCandidatesResult::Candidates {
                fqdn, candidates, ..
            },
            SymbolCandidatesResult::Candidates {
                fqdn: old_fqdn,
                candidates: old,
                ..
            },
        ) = (result, original)
        else {
            return Err("candidate result required".into());
        };
        assert_eq!(fqdn, old_fqdn);
        let source = &candidates[0].sources[0];
        assert_eq!(source.uri.selector("project"), Some("example"));
        assert_eq!(source.uri.selector("profile"), Some("docs"));
        assert_eq!(source.uri.target(), old[0].sources[0].uri.target());
        assert_eq!(source.uri.range(), old[0].sources[0].uri.range());
        assert_eq!(
            source.signatures[0].links[0].symbol.as_str(),
            "rift://symbol/local@example:docs/~/rust/app#load"
        );
        assert_eq!(
            source.signatures[0].display,
            old[0].sources[0].signatures[0].display
        );
        assert_eq!(source.documentation, old[0].sources[0].documentation);
        Ok(())
    }
}
