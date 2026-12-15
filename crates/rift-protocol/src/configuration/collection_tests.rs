use super::{
    ByteSize, ConfigurationViolation, LEXICAL_CONTENT_BYTES_DEFAULT, LEXICAL_CONTENT_BYTES_MAX,
    LEXICAL_CONTENT_BYTES_MIN, WorkspaceConfiguration,
};

type Setter = fn(&mut WorkspaceConfiguration, u64);

#[test]
fn test_collection_bounds_accept_edges_and_refuse_outside() {
    let cases: [(&str, Setter, u64, u64); 1] = [(
        "search.lexical.max_content",
        |configuration, value| {
            configuration.search.lexical.max_content = ByteSize::from_bytes(value);
        },
        LEXICAL_CONTENT_BYTES_MIN,
        LEXICAL_CONTENT_BYTES_MAX,
    )];
    for (field, set, minimum, maximum) in cases {
        for value in [minimum, maximum] {
            let mut configuration = WorkspaceConfiguration::default();
            set(&mut configuration, value);
            assert_eq!(configuration.validate(), Ok(()), "{field} = {value}");
        }
        for value in [minimum - 1, maximum + 1] {
            let mut configuration = WorkspaceConfiguration::default();
            set(&mut configuration, value);
            let violation = configuration
                .validate()
                .expect_err("outside accepted range");
            assert!(
                matches!(violation, ConfigurationViolation::LimitOutOfRange { field: found, .. } if found == field),
                "{field} = {value}: {violation:?}"
            );
        }
    }
}

#[test]
fn test_collection_schema_ranges_match_runtime_bounds() {
    let schema =
        serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
    let lexical = &schema["$defs"]["LexicalSearchConfiguration"]["properties"];
    assert_eq!(
        lexical["max_content"]["default"],
        serde_json::json!(ByteSize::from_bytes(LEXICAL_CONTENT_BYTES_DEFAULT))
    );
    assert_eq!(
        lexical["max_content"]["rift:range"],
        serde_json::json!({"min": ByteSize::from_bytes(LEXICAL_CONTENT_BYTES_MIN), "max": ByteSize::from_bytes(LEXICAL_CONTENT_BYTES_MAX)})
    );
}
