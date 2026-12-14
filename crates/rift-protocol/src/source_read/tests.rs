use super::*;
use crate::identity::SourceNamespace;
use serde_json::json;

const PACKAGE: &str =
    "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";
const RUNTIME: &str =
    "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.9&path=Lib/pathlib.py";

fn unit(value: &str) -> SourceAddress {
    SourceAddress::parse(value).expect("canonical source fixture")
}

fn position(value: &str) -> SourcePosition {
    SourcePosition {
        unit: unit(value),
        line: 0,
        character: 0,
    }
}

fn request() -> FindDeclarationsParams {
    FindDeclarationsParams {
        position_encoding: PositionEncoding::Utf8,
        positions: vec![position(PACKAGE)],
    }
}

#[test]
fn position_selectors_accept_released_units_and_refuse_invalid_members() {
    let mut request = request();
    assert!(request.is_valid());
    request.positions = vec![position(RUNTIME)];
    assert!(request.is_valid());
    for value in [
        "rift://source?namespace=local&path=src/lib.rs",
        "rift://source?namespace=cargo&registry=crates.io&package=demo&path=src/lib.rs",
        "rift://source?namespace=stdlib&runtime=cpython&path=Lib/pathlib.py",
        "rift://source?namespace=cargo&package=demo&revision=1.0.0&path=src/lib.rs",
        "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.9&key=builtins.len",
    ] {
        request.positions = vec![position(value)];
        assert!(
            !request.is_valid(),
            "a position selects whole collected file bytes: {value}"
        );
    }
    request.positions = vec![position(&format!("{PACKAGE}#0-12"))];
    assert!(!request.is_valid(), "a position requires the whole file");
    request.positions = vec![position(
        "rift://source?namespace=git&host=github.com&repository=acme/demo&revision=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&path=src/lib.rs",
    )];
    assert!(
        request.is_valid(),
        "collected commits select immutable file bytes"
    );
    request.positions = vec![position(
        "rift://source?namespace=url&url=https://example.com/main.js",
    )];
    assert!(
        request.is_valid(),
        "a collected response selects whole source bytes"
    );
    for refused in [
        json!({"unit":RUNTIME,"revision":"3.12.9","line":0,"character":0}),
        json!({"unit":PACKAGE,"origin":{"kind":"registry","endpoint":"crates.io"},"line":0,"character":0}),
        json!({"unit":PACKAGE,"line":0,"character":0,"unknown":true}),
    ] {
        assert!(
            serde_json::from_value::<SourcePosition>(refused.clone()).is_err(),
            "{refused}"
        );
    }
}

#[test]
fn position_bounds_match_schema_and_batch_order() {
    let mut request = request();
    request.position_encoding = PositionEncoding::Utf16;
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
            ..position(PACKAGE)
        })
        .collect();
    assert!(request.is_valid());
    let mut duplicate = request.clone();
    duplicate.positions[1] = duplicate.positions[0].clone();
    assert!(!duplicate.is_valid());
    assert!(!validator.is_valid(&serde_json::to_value(&duplicate).expect("duplicate request")));
    request.positions.push(position(PACKAGE));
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
                "rift://source?namespace=pypi&registry=pypi.org&package=types-pathlib&revision=1.0.0&path=pathlib.pyi",
            ),
            position(PACKAGE),
        ],
    };
    let mut result = FindDeclarationsResult {
        results: vec![
            DeclarationPositionResult::Found {
                position: request.positions[0].clone(),
                fqdn: SymbolAddress::parse("rift://symbol/python/pathlib#Path")
                    .expect("logical symbol"),
                kind: ExactKind("class".to_owned()),
                target_source: unit(&format!("{RUNTIME}#0-20")),
                target_binding: None,
            },
            DeclarationPositionResult::Missing {
                position: request.positions[1].clone(),
            },
        ],
    };
    assert!(result.is_valid_for(&request));
    let found = |result: &mut FindDeclarationsResult, kind: &str, source: &str| {
        let DeclarationPositionResult::Found {
            kind: found_kind,
            target_source,
            ..
        } = &mut result.results[0]
        else {
            panic!("found fixture")
        };
        *found_kind = ExactKind(kind.to_owned());
        *target_source = unit(source);
    };
    found(&mut result, "9function", &format!("{RUNTIME}#0-20"));
    assert!(!result.is_valid_for(&request));
    found(
        &mut result,
        "class",
        "rift://source?namespace=pypi&registry=pypi.org&package=types-pathlib&revision=1.0.1&path=pathlib.pyi#0-20",
    );
    assert!(
        !result.is_valid_for(&request),
        "one owner must answer in its selected publication"
    );
    found(&mut result, "class", &format!("{RUNTIME}#0-20"));
    assert!(result.is_valid_for(&request));
    result.results.swap(0, 1);
    assert!(!result.is_valid_for(&request));
    result.results.swap(0, 1);
    let unknown_result = json!({"outcome":"missing","position":{"unit":PACKAGE,"line":0,"character":0},"unknown":true});
    assert!(serde_json::from_value::<DeclarationPositionResult>(unknown_result).is_err());
    let unknown = json!({"position_encoding":"utf-8","positions":[{"unit":PACKAGE,"line":0,"character":0}],"unknown":true});
    assert!(serde_json::from_value::<FindDeclarationsParams>(unknown).is_err());
    for source in [RUNTIME.to_owned(), format!("{RUNTIME}#0-0")] {
        found(&mut result, "class", &source);
        assert!(
            !result.is_valid_for(&request),
            "found requires an exact declaration source"
        );
    }
}

#[test]
fn one_batch_keeps_origins_and_releases_distinct_at_one_coordinate() {
    let public = position(PACKAGE);
    let mirror = position(&PACKAGE.replace("crates.io", "mirror.example"));
    let git = position(
        "rift://source?namespace=git&host=git.example&repository=demo&revision=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&path=src/lib.rs",
    );
    let path = position("rift://source?namespace=local&project=demo&path=src/lib.rs");
    let later = position(&PACKAGE.replace("1.0.0", "1.0.1"));
    let mut request = FindDeclarationsParams {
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
    assert_eq!(public.unit.target(), mirror.unit.target());
    assert_eq!(
        public.unit.selector("revision"),
        mirror.unit.selector("revision")
    );
    assert_ne!(
        public.unit.selector("registry"),
        mirror.unit.selector("registry")
    );
    assert_eq!(path.unit.namespace(), SourceNamespace::Local);
    assert!(
        !request.is_valid(),
        "served local files do not select a collected HTTP publication"
    );
    request.positions.remove(3);
    assert!(request.is_valid());
    let fqdn = SymbolAddress::parse("rift://symbol/rust/demo#read").expect("symbol");
    let found = |position: SourcePosition| DeclarationPositionResult::Found {
        target_source: position
            .unit
            .with_range(crate::read::TextRange { start: 0, end: 12 })
            .expect("declaration range"),
        position,
        fqdn: fqdn.clone(),
        kind: ExactKind("function".to_owned()),
        target_binding: None,
    };
    let mut result = FindDeclarationsResult {
        results: vec![found(public), found(mirror), found(git), found(later)],
    };
    assert!(result.is_valid_for(&request));
    result.results.swap(0, 1);
    assert!(!result.is_valid_for(&request));
    result.results.swap(0, 1);
    let DeclarationPositionResult::Found { target_source, .. } = &mut result.results[0] else {
        panic!("expected declaration")
    };
    *target_source = request.positions[1]
        .unit
        .with_range(crate::read::TextRange { start: 0, end: 12 })
        .expect("mirror declaration");
    assert!(!result.is_valid_for(&request));
}

#[test]
fn mixed_position_outcomes_retain_target_binding_and_request_order() {
    let mut request = request();
    request.positions.extend([
        SourcePosition {
            line: 1,
            ..position(PACKAGE)
        },
        SourcePosition {
            line: 2,
            ..position(PACKAGE)
        },
    ]);
    let binding = crate::symbol_read::SymbolBinding::new(std::collections::BTreeMap::from([(
        "artifact".to_owned(),
        "demo-1.0.0".to_owned(),
    )]))
    .expect("binding");
    let mut result = FindDeclarationsResult {
        results: vec![
            DeclarationPositionResult::Found {
                position: request.positions[0].clone(),
                fqdn: SymbolAddress::parse("rift://symbol/rust/demo#read").expect("symbol"),
                kind: ExactKind("function".to_owned()),
                target_source: unit(&format!("{PACKAGE}#0-12")),
                target_binding: Some(binding),
            },
            DeclarationPositionResult::Missing {
                position: request.positions[1].clone(),
            },
            DeclarationPositionResult::Unavailable {
                position: request.positions[2].clone(),
                reason: SymbolUnavailableReason::NoResultsFound,
            },
        ],
    };
    assert!(result.is_valid_for(&request));
    let value = serde_json::to_value(&result).expect("result JSON");
    assert_eq!(
        value["results"][0]["target_binding"]["artifact"],
        "demo-1.0.0"
    );
    assert_eq!(
        serde_json::from_value::<FindDeclarationsResult>(value).expect("typed result"),
        result
    );
    result.results.swap(1, 2);
    assert!(!result.is_valid_for(&request));
}
