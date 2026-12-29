//! Real-binary checks of the global output flags: the `--json` failure document, the
//! plain error a pipe reads, and the exit codes.

use crate::test_case;

use std::path::Path;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A proxy address nothing listens on, so `rift update` fails fast with no network.
const DEAD_PROXY: &str = "http://127.0.0.1:9";

/// Runs `rift` with every input the output decision reads set here, never taken from the
/// runner: a UTF-8 locale and a Windows Terminal session, so glyphs draw on every platform,
/// and no `NO_COLOR`, `CLICOLOR_FORCE`, or `CI`.
/// Release requests use a dead proxy. The test collector stays reachable on loopback.
fn rift(root: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    command(root, arguments).output()
}

/// The command [`rift`] runs, for a test that changes one more input.
fn command(root: &Path, arguments: &[&str]) -> Command {
    let binary = std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
    let mut command = Command::new(binary);
    crate::harness::with_test_home(test_case::with_test_case_name(&mut command));
    command
        .args(arguments)
        .current_dir(root)
        .env("HTTP_PROXY", DEAD_PROXY)
        .env("HTTPS_PROXY", DEAD_PROXY)
        .env_remove("no_proxy")
        .env("NO_PROXY", "127.0.0.1")
        .env("LANG", "C.UTF-8")
        .env("WT_SESSION", "rift-output-cli")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CI");
    command
}

#[test]
fn a_json_failure_is_one_document_on_stderr_and_exits_one() -> TestResult {
    let root = tempfile::tempdir()?;
    let output = rift(root.path(), &["update", "--json"])?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        output.stdout.is_empty(),
        "a failure prints nothing on stdout"
    );
    let stderr = String::from_utf8(output.stderr)?;
    let document: serde_json::Value = serde_json::from_str(stderr.trim_end())?;
    assert_eq!(document["command"], "update", "{stderr}");
    let code = document["error"]["code"].as_str().unwrap_or_default();
    assert!(code.starts_with("update_"), "{stderr}");
    let slug = document["error"]["slug"].as_str().unwrap_or_default();
    assert!(slug.starts_with("rift.cli.update_"), "{stderr}");
    let message = document["error"]["message"]
        .as_str()
        .ok_or("error message")?;
    assert_eq!(
        message.matches("retry `rift update`").count(),
        1,
        "{stderr}"
    );
    assert!(document["error"]["causes"].is_array(), "{stderr}");
    assert!(
        stderr.is_ascii(),
        "no glyph and no escape byte in JSON: {stderr}"
    );
    Ok(())
}

#[test]
fn a_piped_failure_keeps_the_ascii_error_tree() -> TestResult {
    let root = tempfile::tempdir()?;
    let output = rift(root.path(), &["update"])?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr
            .lines()
            .next()
            .is_some_and(|line| line.ends_with("Checking the latest rift release...")),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .nth(1)
            .is_some_and(|line| line.starts_with("[error] ")),
        "{stderr}"
    );
    assert!(stderr.contains("\n\n    code: update_"), "{stderr}");
    assert!(stderr.contains("\n    hint: "), "{stderr}");
    assert_eq!(stderr.matches("retry `rift update`").count(), 1, "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr}");
    let forced = rift(root.path(), &["update", "--color", "always"])?;
    let stderr = String::from_utf8(forced.stderr)?;
    assert!(
        stderr
            .lines()
            .next()
            .is_some_and(|line| line.ends_with("Checking the latest rift release...")),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .nth(1)
            .is_some_and(|line| line.starts_with("[error] ")),
        "{stderr}"
    );
    assert!(stderr.lines().skip(1).all(str::is_ascii), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr}");
    Ok(())
}

#[test]
fn refused_arguments_exit_two() -> TestResult {
    let root = tempfile::tempdir()?;
    for arguments in [
        ["--color", "sometimes", "index", "info"].as_slice(),
        ["-q", "-v", "index", "info"].as_slice(),
        ["mcp", "--json"].as_slice(),
    ] {
        let output = rift(root.path(), arguments)?;
        assert_eq!(output.status.code(), Some(2), "{arguments:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
    }
    Ok(())
}

#[test]
fn a_json_outcome_names_its_command() -> TestResult {
    let root = tempfile::tempdir()?;
    let output = rift(root.path(), &["--json", "config", "recommend"])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    let document: serde_json::Value = serde_json::from_str(stdout.trim_end())?;
    assert_eq!(document["command"], "config recommend", "{stdout}");
    assert!(document["outcome"].is_string(), "{stdout}");
    Ok(())
}

/// Quiet must retain every command group after the global report policy runs.
#[test]
fn recommendation_pipe_color_and_quiet_share_one_command_layout() -> TestResult {
    let root = tempfile::tempdir()?;
    let docs = root.path().join("docs");
    std::fs::create_dir(&docs)?;
    std::fs::write(docs.join("package.json"), "{}")?;
    std::fs::write(docs.join("page.ts"), "export const page = 1;")?;
    std::fs::write(docs.join("pyproject.toml"), "")?;
    std::fs::write(docs.join("main.py"), "answer = 1\n")?;
    let plain = rift(root.path(), &["config", "recommend", "--color", "never"])?;
    assert!(plain.status.success(), "{plain:?}");
    let plain = String::from_utf8(plain.stdout)?;
    let colored = rift(root.path(), &["config", "recommend", "--color", "always"])?;
    assert!(colored.status.success(), "{colored:?}");
    let colored = String::from_utf8(colored.stdout)?;
    assert_eq!(console::strip_ansi_codes(&colored), plain);
    let grouped = plain
        .split_once("💡 Config recommendations:")
        .ok_or("recommendation groups missing")?
        .1;
    assert_eq!(
        grouped
            .lines()
            .filter(|line| line.trim_start().starts_with("scope:"))
            .collect::<Vec<_>>(),
        [
            "    scope: local:docs (primary source excludes this project folder; roots: docs)",
            "    scope: local:docs (primary source excludes this project folder; roots: docs)",
        ]
    );
    let quiet = rift(
        root.path(),
        &["config", "recommend", "--quiet", "--color", "never"],
    )?;
    assert!(quiet.status.success(), "{quiet:?}");
    assert_eq!(
        String::from_utf8(quiet.stdout)?,
        format!("💡 Config recommendations:{grouped}")
    );
    let commands: Vec<_> = plain
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("rift config set "))
        .collect();
    assert_eq!(commands.len(), 3, "{plain}");
    assert_eq!(
        commands[0], "rift config set profiles.docs.root docs",
        "{plain}"
    );
    assert!(
        plain.contains("command listed above (roots: docs)"),
        "{plain}"
    );
    Ok(())
}

/// The fenced block in `language` that follows `before` on a docs page.
#[cfg(unix)]
fn fenced<'page>(page: &'page str, before: &str, language: &str) -> Option<&'page str> {
    let (_, rest) = page.split_once(before)?;
    let (_, block) = rest.split_once(&format!("```{language}\n"))?;
    Some(block.split_once("```")?.0)
}

/// Rift prints the answer the agentic usage page shows for its example repository, and the
/// commands on the page write the tables it shows. Regression for
/// <https://github.com/volarized/rift/issues/2125>.
#[cfg(unix)]
#[test]
fn agentic_usage_page_shows_the_recommendations_rift_prints() -> TestResult {
    const RECOMMEND: &str =
        "The `recommend` command will find them and propose relevant configurations:";
    const TABLES: &str = "Written out as tables, the root `rift.toml`";
    let page = include_str!("../../../docs/content/docs/agentic-usage.mdx");
    let example = include_str!("../../../docs/src/components/layout-example.ts");
    let workspace = tempfile::tempdir()?;
    let root = std::fs::canonicalize(workspace.path())?;
    for entry in example.split("path: \"").skip(1) {
        let (path, entry) = entry.split_once('"').ok_or("example path")?;
        let (_, code) = entry.split_once("code: `").ok_or("example code")?;
        let (code, _) = code.split_once("`,\n").ok_or("example code end")?;
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().ok_or("example folder")?)?;
        std::fs::write(path, code.replace("\\`", "`"))?;
    }

    // An empty search path: the page shows a machine without the TypeScript server.
    let output = command(&root, &["config", "recommend"])
        .env("PATH", "")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let printed = String::from_utf8(output.stdout)?
        .replace(&root.display().to_string(), "/work/example-project");
    let shown = fenced(page, RECOMMEND, "text").ok_or("recommendations on the page")?;
    assert_eq!(printed, shown);

    let (_, steps) = page.split_once(RECOMMEND).ok_or("recommend step")?;
    let (steps, _) = steps.split_once(TABLES).ok_or("tables step")?;
    for line in steps.lines().map(str::trim) {
        let Some(arguments) = line.strip_prefix("rift config set ") else {
            continue;
        };
        let mut words = vec!["config", "set"];
        words.extend(arguments.split_whitespace());
        let output = rift(&root, &words)?;
        assert!(output.status.success(), "{line}: {output:?}");
    }
    let written = rift_server::load_configuration(&root)?;
    let tables = fenced(page, TABLES, "toml").ok_or("tables on the page")?;
    std::fs::write(root.join("rift.toml"), tables)?;
    assert_eq!(written, rift_server::load_configuration(&root)?);
    Ok(())
}

/// A command for a registered project names its folder with `--path` before the property, and
/// `rift config set` accepts it. Regression for
/// <https://github.com/volarized/rift/issues/2125>.
#[test]
fn a_registered_project_command_takes_its_options_first() -> TestResult {
    let root = tempfile::tempdir()?;
    let api = root.path().join("api");
    std::fs::create_dir(&api)?;
    std::fs::write(api.join("main.py"), "answer = 1\n")?;
    std::fs::write(
        root.path().join("rift.toml"),
        "[projects]\napi = 'api'\n[source]\nexclude = ['api/**']\n",
    )?;
    // An empty search path: no installed server, so the embedded engine is recommended.
    let output = command(root.path(), &["config", "recommend"])
        .env("PATH", "")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let printed = String::from_utf8(output.stdout)?;
    let commands: Vec<_> = printed
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("rift config set "))
        .collect();
    assert_eq!(
        commands,
        ["rift config set --path api languages.python.lsp.embedded ty"],
        "{printed}"
    );
    let words: Vec<_> = commands[0].split_whitespace().skip(1).collect();
    let output = rift(root.path(), &words)?;
    assert!(output.status.success(), "{output:?}");
    assert!(std::fs::read_to_string(api.join("rift.toml"))?.contains("embedded = \"ty\""));
    Ok(())
}

/// Each finite command prints its action before either its report or a typed refusal.
#[test]
fn io_commands_print_their_start_line_first() -> TestResult {
    let root = tempfile::tempdir()?;
    for (arguments, action) in [
        (vec!["index", "info"], "Reading index information"),
        (vec!["index", "compact"], "Compacting the index"),
        (vec!["index", "prune"], "Pruning indexed Git revisions"),
        (
            vec!["config", "recommend"],
            "Checking configuration recommendations",
        ),
        (
            vec!["config", "set", "telemetry.disabled", "true"],
            "Writing the configuration",
        ),
        (
            vec!["server", "stop"],
            "Stopping the rift server for this workspace...",
        ),
        (vec!["server", "list"], "Reading running rift servers"),
        (vec!["server", "status"], "Reading the rift server status"),
        (vec!["server", "logs"], "Reading the rift server logs"),
        (vec!["configure", "skill"], "Writing the Rift skill"),
        (
            vec!["configure", "skill", "--remove"],
            "Removing the Rift skill",
        ),
        (
            vec!["configure", "mcp"],
            "Writing the rift MCP server entry",
        ),
        (
            vec!["configure", "mcp", "--remove"],
            "Removing the rift MCP server entry",
        ),
        (vec!["update"], "Checking the latest rift release..."),
    ] {
        let output = rift(root.path(), &arguments)?;
        let stderr = String::from_utf8(output.stderr)?;
        let first = stderr.lines().next().ok_or("start line")?;
        assert!(
            first.starts_with("[rift][") && first.ends_with(action),
            "{arguments:?}: {stderr}"
        );
    }
    Ok(())
}
