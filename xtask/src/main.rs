mod coverage;
mod errors;
mod typescript;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};

const USAGE: &str = "usage: cargo xtask <docs | analyzer-manifest | errors <generate|check> | docs-examples <generate|check> | cli-reference <generate|check> | coverage-compare --baseline <lcov>... --report <lcov>... | coverage-merge --output <lcov> <lcov>...>";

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
        [task] if task == "docs" => {
            export_schema(root, "--docs")?;
            export_errors(root, "generate")?;
            capture_cli_reference(root, "generate", Command::status)?;
            export_typescript(root)?;
            capture_docs_examples(root, "generate", Command::status)
        }
        [task] if task == "analyzer-manifest" => export_schema(root, "--analyzer-manifest"),
        [task, mode] if task == "errors" && matches!(mode.as_str(), "generate" | "check") => {
            export_errors(root, mode)
        }
        [task, mode]
            if task == "docs-examples" && matches!(mode.as_str(), "generate" | "check") =>
        {
            capture_docs_examples(root, mode, Command::status)
        }
        [task, arguments @ ..] if task == "coverage-merge" => {
            println!("{}", coverage::merge_command(arguments)?);
            Ok(())
        }
        [task, mode]
            if task == "cli-reference" && matches!(mode.as_str(), "generate" | "check") =>
        {
            capture_cli_reference(root, mode, Command::status)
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

/// Runs the ignored `capture_cli_reference` test, which writes or checks
/// `docs/public/cli.json` and `docs/public/cli.schema.json`.
fn capture_cli_reference(
    root: &Path,
    mode: &str,
    capture: impl FnOnce(&mut Command) -> std::io::Result<ExitStatus>,
) -> TaskResult {
    let mut process = fixture_cargo(root)?;
    process.env("RIFT_CLI_REFERENCE", mode).args([
        "test",
        "--locked",
        "--profile",
        "dev",
        "-p",
        "rift",
        "--test",
        "cli_reference",
        "--",
        "--ignored",
        "--exact",
        "capture_cli_reference",
    ]);
    let status = capture(&mut process)?;
    if !status.success() {
        return Err(format!("CLI reference capture failed: {status}").into());
    }
    Ok(())
}

/// The only search path of the docs example capture. It holds no language server, so the
/// map recommendations are the same on every host; a rustup proxy in `~/.cargo/bin` would
/// count as an installed server.
const EXAMPLES_PATH: &str = "/usr/bin:/bin";

const DOCS_EXAMPLES_ARGUMENTS: [&str; 8] = [
    "test",
    "--locked",
    "--profile",
    "dev",
    "-p",
    "rift-mcp",
    "--test",
    "docs_examples",
];

/// Builds the docs example test once, then runs the capture from the built executable with
/// [`EXAMPLES_PATH`] as its search path, so no tool of the host changes the answers.
fn capture_docs_examples(
    root: &Path,
    mode: &str,
    capture: impl FnOnce(&mut Command) -> std::io::Result<ExitStatus>,
) -> TaskResult {
    let output = cargo(root)
        .args(DOCS_EXAMPLES_ARGUMENTS)
        .args(["--no-run", "--message-format", "json-render-diagnostics"])
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(format!("docs example build failed: {}", output.status).into());
    }
    let executable = test_executable(&String::from_utf8(output.stdout)?, "docs_examples")
        .ok_or("Cargo built no docs_examples test executable")?;
    let mut process = examples_command(root, mode, &executable);
    remove_repository_variables(root, &mut process)?;
    finish(capture(&mut process)?)
}

/// The capture test run from `executable` in the folder of its crate with the pinned path.
fn examples_command(root: &Path, mode: &str, executable: &Path) -> Command {
    let mut process = Command::new(executable);
    process
        .current_dir(root.join("crates/rift-mcp"))
        .env("PATH", EXAMPLES_PATH)
        .env("RIFT_DOCS_EXAMPLES", mode)
        .args(["--ignored", "--exact", "capture_docs_examples"]);
    process
}

fn finish(status: ExitStatus) -> TaskResult {
    if !status.success() {
        return Err(format!("docs example capture failed: {status}").into());
    }
    Ok(())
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
    use std::process::ExitStatus;

    use super::{
        USAGE, capture_cli_reference, examples_command, export_errors, finish, run, test_executable,
    };

    #[test]
    fn cli_reference_dispatches_both_modes_to_the_capture() {
        let directory = tempfile::tempdir().expect("a workspace");
        for mode in ["generate", "check"] {
            capture_cli_reference(directory.path(), mode, |process| {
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
                    [
                        "test",
                        "--locked",
                        "--profile",
                        "dev",
                        "-p",
                        "rift",
                        "--test",
                        "cli_reference",
                        "--",
                        "--ignored",
                        "--exact",
                        "capture_cli_reference",
                    ]
                );
                Ok(ExitStatus::from_raw(0))
            })
            .expect("successful capture");
        }
        let error = run(&["cli-reference".to_owned(), "bad".to_owned()]).expect_err("bad mode");
        assert_eq!(error.to_string(), USAGE);
        let error = capture_cli_reference(directory.path(), "check", |_| {
            Ok(ExitStatus::from_raw(1 << 8))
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
        let error = finish(ExitStatus::from_raw(1 << 8)).expect_err("nonzero capture exit");
        assert!(
            error
                .to_string()
                .starts_with("docs example capture failed:")
        );
        finish(ExitStatus::from_raw(0)).expect("successful capture");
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
