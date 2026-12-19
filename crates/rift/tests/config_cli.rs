//! Real-binary checks of `rift config set <property> <value>`.

use crate::test_case;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn run(root: &Path, home: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    let binary = std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
    let mut command = Command::new(binary);
    test_case::with_test_case_name(&mut command);
    command
        .args(arguments)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
}

#[test]
fn test_config_cli_project_and_global_preserve_content_without_reporting() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let original = "# keep\n[source]\nrespect_gitignore = false # choice\n";
    fs::write(&path, original)?;
    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "telemetry.disabled", "true"],
    )?;
    assert!(output.status.success(), "{output:?}");
    let changed = fs::read_to_string(&path)?;
    assert!(changed.starts_with(original));
    assert!(changed.contains("disabled = true"));
    assert!(
        rift_server::load_configuration(root.path())?
            .telemetry
            .disabled
    );
    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "telemetry.disabled", "false"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert!(fs::read_to_string(&path)?.contains("disabled = false"));

    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "--user", "telemetry.disabled", "true"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert!(fs::read_to_string(home.path().join(".rift/config.toml"))?.contains("disabled = true"));
    assert_eq!(fs::read_dir(home.path().join(".rift"))?.count(), 1);
    Ok(())
}

#[test]
fn test_config_cli_path_selects_project_and_conflicts_with_user() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let registered = root.path().join("registered workspace");
    fs::create_dir(&registered)?;
    for path in [
        "registered workspace",
        registered.to_str().ok_or("project path is not UTF-8")?,
    ] {
        let output = run(
            root.path(),
            home.path(),
            &[
                "config",
                "set",
                "--path",
                path,
                "telemetry.disabled",
                "true",
            ],
        )?;
        assert!(output.status.success(), "{output:?}");
        assert!(
            rift_server::load_configuration(&registered)?
                .telemetry
                .disabled
        );
        assert!(!root.path().join("rift.toml").exists());
    }
    let original = fs::read_to_string(registered.join("rift.toml"))?;
    let output = run(
        root.path(),
        home.path(),
        &[
            "config",
            "set",
            "--path",
            "registered workspace",
            "--user",
            "telemetry.disabled",
            "false",
        ],
    )?;
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(registered.join("rift.toml"))?, original);
    assert!(!home.path().join(".rift/config.toml").exists());
    for path in ["missing workspace", "registered workspace/rift.toml"] {
        let output = run(
            root.path(),
            home.path(),
            &[
                "config",
                "set",
                "--path",
                path,
                "telemetry.disabled",
                "true",
            ],
        )?;
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("existing directory"), "{stderr}");
        assert!(stderr.contains("--path"), "{stderr}");
        assert_eq!(fs::read_to_string(registered.join("rift.toml"))?, original);
    }
    assert!(!root.path().join("missing workspace").exists());
    assert!(!root.path().join("rift.toml").exists());
    Ok(())
}

#[test]
fn test_config_cli_refuses_invalid_value_document_and_unknown_key() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    fs::write(&path, "[broken")?;
    for arguments in [
        ["telemetry.disabled", "true"],
        ["telemetry.disabled", "maybe"],
        ["telemetry.unknown", "true"],
    ] {
        assert!(
            !run(
                root.path(),
                home.path(),
                &["config", "set", arguments[0], arguments[1]]
            )?
            .status
            .success()
        );
        assert_eq!(fs::read_to_string(&path)?, "[broken");
    }
    Ok(())
}

/// One accepted write per value kind: boolean, integer, array, table, enumerated string.
#[test]
fn test_config_cli_sets_each_value_type_from_the_schema() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let kept = "# keep\n[source]\nrespect_gitignore = false # choice\n";
    fs::write(
        &path,
        format!("{kept}[languages.rust.lsp]\ncommand = ['old-server']\n"),
    )?;
    for arguments in [
        ["telemetry.disabled", "true"],
        ["server.num_workers", "3"],
        ["languages.rust.include", "['src/**/*.rs']"],
        ["languages.rust.lsp", "{ command = ['rust-analyzer'] }"],
        ["languages.rust.lsp", "{ package_manager = 'cargo' }"],
    ] {
        let output = run(
            root.path(),
            home.path(),
            &["config", "set", arguments[0], arguments[1]],
        )?;
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }
    let written = fs::read_to_string(&path)?;
    let output = run(
        root.path(),
        home.path(),
        &[
            "config",
            "set",
            "languages.rust.lsp.package_manager",
            "cargo",
        ],
    )?;
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains(
            "languages.rust.lsp.package_manager is already \"cargo\". Nothing written, nothing restarted."
        ),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&path)?, written);
    let changed = fs::read_to_string(&path)?;
    assert!(changed.starts_with(kept), "{changed}");
    assert!(!changed.contains("old-server"), "{changed}");
    let configuration = rift_server::load_configuration(root.path())?;
    assert!(configuration.telemetry.disabled);
    assert_eq!(configuration.server.num_workers, 3);
    assert!(changed.contains("package_manager = 'cargo'"), "{changed}");
    assert!(!changed.contains("rust-analyzer"), "{changed}");
    assert!(changed.contains("src/**/*.rs"), "{changed}");
    Ok(())
}

/// Unknown paths, wrong types, values outside an enumeration, and the removed per-feature
/// options are refused, and the file stays byte for byte.
#[test]
fn test_config_cli_refusals_name_the_property_and_keep_the_file() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let original = "# keep\n[telemetry]\ndisabled = false\n";
    fs::write(&path, original)?;
    let cases: [(&[&str], &str); 12] = [
        (&["languages.rustt.lsp", "{ command = ['x'] }"], "rustt"),
        (
            &["profiles.docs", "{ root = 'nonexist' }"],
            "field profiles",
        ),
        (&["profiles.docs.root", "true"], "field profiles"),
        (&["server.num_workers", "-1"], "num_workers"),
        (&["telemetry.disable", "true"], "telemetry.disabled"),
        (&["telemetry.disabled", "1"], "boolean"),
        (&["server.num_workers", "many"], "integer"),
        (&["languages.rust.lsp.package_manager", "pip"], "cargo"),
        (&["--telemetry.disabled=true"], "--telemetry.disabled"),
        (
            &["--language=rust", "--lsp-package-manager=cargo"],
            "--language",
        ),
        (&["telemetry.disabled"], "<VALUE>"),
        (&["telemetry.disabled", "true", "extra"], "extra"),
    ];
    for (arguments, named) in cases {
        let mut command = vec!["config", "set"];
        command.extend_from_slice(arguments);
        let output = run(root.path(), home.path(), &command)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{arguments:?} must be refused");
        assert!(stderr.contains(named), "{arguments:?}: {stderr}");
        assert_eq!(fs::read_to_string(&path)?, original, "{arguments:?}");
    }
    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "--user", "server.num_workers", "3"],
    )?;
    assert!(!output.status.success());
    assert!(!home.path().join(".rift/config.toml").exists());
    Ok(())
}

#[test]
fn test_config_cli_preserves_inline_comments_crlf_and_table_order() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let original = "# header: café\r\nsource.respect_gitignore = false\r\ntelemetry = {\r\n  # setting comment\r\n  disabled = false,\r\n} # table comment\r\n";
    fs::write(&path, original)?;
    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "telemetry.disabled", "true"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(&path)?,
        original.replacen("disabled = false", "disabled = true", 1)
    );
    assert!(
        rift_server::load_configuration(root.path())?
            .telemetry
            .disabled
    );
    Ok(())
}

/// `[projects]` and `[profiles]` apply when `rift mcp` starts, so the write says to reconnect.
#[test]
fn test_config_cli_projects_ask_to_reconnect_the_mcp_clients() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    fs::create_dir(root.path().join("web"))?;
    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "projects.web", "web"],
    )?;
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains(
            "Agents read [projects] when rift mcp starts. Reconnect the MCP client of each agent."
        ),
        "{said}"
    );
    Ok(())
}

/// An equal value prints only its unchanged report: no writing line, and the file keeps its bytes.
#[test]
fn test_config_cli_equal_value_prints_only_the_unchanged_report() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let arguments = ["config", "set", "server.workspaces", "19"];
    let output = run(root.path(), home.path(), &arguments)?;
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)?.contains("Writing the configuration"),
        "a changed value prints the writing line"
    );
    let written = fs::read(&path)?;
    let output = run(root.path(), home.path(), &arguments)?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    let lines: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        lines,
        ["✨ server.workspaces is already 19. Nothing written, nothing restarted."]
    );
    assert_eq!(fs::read(&path)?, written);
    Ok(())
}
