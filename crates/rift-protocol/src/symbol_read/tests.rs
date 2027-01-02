use serde_json::{Value, json};

use super::{CapturedViewId, SymbolCandidatesParams, SymbolCandidatesResult, SymbolContribution};
use crate::read::{Symbol, SymbolAddress, SymbolHistory};

const ID: &str = "rift://symbol/rust/app/parser#parse";
const VIEW: &str = "local0123456789abcdef.1";
const COMMIT_REVISION: &str = "1f2080e49da12fee4431e6872630509355cd62d1";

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
        "claims.view.extra".to_owned(),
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
    both["unit"] = json!("rift://source?namespace=local&path=src/parse.rs");
    let binding: SymbolContribution = serde_json::from_value(both).expect("valid fixture");
    assert!(!binding.is_valid_for(&symbol));
}

#[test]
fn the_candidate_schema_names_packages_as_well_as_standard_libraries() {
    let schema =
        serde_json::to_value(schemars::schema_for!(SymbolCandidatesResult)).expect("schema");
    let description = schema["properties"]["library"]["description"]
        .as_str()
        .expect("library description");
    assert!(description.contains("package"), "{description}");
}

#[test]
fn candidate_answers_keep_empty_selection_and_validate_page_bounds() {
    let request: SymbolCandidatesParams =
        serde_json::from_value(json!({"fqdn": "rift://symbol/rust/app/parser#parse"}))
            .expect("request");
    let empty = SymbolCandidatesResult::source_page(&request, Vec::new());
    assert!(empty.is_valid_for_request(&request));
    let schema =
        serde_json::to_value(schemars::schema_for!(SymbolCandidatesParams)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("validator");
    assert!(validator.is_valid(&serde_json::to_value(&request).expect("request")));
    for limit in [0, 10001] {
        assert!(!validator.is_valid(&json!({"fqdn": request.fqdn, "max_results": limit})));
    }
}

const PACKAGE_ID: &str = "rift://symbol/rust/demo#run";

/// A package history listing three release edges, newest release first.
fn released_history() -> Value {
    json!({
        "symbol": PACKAGE_ID,
        "edges": [
            {"edge": "removed_in_release", "revision": "pkg:cargo/demo@2.0.0"},
            {"edge": "changed_in_release", "revision": "pkg:cargo/demo@1.1.0"},
            {"edge": "introduced_in_release", "revision": "pkg:cargo/demo@1.0.0"}
        ]
    })
}

#[test]
fn release_history_round_trips_with_its_recorded_edges() {
    let requested = SymbolAddress::parse(PACKAGE_ID).expect("valid fixture");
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
    let requested = SymbolAddress::parse(PACKAGE_ID).expect("valid fixture");
    let owner = crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "demo")
        .expect("package owner")
        .address_namespace();
    let altered = |member: &str, value: Value| {
        let mut altered = released_history();
        altered[member] = value;
        serde_json::from_value::<SymbolHistory>(altered)
            .map(|result| result.is_valid_in(&requested, &owner))
    };
    let other_owner =
        json!([{"edge": "introduced_in_release", "revision": "pkg:cargo/other@1.0.0"}]);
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
        !altered("symbol", json!("rift://symbol/rust/demo#stop")).expect("valid fixture"),
        "a history of another symbol"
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
    let project = SymbolAddress::parse(ID).expect("valid fixture");
    let mut local = released_history();
    local["symbol"] = json!(ID);
    assert!(
        !serde_json::from_value::<SymbolHistory>(local.clone())
            .expect("valid fixture")
            .is_valid_in(&project, &crate::identity::SymbolNamespace::Local)
    );
    local["edges"] = json!([]);
    assert!(
        serde_json::from_value::<SymbolHistory>(local.clone())
            .expect("valid fixture")
            .is_valid_in(&project, &crate::identity::SymbolNamespace::Local)
    );
}

#[test]
fn symbol_fqdns_name_the_refused_field_and_the_broken_rule() {
    use super::{SYMBOL_FQDNS_MAX, SymbolFqdns};
    use crate::address_list::AddressListViolation;

    #[derive(Debug, serde::Deserialize)]
    struct Selection {
        #[expect(dead_code, reason = "the test reads only refusals")]
        fqdn: SymbolFqdns,
    }

    const ID: &str = "rift://symbol/rust/app/parser#parse";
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
    let repeated = || AddressListViolation::Repeated {
        address: ID.to_owned(),
        first: 1,
        again: 2,
    };
    let many = (0..=SYMBOL_FQDNS_MAX)
        .map(|index| format!("{ID}{index}"))
        .collect::<Vec<_>>();
    for (value, violation) in [
        (json!({"fqdn": []}), AddressListViolation::Empty),
        (json!({"fqdn": [ID, ID]}), repeated()),
        (
            json!({"fqdn": many}),
            AddressListViolation::TooMany {
                max: SYMBOL_FQDNS_MAX,
            },
        ),
        (
            json!({"fqdn": [ID, "parser#parse"]}),
            AddressListViolation::Invalid {
                entry: Some(2),
                text: "parser#parse".to_owned(),
                expected: "is no symbol address of the form \
                           rift://symbol/<language>[/<module>][#<member>]"
                    .to_owned(),
            },
        ),
        (
            json!({"fqdn": "rift://symbol/rust/my app#parse"}),
            AddressListViolation::Invalid {
                entry: None,
                text: "rift://symbol/rust/my app#parse".to_owned(),
                expected: "must be written rift://symbol/rust/my%20app#parse".to_owned(),
            },
        ),
    ] {
        let (field, text) = refusal(value);
        assert_eq!(field, "fqdn");
        assert_eq!(
            text.split(" at line").next(),
            Some(violation.to_string().as_str())
        );
    }
    let id = SymbolAddress::parse(ID).expect("a symbol FQDN");
    assert_eq!(SymbolFqdns::new(vec![id.clone(), id]), Err(repeated()));
    assert_eq!(
        SymbolFqdns::new(Vec::new()),
        Err(AddressListViolation::Empty)
    );
}

#[test]
fn unavailable_reasons_name_the_failure_and_next_step() {
    use super::SymbolUnavailableReason as Reason;
    use rift_error::errors::server;

    for (reason, detail, slug, action) in [
        (
            Reason::NoResultsFound,
            "rift://symbol/rust/example_project#beacn does not exist. Closest: rift://symbol/rust/example_project#beacon",
            server::read_no_results::SLUG,
            "use one of the closest names, or search for a symbol or source",
        ),
        (
            Reason::Selection,
            "source rift://source?namespace=local&path=src/lib.rs#0-12, symbol rift://symbol/rust/example_project#beacon",
            server::read_selection::SLUG,
            "use a source returned for that symbol",
        ),
        (
            Reason::ResultBound,
            "max_results",
            server::read_result_bound::SLUG,
            "lower `max_results` and resend the request",
        ),
        (
            Reason::ExactRelease,
            "rust 1.98.0",
            server::read_exact_release::SLUG,
            "index this release or select an indexed release",
        ),
        (
            Reason::CorruptPublication,
            "invalid source range",
            server::read_corrupt_publication::SLUG,
            "report this failure through feedback",
        ),
        (
            Reason::ReadFailed,
            "index is publishing",
            server::read_unavailable::SLUG,
            "resend the same request after a short delay",
        ),
    ] {
        let request: SymbolCandidatesParams = serde_json::from_value(json!({
            "fqdn": "rift://symbol/rust/example_project#beacon",
            "source": "rift://source?namespace=local&path=src/lib.rs#0-12"
        }))
        .expect("symbol request");
        let context = super::SymbolReadErrorContext {
            release: detail.to_owned(),
            ..super::SymbolReadErrorContext::symbol(&request)
        };
        let context = super::SymbolReadErrorContext {
            detail: detail.into(),
            ..context
        };
        let error = reason.read_error("flows", &context);
        assert_eq!(error.slug(), slug, "{reason:?}");
        assert_eq!(error.action(), action, "{reason:?}");
        assert!(error.to_string().contains(detail), "{reason:?}: {error}");
    }
}

#[test]
fn read_error_keeps_each_failure_fact_separate() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason as Reason};
    let context = SymbolReadErrorContext {
        release: "rust 1.98.0".to_owned(),
        ..SymbolReadErrorContext::new("invalid source range").bounded_by("max_results")
    };
    assert!(
        Reason::CorruptPublication
            .read_error("edges", &context)
            .to_string()
            .contains("invalid source range")
    );
    assert!(
        Reason::ExactRelease
            .read_error("edges", &context)
            .to_string()
            .contains("rust 1.98.0")
    );
    assert_eq!(
        Reason::ResultBound.read_error("edges", &context).action(),
        "lower `max_results` and resend the request"
    );
}

#[test]
fn flow_selection_names_a_source_without_a_symbol() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason};
    let endpoint: crate::mcp_flows::FlowEndpoint = serde_json::from_value(json!(
        "rift://source?namespace=local&revision=1f2080e49da12fee4431e6872630509355cd62d1&path=src/lib.rs"
    ))
    .expect("source endpoint");
    let error = SymbolUnavailableReason::Selection
        .read_error("flows", &SymbolReadErrorContext::endpoint(&endpoint));
    assert!(error.to_string().contains(&format!(
        "source {}",
        endpoint.source().expect("source endpoint")
    )));
    assert_eq!(error.action(), "use a source returned for that symbol");
}

#[test]
fn a_failure_without_its_fact_names_what_the_caller_can_do() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason as Reason};
    use rift_error::errors::server;
    let context = SymbolReadErrorContext::new("publication evidence label");
    for (reason, slug) in [
        (Reason::ResultBound, server::read_internal_bound::SLUG),
        (Reason::ViewContext, server::read_selection::SLUG),
        (Reason::ViewExpired, server::read_selection::SLUG),
    ] {
        let error = reason.read_error("edges", &context);
        assert_eq!(error.slug(), slug, "{reason:?}");
        assert!(!error.action().contains("lower"), "{reason:?}");
    }
}

#[test]
fn a_page_or_page_size_of_zero_names_its_field() {
    use rift_error::errors::server;
    for (field, value, slug) in [
        ("page", 0, server::read_invalid::SLUG),
        ("max_results", 0, server::read_invalid::SLUG),
        (
            "max_results",
            super::SYMBOL_MAX_RESULTS + 1,
            server::read_limit_exceeded::SLUG,
        ),
    ] {
        let mut request: SymbolCandidatesParams =
            serde_json::from_value(json!({ "fqdn": ID })).expect("symbol request");
        request.check_page().expect("default page");
        match field {
            "page" => request.page = value,
            _ => request.max_results = value,
        }
        let error = request.check_page().expect_err("refused page");
        assert_eq!(error.slug(), slug, "{field} {value}");
        assert!(error.to_string().contains(field) || error.action().contains(field));
    }
}

#[test]
fn a_read_error_shows_a_bounded_part_of_a_long_address() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason as Reason};
    use crate::mcp_flows::FlowEndpoint;
    let long = "a".repeat(100_000);
    let symbol = format!("rift://symbol/rust/app#{long}");
    let source =
        format!("rift://source?namespace=cargo&package={long}&revision=1.0.0&path=src/lib.rs");
    let request: SymbolCandidatesParams =
        serde_json::from_value(json!({"fqdn": symbol, "source": source})).expect("request");
    let endpoints = [
        json!(symbol),
        json!(source),
        json!({"fqdn": symbol, "source": source}),
    ]
    .map(|value| serde_json::from_value::<FlowEndpoint>(value).expect("endpoint"));
    for reason in [
        Reason::NoResultsFound,
        Reason::Selection,
        Reason::ExactRelease,
        Reason::CorruptPublication,
        Reason::ReadFailed,
    ] {
        let contexts = endpoints
            .iter()
            .map(SymbolReadErrorContext::endpoint)
            .chain([SymbolReadErrorContext::symbol(&request)]);
        for context in contexts {
            let text = reason.read_error("flows", &context).to_string();
            assert!(text.len() < 1_000, "{reason:?}: {}", text.len());
        }
    }
    let error =
        Reason::NoResultsFound.read_error("edges", &SymbolReadErrorContext::symbol(&request));
    assert!(
        error.message().ends_with(&format!("{}...", &symbol[..200])),
        "{error}"
    );
}

#[test]
fn an_unindexed_release_without_a_selector_names_the_served_workspace() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason as Reason};
    use rift_error::errors::server;
    let request: SymbolCandidatesParams =
        serde_json::from_value(json!({ "fqdn": ID })).expect("request");
    for context in [
        SymbolReadErrorContext::symbol(&request),
        SymbolReadErrorContext::new("publication evidence label"),
    ] {
        let error = Reason::ExactRelease.read_error("symbols", &context);
        assert_eq!(error.slug(), server::read_exact_release::SLUG, "{error}");
        assert!(
            error.to_string().contains("release local is not indexed"),
            "{error}"
        );
    }
}

#[test]
fn an_unindexed_release_names_the_package_its_source_selects() {
    use super::{SymbolReadErrorContext, SymbolUnavailableReason as Reason};
    use rift_error::errors::server;
    for (source, release) in [
        (
            "rift://source?namespace=cargo&package=app&path=src/parser.rs",
            "release cargo app ",
        ),
        (
            "rift://source?namespace=cargo&package=app&revision=1.0.0&path=src/parser.rs",
            "release cargo app@1.0.0 ",
        ),
        (
            "rift://source?namespace=stdlib&runtime=cpython&path=os.py",
            "release stdlib cpython ",
        ),
        (
            "rift://source?namespace=local&revision=1f2080e49da12fee4431e6872630509355cd62d1&path=src/lib.rs",
            "release local@1f2080e49da12fee4431e6872630509355cd62d1 ",
        ),
    ] {
        let request: SymbolCandidatesParams =
            serde_json::from_value(json!({ "fqdn": ID, "source": source })).expect("request");
        let error =
            Reason::ExactRelease.read_error("symbols", &SymbolReadErrorContext::symbol(&request));
        assert_eq!(error.slug(), server::read_exact_release::SLUG, "{source}");
        assert!(error.to_string().contains(release), "{error}");
    }
}

/// The `symbols` arguments of `value`.
fn symbols_params(value: Value) -> crate::mcp_symbol::SymbolsParams {
    serde_json::from_value(value).expect("symbols arguments")
}

/// One read of `config#load_config`: two candidates whose sources all stand under the one
/// symbol of the answer, with no candidate and no binding.
fn load_config_reads() -> crate::mcp_symbol::SymbolCandidateReads {
    let source = |range: &str, path: &str, line: u64, language: &str| {
        json!({"uri": format!("rift://source?namespace=local&path={path}#{range}"),
            "language": language, "line": line, "visibility": "pub",
            "origin": {"location": "project", "source_kind": "authored"},
            "documentation": [{"format": "markdown", "text": "Loads the workspace configuration from `rift.toml`."}]})
    };
    let symbol = json!({"fqdn": "rift://symbol/rust/example_project/config#load_config",
        "name": "load_config", "kind": "function"});
    serde_json::from_value(json!({
        "revision": COMMIT_REVISION,
        "symbols": [{
            "fqdn": "rift://symbol/rust/example_project/config#load_config",
            "candidates": [
                {"symbol": symbol, "binding": {"module": "reader"},
                    "sources": [source("218-361", "src/config.rs", 11, "rust")]},
                {"symbol": symbol, "binding": {"module": "writer"},
                    "sources": [source("13-43", "src/config.tsx", 1, "rust:tsx")]}
            ],
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 2}
        }, {
            "fqdn": "rift://symbol/rust/docs_example#beacn",
            "candidates": [],
            "pagination": {"page": 1, "pages": 0, "max_results": 10, "total": 0},
            "closest": ["rift://symbol/rust/docs_example#beacon", "rift://symbol/rust/docs_example#data_dir"]
        }]
    }))
    .expect("candidate reads")
}

#[test]
fn symbols_answer_lists_sources_under_the_symbol_without_candidates() {
    let params = symbols_params(json!({"symbol": [
        "rift://symbol/rust/example_project/config#load_config",
        "rift://symbol/rust/docs_example#beacn"
    ]}));
    let answer = crate::mcp_symbol::SymbolsResult::present(load_config_reads(), &params);
    assert!(answer.is_valid_for_request(&params));
    let documentation = "Loads the workspace configuration from `rift.toml`.";
    assert_eq!(
        serde_json::to_value(&answer).expect("symbols answer"),
        json!({"symbols": [{
            "symbol": "rift://symbol/rust/example_project/config#load_config",
            "name": "load_config",
            "sources": [{
                "source": "rift://source?namespace=local&path=src/config.rs#218-361",
                "path": "src/config.rs", "line": 11, "kind": "function", "visibility": "pub",
                "documentation": documentation
            }, {
                "source": "rift://source?namespace=local&path=src/config.tsx#13-43",
                "path": "src/config.tsx", "line": 1, "kind": "function", "visibility": "pub",
                "dialect": "tsx", "documentation": documentation
            }],
            "page": 1, "pages": 1
        }, {
            "symbol": "rift://symbol/rust/docs_example#beacn",
            "sources": [],
            "closest": ["rift://symbol/rust/docs_example#beacon", "rift://symbol/rust/docs_example#data_dir"]
        }]})
    );
}

#[test]
fn symbols_include_selects_parts_and_defaults_to_all_three() {
    use crate::mcp_symbol::SymbolInclude;
    let all = symbols_params(json!({"symbol": "rift://symbol/rust/app#load"}));
    assert!(SymbolInclude::ALL.iter().all(|part| all.includes(*part)));
    let request = all.request(None).expect("default request");
    assert!(request.binding.is_none());
    assert!(
        request
            .include
            .contains(&super::SymbolSourceInclude::Documentation)
    );
    let edges =
        symbols_params(json!({"symbol": "rift://symbol/rust/app#load", "include": ["edges"]}));
    assert!(edges.includes(SymbolInclude::Edges));
    assert!(!edges.includes(SymbolInclude::Documentation));
    assert!(
        edges
            .request(None)
            .expect("edges request")
            .include
            .is_empty()
    );
    let params = symbols_params(json!({
        "symbol": ["rift://symbol/rust/example_project/config#load_config", "rift://symbol/rust/docs_example#beacn"],
        "include": ["preview"]
    }));
    let answer = crate::mcp_symbol::SymbolsResult::present(load_config_reads(), &params);
    assert!(
        answer.symbols[0]
            .sources
            .iter()
            .all(|source| source.documentation.is_none())
    );
    for refused in [
        json!({"symbol": "rift://symbol/rust/app#load", "include": ["edges", "edges"]}),
        json!({"symbol": "rift://symbol/rust/app#load", "include": ["signatures"]}),
        json!({"symbol": "rift://symbol/rust/app#load", "binding": {"module": "reader"}}),
    ] {
        assert!(serde_json::from_value::<crate::mcp_symbol::SymbolsParams>(refused).is_err());
    }
}
