//! The CLI reference: the command tree's checks, and the ignored capture `cargo xtask
//! cli-reference` runs to write `docs/public/cli.json` and `docs/public/cli.schema.json`.
//!
//! The capture runs each declared example in a fresh copy of the docs fixture with `CI=1`,
//! so only finished stage lines exist, and fixes what varies between runs: the workspace
//! path becomes `example-project`, pids `51234`, loopback ports `41873`, elapsed times
//! `0.0s`, and stage timestamps `12:04:31`. Running it twice yields the
//! same bytes, which `check` mode proves.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rift::reference::{
    CliExample, CliExampleSource, CliReference, EXAMPLES, ExampleDeclaration, FixtureState,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `docs/public` of this checkout.
fn public() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/public")
}

/// Every command path and argument id in clap's built tree, globals and `help` left out.
fn clap_tree() -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    fn walk(
        command: &clap::Command,
        path: &[String],
        commands: &mut BTreeSet<String>,
        arguments: &mut BTreeSet<(String, String)>,
    ) {
        commands.insert(path.join(" "));
        for arg in command.get_arguments() {
            let global = arg.is_global_set() || matches!(arg.get_id().as_str(), "help" | "version");
            if !global {
                arguments.insert((path.join(" "), arg.get_id().to_string()));
            }
        }
        for subcommand in command.get_subcommands() {
            if subcommand.get_name() != "help" {
                let mut child = path.to_vec();
                child.push(subcommand.get_name().to_owned());
                walk(subcommand, &child, commands, arguments);
            }
        }
    }
    let mut command = rift::command();
    command.build();
    let mut commands = BTreeSet::new();
    let mut arguments = BTreeSet::new();
    walk(&command, &[], &mut commands, &mut arguments);
    (commands, arguments)
}

#[test]
fn every_command_and_argument_appears_once() {
    let reference = rift::reference::reference();
    let (commands, arguments) = clap_tree();
    let listed: Vec<String> = reference
        .commands
        .iter()
        .map(|command| command.path.join(" "))
        .collect();
    assert_eq!(
        listed.iter().cloned().collect::<BTreeSet<_>>(),
        commands,
        "the reference lists every command"
    );
    assert_eq!(
        listed.len(),
        commands.len(),
        "each command once: {listed:?}"
    );
    let listed_arguments: Vec<(String, String)> = reference
        .commands
        .iter()
        .flat_map(|command| {
            command
                .arguments
                .iter()
                .map(|argument| (command.path.join(" "), argument.id.clone()))
        })
        .collect();
    assert_eq!(
        listed_arguments.iter().cloned().collect::<BTreeSet<_>>(),
        arguments
    );
    assert_eq!(listed_arguments.len(), arguments.len());
    let globals: Vec<&str> = reference
        .global_arguments
        .iter()
        .map(|argument| argument.id.as_str())
        .collect();
    for global in ["color", "json", "quiet", "verbose", "help", "version"] {
        assert!(globals.contains(&global), "{global} in {globals:?}");
    }
}

#[test]
fn the_reference_validates_against_its_schema() -> TestResult {
    let schema = serde_json::to_value(rift::reference::schema())?;
    let document = serde_json::to_value(rift::reference::reference())?;
    let validator = jsonschema::validator_for(&schema)?;
    let errors: Vec<String> = validator
        .iter_errors(&document)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    Ok(())
}

#[test]
fn every_visible_leaf_has_a_declared_or_rendered_example() -> TestResult {
    let reference = rift::reference::reference();
    let rendered = rift::reference::rendered_examples()?;
    for command in &reference.commands {
        let leaf = !command.group && !command.path.is_empty() && !command.hidden;
        let declared = EXAMPLES.iter().any(|example| {
            example
                .path
                .iter()
                .copied()
                .eq(command.path.iter().map(String::as_str))
        });
        let rendered = rendered.iter().any(|(path, _)| path == &command.path);
        assert!(
            !leaf || declared || rendered,
            "`rift {}` has no example",
            command.path.join(" ")
        );
    }
    let mut ids: Vec<(String, &str)> = EXAMPLES
        .iter()
        .map(|example| (example.path.join(" "), example.id))
        .collect();
    ids.sort_unstable();
    let count = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), count, "example ids are unique within a command");
    Ok(())
}

#[test]
fn rendered_examples_match_their_outcome_schemas() -> TestResult {
    let mut reference = rift::reference::reference();
    for (path, example) in rift::reference::rendered_examples()? {
        reference
            .commands
            .iter_mut()
            .find(|command| command.path == path)
            .ok_or_else(|| format!("a rendered example names no command: {path:?}"))?
            .examples
            .push(example);
    }
    validate_examples(&reference)
}

#[test]
fn the_docs_page_documents_every_visible_leaf_and_names_no_other() -> TestResult {
    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/docs/cli.mdx"),
    )?;
    let pattern = regex::Regex::new(r#"<CliCommand path="([^"]*)" />"#)?;
    let documented: BTreeSet<String> = pattern
        .captures_iter(&page)
        .map(|captures| captures[1].to_owned())
        .collect();
    let reference = rift::reference::reference();
    let commands: BTreeSet<String> = reference
        .commands
        .iter()
        .map(|command| command.path.join(" "))
        .collect();
    for path in &documented {
        assert!(commands.contains(path), "cli.mdx names no command `{path}`");
    }
    for command in &reference.commands {
        let leaf = !command.group && !command.path.is_empty() && !command.hidden;
        let path = command.path.join(" ");
        assert!(
            !leaf || documented.contains(&path),
            "cli.mdx has no <CliCommand path=\"{path}\" />"
        );
    }
    Ok(())
}

#[test]
fn public_leaves_carry_an_outcome_schema_except_mcp_and_steer() {
    let reference = rift::reference::reference();
    for command in &reference.commands {
        let public_leaf = !command.group && !command.path.is_empty() && !command.hidden;
        let path = command.path.join(" ");
        let expected = public_leaf && !matches!(path.as_str(), "mcp" | "steer");
        assert_eq!(command.outcome_schema.is_some(), expected, "{path}");
    }
}

/// The docs fixture's files, the workspace the MCP examples use too.
const FIXTURE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/Cargo.toml"),
    ),
    (
        "README.md",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/README.md"),
    ),
    (
        "rift.toml",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/rift.toml"),
    ),
    (
        "src/config.rs",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/src/config.rs"),
    ),
    (
        "src/error.rs",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/src/error.rs"),
    ),
    (
        "src/lib.rs",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/src/lib.rs"),
    ),
    (
        "src/main.rs",
        include_str!("../../rift-mcp/tests/fixtures/docs-example/src/main.rs"),
    ),
];

/// Variables a Git hook exports that would point fixture commands at the checkout
/// running the hook.
const GIT_VARIABLES: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
];

/// A proxy address nothing listens on, so `rift update` fails fast with no network.
const DEAD_PROXY: &str = "http://127.0.0.1:9";
/// The pid every captured line names.
const PID: &str = "51234";
/// The loopback port every captured line names.
const PORT: &str = "41873";

/// One fresh copy of the docs fixture, committed twice, with its own home folder.
struct Workspace {
    _directory: tempfile::TempDir,
    root: PathBuf,
    home: tempfile::TempDir,
    /// The pid and port of the server a pass left serving, read from its lock document.
    served: std::cell::Cell<Option<(u32, u16)>>,
}

impl Workspace {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("example-project");
        for (path, content) in FIXTURE {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().ok_or("fixture file has a parent")?)?;
            std::fs::write(file, content)?;
        }
        let root = root.canonicalize()?;
        git(&root, &["init", "-q", "-b", "main"], None)?;
        let config = root.join("src/config.rs");
        let source = std::fs::read_to_string(&config)?;
        std::fs::write(
            &config,
            source.replace("Loads the workspace", "Reads the workspace"),
        )?;
        git(&root, &["add", "."], None)?;
        git(
            &root,
            &["commit", "-qm", "Add workspace configuration reader"],
            Some("2024-01-01T00:00:00Z"),
        )?;
        std::fs::write(&config, source)?;
        git(&root, &["add", "."], None)?;
        git(
            &root,
            &["commit", "-qm", "Document configuration loading"],
            Some("2024-01-02T00:00:00Z"),
        )?;
        Ok(Self {
            _directory: directory,
            root,
            home: tempfile::tempdir()?,
            served: std::cell::Cell::new(None),
        })
    }

    /// `rift` in this workspace, with the capture's environment.
    fn rift(&self, arguments: &[&str]) -> Command {
        let binary =
            std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
        let mut command = Command::new(binary);
        for variable in GIT_VARIABLES {
            command.env_remove(variable);
        }
        command
            .args(arguments)
            .current_dir(&self.root)
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("CI", "1")
            .env("LANG", "C.UTF-8")
            .env("RUST_LOG", "warn")
            .env("HTTP_PROXY", DEAD_PROXY)
            .env("HTTPS_PROXY", DEAD_PROXY)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT");
        // Recommendations read installed executables; a fixed search path fixes them.
        if arguments.starts_with(&["config", "recommend"]) {
            command.env("PATH", "/usr/bin:/bin");
        }
        command
    }

    /// Brings the workspace to `state`.
    fn prepare(&self, state: FixtureState) -> TestResult {
        match state {
            FixtureState::NoIndex => Ok(()),
            FixtureState::Indexed => succeed(&mut self.rift(&["index", "sync", "--initial"])),
            FixtureState::ServerRunning => {
                succeed(&mut self.rift(&["server", "start"]))?;
                for _ in 0..600 {
                    let status = self.rift(&["server", "status", "--json"]).output()?;
                    let document: serde_json::Value = serde_json::from_slice(&status.stdout)?;
                    if document["outcome"] == "serving" {
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err("the fixture server never served".into())
            }
        }
    }

    /// Runs one pass of `example` and stops any server it left behind.
    fn pass(
        &self,
        example: &ExampleDeclaration,
        extra: &[&str],
    ) -> Result<std::process::Output, Box<dyn std::error::Error>> {
        let arguments: Vec<&str> = example
            .arguments
            .iter()
            .copied()
            .chain(extra.iter().copied())
            .collect();
        let mut command = self.rift(&arguments);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(example.stdin.unwrap_or_default().as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let lock = self.root.join(".rift").join("server.json");
        if let Ok(document) = std::fs::read(&lock)
            && let Ok(document) = serde_json::from_slice::<serde_json::Value>(&document)
            && let (Some(pid), Some(port)) = (document["pid"].as_u64(), document["port"].as_u64())
        {
            self.served.set(Some((
                u32::try_from(pid).unwrap_or_default(),
                u16::try_from(port).unwrap_or_default(),
            )));
        }
        let _ = self.rift(&["server", "stop"]).output();
        Ok(output)
    }

    /// `text` with this workspace's paths, pids, ports, times, and timestamps fixed.
    fn normalized(&self, text: &str) -> String {
        let root = self.root.display().to_string();
        let mut text = realigned(text, &root).replace(&root, "example-project");
        if let Ok(home) = self.home.path().canonicalize() {
            text = text.replace(&home.display().to_string(), "/home/dev");
        }
        text = text.replace(&self.home.path().display().to_string(), "/home/dev");
        if let Some((pid, port)) = self.served.get() {
            for (value, replacement) in [(pid.to_string(), PID), (port.to_string(), PORT)] {
                let pattern = regex::Regex::new(&format!(r"(^|[^0-9]){value}([^0-9]|$)"))
                    .expect("a number pattern");
                text = pattern
                    .replace_all(&text, format!("${{1}}{replacement}${{2}}").as_str())
                    .into_owned();
            }
        }
        for (pattern, replacement) in [
            (
                r"pid ((?:\x1b\[[0-9;]*m)*)[0-9]+",
                format!("pid ${{1}}{PID}"),
            ),
            (r"\+[0-9a-f]{40}(\.dirty\.[0-9]+\.[0-9]+)?", String::new()),
            (r"127\.0\.0\.1:[0-9]+", format!("127.0.0.1:{PORT}")),
            (r"\([0-9]+\.[0-9]s\)", "(0.0s)".to_owned()),
            (
                r"\[rift\]\[[0-9]{2}:[0-9]{2}:[0-9]{2}\]",
                "[rift][12:04:31]".to_owned(),
            ),
        ] {
            let pattern = regex::Regex::new(pattern).expect("a normalization pattern");
            text = pattern
                .replace_all(&text, replacement.as_str())
                .into_owned();
        }
        text
    }

    /// `value` with its pids and ports fixed, and its strings normalized.
    fn normalized_json(&self, value: serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match (key.as_str(), &value) {
                            ("pid", Value::Number(_)) => Value::from(51_234),
                            ("port", Value::Number(_)) => Value::from(41_873),
                            _ => self.normalized_json(value),
                        };
                        (key, value)
                    })
                    .collect(),
            ),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| self.normalized_json(item))
                    .collect(),
            ),
            Value::String(text) => Value::String(self.normalized(&text)),
            other => other,
        }
    }
}

/// `text` with the table rows that start with `root`, and the header above them, narrowed
/// by the width `root` loses when it reads `example-project`.
fn realigned(text: &str, root: &str) -> String {
    let delta = root.chars().count().saturating_sub("example-project".len());
    if delta == 0 {
        return text.to_owned();
    }
    let gap = " ".repeat(delta);
    let narrowed = |line: &str| -> String {
        match line.find(&format!("{gap}  ")) {
            Some(start) => format!("{}{}", &line[..start], &line[start + delta..]),
            None => line.to_owned(),
        }
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let mut output: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    // A row's path cell is the widest of its column; the header above the rows carries the
    // padding.
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with(root) && index > 0 && !lines[index - 1].starts_with(root) {
            output[index - 1] = narrowed(lines[index - 1]);
        }
    }
    output.join("\n")
}

/// One git command in `root` with a fixed identity, signing off, and an optional date.
fn git(root: &Path, arguments: &[&str], date: Option<&str>) -> TestResult {
    let mut command = Command::new("git");
    for variable in GIT_VARIABLES {
        command.env_remove(variable);
    }
    command.current_dir(root).args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=Rift Fixture",
        "-c",
        "user.email=fixture@rift.invalid",
    ]);
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let status = command.args(arguments).status()?;
    if !status.success() {
        return Err(format!("git {arguments:?}: {status}").into());
    }
    Ok(())
}

fn succeed(command: &mut Command) -> TestResult {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!("{command:?}: {output:?}").into());
    }
    Ok(())
}

/// Runs `example` three times, each in a fresh workspace: the terminal view with `--color
/// always`, the piped stdout, and the `--json` document.
fn capture(example: &ExampleDeclaration) -> Result<CliExample, Box<dyn std::error::Error>> {
    let terminal_workspace = Workspace::new()?;
    terminal_workspace.prepare(example.state)?;
    let terminal = terminal_workspace.pass(example, &["--color", "always"])?;
    let exit_code = u8::try_from(terminal.status.code().unwrap_or(-1)).unwrap_or(u8::MAX);
    if exit_code != example.exit_code {
        return Err(format!("{:?} exited {exit_code}: {terminal:?}", example.arguments).into());
    }
    let stderr = terminal_workspace.normalized(&String::from_utf8(terminal.stderr)?);
    let stdout = terminal_workspace.normalized(&String::from_utf8(terminal.stdout)?);
    let terminal = rift::reference::terminal(&stderr, &stdout)?;
    drop(terminal_workspace);

    let piped_workspace = Workspace::new()?;
    piped_workspace.prepare(example.state)?;
    let piped = piped_workspace.pass(example, &[])?;
    let piped_stdout = piped_workspace.normalized(&String::from_utf8(piped.stdout)?);
    drop(piped_workspace);

    let json = if example.json {
        let json_workspace = Workspace::new()?;
        json_workspace.prepare(example.state)?;
        let answered = json_workspace.pass(example, &["--json"])?;
        let stream = if example.exit_code == 0 {
            answered.stdout
        } else {
            answered.stderr
        };
        let document: serde_json::Value = serde_json::from_slice(&stream)?;
        Some(json_workspace.normalized_json(document))
    } else {
        None
    };
    Ok(CliExample {
        id: example.id.to_owned(),
        title: example.title.to_owned(),
        arguments: example
            .arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        source: CliExampleSource::Process,
        exit_code,
        terminal,
        piped_stdout,
        json,
    })
}

/// The reference with every declared example captured and every rendered one added.
fn captured_reference() -> Result<CliReference, Box<dyn std::error::Error>> {
    let mut reference = rift::reference::reference();
    let mut examples: Vec<(Vec<String>, CliExample)> = Vec::new();
    for example in EXAMPLES {
        let path = example.path.iter().map(|part| (*part).to_owned()).collect();
        examples.push((path, capture(example)?));
    }
    examples.extend(rift::reference::rendered_examples()?);
    for (path, example) in examples {
        let command = reference
            .commands
            .iter_mut()
            .find(|command| command.path == path)
            .ok_or_else(|| format!("an example names no command: {path:?}"))?;
        command.examples.push(example);
    }
    for command in &reference.commands {
        let leaf = !command.group && !command.path.is_empty() && !command.hidden;
        if leaf && command.examples.is_empty() {
            return Err(format!("`rift {}` has no example", command.path.join(" ")).into());
        }
    }
    Ok(reference)
}

/// Writes or checks `docs/public/cli.json` and `docs/public/cli.schema.json`; `cargo
/// xtask cli-reference <generate|check>` runs it with `RIFT_CLI_REFERENCE` set.
/// Checks every example's JSON against the schema of its command's outcome, or against the
/// error schema for an example that fails.
fn validate_examples(reference: &rift::reference::CliReference) -> TestResult {
    let error = jsonschema::validator_for(&serde_json::to_value(&reference.error_schema)?)?;
    for command in &reference.commands {
        let outcome = command
            .outcome_schema
            .as_ref()
            .map(|schema| {
                serde_json::to_value(schema).map(|schema| jsonschema::validator_for(&schema))
            })
            .transpose()?
            .transpose()?;
        for example in &command.examples {
            let Some(document) = &example.json else {
                continue;
            };
            let validator = if example.exit_code == 0 {
                outcome.as_ref().ok_or_else(|| {
                    format!("`rift {}` has JSON and no schema", command.path.join(" "))
                })?
            } else {
                &error
            };
            let errors: Vec<String> = validator
                .iter_errors(document)
                .map(|error| error.to_string())
                .collect();
            if !errors.is_empty() {
                return Err(format!(
                    "`rift {}` example `{}` breaks its schema: {errors:?}",
                    command.path.join(" "),
                    example.id
                )
                .into());
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "run by cargo xtask cli-reference"]
fn capture_cli_reference() -> TestResult {
    let mode = std::env::var("RIFT_CLI_REFERENCE")?;
    let reference = captured_reference()?;
    validate_examples(&reference)?;
    let generated = rift::reference::document(&reference)?;
    let schema = rift::reference::document(&rift::reference::schema())?;
    assert!(
        !format!("{generated}{schema}")
            .chars()
            .any(|character| matches!(u32::from(character), 0x00B7 | 0x2013 | 0x2014)),
        "the CLI reference uses a non-ASCII separator"
    );
    let public = public();
    match mode.as_str() {
        "generate" => rift::reference::write(&public, &reference)?,
        "check" => {
            let current = std::fs::read_to_string(public.join("cli.json"))?;
            let current_schema = std::fs::read_to_string(public.join("cli.schema.json"))?;
            if current != generated || current_schema != schema {
                let differs = if current_schema == schema {
                    first_difference(&current, &generated)
                } else {
                    "cli.schema.json".to_owned()
                };
                return Err(format!(
                    "docs/public differs from this checkout's capture at {differs}. Both files \
                     are generated and ignored by Git, so one written on another branch stays \
                     until regenerated. Run cargo xtask cli-reference generate"
                )
                .into());
            }
        }
        _ => return Err("expected RIFT_CLI_REFERENCE=generate or check".into()),
    }
    Ok(())
}

/// Where the reference `current` holds first parts from `generated`: the first command whose
/// entry differs, or the first top-level member.
fn first_difference(current: &str, generated: &str) -> String {
    let (Ok(current), Ok(generated)) = (
        serde_json::from_str::<serde_json::Value>(current),
        serde_json::from_str::<serde_json::Value>(generated),
    ) else {
        return "cli.json, which is not a JSON document".to_owned();
    };
    let commands = |value: &serde_json::Value| value["commands"].as_array().cloned();
    if let (Some(current), Some(generated)) = (commands(&current), commands(&generated)) {
        let differing = current
            .iter()
            .zip(&generated)
            .find(|(current, generated)| current != generated)
            .map(|(_, generated)| generated);
        if let Some(command) = differing.or_else(|| generated.get(current.len())) {
            let path: Vec<&str> = command["path"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            return format!("`rift {}`", path.join(" "));
        }
        if current.len() > generated.len() {
            return "a command this checkout no longer has".to_owned();
        }
    }
    generated
        .as_object()
        .into_iter()
        .flatten()
        .find(|(key, value)| current.get(key.as_str()) != Some(*value))
        .map_or_else(
            || "its formatting".to_owned(),
            |(key, _)| format!("`{key}`"),
        )
}

#[test]
fn a_stale_reference_names_the_first_command_that_differs() {
    let generated = r#"{"commands":[{"path":["index"]},{"path":["server","list"]}]}"#;
    let older = r#"{"commands":[{"path":["index"]}]}"#;
    assert_eq!(first_difference(older, generated), "`rift server list`");
    let changed = r#"{"commands":[{"path":["index"],"about":"x"},{"path":["server","list"]}]}"#;
    assert_eq!(first_difference(changed, generated), "`rift index`");
    assert_eq!(
        first_difference("{", generated),
        "cli.json, which is not a JSON document"
    );
}
