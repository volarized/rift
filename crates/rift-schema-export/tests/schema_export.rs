//! Integration coverage for the `rift-schema-export` CLI logic: argument
//! parsing, writing, `--check`, and the errors each path can produce.

use std::error::Error;
use std::fs;
use std::process::Command;

use rift_mcp::skill::{self, SkillForm};
use rift_protocol::error::ErrorCode;
use rift_schema_export::{self as export, ExportError};
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const REGENERATE_COMMAND: &str = "just generate";

/// A write request keeping both export roots inside `directory`, so no test
/// touches the checkout's own committed artifacts through the defaults.
fn write_request(directory: &tempfile::TempDir) -> TestResult<export::ExportRequest> {
    Ok(export::parse_arguments([
        directory.path().display().to_string(),
        directory.path().join("plugin").display().to_string(),
    ])?)
}

/// The `--check` counterpart of [`write_request`].
fn check_request(directory: &tempfile::TempDir) -> TestResult<export::ExportRequest> {
    Ok(export::parse_arguments([
        "--check".to_owned(),
        directory.path().display().to_string(),
        directory.path().join("plugin").display().to_string(),
    ])?)
}

/// Syntax element paths retain the shared character class. Canonical symbol and source paths
/// accept encoded `@` and refuse ambiguous separators through their complete schemas.
#[test]
fn every_served_identity_pattern_spells_its_path_with_the_shared_class() -> TestResult {
    fn patterns(syntax_element: &Value, found: &mut Vec<String>) {
        match syntax_element {
            Value::Object(members) => {
                for (key, value) in members {
                    match value {
                        Value::String(pattern) if key == "pattern" => found.push(pattern.clone()),
                        _ => patterns(value, found),
                    }
                }
            }
            Value::Array(entries) => entries.iter().for_each(|entry| patterns(entry, found)),
            _ => {}
        }
    }

    let mut found = Vec::new();
    patterns(
        &serde_json::from_str(&rift_mcp::schema::schema_document())?,
        &mut found,
    );
    patterns(
        &serde_json::from_str(&rift_protocol::schema::configuration_schema_document())?,
        &mut found,
    );
    let identities: Vec<&String> = found
        .iter()
        .filter(|pattern| pattern.starts_with("^rift://"))
        .collect();
    assert!(
        identities.len() >= 4,
        "the served document advertises one pattern per identity: {identities:?}"
    );
    let canonical_source = serde_json::to_value(schemars::schema_for!(
        rift_protocol::identity::SourceAddress
    ))?;
    let mut source_patterns = Vec::new();
    patterns(&canonical_source, &mut source_patterns);
    for pattern in identities {
        if pattern.starts_with(r"^rift://source\?namespace=") {
            assert!(
                source_patterns.contains(pattern),
                "source addresses use the canonical namespace grammar: {pattern}"
            );
            continue;
        }
        // A revision carries a commit, release, or tree digest in place of a path.
        if pattern.starts_with("^rift://symbol/")
            || pattern.starts_with("^rift://source\\?")
            || pattern.starts_with("^rift://revision/")
        {
            continue;
        }
        assert!(
            pattern.contains(rift_protocol::read::IDENTITY_PATH_CHARACTER),
            "an identity pattern spells its path with the shared class: {pattern}"
        );
    }
    let package_schema: Value =
        serde_json::from_str(&rift_protocol::schema::package_index_schema_document())?;
    let source_schema = &package_schema["$defs"]["SourceAddress"];
    assert!(
        source_schema.is_object(),
        "the publication defines source addresses"
    );
    let source_validator = jsonschema::validator_for(source_schema)?;
    for source in [
        "rift://source?namespace=local&path=packages/@scope/core.ts",
        "rift://source?namespace=npm&package=@scope/core&path=src/core.ts",
        "rift://source?namespace=stdlib&runtime=python&path=sys/__init__.pyi",
    ] {
        assert!(
            source_validator.is_valid(&serde_json::json!(source)),
            "{source}"
        );
    }
    for source in [
        "rift://source?namespace=cargo&package=core&path=/src/lib.rs",
        "rift://source?namespace=local&path=src/../lib.rs",
        "rift://source?namespace=local&path=src%5Clib.rs",
    ] {
        assert!(
            !source_validator.is_valid(&serde_json::json!(source)),
            "{source}"
        );
    }
    let symbol_schema = &package_schema["$defs"]["SymbolFqdn"];
    assert!(
        symbol_schema.is_object(),
        "the publication defines symbol FQDNs"
    );
    let symbol_validator = jsonschema::validator_for(symbol_schema)?;
    assert!(symbol_validator.is_valid(&serde_json::json!(
        "rift://symbol/local/~/python/scope%40name/member"
    )));
    assert!(!symbol_validator.is_valid(&serde_json::json!(
        "rift://symbol/local/~/python/scope//member"
    )));
    Ok(())
}

#[test]
fn run_without_arguments_writes_default_output_directory() -> TestResult {
    let directory = tempfile::tempdir()?;
    let output = Command::new(
        std::env::var_os("CARGO_BIN_EXE_rift-schema-export")
            .ok_or("test runner must provide CARGO_BIN_EXE_rift-schema-export")?,
    )
    .current_dir(directory.path())
    .output()?;
    assert!(output.status.success());

    let written = fs::read_to_string(directory.path().join("docs/public/mcp.json"))?;
    assert_eq!(written, rift_mcp::schema::schema_document());
    let configuration = fs::read_to_string(directory.path().join("docs/public/rift.schema.json"))?;
    assert_eq!(
        configuration,
        rift_protocol::schema::configuration_schema_document()
    );
    let manifest = fs::read_to_string(
        directory
            .path()
            .join("plugins/claude/.claude-plugin/plugin.json"),
    )?;
    assert_eq!(manifest, skill::plugin_manifest());

    // The exporter prints each written path in the platform's spelling, which on Windows
    // joins the default directory and the file's own path with a backslash.
    let stdout = String::from_utf8(output.stdout)?.replace(std::path::MAIN_SEPARATOR, "/");
    assert!(stdout.starts_with("wrote "));
    assert!(stdout.contains("docs/public/mcp.json"));
    assert!(stdout.contains("docs/public/rift.schema.json"));
    assert!(stdout.contains("SKILL.md"));
    Ok(())
}

#[test]
fn check_fails_when_configuration_schema_is_stale() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;
    fs::write(directory.path().join("public/rift.schema.json"), "{}")?;

    let error =
        export::run(&check_request(&directory)?).expect_err("stale configuration schema must fail");
    let ExportError::CheckMismatch { path } = error else {
        panic!("expected CheckMismatch, got {error:?}");
    };
    assert!(path.ends_with("rift.schema.json"));
    Ok(())
}

#[test]
fn configuration_schema_document_is_deterministic() -> TestResult {
    let first = rift_protocol::schema::configuration_schema_document();
    assert_eq!(
        first,
        rift_protocol::schema::configuration_schema_document()
    );
    let document: Value = serde_json::from_str(&first)?;
    assert_eq!(document["title"], "WorkspaceConfiguration");
    Ok(())
}

#[test]
fn package_index_schema_document_is_deterministic() -> TestResult {
    let first = rift_protocol::schema::package_index_schema_document();
    assert_eq!(
        first,
        rift_protocol::schema::package_index_schema_document()
    );
    let document: Value = serde_json::from_str(&first)?;
    assert_eq!(document["title"], "PackageRecordFile");
    Ok(())
}

#[test]
fn global_contract_target_validates_the_published_contract() -> TestResult {
    let directory = tempfile::tempdir()?;
    let target = "--global-contract".to_owned();
    let output = directory.path().display().to_string();
    export::run(&export::parse_arguments([target.clone(), output.clone()])?)?;
    export::run(&export::parse_arguments([
        "--check".to_owned(),
        target,
        output,
    ])?)?;
    Ok(())
}

#[test]
fn global_contract_write_restores_shared_models_and_keeps_route_examples() -> TestResult {
    let directory = tempfile::tempdir()?;
    let public = directory.path().join("public");
    fs::create_dir_all(&public)?;
    let path = public.join("global-api.openapi.json");
    let mut document = rift_cloud_client::contract::document();
    let routes = document["paths"].clone();
    document["components"]["schemas"]["ReadSourceParams"] = serde_json::json!({});
    fs::write(&path, serde_json::to_vec(&document)?)?;
    let request = export::parse_arguments([
        "--global-contract".to_owned(),
        directory.path().display().to_string(),
    ])?;
    export::run(&request)?;
    let generated: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(generated["paths"], routes);
    assert_eq!(
        generated["components"]["schemas"]["ReadSourceParams"]["required"],
        serde_json::json!(["uri"])
    );
    Ok(())
}

#[test]
fn global_contract_target_reports_contract_drift() -> TestResult {
    let directory = tempfile::tempdir()?;
    let public = directory.path().join("public");
    fs::create_dir_all(&public)?;
    fs::write(public.join("global-api.openapi.json"), "{}")?;
    let request = export::parse_arguments([
        "--check".to_owned(),
        "--global-contract".to_owned(),
        directory.path().display().to_string(),
    ])?;

    let error = export::run(&request).expect_err("an invalid contract must fail");
    assert!(matches!(error, ExportError::GlobalContract { .. }));
    assert_eq!(error.code(), ErrorCode::ConfigurationInvalid);
    assert!(error.source().is_some());
    assert!(error.to_string().contains("fails contract validation"));
    Ok(())
}

#[test]
fn check_fails_when_the_package_index_schema_is_stale() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;
    fs::write(
        directory.path().join("public/package-index.schema.json"),
        "{}",
    )?;

    let error =
        export::run(&check_request(&directory)?).expect_err("a stale package index schema fails");
    let ExportError::CheckMismatch { path } = error else {
        panic!("expected CheckMismatch, got {error:?}");
    };
    assert!(path.ends_with("package-index.schema.json"));
    Ok(())
}

/// A tree holding every input the analyzer manifest names. The renderer lists each pinned
/// source path, and the lockfile is copied from the
/// repository so the grammar pins are the shipped ones.
fn analyzer_root(repository: &std::path::Path) -> TestResult<tempfile::TempDir> {
    let generated: Value =
        serde_json::from_str(&rift_analysis::render_analyzer_manifest(repository)?)?;
    let root = tempfile::tempdir()?;
    fs::copy(
        repository.join("Cargo.lock"),
        root.path().join("Cargo.lock"),
    )?;
    for source in generated["sources"]
        .as_array()
        .ok_or("the manifest lists sources")?
    {
        let relative = source["path"].as_str().ok_or("a source states its path")?;
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().ok_or("a source has a directory")?)?;
        fs::copy(repository.join(relative), path)?;
    }
    Ok(root)
}

/// The repository root this test binary was built from.
fn repository_root() -> TestResult<std::path::PathBuf> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR")?;
    Ok(std::path::Path::new(&manifest)
        .ancestors()
        .nth(2)
        .ok_or("the crate sits two directories below the repository root")?
        .to_path_buf())
}

/// Writing the analyzer manifest below a root, then checking it, is the pair
/// the exporter supports: the write lands at the analyzer manifest path
/// and the check over the same tree accepts it.
#[test]
fn the_analyzer_manifest_writes_below_its_root_and_checks_clean() -> TestResult {
    let repository = repository_root()?;
    let root = analyzer_root(&repository)?;
    let written = export::parse_arguments([
        "--analyzer-manifest".to_owned(),
        root.path().display().to_string(),
    ])?;

    export::run(&written)?;

    let path = root.path().join(rift_analysis::analyzer_manifest_path());
    let rendered = fs::read_to_string(&path)?;
    assert!(rendered.ends_with('\n'), "{rendered}");
    let document: Value = serde_json::from_str(&rendered)?;
    assert!(
        document["sources"]
            .as_array()
            .is_some_and(|sources| !sources.is_empty()),
        "{document}"
    );

    let checked = export::parse_arguments([
        "--check".to_owned(),
        "--analyzer-manifest".to_owned(),
        root.path().display().to_string(),
    ])?;
    export::run(&checked)?;

    fs::write(&path, "{}\n")?;
    let error = export::run(&checked).expect_err("a stale manifest fails the check");
    let ExportError::CheckMismatch { path: named } = error else {
        panic!("expected CheckMismatch, got {error:?}");
    };
    assert!(named.ends_with("analyzer-manifest.json"));
    Ok(())
}

/// A root whose manifest path is not a writable file: the render succeeds and the write
/// refuses, naming the path it could not write.
#[test]
fn the_analyzer_manifest_names_a_path_it_cannot_write() -> TestResult {
    let repository = repository_root()?;
    let root = analyzer_root(&repository)?;
    fs::create_dir_all(root.path().join(rift_analysis::analyzer_manifest_path()))?;
    let request = export::parse_arguments([
        "--analyzer-manifest".to_owned(),
        root.path().display().to_string(),
    ])?;

    let error = export::run(&request).expect_err("a directory takes no document");

    let ExportError::WriteFailed { path, .. } = error else {
        panic!("expected WriteFailed, got {error:?}");
    };
    assert!(path.ends_with("analyzer-manifest.json"));
    Ok(())
}

/// The analyzer manifest is rendered from the repository tree, so a root holding none of
/// its inputs names the first missing one and the remedy rather than writing a manifest
/// derived from nothing.
#[test]
fn the_analyzer_manifest_over_a_root_without_inputs_names_the_missing_path() -> TestResult {
    let directory = tempfile::tempdir()?;
    let request = export::parse_arguments([
        "--analyzer-manifest".to_owned(),
        directory.path().display().to_string(),
    ])?;

    let error = export::run(&request).expect_err("a root holding no inputs renders no manifest");
    let ExportError::AnalyzerManifest { .. } = error else {
        panic!("expected AnalyzerManifest, got {error:?}");
    };
    assert!(error.to_string().contains("Cargo.lock"), "{error}");
    assert!(std::error::Error::source(&error).is_some(), "{error}");
    Ok(())
}

#[test]
fn run_with_unknown_flag_prints_error_and_fails() -> TestResult {
    let directory = tempfile::tempdir()?;
    let output = Command::new(
        std::env::var_os("CARGO_BIN_EXE_rift-schema-export")
            .ok_or("test runner must provide CARGO_BIN_EXE_rift-schema-export")?,
    )
    .arg("--bogus")
    .current_dir(directory.path())
    .output()?;
    assert!(!output.status.success());

    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.starts_with("rift-schema-export: "));
    assert!(stderr.contains("--bogus"));
    Ok(())
}

#[test]
fn run_with_explicit_directory_writes_document_there() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;

    let written = fs::read_to_string(directory.path().join("public/mcp.json"))?;
    assert_eq!(written, rift_mcp::schema::schema_document());
    Ok(())
}

#[test]
fn plugin_export_writes_the_generated_manifest_and_skill() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;

    let plugin = directory.path().join("plugin");
    let manifest = fs::read_to_string(plugin.join(".claude-plugin/plugin.json"))?;
    assert_eq!(manifest, skill::plugin_manifest());
    let generated = skill::generate(&rift_mcp::schema::tool_listing(), SkillForm::Plugin)?;
    let skill_md = fs::read_to_string(plugin.join("skills/rift/SKILL.md"))?;
    assert_eq!(skill_md, generated.skill_md);
    let tools_md = fs::read_to_string(plugin.join("skills/rift/references/tools.md"))?;
    assert_eq!(tools_md, generated.tools_md);
    Ok(())
}

#[test]
fn check_fails_when_the_plugin_manifest_is_stale() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;
    fs::write(
        directory.path().join("plugin/.claude-plugin/plugin.json"),
        "{}",
    )?;

    let error =
        export::run(&check_request(&directory)?).expect_err("a stale plugin manifest must fail");
    let ExportError::CheckMismatch { path } = error else {
        panic!("expected CheckMismatch, got {error:?}");
    };
    assert!(path.ends_with("plugin.json"));
    Ok(())
}

#[test]
fn check_succeeds_when_document_matches_served_surface() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;

    export::run(&check_request(&directory)?)?;
    Ok(())
}

#[test]
fn check_fails_when_document_is_stale() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;
    fs::write(directory.path().join("public/mcp.json"), "{}")?;

    let error =
        export::run(&check_request(&directory)?).expect_err("stale document must fail check");
    assert!(matches!(error, ExportError::CheckMismatch { .. }));
    assert!(std::error::Error::source(&error).is_none());
    Ok(())
}

#[test]
fn check_fails_when_document_is_missing() -> TestResult {
    let directory = tempfile::tempdir()?;
    let error =
        export::run(&check_request(&directory)?).expect_err("missing document must fail check");
    assert!(matches!(error, ExportError::CheckUnreadable { .. }));
    assert!(std::error::Error::source(&error).is_some());
    Ok(())
}

#[test]
fn parse_arguments_rejects_unknown_flag() {
    let error =
        export::parse_arguments(["--bogus".to_owned()]).expect_err("unknown flag must fail");
    let message = error.to_string();
    assert_eq!(error.code(), ErrorCode::InvalidRequest);
    let ExportError::UnknownFlag { argument } = error else {
        panic!("expected UnknownFlag, got {error:?}");
    };
    assert_eq!(argument, "--bogus");
    assert!(message.contains("--bogus"));
    assert!(message.contains("usage: rift-schema-export"));
}

#[test]
fn export_errors_keep_their_command_code_mapping() {
    let extra =
        export::parse_arguments(["first".to_owned(), "second".to_owned(), "third".to_owned()])
            .expect_err("a third positional argument must fail");
    assert_eq!(extra.code(), ErrorCode::InvalidRequest);
    assert!(matches!(extra, ExportError::ExtraArgument { argument } if argument == "third"));
    let missing = ExportError::TemplateToolMissing { name: "search" };
    assert_eq!(missing.code(), ErrorCode::CapabilityUnavailable);
    assert!(missing.to_string().contains("`search`"));
    assert!(std::error::Error::source(&missing).is_none());
}

#[test]
fn check_unreadable_keeps_path_source_and_storage_code() -> TestResult {
    let directory = tempfile::tempdir()?;
    let error =
        export::run(&check_request(&directory)?).expect_err("missing document must fail check");
    assert_eq!(error.code(), ErrorCode::StorageFailure);
    let ExportError::CheckUnreadable { path, source } = &error else {
        panic!("expected CheckUnreadable, got {error:?}");
    };
    assert!(path.ends_with("mcp.json"), "{path:?}");
    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
    assert!(std::error::Error::source(&error).is_some());
    Ok(())
}

#[test]
fn write_failed_keeps_path_source_and_storage_code() -> TestResult {
    let directory = tempfile::tempdir()?;
    let blocked = directory.path().join("blocked");
    fs::write(&blocked, "not a directory")?;
    let request = export::parse_arguments([
        blocked.join("nested").display().to_string(),
        directory.path().join("plugin").display().to_string(),
    ])?;
    let error = export::run(&request).expect_err("writing under a file must fail");
    assert_eq!(error.code(), ErrorCode::StorageFailure);
    let ExportError::WriteFailed { path, .. } = &error else {
        panic!("expected WriteFailed, got {error:?}");
    };
    assert_eq!(path, &blocked.join("nested").join("public"));
    let source = std::error::Error::source(&error).expect("filesystem write source");
    assert!(
        source.downcast_ref::<std::io::Error>().is_some(),
        "filesystem write source is an I/O error: {source}"
    );
    Ok(())
}

#[test]
fn check_mismatch_keeps_path_and_configuration_code() -> TestResult {
    let directory = tempfile::tempdir()?;
    export::run(&write_request(&directory)?)?;
    fs::write(directory.path().join("public/mcp.json"), "{}")?;

    let error =
        export::run(&check_request(&directory)?).expect_err("stale document must fail check");
    assert_eq!(error.code(), ErrorCode::ConfigurationInvalid);
    let ExportError::CheckMismatch { path } = error else {
        panic!("expected CheckMismatch, got {error:?}");
    };
    assert!(path.ends_with("mcp.json"), "{path:?}");
    Ok(())
}

#[test]
fn parse_arguments_rejects_a_third_positional_argument() {
    let error =
        export::parse_arguments(["first".to_owned(), "second".to_owned(), "third".to_owned()])
            .expect_err("a third positional argument must fail");
    let message = error.to_string();
    let ExportError::ExtraArgument { argument } = error else {
        panic!("expected ExtraArgument, got {error:?}");
    };
    assert_eq!(argument, "third");
    assert!(message.contains("third"));
    assert!(message.contains("usage: rift-schema-export"));
}

#[test]
fn check_error_messages_name_path_and_regenerate_command() -> TestResult {
    let directory = tempfile::tempdir()?;
    let document_path = directory
        .path()
        .join("public/mcp.json")
        .display()
        .to_string();
    let check = check_request(&directory)?;

    let missing = export::run(&check).expect_err("missing document must fail check");
    assert!(missing.to_string().contains(&document_path));
    assert!(missing.to_string().contains(REGENERATE_COMMAND));

    export::run(&write_request(&directory)?)?;
    fs::write(directory.path().join("public/mcp.json"), "{}")?;
    let mismatch = export::run(&check).expect_err("stale document must fail check");
    assert!(mismatch.to_string().contains(&document_path));
    assert!(mismatch.to_string().contains(REGENERATE_COMMAND));
    Ok(())
}

#[test]
fn write_failed_names_path_and_usage() -> TestResult {
    let directory = tempfile::tempdir()?;
    let blocked = directory.path().join("blocked");
    fs::write(&blocked, "not a directory")?;
    let request = export::parse_arguments([
        blocked.join("nested").display().to_string(),
        directory.path().join("plugin").display().to_string(),
    ])?;

    let error = export::run(&request).expect_err("writing under a file must fail");
    assert!(matches!(error, ExportError::WriteFailed { .. }));
    assert!(std::error::Error::source(&error).is_some());
    assert!(error.to_string().contains("usage: rift-schema-export"));
    Ok(())
}

#[test]
fn write_failed_when_document_path_is_a_directory() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::create_dir_all(directory.path().join("public/mcp.json"))?;
    let request = write_request(&directory)?;

    let error = export::run(&request).expect_err("writing over a directory must fail");
    assert!(matches!(error, ExportError::WriteFailed { .. }));
    assert!(std::error::Error::source(&error).is_some());
    Ok(())
}

#[test]
fn schema_document_is_deterministic_and_sorted_by_name() -> TestResult {
    let first = rift_mcp::schema::schema_document();
    let second = rift_mcp::schema::schema_document();
    assert_eq!(
        first, second,
        "schema_document must be byte-identical across calls"
    );

    let document: Value = serde_json::from_str(&first)?;
    let tools = document["tools"]
        .as_array()
        .ok_or("tools must be an array")?;
    assert!(!tools.is_empty());

    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().ok_or("tool name must be a string"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "tools must be sorted by name");

    for tool in tools {
        let name = tool["name"].as_str().ok_or("tool name must be a string")?;
        let input_schema = &tool["input_schema"];
        let since = input_schema["rift:since"]
            .as_str()
            .ok_or("every tool input model must declare rift:since")?;
        assert!(
            since.starts_with('v'),
            "tool version must use release spelling: name={name}, since={since}"
        );
        let example = input_schema["examples"]
            .as_array()
            .and_then(|examples| examples.first())
            .ok_or("every tool input model must declare an example")?;
        let validator = jsonschema::validator_for(input_schema)?;
        let failures: Vec<String> = validator
            .iter_errors(example)
            .map(|failure| failure.to_string())
            .collect();
        assert!(
            failures.is_empty(),
            "tool input example must validate: name={name}, failures={failures:#?}"
        );
    }
    Ok(())
}

#[test]
fn tool_listing_matches_the_exported_document_and_stays_sorted() -> TestResult {
    let tools = rift_mcp::schema::tool_listing();
    assert!(!tools.is_empty());
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "tool_listing must be sorted by name");

    let document: Value = serde_json::from_str(&rift_mcp::schema::schema_document())?;
    let exported_names: Vec<&str> = document["tools"]
        .as_array()
        .ok_or("tools must be an array")?
        .iter()
        .map(|tool| tool["name"].as_str().ok_or("tool name must be a string"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        names, exported_names,
        "tool_listing must name the same tools schema_document exports"
    );
    Ok(())
}

/// Resolves a local `$ref` against `root`, or returns `schema` itself.
fn dereference<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(reference) => reference
            .trim_start_matches('#')
            .split('/')
            .skip(1)
            .fold(root, |node, segment| &node[segment]),
        None => schema,
    }
}

/// Every `include` or `exclude` list property under `schema`.
fn selection_lists<'a>(
    schema: &'a Value,
    root: &'a Value,
    path: &str,
    seen: &mut Vec<String>,
    found: &mut Vec<(String, &'a Value)>,
) {
    if let Some(reference) = schema["$ref"].as_str() {
        if seen.iter().any(|visited| visited == reference) {
            return;
        }
        seen.push(reference.to_owned());
    }
    let schema = dereference(schema, root);
    if let Some(properties) = schema["properties"].as_object() {
        for (name, property) in properties {
            let path = format!("{path}.{name}");
            if matches!(name.as_str(), "include" | "exclude") {
                found.push((path.clone(), property));
            }
            selection_lists(property, root, &path, seen, found);
        }
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        for variant in schema[keyword].as_array().into_iter().flatten() {
            selection_lists(variant, root, path, seen, found);
        }
    }
    if schema.get("items").is_some() {
        selection_lists(&schema["items"], root, &format!("{path}[]"), seen, found);
    }
}

/// The problems of one `include` or `exclude` list schema; none for an object of flags or a
/// path-glob list, whose items are free strings by nature.
fn selection_list_problems(property: &Value, root: &Value) -> Vec<&'static str> {
    let property = dereference(property, root);
    let variants: Vec<&Value> = match property["anyOf"].as_array() {
        Some(variants) => variants.iter().map(|v| dereference(v, root)).collect(),
        None => vec![property],
    };
    let Some(array) = variants.iter().find(|variant| variant["type"] == "array") else {
        return Vec::new();
    };
    if array["items"]["$ref"]
        .as_str()
        .is_some_and(|reference| reference.ends_with("/PathPattern"))
    {
        return Vec::new();
    }
    let mut problems = Vec::new();
    let items = dereference(&array["items"], root);
    if items["enum"].as_array().is_none_or(Vec::is_empty) {
        problems.push("items carry no enum");
    }
    problems
}

/// Every `registry` property of `schema` and the schema it resolves to, named by path.
fn registry_properties<'a>(
    schema: &'a Value,
    root: &'a Value,
    path: &str,
    seen: &mut Vec<String>,
    found: &mut Vec<(String, &'a Value)>,
) {
    if let Some(reference) = schema["$ref"].as_str() {
        if seen.iter().any(|visited| visited == reference) {
            return;
        }
        seen.push(reference.to_owned());
    }
    let schema = dereference(schema, root);
    if let Some(properties) = schema["properties"].as_object() {
        for (name, property) in properties {
            let path = format!("{path}.{name}");
            if name == "registry" {
                found.push((path.clone(), property));
            }
            registry_properties(property, root, &path, seen, found);
        }
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        for variant in schema[keyword].as_array().into_iter().flatten() {
            registry_properties(variant, root, path, seen, found);
        }
    }
    if schema.get("items").is_some() {
        registry_properties(&schema["items"], root, &format!("{path}[]"), seen, found);
    }
}

/// Every string a `registry` schema admits is one of an `enum`: no MCP tool accepts a free
/// registry endpoint.
#[test]
fn every_mcp_registry_parameter_is_an_enum() {
    fn free_strings(schema: &Value, root: &Value) -> bool {
        let schema = dereference(schema, root);
        let branches: Vec<&Value> = ["anyOf", "oneOf"]
            .iter()
            .flat_map(|keyword| schema[*keyword].as_array().into_iter().flatten())
            .collect();
        if !branches.is_empty() {
            return branches.iter().any(|branch| free_strings(branch, root));
        }
        if schema.get("items").is_some() && free_strings(&schema["items"], root) {
            return true;
        }
        let string = schema["type"] == "string"
            || schema["type"]
                .as_array()
                .is_some_and(|kinds| kinds.contains(&Value::from("string")));
        string && schema.get("enum").is_none() && schema.get("const").is_none()
    }

    let mut free = Vec::new();
    for tool in rift_mcp::schema::tool_listing() {
        let schema = Value::Object(tool.input_schema.as_ref().clone());
        let mut found = Vec::new();
        registry_properties(&schema, &schema, &tool.name, &mut Vec::new(), &mut found);
        free.extend(
            found
                .into_iter()
                .filter(|(_, property)| free_strings(property, &schema))
                .map(|(path, _)| path),
        );
    }
    assert!(
        free.is_empty(),
        "MCP registry parameters accept free strings: {free:#?}"
    );
}

/// Every `include` and `exclude` list on an MCP tool input or a global API request body names
/// its allowed values as an `enum`.
#[test]
fn every_include_and_exclude_list_is_a_typed_enum() {
    let mut problems = Vec::new();
    for tool in rift_mcp::schema::tool_listing() {
        let schema = Value::Object(tool.input_schema.as_ref().clone());
        let mut found = Vec::new();
        selection_lists(&schema, &schema, &tool.name, &mut Vec::new(), &mut found);
        for (path, property) in found {
            for problem in selection_list_problems(property, &schema) {
                problems.push(format!("MCP {path}: {problem}"));
            }
        }
    }
    let contract = rift_cloud_client::contract::document();
    for (route, operations) in contract["paths"].as_object().into_iter().flatten() {
        for operation in operations
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, op)| op)
        {
            let body = &operation["requestBody"]["content"]["application/json"]["schema"];
            let mut found = Vec::new();
            selection_lists(body, &contract, route, &mut Vec::new(), &mut found);
            for (path, property) in found {
                for problem in selection_list_problems(property, &contract) {
                    problems.push(format!("REST {path}: {problem}"));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "untyped selection lists: {problems:#?}"
    );
}

/// Package source selectors accept canonical registry endpoints, including mirrors.
#[test]
fn edges_source_registry_accepts_canonical_endpoints() {
    for (namespace, registry) in [
        ("cargo", "crates.io"),
        ("npm", "npmjs.org"),
        ("pypi", "pypi.org"),
        ("npm", "registry.example/npm"),
    ] {
        let request = |registry: &str| {
            serde_json::json!({
                "fqdn": "rift://symbol/python/example#parse",
                "source": format!("rift://source?namespace={namespace}&registry={registry}&package=example&path=main.py")
            })
        };
        assert!(
            serde_json::from_value::<rift_protocol::mcp_edges::EdgesParams>(request(registry))
                .is_ok()
        );
        assert!(
            serde_json::from_value::<rift_protocol::mcp_edges::EdgesParams>(request("INVALID/"))
                .is_err()
        );
    }
}

/// Edge sources use the shared address schema and retain each selected registry.
#[test]
fn edges_source_uses_the_shared_source_address_contract() {
    let schema = serde_json::to_value(schemars::schema_for!(rift_protocol::mcp_edges::EdgesParams))
        .expect("edge request schema");
    let source = dereference(&schema["properties"]["source"], &schema);
    let address = source["anyOf"]
        .as_array()
        .expect("optional source")
        .iter()
        .map(|variant| dereference(variant, &schema))
        .find(|variant| variant["type"] == "string")
        .expect("source address");
    let shared = serde_json::to_value(schemars::schema_for!(
        rift_protocol::identity::SourceAddress
    ))
    .expect("shared source schema");
    for key in ["type", "maxLength", "oneOf", "not"] {
        assert_eq!(address[key], shared[key], "source {key}");
    }
    for (namespace, registry, language) in [
        ("cargo", "crates.io", "rust"),
        ("npm", "npmjs.org", "typescript"),
        ("pypi", "pypi.org", "python"),
    ] {
        let request: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/{language}/demo#run"),
            "source": format!("rift://source?namespace={namespace}&registry={registry}&package=demo&revision=1.0.0&path=src/main")
        })).expect("source-selected registry");
        assert_eq!(
            request
                .source
                .as_ref()
                .and_then(|source| source.selector("registry")),
            Some(registry)
        );
    }
}
