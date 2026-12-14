use serde_json::{Value, json};

use super::{CapturedViewId, SymbolCandidatesParams, SymbolCandidatesResult, SymbolContribution};
use crate::read::{Symbol, SymbolFqdn, SymbolHistory};

const ID: &str = "rift://symbol/local/~/rust/app/parser/parse";
const VIEW: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const COMMIT_REVISION: &str = "rift://revision/git/1f2080e49da12fee4431e6872630509355cd62d1";

fn symbol() -> Value {
    json!({
        "fqdn": ID,
        "language": "rust",
        "name": "parse",
        "kind": "function",
        "types": [{"role": "return", "origin": "declared", "type": {"language": "rust", "source": "Result<(), Error>"}}],
        "signatures": [{"display": "fn parse()", "language": "rust"}],
        "documentation": [{"format": "markdown", "text": "Parses input."}]
    })
}

fn declaration(path: &str, signature: u64, documentation: u64) -> Value {
    json!({
        "origin": {"location": "project", "source_kind": "authored"},
        "path": path,
        "range": {"start": 0, "end": 12},
        "line": 1,
        "signature_indices": [signature],
        "type_indices": [0],
        "documentation_indices": [documentation]
    })
}

#[test]
fn candidate_requests_validate_identity_and_metadata_selection() {
    let id = "rift://symbol/rust/app/parser#parse";
    let request: SymbolCandidatesParams =
        serde_json::from_value(json!({"fqdn": id})).expect("request");
    assert_eq!(request.fqdn.as_str(), id);
    assert!(request.include.is_empty());
    assert_eq!((request.page, request.max_results), (1, 10));
    let selected: SymbolCandidatesParams =
        serde_json::from_value(json!({"fqdn": id, "include": ["documentation", "signatures"]}))
            .expect("metadata selection");
    assert_eq!(selected.include.len(), 2);
    for value in [
        json!({"fqdn": "parse"}),
        json!({"fqdn": id, "include": ["source"]}),
        json!({"fqdn": id, "unknown": true}),
        json!({}),
    ] {
        assert!(serde_json::from_value::<SymbolCandidatesParams>(value).is_err());
    }
}

#[test]
fn captured_view_requires_complete_key_and_unknown_fields_are_refused() {
    let view = CapturedViewId::parse(VIEW).expect("valid fixture");
    assert_eq!(view.as_str(), VIEW);
    let value = serde_json::to_value(&view).expect("valid fixture");
    assert_eq!(value, json!(VIEW));
    assert_eq!(
        serde_json::from_value::<CapturedViewId>(value).expect("valid fixture"),
        view
    );
    for refused in [
        String::new(),
        VIEW[..8].to_owned(),
        VIEW.to_uppercase(),
        "g".repeat(64),
        "0".repeat(65),
    ] {
        let error = CapturedViewId::parse(&refused).expect_err("invalid view key");
        assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "field" && value == "view")
        );
        assert!(serde_json::from_value::<CapturedViewId>(json!(refused)).is_err());
    }
    assert!(
        serde_json::from_value::<SymbolCandidatesParams>(
            json!({"fqdn": "rift://symbol/rust/app/parser#parse", "view": "01234567"})
        )
        .is_err()
    );
}

#[test]
fn captured_view_accepts_bounded_opaque_keys_without_claiming_authentication() {
    for key in ["claims.signature", "a_B-9.z_Y-0"] {
        let view = CapturedViewId::parse(key).expect("opaque view spelling");
        assert_eq!(view.as_str(), key);
        let encoded = serde_json::to_value(&view).expect("view encoding");
        assert_eq!(
            serde_json::from_value::<CapturedViewId>(encoded).expect("view decoding"),
            view
        );
    }
    let exact = format!("{}.s", "c".repeat(4094));
    assert_eq!(exact.len(), 4096);
    assert!(CapturedViewId::parse(&exact).is_ok());
    for refused in [
        format!("{exact}s"),
        ".signature".to_owned(),
        "claims.".to_owned(),
        "claims.signature.extra".to_owned(),
        "claims.signature=".to_owned(),
        "claims.sig nature".to_owned(),
        "claims.é".to_owned(),
    ] {
        assert!(CapturedViewId::parse(&refused).is_err());
        assert!(serde_json::from_value::<CapturedViewId>(json!(refused)).is_err());
    }
    let schema = serde_json::to_value(schemars::schema_for!(CapturedViewId)).expect("view schema");
    assert_eq!(schema["maxLength"], 4096);
    assert_eq!(schema["minLength"], 3);
}

#[test]
fn declaration_projection_references_one_object() {
    let mut value = symbol();
    value["signatures"]
        .as_array_mut()
        .expect("valid fixture")
        .push(json!({"display": "fn parse(input: &str)", "language": "rust"}));
    value["documentation"]
        .as_array_mut()
        .expect("valid fixture")
        .push(json!({"format": "markdown", "text": "Parses text."}));
    let symbol: Symbol = serde_json::from_value(value).expect("valid fixture");
    let first: SymbolContribution =
        serde_json::from_value(declaration("src/parse.rs", 0, 0)).expect("valid fixture");
    let second: SymbolContribution =
        serde_json::from_value(declaration("src/parse.pyi", 1, 1)).expect("valid fixture");
    assert!(first.is_valid_for(&symbol));
    assert!(second.is_valid_for(&symbol));
    assert_eq!(
        symbol.signatures[usize::try_from(first.signature_indices[0]).expect("valid fixture")]
            .display,
        "fn parse()"
    );
    assert_eq!(
        symbol.signatures[usize::try_from(second.signature_indices[0]).expect("valid fixture")]
            .display,
        "fn parse(input: &str)"
    );
    assert_eq!(
        symbol.documentation
            [usize::try_from(second.documentation_indices[0]).expect("valid fixture")]
        .text,
        "Parses text."
    );
    assert_ne!(first.path, second.path);
    assert_eq!(
        symbol.types[usize::try_from(first.type_indices[0]).expect("valid type index")],
        symbol.types[usize::try_from(second.type_indices[0]).expect("valid type index")]
    );

    for (field, invalid) in [
        ("signature_indices", json!([2])),
        ("signature_indices", json!([u64::MAX])),
        ("signature_indices", json!([1, 0])),
        ("signature_indices", json!([0, 0])),
        ("documentation_indices", json!([2])),
        ("type_indices", json!([1])),
        ("line", json!(0)),
        ("range", json!({"start": 13, "end": 12})),
    ] {
        let mut value = declaration("src/parse.rs", 0, 0);
        value[field] = invalid;
        let binding: SymbolContribution = serde_json::from_value(value).expect("valid fixture");
        assert!(!binding.is_valid_for(&symbol), "{field}");
    }
    let mut neither = declaration("src/parse.rs", 0, 0);
    neither
        .as_object_mut()
        .expect("valid fixture")
        .remove("path");
    let binding: SymbolContribution = serde_json::from_value(neither).expect("valid fixture");
    assert!(!binding.is_valid_for(&symbol));
    let mut both = declaration("src/parse.rs", 0, 0);
    both["unit"] = json!("rift://source/project/src/parse.rs");
    let binding: SymbolContribution = serde_json::from_value(both).expect("valid fixture");
    assert!(!binding.is_valid_for(&symbol));
}

#[test]
fn candidate_answers_keep_empty_selection_distinct_from_unavailable() {
    let request: SymbolCandidatesParams =
        serde_json::from_value(json!({"fqdn": "rift://symbol/rust/app/parser#parse"}))
            .expect("request");
    let empty = SymbolCandidatesResult::source_page(&request, Vec::new());
    assert!(empty.is_valid_for_request(&request));
    let unavailable = SymbolCandidatesResult::unavailable(
        &request,
        super::SymbolUnavailableReason::NoResultsFound,
    );
    assert!(unavailable.is_valid_for_request(&request));
    assert_ne!(empty, unavailable);
    let schema =
        serde_json::to_value(schemars::schema_for!(SymbolCandidatesParams)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("validator");
    assert!(validator.is_valid(&serde_json::to_value(&request).expect("request")));
    for limit in [0, 10001] {
        assert!(!validator.is_valid(&json!({"fqdn": request.fqdn, "max_results": limit})));
    }
}

const PACKAGE_ID: &str = "rift://symbol/cargo/demo/~/rust/demo#run";

/// A package history listing three release edges, newest release first.
fn released_history() -> Value {
    json!({
        "symbol": PACKAGE_ID,
        "edges": [
            {"edge": "removed_in_release", "revision": "rift://revision/cargo/demo@2.0.0"},
            {"edge": "changed_in_release", "revision": "rift://revision/cargo/demo@1.1.0", "change": "signature_changed"},
            {"edge": "introduced_in_release", "revision": "rift://revision/cargo/demo@1.0.0"}
        ],
        "complete": true
    })
}

#[test]
fn release_history_round_trips_with_its_recorded_edges() {
    let requested = SymbolFqdn::parse(PACKAGE_ID).expect("valid fixture");
    let found = released_history();
    let schema = serde_json::to_value(schemars::schema_for!(SymbolHistory)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    assert!(validator.is_valid(&found), "{found}");
    let result: SymbolHistory = serde_json::from_value(found.clone()).expect("valid fixture");
    assert!(result.is_valid_for(&requested));
    assert_eq!(serde_json::to_value(&result).expect("valid fixture"), found);
    let versions: Vec<_> = result
        .edges
        .iter()
        .filter_map(|edge| edge.release()?.release_version())
        .collect();
    assert_eq!(versions, ["2.0.0", "1.1.0", "1.0.0"]);
}

#[test]
fn release_history_answers_only_for_its_package_owner() {
    let requested = SymbolFqdn::parse(PACKAGE_ID).expect("valid fixture");
    let altered = |member: &str, value: Value| {
        let mut altered = released_history();
        altered[member] = value;
        serde_json::from_value::<SymbolHistory>(altered)
            .map(|result| result.is_valid_for(&requested))
    };
    let other_owner =
        json!([{"edge": "introduced_in_release", "revision": "rift://revision/cargo/other@1.0.0"}]);
    assert!(
        !altered("edges", other_owner).expect("valid fixture"),
        "a release of another owner"
    );
    let commit = json!([{"edge": "introduced_in", "commit": {
        "revision": COMMIT_REVISION,
        "path": "src/lib.rs",
        "timestamp": "2026-08-17T09:41:05+00:00",
        "author": {"name": "Alice", "email": "alice@example.com"}
    }}]);
    assert!(
        !altered("edges", commit).expect("valid fixture"),
        "a commit edge for a package"
    );
    assert!(
        !altered("symbol", json!("rift://symbol/cargo/demo/~/rust/demo#stop"))
            .expect("valid fixture"),
        "a history of another symbol"
    );
    assert!(
        !altered(
            "co_changes_truncated",
            json!({"commits_past_bound": 1, "symbols_past_bound": 0})
        )
        .expect("valid fixture"),
        "a package history counts no co-changes"
    );
    let commit_form = json!([{"edge": "introduced_in_release", "revision": COMMIT_REVISION}]);
    assert!(
        !altered("edges", commit_form).expect("valid fixture"),
        "a release edge naming a commit"
    );
    let commit_field = json!([{"edge": "introduced_in_release", "commit": COMMIT_REVISION}]);
    assert!(
        altered("edges", commit_field).is_err(),
        "a release edge carries `revision`"
    );
}

#[test]
fn a_project_history_carries_no_release_edge() {
    let project = SymbolFqdn::parse(ID).expect("valid fixture");
    let mut local = released_history();
    local["symbol"] = json!(ID);
    assert!(
        !serde_json::from_value::<SymbolHistory>(local.clone())
            .expect("valid fixture")
            .is_valid_for(&project)
    );
    local["edges"] = json!([]);
    assert!(
        serde_json::from_value::<SymbolHistory>(local.clone())
            .expect("valid fixture")
            .is_valid_for(&project)
    );
}

#[test]
fn symbol_fqdns_name_the_refused_field_and_the_broken_rule() {
    use super::{SYMBOL_FQDNS_MAX, SymbolFqdns, SymbolFqdnsViolation};

    #[derive(Debug, serde::Deserialize)]
    struct Selection {
        #[expect(dead_code, reason = "the test reads only refusals")]
        fqdn: SymbolFqdns,
    }

    const ID: &str = "rift://symbol/local/~/rust/app/parser#parse";
    let refusal = |value: Value| {
        let refused = serde_path_to_error::deserialize::<_, Selection>(value)
            .expect_err("the selection is refused");
        (refused.path().to_string(), refused.into_inner().to_string())
    };
    for value in [json!({"fqdn": 5}), json!({"fqdn": {"one": ID}})] {
        let (field, text) = refusal(value);
        assert_eq!(field, "fqdn");
        assert!(
            text.contains("a symbol FQDN or a list of distinct symbol FQDNs"),
            "{text}"
        );
        assert!(!text.contains("untagged"), "{text}");
    }
    let (field, text) = refusal(json!({"fqdn": [ID, 5]}));
    assert_eq!(field, "fqdn[1]");
    assert!(text.contains("expected a symbol FQDN"), "{text}");
    for (value, violation) in [
        (json!({"fqdn": []}), SymbolFqdnsViolation::Empty),
        (json!({"fqdn": [ID, ID]}), SymbolFqdnsViolation::Repeated),
    ] {
        let (field, text) = refusal(value);
        assert_eq!(field, "fqdn");
        assert_eq!(
            text.split(" at line").next(),
            Some(violation.to_string().as_str())
        );
    }
    let many = (0..=SYMBOL_FQDNS_MAX)
        .map(|index| format!("{ID}{index}"))
        .collect::<Vec<_>>();
    let (_, text) = refusal(json!({"fqdn": many}));
    assert!(
        text.starts_with(&SymbolFqdnsViolation::TooMany.to_string()),
        "{text}"
    );
    let id = SymbolFqdn::parse(ID).expect("a symbol FQDN");
    assert_eq!(
        SymbolFqdns::new(vec![id.clone(), id]),
        Err(SymbolFqdnsViolation::Repeated)
    );
    assert_eq!(
        SymbolFqdns::new(Vec::new()),
        Err(SymbolFqdnsViolation::Empty)
    );
}
