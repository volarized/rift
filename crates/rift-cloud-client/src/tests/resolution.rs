use super::*;
use serde_json::{Value, json};

const RANGE: &str = "~5.7.2";

fn exact_entry(version: &str) -> PackageContextEntry {
    PackageContextEntry {
        availability: PackageAvailability::Canonical,
        manager: "cargo".to_owned(),
        registry: Some("crates.io".to_owned()),
        name: "demo".to_owned(),
        requirement: None,
        version: Some(version.to_owned()),
    }
}

fn requirement_entry() -> PackageContextEntry {
    PackageContextEntry {
        availability: PackageAvailability::Canonical,
        manager: "cargo".to_owned(),
        registry: Some("crates.io".to_owned()),
        name: "demo".to_owned(),
        requirement: Some(RANGE.to_owned()),
        version: None,
    }
}

fn served(version: &str) -> PackageIdentity {
    PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "demo".to_owned(),
        version: version.to_owned(),
    }
}

fn entry_json(entry: &PackageContextEntry) -> Value {
    serde_json::to_value(entry).expect("context entry JSON")
}

/// A `requirement_unsatisfied` warning whose `detail` names `selector` answered by `version`.
fn warning_json(selector: &str, version: &str) -> Value {
    json!({"code": "requirement_unsatisfied", "detail": format!("cargo/demo {selector} answered by {version}")})
}

fn resolution(resolved: &Value, available: &Value, warnings: Option<Value>) -> Value {
    let mut body = json!({
        "available_exact": available,
        "resolved_requirements": resolved,
        "missing_exact": [],
        "missing_requirements": []
    });
    if let Some(warnings) = warnings {
        body["warnings"] = warnings;
    }
    body
}

/// The resolution bodies of the substitution fixtures; `None` for every other mode.
pub(super) fn substitution_response(mode: &OperationFixture) -> Option<Value> {
    let resolved = |entry: &PackageContextEntry, version: &str| json!([{"entry": entry_json(entry), "package": served(version)}]);
    let exact = exact_entry("1.0.3");
    let body = match mode {
        OperationFixture::NamedSubstitution => {
            resolution(&resolved(&exact, "1.0.2"), &json!([]), None)
        }
        OperationFixture::UnnamedSubstitution => {
            resolution(&json!([]), &json!([served("1.0.2")]), None)
        }
        OperationFixture::SubstitutionAtRequestedVersion => {
            resolution(&resolved(&exact, "1.0.3"), &json!([]), None)
        }
        OperationFixture::RequirementOutsideRange => {
            let requirement = requirement_entry();
            let warnings = json!([warning_json(RANGE, "5.9.3")]);
            resolution(&resolved(&requirement, "5.9.3"), &json!([]), Some(warnings))
        }
        _ => return None,
    };
    Some(body)
}

fn decoded(mut body: Value) -> ContextResponse {
    body["bounds"] = serde_json::from_str(&capabilities_json()).expect("capabilities fixture JSON");
    serde_json::from_value(body).expect("resolution fixture")
}

/// An exact entry answered at the nearest collected release names the served version beside
/// the requested entry, and the client hands the substitution to its caller.
#[tokio::test]
async fn test_fixture_resolution_accepts_a_named_substitution() {
    let (_server, client) = operation_client(OperationFixture::NamedSubstitution).await;
    let request = ContextRequest {
        entries: vec![exact_entry("1.0.3")],
    };
    let resolution = client
        .resolve_package_context(&request)
        .await
        .unwrap_or_else(|error| panic!("named substitution: {error:?}"));
    assert_eq!(
        resolution.substitutions(),
        [Substitution {
            requested: exact_entry("1.0.3"),
            served: served("1.0.2"),
        }]
    );

    let (_server, client) = operation_client(OperationFixture::Valid).await;
    let resolution = client
        .resolve_package_context(&resolution_request())
        .await
        .unwrap_or_else(|error| panic!("requirement resolution: {error:?}"));
    assert!(resolution.substitutions().is_empty());
}

#[tokio::test]
async fn test_fixture_resolution_refuses_an_unnamed_substitution() {
    let request = ContextRequest {
        entries: vec![exact_entry("1.0.3")],
    };
    let cases = [
        (
            OperationFixture::UnnamedSubstitution,
            "resolution_accounting",
        ),
        (
            OperationFixture::SubstitutionAtRequestedVersion,
            "resolved_requirement",
        ),
    ];
    for (mode, field) in cases {
        let (_server, client) = operation_client(mode).await;
        assert_registered_field(
            &client
                .resolve_package_context(&request)
                .await
                .expect_err("registered refusal"),
            "rift.client.response_invalid",
            field,
        );
    }
}

/// A requirement answered outside its range carries `requirement_unsatisfied`, and the client
/// hands it to its caller as a substitution beside the exact ones.
#[tokio::test]
async fn test_fixture_resolution_names_a_requirement_answered_outside_its_range() {
    let (_server, client) = operation_client(OperationFixture::RequirementOutsideRange).await;
    let request = ContextRequest {
        entries: vec![requirement_entry()],
    };
    let resolution = client
        .resolve_package_context(&request)
        .await
        .unwrap_or_else(|error| panic!("requirement outside its range: {error:?}"));
    assert_eq!(
        resolution.substitutions(),
        [Substitution {
            requested: requirement_entry(),
            served: served("5.9.3"),
        }]
    );
}

#[test]
fn test_a_requirement_resolved_in_its_range_names_no_substitution() {
    let requirement = requirement_entry();
    let resolved = json!([{"entry": entry_json(&requirement), "package": served("5.7.9")}]);
    let body = resolution(&resolved, &json!([]), None);
    let request = ContextRequest {
        entries: vec![requirement],
    };
    let response = decoded(body);
    validate_resolution_response(&request, &response).expect("validation accepted");
    assert!(response.substitutions().is_empty());
}

#[test]
fn test_resolution_refuses_a_warning_naming_no_answered_requirement() {
    let requirement = requirement_entry();
    let exact = exact_entry("1.0.3");
    let request = ContextRequest {
        entries: vec![requirement.clone(), exact.clone()],
    };
    let resolved = json!([
        {"entry": entry_json(&requirement), "package": served("5.9.3")},
        {"entry": entry_json(&exact), "package": served("1.0.2")}
    ]);
    let cases = [
        (
            "another served version",
            json!([warning_json(RANGE, "5.9.2")]),
        ),
        ("an exact entry", json!([warning_json("1.0.3", "1.0.2")])),
        (
            "the same requirement twice",
            json!([warning_json(RANGE, "5.9.3"), warning_json(RANGE, "5.9.3")]),
        ),
        ("no detail", json!([{"code": "requirement_unsatisfied"}])),
    ];
    for (case, warnings) in cases {
        let response = decoded(resolution(&resolved, &json!([]), Some(warnings)));
        assert_registered_field(
            &validate_resolution_response(&request, &response).expect_err(case),
            "rift.client.response_invalid",
            "resolution_warning",
        );
    }

    let future = json!([{"code": "future_code", "detail": "cargo/demo 1.0.3 answered by 1.0.2"}]);
    let response = decoded(resolution(&resolved, &json!([]), Some(future)));
    validate_resolution_response(&request, &response).expect("validation accepted");
    assert_eq!(
        response
            .warnings
            .as_deref()
            .map(|warnings| &warnings[0].code),
        Some(&WarningCode::Unknown)
    );
    assert_eq!(
        response.substitutions(),
        [Substitution {
            requested: exact,
            served: served("1.0.2"),
        }],
        "an unknown code names no substitution"
    );
}

#[test]
fn test_resolution_refuses_warnings_past_the_entry_bound() {
    let requirement = requirement_entry();
    let request = ContextRequest {
        entries: vec![requirement.clone()],
    };
    let resolved = json!([{"entry": entry_json(&requirement), "package": served("5.9.3")}]);
    let unknown = json!({"code": "unknown"});
    let past_the_bound = [
        Value::Array(vec![unknown; DEPENDENCY_ENTRIES_MAX + 1]),
        json!([{"code": "unknown", "detail": ""}]),
        json!([{"code": "unknown", "detail": "x".repeat(WARNING_DETAIL_CHARS_MAX + 1)}]),
    ];
    for warnings in past_the_bound {
        let response = decoded(resolution(&resolved, &json!([]), Some(warnings)));
        assert_registered_field(
            &validate_resolution_response(&request, &response).expect_err("registered refusal"),
            "rift.client.response_invalid",
            "warnings",
        );
    }
    let at_the_bound = json!([{"code": "unknown", "detail": "x".repeat(WARNING_DETAIL_CHARS_MAX)}]);
    let response = decoded(resolution(&resolved, &json!([]), Some(at_the_bound)));
    validate_resolution_response(&request, &response).expect("validation accepted");
}

/// A resolved entry names one selector, as a requested entry does: an answer whose entry
/// carries both a version and a requirement, or neither, answers no entry the request sent.
#[test]
fn test_resolution_refuses_a_resolved_entry_with_both_selectors_or_neither() {
    let requirement = requirement_entry();
    let request = ContextRequest {
        entries: vec![requirement.clone()],
    };
    let both = PackageContextEntry {
        version: Some("5.7.2".to_owned()),
        ..requirement.clone()
    };
    let neither = PackageContextEntry {
        requirement: None,
        ..requirement
    };
    for entry in [both, neither] {
        let resolved = json!([{"entry": entry_json(&entry), "package": served("5.7.2")}]);
        let response = decoded(resolution(&resolved, &json!([]), None));
        assert_registered_field(
            &validate_resolution_response(&request, &response).expect_err("registered refusal"),
            "rift.client.response_invalid",
            "resolved_requirement",
        );
    }
}

/// A warning detail meets its character bound while the exact package owner is refused.
#[test]
fn test_warning_detail_bound_does_not_admit_invalid_package_owner() {
    let requirement = PackageContextEntry {
        availability: PackageAvailability::Canonical,
        manager: "m".repeat(PACKAGE_MANAGER_CHARS_MAX),
        registry: Some("registry.example".to_owned()),
        name: "\u{e9}".repeat(PACKAGE_NAME_CHARS_MAX),
        requirement: Some("r".repeat(PACKAGE_VERSION_CHARS_MAX)),
        version: None,
    };
    let package = PackageIdentity {
        manager: requirement.manager.clone(),
        registry: "registry.example".to_owned(),
        name: requirement.name.clone(),
        version: "v".repeat(PACKAGE_VERSION_CHARS_MAX),
    };
    let detail = format!(
        "{}/{} {}{ANSWERED_BY}{}",
        requirement.manager,
        requirement.name,
        "r".repeat(PACKAGE_VERSION_CHARS_MAX),
        package.version
    );
    assert_eq!(detail.chars().count(), WARNING_DETAIL_CHARS_MAX);
    assert!(
        detail.len() > WARNING_DETAIL_CHARS_MAX,
        "the name is multi-byte"
    );
    let resolved = json!([{"entry": entry_json(&requirement), "package": package}]);
    let warnings = json!([{"code": "requirement_unsatisfied", "detail": detail}]);
    let response = decoded(resolution(&resolved, &json!([]), Some(warnings)));
    let request = ContextRequest {
        entries: vec![requirement.clone()],
    };
    validate_resolution_request(&request).expect("validation accepted");
    assert_registered_field(
        &validate_packages(std::slice::from_ref(&package)).expect_err("registered refusal"),
        "rift.client.request_invalid",
        "package",
    );
    validate_resolution_warnings(&response).expect("validation accepted");
    assert_registered_field(
        &validate_resolution_response(&request, &response).expect_err("registered refusal"),
        "rift.client.response_invalid",
        "package",
    );
}

/// The manager, name, and version of one package, at their character bounds.
struct PackageFields {
    manager: String,
    name: String,
    version: String,
}

impl PackageFields {
    fn at_bound() -> Self {
        Self {
            manager: "m".repeat(PACKAGE_MANAGER_CHARS_MAX),
            name: "\u{e9}".repeat(PACKAGE_NAME_CHARS_MAX),
            version: "v".repeat(PACKAGE_VERSION_CHARS_MAX),
        }
    }

    fn entry(&self) -> PackageContextEntry {
        PackageContextEntry {
            availability: PackageAvailability::Canonical,
            manager: self.manager.clone(),
            registry: Some("registry.example".to_owned()),
            name: self.name.clone(),
            requirement: None,
            version: Some(self.version.clone()),
        }
    }

    fn identity(&self) -> PackageIdentity {
        PackageIdentity {
            manager: self.manager.clone(),
            registry: "registry.example".to_owned(),
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }
}

/// One field lengthened past its bound: the field the resolution request names, the field the
/// package identity names, and the edit.
type FieldPastItsBound = (&'static str, &'static str, fn(&mut PackageFields));

/// One character past a package field's bound is refused before transport, however few
/// bytes it takes: the bounds count characters.
#[test]
fn test_package_fields_past_their_character_bound_are_refused() {
    let at_bound = PackageFields::at_bound();
    let request = ContextRequest {
        entries: vec![at_bound.entry()],
    };
    validate_resolution_request(&request).expect("validation accepted");
    assert_registered_field(
        &validate_packages(&[at_bound.identity()]).expect_err("registered refusal"),
        "rift.client.request_invalid",
        "package",
    );

    let past: [FieldPastItsBound; 3] = [
        ("manager", "package_manager", |fields| {
            fields.manager.push('m');
        }),
        ("name", "package_name", |fields| {
            fields.name.push('\u{e9}');
        }),
        ("selector", "package_version", |fields| {
            fields.version.push('v');
        }),
    ];
    for (entry_field, package_field, lengthen) in past {
        let mut fields = PackageFields::at_bound();
        lengthen(&mut fields);
        let request = ContextRequest {
            entries: vec![fields.entry()],
        };
        assert_registered_field(
            &validate_resolution_request(&request).expect_err("registered refusal"),
            "rift.client.request_invalid",
            entry_field,
        );
        assert_registered_field(
            &validate_packages(&[fields.identity()]).expect_err("registered refusal"),
            "rift.client.request_invalid",
            package_field,
        );
    }
}

/// A resolution request carries at most the smaller of the advertised
/// `dependency_entries_max` and the compiled bound, and the client refuses a longer one
/// naming `entries`.
#[test]
fn test_resolution_entries_stop_at_the_smaller_advertised_bound() {
    let mut capabilities: ContextBounds =
        serde_json::from_str(&capabilities_json()).expect("capabilities");
    assert_eq!(
        capabilities.dependency_entries_max(),
        DEPENDENCY_ENTRIES_MAX
    );

    capabilities.bounds.dependency_entries_max = 2;
    assert_eq!(capabilities.dependency_entries_max(), 2);
    let mut request = ContextRequest {
        entries: vec![exact_entry("1.0.0"), exact_entry("1.0.1")],
    };
    validate_resolution_request_for_capabilities(&request, &capabilities)
        .expect("validation accepted");
    request.entries.push(exact_entry("1.0.2"));
    assert_registered_field(
        &validate_resolution_request_for_capabilities(&request, &capabilities)
            .expect_err("registered refusal"),
        "rift.client.request_invalid",
        "entries",
    );
}

/// One client keeps one resolution answer, so changing contexts replaces old bytes.
#[tokio::test]
async fn test_fixture_resolution_cache_holds_only_latest_context() {
    let (server, client) = operation_client(OperationFixture::EchoResolution).await;
    let first = resolution_request();
    let mut second = first.clone();
    second.entries[0].requirement = Some("^2".to_owned());

    let requests = || server.state.requests.load(Ordering::SeqCst);
    assert!(client.resolve_package_context(&first).await.is_ok());
    assert_eq!(
        requests(),
        2,
        "cold: an empty context learns the bounds, then the real one"
    );
    assert!(client.resolve_package_context(&first).await.is_ok());
    assert_eq!(requests(), 2, "the same context answers from the cache");
    assert!(client.resolve_package_context(&second).await.is_ok());
    assert_eq!(requests(), 3, "warm: one request");
    assert!(client.resolve_package_context(&first).await.is_ok());
    assert_eq!(requests(), 4, "the cache holds only the latest context");
    let cached = client.inner.context.read().await;
    assert!(cached.is_some());
}

#[test]
fn prepared_resolution_clones_share_checked_bytes_and_digest() {
    let prepared =
        PreparedContextRequest::new(resolution_request()).expect("a valid resolution request");
    let clone = prepared.clone();
    assert!(Arc::ptr_eq(&prepared.body, &clone.body));
    assert_eq!(prepared.digest, FileDigest::of(&prepared.body));
}
