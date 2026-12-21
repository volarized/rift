//! The CLI reference `cargo xtask cli-reference` exports for the docs.
//!
//! The command tree comes from [`crate::command`] through clap's getters; the environment
//! variables are a table here, next to a test that checks them against the constants the code
//! reads.

use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

/// The CLI reference `cargo xtask cli-reference` exports for the docs.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CliReference {
    /// Package version of the binary the reference was captured from.
    pub version: String,
    /// Arguments every command accepts.
    pub global_arguments: Vec<CliArgument>,
    /// Environment variables the CLI reads.
    pub environment: Vec<CliEnvironmentVariable>,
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
    /// JSON Schema of the `--json` outcome; absent for `mcp` and groups.
    pub outcome_schema: Option<schemars::Schema>,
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

/// The environment variables the CLI reads, with the command paths that read them.
fn environment() -> Vec<CliEnvironmentVariable> {
    let every = Vec::new;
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
            "HOME",
            "the home folder `--user` writes below; `USERPROFILE` on Windows",
            vec![vec!["config".to_owned(), "set".to_owned()]],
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

/// The JSON Schema of a command's `--json` outcome, or of each `server logs` record.
fn outcome_schema(path: &[String]) -> Result<Option<schemars::Schema>, rift_error::RiftError> {
    let command = path.join(" ");
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let schema = match path.as_slice() {
        ["config", _] => Some(schemars::schema_for!(crate::config::ConfigDocument)),
        ["index", "info"] => Some(schemars::schema_for!(crate::index::InfoReport)),
        ["index", _] => Some(schemars::schema_for!(crate::index::IndexOutcome)),
        ["server", "logs"] => {
            return Ok(Some(schemars::schema_for!(
                crate::server::LogRecordDocument<'static>
            )));
        }
        ["server", "list"] => Some(schemars::schema_for!(crate::server::ListDocument<'static>)),
        ["server", _] => Some(schemars::schema_for!(crate::server::ServerOutcome)),
        ["update"] => Some(schemars::schema_for!(crate::update::UpdateDocument)),
        ["configure", "skill"] => Some(schemars::schema_for!(crate::configure::SkillOutcome)),
        ["configure", "mcp"] => Some(schemars::schema_for!(crate::configure::McpOutcome)),
        _ => None,
    };
    schema
        .map(|schema| with_command(schema, &command))
        .transpose()
}

/// `schema` with the top-level `command` member of a command outcome, fixed to `command`.
/// The outcome's own schema moves to `$defs`, and its references to the
/// document root (a recursive outcome, such as a restart holding its stop and start) follow
/// it there, so a nested outcome carries no `command` member.
fn with_command(
    schema: schemars::Schema,
    command: &str,
) -> Result<schemars::Schema, rift_error::RiftError> {
    let serde_json::Value::Object(mut outcome) = schema.to_value() else {
        return Err(rift_error::errors::cli::command_schema_invalid()
            .command(command)
            .detail("expected an object schema")
            .error());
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
    schemars::Schema::try_from(document).map_err(|detail| {
        rift_error::errors::cli::command_schema_invalid()
            .command(command)
            .detail(detail)
            .error()
    })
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
fn walk(
    command: &clap::Command,
    path: &[String],
    commands: &mut Vec<CliCommand>,
) -> Result<(), rift_error::RiftError> {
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
        outcome_schema: if leaf { outcome_schema(path)? } else { None },
    });
    for subcommand in command.get_subcommands() {
        if subcommand.get_name() == "help" {
            continue;
        }
        let mut child = path.to_vec();
        child.push(subcommand.get_name().to_owned());
        walk(subcommand, &child, commands)?;
    }
    Ok(())
}

/// Whether `arg` is one of the arguments every command accepts.
fn is_global(arg: &clap::Arg) -> bool {
    arg.is_global_set() || matches!(arg.get_id().as_str(), "help" | "version")
}

/// The reference of this build's command tree.
///
/// # Errors
///
/// Returns a registered error naming the command when its generated outcome schema
/// cannot be wrapped as a command document.
pub fn reference() -> Result<CliReference, rift_error::RiftError> {
    let mut command = <crate::Cli as clap::CommandFactory>::command();
    command.build();
    let mut commands = Vec::new();
    walk(&command, &[], &mut commands)?;
    Ok(CliReference {
        error_schema: schemars::schema_for!(crate::ErrorDocument),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        global_arguments: command
            .get_arguments()
            .filter(|arg| is_global(arg))
            .map(argument)
            .collect(),
        environment: environment(),
        commands,
    })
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
    #[test]
    fn malformed_command_schema_is_refused() {
        for schema in [true, false] {
            let error = super::with_command(schemars::Schema::from(schema), "server start")
                .expect_err("malformed command schema must fail generation");
            assert_eq!(error.slug().as_str(), "rift.cli.command_schema_invalid");
            assert_eq!(
                error.message(),
                "the generated schema for command `rift server start` is malformed: expected an object schema"
            );
            assert_eq!(
                error.action(),
                "fix the command outcome schema and regenerate the CLI reference"
            );
        }
    }

    #[test]
    fn command_descriptions_come_from_clap() {
        let mut tree = <crate::Cli as clap::CommandFactory>::command();
        tree.build();
        for command in super::reference().expect("valid command schemas").commands {
            let source = command.path.iter().fold(&tree, |parent, name| {
                parent.find_subcommand(name).expect("command in clap")
            });
            assert_eq!(
                command.about,
                source
                    .get_about()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                "{}",
                command.path.join(" ")
            );
            assert_eq!(
                command.long_about,
                source.get_long_about().map(ToString::to_string),
                "{}",
                command.path.join(" ")
            );
        }
    }

    #[test]
    fn the_environment_names_the_constants_the_code_reads() {
        let names: Vec<String> = super::environment()
            .into_iter()
            .map(|variable| variable.name)
            .collect();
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
