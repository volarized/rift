use super::{SourceAddress, SymbolAddressNamespace, SymbolNamespace};

/// The released owner and path a canonical source address names, when it names one.
fn released(value: &str) -> Option<(SymbolAddressNamespace, String)> {
    let address = SourceAddress::parse(value).ok()?;
    let (owner, path) = address.released_path()?;
    Some((owner, path.to_owned()))
}

/// The canonical source address of a released file.
fn released_file<R>(owner: &SymbolNamespace<R>, path: &str) -> Option<String> {
    SourceAddress::released_file(owner, path)
        .ok()
        .map(|address| address.to_string())
}

#[test]
fn test_released_source_owner_and_path_round_trip() {
    for value in [
        "rift://source?namespace=cargo&package=example&path=src/lib.rs",
        "rift://source?namespace=npm&package=@types/node&path=fs.d.ts",
        "rift://source?namespace=npm&package=example&path=src/file~2.ts",
        "rift://source?namespace=stdlib&runtime=cpython&path=Lib/sys.py",
    ] {
        let (owner, path) = released(value).expect("canonical source owner");
        assert_eq!(released_file(&owner, &path).as_deref(), Some(value));
    }
    for invalid in [
        "rift://source?namespace=cargo&package=example@1.0.0&path=src/lib.rs",
        "rift://source?namespace=stdlib&runtime=cpython@3.12.9&path=Lib/sys.py",
        "rift://source?namespace=local&path=cpython",
        "rift://source?namespace=local&path=crates.io/example/src/lib.rs",
        "rift://source?namespace=cargo&package=example&path=../lib.rs",
        "rift://source?namespace=cargo&package=example&path=/lib.rs",
        "rift://source?namespace=local&path=rust/lib.rs",
    ] {
        assert!(released(invalid).is_none(), "{invalid}");
    }
}

#[test]
fn source_unit_refusals_name_the_physical_address() {
    for (value, slug) in [
        (
            "rift://source?namespace=local&path=../lib.rs",
            "rift.core.source_unit_id_invalid_address",
        ),
        (
            "rift://source?namespace=local&path=%FF.rs",
            "rift.core.source_unit_id_invalid_encoding",
        ),
        (
            "rift://source?namespace=local&path=src%2Flib.rs",
            "rift.core.source_unit_id_non_canonical",
        ),
    ] {
        let error = SourceAddress::parse(value).expect_err("invalid physical address");
        assert_eq!(error.slug().as_str(), slug, "{value}");
    }
}

#[test]
fn namespace_iris_use_the_same_package_coordinates_as_fqdns() {
    let namespace = SymbolNamespace::Package {
        manager: "go".into(),
        registry: (),
        name: "example.com/~/x".into(),
    };
    let iri = namespace.namespace_iri().expect("canonical namespace");
    let spelling = "go/example.com/~~/x";
    assert_eq!(iri, format!("rift://namespace/{spelling}"));
    assert_eq!(
        SymbolNamespace::<()>::Local
            .namespace_iri()
            .expect("local namespace"),
        "rift://namespace/local"
    );
}

#[test]
fn test_registry_endpoint_preserves_path_and_refuses_credentials_and_selectors() {
    for (input, expected) in [
        ("https://REGISTRY.example:443/", "registry.example"),
        (
            "https://registry.example/npm/releases",
            "registry.example/npm/releases",
        ),
        (
            "https://registry.example:8443/npm",
            "registry.example:8443/npm",
        ),
    ] {
        assert_eq!(
            super::canonical_registry_endpoint(input).expect("accepted endpoint"),
            expected
        );
    }
    for input in [
        "http://registry.example",
        "https://user:secret@registry.example/npm",
        "https://registry.example/npm?token=secret",
        "https://registry.example/npm#release",
        "https://registry.example/\n",
    ] {
        assert!(
            super::canonical_registry_endpoint(input).is_err(),
            "invalid endpoint"
        );
    }
    assert!(super::canonical_registry_endpoint(&"x".repeat(4097)).is_err());
}

#[test]
fn test_package_owner_requires_registry_and_runtime_has_no_registry() {
    use crate::read::{PackageIdentity, RuntimeIdentity};
    let json = serde_json::json!({"manager":"cargo", "registry":"crates.io", "name":"demo", "version":"1.0.0"});
    let package: PackageIdentity = serde_json::from_value(json.clone()).expect("package");
    assert!(
        matches!(package.namespace().expect("namespace"), SymbolNamespace::Package { registry, .. } if registry == "crates.io")
    );
    assert_eq!(
        package.release().expect("release").to_string(),
        "pkg:cargo/demo@1.0.0"
    );
    let mut ranged = json.clone();
    ranged["version"] = serde_json::json!("^1.0");
    assert!(serde_json::from_value::<PackageIdentity>(ranged).is_err());
    let runtime = RuntimeIdentity {
        runtime: "cpython".into(),
        version: "3.12.9".into(),
    };
    assert!(matches!(
        runtime.namespace().expect("runtime"),
        SymbolNamespace::Runtime { .. }
    ));
    assert_eq!(
        runtime.release().expect("release").to_string(),
        "pkg:stdlib/cpython@3.12.9"
    );
    let partial = RuntimeIdentity {
        runtime: "cpython".into(),
        version: "3.12".into(),
    };
    assert!(partial.namespace().is_err());
    for registry in [
        "",
        "https://crates.io",
        "user:secret@crates.io",
        "crates.io?token=secret",
    ] {
        let mut invalid = json.clone();
        invalid["registry"] = serde_json::json!(registry);
        assert!(serde_json::from_value::<PackageIdentity>(invalid).is_err());
    }
    let mut absent = json;
    absent.as_object_mut().expect("object").remove("registry");
    assert!(serde_json::from_value::<PackageIdentity>(absent).is_err());
}

#[test]
fn registry_packages_are_admitted_under_their_canonical_names_only() {
    for (manager, registry, name) in [
        ("cargo", "crates.io", "serde_json"),
        ("cargo", "crates.io", "Inflector"),
        ("npm", "npmjs.org", "@types/node"),
        ("pypi", "pypi.org", "pyyaml"),
    ] {
        assert_eq!(SymbolNamespace::default_registry(manager), Some(registry));
        let owner = SymbolNamespace::registry_package(manager, registry, name).expect("owner");
        assert_eq!(
            owner,
            SymbolNamespace::Package {
                manager: manager.to_owned(),
                registry: registry.to_owned(),
                name: name.to_owned(),
            }
        );
    }
    assert_eq!(SymbolNamespace::default_registry("unknown"), None);
    for (manager, name) in [
        ("cargo", "serde/json"),
        ("pypi", "PyYAML"),
        ("npm", "@types"),
    ] {
        let error = SymbolNamespace::registry_package(manager, "registry.example", name)
            .expect_err("a name the grammar does not spell");
        assert_eq!(error.slug().as_str(), "rift.core.symbol_fqdn_invalid");
    }
}

pub(super) fn error_violation(error: &rift_error::RiftError) -> String {
    assert_eq!(error.slug().as_str(), "rift.core.symbol_fqdn_invalid");
    error
        .context()
        .find(|(key, _)| *key == "violation")
        .expect("registered violation evidence")
        .1
}

/// MCP contexts use the shipped registry enum for both decoding and schema generation.
#[test]
fn mcp_contexts_select_known_registries() {
    for (registry, accepted) in [("crates.io", true), ("registry.example/team", false)] {
        let context = serde_json::json!({"kind":"package","manager":"cargo","registry":registry,"name":"demo"});
        let symbol = serde_json::json!({"context":context,"fqdn":"rift://symbol/rust/demo#open"});
        assert_eq!(
            serde_json::from_value::<crate::mcp_symbol::SymbolsRequest>(symbol.clone()).is_ok(),
            accepted
        );
        assert_eq!(
            serde_json::from_value::<crate::mcp_edges::EdgesRequest>(symbol).is_ok(),
            accepted
        );
        let flows = serde_json::json!({"context":context,"from":"rift://symbol/rust/demo#open","to":"rift://symbol/rust/demo#close"});
        assert_eq!(
            serde_json::from_value::<crate::mcp_flows::FlowsToolParams>(flows).is_ok(),
            accepted
        );
        let query = serde_json::json!({"context":context,"query":"ASK {}"});
        assert_eq!(
            serde_json::from_value::<crate::query::QueryParams>(query).is_ok(),
            accepted
        );
    }
}

/// A context of staged files reads the project it names; a package beside them, or beside a
/// revision, is refused, because it names a release of its own.
#[test]
fn staged_files_are_the_projects_and_no_packages() -> Result<(), Box<dyn std::error::Error>> {
    use super::candidate_context;
    use crate::context::ReadContext;

    let staged = ReadContext::parse("project=docs-site&staged=true")?;
    let project = SymbolNamespace::NamedLocal {
        name: "docs-site".to_owned(),
    };
    assert_eq!(candidate_context(Some(&staged))?, (project, None));
    for files in ["staged=true", "revision=main"] {
        let context = ReadContext::parse(&format!("package=pkg:cargo/serde@1.0.228&{files}"))?;
        let refusal = candidate_context(Some(&context))
            .err()
            .ok_or("a package beside files of the project is refused")?;
        assert_eq!(refusal.slug().as_str(), "rift.server.context_invalid");
        assert!(refusal.to_string().contains("package"), "{refusal}");
    }
    Ok(())
}

/// A context string selects its profile, or the served project for a worktree alone; a
/// string naming what this read does not take is refused.
#[test]
fn mcp_context_string_selects_its_project_and_profile_or_the_served_project()
-> Result<(), Box<dyn std::error::Error>> {
    use super::mcp_context_namespace;

    assert_eq!(
        mcp_context_namespace(serde_json::json!("worktree=agent-a"))?,
        SymbolNamespace::Local
    );
    assert_eq!(
        mcp_context_namespace(serde_json::json!("worktree=.&profile=docs"))?,
        SymbolNamespace::ProfileLocal {
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        mcp_context_namespace(serde_json::json!("project=docs-site"))?,
        SymbolNamespace::NamedLocal {
            name: "docs-site".to_owned()
        }
    );
    assert_eq!(
        mcp_context_namespace(serde_json::json!("project=docs-site&profile=docs"))?,
        SymbolNamespace::NamedProfileLocal {
            project: "docs-site".to_owned(),
            name: "docs".to_owned()
        }
    );
    assert_eq!(
        mcp_context_namespace(serde_json::json!("project=local&profile=docs"))?,
        SymbolNamespace::ProfileLocal {
            name: "docs".to_owned()
        }
    );
    for (context, key) in [
        ("worktree=agent-a&revision=main", "revision"),
        ("staged=true", "staged"),
        ("package=pkg:cargo/serde@1.0.228", "package"),
    ] {
        let refusal = mcp_context_namespace(serde_json::json!(context))
            .err()
            .ok_or("a context naming what the read does not take is refused")?;
        assert_eq!(refusal.slug().as_str(), "rift.server.context_invalid");
        assert!(refusal.to_string().contains(key), "{refusal}");
    }
    Ok(())
}
