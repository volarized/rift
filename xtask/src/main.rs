mod coverage;
mod errors;
mod typescript;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

const USAGE: &str = "usage: cargo xtask <docs [--check] | analyzer-manifest | errors <generate|check> | docs-examples <generate|check> | cli-reference <generate|check> | coverage-compare --baseline <lcov>... --report <lcov>... | coverage-merge --output <lcov> <lcov>...>";

type TaskResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    match run(&arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: &[String]) -> TaskResult {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("xtask manifest has no workspace parent")?;
    match arguments {
        [task, flags @ ..] if task == "docs" && matches!(flags, [] | [_]) => {
            let check = match flags {
                [] => false,
                [flag] if flag == "--check" => true,
                _ => return Err(USAGE.into()),
            };
            docs(root, check)
        }
        [task] if task == "analyzer-manifest" => export_schema(root, "--analyzer-manifest"),
        [task, mode] if task == "errors" && matches!(mode.as_str(), "generate" | "check") => {
            export_errors(root, mode)
        }
        [task, mode]
            if task == "docs-examples" && matches!(mode.as_str(), "generate" | "check") =>
        {
            capture(root, mode, &[DOCS_EXAMPLES], shown_output)
        }
        [task, arguments @ ..] if task == "coverage-merge" => {
            println!("{}", coverage::merge_command(arguments)?);
            Ok(())
        }
        [task, mode]
            if task == "cli-reference" && matches!(mode.as_str(), "generate" | "check") =>
        {
            capture(root, mode, &[CLI_REFERENCE], shown_output)
        }
        [task, arguments @ ..] if task == "coverage-compare" => {
            let summary = coverage::Comparison::parse(arguments)?.run()?;
            println!("{summary}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn cargo(root: &Path) -> Command {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(root);
    command
}

fn export_schema(root: &Path, target: &str) -> TaskResult {
    let status = cargo(root)
        .args([
            "run",
            "--locked",
            "--quiet",
            "-p",
            "rift-schema-export",
            "--",
            target,
        ])
        .arg(if target == "--analyzer-manifest" {
            "."
        } else {
            "docs"
        })
        .status()?;
    if !status.success() {
        return Err(format!("schema export failed: {status}").into());
    }
    Ok(())
}

/// What the captures build: the CLI and the MCP server with their capture test targets.
/// Cargo unifies features per invocation and hashes each unit by them, so running the
/// exporter and each test through their own invocations compiles the workspace once per
/// invocation. The exporter joins this selection through `cargo build`, whose units are
/// the ones `cargo test` over the same selection reuses.
const SELECTION: [&str; 11] = [
    "--locked",
    "--profile",
    "dev",
    "-p",
    "rift",
    "-p",
    "rift-mcp",
    "--test",
    "cli_reference",
    "--test",
    "docs_examples",
];

/// An ignored capture test: the variable that selects its mode, its name and the message
/// when it fails.
struct Capture {
    mode_variable: &'static str,
    test: &'static str,
    failure: &'static str,
}

const CLI_REFERENCE: Capture = Capture {
    mode_variable: "RIFT_CLI_REFERENCE",
    test: "capture_cli_reference",
    failure: "CLI reference capture failed",
};

const DOCS_EXAMPLES: Capture = Capture {
    mode_variable: "RIFT_DOCS_EXAMPLES",
    test: "capture_docs_examples",
    failure: "docs example capture failed",
};

/// The only search path of the docs example capture. It holds no language server, so the
/// map recommendations are the same on every host; a rustup proxy in `~/.cargo/bin` would
/// count as an installed server.
const EXAMPLES_PATH: &str = "/usr/bin:/bin";

/// The mode of each capture `docs` runs. Git ignores the CLI reference, so every run writes
/// it. The docs examples are tracked: with `check`, their one capture is compared with the
/// recorded answers and leaves them as they are.
const fn docs_captures(check: bool) -> [(&'static str, Capture); 2] {
    let examples = if check { "check" } else { "generate" };
    [("generate", CLI_REFERENCE), (examples, DOCS_EXAMPLES)]
}

/// Exports the docs data and runs both captures from one build; with `check`, also checks
/// the tracked plugin files, the global contract and the recorded docs examples.
fn docs(root: &Path, check: bool) -> TaskResult {
    let exporter = build_exporter(root)?;
    let export = |arguments: &[&str]| -> TaskResult {
        let status = Command::new(&exporter)
            .current_dir(root)
            .args(arguments)
            .status()?;
        if !status.success() {
            return Err(format!("schema export failed: {status}").into());
        }
        Ok(())
    };
    export(&["--docs", "docs"])?;
    if check {
        export(&["--check", "--plugin"])?;
        export(&["--check", "--global-contract", "docs"])?;
    }
    export_errors(root, "generate")?;
    for (mode, selected) in docs_captures(check) {
        capture(root, mode, &[selected], shown_output)?;
    }
    export_typescript(root)
}

/// Builds the exporter and every test target of the selection in one Cargo invocation and
/// returns the exporter's executable.
fn build_exporter(root: &Path) -> TaskResult<PathBuf> {
    let output = cargo(root)
        .arg("build")
        .args(SELECTION)
        .args(["-p", "rift-schema-export", "--bin", "rift-schema-export"])
        .args(["--message-format", "json-render-diagnostics"])
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(format!("docs build failed: {}", output.status).into());
    }
    executable(&String::from_utf8(output.stdout)?, "rift-schema-export")
        .ok_or_else(|| "Cargo built no rift-schema-export executable".into())
}

/// The executable of the binary target `name` in Cargo's JSON build messages.
fn executable(messages: &str, name: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter(|message| {
            message["target"]["name"] == name
                && message["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

fn export_errors(root: &Path, mode: &str) -> TaskResult {
    let path = root.join("docs/public/errors.json");
    let json = errors::json()?;
    if mode == "check" {
        if std::fs::read_to_string(&path)? != json {
            return Err(
                "errors.json differs from the Rust registry; run `cargo xtask errors generate`"
                    .into(),
            );
        }
    } else {
        std::fs::create_dir_all(root.join("docs/public"))?;
        std::fs::write(path, json)?;
    }
    Ok(())
}

/// The generated TypeScript declarations: each schema below `docs/public`, the declaration
/// file below `docs/src/components` it becomes, and the name of its root type.
const TYPESCRIPT_DECLARATIONS: [(&str, &str, &str); 2] = [
    (
        "docs/public/cli.schema.json",
        "docs/src/components/cli-reference.generated.d.ts",
        "CliReference",
    ),
    (
        "docs/public/mcp.schema.json",
        "docs/src/components/mcp.generated.d.ts",
        "McpDocument",
    ),
];

/// Writes the TypeScript declarations of the exported schemas the docs components read.
fn export_typescript(root: &Path) -> TaskResult {
    for (schema, declarations, name) in TYPESCRIPT_DECLARATIONS {
        let schema: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join(schema))?)?;
        std::fs::write(
            root.join(declarations),
            typescript::declarations(&schema, name)?,
        )?;
    }
    Ok(())
}

/// `cargo` for a capture that runs `git` in fixture workspaces: a Git hook exports
/// repository variables that would redirect those commands from their temporary
/// workspaces into the checkout running the hook, so the capture runs without them.
fn fixture_cargo(root: &Path) -> TaskResult<Command> {
    let mut process = cargo(root);
    remove_repository_variables(root, &mut process)?;
    Ok(process)
}

/// Removes the repository variables a Git hook exports from `process`.
fn remove_repository_variables(root: &Path, process: &mut Command) -> TaskResult {
    let variables = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--local-env-vars"])
        .output()?;
    if !variables.status.success() {
        return Err(format!(
            "git could not list repository variables: {}",
            variables.status
        )
        .into());
    }
    for variable in String::from_utf8(variables.stdout)?.lines() {
        process.env_remove(variable);
    }
    Ok(())
}

/// Runs the ignored capture tests `captures`; each writes or checks its ignored files by
/// `mode`. The docs examples run from their built executable with [`EXAMPLES_PATH`] as
/// their search path, so no tool of the host changes the answers; the others run in one
/// `cargo test` over the shared selection.
fn capture(
    root: &Path,
    mode: &str,
    captures: &[Capture],
    mut run: impl FnMut(&mut Command) -> std::io::Result<Output>,
) -> TaskResult {
    let (examples, tests): (Vec<_>, Vec<_>) = captures
        .iter()
        .partition(|capture| capture.mode_variable == DOCS_EXAMPLES.mode_variable);
    if !tests.is_empty() {
        let mut process = fixture_cargo(root)?;
        process
            .arg("test")
            .args(SELECTION)
            .args(["--", "--ignored", "--exact"]);
        for capture in &tests {
            process.env(capture.mode_variable, mode).arg(capture.test);
        }
        finish(&tests, &run(&mut process)?)?;
    }
    if !examples.is_empty() {
        let executable = build_test_executable(root, "docs_examples")?;
        let mut process = examples_command(root, mode, &executable);
        remove_repository_variables(root, &mut process)?;
        finish(&examples, &run(&mut process)?)?;
    }
    Ok(())
}

/// Builds the test target `name` of the shared selection, which an earlier build of the
/// selection already compiled, and returns its executable.
fn build_test_executable(root: &Path, name: &str) -> TaskResult<PathBuf> {
    let output = cargo(root)
        .arg("test")
        .args(SELECTION)
        .args(["--no-run", "--message-format", "json-render-diagnostics"])
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(format!("{name} build failed: {}", output.status).into());
    }
    test_executable(&String::from_utf8(output.stdout)?, name)
        .ok_or_else(|| format!("Cargo built no {name} test executable").into())
}

/// The docs example capture test run from `executable` in the folder of its crate with the
/// pinned path.
fn examples_command(root: &Path, mode: &str, executable: &Path) -> Command {
    let mut process = Command::new(executable);
    process
        .current_dir(root.join("crates/rift-mcp"))
        .env("PATH", EXAMPLES_PATH)
        .env(DOCS_EXAMPLES.mode_variable, mode)
        .args(["--ignored", "--exact", DOCS_EXAMPLES.test]);
    process
}

/// Runs `command`, prints what it wrote to standard output, and returns it. Standard error
/// is shown as it comes.
fn shown_output(command: &mut Command) -> std::io::Result<Output> {
    let output = command.stderr(Stdio::inherit()).output()?;
    std::io::stdout().write_all(&output.stdout)?;
    Ok(output)
}

/// Accepts the run of `captures` that ended in `output`: it succeeded, and each capture ran.
/// A test binary whose filter names no test succeeds as well.
fn finish(captures: &[&Capture], output: &Output) -> TaskResult {
    let named = |name: fn(&Capture) -> &'static str| {
        let names = captures.iter().map(|capture| name(capture));
        names.collect::<Vec<_>>().join("; ")
    };
    if !output.status.success() {
        return Err(format!("{}: {}", named(|capture| capture.failure), output.status).into());
    }
    let passed = passed_tests(&String::from_utf8_lossy(&output.stdout));
    if passed != captures.len() {
        return Err(format!(
            "{}: {passed} of {} tests ran ({})",
            named(|capture| capture.failure),
            captures.len(),
            named(|capture| capture.test)
        )
        .into());
    }
    Ok(())
}

/// How many tests passed, by the result line of each test binary in `output`.
fn passed_tests(output: &str) -> usize {
    output
        .lines()
        .filter_map(|line| {
            let (passed, _) = line
                .strip_prefix("test result: ok. ")?
                .split_once(" passed;")?;
            passed.parse::<usize>().ok()
        })
        .sum()
}

/// The executable of the test target `name` in Cargo's JSON build messages.
fn test_executable(messages: &str, name: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter(|message| {
            message["target"]["name"] == name
                && message["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "test"))
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;
    use std::path::Path;
    use std::process::{ExitStatus, Output};

    use super::{
        CLI_REFERENCE, DOCS_EXAMPLES, SELECTION, USAGE, capture, docs_captures, examples_command,
        executable, export_errors, finish, run, test_executable,
    };

    /// What Cargo prints for a capture: the binary that holds the test, and the other one of
    /// the selection.
    const ONE_PASSED: &str = "running 1 test\ntest capture ... ok\n\n\
        test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.01s\n\n\
        running 0 tests\n\n\
        test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s\n";
    const NONE_RAN: &str = "running 0 tests\n\n\
        test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s\n";

    fn output(status: ExitStatus, stdout: &str) -> Output {
        Output {
            status,
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    fn expected_arguments(test: &str) -> Vec<&str> {
        let mut arguments = vec!["test"];
        arguments.extend(SELECTION);
        arguments.extend(["--", "--ignored", "--exact", test]);
        arguments
    }

    #[test]
    fn executable_is_the_named_binary_artifact() {
        let messages = [
            r#"{"reason":"compiler-artifact","target":{"name":"rift-schema-export","kind":["test"]},"executable":"/target/test"}"#,
            r#"{"reason":"build-finished","success":true}"#,
            "not json",
            r#"{"reason":"compiler-artifact","target":{"name":"rift-schema-export","kind":["bin"]},"executable":"/target/rift-schema-export"}"#,
        ]
        .join("\n");
        assert_eq!(
            executable(&messages, "rift-schema-export"),
            Some("/target/rift-schema-export".into())
        );
        assert_eq!(executable(&messages, "other"), None);
    }

    #[test]
    fn cli_reference_dispatches_both_modes_to_the_capture() {
        let directory = tempfile::tempdir().expect("a workspace");
        for mode in ["generate", "check"] {
            capture(directory.path(), mode, &[CLI_REFERENCE], |process| {
                assert_eq!(process.get_current_dir(), Some(directory.path()));
                let environment = process.get_envs().collect::<BTreeMap<_, _>>();
                assert_eq!(
                    environment.get(OsStr::new("RIFT_CLI_REFERENCE")),
                    Some(&Some(OsStr::new(mode)))
                );
                for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
                    assert_eq!(environment.get(OsStr::new(variable)), Some(&None));
                }
                assert_eq!(
                    process.get_args().collect::<Vec<_>>(),
                    expected_arguments("capture_cli_reference")
                );
                Ok(output(ExitStatus::from_raw(0), ONE_PASSED))
            })
            .expect("successful capture");
        }
        let error = run(&["cli-reference".to_owned(), "bad".to_owned()]).expect_err("bad mode");
        assert_eq!(error.to_string(), USAGE);
        let error = capture(directory.path(), "check", &[CLI_REFERENCE], |_| {
            Ok(output(ExitStatus::from_raw(1 << 8), ""))
        })
        .expect_err("nonzero capture exit");
        assert!(
            error
                .to_string()
                .starts_with("CLI reference capture failed:")
        );
    }

    #[test]
    fn errors_export_generates_the_registry_and_checks_its_bytes() {
        let directory = tempfile::tempdir().expect("a workspace");
        let root = directory.path();
        export_errors(root, "generate").expect("generate the registry");
        export_errors(root, "check").expect("the exported registry is current");
        std::fs::write(root.join("docs/public/errors.json"), "{}\n").expect("a stale registry");
        let error = export_errors(root, "check").expect_err("a stale registry must fail");
        assert!(error.to_string().contains("differs from the Rust registry"));
    }

    /// `just generate-check` compares the recorded docs examples and does not write them.
    #[test]
    fn docs_check_compares_the_tracked_examples_and_writes_the_ignored_reference() {
        for (check, examples) in [(false, "generate"), (true, "check")] {
            let modes = docs_captures(check).map(|(mode, capture)| (capture.test, mode));
            assert_eq!(
                modes,
                [
                    ("capture_cli_reference", "generate"),
                    ("capture_docs_examples", examples)
                ]
            );
        }
    }

    #[test]
    fn docs_examples_run_the_built_test_with_the_pinned_path() {
        let root = Path::new("/work/example-project");
        for mode in ["generate", "check"] {
            let process = examples_command(root, mode, Path::new("/target/docs_examples-1"));
            assert_eq!(process.get_program(), "/target/docs_examples-1");
            assert_eq!(
                process.get_current_dir(),
                Some(Path::new("/work/example-project/crates/rift-mcp"))
            );
            let environment = process.get_envs().collect::<BTreeMap<_, _>>();
            assert_eq!(
                environment.get(OsStr::new("RIFT_DOCS_EXAMPLES")),
                Some(&Some(OsStr::new(mode)))
            );
            assert_eq!(
                environment.get(OsStr::new("PATH")),
                Some(&Some(OsStr::new("/usr/bin:/bin")))
            );
            assert_eq!(
                process.get_args().collect::<Vec<_>>(),
                ["--ignored", "--exact", "capture_docs_examples"]
            );
        }
    }

    #[test]
    fn test_executable_is_the_named_test_artifact() {
        let messages = [
            r#"{"reason":"compiler-artifact","target":{"name":"docs_examples","kind":["lib"]},"executable":null}"#,
            r#"{"reason":"compiler-artifact","target":{"name":"docs_examples","kind":["test"]},"executable":"/target/docs_examples-1"}"#,
        ]
        .join("\n");
        assert_eq!(
            test_executable(&messages, "docs_examples"),
            Some("/target/docs_examples-1".into())
        );
        assert_eq!(test_executable(&messages, "other"), None);
    }

    #[test]
    fn docs_examples_refuses_other_modes_and_reports_capture_errors() {
        for group in ["docs-examples", "unknown"] {
            let error = run(&[group.to_owned(), "bad".to_owned()]).expect_err("invalid command");
            assert_eq!(error.to_string(), USAGE);
        }

        let root = Path::new(".");
        let error = finish(&[&DOCS_EXAMPLES], &output(ExitStatus::from_raw(1 << 8), ""))
            .expect_err("nonzero capture exit");
        assert!(
            error
                .to_string()
                .starts_with("docs example capture failed:")
        );
        finish(
            &[&DOCS_EXAMPLES],
            &output(ExitStatus::from_raw(0), ONE_PASSED),
        )
        .expect("successful capture");
        let error = finish(
            &[&DOCS_EXAMPLES],
            &output(ExitStatus::from_raw(0), NONE_RAN),
        )
        .expect_err("a filter that names no test");
        assert_eq!(
            error.to_string(),
            "docs example capture failed: 0 of 1 tests ran (capture_docs_examples)"
        );
        let error = capture(root, "check", &[CLI_REFERENCE], |_| {
            Err(std::io::ErrorKind::NotFound.into())
        })
        .expect_err("capture could not start");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
    }

    /// The MCP tool reference shows each tool's example requests and responses and no
    /// argument or result schema tables (#1523).
    #[test]
    fn mcp_tool_reference_renders_neither_examples_nor_schema_tables() {
        let component =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/src/components/mcp-tool.tsx");
        let source = std::fs::read_to_string(component).expect("the MCP tool component");
        for table in [
            "<PayloadTree",
            "Examples",
            "SchemaProperties",
            "Result properties",
            "\"Arguments\"",
            "<table",
        ] {
            assert!(!source.contains(table), "mcp-tool.tsx renders {table}");
        }
    }
}
