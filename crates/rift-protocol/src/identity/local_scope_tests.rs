//! Local scopes reuse canonical owner parsing and registration validation.

use super::*;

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
        let identity = SymbolFqdn::new(
            owner.clone(),
            &Language::from_identity_segment("rust").expect("language"),
            &SymbolPath::from_module(vec!["beacon".to_owned()]),
        )
        .expect("canonical logical identity");
        assert!(
            SymbolFqdn::parse(identity.as_str())
                .expect("canonical owner roundtrip")
                .matches_namespace(&owner)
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
fn local_scope_renderer_refuses_released_invalid_and_overbound_owners() {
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
            name: "Cloud".to_owned(),
        },
    ] {
        assert_eq!(
            owner
                .local_scope()
                .map_err(|error| super::tests::error_violation(&error)),
            Err("Namespace".to_owned())
        );
    }
    let prefix_bytes = "local@".len();
    let accepted = SymbolNamespace::NamedLocal {
        name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - prefix_bytes),
    };
    let scope = accepted.local_scope().expect("exact scope byte bound");
    assert_eq!(scope.len(), SYMBOL_FQDN_BYTES_MAX);
    assert_eq!(
        parse_local_scope(&scope).expect("scope roundtrip"),
        accepted
    );
    let refused = SymbolNamespace::NamedLocal {
        name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - prefix_bytes + 1),
    };
    assert_eq!(
        refused
            .local_scope()
            .map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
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
        "local@Cloud",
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
    let overbound = format!("local@{}", "x".repeat(SYMBOL_FQDN_BYTES_MAX));
    assert_eq!(
        parse_local_scope(&overbound).map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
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
    let identity = SymbolFqdn::new(
        profile,
        &Language::from_identity_segment("rust").expect("language"),
        &SymbolPath::declaration(vec!["app".to_owned()], vec!["load".to_owned()]),
    )
    .expect("profile identity");
    assert_eq!(
        identity.as_str().to_owned(),
        "rift://symbol/local:docs/~/rust/app#load"
    );
    assert_eq!(
        SymbolFqdn::parse(identity.as_str()).expect("profile identity parses"),
        identity
    );
    for invalid in [
        "rift://symbol/local#docs/rust/app#load",
        "rift://symbol/local%23docs/rust/app#load",
        "rift://symbol/local%3Adocs/rust/app#load",
        "rift://symbol/local:Docs/~/rust/app#load",
        "rift://symbol/local:all/~/rust/app#load",
    ] {
        assert!(SymbolFqdn::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn profile_scope_refuses_reserved_names_and_accepts_exact_byte_bound() {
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
    let name = "x".repeat(SYMBOL_FQDN_BYTES_MAX - "local:".len());
    let owner = SymbolNamespace::ProfileLocal { name: name.clone() };
    let scope = owner.local_scope().expect("exact bound accepted");
    assert_eq!(scope.len(), SYMBOL_FQDN_BYTES_MAX);
    assert_eq!(
        parse_local_scope(&scope).expect("exact bound parses"),
        owner
    );
    let overbound = format!("{scope}x");
    assert_eq!(
        parse_local_scope(&overbound).map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
    assert_eq!(
        SymbolNamespace::ProfileLocal {
            name: format!("{name}x")
        }
        .local_scope()
        .map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
}

#[test]
fn profile_symbol_bound_counts_scope_separator() {
    let fixed = format!("{SYMBOL_URI_PREFIX}local:/~/rust/beacon").len();
    let name = "x".repeat(SYMBOL_FQDN_BYTES_MAX - fixed);
    let language = Language::from_identity_segment("rust").expect("language");
    let identity = SymbolFqdn::new(
        SymbolNamespace::ProfileLocal { name: name.clone() },
        &language,
        &SymbolPath::from_module(vec!["beacon".to_owned()]),
    )
    .expect("exact bound");
    assert_eq!(identity.as_str().to_owned().len(), SYMBOL_FQDN_BYTES_MAX);
    assert_eq!(
        SymbolFqdn::parse(identity.as_str()).expect("exact bound parses"),
        identity
    );
    let overbound = SymbolFqdn::new(
        SymbolNamespace::ProfileLocal {
            name: format!("{name}x"),
        },
        &language,
        &SymbolPath::from_module(vec!["beacon".to_owned()]),
    );
    assert!(
        overbound.is_err(),
        "owner separator counts toward the symbol bound"
    );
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
    let identity = SymbolFqdn::new(
        project_profile,
        &Language::from_identity_segment("rust").expect("language"),
        &SymbolPath::declaration(vec!["app".to_owned()], vec!["load".to_owned()]),
    )
    .expect("project profile identity");
    assert_eq!(
        identity.as_str().to_owned(),
        "rift://symbol/local@sdk:docs/~/rust/app#load"
    );
    assert_eq!(
        SymbolFqdn::parse(identity.as_str()).expect("project profile identity parses"),
        identity
    );
    let schema = serde_json::to_value(schemars::schema_for!(SymbolFqdn)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("identity schema compiles");
    assert!(validator.is_valid(&serde_json::json!(identity.as_str().to_owned())));
    for invalid in [
        "rift://symbol/local@sdk#docs/~/rust/app#load",
        "rift://symbol/local@sdk%23docs/~/rust/app#load",
        "rift://symbol/local@sdk%3Adocs/~/rust/app#load",
        "rift://symbol/local@sdk:Docs/~/rust/app#load",
        "rift://symbol/local@sdk:all/~/rust/app#load",
        "rift://symbol/local@all:docs/~/rust/app#load",
        "rift://symbol/local@sdk:/~/rust/app#load",
        "rift://symbol/local@:docs/~/rust/app#load",
        "rift://symbol/local@sdk:docs:api/~/rust/app#load",
    ] {
        assert!(SymbolFqdn::parse(invalid).is_err(), "{invalid}");
    }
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

#[test]
fn project_profile_scope_accepts_exact_byte_bound() {
    let fixed = "local@sdk:".len();
    let owner = SymbolNamespace::NamedProfileLocal {
        project: "sdk".to_owned(),
        name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - fixed),
    };
    let scope = owner.local_scope().expect("exact bound accepted");
    assert_eq!(scope.len(), SYMBOL_FQDN_BYTES_MAX);
    assert_eq!(
        parse_local_scope(&scope).expect("exact bound parses"),
        owner
    );
    assert_eq!(
        parse_local_scope(&format!("{scope}x"))
            .map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
    let overbound = SymbolNamespace::NamedProfileLocal {
        project: "sdk".to_owned(),
        name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - fixed + 1),
    };
    assert_eq!(
        overbound
            .local_scope()
            .map_err(|error| super::tests::error_violation(&error)),
        Err("Length".to_owned())
    );
    let fixed = format!("{SYMBOL_URI_PREFIX}local@sdk:/~/rust/beacon").len();
    let language = Language::from_identity_segment("rust").expect("language");
    let identity = SymbolFqdn::new(
        SymbolNamespace::NamedProfileLocal {
            project: "sdk".to_owned(),
            name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - fixed),
        },
        &language,
        &SymbolPath::from_module(vec!["beacon".to_owned()]),
    )
    .expect("exact bound");
    assert_eq!(identity.as_str().to_owned().len(), SYMBOL_FQDN_BYTES_MAX);
    assert!(
        SymbolFqdn::new(
            SymbolNamespace::NamedProfileLocal {
                project: "sdk".to_owned(),
                name: "x".repeat(SYMBOL_FQDN_BYTES_MAX - fixed + 1),
            },
            &language,
            &SymbolPath::from_module(vec!["beacon".to_owned()]),
        )
        .is_err(),
        "owner separator counts toward the symbol bound"
    );
}
