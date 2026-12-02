//! The CLI reference `cargo xtask cli-reference` exports for the docs.
//!
//! The command tree comes from [`crate::command`] through clap's getters; the glyphs and the
//! roles come from the output layer; the environment variables and the exit codes are
//! tables here, next to tests that check them against the constants the code reads.

use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

use crate::style::{Glyph, Role};

/// The CLI reference `cargo xtask cli-reference` exports for the docs.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliReference {
    /// Package version of the binary the reference was captured from.
    pub version: String,
    /// Glyphs a status line can start with, in the order of the vocabulary.
    pub glyphs: Vec<CliGlyph>,
    /// Color roles a span can carry.
    pub roles: Vec<CliRole>,
    /// Arguments every command accepts.
    pub global_arguments: Vec<CliArgument>,
    /// Environment variables the CLI reads.
    pub environment: Vec<CliEnvironmentVariable>,
    /// Process exit codes and when each is returned.
    pub exit_codes: Vec<CliExitCode>,
    /// Every command, groups before their leaves, in declaration order.
    pub commands: Vec<CliCommand>,
    /// JSON Schema of the document `--json` writes to stderr when a command fails.
    pub error_schema: schemars::Schema,
}

/// One command of the tree: a group or a leaf.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliCommand {
    /// Command path below `rift`, for example `["server", "start"]`; empty for the root.
    pub path: Vec<String>,
    /// One-line description from the command's doc comment.
    pub about: String,
    /// Remaining paragraphs of the doc comment, absent when there are none.
    pub long_about: Option<String>,
    /// Usage line as clap renders it, without styling.
    pub usage: String,
    /// Whether help omits the command.
    pub hidden: bool,
    /// Whether the command only groups subcommands.
    pub group: bool,
    /// Arguments of this command, the global arguments left out.
    pub arguments: Vec<CliArgument>,
    /// Registry slugs of the failures the command returns, linked to the error registry.
    pub errors: Vec<String>,
    /// JSON Schema of the `--json` outcome; absent for `mcp`, `steer`, and groups.
    pub outcome_schema: Option<schemars::Schema>,
    /// Captured runs of the command.
    pub examples: Vec<CliExample>,
}

/// How an argument is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CliArgumentKind {
    /// A value given by position.
    Positional,
    /// A switch that takes no value.
    Flag,
    /// A named argument that takes a value.
    Option,
}

/// One argument of a command.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliArgument {
    /// clap argument id.
    pub id: String,
    /// How the argument is given.
    pub kind: CliArgumentKind,
    /// Long name without its dashes.
    pub long: Option<String>,
    /// Short name without its dash.
    pub short: Option<String>,
    /// Placeholder of the value, for an argument that takes one.
    pub value_name: Option<String>,
    /// Help text.
    pub help: String,
    /// Whether the command refuses to run without it.
    pub required: bool,
    /// Whether the argument may be given more than once.
    pub repeated: bool,
    /// Value used when the argument is absent.
    pub default: Option<String>,
    /// Every value the argument accepts, when the set is closed.
    pub possible_values: Vec<String>,
    /// Environment variable clap reads the value from, when one is declared.
    pub env: Option<String>,
    /// Whether help omits the argument.
    pub hidden: bool,
}

/// One environment variable the CLI reads.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliEnvironmentVariable {
    /// Variable name.
    pub name: String,
    /// What the variable changes.
    pub effect: String,
    /// Command paths that read it; empty when every command does.
    pub commands: Vec<Vec<String>>,
}

/// One process exit code.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliExitCode {
    /// The code.
    pub code: u8,
    /// When the process returns it.
    pub meaning: String,
}

/// Where a captured example comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CliExampleSource {
    /// The binary ran in a temporary workspace.
    Process,
    /// The output layer rendered fixed outcomes in process; the command did not run.
    Rendered,
}

/// One captured run of a command.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliExample {
    /// Stable id, unique within the command, used as the docs anchor.
    pub id: String,
    /// One-line title.
    pub title: String,
    /// Arguments after `rift`.
    pub arguments: Vec<String>,
    /// Where the example comes from.
    pub source: CliExampleSource,
    /// Exit code of the run.
    pub exit_code: u8,
    /// Terminal view: stdout and stderr in the order written, with `--color always`.
    pub terminal: Vec<CliLine>,
    /// What a pipe reads from stdout, with color off.
    pub piped_stdout: String,
    /// What stdout holds under `--json`, absent where the command has no JSON outcome.
    pub json: Option<serde_json::Value>,
}

/// One of the two process streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CliStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// One line of a terminal view.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliLine {
    /// The stream the line was written to.
    pub stream: CliStream,
    /// The line's text runs.
    pub spans: Vec<CliSpan>,
}

/// One run of text in one color role.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliSpan {
    /// The text.
    pub text: String,
    /// Color role of the span; absent for unstyled text.
    pub role: Option<CliRoleName>,
}

/// The name of a color role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CliRoleName {
    /// Green: the text after the ok glyph.
    Success,
    /// Bold red: the error code.
    Failure,
    /// Yellow: the text after the warn glyph.
    Warning,
    /// Bold: the values a line reports.
    Value,
    /// Cyan: a command the operator can copy.
    Command,
    /// Dim: causes, table headers, units, elapsed time.
    Muted,
}

impl From<Role> for CliRoleName {
    fn from(role: Role) -> Self {
        match role {
            Role::Success => Self::Success,
            Role::Failure => Self::Failure,
            Role::Warning => Self::Warning,
            Role::Value => Self::Value,
            Role::Command => Self::Command,
            Role::Muted => Self::Muted,
        }
    }
}

/// One color role and what it marks.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliRole {
    /// The role's name.
    pub name: CliRoleName,
    /// What spans in this role mark.
    pub meaning: String,
}

/// One glyph of the status vocabulary.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliGlyph {
    /// The emoji.
    pub glyph: String,
    /// The glyph's name, also its plain tag.
    pub name: String,
    /// What a line starting with it reports.
    pub meaning: String,
}

/// The process exit codes.
const EXIT_CODES: [(u8, &str); 3] = [
    (0, "the command reached the state it was asked for"),
    (1, "the command failed; stderr names the registry code"),
    (2, "the arguments were refused before the command ran"),
];

/// The environment variables the CLI reads, with the command paths that read them.
fn environment() -> Vec<CliEnvironmentVariable> {
    let every = Vec::new;
    let one = |path: &[&str]| vec![path.iter().map(|part| (*part).to_owned()).collect()];
    [
        (
            "NO_COLOR",
            "set and not empty, turns color off under `--color auto`",
            every(),
        ),
        (
            "CLICOLOR_FORCE",
            "set and not empty, turns color on under `--color auto` on any stream",
            every(),
        ),
        (
            "CI",
            "set, turns color and in-place redraws off under `--color auto`",
            every(),
        ),
        (
            "TERM",
            "`dumb` turns in-place redraws off",
            every(),
        ),
        (
            "LANG",
            "a value ending in UTF-8 lets glyphs draw as emoji on Linux; otherwise lines carry their plain tags",
            every(),
        ),
        (
            "RUST_LOG",
            "the stderr tracing filter; it wins over `--verbose`",
            every(),
        ),
        (
            crate::steer::STEER_ENV_VAR,
            "exactly `0` turns steering off",
            one(&["steer"]),
        ),
        (
            "HOME",
            "the home folder `--user` writes below; `USERPROFILE` on Windows",
            vec![
                vec!["config".to_owned(), "set".to_owned()],
                vec!["install".to_owned()],
            ],
        ),
    ]
    .into_iter()
    .map(|(name, effect, commands)| CliEnvironmentVariable {
        name: name.to_owned(),
        effect: effect.to_owned(),
        commands,
    })
    .collect()
}

/// Registry slugs each command path returns.
fn errors(path: &[String]) -> Vec<String> {
    use rift_error::errors::cli;

    let prefixed = |prefix: &str| -> Vec<&'static str> {
        rift_error::errors::registry()
            .map(|definition| definition.slug)
            .filter(|slug| slug.starts_with(prefix))
            .collect()
    };

    let start = [
        cli::server_already_serving::SLUG.as_str(),
        cli::server_spawn_failed::SLUG.as_str(),
        cli::server_start_exited::SLUG.as_str(),
        cli::server_start_timed_out::SLUG.as_str(),
    ];
    let stop = [
        cli::server_election_unreleased::SLUG.as_str(),
        cli::server_stop_request_failed::SLUG.as_str(),
        cli::server_stop_refused::SLUG.as_str(),
        cli::server_stop_timed_out::SLUG.as_str(),
    ];
    let slugs: Vec<&str> = match path
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["config", "set"] => prefixed("rift.cli.config_"),
        ["server", "start"] => start.to_vec(),
        ["server", "stop"] => stop.to_vec(),
        ["server", "restart"] => stop.into_iter().chain(start).collect(),
        ["server", "logs"] => vec![cli::server_logs_unavailable::SLUG.as_str()],
        ["install"] => prefixed("rift.cli.install_"),
        ["update"] => prefixed("rift.cli.update_"),
        _ => Vec::new(),
    };
    slugs.into_iter().map(str::to_owned).collect()
}

/// The JSON Schema of a command's `--json` outcome, or of each `server logs` record.
fn outcome_schema(path: &[String]) -> Option<schemars::Schema> {
    let command = path.join(" ");
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let schema = match path.as_slice() {
        ["config", _] => Some(schemars::schema_for!(crate::config::ConfigDocument)),
        ["index", _] => Some(schemars::schema_for!(crate::index::IndexOutcome)),
        ["server", "logs"] => {
            return Some(schemars::schema_for!(
                crate::server::LogRecordDocument<'static>
            ));
        }
        ["server", "list"] => Some(schemars::schema_for!(crate::server::ListDocument<'static>)),
        ["server", _] => Some(schemars::schema_for!(crate::server::ServerOutcome)),
        ["update"] => Some(schemars::schema_for!(crate::update::UpdateDocument)),
        ["install"] => Some(schemars::schema_for!(crate::install::InstallDocument)),
        _ => None,
    }?;
    Some(with_command(schema, &command))
}

/// `schema` with the top-level `command` member of a command outcome, fixed to `command`.
/// The outcome's own schema moves to `$defs`, and its references to the
/// document root (a recursive outcome, such as a restart holding its stop and start) follow
/// it there, so a nested outcome carries no `command` member.
fn with_command(schema: schemars::Schema, command: &str) -> schemars::Schema {
    let serde_json::Value::Object(mut outcome) = schema.to_value() else {
        return schema_fallback();
    };
    let title = outcome
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Outcome")
        .to_owned();
    let reference = format!("#/$defs/{title}");
    let mut definitions = match outcome.remove("$defs") {
        Some(serde_json::Value::Object(definitions)) => definitions,
        _ => serde_json::Map::new(),
    };
    let dialect = outcome.remove("$schema");
    let mut outcome = serde_json::Value::Object(outcome);
    rebase_root_references(&mut outcome, &reference);
    for definition in definitions.values_mut() {
        rebase_root_references(definition, &reference);
    }
    definitions.insert(title.clone(), outcome);
    let mut document = serde_json::json!({
        "title": title,
        "type": "object",
        "required": ["command"],
        "properties": {
            "command": {
                "description": "The command path below `rift`.",
                "const": command,
            },
        },
        "allOf": [{ "$ref": reference }],
        "$defs": definitions,
    });
    if let (Some(dialect), Some(object)) = (dialect, document.as_object_mut()) {
        object.insert("$schema".to_owned(), dialect);
    }
    schemars::Schema::try_from(document).unwrap_or(schema_fallback())
}

/// The schema that accepts any document, for a value that is not a schema object.
fn schema_fallback() -> schemars::Schema {
    schemars::Schema::from(true)
}

/// Points every `$ref` to the document root inside `value` at `reference`.
fn rebase_root_references(value: &mut serde_json::Value, reference: &str) {
    match value {
        serde_json::Value::Object(object) => {
            if object.get("$ref").and_then(serde_json::Value::as_str) == Some("#") {
                object.insert("$ref".to_owned(), reference.into());
            }
            for nested in object.values_mut() {
                rebase_root_references(nested, reference);
            }
        }
        serde_json::Value::Array(items) => {
            for nested in items {
                rebase_root_references(nested, reference);
            }
        }
        _ => {}
    }
}

/// The text of a clap string, without styling.
fn plain(text: Option<&clap::builder::StyledStr>) -> Option<String> {
    text.map(ToString::to_string)
        .filter(|text| !text.is_empty())
}

/// One argument as the reference lists it.
fn argument(arg: &clap::Arg) -> CliArgument {
    use clap::ArgAction;

    let takes_value = arg.get_num_args().is_some_and(|range| range.takes_values());
    let kind = if arg.is_positional() {
        CliArgumentKind::Positional
    } else if takes_value {
        CliArgumentKind::Option
    } else {
        CliArgumentKind::Flag
    };
    let default: Vec<String> = arg
        .get_default_values()
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    CliArgument {
        id: arg.get_id().to_string(),
        kind,
        long: arg.get_long().map(str::to_owned),
        short: arg.get_short().map(String::from),
        value_name: takes_value.then(|| {
            arg.get_value_names()
                .and_then(|names| names.first())
                .map_or_else(
                    || arg.get_id().to_string().to_uppercase(),
                    ToString::to_string,
                )
        }),
        help: plain(arg.get_help()).unwrap_or_default(),
        required: arg.is_required_set(),
        repeated: matches!(arg.get_action(), ArgAction::Append | ArgAction::Count),
        default: (!default.is_empty()).then(|| default.join(",")),
        possible_values: arg
            .get_possible_values()
            .iter()
            .filter(|value| !value.is_hide_set())
            .map(|value| value.get_name().to_owned())
            .collect(),
        // clap's `env` feature is off: no argument reads a variable through clap.
        env: None,
        hidden: arg.is_hide_set(),
    }
}

/// Appends `command` at `path`, then its subcommands, in declaration order.
fn walk(command: &clap::Command, path: &[String], commands: &mut Vec<CliCommand>) {
    let usage = command
        .clone()
        .render_usage()
        .to_string()
        .trim_start_matches("Usage: ")
        .to_owned();
    let group = command.has_subcommands() && !path.is_empty();
    let leaf = !command.has_subcommands();
    commands.push(CliCommand {
        path: path.to_vec(),
        about: plain(command.get_about()).unwrap_or_default(),
        long_about: plain(command.get_long_about()),
        usage,
        hidden: command.is_hide_set(),
        group,
        arguments: command
            .get_arguments()
            .filter(|arg| !is_global(arg))
            .map(argument)
            .collect(),
        errors: errors(path),
        outcome_schema: if leaf { outcome_schema(path) } else { None },
        examples: Vec::new(),
    });
    for subcommand in command.get_subcommands() {
        if subcommand.get_name() == "help" {
            continue;
        }
        let mut child = path.to_vec();
        child.push(subcommand.get_name().to_owned());
        walk(subcommand, &child, commands);
    }
}

/// Whether `arg` is one of the arguments every command accepts.
fn is_global(arg: &clap::Arg) -> bool {
    arg.is_global_set() || matches!(arg.get_id().as_str(), "help" | "version")
}

/// The reference of this build's command tree, with no captured example.
#[must_use]
pub fn reference() -> CliReference {
    let mut command = <crate::Cli as clap::CommandFactory>::command();
    command.build();
    let mut commands = Vec::new();
    walk(&command, &[], &mut commands);
    CliReference {
        error_schema: schemars::schema_for!(crate::ErrorDocument),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        glyphs: Glyph::ALL
            .iter()
            .map(|glyph| CliGlyph {
                glyph: glyph.emoji().to_string(),
                name: glyph.name().to_owned(),
                meaning: glyph.meaning().to_owned(),
            })
            .collect(),
        roles: Role::ALL
            .iter()
            .map(|role| CliRole {
                name: (*role).into(),
                meaning: role.meaning().to_owned(),
            })
            .collect(),
        global_arguments: command
            .get_arguments()
            .filter(|arg| is_global(arg))
            .map(argument)
            .collect(),
        environment: environment(),
        exit_codes: EXIT_CODES
            .iter()
            .map(|(code, meaning)| CliExitCode {
                code: *code,
                meaning: (*meaning).to_owned(),
            })
            .collect(),
        commands,
    }
}

/// The workspace state an example needs before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixtureState {
    /// The docs fixture as committed, with no index.
    NoIndex,
    /// The docs fixture after `rift index sync --initial`.
    Indexed,
    /// The docs fixture with its server serving.
    ServerRunning,
}

/// One example as declared: what the capture runs and what it expects.
#[derive(Clone, Copy, Debug)]
pub struct ExampleDeclaration {
    /// Command path the example documents.
    pub path: &'static [&'static str],
    /// Stable id, unique within the command.
    pub id: &'static str,
    /// One-line title.
    pub title: &'static str,
    /// Arguments after `rift`.
    pub arguments: &'static [&'static str],
    /// The state the capture prepares first.
    pub state: FixtureState,
    /// The exit code the run must return.
    pub exit_code: u8,
    /// What the process reads on stdin.
    pub stdin: Option<&'static str>,
    /// Whether the command answers `--json`.
    pub json: bool,
}

/// An example with `json` on, no stdin, and exit code 0.
const fn example(
    path: &'static [&'static str],
    id: &'static str,
    title: &'static str,
    arguments: &'static [&'static str],
    state: FixtureState,
) -> ExampleDeclaration {
    ExampleDeclaration {
        path,
        id,
        title,
        arguments,
        state,
        exit_code: 0,
        stdin: None,
        json: true,
    }
}

/// Every example the capture runs, in the order of the commands.
pub const EXAMPLES: &[ExampleDeclaration] = &[
    example(
        &["config", "set"],
        "telemetry",
        "Disable request statistics for this project",
        &["config", "set", "--telemetry.disabled=true"],
        FixtureState::NoIndex,
    ),
    example(
        &["config", "recommend"],
        "recommend",
        "Recommend language servers for the visible project files",
        &["config", "recommend"],
        FixtureState::NoIndex,
    ),
    ExampleDeclaration {
        exit_code: 2,
        json: false,
        ..example(
            &["mcp"],
            "json-refused",
            "`--json` is refused; `--output` selects the answer format",
            &["mcp", "--json"],
            FixtureState::NoIndex,
        )
    },
    example(
        &["index", "sync"],
        "initial",
        "Build the index and analyze recent Git revisions",
        &["index", "sync", "--initial"],
        FixtureState::NoIndex,
    ),
    example(
        &["index", "prune"],
        "prune",
        "Keep the newest Git revision",
        &["index", "prune", "--all", "--revisions=1"],
        FixtureState::Indexed,
    ),
    example(
        &["index", "compact"],
        "compact",
        "Compact the index",
        &["index", "compact"],
        FixtureState::Indexed,
    ),
    example(
        &["index", "info"],
        "info",
        "Index sizes and totals",
        &["index", "info"],
        FixtureState::Indexed,
    ),
    example(
        &["server", "start"],
        "start",
        "Start the workspace server",
        &["server", "start"],
        FixtureState::NoIndex,
    ),
    example(
        &["server", "stop"],
        "stop",
        "Stop the workspace server",
        &["server", "stop"],
        FixtureState::ServerRunning,
    ),
    example(
        &["server", "restart"],
        "restart",
        "Restart the workspace server",
        &["server", "restart"],
        FixtureState::ServerRunning,
    ),
    example(
        &["server", "status"],
        "serving",
        "A server is serving",
        &["server", "status"],
        FixtureState::ServerRunning,
    ),
    example(
        &["server", "status"],
        "not-running",
        "No server is running",
        &["server", "status"],
        FixtureState::NoIndex,
    ),
    ExampleDeclaration {
        json: false,
        ..example(
            &["server", "logs"],
            "empty",
            "A workspace with no recorded diagnostics",
            &["server", "logs"],
            FixtureState::NoIndex,
        )
    },
    ExampleDeclaration {
        exit_code: 1,
        ..example(
            &["update"],
            "unreachable",
            "The release lookup fails",
            &["update"],
            FixtureState::NoIndex,
        )
    },
    example(
        &["install"],
        "claude",
        "Write the Claude Code skill and steering hook",
        &["install", "claude"],
        FixtureState::NoIndex,
    ),
    ExampleDeclaration {
        stdin: Some("{}"),
        json: false,
        ..example(
            &["steer"],
            "empty-call",
            "A hook call that names no tool",
            &["steer"],
            FixtureState::NoIndex,
        )
    },
];

/// The ANSI sequences the output layer emits, by the role they open.
fn role_of(sequence: &str) -> Option<Role> {
    Role::ALL
        .into_iter()
        .find(|role| role.style().render().to_string() == sequence)
}

/// Splits `line` into spans by the ANSI sequences the output layer emits.
///
/// # Errors
///
/// Refuses any escape sequence the six roles and the reset do not emit, so an unplanned
/// style cannot reach the docs.
pub fn spans(line: &str) -> Result<Vec<CliSpan>, String> {
    const RESET: &str = "\u{1b}[0m";
    let mut spans: Vec<CliSpan> = Vec::new();
    let mut role: Option<Role> = None;
    let mut rest = line;
    while !rest.is_empty() {
        let Some(start) = rest.find('\u{1b}') else {
            push_span(&mut spans, rest, role);
            break;
        };
        push_span(&mut spans, &rest[..start], role);
        rest = &rest[start..];
        // An opening is one or two sequences: `failure` sets bold, then red.
        let sequences: Vec<&str> = rest
            .match_indices('m')
            .take(2)
            .map(|(end, _)| &rest[..=end])
            .collect();
        if rest.starts_with(RESET) {
            role = None;
            rest = &rest[RESET.len()..];
        } else if let Some((matched, found)) = sequences
            .iter()
            .rev()
            .find_map(|sequence| role_of(sequence).map(|found| (*sequence, found)))
        {
            role = Some(found);
            rest = &rest[matched.len()..];
        } else {
            return Err(format!("unplanned escape sequence in {line:?}"));
        }
    }
    Ok(spans)
}

fn push_span(spans: &mut Vec<CliSpan>, text: &str, role: Option<Role>) {
    if text.is_empty() {
        return;
    }
    let role = role.map(CliRoleName::from);
    match spans.last_mut() {
        Some(last) if last.role == role => last.text.push_str(text),
        _ => spans.push(CliSpan {
            text: text.to_owned(),
            role,
        }),
    }
}

/// The terminal view of a run: its stderr lines, then its stdout lines.
///
/// # Errors
///
/// Refuses a line [`spans`] refuses.
pub fn terminal(stderr: &str, stdout: &str) -> Result<Vec<CliLine>, String> {
    let mut lines = Vec::new();
    for (stream, text) in [(CliStream::Stderr, stderr), (CliStream::Stdout, stdout)] {
        for line in text.lines() {
            lines.push(CliLine {
                stream,
                spans: spans(line)?,
            });
        }
    }
    Ok(lines)
}

/// The examples the output layer renders in process, for commands the capture cannot run
/// to success: `rift update` needs a published release. Each pairs its command path with
/// the example.
///
/// # Errors
///
/// Refuses a rendered line [`spans`] refuses.
pub fn rendered_examples() -> Result<Vec<(Vec<String>, CliExample)>, String> {
    use semver::Version;

    use crate::style::{Output, OutputStyle, Report as _};
    use crate::update::{OldBinaryCleanup, UpdateOutcome, UpdateStage};

    let terminal_style = OutputStyle {
        color: true,
        ..OutputStyle::plain()
    };
    let output = Output {
        stdout: terminal_style,
        stderr: terminal_style,
    };
    let latest = Version::new(0, 0, 109);
    let render = |stages: Vec<UpdateStage>,
                  outcome: &UpdateOutcome|
     -> Result<CliExample, String> {
        let stderr = crate::progress::rendered_stages(output, stages);
        let stdout: String = crate::style::rendered(&outcome.lines(terminal_style), terminal_style);
        let piped: String =
            crate::style::rendered(&outcome.lines(OutputStyle::plain()), OutputStyle::plain());
        Ok(CliExample {
            id: String::new(),
            title: String::new(),
            arguments: vec!["update".to_owned()],
            source: CliExampleSource::Rendered,
            exit_code: 0,
            terminal: terminal(&stderr, &stdout)?,
            piped_stdout: piped,
            json: Some(json_document("update", outcome.json())),
        })
    };
    let updated = render(
        vec![
            UpdateStage::CheckingRelease,
            UpdateStage::ReleaseFound {
                latest: latest.clone(),
            },
            UpdateStage::Downloading {
                received_bytes: 12_300_000,
                total_bytes: Some(12_300_000),
            },
            UpdateStage::Verifying,
            UpdateStage::Extracting,
            UpdateStage::Installing,
            UpdateStage::Installed,
        ],
        &UpdateOutcome::Updated {
            from: Version::new(0, 0, 108),
            to: latest.clone(),
            cleanup: OldBinaryCleanup::Unnecessary,
        },
    )?;
    let current = render(
        vec![
            UpdateStage::CheckingRelease,
            UpdateStage::ReleaseFound {
                latest: latest.clone(),
            },
        ],
        &UpdateOutcome::Current(latest),
    )?;
    let path = vec!["update".to_owned()];
    let listing = crate::server::Listing::example();
    let list = CliExample {
        id: "list".to_owned(),
        title: "The servers running on this machine".to_owned(),
        arguments: vec!["server".to_owned(), "list".to_owned()],
        source: CliExampleSource::Rendered,
        exit_code: 0,
        terminal: terminal(
            "",
            &crate::style::rendered(&listing.lines(terminal_style), terminal_style),
        )?,
        piped_stdout: crate::style::rendered(
            &listing.lines(OutputStyle::plain()),
            OutputStyle::plain(),
        ),
        json: Some(json_document("server list", listing.json())),
    };
    Ok(vec![
        (vec!["server".to_owned(), "list".to_owned()], list),
        (
            path.clone(),
            CliExample {
                id: "updated".to_owned(),
                title: "A newer release replaces the binary".to_owned(),
                ..updated
            },
        ),
        (
            path,
            CliExample {
                id: "current".to_owned(),
                title: "The binary is the latest release".to_owned(),
                ..current
            },
        ),
    ])
}

/// The `--json` document of `command` with `fields`, as [`crate::style::Output::report`]
/// writes it.
fn json_document(command: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut document = serde_json::Map::new();
    document.insert("command".to_owned(), command.into());
    if let serde_json::Value::Object(fields) = fields {
        document.extend(fields);
    }
    serde_json::Value::Object(document)
}

/// The JSON Schema `docs/public/cli.schema.json` holds.
#[must_use]
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(CliReference)
}

/// Writes `reference` and its schema below `public` as `cli.json` and `cli.schema.json`,
/// pretty-printed with a final newline.
///
/// # Errors
///
/// Returns the I/O error of a write, or the serialization error of either document.
pub fn write(public: &Path, reference: &CliReference) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(public)?;
    std::fs::write(public.join("cli.json"), document(reference)?)?;
    std::fs::write(public.join("cli.schema.json"), document(&schema())?)?;
    Ok(())
}

/// `value` pretty-printed with a final newline, as every generated docs file is.
///
/// # Errors
///
/// Returns the serialization error of `value`.
pub fn document(value: &impl Serialize) -> Result<String, serde_json::Error> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::{CliRoleName, reference, spans};

    #[test]
    fn spans_follow_the_six_roles_and_refuse_any_other_escape() {
        let parsed = spans(
            "✅ \u{1b}[32mrift server listening on \u{1b}[0m\u{1b}[1m127.0.0.1:41873\u{1b}[0m",
        )
        .expect("planned escapes");
        let read: Vec<(&str, Option<CliRoleName>)> = parsed
            .iter()
            .map(|span| (span.text.as_str(), span.role))
            .collect();
        assert_eq!(
            read,
            [
                ("✅ ", None),
                ("rift server listening on ", Some(CliRoleName::Success)),
                ("127.0.0.1:41873", Some(CliRoleName::Value)),
            ]
        );
        let failure = spans("❌ rift: \u{1b}[1m\u{1b}[31merror[x]\u{1b}[0m: y").expect("failure");
        assert_eq!(failure[1].role, Some(CliRoleName::Failure));
        assert_eq!(failure[1].text, "error[x]");
        assert!(spans("\u{1b}[35mmagenta\u{1b}[0m").is_err());
        assert!(spans("\u{1b}[4munderline").is_err());
    }

    #[test]
    fn rendered_update_examples_end_with_their_outcome() {
        let examples = super::rendered_examples().expect("rendered examples");
        let updates: Vec<_> = examples
            .iter()
            .filter(|(path, _)| path == &["update"])
            .collect();
        assert_eq!(updates.len(), 2);
        let listing = examples
            .iter()
            .find(|(path, _)| path == &["server", "list"])
            .expect("a rendered listing");
        assert!(
            listing.1.piped_stdout.starts_with("🔍 1 rift server"),
            "{listing:?}"
        );
        for (_, example) in updates {
            let last = example.terminal.last().expect("an outcome line");
            assert!(last.spans[0].text.starts_with('✅'), "{example:?}");
            assert!(example.piped_stdout.starts_with("✅ "), "{example:?}");
        }
    }

    #[test]
    fn every_registered_cli_failure_belongs_to_a_command() {
        let reference = reference();
        let listed: std::collections::BTreeSet<&str> = reference
            .commands
            .iter()
            .flat_map(|command| command.errors.iter().map(String::as_str))
            .collect();
        let registered = rift_error::errors::registry()
            .map(|definition| definition.slug)
            .filter(|slug| slug.starts_with("rift.cli."));
        for slug in registered {
            assert!(listed.contains(slug), "{slug} is listed under no command");
        }
    }

    #[test]
    fn the_environment_names_the_constants_the_code_reads() {
        let names: Vec<String> = super::environment()
            .into_iter()
            .map(|variable| variable.name)
            .collect();
        assert!(names.iter().any(|name| name == crate::steer::STEER_ENV_VAR));
        for name in [
            "NO_COLOR",
            "CLICOLOR_FORCE",
            "CI",
            "TERM",
            "LANG",
            "RUST_LOG",
        ] {
            assert!(names.iter().any(|listed| listed == name), "{name}");
        }
    }
}
