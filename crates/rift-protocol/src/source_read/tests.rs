use super::*;
use serde_json::json;

const PACKAGE: &str = "rift://source/cargo/demo/~/src/lib.rs";
const PACKAGE_RELEASE: &str = "rift://revision/cargo/demo@1.0.0";
const PROJECT: &str = "rift://source/project/src/lib.rs";
const RUNTIME: &str = "rift://source/stdlib/cpython/~/Lib/pathlib.py";
const RUNTIME_RELEASE: &str = "rift://revision/stdlib/cpython@3.12.9";

fn unit(value: &str) -> SourceUnitId {
    SourceUnitId::parse(value).expect("canonical source fixture")
}

fn revision(value: &str) -> Revision {
    Revision::parse(value).expect("release fixture")
}

fn request() -> FindDeclarationsParams {
    FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf8,
        positions: vec![position(PACKAGE, PACKAGE_RELEASE)],
    }
}

fn registry_origin(endpoint: &str) -> ReleaseOrigin {
    ReleaseOrigin::from(crate::identity::Registry::parse(endpoint).expect("registry origin"))
}

fn position(value: &str, release: &str) -> SourcePosition {
    let (namespace, _) =
        crate::identity::parse_source_unit_identity(value).expect("source fixture");
    let origin = match namespace {
        Some(SymbolNamespace::Package { manager, .. }) => {
            crate::identity::Registry::default_for(&manager).map(ReleaseOrigin::from)
        }
        _ => None,
    };
    SourcePosition {
        unit: unit(value),
        revision: Some(revision(release)),
        origin,
        line: 0,
        character: 0,
    }
}

#[test]
fn position_selectors_accept_released_units_and_refuse_legacy_owners() {
    let mut request = request();
    assert!(request.is_valid());
    request.positions = vec![position(RUNTIME, RUNTIME_RELEASE)];
    assert!(request.is_valid());
    for (unit, release) in [
        (PROJECT, PACKAGE_RELEASE),
        (RUNTIME, PACKAGE_RELEASE),
        (PACKAGE, "rift://revision/cargo/other@1.0.0"),
    ] {
        request.positions = vec![position(unit, release)];
        assert!(
            !request.is_valid(),
            "a position names a release of its unit's owner: {unit} at {release}"
        );
    }
    request.positions = vec![SourcePosition {
        revision: None,
        ..position(PACKAGE, PACKAGE_RELEASE)
    }];
    assert!(!request.is_valid(), "a released unit names its release");
    request.positions = vec![SourcePosition {
        revision: None,
        ..position(PROJECT, PACKAGE_RELEASE)
    }];
    assert!(request.is_valid(), "a unit no release owns names none");
    for refused in [
        json!({"unit":"rift://source/stdlib/cpython@3.12.9/~/pathlib.py","revision":RUNTIME_RELEASE,"line":0,"character":0}),
        json!({"unit":PACKAGE,"revision":PACKAGE_RELEASE,"line":0,"character":0,"name":"beacon"}),
    ] {
        assert!(
            serde_json::from_value::<SourcePosition>(refused.clone()).is_err(),
            "{refused}"
        );
    }
}

#[test]
fn position_bounds_match_schema_and_batch_order() {
    let mut request = FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf16,
        positions: vec![position(PACKAGE, PACKAGE_RELEASE)],
    };
    request.positions[0].line = SOURCE_POSITION_MAX;
    request.positions[0].character = SOURCE_POSITION_MAX;
    assert!(request.is_valid());
    let schema = schemars::schema_for!(FindDeclarationsParams);
    let validator = jsonschema::validator_for(&serde_json::to_value(schema).expect("schema"))
        .expect("validator");
    assert!(validator.is_valid(&serde_json::to_value(&request).expect("request")));
    request.positions[0].line += 1;
    assert!(!request.is_valid());
    assert!(!validator.is_valid(&serde_json::to_value(&request).expect("request")));
    request.positions = (0..SOURCE_POSITIONS_MAX)
        .map(|index| SourcePosition {
            character: u64::try_from(index).expect("bounded coordinate"),
            ..position(PACKAGE, PACKAGE_RELEASE)
        })
        .collect();
    assert!(request.is_valid());
    let mut duplicate = request.clone();
    duplicate.positions[1] = duplicate.positions[0].clone();
    assert!(!duplicate.is_valid());
    assert!(!validator.is_valid(&serde_json::to_value(&duplicate).expect("duplicate request")));
    request.positions.push(position(PACKAGE, PACKAGE_RELEASE));
    assert!(!request.is_valid());
    request.positions.clear();
    assert!(!request.is_valid());
}

#[test]
fn position_results_keep_order_without_conflating_physical_and_logical_owner() {
    let request = FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf8,
        positions: vec![
            position(
                "rift://source/pypi/types-pathlib/~/pathlib.pyi",
                "rift://revision/pypi/types-pathlib@1.0.0",
            ),
            position(PACKAGE, PACKAGE_RELEASE),
        ],
    };
    let mut result = FindDeclarationsResult {
        results: vec![
            DeclarationPositionResult::Found {
                position: request.positions[0].clone(),
                fqdn: SymbolFqdn::parse("rift://symbol/stdlib/cpython/~/python/pathlib#Path")
                    .expect("runtime symbol"),
                kind: ExactKind("class".to_owned()),
                revision: revision(RUNTIME_RELEASE),
                target_facet: None,
                origin: None,
            },
            DeclarationPositionResult::Missing {
                position: request.positions[1].clone(),
            },
        ],
        warnings: Vec::new(),
    };
    assert!(result.is_valid_for(&request));
    let found = |result: &mut FindDeclarationsResult, kind: &str, release: &str| {
        let DeclarationPositionResult::Found {
            kind: found_kind,
            revision: found_revision,
            ..
        } = &mut result.results[0]
        else {
            panic!("found fixture")
        };
        *found_kind = ExactKind(kind.to_owned());
        *found_revision = revision(release);
    };
    found(&mut result, "9function", RUNTIME_RELEASE);
    assert!(!result.is_valid_for(&request));
    found(
        &mut result,
        "class",
        "rift://revision/pypi/types-pathlib@1.0.0",
    );
    assert!(
        !result.is_valid_for(&request),
        "the answered revision is a release of the declaration's own owner"
    );
    found(&mut result, "class", RUNTIME_RELEASE);
    assert!(result.is_valid_for(&request));
    result.results.swap(0, 1);
    assert!(!result.is_valid_for(&request));
    result.results.swap(0, 1);
    let legacy = json!({"outcome":"found","position":{"unit":PACKAGE,"revision":PACKAGE_RELEASE,"line":0,"character":0},"fqdn":"rift://symbol/rust/src/lib.rs/beacon#","kind":"function","revision":PACKAGE_RELEASE});
    assert!(serde_json::from_value::<DeclarationPositionResult>(legacy).is_err());
    let viewed = json!({"outcome":"missing","position":{"unit":PACKAGE,"revision":PACKAGE_RELEASE,"line":0,"character":0},"view":{"id":"payload.signature","expires_at":"2026-10-10T03:00:00Z"}});
    assert!(serde_json::from_value::<DeclarationPositionResult>(viewed).is_err());
    let request_view = json!({"position_encoding":"utf-8","positions":[{"unit":PACKAGE,"revision":PACKAGE_RELEASE,"line":0,"character":0}],"view":"payload.signature"});
    assert!(serde_json::from_value::<FindDeclarationsParams>(request_view).is_err());
}

#[test]
fn one_batch_keeps_origins_and_releases_distinct_at_one_coordinate() {
    let public = position(PACKAGE, PACKAGE_RELEASE);
    let mirror = SourcePosition {
        origin: Some(registry_origin("mirror.example")),
        ..public.clone()
    };
    let git = SourcePosition {
        origin: Some(ReleaseOrigin::Git {
            url: "https://git.example/demo".into(),
            commit: "a1b2c3d4".repeat(5),
        }),
        ..public.clone()
    };
    let path = SourcePosition {
        origin: Some(ReleaseOrigin::Path {
            path: "/development/demo".into(),
        }),
        ..public.clone()
    };
    let later = SourcePosition {
        revision: Some(revision("rift://revision/cargo/demo@1.0.1")),
        ..public.clone()
    };
    let request = FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf8,
        positions: vec![
            public.clone(),
            mirror.clone(),
            git.clone(),
            path.clone(),
            later.clone(),
        ],
    };
    assert_eq!(
        serde_json::from_value::<FindDeclarationsParams>(
            serde_json::to_value(&request).expect("position request JSON")
        )
        .expect("typed position request"),
        request
    );
    assert_eq!(public.unit, mirror.unit);
    assert_eq!(public.revision, mirror.revision);
    assert_ne!(public.origin, mirror.origin);
    assert!(request.is_valid());
    let fqdn = SymbolFqdn::parse("rift://symbol/cargo/demo/~/rust/demo#read").expect("symbol");
    let found = |position: SourcePosition| DeclarationPositionResult::Found {
        target_facet: None,
        origin: position.origin.clone(),
        revision: position.revision.clone().expect("released position"),
        position,
        fqdn: fqdn.clone(),
        kind: ExactKind("function".to_owned()),
    };
    let mut result = FindDeclarationsResult {
        results: vec![
            found(public),
            found(mirror),
            found(git),
            found(path),
            found(later),
        ],
        warnings: Vec::new(),
    };
    assert!(result.is_valid_for(&request));
    result.results.swap(0, 1);
    assert!(!result.is_valid_for(&request));
    result.results.swap(0, 1);
    let DeclarationPositionResult::Found { origin, .. } = &mut result.results[0] else {
        panic!("expected declaration");
    };
    *origin = request.positions[1].origin.clone();
    assert!(!result.is_valid_for(&request));
}
