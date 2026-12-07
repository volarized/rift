//! `rift install skill` and `rift install mcp` write the Rift skill and the
//! `rift` MCP server entry where each coding agent reads them.
//!
//! [`Agent`] carries every agent's project locations as data: its skills folder
//! and its MCP configuration file with that file's [`McpFormat`]. The merge of
//! the `rift` entry is pure and planned for every target before any file is
//! written, so a refused document leaves no partial install.

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use rift_error::{RiftError, errors};
use rift_mcp::skill::SKILL_NAME;
use serde_json::{Value, json};

use crate::skill::{remove_skill, write_atomic, write_skill};
use crate::style::{Glyph, OutputStyle, Report, StatusLine};

#[derive(Debug, Subcommand)]
pub(super) enum InstallCommand {
    /// Write the Rift skill into each agent's skills folder, `.agents/skills` by default.
    Skill {
        /// Agents whose skills folder receives the skill, comma-separated.
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "path")]
        agent: Vec<Agent>,
        /// A skills folder; the skill lands in its `rift` folder.
        #[arg(long, value_name = "DIR")]
        path: Option<PathBuf>,
        /// Delete the `rift` folder below each skills folder instead of writing it.
        #[arg(long)]
        remove: bool,
    },
    /// Create or update the `rift` MCP server entry in each agent's configuration, `.mcp.json` by default.
    Mcp {
        /// Agents whose MCP configuration receives the entry, comma-separated.
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "path")]
        agent: Vec<Agent>,
        /// A `.json` (`mcpServers`) or `.toml` (`mcp_servers`) configuration file.
        #[arg(long, value_name = "FILE")]
        path: Option<PathBuf>,
        /// Delete the `rift` entry instead of writing it.
        #[arg(long)]
        remove: bool,
    },
}

/// A coding agent `rift install` writes for. Variants carry no documentation
/// of their own: clap renders a value's doc comment as per-value help, which
/// turns the whole command's help into its long form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum Agent {
    Claude,
    Codex,
    Zed,
    Copilot,
}

/// Where an agent reads the skill and its MCP servers in a project.
struct AgentLocations {
    /// The skills folder; the skill lands in its `rift` folder.
    skills: &'static str,
    /// The MCP configuration file.
    mcp: &'static str,
    /// The shape of `mcp`.
    format: McpFormat,
}

impl Agent {
    const fn locations(self) -> AgentLocations {
        match self {
            Self::Claude => AgentLocations {
                skills: ".claude/skills",
                mcp: DEFAULT_MCP_FILE,
                format: McpFormat::McpServers,
            },
            Self::Codex => AgentLocations {
                skills: DEFAULT_SKILLS_DIR,
                mcp: ".codex/config.toml",
                format: McpFormat::CodexToml,
            },
            Self::Zed => AgentLocations {
                skills: DEFAULT_SKILLS_DIR,
                mcp: ".zed/settings.json",
                format: McpFormat::ZedSettings,
            },
            Self::Copilot => AgentLocations {
                skills: ".github/skills",
                mcp: DEFAULT_MCP_FILE,
                format: McpFormat::McpServers,
            },
        }
    }
}

/// The skills folder `rift install skill` writes without `--agent` or `--path`.
const DEFAULT_SKILLS_DIR: &str = ".agents/skills";
/// The MCP configuration `rift install mcp` writes without `--agent` or `--path`.
const DEFAULT_MCP_FILE: &str = ".mcp.json";
/// Key of the installed server entry in every configuration shape.
const MCP_SERVER: &str = "rift";

type MergeError = Box<dyn StdError + Send + Sync>;

/// The shape of an MCP configuration file: its syntax, the key that holds the
/// servers, and the `rift` entry under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpFormat {
    /// JSON with servers under `mcpServers`: `.mcp.json` for Claude Code and Copilot.
    McpServers,
    /// JSON with servers under `context_servers`: Zed's settings.
    ZedSettings,
    /// TOML with servers under `[mcp_servers]`: Codex's `config.toml`.
    CodexToml,
}

impl McpFormat {
    /// The format `--path` names by its extension.
    fn of_path(path: &Path) -> Result<Self, RiftError> {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => Ok(Self::McpServers),
            Some("toml") => Ok(Self::CodexToml),
            _ => errors::cli::install_mcp_path_unsupported()
                .path(path)
                .fail(),
        }
    }

    /// The key that holds the servers.
    const fn container(self) -> &'static str {
        match self {
            Self::McpServers => "mcpServers",
            Self::ZedSettings => "context_servers",
            Self::CodexToml => "mcp_servers",
        }
    }

    /// The `rift` entry of a JSON format.
    fn json_entry(self) -> Value {
        match self {
            Self::McpServers => json!({"type": "stdio", "command": "rift", "args": ["mcp"]}),
            Self::ZedSettings => json!({"command": "rift", "args": ["mcp"], "env": {}}),
            Self::CodexToml => json!({"command": "rift", "args": ["mcp"]}),
        }
    }

    /// Creates, updates, or strips the `rift` entry in `text`, keeping every
    /// other key, server, and their order. Returns the new text and whether it changed.
    fn merge(self, text: &str, remove: bool) -> Result<(String, bool), MergeError> {
        match self {
            Self::McpServers | Self::ZedSettings => self.merge_json(text, remove),
            Self::CodexToml => merge_toml(text, remove),
        }
    }

    fn merge_json(self, text: &str, remove: bool) -> Result<(String, bool), MergeError> {
        let mut config: Value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(text)?
        };
        let Value::Object(root) = &mut config else {
            return Err(Box::new(McpShape::RootNotObject));
        };
        let container = self.container();
        let changed = if remove {
            match root.get_mut(container) {
                None => false,
                Some(Value::Object(servers)) => {
                    let changed = servers.remove(MCP_SERVER).is_some();
                    if changed && servers.is_empty() {
                        root.remove(container);
                    }
                    changed
                }
                Some(_) => return Err(Box::new(McpShape::ServersNotTable(container))),
            }
        } else {
            let Value::Object(servers) = root.entry(container).or_insert_with(|| json!({})) else {
                return Err(Box::new(McpShape::ServersNotTable(container)));
            };
            let entry = self.json_entry();
            if servers.get(MCP_SERVER) == Some(&entry) {
                false
            } else {
                servers.insert(MCP_SERVER.to_owned(), entry);
                true
            }
        };
        let mut rendered = format!("{config:#}");
        rendered.push('\n');
        Ok((rendered, changed))
    }
}

/// Whether a TOML `rift` entry is exactly `command = "rift"`, `args = ["mcp"]`.
fn toml_entry_is_current(entry: &toml_edit::Item) -> bool {
    entry.as_table_like().is_some_and(|entry| {
        entry.len() == 2
            && entry.get("command").and_then(toml_edit::Item::as_str) == Some("rift")
            && entry
                .get("args")
                .and_then(toml_edit::Item::as_array)
                .is_some_and(|args| args.iter().map(toml_edit::Value::as_str).eq([Some("mcp")]))
    })
}

/// Creates, updates, or strips `[mcp_servers.rift]` in a Codex `config.toml`,
/// keeping the document's other tables, comments, and formatting.
fn merge_toml(text: &str, remove: bool) -> Result<(String, bool), MergeError> {
    let mut document: toml_edit::DocumentMut = text.parse()?;
    let container = McpFormat::CodexToml.container();
    let changed = if remove {
        match document.get_mut(container) {
            None => false,
            Some(item) => {
                let servers = item
                    .as_table_like_mut()
                    .ok_or(McpShape::ServersNotTable(container))?;
                let changed = servers.remove(MCP_SERVER).is_some();
                if changed && servers.is_empty() {
                    document.remove(container);
                }
                changed
            }
        }
    } else {
        let servers = document
            .entry(container)
            .or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            })
            .as_table_like_mut()
            .ok_or(McpShape::ServersNotTable(container))?;
        let current = servers.get(MCP_SERVER).is_some_and(toml_entry_is_current);
        if !current {
            let mut entry = toml_edit::Table::new();
            entry.insert("command", toml_edit::value("rift"));
            entry.insert(
                "args",
                toml_edit::value(toml_edit::Array::from_iter(["mcp"])),
            );
            servers.insert(MCP_SERVER, toml_edit::Item::Table(entry));
        }
        !current
    };
    Ok((document.to_string(), changed))
}

/// Why an existing configuration could not carry the server entry.
#[derive(Debug, PartialEq, Eq)]
enum McpShape {
    /// The JSON document's top level is not an object.
    RootNotObject,
    /// The servers key exists and is not an object or table.
    ServersNotTable(&'static str),
}

impl fmt::Display for McpShape {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotObject => {
                formatter.write_str("the document's top level is not a JSON object")
            }
            Self::ServersNotTable(key) => write!(formatter, "the `{key}` key is not an object"),
        }
    }
}

impl StdError for McpShape {}

/// What `rift install skill` did to its skills folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SkillAction {
    /// The skill was generated and written.
    Written,
    /// The `rift` folder was removed.
    Removed,
}

/// `rift install skill --json`: each `rift` skill folder written or removed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SkillOutcome {
    action: SkillAction,
    roots: Vec<PathBuf>,
}

/// What `rift install mcp` did to one configuration file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum McpAction {
    /// The `rift` entry was created or replaced.
    Written,
    /// The `rift` entry was already current.
    Unchanged,
    /// The `rift` entry was removed.
    Removed,
    /// The file carried no `rift` entry to remove.
    Absent,
}

/// One configuration file `rift install mcp` handled.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct McpFile {
    path: PathBuf,
    action: McpAction,
}

/// `rift install mcp --json`: each configuration file and what happened to its `rift` entry.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct McpOutcome {
    files: Vec<McpFile>,
}

/// What a completed `rift install` command produces.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InstallOutcome {
    Skill(SkillOutcome),
    Mcp(McpOutcome),
}

impl Report for InstallOutcome {
    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::Skill(outcome) => {
                let (glyph, text) = match outcome.action {
                    SkillAction::Written => (Glyph::Write, "wrote the rift skill to "),
                    SkillAction::Removed => (Glyph::Clean, "removed the rift skill from "),
                };
                outcome
                    .roots
                    .iter()
                    .map(|root| {
                        StatusLine::new(glyph)
                            .text(text)
                            .value(root.display().to_string())
                    })
                    .collect()
            }
            Self::Mcp(outcome) => outcome
                .files
                .iter()
                .map(|file| {
                    let (glyph, text) = match file.action {
                        McpAction::Written => (Glyph::Write, "wrote the rift MCP server entry to "),
                        McpAction::Unchanged => {
                            (Glyph::Idle, "the rift MCP server entry is current in ")
                        }
                        McpAction::Removed => {
                            (Glyph::Clean, "removed the rift MCP server entry from ")
                        }
                        McpAction::Absent => {
                            (Glyph::Idle, "no rift MCP server entry to remove from ")
                        }
                    };
                    StatusLine::new(glyph)
                        .text(text)
                        .value(file.path.display().to_string())
                })
                .collect(),
        }
    }

    fn json(&self) -> Value {
        match self {
            Self::Skill(outcome) => serde_json::to_value(outcome),
            Self::Mcp(outcome) => serde_json::to_value(outcome),
        }
        .unwrap_or_default()
    }
}

/// Runs one `rift install` command against the current directory.
///
/// # Errors
///
/// Returns [`RiftError`] when the served tool surface no longer carries a tool
/// the skill names, `--path` names an unsupported configuration file, an
/// existing configuration cannot be merged into, or a file could not be
/// written or removed.
pub(super) fn run(command: InstallCommand) -> Result<InstallOutcome, RiftError> {
    match command {
        InstallCommand::Skill {
            agent,
            path,
            remove,
        } => install_skill(&agent, path, remove).map(InstallOutcome::Skill),
        InstallCommand::Mcp {
            agent,
            path,
            remove,
        } => install_mcp(&agent, path, remove).map(InstallOutcome::Mcp),
    }
}

/// Each distinct item of `items`, in first-seen order.
fn distinct<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = Vec::new();
    for item in items {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen
}

fn install_skill(
    agents: &[Agent],
    path: Option<PathBuf>,
    remove: bool,
) -> Result<SkillOutcome, RiftError> {
    let folders = match path {
        Some(path) => vec![path],
        None if agents.is_empty() => vec![PathBuf::from(DEFAULT_SKILLS_DIR)],
        None => agents
            .iter()
            .map(|agent| PathBuf::from(agent.locations().skills))
            .collect(),
    };
    let roots = distinct(folders.into_iter().map(|folder| folder.join(SKILL_NAME)));
    for root in &roots {
        if remove {
            remove_skill(root)?;
        } else {
            write_skill(root)?;
        }
    }
    let action = if remove {
        SkillAction::Removed
    } else {
        SkillAction::Written
    };
    Ok(SkillOutcome { action, roots })
}

fn install_mcp(
    agents: &[Agent],
    path: Option<PathBuf>,
    remove: bool,
) -> Result<McpOutcome, RiftError> {
    let targets = match path {
        Some(path) => {
            let format = McpFormat::of_path(&path)?;
            vec![(path, format)]
        }
        None if agents.is_empty() => {
            vec![(PathBuf::from(DEFAULT_MCP_FILE), McpFormat::McpServers)]
        }
        None => agents
            .iter()
            .map(|agent| {
                let locations = agent.locations();
                (PathBuf::from(locations.mcp), locations.format)
            })
            .collect(),
    };
    let plans = distinct(targets)
        .into_iter()
        .map(|(path, format)| plan_mcp(path, format, remove))
        .collect::<Result<Vec<_>, _>>()?;
    let mut files = Vec::with_capacity(plans.len());
    for plan in plans {
        if plan.changed {
            write_config(&plan.path, &plan.rendered)?;
        }
        let action = match (remove, plan.changed) {
            (false, true) => McpAction::Written,
            (false, false) => McpAction::Unchanged,
            (true, true) => McpAction::Removed,
            (true, false) => McpAction::Absent,
        };
        files.push(McpFile {
            path: plan.path,
            action,
        });
    }
    Ok(McpOutcome { files })
}

/// A configuration file read and merged in memory, not yet written.
struct McpPlan {
    path: PathBuf,
    rendered: String,
    changed: bool,
}

/// Reads `path`, treating an absent file as empty, and merges the entry in memory.
fn plan_mcp(path: PathBuf, format: McpFormat, remove: bool) -> Result<McpPlan, RiftError> {
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return errors::cli::install_mcp_unparsable()
                .path(path)
                .source(source)
                .fail();
        }
    };
    let (rendered, changed) = format.merge(&text, remove).map_err(|source| {
        errors::cli::install_mcp_unparsable()
            .path(path.clone())
            .source(source)
            .error()
    })?;
    Ok(McpPlan {
        path,
        rendered,
        changed,
    })
}

/// Writes `rendered` to `path`, creating the parent directory.
fn write_config(path: &Path, rendered: &str) -> Result<(), RiftError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|source| {
        errors::cli::install_write_failed()
            .path(parent)
            .source(source)
            .error()
    })?;
    write_atomic(path, rendered)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::{McpFormat, merge_toml};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn json_merge(format: McpFormat, text: &str, remove: bool) -> TestResult<(Value, bool)> {
        let (rendered, changed) = format.merge(text, remove)?;
        Ok((serde_json::from_str(&rendered)?, changed))
    }

    #[test]
    fn json_merge_creates_updates_and_keeps_other_keys_in_order() -> TestResult {
        let (created, changed) = json_merge(McpFormat::McpServers, "", false)?;
        assert!(changed);
        assert_eq!(
            created,
            json!({"mcpServers": {"rift": {"type": "stdio", "command": "rift", "args": ["mcp"]}}})
        );

        let existing = r#"{"z": 1, "mcpServers": {"docs": {"command": "docs"}, "rift": {"command": "old"}}, "a": 2}"#;
        let (rendered, changed) = McpFormat::McpServers.merge(existing, false)?;
        assert!(changed, "a stale rift entry is replaced");
        let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(&rendered)?
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, ["z", "mcpServers", "a"]);
        let (rerun, changed) = McpFormat::McpServers.merge(&rendered, false)?;
        assert!(!changed);
        assert_eq!(rerun, rendered);

        let (zed, _) = json_merge(McpFormat::ZedSettings, r#"{"theme": "One"}"#, false)?;
        assert_eq!(
            zed,
            json!({"theme": "One", "context_servers": {"rift": {"command": "rift", "args": ["mcp"], "env": {}}}})
        );
        Ok(())
    }

    #[test]
    fn json_merge_strips_only_the_rift_entry() -> TestResult {
        let existing =
            r#"{"mcpServers": {"docs": {"command": "docs"}, "rift": {"command": "rift"}}}"#;
        let (stripped, changed) = json_merge(McpFormat::McpServers, existing, true)?;
        assert!(changed);
        assert_eq!(
            stripped,
            json!({"mcpServers": {"docs": {"command": "docs"}}})
        );
        let (_, changed) = json_merge(McpFormat::McpServers, "{}", true)?;
        assert!(!changed);
        Ok(())
    }

    #[test]
    fn json_merge_refuses_unexpected_shapes() {
        assert!(McpFormat::McpServers.merge("[]", false).is_err());
        assert!(
            McpFormat::McpServers
                .merge(r#"{"mcpServers": []}"#, false)
                .is_err()
        );
        assert!(McpFormat::McpServers.merge("{not json", false).is_err());
    }

    #[test]
    fn toml_merge_keeps_comments_and_other_tables() -> TestResult {
        let existing = "# comment\nmodel = \"o3\"\n\n[mcp_servers.docs]\ncommand = \"docs\"\n";
        let (rendered, changed) = merge_toml(existing, false)?;
        assert!(changed);
        assert!(rendered.starts_with(existing), "{rendered}");
        assert!(
            rendered.ends_with("[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"),
            "{rendered}"
        );
        let (rerun, changed) = merge_toml(&rendered, false)?;
        assert!(!changed);
        assert_eq!(rerun, rendered);
        let (stripped, changed) = merge_toml(&rendered, true)?;
        assert!(changed);
        assert!(!stripped.contains("rift"), "{stripped}");
        assert!(stripped.contains("[mcp_servers.docs]"), "{stripped}");
        Ok(())
    }

    #[test]
    fn toml_merge_creates_the_table_and_replaces_a_stale_entry() -> TestResult {
        let (created, changed) = merge_toml("", false)?;
        assert!(changed);
        assert_eq!(
            created,
            "[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"
        );
        let (updated, changed) = merge_toml("[mcp_servers.rift]\ncommand = \"old\"\n", false)?;
        assert!(changed);
        assert_eq!(updated, created);
        assert!(merge_toml("mcp_servers = 1\n", false).is_err());
        Ok(())
    }

    #[test]
    fn path_extension_picks_the_format() {
        assert_eq!(
            McpFormat::of_path(Path::new("a/mcp.json")).ok(),
            Some(McpFormat::McpServers)
        );
        assert_eq!(
            McpFormat::of_path(Path::new("config.toml")).ok(),
            Some(McpFormat::CodexToml)
        );
        let refused = McpFormat::of_path(Path::new("mcp.yaml")).err();
        assert_eq!(
            refused.map(|error| error.slug()),
            Some(rift_error::errors::cli::install_mcp_path_unsupported::SLUG)
        );
    }
}
