//! Real-binary checks of `rift config set <property> <value>`.

use crate::harness;
use crate::server_cli;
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

#[test]
fn config_cli_sets_timeout_operations_and_preserves_siblings() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    fs::write(
        &path,
        "[server.timeouts]\ngit = '2s'\n[languages.python.lsp]\nembedded = 'ty'\n",
    )?;
    for (property, value) in [
        ("server.timeouts.index", "25s"),
        ("search.timeouts.database", "500ms"),
        ("languages.python.lsp.timeouts.start", "45s"),
    ] {
        let output = run(
            root.path(),
            home.path(),
            &["config", "set", "--no-restart", property, value],
        )?;
        assert!(output.status.success(), "{property}: {output:?}");
    }
    let settings = rift_server::load_configuration(root.path())?;
    assert_eq!(settings.server.timeouts.index.milliseconds(), 25_000);
    assert_eq!(settings.server.timeouts.git.milliseconds(), 2_000);
    assert_eq!(settings.search.timeouts.database.milliseconds(), 500);
    let python = settings
        .resolve_language_lsp("python")
        .ok_or("missing Python configuration")?;
    assert_eq!(python.configuration.timeouts.start.milliseconds(), 45_000);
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
        ["server.limits.cpu", "3"],
        ["server.limits.memory", "8gb"],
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
    assert_eq!(configuration.server.limits.cpu, 3);
    assert_eq!(configuration.server.limits.memory.bytes(), 8 << 30);
    assert!(changed.contains("package_manager = 'cargo'"), "{changed}");
    assert!(!changed.contains("rust-analyzer"), "{changed}");
    assert!(changed.contains("src/**/*.rs"), "{changed}");
    Ok(())
}

/// A property that takes text or a list, and one that takes text or a table, take plain text as
/// written; a value that starts a list or a table is still read as one, and an incorrect one is
/// refused. Regression for <https://github.com/volarized/rift/issues/2126>.
#[test]
fn test_config_cli_takes_plain_text_where_a_property_takes_text_or_a_list_or_table() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    fs::write(&path, "[lsp.shared]\ncommand = ['shared-server']\n")?;
    for [property, value] in [
        ["languages.rust.lsp.command", "rust-analyzer"],
        ["languages.python.lsp", "shared"],
    ] {
        let output = run(
            root.path(),
            home.path(),
            &["config", "set", property, value],
        )?;
        assert!(output.status.success(), "{property} {value}: {output:?}");
    }
    let written = fs::read_to_string(&path)?;
    assert!(written.contains("command = \"rust-analyzer\""), "{written}");
    assert!(written.contains("lsp = \"shared\""), "{written}");
    rift_server::load_configuration(root.path())?;
    for [property, value] in [
        ["languages.rust.lsp.command", "['rust-analyzer'"],
        ["languages.rust.lsp.command", " [rust-analyzer]"],
        ["languages.python.lsp", "{ command = "],
    ] {
        let output = run(
            root.path(),
            home.path(),
            &["config", "set", property, value],
        )?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{value} must be refused");
        assert!(stderr.contains("is not a TOML value"), "{value}: {stderr}");
        assert_eq!(fs::read_to_string(&path)?, written, "{value}");
    }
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
        (&["server.limits.cpu", "-1"], "cpu"),
        (&["telemetry.disable", "true"], "telemetry.disabled"),
        (&["telemetry.disabled", "1"], "boolean"),
        (&["server.limits.cpu", "many"], "integer"),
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
        &["config", "set", "--user", "server.limits.cpu", "3"],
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

/// A `[projects]` entry whose folder does not exist, is a file, or is the project itself is
/// refused and leaves the file as it was, set alone or with the whole table. Another entry
/// that names no folder does not stop a correct one.
#[test]
fn test_config_cli_refuses_a_project_folder_that_does_not_exist() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let path = root.path().join("rift.toml");
    let original = "[projects]\napi = \"gone\"\n";
    fs::write(&path, original)?;
    fs::write(root.path().join("notes"), "no folder")?;
    for (property, value, detail) in [
        ("projects.web", "web", "the folder `web` does not exist"),
        ("projects.web", "notes", "`notes` is not a folder"),
        ("projects.web", ".", "registration names the primary root"),
        (
            "projects",
            "{ web = 'web' }",
            "the folder `web` does not exist",
        ),
    ] {
        let refused = run(
            root.path(),
            home.path(),
            &["config", "set", property, value],
        )?;
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(detail), "{value}: {stderr}");
        assert!(stderr.contains("name web"), "{value}: {stderr}");
        assert_eq!(fs::read_to_string(&path)?, original, "{value}");
    }

    fs::create_dir(root.path().join("web"))?;
    let written = run(
        root.path(),
        home.path(),
        &["config", "set", "projects.web", "web"],
    )?;
    assert!(written.status.success(), "{written:?}");
    assert!(fs::read_to_string(&path)?.contains("web = \"web\""));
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
    let modified = fs::metadata(&path)?.modified()?;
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
        [harness::status_text(
            "✨ server.workspaces is already 19. Nothing written, nothing restarted."
        )]
    );
    assert_eq!(fs::read(&path)?, written);
    assert_eq!(fs::metadata(&path)?.modified()?, modified);
    Ok(())
}

/// Runs the real binary in `folder` under the [`harness::test_home`], where a server it starts
/// registers, with plain output.
fn rift_in(folder: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    let mut command = Command::new(harness::rift_binary());
    harness::with_test_home(test_case::with_test_case_name(&mut command));
    command
        .args(arguments)
        .current_dir(folder)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .output()
}

/// The pid of the server that serves `root`, from its lock document.
fn serving_pid(root: &Path) -> Result<u32, Box<dyn std::error::Error>> {
    let document: rift_protocol::lock::ServerLock = serde_json::from_slice(&fs::read(
        rift_mcp::repository::serving_state_directory(root).join("server.json"),
    )?)?;
    Ok(document.pid)
}

/// The `--json` document of a completed `rift config set`.
fn document(output: &Output) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    assert!(output.status.success(), "{output:?}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The lines of stdout, without the last line break.
fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

/// Checks `answer`, a `rift config set --json` document, against the outcome schema the CLI
/// reference exports.
fn matches_the_schema(answer: &serde_json::Value) -> TestResult {
    let reference = rift::reference::reference()?;
    let schema = reference
        .commands
        .iter()
        .find(|command| {
            command
                .path
                .iter()
                .map(String::as_str)
                .eq(["config", "set"])
        })
        .and_then(|command| command.outcome_schema.as_ref())
        .ok_or("rift config set must have an outcome schema")?;
    jsonschema::validator_for(&serde_json::to_value(schema)?)?
        .validate(answer)
        .map_err(|error| format!("{answer} breaks the config set schema: {error}"))?;
    Ok(())
}

/// A port change held with `--no-restart` keeps the serving process and port. A later
/// change through `--path` starts a new process on the new port and keeps the caller's server.
#[test]
fn test_config_cli_server_port_restarts_the_server_selected_by_path() -> TestResult {
    let directory = harness::workspace()?;
    let caller = harness::workspace()?;
    let root = directory.path();
    let _cleanup = harness::StopOnDrop::new(root);
    let _caller_cleanup = harness::StopOnDrop::new(caller.path());
    let failure_window = harness::FailureWindow::begin(root);
    for folder in [root, caller.path()] {
        rift_history::fixture::init(folder);
        rift_history::fixture::commit_all(folder, "add the workspace");
        let started = rift_in(folder, &["server", "start"])?;
        assert!(started.status.success(), "{started:?}");
    }
    let first = server_cli::serving_document(root).ok_or("the started server serves")?;
    let caller_pid = serving_pid(caller.path())?;
    let held_port = harness::assigned_port()?.to_string();
    let skipped = document(&rift_in(
        root,
        &[
            "--json",
            "config",
            "set",
            "server.port",
            &held_port,
            "--no-restart",
        ],
    )?)?;
    assert_eq!(skipped["server"]["action"], "skipped", "{skipped}");
    assert_eq!(
        rift_server::load_configuration(root)?.server.port,
        Some(held_port.parse()?)
    );
    // Let the configuration watch read the held change.
    std::thread::sleep(std::time::Duration::from_secs(4));
    let held = server_cli::serving_document(root).ok_or("the held server still serves")?;
    assert_eq!(held.pid, first.pid);
    assert_eq!(held.port, first.port);

    let file = root.join("rift.toml");
    let written = fs::read(&file)?;
    let modified = fs::metadata(&file)?.modified()?;
    let unchanged = document(&rift_in(
        root,
        &["--json", "config", "set", "server.port", &held_port],
    )?)?;
    assert_eq!(unchanged["outcome"], "unchanged", "{unchanged}");
    assert_eq!(unchanged["server"]["action"], "unchanged");
    assert_eq!(fs::read(&file)?, written);
    assert_eq!(fs::metadata(&file)?.modified()?, modified);
    assert_eq!(serving_pid(root)?, first.pid);

    let port = loop {
        let port = harness::assigned_port()?.to_string();
        if port != held_port {
            break port;
        }
    };
    let folder = root.to_str().ok_or("the fixture path is UTF-8")?;
    let restarted = document(&rift_in(
        caller.path(),
        &[
            "--json",
            "config",
            "set",
            "server.port",
            &port,
            "--path",
            folder,
        ],
    )?)?;
    let second = server_cli::serving_document(root).ok_or("the new server serves")?;
    assert_ne!(second.pid, first.pid);
    assert_ne!(second.port, first.port);
    assert_eq!(second.port.to_string(), port);
    assert_eq!(restarted["server"]["action"], "restarted", "{restarted}");
    assert_eq!(restarted["server"]["stopped"]["outcome"], "stopped");
    assert_eq!(restarted["server"]["started"]["pid"], second.pid);
    assert_eq!(restarted["server"]["started"]["port"], second.port);
    assert_eq!(
        rift_server::load_configuration(root)?.server.port,
        Some(second.port)
    );

    assert_eq!(serving_pid(caller.path())?, caller_pid);
    failure_window.passed();
    Ok(())
}

/// Live properties and user telemetry writes keep the process that already serves the folder.
#[test]
fn test_config_cli_live_and_user_writes_keep_the_running_server() -> TestResult {
    let directory = harness::workspace()?;
    let home = tempfile::tempdir()?;
    let root = directory.path();
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    let _cleanup = harness::StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = run(root, home.path(), &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = serving_pid(root)?;
    let live = document(&run(
        root,
        home.path(),
        &["--json", "config", "set", "source.exclude", r#"["out/**"]"#],
    )?)?;
    assert_eq!(live["outcome"], "written", "{live}");
    assert_eq!(live["server"]["action"], "applies_live", "{live}");
    assert_eq!(serving_pid(root)?, first);
    for user in [false, true] {
        for value in ["true", "false"] {
            let mut arguments = vec!["--json", "config", "set", "telemetry.disabled", value];
            if user {
                arguments.push("--user");
            }
            let answer = document(&run(root, home.path(), &arguments)?)?;
            assert_eq!(answer["outcome"], "written", "{arguments:?}: {answer}");
            assert_eq!(answer["server"]["action"], "applies_live", "{answer}");
            let path = if user {
                home.path().join(".rift/config.toml")
            } else {
                root.join("rift.toml")
            };
            assert!(fs::read_to_string(path)?.contains(&format!("disabled = {value}")));
            assert_eq!(serving_pid(root)?, first, "{arguments:?}");
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(4));
    let serving = server_cli::serving_document(root).ok_or("the same server still serves")?;
    assert_eq!(serving.pid, first);
    failure_window.passed();
    Ok(())
}

/// With a server running: `--no-restart` writes only and the server keeps its pid; a live
/// property is applied by the running server; a property the server reads at its start
/// restarts it, from the folder itself and through `--path`.
#[test]
fn test_config_cli_running_server_restarts_skips_and_applies_live() -> TestResult {
    let directory = harness::workspace()?;
    let root = directory.path();
    // A Git repository: its server watches the main worktree's rift.toml.
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    let _cleanup = harness::StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift_in(root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = serving_pid(root)?;
    let started_with = rift_protocol::configuration::ServerConfiguration::default()
        .limits
        .cpu;

    let skipped = rift_in(
        root,
        &["config", "set", "server.limits.cpu", "5", "--no-restart"],
    )?;
    assert!(skipped.status.success(), "{skipped:?}");
    // Every output names the file by its canonical folder, from inside it and through `--path`.
    let file = harness::printed_path(&root.join("rift.toml"))?;
    assert_eq!(
        said(&skipped),
        harness::status_text(&format!(
            "✨ configuration written: {file}\n💡 The running server keeps server.limits.cpu = {started_with} until it restarts:\n\n    rift server restart"
        ))
    );
    assert_eq!(serving_pid(root)?, first, "--no-restart keeps the server");
    // A second write names the value the server started with, not the one the file held.
    let again = rift_in(
        root,
        &["config", "set", "server.limits.cpu", "6", "--no-restart"],
    )?;
    assert!(again.status.success(), "{again:?}");
    assert!(
        said(&again).ends_with(&harness::status_text(&format!(
            "💡 The running server keeps server.limits.cpu = {started_with} until it restarts:\n\n    rift server restart"
        ))),
        "{}",
        said(&again)
    );
    let skipped = document(&rift_in(
        root,
        &[
            "--json",
            "config",
            "set",
            "server.limits.cpu",
            "7",
            "--no-restart",
        ],
    )?)?;
    matches_the_schema(&skipped)?;
    assert_eq!(skipped["server"]["action"], "skipped", "{skipped}");

    let live = rift_in(
        root,
        &["config", "set", "source.exclude", r#"["target/**"]"#],
    )?;
    assert!(live.status.success(), "{live:?}");
    assert!(
        said(&live).ends_with(&harness::status_text(
            "💡 The running server applies source.exclude now and rebuilds the index. No restart is needed."
        )),
        "{}",
        said(&live)
    );
    let live = document(&rift_in(
        root,
        &["--json", "config", "set", "source.exclude", r#"["out/**"]"#],
    )?)?;
    assert_eq!(live["server"]["action"], "applies_live", "{live}");
    let limit = rift_in(root, &["config", "set", "server.workspaces", "19"])?;
    assert!(limit.status.success(), "{limit:?}");
    assert!(
        said(&limit).ends_with(&harness::status_text(
            "💡 The running server applies server.workspaces now. No restart is needed."
        )),
        "{}",
        said(&limit)
    );
    let limit = document(&rift_in(
        root,
        &["--json", "config", "set", "server.workspaces", "18"],
    )?)?;
    matches_the_schema(&limit)?;
    assert_eq!(limit["server"]["action"], "applies_live", "{limit}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let serving = server_cli::serving_document(root).ok_or("the server still serves")?;
        assert_eq!(serving.pid, first, "the same process takes the limit over");
        assert_eq!(serving.server.limits.cpu, started_with, "the held value");
        if serving.server.workspaces == 18 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the lock document keeps the earlier limit"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The server's watch reads rift.toml at each event of its file watcher and at least every
    // second: past both, the held value and the live edits after it keep the server.
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(
        serving_pid(root)?,
        first,
        "a live property written after a held one keeps the server"
    );

    let restarted = rift_in(root, &["config", "set", "server.limits.cpu", "5"])?;
    assert!(restarted.status.success(), "{restarted:?}");
    // The live exclude above starts a rebuild, which the restart may still find running.
    let stopped_build = harness::status_text("✋ Index build stopped");
    let text = said(&restarted)
        .lines()
        .filter(|line| !line.starts_with(&stopped_build))
        .collect::<Vec<_>>()
        .join("\n");
    let second = serving_pid(root)?;
    assert_ne!(second, first, "the restart starts a new server");
    assert!(
        text.starts_with(&harness::status_text(&format!(
            "✨ configuration written: {file}\n⏳ Restarting the rift server, so that it uses server.limits.cpu = 5\n🛑 rift server stopped\n🚀 rift server listening on 127.0.0.1:"
        ))),
        "{text}"
    );
    assert!(text.ends_with(&format!(" (pid {second})")), "{text}");

    let parent = root.parent().ok_or("the fixture has a parent folder")?;
    let folder = root.to_str().ok_or("the fixture path is UTF-8")?;
    let restarted = document(&rift_in(
        parent,
        &[
            "--json",
            "config",
            "set",
            "--path",
            folder,
            "server.limits.cpu",
            "7",
        ],
    )?)?;
    let third = serving_pid(root)?;
    assert_ne!(third, second, "--path restarts the server of that folder");
    assert_eq!(restarted["outcome"], "written", "{restarted}");
    assert_eq!(restarted["path"], file, "{restarted}");
    assert_eq!(restarted["server"]["action"], "restarted", "{restarted}");
    assert_eq!(
        restarted["server"]["stopped"],
        serde_json::json!({ "outcome": "stopped" })
    );
    assert_eq!(restarted["server"]["started"]["outcome"], "listening");
    assert_eq!(restarted["server"]["started"]["pid"], third);
    assert_eq!(rift_server::load_configuration(root)?.server.limits.cpu, 7);

    failure_window.passed();
    Ok(())
}

/// In a Git repository, values a `rift config set --no-restart` held for one server hold
/// nothing for its replacement: after an explicit restart, an edit of the main worktree's
/// rift.toml away from the held value and an edit back to it each restart the server with
/// the file's value.
#[test]
fn test_config_cli_held_values_end_with_the_server_they_were_held_for() -> TestResult {
    let directory = harness::workspace()?;
    let root = fs::canonicalize(directory.path())?;
    rift_history::fixture::init(&root);
    rift_history::fixture::commit_all(&root, "add the workspace");
    let _cleanup = harness::StopOnDrop::new(&root);
    let failure_window = harness::FailureWindow::begin(&root);
    let started = rift_in(&root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let held = rift_in(
        &root,
        &["config", "set", "server.limits.cpu", "5", "--no-restart"],
    )?;
    assert!(held.status.success(), "{held:?}");
    let restarted = rift_in(&root, &["server", "restart"])?;
    assert!(restarted.status.success(), "{restarted:?}");
    let (pid, cpu) = repository_server(&root)?;
    assert_eq!(cpu, 5, "the restart applies the held value");

    let file = root.join("rift.toml");
    let pid = edited_and_restarted(&root, &file, ("cpu = 5", "cpu = 6"), pid)?;
    assert_eq!(repository_server(&root)?.1, 6);
    edited_and_restarted(&root, &file, ("cpu = 6", "cpu = 5"), pid)?;
    assert_eq!(
        repository_server(&root)?.1,
        5,
        "an edit back to a value held for an earlier server restarts and applies it"
    );
    failure_window.passed();
    Ok(())
}

/// The pid and `server.limits.cpu` of the server of the Git repository at `root`, from its
/// lock document.
fn repository_server(root: &Path) -> Result<(u32, u64), Box<dyn std::error::Error>> {
    let document: rift_protocol::lock::ServerLock = serde_json::from_slice(&fs::read(
        rift_mcp::repository::serving_state_directory(root).join("server.json"),
    )?)?;
    Ok((document.pid, document.server.limits.cpu))
}

/// Replaces `edit.0` with `edit.1` in `file` and waits for the watch of the server of the
/// Git repository at `root` to replace the server that runs as `pid`; answers the pid of its
/// replacement.
fn edited_and_restarted(
    root: &Path,
    file: &Path,
    edit: (&str, &str),
    pid: u32,
) -> Result<u32, Box<dyn std::error::Error>> {
    let text = fs::read_to_string(file)?;
    assert!(text.contains(edit.0), "{text}");
    fs::write(file, text.replace(edit.0, edit.1))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Some(next) = server_cli::serving_document(root)
            && next.pid != pid
        {
            return Ok(next.pid);
        }
    }
    Err(format!("the edit to {} restarted no server", edit.1).into())
}

/// The server reads an uncommitted server-start edit in the main worktree, even on
/// another branch. The same edit in a linked worktree keeps the running server's settings.
#[test]
fn test_config_cli_uncommitted_main_edit_restarts_but_linked_edit_keeps_the_server() -> TestResult {
    let directory = harness::workspace()?;
    let root = fs::canonicalize(directory.path())?;
    let file = root.join("rift.toml");
    let original = fs::read_to_string(&file)?.replace("[server]\n", "[server]\nlimits.cpu = 5\n");
    fs::write(&file, &original)?;
    rift_history::fixture::init(&root);
    rift_history::fixture::commit_all(&root, "add the workspace");
    rift_history::fixture::git(&root, &["checkout", "-qb", "agent-a"]);
    let linked_parent = tempfile::tempdir()?;
    let linked = linked_parent.path().join("codex-1");
    rift_history::fixture::git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
        ],
    );
    let _cleanup = harness::StopOnDrop::new(&root);
    let failure_window = harness::FailureWindow::begin(&root);
    // Starting from the linked worktree still reads the main worktree's file.
    let started = rift_in(&linked, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = server_cli::serving_document(&root).ok_or("the started server serves")?;
    assert_eq!(first.server.limits.cpu, 5);
    assert_eq!(
        server_cli::serving_document(&linked)
            .ok_or("the linked worktree shares the server")?
            .pid,
        first.pid
    );

    let changed = original.replace("limits.cpu = 5", "limits.cpu = 6");
    fs::write(linked.join("rift.toml"), &changed)?;
    // Keep checking past the configuration watch's tick and settle.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        let serving = server_cli::serving_document(&root).ok_or("the main server still serves")?;
        assert_eq!(serving.pid, first.pid, "the linked edit keeps the process");
        assert_eq!(serving.server.limits.cpu, 5);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let next = edited_and_restarted(
        &root,
        &file,
        ("limits.cpu = 5", "limits.cpu = 6"),
        first.pid,
    )?;
    let second = server_cli::serving_document(&root).ok_or("the replacement serves")?;
    assert_eq!(second.pid, next);
    assert_eq!(
        second.server.limits.cpu, 6,
        "the main edit applies without a commit"
    );
    assert_eq!(
        server_cli::serving_document(&linked)
            .ok_or("the linked worktree shares the replacement")?
            .pid,
        next
    );
    assert_eq!(fs::read_to_string(&file)?, changed);
    rift_history::fixture::git(&root, &["diff", "--exit-code", "--cached", "HEAD"]);
    failure_window.passed();
    Ok(())
}

/// A start that fails after the stop exits 1 with `config_restart_failed`, and the new value
/// stays in the file.
#[test]
fn test_config_cli_failed_restart_exits_one_and_keeps_the_value() -> TestResult {
    let directory = harness::workspace()?;
    let root = directory.path();
    let _cleanup = harness::StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift_in(root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");

    let held = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = held.local_addr()?.port().to_string();
    let failed = rift_in(root, &["config", "set", "server.port", &port])?;
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("the configuration was written, but the rift server did not restart"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("port {port} on 127.0.0.1 is in use")),
        "the error names the port: {stderr}"
    );
    assert!(stderr.contains("code: config_restart_failed"), "{stderr}");
    assert!(
        stderr.contains(
            "hint: fix the value, for example `rift config set server.port 39123`, then start the server with `rift server start`"
        ),
        "{stderr}"
    );
    assert!(
        said(&failed).contains(&harness::status_text("🛑 rift server stopped")),
        "{}",
        said(&failed)
    );
    let configuration = rift_server::load_configuration(root)?;
    assert_eq!(
        configuration.server.port.map(|port| port.to_string()),
        Some(port)
    );
    drop(held);

    // The hint's two commands bring a server back on the fixed value.
    let fixed = harness::assigned_port()?.to_string();
    let written = document(&rift_in(
        root,
        &["--json", "config", "set", "server.port", &fixed],
    )?)?;
    assert_eq!(written["server"]["action"], "not_running", "{written}");
    let started = rift_in(root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let serving = server_cli::serving_document(root).ok_or("the started server serves")?;
    assert_eq!(serving.port.to_string(), fixed);
    failure_window.passed();
    Ok(())
}

/// Without a server: a start property and a live property name the next start, `[projects]`
/// asks to reconnect, telemetry says nothing more, and an equal value is unchanged; no server
/// starts.
#[test]
fn test_config_cli_without_a_server_starts_nothing() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let folder = fs::canonicalize(root.path())?;
    let name = folder
        .file_name()
        .ok_or("the fixture has a name")?
        .to_string_lossy()
        .into_owned();
    fs::create_dir(root.path().join("web"))?;
    fs::create_dir(root.path().join("app"))?;

    let output = run(
        root.path(),
        home.path(),
        &["config", "set", "server.workspaces", "19"],
    )?;
    assert!(output.status.success(), "{output:?}");
    let file = harness::printed_path(&folder.join("rift.toml"))?;
    assert_eq!(
        said(&output),
        harness::status_text(&format!(
            "✨ configuration written: {file}\n💤 No rift server runs for {name}. Its next start reads server.workspaces = 19."
        ))
    );
    let cases: [(&[&str], &str); 6] = [
        (&["server.workspaces", "18"], "not_running"),
        (&["server.port", "39123"], "not_running"),
        (&["source.exclude", r#"["target/**"]"#], "not_running"),
        (&["projects.web", "web"], "reconnect_clients"),
        (&["telemetry.disabled", "true"], "applies_live"),
        (&["telemetry.disabled", "true"], "unchanged"),
    ];
    for (arguments, action) in cases {
        let mut command = vec!["--json", "config", "set"];
        command.extend_from_slice(arguments);
        let answer = document(&run(root.path(), home.path(), &command)?)?;
        assert_eq!(
            answer["server"]["action"], action,
            "{arguments:?}: {answer}"
        );
    }
    let projects = run(
        root.path(),
        home.path(),
        &["config", "set", "projects.web", "app"],
    )?;
    assert!(
        said(&projects).ends_with(&harness::status_text(
            "💡 Agents read [projects] when rift mcp starts. Reconnect the MCP client of each agent."
        )),
        "{}",
        said(&projects)
    );
    let telemetry = run(
        root.path(),
        home.path(),
        &["config", "set", "telemetry.disabled", "false"],
    )?;
    assert_eq!(
        said(&telemetry),
        harness::status_text(&format!("✨ configuration written: {file}"))
    );
    assert!(!root.path().join(".rift/server.json").exists());
    Ok(())
}

/// A server-start property written in a linked worktree, or in a folder below the main
/// worktree's root, restarts nothing, `--no-restart` or not, and names the main worktree's
/// file; a live property there applies as before.
#[test]
fn test_config_cli_other_folders_restart_nothing_and_name_the_main_file() -> TestResult {
    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let main = directory.path().join("main");
    fs::create_dir(&main)?;
    rift_history::fixture::init(&main);
    fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    rift_history::fixture::commit_all(&main, "add the workspace");
    rift_history::fixture::git(&main, &["worktree", "add", "-q", "--detach", "../agent-a"]);
    let main = fs::canonicalize(&main)?;
    let linked = fs::canonicalize(directory.path().join("agent-a"))?;

    let output = run(
        &linked,
        home.path(),
        &["config", "set", "server.workspaces", "19"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        said(&output),
        harness::status_text(&format!(
            "✨ configuration written: {}\n💡 Nothing restarted. The server reads rift.toml of the main worktree only:\n\n    rift config set --path {} server.workspaces 19",
            harness::printed_path(&linked.join("rift.toml"))?,
            harness::command_path(&main)?
        ))
    );
    for arguments in [
        &["--json", "config", "set", "server.workspaces", "18"][..],
        &[
            "--json",
            "config",
            "set",
            "logs.retention_records",
            "500",
            "--no-restart",
        ][..],
    ] {
        let answer = document(&run(&linked, home.path(), arguments)?)?;
        matches_the_schema(&answer)?;
        assert_eq!(answer["server"]["action"], "skipped", "{answer}");
        assert_eq!(
            answer["server"]["root"],
            harness::printed_path(&main)?,
            "{answer}"
        );
    }
    let live = document(&run(
        &linked,
        home.path(),
        &[
            "--json",
            "config",
            "set",
            "source.exclude",
            r#"["target/**"]"#,
        ],
    )?)?;
    matches_the_schema(&live)?;
    assert_eq!(live["server"]["action"], "not_running", "{live}");

    // A project folder below the main worktree's root, from inside it or through --path.
    let web = main.join("web");
    fs::create_dir(&web)?;
    let output = run(
        &web,
        home.path(),
        &["config", "set", "server.workspaces", "19"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        said(&output),
        harness::status_text(&format!(
            "✨ configuration written: {}\n💡 Nothing restarted. The server reads rift.toml of the main worktree only:\n\n    rift config set --path {} server.workspaces 19",
            harness::printed_path(&web.join("rift.toml"))?,
            harness::command_path(&main)?
        ))
    );
    let answer = document(&run(
        &main,
        home.path(),
        &[
            "--json",
            "config",
            "set",
            "server.workspaces",
            "18",
            "--path",
            "web",
        ],
    )?)?;
    assert_eq!(answer["server"]["action"], "skipped", "{answer}");
    assert_eq!(
        answer["server"]["root"],
        harness::printed_path(&main)?,
        "{answer}"
    );
    assert!(!main.join("rift.toml").exists());
    Ok(())
}

/// The server reads `[providers.history]` of each worktree from that worktree's own file when
/// it starts: a write in a linked worktree keeps the server and asks for a restart, one in a
/// folder below it names the worktree's root, and one in the main worktree restarts.
#[test]
fn test_config_cli_history_restarts_from_main_and_asks_in_a_linked_worktree() -> TestResult {
    const PROPERTY: &str = "providers.history.max_revisions";
    let directory = harness::workspace()?;
    let main = fs::canonicalize(directory.path())?;
    rift_history::fixture::init(&main);
    rift_history::fixture::commit_all(&main, "add the workspace");
    let linked_parent = tempfile::tempdir()?;
    let linked = linked_parent.path().join("agent-a");
    rift_history::fixture::git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
        ],
    );
    let linked = fs::canonicalize(linked)?;
    let nested = linked.join("nested");
    fs::create_dir(&nested)?;
    let _cleanup = harness::StopOnDrop::new(&main);
    let failure_window = harness::FailureWindow::begin(&main);
    let started = rift_in(&main, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = serving_pid(&main)?;

    let output = rift_in(&linked, &["config", "set", PROPERTY, "7"])?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        said(&output),
        harness::status_text(&format!(
            "✨ configuration written: {}\n💡 The running server may keep its value of {PROPERTY} until it restarts:\n\n    rift server restart",
            harness::printed_path(&linked.join("rift.toml"))?,
        ))
    );
    let answer = document(&rift_in(
        &linked,
        &["--json", "config", "set", PROPERTY, "8"],
    )?)?;
    matches_the_schema(&answer)?;
    assert_eq!(
        answer["server"],
        serde_json::json!({ "action": "skipped" }),
        "{answer}"
    );
    let output = rift_in(&nested, &["config", "set", PROPERTY, "7"])?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        said(&output),
        harness::status_text(&format!(
            "✨ configuration written: {}\n💡 Nothing restarted. The server reads rift.toml at the worktree's root only:\n\n    rift config set --path {} {PROPERTY} 7",
            harness::printed_path(&nested.join("rift.toml"))?,
            harness::command_path(&linked)?
        ))
    );
    assert_eq!(
        serving_pid(&main)?,
        first,
        "the linked writes keep the server"
    );

    let restarted = rift_in(&main, &["config", "set", PROPERTY, "7"])?;
    assert!(restarted.status.success(), "{restarted:?}");
    assert!(
        said(&restarted).contains(&harness::status_text(&format!(
            "⏳ Restarting the rift server, so that it uses {PROPERTY} = 7"
        ))),
        "{}",
        said(&restarted)
    );
    assert_ne!(serving_pid(&main)?, first, "the main write restarts");
    failure_window.passed();
    Ok(())
}

/// A hold the running server cannot be given writes nothing: `--no-restart` exits 1 with
/// `config_hold_failed`, the file keeps its bytes, and the server keeps running past the
/// next turn of its watch.
#[test]
fn test_config_cli_failed_hold_writes_nothing_and_keeps_the_server() -> TestResult {
    let directory = harness::workspace()?;
    let root = fs::canonicalize(directory.path())?;
    rift_history::fixture::init(&root);
    rift_history::fixture::commit_all(&root, "add the workspace");
    let _cleanup = harness::StopOnDrop::new(&root);
    let failure_window = harness::FailureWindow::begin(&root);
    let started = rift_in(&root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = serving_pid(&root)?;
    fs::create_dir_all(
        rift_mcp::repository::serving_state_directory(&root)
            .join(rift_mcp::repository::CONFIGURATION_HOLD_FILE_NAME),
    )?;
    let file = root.join("rift.toml");
    let before = fs::read(&file).ok();

    let refused = rift_in(
        &root,
        &["config", "set", "server.limits.cpu", "5", "--no-restart"],
    )?;
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("code: config_hold_failed"), "{stderr}");
    assert_eq!(fs::read(&file).ok(), before, "nothing written");
    // Past the watch's tick and its settle.
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(serving_pid(&root)?, first, "the server keeps running");
    failure_window.passed();
    Ok(())
}

/// A failed configuration write restores the hold of the last successful write, so the
/// server keeps its settings after the watch settles.
#[cfg(unix)]
#[test]
fn test_config_cli_failed_write_restores_the_previous_hold() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = harness::workspace()?;
    let root = fs::canonicalize(directory.path())?;
    rift_history::fixture::init(&root);
    rift_history::fixture::commit_all(&root, "add the workspace");
    let _cleanup = harness::StopOnDrop::new(&root);
    let failure_window = harness::FailureWindow::begin(&root);
    let started = rift_in(&root, &["server", "start"])?;
    assert!(started.status.success(), "{started:?}");
    let first = serving_pid(&root)?;
    let held = rift_in(
        &root,
        &["config", "set", "server.limits.cpu", "5", "--no-restart"],
    )?;
    assert!(held.status.success(), "{held:?}");
    let hold_file = rift_mcp::repository::serving_state_directory(&root)
        .join(rift_mcp::repository::CONFIGURATION_HOLD_FILE_NAME);
    let previous_hold = fs::read(&hold_file)?;
    let file = root.join("rift.toml");
    let previous_file = fs::read(&file)?;
    let permissions = fs::metadata(&root)?.permissions();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555))?;
    let refused = rift_in(
        &root,
        &["config", "set", "server.limits.cpu", "6", "--no-restart"],
    );
    // Restore directory access before any assertion or error returns to fixture cleanup.
    fs::set_permissions(&root, permissions)?;
    let refused = refused?;
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("code: internal_error"), "{stderr}");
    assert!(
        stderr.contains("configuration could not be written: ./rift.toml:"),
        "{stderr}"
    );
    assert_eq!(fs::read(&file)?, previous_file);
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert_eq!(serving_pid(&root)?, first, "the server keeps running");
    assert_eq!(fs::read(&hold_file)?, previous_hold);
    failure_window.passed();
    Ok(())
}
