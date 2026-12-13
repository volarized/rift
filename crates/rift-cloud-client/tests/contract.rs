//! Contract checks for the published global package API.

use std::error::Error;
use std::fs;
use std::path::PathBuf;

use rift_cloud_client::contract::{self, ContractError};
use rift_cloud_client::search::PackageSearchPage;
use rift_cloud_client::{ContextResponse, PackagePatternPage, PackageSearchCandidate, Stats};
use rift_protocol::read::SEARCH_PATTERN_CHARS_MAX;
use serde_json::{Map, Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn contract() -> Value {
    contract::document()
}

fn write_contract(document: &Value) -> TestResult<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("global-api.openapi.json");
    fs::write(&path, serde_json::to_vec_pretty(document)?)?;
    Ok((directory, path))
}

fn assert_invalid(document: &Value, rule: &str) -> TestResult {
    let (_directory, path) = write_contract(document)?;
    let error = contract::validate(&path).expect_err("changed contract must fail");
    assert!(error.source().is_none());
    let ContractError::Invalid {
        rule: actual_rule, ..
    } = &error
    else {
        panic!("expected Invalid, got {error:?}");
    };
    assert!(actual_rule.contains(rule), "{actual_rule}");
    assert!(error.to_string().contains("fails contract validation"));
    Ok(())
}

#[test]
fn generated_contract_is_valid() -> TestResult {
    let (_directory, path) = write_contract(&contract())?;
    contract::validate(&path)?;
    Ok(())
}

/// Every schema `pattern` compiles in the two dialects that read it: the ECMA-262 regular
/// expressions a JSON Schema validator runs, and the `regex` crate the client generator
/// compiles, which has no lookahead. A lookahead the validator accepts fails the contract.
#[test]
fn every_schema_pattern_compiles_for_the_validator_and_the_generator() -> TestResult {
    let document = contract();
    let mut pending = vec![&document];
    let mut patterns = Vec::new();
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(members) => {
                if let Some(Value::String(pattern)) = members.get("pattern") {
                    patterns.push(pattern.clone());
                }
                pending.extend(
                    members
                        .iter()
                        .filter(|(member, _)| member.as_str() != "examples")
                        .map(|(_, value)| value),
                );
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    let project_path = &document["components"]["schemas"]["ProjectPath"]["pattern"];
    assert!(
        patterns.iter().any(|pattern| project_path == pattern),
        "the project path pattern is among them: {patterns:#?}"
    );
    for pattern in &patterns {
        jsonschema::validator_for(&json!({ "type": "string", "pattern": pattern }))
            .map_err(|error| format!("{pattern}: {error}"))?;
        regex::Regex::new(pattern).map_err(|error| format!("{pattern}: {error}"))?;
    }

    let mut document = contract();
    document["components"]["schemas"]["ProjectPath"]["pattern"] = json!(r"^(?!\.rift)[a-z]*$");
    assert_invalid(&document, "must compile under the `regex` crate")?;
    Ok(())
}

#[test]
fn missing_and_malformed_contracts_keep_their_sources() -> TestResult {
    let directory = tempfile::tempdir()?;
    let missing = directory.path().join("missing.json");
    let error = contract::validate(&missing).expect_err("missing contract must fail");
    assert!(matches!(error, ContractError::Read { .. }));
    assert!(error.source().is_some());
    assert!(error.to_string().starts_with("cannot read `"));

    let malformed = directory.path().join("malformed.json");
    fs::write(&malformed, "{")?;
    let error = contract::validate(&malformed).expect_err("malformed contract must fail");
    assert!(matches!(error, ContractError::Parse { .. }));
    assert!(error.source().is_some());
    assert!(error.to_string().starts_with("cannot parse `"));
    Ok(())
}

#[test]
fn fixed_surface_changes_fail_validation() -> TestResult {
    let mut document = contract();
    document["openapi"] = json!("3.0.4");
    assert_invalid(&document, "OpenAPI version")?;

    let mut document = contract();
    document["paths"]
        .as_object_mut()
        .ok_or("paths must be an object")?
        .remove("/v1/symbols");
    assert_invalid(&document, "paths differ")?;

    let mut document = contract();
    document["paths"]["/v1/search"]["post"]["operationId"] = json!("search");
    assert_invalid(&document, "operationId")?;

    let mut document = contract();
    document["paths"]["/v1/search"]["post"]["security"] = json!([]);
    assert_invalid(&document, "optional bearer authentication")?;

    let mut document = contract();
    document["servers"] = json!([{"url": "https://example.com/rift/rest"}]);
    assert_invalid(&document, "`servers` must stay absent")?;
    Ok(())
}

#[test]
fn request_and_response_changes_fail_validation() -> TestResult {
    let mut document = contract();
    document["paths"]["/v1/stats"]["get"]["requestBody"] =
        document["paths"]["/v1/search"]["post"]["requestBody"].clone();
    assert_invalid(&document, "must not declare a request body")?;

    let mut document = contract();
    document["paths"]["/v1/context"]["post"]["requestBody"]["required"] = json!(false);
    assert_invalid(&document, "request body must be required")?;

    let mut document = contract();
    document["paths"]["/v1/search"]["post"]["responses"]
        .as_object_mut()
        .ok_or("responses must be an object")?
        .remove("504");
    assert_invalid(&document, "response statuses differ")?;

    let mut document = contract();
    document["paths"]["/v1/search"]["post"]["responses"]["400"]["content"] =
        json!({"application/json": {}});
    assert_invalid(&document, "application/problem+json")?;

    let mut document = contract();
    document["paths"]["/v1/context"]["post"]["requestBody"]["content"] =
        json!({"application/problem+json": {}});
    assert_invalid(
        &document,
        "request body must declare only `application/json`",
    )?;
    Ok(())
}

#[test]
fn bound_and_shared_schema_changes_fail_validation() -> TestResult {
    let mut document = contract();
    document["components"]["parameters"]["MaxResults"]["schema"]["maximum"] = json!(201);
    assert_invalid(&document, "MaxResults/schema/maximum")?;

    let mut document = contract();
    document["components"]["parameters"]["MaxResults"]["schema"]["default"] = json!(101);
    assert_invalid(&document, "MaxResults/schema/default")?;

    let mut document = contract();
    document["components"]["schemas"]["ReadBounds"]["properties"]["page_limit_max"]["maximum"] =
        json!(200);
    assert_invalid(&document, "ReadBounds/properties/page_limit_max/maximum")?;

    let mut document = contract();
    document["components"]["schemas"]["ExactSymbolResult"]["oneOf"][0]["properties"]["declarations"]
        ["maxItems"] = json!(200);
    assert_invalid(&document, "ExactSymbolResult/found/declarations/maxItems")?;

    let mut document = contract();
    document["components"]["schemas"]["ExactSymbolsParams"]["properties"]["max_results"]["maximum"] =
        json!(200);
    assert_invalid(&document, "ExactSymbolsParams/max_results/maximum")?;

    let mut document = contract();
    document["components"]["schemas"]["PackagePatternRequest"]["properties"]["pattern"]["maxLength"] =
        json!(4096);
    assert_invalid(
        &document,
        "PackagePatternRequest/properties/pattern/maxLength",
    )?;

    let mut document = contract();
    document["paths"]["/v1/search"]["post"]["x-rift-page-files-max"] = json!(2000);
    assert_invalid(&document, "x-rift-page-files-max")?;

    let mut document = contract();
    document["components"]["schemas"]["FindDeclarationsParams"]["properties"]["positions"]["maxItems"] =
        json!(10000);
    assert_invalid(
        &document,
        "FindDeclarationsParams/properties/positions/maxItems",
    )?;

    let mut document = contract();
    document["components"]["schemas"]["SourcePosition"]["properties"]["character"]["maximum"] =
        json!(65535);
    assert_invalid(&document, "SourcePosition/properties/character/maximum")?;

    let mut document = contract();
    document["components"]["schemas"]["PackageIdentity"]["properties"]["name"]["maxLength"] =
        json!(4095);
    assert_invalid(&document, "PackageIdentity")?;

    let mut document = contract();
    document["components"]["schemas"]["Warning"]["properties"]["detail"]["maxLength"] = json!(1024);
    assert_invalid(&document, "Warning/properties/detail/maxLength")?;

    // A longer requirement makes a longer `requirement_unsatisfied` detail than the warning
    // bound holds.
    let mut document = contract();
    document["components"]["schemas"]["PackageContextEntry"]["properties"]["requirement"]["maxLength"] =
        json!(8192);
    assert_invalid(&document, "Warning/properties/detail/maxLength")?;
    Ok(())
}

/// The contract bounds a package `pattern` by the search pattern bound the local server
/// enforces, and both count characters.
#[test]
fn the_pattern_max_length_is_the_search_pattern_bound() -> TestResult {
    let document = contract();
    let request = &document["components"]["schemas"]["PackagePatternRequest"];
    let max_length = &request["properties"]["pattern"]["maxLength"];
    assert_eq!(
        max_length.as_u64(),
        Some(u64::try_from(SEARCH_PATTERN_CHARS_MAX)?),
        "{max_length}"
    );
    Ok(())
}

/// The contract states the source bound a source read stops at and the result count bound the
/// client enforces, and a drift in either fails validation.
#[test]
fn the_source_read_bounds_are_the_ones_the_client_enforces() -> TestResult {
    let mut document = contract();
    document["paths"]["/v1/sources"]["post"]["x-rift-page-source-bytes-max"] = json!(2_097_152);
    assert_invalid(&document, "x-rift-page-source-bytes-max")?;

    let mut document = contract();
    document["components"]["schemas"]["ExactSymbolsParams"]["properties"]["max_results"]["maximum"] =
        json!(99);
    assert_invalid(&document, "ExactSymbolsParams/max_results/maximum")?;

    let mut document = contract();
    document["paths"]["/v1/sources"]["post"]["requestBody"]["content"]["application/json"]["schema"] =
        json!({"$ref": "#/components/schemas/ExactSymbolsParams"});
    assert_invalid(
        &document,
        "POST /v1/sources request must use the shared source models",
    )?;

    let mut document = contract();
    document["paths"]["/v1/sources"]["post"]["responses"]["200"]["content"]["application/json"]["schema"] =
        json!({"$ref": "#/components/schemas/ExactSymbolResult"});
    assert_invalid(
        &document,
        "POST /v1/sources response must use the shared source models",
    )?;

    let mut document = contract();
    document["paths"]["/v1/sources"]["post"]["parameters"] = json!([]);
    assert_invalid(
        &document,
        "POST /v1/sources must not declare query selectors",
    )?;
    Ok(())
}

/// An optional property accepting `null` fails validation, in a shared schema and in one the
/// contract alone defines: the service omits an absent field.
#[test]
fn an_optional_property_accepting_null_fails_validation() -> TestResult {
    let mut document = contract();
    document["components"]["schemas"]["PackageSearchPage"]["properties"]["documentation_revision"]
        ["type"] = json!(["string", "null"]);
    assert_invalid(&document, "schema `PackageSearchPage` accepts `null`")?;

    let mut document = contract();
    document["components"]["schemas"]["Symbol"]["properties"]["visibility"]["type"] =
        json!(["string", "null"]);
    assert_invalid(&document, "schema `Symbol` accepts `null`")?;
    Ok(())
}

#[test]
fn source_include_accepts_optional_typed_lists() -> TestResult {
    use rift_protocol::source_bytes::{ReadSourceParams, SourceInclude};
    let document = contract();
    let components = document["components"]["schemas"]
        .as_object()
        .ok_or("schemas")?;
    let schema = standalone_schema(&components["ReadSourceParams"], components);
    let validator = jsonschema::validator_for(&schema)?;
    let uri =
        "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=lib.rs";
    for value in [
        json!({"uri":uri}),
        json!({"uri":uri,"include":null}),
        json!({"uri":uri,"include":[]}),
        json!({"uri":uri,"include":["syntax"]}),
    ] {
        assert!(validator.is_valid(&value), "{value}");
        let request: ReadSourceParams = serde_json::from_value(value.clone())?;
        let includes_syntax = request.include.contains(&SourceInclude::Syntax);
        assert_eq!(includes_syntax, value["include"] == json!(["syntax"]));
        let serialized = serde_json::to_value(request)?;
        assert!(validator.is_valid(&serialized), "{serialized}");
    }
    for include in [
        json!(["unknown"]),
        json!(["syntax", "syntax"]),
        json!([null]),
        json!("syntax"),
        json!({}),
    ] {
        let value = json!({"uri":uri,"include":include});
        assert!(!validator.is_valid(&value), "{value}");
        assert!(serde_json::from_value::<ReadSourceParams>(value).is_err());
    }
    Ok(())
}

#[test]
fn optional_response_null_is_refused_in_every_content_type() -> TestResult {
    for (status, media) in [
        ("200", "application/json"),
        ("400", "application/problem+json"),
    ] {
        let mut document = contract();
        document["paths"]["/v1/stats"]["get"]["responses"][status]["content"][media]["schema"] =
            json!({"type":"object","properties":{"value":{"type":["string","null"]}}});
        assert_invalid(&document, "accepts `null` on an optional property")?;
    }
    Ok(())
}

#[test]
fn response_references_are_resolved_once_and_values_are_not_schemas() -> TestResult {
    let mut document = contract();
    document["components"]["schemas"]["Cycle"] = json!({
        "type":"object","properties":{"next":{"$ref":"#/components/schemas/Cycle"}},
        "examples":[{"properties":{"value":{"type":["string","null"]}}}]
    });
    document["paths"]["/v1/stats"]["get"]["responses"]["200"]["content"]["application/json"]["schema"] =
        json!({"$ref":"#/components/schemas/Cycle"});
    let (_directory, path) = write_contract(&document)?;
    contract::validate(&path)?;
    document["components"]["schemas"]["Cycle"]["properties"]["next"]["$ref"] =
        json!("#/components/schemas/Missing");
    assert_invalid(
        &document,
        "response schema `#/components/schemas/Missing` cannot resolve",
    )?;
    Ok(())
}

/// A boolean component schema holds no property, so the `null` rule has nothing to refuse
/// in it and the contract stays valid.
#[test]
fn a_boolean_component_schema_passes_the_optional_null_rule() -> TestResult {
    let mut document = contract();
    document["components"]["schemas"]["AnyValue"] = json!(true);
    let (_directory, path) = write_contract(&document)?;
    contract::validate(&path)?;
    Ok(())
}

#[test]
fn every_contract_example_validates_against_its_schema() -> TestResult {
    let document = contract();
    let components = document["components"]["schemas"]
        .as_object()
        .ok_or("components.schemas must be an object")?;
    let mut checked = 0_usize;
    validate_examples(&document, components, &mut checked)?;
    assert_eq!(
        checked, 25,
        "each request and success response carries an example"
    );
    Ok(())
}

#[test]
fn every_contract_response_example_decodes_through_generated_types() -> TestResult {
    let document = contract();
    let mut checked = 0_usize;
    decode_examples(&document, &mut checked)?;
    assert_eq!(
        checked, 14,
        "each success response carries a generated response type"
    );
    Ok(())
}

#[test]
fn search_request_examples_carry_the_terms_and_identifiers_of_their_query() -> TestResult {
    let document = contract();
    let examples = document["paths"]["/v1/search"]["post"]["requestBody"]["content"]
        ["application/json"]["examples"]
        .as_object()
        .ok_or("the search operation carries request examples")?;
    let mut checked = 0_usize;
    for example in examples.values() {
        let body = &example["value"];
        let Some(text) = body["query"].as_str() else {
            continue;
        };
        let query = rift_ranking::ParsedQuery::parse(text)?;
        let terms = query
            .members()
            .iter()
            .map(|member| json!({"text": member.text(), "phrase": member.is_phrase(), "prefix": false}))
            .collect::<Vec<_>>();
        let identifiers = query
            .candidates()
            .iter()
            .map(|candidate| json!(candidate.text()))
            .collect::<Vec<_>>();
        assert_eq!(body["terms"], json!(terms), "terms of {text:?}");
        assert_eq!(
            body["identifiers"],
            json!(identifiers),
            "identifiers of {text:?}"
        );
        checked += 1;
    }
    assert_eq!(checked, 2, "each lexical search example is checked");
    Ok(())
}

fn decode_examples(syntax_element: &Value, checked: &mut usize) -> TestResult {
    match syntax_element {
        Value::Object(object) => {
            if let (Some(schema), Some(examples)) = (
                object.get("schema"),
                object.get("examples").and_then(Value::as_object),
            ) {
                for example in examples.values() {
                    let value = example
                        .get("value")
                        .ok_or("a contract example must carry a value")?;
                    let decoded =
                        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
                            decode_generated_response_example(reference, value.clone())?
                        } else if let Some(arms) = schema.get("oneOf").and_then(Value::as_array) {
                            // An example of a union decodes through the type of one of its arms.
                            let decoded = arms
                                .iter()
                                .filter_map(|arm| arm.get("$ref").and_then(Value::as_str))
                                .any(|reference| {
                                    decode_generated_response_example(reference, value.clone())
                                        .is_ok_and(|decoded| decoded)
                                });
                            let requests = arms.iter().all(|arm| {
                                arm.get("$ref")
                                    .and_then(Value::as_str)
                                    .is_some_and(|reference| {
                                        decode_generated_response_example(reference, Value::Null)
                                            .is_ok_and(|decoded| !decoded)
                                    })
                            });
                            assert!(
                                decoded || requests,
                                "an example decodes through no arm: {value}"
                            );
                            decoded
                        } else {
                            false
                        };
                    if decoded {
                        *checked += 1;
                    }
                }
            }
            for value in object.values() {
                decode_examples(value, checked)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                decode_examples(value, checked)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn decode_generated_response_example(reference: &str, value: Value) -> TestResult<bool> {
    match reference {
        "#/components/schemas/Stats" => {
            serde_json::from_value::<Stats>(value)?;
        }
        "#/components/schemas/ContextResponse" => {
            serde_json::from_value::<ContextResponse>(value)?;
        }
        "#/components/schemas/PackageSearchPage" => {
            let page = serde_json::from_value::<PackageSearchPage>(value)?;
            for item in page.items {
                PackageSearchCandidate::try_from(item)?;
            }
        }
        "#/components/schemas/ExactSymbolsResult" => {
            let result =
                serde_json::from_value::<rift_protocol::symbol_read::ExactSymbolsResult>(value)?;
            let identity = rift_protocol::read::SymbolFqdn::parse(
                "rift://symbol/cargo/itoa/~/rust/itoa#Buffer",
            )?;
            assert!(
                result
                    .symbols
                    .iter()
                    .all(|entry| entry.is_valid_for(&identity))
            );
        }
        "#/components/schemas/EdgeSearchPage" => {
            let page: rift_protocol::edge_read::EdgeSearchPage = serde_json::from_value(value)?;
            assert!(page.groups.iter().all(|group| group.complete));
        }
        "#/components/schemas/FlowsResult" => {
            let result = serde_json::from_value::<rift_protocol::mcp_flows::FlowsResult>(value)?;
            let request = rift_protocol::mcp_flows::FlowsParams {
                from: result.from.clone(),
                to: result.to.clone(),
                registry: None,
                revision: Some(result.revision.clone()),
                max_results: rift_protocol::mcp_flows::FLOWS_MAX_RESULTS,
            };
            assert!(result.is_valid_for_request(&request));
        }
        "#/components/schemas/SearchUnavailable" => {
            serde_json::from_value::<rift_cloud_client::SearchUnavailable>(value)?;
        }
        "#/components/schemas/PackagePatternPage" => {
            serde_json::from_value::<PackagePatternPage>(value)?;
        }
        "#/components/schemas/ReadSourceResult" => {
            let result = serde_json::from_value::<rift_protocol::source_bytes::ReadSourceResult>(
                source_payload(value)?,
            )?;
            if let rift_protocol::source_bytes::ReadSourceResult::Read(read) = result {
                assert_eq!(read.contents.len(), 1);
                assert!(
                    read.syntax
                        .into_iter()
                        .flatten()
                        .all(|element| element.unit.namespace()
                            != rift_protocol::identity::SourceNamespace::Local)
                );
            }
        }
        "#/components/schemas/FindDeclarationsResult" => {
            let result = serde_json::from_value::<
                rift_protocol::source_read::FindDeclarationsResult,
            >(source_payload(value)?)?;
            let request = rift_protocol::source_read::FindDeclarationsParams {
                position_encoding: rift_protocol::source_read::PositionEncoding::Utf8,
                positions: result
                    .results
                    .iter()
                    .map(|result| result.position().clone())
                    .collect(),
            };
            assert!(result.is_valid_for(&request));
        }
        "#/components/schemas/ContextRequest"
        | "#/components/schemas/PackageSearchRequest"
        | "#/components/schemas/EdgeSearchRequest"
        | "#/components/schemas/FlowsParams"
        | "#/components/schemas/PackagePatternRequest"
        | "#/components/schemas/ExactSymbolsParams"
        | "#/components/schemas/ReadSourceParams"
        | "#/components/schemas/FindDeclarationsParams" => return Ok(false),
        other => return Err(format!("contract example names no generated type: {other}").into()),
    }
    Ok(true)
}

fn source_payload(mut value: Value) -> TestResult<Value> {
    let fields = value.as_object_mut().ok_or("source response object")?;
    fields.remove("analyzer_revision");
    fields.remove("corpus_revision");
    Ok(value)
}

fn validate_examples(
    syntax_element: &Value,
    components: &Map<String, Value>,
    checked: &mut usize,
) -> TestResult {
    match syntax_element {
        Value::Object(object) => {
            if let (Some(schema), Some(examples)) = (
                object.get("schema"),
                object.get("examples").and_then(Value::as_object),
            ) {
                let schema = standalone_schema(schema, components);
                let validator = jsonschema::validator_for(&schema)?;
                for example in examples.values() {
                    let value = example
                        .get("value")
                        .ok_or("a contract example must carry a value")?;
                    let failures = validator
                        .iter_errors(value)
                        .map(|error| error.to_string())
                        .collect::<Vec<_>>();
                    assert!(failures.is_empty(), "example failures: {failures:#?}");
                    *checked += 1;
                }
            }
            for value in object.values() {
                validate_examples(value, components, checked)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                validate_examples(value, components, checked)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn standalone_schema(schema: &Value, components: &Map<String, Value>) -> Value {
    let mut schema = schema.clone();
    rewrite_references(&mut schema);
    let mut definitions = Value::Object(components.clone());
    rewrite_references(&mut definitions);
    let object = schema
        .as_object_mut()
        .expect("a media type schema must be an object");
    object.insert(
        "$schema".to_owned(),
        json!("https://json-schema.org/draft/2020-12/schema"),
    );
    object.insert("$defs".to_owned(), definitions);
    schema
}

fn rewrite_references(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let rewritten = reference.replace("#/components/schemas/", "#/$defs/");
                object.insert("$ref".to_owned(), Value::String(rewritten));
            }
            for child in object.values_mut() {
                rewrite_references(child);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(rewrite_references),
        _ => {}
    }
}

#[test]
fn collection_schema_ceilings_do_not_revert_to_runtime_defaults() -> TestResult {
    for (property, old_default) in [
        ("request_body_bytes_max", 4 << 20),
        ("response_body_bytes_max", 32 << 20),
        ("source_bytes_max", 1 << 20),
    ] {
        let mut document = contract();
        document["components"]["schemas"]["ReadBounds"]["properties"][property]["maximum"] =
            json!(old_default);
        assert_invalid(
            &document,
            &format!("ReadBounds/properties/{property}/maximum"),
        )?;
    }
    for component in [
        "PackageSearchHit",
        "PackagePatternDeclaration",
        "PackagePatternHit",
    ] {
        let mut document = contract();
        document["components"]["schemas"][component]["properties"]["source"]["maxLength"] =
            json!(1 << 20);
        assert_invalid(
            &document,
            &format!("{component}/properties/source/maxLength"),
        )?;
    }
    Ok(())
}

#[test]
fn exact_symbol_contract_rejects_name_selectors_and_hit_pages() -> TestResult {
    let mut document = contract();
    document["paths"]["/v1/symbols"]["post"]["requestBody"]["content"]["application/json"]["schema"] =
        json!({"$ref": "#/components/schemas/PackageSymbolRequest"});
    assert_invalid(&document, "request must use ExactSymbolsParams")?;

    let mut document = contract();
    document["paths"]["/v1/symbols"]["post"]["parameters"] =
        json!([{"$ref": "#/components/parameters/Limit"}]);
    assert_invalid(&document, "must not declare query selectors")?;

    let mut document = contract();
    document["paths"]["/v1/symbols"]["post"]["responses"]["200"]["content"]["application/json"]["schema"] =
        json!({"$ref": "#/components/schemas/PackageSymbolPage"});
    assert_invalid(&document, "200 response must use ExactSymbolsResult")?;
    Ok(())
}

#[test]
fn exact_symbol_contract_answers_each_outcome_in_the_list() -> TestResult {
    let mut document = contract();
    document["paths"]["/v1/symbols"]["post"]["responses"]["404"] =
        document["paths"]["/v1/symbols"]["post"]["responses"]["503"].clone();
    assert_invalid(&document, "response statuses differ")?;

    let mut document = contract();
    document["components"]["schemas"]["ExactSymbolsParams"]["required"] = json!([]);
    assert_invalid(&document, "shared schema `ExactSymbolsParams` differs")?;

    let mut document = contract();
    document["components"]["schemas"]["ExactSymbolResult"]["oneOf"]
        .as_array_mut()
        .ok_or("symbol outcomes must be an array")?
        .truncate(1);
    assert_invalid(&document, "shared schema `ExactSymbolResult` differs")?;
    Ok(())
}

#[test]
fn merged_edges_validate_with_optional_provider_sets() -> TestResult {
    use rift_protocol::edge_read::EdgeInclude;
    use rift_protocol::index::StoredEdge;
    let document = contract();
    let schema = json!({"$ref":"#/components/schemas/Edge", "components": document["components"]});
    let validator = jsonschema::validator_for(&schema)?;
    let mut rows = Vec::new();
    for provider in ["static", "engine", "lsp"] {
        rows.push(serde_json::from_value::<StoredEdge>(json!({
            "from":"rift://symbol/cargo/demo/~/rust/demo#caller",
            "to":"rift://symbol/cargo/demo/~/rust/demo#callee",
            "kind":"calls", "kinds":["calls"], "provider":provider, "derivation":"resolution"
        }))?);
    }
    for included in [false, true] {
        let edges = StoredEdge::project(
            rows.clone(),
            EdgeInclude {
                providers: included,
                ..Default::default()
            },
        );
        assert_eq!(edges.len(), 1);
        let mut edge = serde_json::to_value(&edges[0])?;
        assert!(validator.is_valid(&edge), "{edge}");
        let page: rift_cloud_client::EdgeSearchPage = serde_json::from_value(json!({
            "groups": [{"seed":edge["from"], "complete":true, "edges":[{"id":"a".repeat(8), "edge":edge}]}],
            "analyzer_revision":"fixture", "corpus_revision":"fixture",
            "view":{"id":"fixture.view", "expires_at":"2099-01-01T00:00:00Z"}
        }))?;
        assert_eq!(
            serde_json::to_value(&page.groups[0].edges[0].edge)?.get("providers"),
            included
                .then(|| json!(["engine", "lsp", "static"]))
                .as_ref()
        );
        edge["provider"] = json!("static");
        assert!(
            !validator.is_valid(&edge),
            "singular provider leaves the wire"
        );
        edge.as_object_mut()
            .ok_or("edge object")?
            .remove("provider");
        edge["providers"] = json!(["static", "static"]);
        assert!(!validator.is_valid(&edge), "provider set is unique");
        edge["providers"] = json!(["unknown"]);
        assert!(
            !validator.is_valid(&edge),
            "provider set uses the declared analyses"
        );
    }
    Ok(())
}

#[test]
fn traversal_search_accepts_typed_provider_projection() -> TestResult {
    let document = contract();
    let schema = json!({"$ref":"#/components/schemas/PackageSearchRequest", "components":document["components"]});
    let validator = jsonschema::validator_for(&schema)?;
    let mut request = rift_cloud_client::PackageSearchRequest {
        include: Some(rift_cloud_client::PackageSearchRequestInclude {
            providers: Some(true),
            source: None,
        }),
        ..Default::default()
    };
    request.traversal.get_or_insert_default().seed =
        Some("rift://symbol/cargo/demo/~/rust/demo#caller".to_owned());
    let mut value = serde_json::to_value(request)?;
    assert!(validator.is_valid(&value), "{value}");
    assert_eq!(value["include"], json!({"providers":true}));
    value["include"] = json!(["providers"]);
    assert!(!validator.is_valid(&value));
    value["include"] = json!({"providers":"true"});
    assert!(!validator.is_valid(&value));
    Ok(())
}

/// An empty ranked page and an empty pattern page each match one branch of the `/v1/search`
/// answer: the echoed `pattern` tells them apart.
#[test]
fn an_empty_search_answer_matches_one_branch() -> TestResult {
    let document = contract();
    let components = document["components"]["schemas"]
        .as_object()
        .ok_or("components.schemas must be an object")?;
    let answer =
        &document["paths"]["/v1/search"]["post"]["responses"]["200"]["content"]["application/json"];
    let branch = |name: &str| {
        jsonschema::validator_for(&standalone_schema(
            &json!({ "$ref": format!("#/components/schemas/{name}") }),
            components,
        ))
    };
    let (ranked_branch, pattern_branch) =
        (branch("PackageSearchPage")?, branch("PackagePatternPage")?);
    let empty = |mut page: Value| {
        page["items"] = json!([]);
        page["pagination"]["total"] = json!(0);
        page
    };
    let ranked = empty(answer["examples"]["valid"]["value"].clone());
    let pattern = empty(answer["examples"]["pattern"]["value"].clone());
    assert!(ranked_branch.is_valid(&ranked) && !pattern_branch.is_valid(&ranked));
    assert!(pattern_branch.is_valid(&pattern) && !ranked_branch.is_valid(&pattern));
    let validator = jsonschema::validator_for(&standalone_schema(&answer["schema"], components))?;
    assert!(validator.is_valid(&ranked), "{ranked}");
    assert!(validator.is_valid(&pattern), "{pattern}");
    Ok(())
}

#[test]
fn source_contract_uses_source_and_logical_addresses_throughout() -> TestResult {
    let document = contract();
    let schemas = document["components"]["schemas"]
        .as_object()
        .ok_or("schemas")?;
    let mut pending = vec![&document["paths"]["/v1/sources"]];
    let mut visited = std::collections::BTreeSet::new();
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(object) => {
                if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                    && let Some(name) = reference.strip_prefix("#/components/schemas/")
                    && visited.insert(name)
                {
                    pending.push(schemas.get(name).ok_or("referenced schema")?);
                }
                pending.extend(object.values());
            }
            Value::Array(values) => pending.extend(values),
            _ => {}
        }
    }
    assert!(visited.contains("SourceAddress"));
    assert!(visited.contains("SymbolAddress"));
    for internal in [
        "SourceUnitId",
        "SourceUnitSpan",
        "SymbolFqdn",
        "Revision",
        "ReleaseOrigin",
        "ReadWarning",
    ] {
        assert!(
            !visited.contains(internal),
            "source boundary contains internal lookup model {internal}"
        );
    }
    Ok(())
}

#[test]
fn source_request_forms_are_mutually_exclusive() -> TestResult {
    let document = contract();
    let components = document["components"]["schemas"]
        .as_object()
        .ok_or("schemas")?;
    let schema = standalone_schema(
        &document["paths"]["/v1/sources"]["post"]["requestBody"]["content"]["application/json"]["schema"],
        components,
    );
    let validator = jsonschema::validator_for(&schema)?;
    let uri =
        "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=lib.rs";
    let positions = json!([{"unit":uri,"line":0,"character":0}]);
    for value in [
        json!({"uri":uri}),
        json!({"position_encoding":"utf-8","positions":positions}),
        json!({"position_encoding":"utf-16","positions":positions}),
    ] {
        assert!(validator.is_valid(&value), "{value}");
    }
    for value in [
        json!({}),
        json!({"uri":uri,"position_encoding":"utf-8","positions":positions}),
        json!({"positions":positions}),
        json!({"position_encoding":"utf-32","positions":positions}),
        json!({"position_encoding":"utf-8","positions":[]}),
        json!({"uri":uri,"include":["declarations"]}),
    ] {
        assert!(!validator.is_valid(&value), "{value}");
    }
    Ok(())
}
