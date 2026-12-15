//! Local scopes reuse canonical owner parsing and registration validation.

use super::*;
use crate::read::Language;

#[test]
fn local_scope_matches_canonical_symbol_owner() {
    for scope in [
        "local",
        "local@sdk",
        "local@tools_2",
        "local@sdk-tools",
        "local:docs",
        "local:docs_2",
        "local:docs-api",
        "local@sdk:docs",
        "local@sdk-tools:docs_2",
    ] {
        let owner = parse_local_scope(scope).expect("accepted local scope");
        assert_eq!(owner.local_scope().expect("canonical local scope"), scope);
        let identity = SymbolAddress::new(
            &Language::from_identity_segment("rust").expect("language"),
            &SymbolPath::from_module(vec!["beacon".to_owned()]),
        )
        .expect("canonical logical identity");
        assert_eq!(
            SymbolAddress::parse(identity.as_str()).expect("canonical address"),
            identity
        );
        match owner {
            SymbolNamespace::NamedLocal { name } | SymbolNamespace::ProfileLocal { name } => {
                assert!(valid_registration_name(&name));
            }
            SymbolNamespace::NamedProfileLocal { project, name } => {
                assert!(valid_registration_name(&project));
                assert!(valid_registration_name(&name));
            }
            _ => assert_eq!(scope, "local"),
        }
    }
}

#[test]
fn local_scope_renderer_refuses_released_and_invalid_owners() {
    for owner in [
        SymbolNamespace::Runtime {
            runtime: "rust".to_owned(),
        },
        SymbolNamespace::Package {
            manager: "npm".to_owned(),
            registry: "registry.npmjs.org".to_owned(),
            name: "beacon".to_owned(),
        },
        SymbolNamespace::NamedLocal {
            name: "Api".to_owned(),
        },
    ] {
        assert_eq!(
            owner
                .local_scope()
                .map_err(|error| super::tests::error_violation(&error)),
            Err("Namespace".to_owned())
        );
    }
}

#[test]
fn invalid_local_scope_cannot_select_primary_or_release_owner() {
    for scope in [
        "",
        "all",
        "global",
        "Local",
        "local@",
        "local@local",
        "local@global",
        "local@all",
        "local@Api",
        "local@sdk/path",
        "local@%63loud",
        "local@sdk ",
        "local@sdk\n",
        "local@a.b",
        "stdlib/rust@1.98.1",
        "npm/registry.npmjs.org/beacon@1.0.0",
    ] {
        assert!(parse_local_scope(scope).is_err(), "{scope:?}");
    }
}

#[test]
fn profile_scope_and_project_scope_keep_same_name_distinct() {
    let profile = parse_local_scope("local:docs").expect("profile scope");
    let project = parse_local_scope("local@docs").expect("project scope");
    assert_ne!(profile, project);
    assert_eq!(
        profile,
        SymbolNamespace::ProfileLocal {
            name: "docs".to_owned()
        }
    );
    let identity = SymbolAddress::new(
        &Language::from_identity_segment("rust").expect("language"),
        &SymbolPath::declaration(vec!["app".to_owned()], vec!["load".to_owned()]),
    )
    .expect("profile identity");
    assert_eq!(identity.as_str().to_owned(), "rift://symbol/rust/app#load");
    assert_eq!(
        SymbolAddress::parse(identity.as_str()).expect("profile identity parses"),
        identity
    );
}

#[test]
fn profile_scope_refuses_reserved_names() {
    for name in [
        "", "local", "global", "all", "Docs", "docs/api", "%64ocs", "docs ", "docs\n", "docs.api",
    ] {
        let scope = format!("local:{name}");
        assert!(parse_local_scope(&scope).is_err(), "{scope:?}");
        assert!(
            SymbolNamespace::ProfileLocal {
                name: name.to_owned()
            }
            .local_scope()
            .is_err()
        );
    }
}

#[test]
fn logical_symbol_bound_is_independent_of_project_context() {
    let language = Language::from_identity_segment("rust").expect("language");
    let identity = SymbolAddress::new(&language, &SymbolPath::from_module(vec!["beacon".into()]))
        .expect("address");
    for scope in ["local", "local:docs", "local@sdk:docs"] {
        let owner = parse_local_scope(scope).expect("context");
        assert_eq!(owner.local_scope().expect("context scope"), scope);
        assert_eq!(
            SymbolAddress::parse(identity.as_str()).expect("address"),
            identity
        );
    }
}

#[test]
fn project_profile_scope_keeps_project_primary_and_root_profile_distinct() {
    let project_profile = parse_local_scope("local@sdk:docs").expect("project profile scope");
    assert_eq!(
        project_profile,
        SymbolNamespace::NamedProfileLocal {
            project: "sdk".to_owned(),
            name: "docs".to_owned(),
        }
    );
    let project = parse_local_scope("local@sdk").expect("project scope");
    let profile = parse_local_scope("local:docs").expect("profile scope");
    assert_ne!(project_profile, project);
    assert_ne!(project_profile, profile);
    let identity = SymbolAddress::new(
        &Language::from_identity_segment("rust").expect("language"),
        &SymbolPath::declaration(vec!["app".to_owned()], vec!["load".to_owned()]),
    )
    .expect("project profile identity");
    assert_eq!(identity.as_str().to_owned(), "rift://symbol/rust/app#load");
    assert_eq!(
        SymbolAddress::parse(identity.as_str()).expect("project profile identity parses"),
        identity
    );
    let schema = serde_json::to_value(schemars::schema_for!(SymbolAddress)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("identity schema compiles");
    assert!(validator.is_valid(&serde_json::json!(identity.as_str().to_owned())));
}

#[test]
fn project_profile_scope_refuses_reserved_and_noncanonical_spellings() {
    for scope in [
        "local@:docs",
        "local@sdk:",
        "local@sdk:all",
        "local@global:docs",
        "local@sdk:Docs",
        "local@sdk:docs:api",
        "local@sdk#docs",
        "local@sdk%23docs",
        "local:docs@sdk",
        "local#docs",
        "local%23docs",
        "local@sdk@docs",
    ] {
        assert!(parse_local_scope(scope).is_err(), "{scope:?}");
    }
}
