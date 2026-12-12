//! Behavior of the model logic this crate itself owns: documented wire
//! defaults, optional-field omission, and the cross-field schema
//! constraints. Serialization of the derived shapes is exercised by the MCP
//! server tests, not re-proven here.

use rift_protocol::error::ErrorData;
use rift_protocol::read::{
    Diagnostic, DiagnosticReliability, ResultOrder, SearchParams, SearchParamsTarget, Severity,
    SymbolInclude, SymbolLookupParams, SymbolLookupResult, SymbolSyntaxPage,
};
use rift_protocol::search::SearchResult;
use schemars::schema_for;
use serde_json::{Value, json};

type TestResult = Result<(), serde_json::Error>;

/// Recursively asserts `value` carries no `null` member and no empty array or object: the
/// wire contract states absence, never an explicit empty collection or a null.
fn assert_no_null_or_empty(value: &Value, context: &str) {
    match value {
        Value::Null => panic!("{context} must carry no null member: {value:#}"),
        Value::Array(items) => {
            assert!(
                !items.is_empty(),
                "{context} must carry no empty array: {value:#}"
            );
            for (index, item) in items.iter().enumerate() {
                assert_no_null_or_empty(item, &format!("{context}[{index}]"));
            }
        }
        Value::Object(members) => {
            assert!(
                !members.is_empty(),
                "{context} must carry no empty object: {value:#}"
            );
            for (key, item) in members {
                assert_no_null_or_empty(item, &format!("{context}.{key}"));
            }
        }
        Value::String(_) | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Every authored example on `schema` walks clean under [`assert_no_null_or_empty`].
fn assert_examples_carry_no_null_or_empty(schema: &Value, type_name: &str) {
    let examples = schema["examples"]
        .as_array()
        .unwrap_or_else(|| panic!("{type_name} must carry authored examples"));
    assert!(
        !examples.is_empty(),
        "{type_name} must carry at least one authored example"
    );
    for (index, example) in examples.iter().enumerate() {
        assert_no_null_or_empty(example, &format!("{type_name} example {index}"));
    }
}

/// Every response model's authored wire example carries no `null` member and no empty
/// array or object. A field that can legitimately be absent
/// is absent in its example, never present with an empty value.
#[test]
fn response_model_examples_carry_no_null_or_empty_collection() {
    let symbol_lookup_result =
        serde_json::to_value(schema_for!(SymbolLookupResult)).expect("symbol_lookup_result schema");
    assert_examples_carry_no_null_or_empty(&symbol_lookup_result, "SymbolLookupResult");

    let contributions_result =
        serde_json::to_value(schema_for!(SymbolSyntaxPage)).expect("contributions_result schema");
    assert_examples_carry_no_null_or_empty(&contributions_result, "SymbolSyntaxPage");

    let search_result =
        serde_json::to_value(schema_for!(SearchResult)).expect("search_result schema");
    assert_examples_carry_no_null_or_empty(&search_result, "SearchResult");
}

/// A `SymbolLookupResult`, `SymbolSyntaxPage`, and `SearchResult` each deserialize from a minimal
/// JSON that omits `warnings` entirely, filling the field with its empty default -
/// proving the serde side of the schema's `default: []` for a reader who never sends it.
#[test]
fn paginated_read_results_deserialize_with_warnings_absent() -> TestResult {
    let symbols: SymbolLookupResult = serde_json::from_value(json!({
        "hits": [],
        "pagination": {"page": 1, "pages": 0, "max_results": 10, "total": 0}
    }))?;
    assert!(symbols.warnings.is_empty());

    let contributions: SymbolSyntaxPage = serde_json::from_value(json!({
        "fqdn": "rift://symbol/local/~/rust/app/config/load_config",
        "declarations": [], "pagination":{"page":1,"pages":0,"max_results":10,"total":0},
        "revision": "rift://revision/git/1f2080e49da12fee4431e6872630509355cd62d1",
    }))?;
    assert!(contributions.warnings.is_empty());

    let search: SearchResult = serde_json::from_value(json!({
        "results": [],
        "pagination": {"page": 1, "pages": 0, "max_results": 10, "total": 0}
    }))?;
    assert!(search.warnings.is_empty());
    Ok(())
}

/// `ErrorData` deserializes with `diagnostics` and `causes` both absent, filling them with
/// their empty defaults.
#[test]
fn error_data_deserializes_with_diagnostics_and_causes_absent() -> TestResult {
    let data: ErrorData = serde_json::from_value(json!({
        "code": "internal_error",
        "message": "invariant violated",
        "retry": "never",
        "phase": "read"
    }))?;
    assert!(data.diagnostics.is_empty());
    assert!(data.causes.is_empty());
    Ok(())
}

#[test]
fn symbol_lookup_params_fill_documented_defaults() -> TestResult {
    let params: SymbolLookupParams = serde_json::from_value(json!({ "name": "ReadService" }))?;
    assert_eq!(params.include, SymbolInclude::default());
    assert_eq!(params.max_results, 10);
    Ok(())
}

/// `include: {"history": true, "documentation": true}` decodes to both members.
#[test]
fn symbol_lookup_params_include_explicit_both_carries_both_members() -> TestResult {
    let params: SymbolLookupParams = serde_json::from_value(
        json!({ "name": "ReadService", "include": {"history": true, "documentation": true} }),
    )?;
    assert_eq!(
        params.include,
        SymbolInclude {
            documentation: true,
            history: true,
        }
    );
    Ok(())
}

#[test]
fn search_params_fill_documented_defaults() -> TestResult {
    let params: SearchParams = serde_json::from_value(json!({ "query": "ReadService" }))?;
    assert_eq!(params.target, SearchParamsTarget::All);
    assert_eq!(params.order, ResultOrder::Relevance);
    Ok(())
}

#[test]
fn diagnostic_omits_absent_code_span_and_language() -> TestResult {
    let minimal = json!({
        "severity": "error",
        "message": "mismatched types",
        "reliability": "reliable",
        "continuation": "unknown"
    });
    let diagnostic: Diagnostic = serde_json::from_value(minimal.clone())?;
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.code, None);
    assert_eq!(diagnostic.span, None);
    assert_eq!(diagnostic.language, None);
    assert_eq!(diagnostic.reliability, DiagnosticReliability::Reliable);
    assert!(diagnostic.related.is_empty());
    assert!(diagnostic.tags.is_empty());
    assert!(diagnostic.extensions.is_empty());
    assert_eq!(
        serde_json::to_value(&diagnostic)?,
        minimal,
        "absent optional members and empty collections must stay off the wire"
    );
    Ok(())
}

#[test]
fn schema_constraints_land_on_their_models() {
    let symbol_lookup_hit = serde_json::to_value(schema_for!(rift_protocol::read::SymbolLookupHit))
        .expect("hit schema");
    assert_eq!(
        symbol_lookup_hit["allOf"][0]["oneOf"],
        json!([{ "required": ["path"] }, { "required": ["unit"] }])
    );

    let hit =
        serde_json::to_value(schema_for!(rift_protocol::read::SearchHit)).expect("hit schema");
    assert_eq!(
        hit["allOf"][0]["oneOf"][0]["required"],
        json!(["range", "line"])
    );
    assert_eq!(
        hit["allOf"][1]["then"]["required"],
        json!(["range", "line"])
    );
}

#[test]
fn paging_schemas_pin_defaults_and_maximums_to_the_model_constants() {
    fn check<T: schemars::JsonSchema>(maximum: u64) {
        let schema = serde_json::to_value(schemars::schema_for!(T)).expect("paging schema");
        assert_eq!(
            schema["properties"]["page"]["minimum"],
            serde_json::json!(1)
        );
        assert_eq!(
            schema["properties"]["page"]["default"],
            serde_json::json!(rift_protocol::read::PAGE_DEFAULT)
        );
        assert_eq!(
            schema["properties"]["max_results"]["minimum"],
            serde_json::json!(1)
        );
        assert_eq!(
            schema["properties"]["max_results"]["default"],
            serde_json::json!(rift_protocol::read::MAX_RESULTS_DEFAULT)
        );
        assert_eq!(
            schema["properties"]["max_results"]["maximum"],
            serde_json::json!(maximum)
        );
    }
    check::<rift_protocol::query::QueryParams>(rift_protocol::query::QUERY_MAX_RESULTS);
    check::<rift_protocol::symbol_read::ExactSymbolParams>(
        rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
    );
    check::<rift_protocol::read::SymbolSyntaxParams>(rift_protocol::read::SYNTAX_MAX_RESULTS);
    check::<rift_protocol::read::GlobalPageParams>(rift_protocol::read::GLOBAL_MAX_RESULTS);
}
