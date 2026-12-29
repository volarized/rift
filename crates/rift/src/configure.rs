//! `rift configure skill` and `rift configure mcp` write the Rift skill and the
//! `rift` MCP server entry where each coding agent reads them, and for Claude Code
//! the `PreToolUse` hook that runs `rift mcp hook`.
//!
//! [`Agent`] carries every agent's project locations as data: its skills folder,
//! its MCP configuration file with that file's [`McpFormat`], and the settings
//! file of its hook. The merge of each entry is pure and planned for every target
//! before any file is written, so a refused document leaves no partial install.

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use clap::Subcommand;
use rift_error::{RiftError, errors};
use rift_mcp::skill::{SKILL_NAME, TOOLS_REFERENCE_FILE};
use serde_json::{Value, json};

use crate::skill::{remove_skill, write_atomic, write_skill};
use crate::style::{Glyph, OutputStyle, Report, StatusLine};

#[derive(Debug, Subcommand)]
pub(super) enum ConfigureCommand {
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
    /// Create or update the `rift` MCP server entry in each agent's configuration, `.mcp.json` by default; for `claude`, also the hook that runs `rift mcp hook`.
    Mcp {
        /// Agents whose MCP configuration receives the entry, comma-separated.
        #[arg(long, value_enum, value_delimiter = ',', conflicts_with = "path")]
        agent: Vec<Agent>,
        /// A `.json` (`mcpServers`), `opencode.json` (`mcp.servers`), `.toml` (`mcp_servers`), or `.yaml` (Omnigent server) file.
        #[arg(long, value_name = "FILE")]
        path: Option<PathBuf>,
        /// Delete the `rift` entry, and the `claude` hook, instead of writing them.
        #[arg(long)]
        remove: bool,
    },
}

/// A coding agent `rift configure` writes for. Variants carry no documentation
/// of their own: clap renders a value's doc comment as per-value help, which
/// turns the whole command's help into its long form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum Agent {
    Claude,
    Codex,
    Zed,
    Copilot,
    Omnigent,
    Opencode,
}

/// Where an agent reads the skill and its MCP servers in a project.
struct AgentLocations {
    /// The skills folder; the skill lands in its `rift` folder.
    skills: &'static str,
    /// The MCP configuration file.
    mcp: &'static str,
    /// The shape of `mcp`.
    format: McpFormat,
    /// The settings file that carries the agent's hook running `rift mcp hook`.
    hook: Option<&'static str>,
}

impl Agent {
    const fn locations(self) -> AgentLocations {
        match self {
            Self::Claude => AgentLocations {
                skills: ".claude/skills",
                mcp: DEFAULT_MCP_FILE,
                format: McpFormat::Json(JsonShape::McpServers),
                hook: Some(CLAUDE_SETTINGS_FILE),
            },
            Self::Codex => AgentLocations {
                skills: DEFAULT_SKILLS_DIR,
                mcp: ".codex/config.toml",
                format: McpFormat::CodexToml,
                hook: None,
            },
            Self::Zed => AgentLocations {
                skills: DEFAULT_SKILLS_DIR,
                mcp: ".zed/settings.json",
                format: McpFormat::Json(JsonShape::ZedSettings),
                hook: None,
            },
            Self::Copilot => AgentLocations {
                skills: ".github/skills",
                mcp: DEFAULT_MCP_FILE,
                format: McpFormat::Json(JsonShape::McpServers),
                hook: None,
            },
            Self::Omnigent => AgentLocations {
                skills: DEFAULT_SKILLS_DIR,
                mcp: OMNIGENT_SERVER_FILE,
                format: McpFormat::OmnigentYaml,
                hook: None,
            },
            Self::Opencode => AgentLocations {
                skills: ".opencode/skills",
                mcp: OPENCODE_CONFIG_FILE,
                format: McpFormat::Json(JsonShape::OpenCode),
                hook: None,
            },
        }
    }
}

/// Claude Code's project settings, which carry the hook that runs `rift mcp hook`.
const CLAUDE_SETTINGS_FILE: &str = ".claude/settings.json";
/// The Claude Code hook event that may change a call's arguments before it runs.
const HOOK_EVENT: &str = "PreToolUse";
/// The tool names the hook runs for: every tool of the `rift` server.
const HOOK_MATCHER: &str = "mcp__rift__.*";
/// The command the hook runs; it marks the Rift hook among the settings' other hooks.
const HOOK_COMMAND: &str = "rift mcp hook";

/// Omnigent's server file for the `rift` entry, below its agent folder.
const OMNIGENT_SERVER_FILE: &str = "tools/mcp/rift.yaml";
/// The project configuration file of the `opencode` agent.
const OPENCODE_CONFIG_FILE: &str = "opencode.json";
/// The stem `--path` reads as an `opencode` configuration, `opencode.json` or `opencode.jsonc`.
const OPENCODE_CONFIG_STEM: &str = "opencode";
/// The file that makes a folder an Omnigent agent folder.
const OMNIGENT_AGENT_CONFIG: &str = "config.yaml";

/// The skills folder `rift configure skill` writes without `--agent` or `--path`.
const DEFAULT_SKILLS_DIR: &str = ".agents/skills";
/// The MCP configuration `rift configure mcp` writes without `--agent` or `--path`.
const DEFAULT_MCP_FILE: &str = ".mcp.json";
/// Key of the installed server entry in every configuration shape.
const MCP_SERVER: &str = "rift";
/// The command the `rift` entry launches, in every shape.
const ENTRY_COMMAND: &str = "rift";
/// The arguments the `rift` entry passes, in every shape.
const ENTRY_ARGS: [&str; 1] = ["mcp"];

type MergeError = Box<dyn StdError + Send + Sync>;

/// Whether a command writes or removes what it manages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Write,
    Remove,
}

impl Change {
    const fn of(remove: bool) -> Self {
        if remove { Self::Remove } else { Self::Write }
    }
}

/// The JSON configurations: the key path that holds the servers, the `rift`
/// entry's extra members, and whether the file may carry comments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonShape {
    /// Servers under `mcpServers`: `.mcp.json` for Claude Code and Copilot.
    McpServers,
    /// Servers under `context_servers`: Zed's settings, which accept comments
    /// and trailing commas.
    ZedSettings,
    /// Servers under `mcp.servers`: `opencode.json` for the `opencode` agent, which accepts
    /// comments and trailing commas.
    OpenCode,
}

impl JsonShape {
    /// The keys from the document's top level down to the servers object.
    const fn container(self) -> &'static [&'static str] {
        match self {
            Self::McpServers => &["mcpServers"],
            Self::ZedSettings => &["context_servers"],
            Self::OpenCode => &["mcp", "servers"],
        }
    }

    /// The servers key as refusals name it.
    const fn container_name(self) -> &'static str {
        match self {
            Self::McpServers => "mcpServers",
            Self::ZedSettings => "context_servers",
            Self::OpenCode => "mcp.servers",
        }
    }

    /// The `rift` entry in this shape.
    fn entry(self) -> Value {
        match self {
            Self::McpServers => {
                json!({"type": "stdio", "command": ENTRY_COMMAND, "args": ENTRY_ARGS})
            }
            Self::ZedSettings => json!({"command": ENTRY_COMMAND, "args": ENTRY_ARGS, "env": {}}),
            Self::OpenCode => {
                let mut command = vec![ENTRY_COMMAND];
                command.extend(ENTRY_ARGS);
                json!({"type": "local", "command": command})
            }
        }
    }

    /// Parses `text`, reading the comments and trailing commas the Zed and
    /// `opencode` shapes accept.
    fn parse(self, text: &str) -> Result<Value, MergeError> {
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        Ok(match self {
            Self::McpServers => serde_json::from_str(text)?,
            Self::ZedSettings | Self::OpenCode => serde_json::from_str(&strip_jsonc(text)?)?,
        })
    }

    fn merge(self, text: &str, change: Change) -> Result<Merged, MergeError> {
        let mut config = self.parse(text)?;
        let Value::Object(root) = &mut config else {
            return Err(Box::new(McpShape::RootNotObject));
        };
        let action = match change {
            Change::Remove => remove_entry(root, self.container())
                .ok_or(McpShape::ServersNotTable(self.container_name()))?,
            Change::Write => {
                let servers = servers_for_write(root, self.container())
                    .ok_or(McpShape::ServersNotTable(self.container_name()))?;
                let entry = self.entry();
                let action = match servers.get(MCP_SERVER) {
                    None => McpAction::Created,
                    Some(existing) if *existing == entry => McpAction::Unchanged,
                    Some(_) => McpAction::Updated,
                };
                servers.insert(MCP_SERVER.to_owned(), entry);
                action
            }
        };
        let mut rendered = format!("{config:#}");
        rendered.push('\n');
        Ok(Merged { rendered, action })
    }
}

/// The servers object at `path` below `object`, creating each missing level.
/// `None` when a level exists and is not an object.
fn servers_for_write<'a>(
    object: &'a mut serde_json::Map<String, Value>,
    path: &[&str],
) -> Option<&'a mut serde_json::Map<String, Value>> {
    let Some((key, rest)) = path.split_first() else {
        return Some(object);
    };
    match object.entry((*key).to_owned()).or_insert_with(|| json!({})) {
        Value::Object(child) => servers_for_write(child, rest),
        _ => None,
    }
}

/// Removes the `rift` entry from the servers object at `path` below `object`,
/// then each level the removal left empty. `None` when a level exists and is
/// not an object.
fn remove_entry(object: &mut serde_json::Map<String, Value>, path: &[&str]) -> Option<McpAction> {
    let Some((key, rest)) = path.split_first() else {
        return Some(if object.remove(MCP_SERVER).is_some() {
            McpAction::Removed
        } else {
            McpAction::Absent
        });
    };
    let action = match object.get_mut(*key) {
        None => return Some(McpAction::Absent),
        Some(Value::Object(child)) => {
            let action = remove_entry(child, rest)?;
            if action == McpAction::Removed && child.is_empty() {
                object.remove(*key);
            }
            action
        }
        Some(_) => return None,
    };
    Some(action)
}

/// `text` without `//` and `/* */` comments and without trailing commas before
/// `}` or `]`, outside strings: the JSON Zed reads, as strict JSON.
///
/// # Errors
///
/// Returns [`McpShape::UnclosedComment`] when a `/*` comment never closes.
fn strip_jsonc(text: &str) -> Result<String, McpShape> {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(character) = chars.next() {
        if in_string {
            stripped.push(character);
            match character {
                '\\' => stripped.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (character, chars.peek()) {
            ('"', _) => {
                in_string = true;
                stripped.push(character);
            }
            ('/', Some('/')) => {
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        stripped.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = '\0';
                let mut closed = false;
                for skipped in chars.by_ref() {
                    if previous == '*' && skipped == '/' {
                        closed = true;
                        break;
                    }
                    previous = skipped;
                }
                if !closed {
                    return Err(McpShape::UnclosedComment);
                }
                stripped.push(' ');
            }
            _ => stripped.push(character),
        }
    }
    Ok(drop_trailing_commas(&stripped))
}

/// `text` without a comma whose next non-whitespace character, outside
/// strings, closes an object or array.
fn drop_trailing_commas(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut kept = String::with_capacity(text.len());
    let mut in_string = false;
    let mut index = 0;
    while let Some(&character) = characters.get(index) {
        index += 1;
        if in_string {
            kept.push(character);
            match character {
                '\\' => kept.extend(characters.get(index).copied().inspect(|_| index += 1)),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        if character == ',' {
            let next = characters[index..]
                .iter()
                .find(|next| !next.is_whitespace());
            if matches!(next, Some('}' | ']')) {
                continue;
            }
        }
        if character == '"' {
            in_string = true;
        }
        kept.push(character);
    }
    kept
}

/// The shape of an MCP configuration file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpFormat {
    /// A JSON configuration.
    Json(JsonShape),
    /// TOML with servers under `[mcp_servers]`: Codex's `config.toml`.
    CodexToml,
    /// One YAML file per server, `tools/mcp/<name>.yaml` in an Omnigent agent
    /// folder: the whole file is the `rift` entry, and removing it deletes the file.
    OmnigentYaml,
    /// Claude Code's `settings.json`, whose `hooks.PreToolUse` list carries the hook
    /// that runs `rift mcp hook`.
    ClaudeHook,
}

impl McpFormat {
    /// The format `--path` names by its extension.
    fn of_path(path: &Path) -> Result<Self, RiftError> {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json" | "jsonc")
                if path
                    .file_stem()
                    .is_some_and(|stem| stem == OPENCODE_CONFIG_STEM) =>
            {
                Ok(Self::Json(JsonShape::OpenCode))
            }
            Some("json") => Ok(Self::Json(JsonShape::McpServers)),
            Some("toml") => Ok(Self::CodexToml),
            Some("yaml") => Ok(Self::OmnigentYaml),
            _ => errors::cli::configure_mcp_path_unsupported()
                .path(path)
                .fail(),
        }
    }

    /// Creates, updates, or strips the `rift` entry in `text`, keeping every
    /// other key, server, and their order.
    fn merge(self, text: &str, change: Change) -> Result<Merged, MergeError> {
        match self {
            Self::Json(shape) => shape.merge(text, change),
            Self::CodexToml => merge_toml(text, change),
            Self::OmnigentYaml => merge_omnigent(text, change),
            Self::ClaudeHook => merge_claude_hook(text, change),
        }
    }

    /// What the file carries for Rift.
    const fn entry(self) -> McpEntry {
        match self {
            Self::ClaudeHook => McpEntry::Hook,
            Self::Json(_) | Self::CodexToml | Self::OmnigentYaml => McpEntry::Server,
        }
    }

    /// Whether the file holds the `rift` entry alone, so removing the entry
    /// deletes the file.
    const fn is_entry_file(self) -> bool {
        matches!(self, Self::OmnigentYaml)
    }
}

/// The `rift` entry as an Omnigent `tools/mcp/rift.yaml` server file.
const OMNIGENT_ENTRY: &str = "name: rift\ntransport: stdio\ncommand: rift\nargs:\n  - mcp\n";

/// Writes or deletes Omnigent's `rift` server file. The file is the entry, so
/// a stale `rift` entry is replaced whole; a file that does not name the `rift`
/// server is refused.
fn merge_omnigent(text: &str, change: Change) -> Result<Merged, MergeError> {
    if !text.is_empty() && omnigent_server_name(text) != Some(MCP_SERVER) {
        return Err(McpShape::NotRiftServer.into());
    }
    let action = match change {
        Change::Write if text == OMNIGENT_ENTRY => McpAction::Unchanged,
        Change::Write if text.is_empty() => McpAction::Created,
        Change::Write => McpAction::Updated,
        Change::Remove if text.is_empty() => McpAction::Absent,
        Change::Remove => McpAction::Removed,
    };
    let rendered = match change {
        Change::Write => OMNIGENT_ENTRY.to_owned(),
        Change::Remove => String::new(),
    };
    Ok(Merged { rendered, action })
}

/// The top-level `name` of an Omnigent server file in block style, with its
/// quotes and trailing comment stripped. `None` unless exactly one unindented
/// `name:` key exists, so a flow mapping or another document shape is refused.
fn omnigent_server_name(text: &str) -> Option<&str> {
    let mut names = text.lines().filter_map(|line| line.strip_prefix("name:"));
    let value = names.next()?;
    // Omnigent keeps the last of repeated keys; a second `name:` is refused
    // rather than read differently.
    if names.next().is_some() || !value.is_empty() && !value.starts_with([' ', '\t']) {
        return None;
    }
    let value = value.split(" #").next().unwrap_or(value).trim();
    let unquoted = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        });
    Some(unquoted.unwrap_or(value))
}

/// The Rift hook group of Claude Code's `hooks.PreToolUse` list.
fn hook_group() -> Value {
    json!({"matcher": HOOK_MATCHER, "hooks": [{"type": "command", "command": HOOK_COMMAND}]})
}

/// Whether `hook`, one item of a group's `hooks` list, runs `rift mcp hook`.
fn is_rift_hook(hook: &Value) -> bool {
    hook.get("command").and_then(Value::as_str) == Some(HOOK_COMMAND)
}

/// Whether `group` carries a hook that runs `rift mcp hook`.
fn holds_rift_hook(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| hooks.iter().any(is_rift_hook))
}

/// Removes every hook that runs `rift mcp hook` from `groups`, and each group the removal
/// left without hooks; every other hook and group stays. Whether any hook was removed.
fn strip_rift_hooks(groups: &mut Vec<Value>) -> bool {
    let mut removed = false;
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|hook| !is_rift_hook(hook));
        if hooks.len() == before {
            return true;
        }
        removed = true;
        !hooks.is_empty()
    });
    removed
}

/// Writes or strips the Rift hook in Claude Code's `settings.json`, keeping every other
/// key, hook, and their order. The hook is current when exactly one group carries it and
/// that group is the Rift group alone; otherwise each Rift hook is removed and the Rift
/// group is appended.
fn merge_claude_hook(text: &str, change: Change) -> Result<Merged, MergeError> {
    let mut config = JsonShape::McpServers.parse(text)?;
    let Value::Object(root) = &mut config else {
        return Err(Box::new(McpShape::RootNotObject));
    };
    let action = match change {
        Change::Write => {
            let hooks =
                servers_for_write(root, &["hooks"]).ok_or(McpShape::ServersNotTable("hooks"))?;
            let groups = hooks
                .entry(HOOK_EVENT)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or(McpShape::NotList("hooks.PreToolUse"))?;
            let holding: Vec<&Value> = groups
                .iter()
                .filter(|group| holds_rift_hook(group))
                .collect();
            if holding == [&hook_group()] {
                McpAction::Unchanged
            } else {
                let removed = strip_rift_hooks(groups);
                groups.push(hook_group());
                if removed {
                    McpAction::Updated
                } else {
                    McpAction::Created
                }
            }
        }
        Change::Remove => match root.get_mut("hooks") {
            None => McpAction::Absent,
            Some(Value::Object(hooks)) => match hooks.get_mut(HOOK_EVENT) {
                None => McpAction::Absent,
                Some(Value::Array(groups)) => {
                    if strip_rift_hooks(groups) {
                        if groups.is_empty() {
                            hooks.remove(HOOK_EVENT);
                        }
                        if hooks.is_empty() {
                            root.remove("hooks");
                        }
                        McpAction::Removed
                    } else {
                        McpAction::Absent
                    }
                }
                Some(_) => return Err(Box::new(McpShape::NotList("hooks.PreToolUse"))),
            },
            Some(_) => return Err(Box::new(McpShape::ServersNotTable("hooks"))),
        },
    };
    let mut rendered = format!("{config:#}");
    rendered.push('\n');
    Ok(Merged { rendered, action })
}

/// The merged text of a configuration file and what the merge did.
#[derive(Debug)]
struct Merged {
    rendered: String,
    action: McpAction,
}

/// Key of the servers table in Codex's `config.toml`.
const CODEX_CONTAINER: &str = "mcp_servers";

/// The `rift` entry as a Codex TOML table.
fn toml_entry() -> toml_edit::Table {
    let mut entry = toml_edit::Table::new();
    entry.insert("command", toml_edit::value(ENTRY_COMMAND));
    entry.insert(
        "args",
        toml_edit::value(toml_edit::Array::from_iter(ENTRY_ARGS)),
    );
    entry
}

/// Whether a TOML `rift` entry carries exactly the entry's command and arguments.
fn toml_entry_is_current(entry: &toml_edit::Item) -> bool {
    entry.as_table_like().is_some_and(|entry| {
        entry.len() == 2
            && entry.get("command").and_then(toml_edit::Item::as_str) == Some(ENTRY_COMMAND)
            && entry
                .get("args")
                .and_then(toml_edit::Item::as_array)
                .is_some_and(|args| {
                    args.iter()
                        .map(toml_edit::Value::as_str)
                        .eq(ENTRY_ARGS.map(Some))
                })
    })
}

/// Creates, updates, or strips `[mcp_servers.rift]` in a Codex `config.toml`,
/// keeping the document's other tables, comments, and formatting.
fn merge_toml(text: &str, change: Change) -> Result<Merged, MergeError> {
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| crate::config::toml_invalid(&error))?;
    let action = match change {
        Change::Remove => match document.get_mut(CODEX_CONTAINER) {
            None => McpAction::Absent,
            Some(item) => {
                let servers = item
                    .as_table_like_mut()
                    .ok_or(McpShape::ServersNotTable(CODEX_CONTAINER))?;
                if servers.remove(MCP_SERVER).is_none() {
                    McpAction::Absent
                } else {
                    if servers.is_empty() {
                        document.remove(CODEX_CONTAINER);
                    }
                    McpAction::Removed
                }
            }
        },
        Change::Write => {
            let servers = document
                .entry(CODEX_CONTAINER)
                .or_insert_with(|| {
                    let mut table = toml_edit::Table::new();
                    table.set_implicit(true);
                    toml_edit::Item::Table(table)
                })
                .as_table_like_mut()
                .ok_or(McpShape::ServersNotTable(CODEX_CONTAINER))?;
            match servers.get(MCP_SERVER) {
                Some(existing) if toml_entry_is_current(existing) => McpAction::Unchanged,
                existing => {
                    let action = if existing.is_some() {
                        McpAction::Updated
                    } else {
                        McpAction::Created
                    };
                    servers.insert(MCP_SERVER, toml_edit::Item::Table(toml_entry()));
                    action
                }
            }
        }
    };
    Ok(Merged {
        rendered: document.to_string(),
        action,
    })
}

/// Why an existing configuration could not carry the server entry.
#[derive(Debug, PartialEq, Eq)]
enum McpShape {
    /// The JSON document's top level is not an object.
    RootNotObject,
    /// The servers key exists and is not an object or table.
    ServersNotTable(&'static str),
    /// A key that holds a list exists and is not an array.
    NotList(&'static str),
    /// A `/*` comment never closes.
    UnclosedComment,
    /// An Omnigent server file without exactly one top-level `name: rift`.
    NotRiftServer,
}

impl fmt::Display for McpShape {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotObject => {
                formatter.write_str("the document's top level is not a JSON object")
            }
            Self::ServersNotTable(key) => write!(formatter, "the `{key}` key is not an object"),
            Self::NotList(key) => write!(formatter, "the `{key}` key is not an array"),
            Self::UnclosedComment => formatter.write_str("a `/*` comment never closes"),
            Self::NotRiftServer => {
                formatter.write_str("the file does not carry exactly one top-level `name: rift`")
            }
        }
    }
}

impl StdError for McpShape {}

/// What `rift configure skill` did to its skills folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SkillAction {
    /// The skill was generated and written.
    Written,
    /// The `rift` folder was removed.
    Removed,
}

/// `rift configure skill --json`: each `rift` skill folder written or removed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SkillOutcome {
    action: SkillAction,
    /// Each `rift` folder, as [`shown`] renders it.
    roots: Vec<String>,
}

/// What `rift configure mcp` did to one configuration file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum McpAction {
    /// The file carried no `rift` entry; the entry was added.
    Created,
    /// A different `rift` entry was replaced.
    Updated,
    /// The `rift` entry was already current.
    Unchanged,
    /// The `rift` entry was removed.
    Removed,
    /// The file carried no `rift` entry to remove.
    Absent,
}

impl McpAction {
    /// Whether the file's text changes.
    const fn changes_file(self) -> bool {
        matches!(self, Self::Created | Self::Updated | Self::Removed)
    }
}

/// What a configuration file `rift configure mcp` handled carries for Rift.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum McpEntry {
    /// The `rift` MCP server entry.
    Server,
    /// The Claude Code hook that runs `rift mcp hook`.
    Hook,
}

/// One configuration file `rift configure mcp` handled.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct McpFile {
    /// The configuration file as named, as [`shown`] renders it.
    path: String,
    entry: McpEntry,
    action: McpAction,
}

/// `rift configure mcp --json`: each configuration file and what happened to its `rift` entry or hook.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct McpOutcome {
    files: Vec<McpFile>,
}

/// What a completed `rift configure` command produces.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfigureOutcome {
    Skill(SkillOutcome),
    Mcp(McpOutcome),
}

impl Report for ConfigureOutcome {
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
                    .map(|root| StatusLine::new(glyph).text(text).value(root.clone()))
                    .collect()
            }
            Self::Mcp(outcome) => outcome
                .files
                .iter()
                .map(|file| {
                    let (glyph, text) = match (file.entry, file.action) {
                        (McpEntry::Hook, McpAction::Created) => {
                            (Glyph::Write, "wrote the rift hook to ")
                        }
                        (McpEntry::Hook, McpAction::Updated) => {
                            (Glyph::Write, "updated the rift hook in ")
                        }
                        (McpEntry::Hook, McpAction::Unchanged) => {
                            (Glyph::Idle, "the rift hook is current in ")
                        }
                        (McpEntry::Hook, McpAction::Removed) => {
                            (Glyph::Clean, "removed the rift hook from ")
                        }
                        (McpEntry::Hook, McpAction::Absent) => {
                            (Glyph::Idle, "no rift hook to remove from ")
                        }
                        (McpEntry::Server, action) => match action {
                            McpAction::Created => {
                                (Glyph::Write, "wrote the rift MCP server entry to ")
                            }
                            McpAction::Updated => {
                                (Glyph::Write, "updated the rift MCP server entry in ")
                            }
                            McpAction::Unchanged => {
                                (Glyph::Idle, "the rift MCP server entry is current in ")
                            }
                            McpAction::Removed => {
                                (Glyph::Clean, "removed the rift MCP server entry from ")
                            }
                            McpAction::Absent => {
                                (Glyph::Idle, "no rift MCP server entry to remove from ")
                            }
                        },
                    };
                    StatusLine::new(glyph).text(text).value(file.path.clone())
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

/// Runs one `rift configure` command against the current directory.
///
/// # Errors
///
/// Returns [`RiftError`] when the served tool surface no longer carries a tool
/// the skill names, `--path` names an unsupported configuration file, an
/// existing configuration cannot be merged into, or a file could not be
/// written or removed.
pub(super) fn run(command: ConfigureCommand) -> Result<ConfigureOutcome, RiftError> {
    match command {
        ConfigureCommand::Skill {
            agent,
            path,
            remove,
        } => configure_skill(&agent, path, Change::of(remove)).map(ConfigureOutcome::Skill),
        ConfigureCommand::Mcp {
            agent,
            path,
            remove,
        } => configure_mcp(&agent, path, Change::of(remove)).map(ConfigureOutcome::Mcp),
    }
}

/// `path` with its components joined by `/` on every OS, so a folder literal
/// joined with [`Path::join`] prints one separator on Windows too.
fn shown(path: &Path) -> String {
    let mut rendered = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => rendered.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => rendered.push('/'),
            Component::CurDir | Component::ParentDir | Component::Normal(_) => {
                if !rendered.is_empty() && !rendered.ends_with('/') {
                    rendered.push('/');
                }
                rendered.push_str(&component.as_os_str().to_string_lossy());
            }
        }
    }
    rendered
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

/// The folder a target must resolve inside: the canonical current directory
/// for `--agent` and default targets, the canonical parent of an explicit `--path`.
fn allowed_root(explicit: Option<&Path>) -> Result<PathBuf, RiftError> {
    let base = explicit.map_or(Path::new("."), parent_or_current);
    resolve(base).map_err(|source| {
        errors::cli::configure_write_failed()
            .path(base)
            .source(source)
            .error()
    })
}

/// `path`'s parent, or `.` for a bare file name.
fn parent_or_current(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// `path` with every symlink resolved: the nearest existing ancestor is
/// canonicalized and the missing components are appended to it.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    let mut base = path.to_path_buf();
    let mut missing = Vec::new();
    while fs::symlink_metadata(&base).is_err() {
        let Some(name) = base.file_name() else { break };
        missing.push(name.to_owned());
        base = parent_or_current(&base).to_path_buf();
    }
    let mut resolved = fs::canonicalize(&base)?;
    resolved.extend(missing.iter().rev());
    Ok(resolved)
}

/// `path` resolved through its symlinks, refused unless it lies inside `allowed`:
/// a link a repository carries cannot redirect a write to a file outside it.
fn confined(path: &Path, allowed: &Path) -> Result<PathBuf, RiftError> {
    let resolved = resolve(path).map_err(|source| {
        errors::cli::configure_write_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    if resolved.starts_with(allowed) {
        Ok(resolved)
    } else {
        errors::cli::configure_link_outside()
            .link(path)
            .target(resolved)
            .fail()
    }
}

fn configure_skill(
    agents: &[Agent],
    path: Option<PathBuf>,
    change: Change,
) -> Result<SkillOutcome, RiftError> {
    let allowed = allowed_root(path.as_deref())?;
    let folders = match path {
        Some(path) => vec![path],
        None if agents.is_empty() => vec![PathBuf::from(DEFAULT_SKILLS_DIR)],
        None => agents
            .iter()
            .map(|agent| PathBuf::from(agent.locations().skills))
            .collect(),
    };
    let folders = distinct(folders);
    let resolved = folders
        .iter()
        .map(|folder| match change {
            Change::Write => {
                let root = confined(&folder.join(SKILL_NAME), &allowed)?;
                // Every path the writer touches resolves inside, so a link below
                // the `rift` folder cannot carry a file out either.
                let references = root.join("references");
                for written in [
                    root.join("SKILL.md"),
                    references.join(TOOLS_REFERENCE_FILE),
                    references,
                ] {
                    confined(&written, &allowed)?;
                }
                Ok(root)
            }
            // Removing a `rift` link removes the link itself, wherever it points.
            Change::Remove => Ok(confined(folder, &allowed)?.join(SKILL_NAME)),
        })
        .collect::<Result<Vec<_>, RiftError>>()?;
    for root in &resolved {
        match change {
            Change::Write => write_skill(root)?,
            Change::Remove => remove_skill(root)?,
        }
    }
    let action = match change {
        Change::Write => SkillAction::Written,
        Change::Remove => SkillAction::Removed,
    };
    let roots = folders
        .into_iter()
        .map(|folder| shown(&folder.join(SKILL_NAME)))
        .collect();
    Ok(SkillOutcome { action, roots })
}

fn configure_mcp(
    agents: &[Agent],
    path: Option<PathBuf>,
    change: Change,
) -> Result<McpOutcome, RiftError> {
    let allowed = allowed_root(path.as_deref())?;
    let targets = match path {
        Some(path) => {
            let format = McpFormat::of_path(&path)?;
            vec![(path, format)]
        }
        None if agents.is_empty() => vec![(
            PathBuf::from(DEFAULT_MCP_FILE),
            McpFormat::Json(JsonShape::McpServers),
        )],
        None => agents
            .iter()
            .flat_map(|agent| {
                let locations = agent.locations();
                let hook = locations
                    .hook
                    .map(|settings| (PathBuf::from(settings), McpFormat::ClaudeHook));
                [Some((PathBuf::from(locations.mcp), locations.format)), hook]
                    .into_iter()
                    .flatten()
            })
            .collect(),
    };
    // Omnigent reads `tools/mcp` only in an agent folder; elsewhere the file
    // would be written and never read.
    let agent_config = Path::new(OMNIGENT_AGENT_CONFIG);
    if change == Change::Write && agents.contains(&Agent::Omnigent) && !agent_config.is_file() {
        return errors::cli::configure_mcp_agent_folder_missing()
            .config(agent_config)
            .fail();
    }
    let plans = distinct(targets)
        .into_iter()
        .map(|(path, format)| plan_mcp(path, format, change, &allowed))
        .collect::<Result<Vec<_>, _>>()?;
    let mut files = Vec::with_capacity(plans.len());
    for plan in plans {
        match plan.merged.action {
            // The path as named: removing a linked server file removes the link.
            McpAction::Removed if plan.format.is_entry_file() => remove_config(&plan.path)?,
            action if action.changes_file() => write_config(&plan.target, &plan.merged.rendered)?,
            _ => {}
        }
        files.push(McpFile {
            path: shown(&plan.path),
            entry: plan.format.entry(),
            action: plan.merged.action,
        });
    }
    Ok(McpOutcome { files })
}

/// A configuration file read and merged in memory, not yet written.
struct McpPlan {
    /// The path as named.
    path: PathBuf,
    /// The path with its symlinks resolved, inside the allowed folder.
    target: PathBuf,
    format: McpFormat,
    merged: Merged,
}

/// Resolves `path` inside `allowed`, reads it, treating an absent file as
/// empty, and merges the entry in memory.
fn plan_mcp(
    path: PathBuf,
    format: McpFormat,
    change: Change,
    allowed: &Path,
) -> Result<McpPlan, RiftError> {
    let target = confined(&path, allowed)?;
    let text = match fs::read_to_string(&target) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return errors::cli::configure_mcp_unparsable()
                .path(path)
                .source(source)
                .fail();
        }
    };
    let merged = format.merge(&text, change).map_err(|source| {
        errors::cli::configure_mcp_unparsable()
            .path(path.clone())
            .source(source)
            .error()
    })?;
    Ok(McpPlan {
        path,
        target,
        format,
        merged,
    })
}

/// Writes `rendered` to the resolved `target`, creating the parent directory.
fn write_config(target: &Path, rendered: &str) -> Result<(), RiftError> {
    let parent = parent_or_current(target);
    fs::create_dir_all(parent).map_err(|source| {
        errors::cli::configure_write_failed()
            .path(parent)
            .source(source)
            .error()
    })?;
    write_atomic(target, rendered)
}

/// Deletes `path` as named, a file or link that holds the `rift` entry alone.
fn remove_config(path: &Path) -> Result<(), RiftError> {
    fs::remove_file(path).map_err(|source| {
        errors::cli::configure_write_failed()
            .path(path)
            .source(source)
            .error()
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::{
        Change, JsonShape, McpAction, McpFormat, OMNIGENT_ENTRY, merge_toml, shown, strip_jsonc,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const MCP_SERVERS: McpFormat = McpFormat::Json(JsonShape::McpServers);
    const ZED: McpFormat = McpFormat::Json(JsonShape::ZedSettings);
    const OPENCODE: McpFormat = McpFormat::Json(JsonShape::OpenCode);

    fn json_merge(format: McpFormat, text: &str, change: Change) -> TestResult<(Value, McpAction)> {
        let merged = format.merge(text, change)?;
        Ok((serde_json::from_str(&merged.rendered)?, merged.action))
    }

    #[test]
    fn json_merge_creates_updates_and_keeps_other_keys_in_order() -> TestResult {
        let (created, action) = json_merge(MCP_SERVERS, "", Change::Write)?;
        assert_eq!(action, McpAction::Created);
        assert_eq!(
            created,
            json!({"mcpServers": {"rift": {"type": "stdio", "command": "rift", "args": ["mcp"]}}})
        );

        let existing = r#"{"z": 1, "mcpServers": {"docs": {"command": "docs"}, "rift": {"command": "old"}}, "a": 2}"#;
        let merged = MCP_SERVERS.merge(existing, Change::Write)?;
        assert_eq!(
            merged.action,
            McpAction::Updated,
            "a stale rift entry is replaced"
        );
        let keys: Vec<String> =
            serde_json::from_str::<serde_json::Map<String, Value>>(&merged.rendered)?
                .keys()
                .cloned()
                .collect();
        assert_eq!(keys, ["z", "mcpServers", "a"]);
        let rerun = MCP_SERVERS.merge(&merged.rendered, Change::Write)?;
        assert_eq!(rerun.action, McpAction::Unchanged);
        assert_eq!(rerun.rendered, merged.rendered);

        let (zed, _) = json_merge(ZED, r#"{"theme": "One"}"#, Change::Write)?;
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
        let (stripped, action) = json_merge(MCP_SERVERS, existing, Change::Remove)?;
        assert_eq!(action, McpAction::Removed);
        assert_eq!(
            stripped,
            json!({"mcpServers": {"docs": {"command": "docs"}}})
        );
        let (_, action) = json_merge(MCP_SERVERS, "{}", Change::Remove)?;
        assert_eq!(action, McpAction::Absent);
        Ok(())
    }

    #[test]
    fn json_merge_refuses_unexpected_shapes() {
        assert!(MCP_SERVERS.merge("[]", Change::Write).is_err());
        assert!(
            MCP_SERVERS
                .merge(r#"{"mcpServers": []}"#, Change::Write)
                .is_err()
        );
        assert!(MCP_SERVERS.merge("{not json", Change::Write).is_err());
        assert!(
            MCP_SERVERS.merge("// comment\n{}", Change::Write).is_err(),
            ".mcp.json stays strict JSON"
        );
    }

    /// Zed's initial project settings template, which `zed: open project
    /// settings` writes into `.zed/settings.json`.
    const ZED_INITIAL_LOCAL_SETTINGS: &str = "// Folder-specific settings\n//\n// For a full list of overridable settings, and general information on folder-specific settings,\n// see the documentation: https://zed.dev/docs/configuring-zed#settings-files\n{}\n";

    #[test]
    fn zed_settings_read_comments_and_trailing_commas() -> TestResult {
        let (template, action) = json_merge(ZED, ZED_INITIAL_LOCAL_SETTINGS, Change::Write)?;
        assert_eq!(action, McpAction::Created);
        assert_eq!(
            template,
            json!({"context_servers": {"rift": {"command": "rift", "args": ["mcp"], "env": {}}}})
        );
        let commented = "{\n  /* theme */ \"theme\": \"One // Dark\", // trailing\n  \"tab_size\": 2,\n  \"list\": [1, 2,],\n}\n";
        let (merged, _) = json_merge(ZED, commented, Change::Write)?;
        assert_eq!(merged["theme"], "One // Dark");
        assert_eq!(merged["list"], json!([1, 2]));
        Ok(())
    }

    #[test]
    fn opencode_merge_writes_below_mcp_servers_and_keeps_other_keys() -> TestResult {
        let entry = json!({"type": "local", "command": ["rift", "mcp"]});
        let (created, action) = json_merge(OPENCODE, "", Change::Write)?;
        assert_eq!(action, McpAction::Created);
        assert_eq!(created, json!({"mcp": {"servers": {"rift": entry}}}));

        let existing = "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  // model\n  \"model\": \"m\",\n  \"mcp\": {\"timeout\": {\"catalog\": 1}, \"servers\": {\"docs\": {\"type\": \"local\", \"command\": [\"docs\"]}, \"rift\": {\"type\": \"local\", \"command\": [\"old\"]},},},\n}\n";
        let merged = OPENCODE.merge(existing, Change::Write)?;
        assert_eq!(merged.action, McpAction::Updated);
        let document: Value = serde_json::from_str(&merged.rendered)?;
        assert_eq!(document["mcp"]["servers"]["rift"], entry);
        assert_eq!(document["mcp"]["timeout"], json!({"catalog": 1}));
        let keys: Vec<&String> = document
            .as_object()
            .map(|root| root.keys().collect())
            .unwrap_or_default();
        assert_eq!(keys, ["$schema", "model", "mcp"]);
        let rerun = OPENCODE.merge(&merged.rendered, Change::Write)?;
        assert_eq!(rerun.action, McpAction::Unchanged);

        let (stripped, action) = json_merge(OPENCODE, &merged.rendered, Change::Remove)?;
        assert_eq!(action, McpAction::Removed);
        assert_eq!(
            stripped["mcp"],
            json!({"timeout": {"catalog": 1}, "servers": {"docs": {"type": "local", "command": ["docs"]}}})
        );
        let (emptied, _) = json_merge(
            OPENCODE,
            r#"{"model": "m", "mcp": {"servers": {"rift": {}}}}"#,
            Change::Remove,
        )?;
        assert_eq!(
            emptied,
            json!({"model": "m"}),
            "levels the removal empties go too"
        );
        let (_, action) = json_merge(OPENCODE, r#"{"mcp": {}}"#, Change::Remove)?;
        assert_eq!(action, McpAction::Absent);
        Ok(())
    }

    #[test]
    fn opencode_merge_refuses_a_servers_key_that_is_not_an_object() {
        for document in [r#"{"mcp": []}"#, r#"{"mcp": {"servers": 1}}"#] {
            for change in [Change::Write, Change::Remove] {
                let refused = OPENCODE.merge(document, change).err();
                assert_eq!(
                    refused.map(|error| error.to_string()),
                    Some("the `mcp.servers` key is not an object".to_owned()),
                    "{document}"
                );
            }
        }
        assert!(OPENCODE.merge("{\"mcp\": /* open", Change::Write).is_err());
    }

    #[test]
    fn strip_jsonc_keeps_strings_with_comment_markers_and_escapes() -> TestResult {
        assert_eq!(
            strip_jsonc(r#"{"a": "x // y /* z */ \"q\",}", } // end"#)?,
            r#"{"a": "x // y /* z */ \"q\",}" } "#
        );
        assert_eq!(strip_jsonc("[1, /* c */ 2 , ]")?, "[1,   2  ]");
        Ok(())
    }

    #[test]
    fn strip_jsonc_refuses_an_unclosed_block_comment() {
        assert_eq!(
            strip_jsonc("{\"a\": 1 /* open"),
            Err(super::McpShape::UnclosedComment)
        );
        assert!(ZED.merge("{} /* open", Change::Write).is_err());
    }

    #[test]
    fn toml_merge_shows_the_line_of_a_syntax_error() {
        let refused = merge_toml("model = \"o3\"\n[mcp_servers", Change::Write)
            .expect_err("the table header has no end")
            .to_string();
        let mut lines = refused.lines();
        assert!(
            lines
                .next()
                .is_some_and(|line| line.starts_with("TOML syntax is invalid: ")),
            "{refused}"
        );
        assert!(
            lines.clone().any(|line| line == "  2 | [mcp_servers"),
            "{refused}"
        );
        assert!(lines.all(|line| line.starts_with("  ")), "{refused}");
    }

    #[test]
    fn toml_merge_keeps_comments_and_other_tables() -> TestResult {
        let existing = "# comment\nmodel = \"o3\"\n\n[mcp_servers.docs]\ncommand = \"docs\"\n";
        let merged = merge_toml(existing, Change::Write)?;
        assert_eq!(merged.action, McpAction::Created);
        assert!(merged.rendered.starts_with(existing), "{}", merged.rendered);
        assert!(
            merged
                .rendered
                .ends_with("[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"),
            "{}",
            merged.rendered
        );
        let rerun = merge_toml(&merged.rendered, Change::Write)?;
        assert_eq!(rerun.action, McpAction::Unchanged);
        assert_eq!(rerun.rendered, merged.rendered);
        let stripped = merge_toml(&merged.rendered, Change::Remove)?;
        assert_eq!(stripped.action, McpAction::Removed);
        assert!(!stripped.rendered.contains("rift"), "{}", stripped.rendered);
        assert!(
            stripped.rendered.contains("[mcp_servers.docs]"),
            "{}",
            stripped.rendered
        );
        Ok(())
    }

    #[test]
    fn toml_merge_creates_the_table_and_replaces_a_stale_entry() -> TestResult {
        let created = merge_toml("", Change::Write)?;
        assert_eq!(created.action, McpAction::Created);
        assert_eq!(
            created.rendered,
            "[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"
        );
        let updated = merge_toml("[mcp_servers.rift]\ncommand = \"old\"\n", Change::Write)?;
        assert_eq!(updated.action, McpAction::Updated);
        assert_eq!(updated.rendered, created.rendered);
        assert!(merge_toml("mcp_servers = 1\n", Change::Write).is_err());
        Ok(())
    }

    #[test]
    fn shown_joins_components_with_one_separator() {
        let joined = Path::new(".claude/skills").join("rift");
        assert_eq!(shown(&joined), ".claude/skills/rift");
        assert_eq!(shown(Path::new(".mcp.json")), ".mcp.json");
        assert_eq!(
            shown(&Path::new("../conf").join("servers.json")),
            "../conf/servers.json"
        );
        #[cfg(unix)]
        assert_eq!(
            shown(&Path::new("/home/u").join(".claude")),
            "/home/u/.claude"
        );
        #[cfg(windows)]
        assert_eq!(
            shown(&Path::new(r"C:\Users\u").join(".claude")),
            "C:/Users/u/.claude"
        );
    }

    #[test]
    fn omnigent_merge_owns_the_whole_server_file() -> TestResult {
        let format = McpFormat::OmnigentYaml;
        let created = format.merge("", Change::Write)?;
        assert_eq!(created.action, McpAction::Created);
        assert_eq!(created.rendered, OMNIGENT_ENTRY);
        assert_eq!(
            format.merge(OMNIGENT_ENTRY, Change::Write)?.action,
            McpAction::Unchanged
        );
        let stale = format.merge("name: rift\ntransport: http\n", Change::Write)?;
        assert_eq!(stale.action, McpAction::Updated);
        assert_eq!(stale.rendered, OMNIGENT_ENTRY);
        assert_eq!(
            format.merge(OMNIGENT_ENTRY, Change::Remove)?.action,
            McpAction::Removed
        );
        assert_eq!(format.merge("", Change::Remove)?.action, McpAction::Absent);
        assert_eq!(
            format
                .merge("# rift\nname: 'rift' # ours\n", Change::Write)?
                .action,
            McpAction::Updated
        );
        for foreign in [
            "name: github\ntransport: http\n",
            "name:rift\n",
            "  name: rift\n",
            "{name: rift}\n",
            "# Read me\n",
            "name: rift\nname: github\n",
            "name: github\nname: rift\n",
        ] {
            for change in [Change::Write, Change::Remove] {
                let refused = format.merge(foreign, change).err();
                assert_eq!(
                    refused.map(|error| error.to_string()),
                    Some("the file does not carry exactly one top-level `name: rift`".to_owned()),
                    "{foreign:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn path_extension_picks_the_format() {
        assert_eq!(
            McpFormat::of_path(Path::new("a/mcp.json")).ok(),
            Some(MCP_SERVERS)
        );
        for opencode in ["opencode.json", "conf/opencode.jsonc"] {
            assert_eq!(
                McpFormat::of_path(Path::new(opencode)).ok(),
                Some(OPENCODE),
                "{opencode}"
            );
        }
        assert!(McpFormat::of_path(Path::new("mcp.jsonc")).is_err());
        assert_eq!(
            McpFormat::of_path(Path::new("config.toml")).ok(),
            Some(McpFormat::CodexToml)
        );
        assert_eq!(
            McpFormat::of_path(Path::new("tools/mcp/rift.yaml")).ok(),
            Some(McpFormat::OmnigentYaml)
        );
        let refused = McpFormat::of_path(Path::new("mcp.ini")).err();
        assert_eq!(
            refused.map(|error| error.slug()),
            Some(rift_error::errors::cli::configure_mcp_path_unsupported::SLUG)
        );
    }
}
