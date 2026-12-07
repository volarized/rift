use std::collections::BTreeMap;

use serde_json::json;

use super::{ProjectsConfiguration, registration_bytes};
use crate::configuration::{
    CONFIGURATION_FILE_BYTES_MAX, ConfigurationViolation, WorkspaceConfiguration,
};

#[test]
fn saved_registrations_keep_paths_and_project_configuration_separate() {
    let value: WorkspaceConfiguration = serde_json::from_value(json!({
        "projects": {"cloud": "../api", "app": "~/projects/app"}
    }))
    .expect("saved registrations");
    value.validate().expect("accepted configuration");
    assert_eq!(value.projects["cloud"], "../api");
    assert_eq!(value.projects["app"], "~/projects/app");
    assert_eq!(value.languages, WorkspaceConfiguration::default().languages);
    assert_eq!(value.lsp, WorkspaceConfiguration::default().lsp);
    assert!(WorkspaceConfiguration::default().projects.is_empty());
}

#[test]
fn registration_schema_and_runtime_refuse_invalid_names_and_path_forms() {
    let schema =
        serde_json::to_value(schemars::schema_for!(ProjectsConfiguration)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("registration schema");
    for (name, path, accepted) in [
        ("cloud", "../api", true),
        ("cloud_2", "/projects/my app=source", true),
        ("app-test", "C:\\projects\\app", true),
        ("app", "~", true),
        ("app", "~/projects/app", true),
        ("local", "../app", false),
        ("global", "../app", false),
        ("all", "../app", false),
        ("Cloud", "../app", false),
        ("2app", "../app", false),
        ("cloud/app", "../app", false),
        ("", "../app", false),
        ("app", "", false),
        ("app", "~person/app", false),
        ("app", "../app\0", false),
        ("app", "../app\u{85}", false),
    ] {
        let value = json!({name: path});
        assert_eq!(
            validator.is_valid(&value),
            accepted,
            "schema: {name} {path:?}"
        );
        let parsed: ProjectsConfiguration = serde_json::from_value(value).expect("entry shape");
        assert_eq!(
            parsed.validate().is_ok(),
            accepted,
            "runtime: {name} {path:?}"
        );
    }
}

#[test]
fn aggregate_registration_budget_counts_utf8_bytes_and_all_entries() {
    let budget = usize::try_from(CONFIGURATION_FILE_BYTES_MAX).expect("budget fits usize");
    let mut path = "é".repeat((budget - "cloud".len()) / 2);
    path.push('x');
    let mut value = ProjectsConfiguration(BTreeMap::from([("cloud".to_owned(), path)]));
    assert_eq!(value["cloud"].len() + "cloud".len(), budget);
    value.validate().expect("exact aggregate boundary");
    value.insert("app".to_owned(), ".".to_owned());
    let error = value.validate().expect_err("aggregate boundary exceeded");
    assert_eq!(
        error.slug().as_str(),
        "rift.core.configuration_limit_out_of_range"
    );
    assert_eq!(
        error.context().collect::<Vec<_>>(),
        ConfigurationViolation::LimitOutOfRange {
            field: "projects",
            value: CONFIGURATION_FILE_BYTES_MAX + 4,
            min: 0,
            max: CONFIGURATION_FILE_BYTES_MAX,
        }
        .evidence()
    );
}

#[test]
fn registration_byte_accounting_refuses_overflow_before_root_resolution() {
    for lengths in [[(u64::MAX, 1), (0, 0)], [(u64::MAX - 1, 0), (1, 1)]] {
        assert!(matches!(
            registration_bytes(lengths),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "projects",
                ..
            })
        ));
    }
    assert_eq!(registration_bytes([(0, 0)]), Ok(0));
}

#[test]
fn registration_model_refuses_nonstring_paths() {
    assert!(serde_json::from_value::<ProjectsConfiguration>(json!({"cloud": 4})).is_err());
}

#[test]
fn accepted_registration_names_fit_the_canonical_local_scope() {
    let schema =
        serde_json::to_value(schemars::schema_for!(ProjectsConfiguration)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("registration schema");
    let boundary = crate::identity::SYMBOL_FQDN_BYTES_MAX - "local@".len();
    for (length, accepted) in [(boundary, true), (boundary + 1, false)] {
        let name = "a".repeat(length);
        let scope = format!("local@{name}");
        let value = json!({name: "."});
        let configuration: ProjectsConfiguration =
            serde_json::from_value(value.clone()).expect("bounded registration shape");
        assert_eq!(crate::identity::parse_local_scope(&scope).is_ok(), accepted);
        assert_eq!(validator.is_valid(&value), accepted);
        assert_eq!(configuration.validate().is_ok(), accepted);
        if !accepted {
            let error = configuration.validate().expect_err("invalid registration");
            assert_eq!(error.slug().as_str(), "rift.core.configuration_invalid");
            assert!(
                error
                    .context()
                    .any(|(key, value)| key == "field" && value == "projects")
            );
        }
    }
}

#[test]
fn registration_names_refuse_a_profile_separator_in_codec_and_schema() {
    let schema =
        serde_json::to_value(schemars::schema_for!(ProjectsConfiguration)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("registration schema");
    for name in ["a:b", "cloud:docs", ":docs", "cloud:"] {
        let value = json!({name: "."});
        let configuration: ProjectsConfiguration =
            serde_json::from_value(value.clone()).expect("registration shape");
        assert!(!validator.is_valid(&value), "{name}");
        let error = configuration
            .validate()
            .expect_err("a profile separator cannot name a registration");
        assert_eq!(
            error.context().collect::<Vec<_>>(),
            ConfigurationViolation::RegistrationInvalid {
                field: "projects",
                name: name.to_owned(),
                detail: "registration name is not canonical",
            }
            .evidence(),
            "{name}"
        );
    }
}
