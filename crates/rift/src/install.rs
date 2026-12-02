//! `rift install claude` - writes and removes the Claude Code skill, merges
//! the `rift steer` `PreToolUse` hook into `.claude/settings.json`, and
//! merges the `rift` server entry into the project's `.mcp.json`.
//!
//! The skill's content comes from [`rift_mcp::skill::generate`], the
//! sans-I/O core shared with the repository's Claude Code plugin export.
//! [`merge_steer_hook`] is the sans-I/O core for the hook: an existing
//! settings document in, the merged or stripped document out, never
//! touching anything the steering hook does not own. The rest of this
//! module is the thin filesystem shell: it resolves the target scope,
//! writes the generated files atomically, and removes them.
//! [`merge_mcp_entry`] is the same kind of core for the server entry.

use std::error::Error as StdError;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_mcp::skill::{GeneratedSkill, SKILL_NAME, SkillForm, TOOLS_REFERENCE_FILE};

use crate::style::{Glyph, OutputStyle, Report, StatusLine};
use serde_json::{Map, Value, json};

/// Which agent's skill `rift install` generates. A single variant today;
/// [`rift_mcp::skill::generate`] and the filesystem shell below are already
/// keyed on it, so a second target is an added match arm, not a rewrite.
/// Variants carry no
/// documentation of their own: clap renders a value's doc comment as
/// per-value help, which turns the whole command's help into its long form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum InstallTarget {
    Claude,
}

/// Where the generated skill lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum InstallScope {
    /// Below the current workspace's `.claude/skills`.
    Project,
    /// Below the operator's home directory's `.claude/skills`.
    User,
}

impl fmt::Display for InstallScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Project => "project",
            Self::User => "user",
        })
    }
}

/// What a completed skill write or removal produces, before the hook merge
/// joins it into the printed [`InstallOutcome`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum SkillOutcome {
    /// The skill was generated and written.
    Written { scope: InstallScope, root: PathBuf },
    /// The generated skill directory was removed.
    Removed { scope: InstallScope, root: PathBuf },
}

impl SkillOutcome {
    fn line(&self) -> StatusLine {
        match self {
            Self::Written { scope, root } => StatusLine::new(Glyph::Write)
                .text(format!(
                    "wrote the rift Claude Code skill ({scope} scope) to "
                ))
                .value(root.display().to_string()),
            Self::Removed { scope, root } => StatusLine::new(Glyph::Clean)
                .text(format!(
                    "removed the rift Claude Code skill ({scope} scope) from "
                ))
                .value(root.display().to_string()),
        }
    }
}

/// What a completed hook merge or strip did to `.claude/settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum HookOutcome {
    /// `rift install claude` ran: the steering hook is present under
    /// `HOOK_MATCHER`, `changed` says whether this run added it or rewrote
    /// the matcher it ran under.
    Merged {
        settings_path: PathBuf,
        changed: bool,
    },
    /// `rift install claude --remove` ran: the steering hook is absent,
    /// `changed` says whether this run is what removed it.
    Stripped {
        settings_path: PathBuf,
        changed: bool,
    },
}

impl HookOutcome {
    fn line(&self) -> StatusLine {
        match self {
            Self::Merged {
                settings_path,
                changed: true,
            } => StatusLine::new(Glyph::Write)
                .text("wrote the PreToolUse steering hook to ")
                .value(settings_path.display().to_string()),
            Self::Merged {
                settings_path,
                changed: false,
            } => StatusLine::new(Glyph::Idle)
                .text("the PreToolUse steering hook already runs `rift steer` in ")
                .value(settings_path.display().to_string()),
            Self::Stripped {
                settings_path,
                changed: true,
            } => StatusLine::new(Glyph::Clean)
                .text("removed the PreToolUse steering hook from ")
                .value(settings_path.display().to_string()),
            Self::Stripped {
                settings_path,
                changed: false,
            } => StatusLine::new(Glyph::Idle)
                .text("no PreToolUse steering hook to remove from ")
                .value(settings_path.display().to_string()),
        }
    }
}

/// What a completed `.mcp.json` server entry merge or strip did.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum McpOutcome {
    /// `rift install claude` ran: the `rift` server entry is present;
    /// `changed` says whether this run added it.
    Merged { path: PathBuf, changed: bool },
    /// `rift install claude --remove` ran: the entry is absent; `changed`
    /// says whether this run removed it.
    Stripped { path: PathBuf, changed: bool },
}

impl McpOutcome {
    fn line(&self) -> StatusLine {
        match self {
            Self::Merged {
                path,
                changed: true,
            } => StatusLine::new(Glyph::Write)
                .text("wrote the rift MCP server entry to ")
                .value(path.display().to_string()),
            Self::Merged {
                path,
                changed: false,
            } => StatusLine::new(Glyph::Idle)
                .text("the rift MCP server entry is already in ")
                .value(path.display().to_string()),
            Self::Stripped {
                path,
                changed: true,
            } => StatusLine::new(Glyph::Clean)
                .text("removed the rift MCP server entry from ")
                .value(path.display().to_string()),
            Self::Stripped {
                path,
                changed: false,
            } => StatusLine::new(Glyph::Idle)
                .text("no rift MCP server entry to remove from ")
                .value(path.display().to_string()),
        }
    }
}

/// What a completed `rift install` command prints: the skill outcome, the
/// `.claude/settings.json` steering hook merge, then the project's `.mcp.json`
/// server entry merge. The user scope has no `.mcp.json` and prints no entry line.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct InstallOutcome {
    skill: SkillOutcome,
    hook: HookOutcome,
    mcp: Option<McpOutcome>,
}

impl Report for InstallOutcome {
    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        let mut lines = vec![self.skill.line(), self.hook.line()];
        lines.extend(self.mcp.as_ref().map(McpOutcome::line));
        if let SkillOutcome::Written {
            scope: InstallScope::Project,
            ..
        } = self.skill
        {
            lines.push(
                StatusLine::new(Glyph::Ok)
                    .text("Claude Code reads the rift skill in this workspace."),
            );
        }
        lines
    }

    fn json(&self) -> serde_json::Value {
        serde_json::to_value(InstallDocument {
            skill: self.skill.clone(),
            hook: self.hook.clone(),
            mcp: self.mcp.clone(),
        })
        .unwrap_or_default()
    }
}

/// `rift install --json`: the skill outcome, with the hook outcome under `hook` and, for the
/// project scope, the `.mcp.json` server entry outcome under `mcp`.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct InstallDocument {
    #[serde(flatten)]
    skill: SkillOutcome,
    hook: HookOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp: Option<McpOutcome>,
}

/// Runs one `rift install` command against the current directory's workspace.
///
/// # Errors
///
/// Returns [`RiftError`] when `--user` cannot resolve a home directory,
/// the served tool surface no longer carries a tool the decision table
/// names, `.claude/settings.json` cannot be read as a JSON document the hook
/// merge can act on, or the generated skill or settings file could not be
/// written or removed.
pub(super) fn run(
    target: InstallTarget,
    user: bool,
    remove: bool,
) -> Result<InstallOutcome, RiftError> {
    let InstallTarget::Claude = target;
    let scope = if user {
        InstallScope::User
    } else {
        InstallScope::Project
    };
    let scope_root = resolve_scope_root(scope)?;
    let settings_path = scope_root.join(".claude").join("settings.json");
    let hook_plan = plan_hook(settings_path, remove)?;
    let mcp_plan = match scope {
        InstallScope::Project => Some(plan_mcp_entry(scope_root.join(MCP_FILE), remove)?),
        InstallScope::User => None,
    };
    let hook = apply_hook(hook_plan, remove)?;
    let mcp = mcp_plan
        .map(|plan| apply_mcp_entry(plan, remove))
        .transpose()?;
    let skill_root = scope_root.join(".claude").join("skills").join(SKILL_NAME);
    let skill = if remove {
        remove_skill(scope, skill_root)?
    } else {
        let tools = rift_mcp::schema::tool_listing();
        let generated =
            rift_mcp::skill::generate(&tools, SkillForm::Installed).map_err(|missing| {
                errors::cli::install_template_missing_tool()
                    .tool(missing.name)
                    .error()
            })?;
        write_skill(scope, skill_root, &generated)?
    };
    Ok(InstallOutcome { skill, hook, mcp })
}

/// The scope's root directory, before `.claude/skills/rift` is appended.
///
/// The project scope resolves to `.` the same way `rift server` and
/// `rift mcp` resolve the workspace root: unvalidated, since the write
/// below creates whatever is missing.
fn resolve_scope_root(scope: InstallScope) -> Result<PathBuf, RiftError> {
    match scope {
        InstallScope::Project => Ok(Path::new(".").to_path_buf()),
        InstallScope::User => match home_directory(&|name| std::env::var_os(name)) {
            Some(path) => Ok(path),
            None => errors::cli::install_home_unresolved()
                .checked("HOME, USERPROFILE")
                .fail(),
        },
    }
}

/// The operator's home directory: `HOME` first, `USERPROFILE` (Windows)
/// second. An empty value counts as unset. The lookup is injected so a test
/// exercises the fallback without mutating the process environment.
fn home_directory(lookup: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| lookup(name).filter(|value| !value.is_empty());
    set("HOME")
        .or_else(|| set("USERPROFILE"))
        .map(PathBuf::from)
}

/// Writes the generated skill under `skill_root`, replacing whatever was
/// there. Each file lands through a temp-file rename within its own
/// directory, so a reader never observes a partial write, and the rename
/// target is always a regular file - never `.claude/skills` itself, which
/// this repository symlinks to `.agents/skills`.
fn write_skill(
    scope: InstallScope,
    skill_root: PathBuf,
    generated: &GeneratedSkill,
) -> Result<SkillOutcome, RiftError> {
    let references = skill_root.join("references");
    fs::create_dir_all(&references).map_err(|source| {
        errors::cli::install_write_failed()
            .path(references.clone())
            .source(source)
            .error()
    })?;
    write_atomic(&skill_root.join("SKILL.md"), &generated.skill_md)?;
    write_atomic(&references.join(TOOLS_REFERENCE_FILE), &generated.tools_md)?;
    Ok(SkillOutcome::Written {
        scope,
        root: skill_root,
    })
}

/// Writes `content` to `path` through a sibling temp file, so a concurrent
/// reader sees either the previous content or the complete new content,
/// never a partial write.
fn write_atomic(path: &Path, content: &str) -> Result<(), RiftError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|source| {
        errors::cli::install_write_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    staged.write_all(content.as_bytes()).map_err(|source| {
        errors::cli::install_write_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    staged.as_file().sync_all().map_err(|source| {
        errors::cli::install_write_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    staged.persist(path).map_err(|error| {
        errors::cli::install_write_failed()
            .path(path)
            .source(error.error)
            .error()
    })?;
    Ok(())
}

/// Removes the generated skill directory, tolerating one that was never
/// written. Removes only `skill_root` - the `rift` leaf below
/// `.claude/skills` - never the `.claude/skills` directory or symlink above it.
fn remove_skill(scope: InstallScope, skill_root: PathBuf) -> Result<SkillOutcome, RiftError> {
    match fs::remove_dir_all(&skill_root) {
        Ok(()) => {}
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return errors::cli::install_remove_failed()
                .path(skill_root)
                .source(source)
                .fail();
        }
    }
    Ok(SkillOutcome::Removed {
        scope,
        root: skill_root,
    })
}

/// Why an existing `.claude/settings.json` document could not carry the
/// steering hook merge, once its JSON has already parsed.
#[derive(Debug, PartialEq, Eq)]
enum SettingsShape {
    /// The document's top level is not a JSON object.
    RootNotObject,
    /// `hooks` exists and is not a JSON object.
    HooksNotObject,
    /// `hooks.PreToolUse` exists and is not a JSON array.
    PreToolUseNotArray,
    /// `mcpServers` exists and is not a JSON object.
    McpServersNotObject,
}

impl fmt::Display for SettingsShape {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::RootNotObject => "the document's top level is not a JSON object",
            Self::HooksNotObject => "the `hooks` key is not a JSON object",
            Self::PreToolUseNotArray => "the `hooks.PreToolUse` key is not a JSON array",
            Self::McpServersNotObject => "the `mcpServers` key is not a JSON object",
        })
    }
}

impl StdError for SettingsShape {}

/// Matcher string the installed steering hook entry runs under. `Bash`
/// reaches the `grep`, `rg`, and `find` commands an agent runs when its tool
/// set lists no `Grep` or `Glob`.
const HOOK_MATCHER: &str = "Grep|Glob|Bash";
/// Command the installed steering hook entry runs.
const HOOK_COMMAND: &str = "rift steer";

/// Merges (or strips) the `rift steer` `PreToolUse` hook entry into
/// `settings`, keeping every unrelated key and hook group untouched.
///
/// Pure and deterministic: adding twice or stripping an absent hook both
/// answer `changed: false` with the input returned unchanged, so the
/// filesystem shell can skip writing when nothing moved.
///
/// # Errors
///
/// Returns [`SettingsShape`] when `settings` (or its `hooks` /
/// `hooks.PreToolUse` members) is not shaped as a document this merge can
/// safely act on, so the shell refuses rather than overwriting unknown
/// structure.
fn merge_steer_hook(mut settings: Value, remove: bool) -> Result<(Value, bool), SettingsShape> {
    let Value::Object(root) = &mut settings else {
        return Err(SettingsShape::RootNotObject);
    };
    let changed = if remove {
        strip_steer_hook(root)?
    } else {
        add_steer_hook(root)?
    };
    Ok((settings, changed))
}

/// Adds the steering hook group, or brings an installed one to
/// [`HOOK_MATCHER`]. A group already running [`HOOK_COMMAND`] under
/// [`HOOK_MATCHER`] answers unchanged. A group running it alone under another
/// matcher, as an earlier install wrote it, has its matcher rewritten in
/// place. A group running it beside other hooks keeps those hooks under their
/// own matcher, and the steering hook moves to a group of its own, so no
/// unrelated hook starts running on another tool.
fn add_steer_hook(root: &mut Map<String, Value>) -> Result<bool, SettingsShape> {
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let Value::Object(hooks) = hooks else {
        return Err(SettingsShape::HooksNotObject);
    };
    let pre_tool_use = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    let Value::Array(groups) = pre_tool_use else {
        return Err(SettingsShape::PreToolUseNotArray);
    };
    let installed = groups
        .iter()
        .any(|group| group_runs_steer(group) && group_matches_hook_matcher(group));
    if installed {
        return Ok(false);
    }
    if let Some(group) = groups
        .iter_mut()
        .find(|group| group_runs_steer_alone(group))
    {
        group["matcher"] = json!(HOOK_MATCHER);
        return Ok(true);
    }
    strip_steer_groups(groups);
    groups.push(json!({
        "matcher": HOOK_MATCHER,
        "hooks": [{"type": "command", "command": HOOK_COMMAND}],
    }));
    Ok(true)
}

/// Removes the steering hook entry from every `PreToolUse` group, dropping a
/// group left with no hooks, then `PreToolUse` and `hooks` once empty.
fn strip_steer_hook(root: &mut Map<String, Value>) -> Result<bool, SettingsShape> {
    let Some(hooks_value) = root.get_mut("hooks") else {
        return Ok(false);
    };
    let Value::Object(hooks) = hooks_value else {
        return Err(SettingsShape::HooksNotObject);
    };
    let Some(pre_tool_use_value) = hooks.get_mut("PreToolUse") else {
        return Ok(false);
    };
    let Value::Array(groups) = pre_tool_use_value else {
        return Err(SettingsShape::PreToolUseNotArray);
    };
    let changed = strip_steer_groups(groups);
    let groups_empty = groups.is_empty();
    if changed && groups_empty {
        hooks.remove("PreToolUse");
    }
    if changed && hooks.is_empty() {
        root.remove("hooks");
    }
    Ok(changed)
}

/// Removes the steering hook from every group's own `hooks` list, dropping a
/// group only when this pass empties it (it held only the steering hook). A
/// group whose `hooks` list already arrived empty survives untouched.
/// Returns whether anything changed.
fn strip_steer_groups(groups: &mut Vec<Value>) -> bool {
    let mut changed = false;
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|hook| !hook_runs_steer(hook));
        let after = hooks.len();
        changed |= after != before;
        let emptied_this_pass = before > 0 && after == 0;
        !emptied_this_pass
    });
    changed
}

/// Whether one `PreToolUse` matcher group already runs the steering hook.
fn group_runs_steer(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| hooks.iter().any(hook_runs_steer))
}

/// Whether one `PreToolUse` matcher group's hooks are the steering hook
/// alone.
fn group_runs_steer_alone(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| !hooks.is_empty() && hooks.iter().all(hook_runs_steer))
}

/// Whether one `PreToolUse` matcher group runs under [`HOOK_MATCHER`].
fn group_matches_hook_matcher(group: &Value) -> bool {
    group.get("matcher").and_then(Value::as_str) == Some(HOOK_MATCHER)
}

/// Whether one hook entry's `command` is the steering hook (or a variant of
/// it carrying trailing arguments).
fn hook_runs_steer(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.starts_with(HOOK_COMMAND))
}

/// Reads `.claude/settings.json`, treating an absent file as an empty
/// document to merge into.
fn read_settings(path: &Path) -> Result<Value, RiftError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text).map_err(|source| {
            errors::cli::install_settings_unparsable()
                .path(path)
                .source(source)
                .error()
        }),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(json!({})),
        Err(source) => errors::cli::install_settings_unparsable()
            .path(path)
            .source(source)
            .fail(),
    }
}

/// A JSON file read and merged in memory, not yet written: every target is
/// planned before any is written, so a refused document leaves no partial install.
struct JsonPlan {
    path: PathBuf,
    merged: Value,
    changed: bool,
}

impl JsonPlan {
    /// Writes the merged document, only when the merge changed something - so a
    /// rerun that changes nothing leaves the file byte-identical, and `--remove`
    /// on a document that never carried the entry creates no file.
    fn write(&self) -> Result<(), RiftError> {
        if self.changed {
            write_json(&self.path, &self.merged)?;
        }
        Ok(())
    }
}

/// Reads `.claude/settings.json` and merges or strips the steering hook in memory.
fn plan_hook(settings_path: PathBuf, remove: bool) -> Result<JsonPlan, RiftError> {
    let existing = read_settings(&settings_path)?;
    let (merged, changed) = merge_steer_hook(existing, remove).map_err(|source| {
        errors::cli::install_settings_unparsable()
            .path(settings_path.clone())
            .source(source)
            .error()
    })?;
    Ok(JsonPlan {
        path: settings_path,
        merged,
        changed,
    })
}

/// Writes a planned steering hook merge or strip.
fn apply_hook(plan: JsonPlan, remove: bool) -> Result<HookOutcome, RiftError> {
    plan.write()?;
    let JsonPlan {
        path: settings_path,
        changed,
        ..
    } = plan;
    Ok(if remove {
        HookOutcome::Stripped {
            settings_path,
            changed,
        }
    } else {
        HookOutcome::Merged {
            settings_path,
            changed,
        }
    })
}

/// Writes `document` pretty-printed to `path`, creating the parent directory.
fn write_json(path: &Path, document: &Value) -> Result<(), RiftError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| {
        errors::cli::install_write_failed()
            .path(parent)
            .source(source)
            .error()
    })?;
    let mut rendered = format!("{document:#}");
    rendered.push('\n');
    write_atomic(path, &rendered)
}

/// File below the project root that carries the Claude Code project's MCP servers.
const MCP_FILE: &str = ".mcp.json";
/// Key of the installed server entry under `mcpServers`.
const MCP_SERVER: &str = "rift";

/// The server entry the Claude Code plugin's own `.mcp.json` spells.
fn mcp_entry() -> Value {
    json!({"command": "rift", "args": ["mcp"]})
}

/// Merges (or strips) the `rift` server entry into the `.mcp.json`
/// document `config`, keeping every other server and key untouched.
///
/// Pure and deterministic: an entry already present, whatever its arguments,
/// is left as the operator wrote it and answers `changed: false`. Stripping
/// drops `mcpServers` once empty.
///
/// # Errors
///
/// Returns [`SettingsShape`] when `config` or its `mcpServers` member is not
/// a JSON object.
fn merge_mcp_entry(mut config: Value, remove: bool) -> Result<(Value, bool), SettingsShape> {
    let Value::Object(root) = &mut config else {
        return Err(SettingsShape::RootNotObject);
    };
    let changed = if remove {
        match root.get_mut("mcpServers") {
            None => false,
            Some(Value::Object(servers)) => {
                let changed = servers.remove(MCP_SERVER).is_some();
                if changed && servers.is_empty() {
                    root.remove("mcpServers");
                }
                changed
            }
            Some(_) => return Err(SettingsShape::McpServersNotObject),
        }
    } else {
        let Value::Object(servers) = root.entry("mcpServers").or_insert_with(|| json!({})) else {
            return Err(SettingsShape::McpServersNotObject);
        };
        if servers.contains_key(MCP_SERVER) {
            false
        } else {
            servers.insert(MCP_SERVER.to_owned(), mcp_entry());
            true
        }
    };
    Ok((config, changed))
}

/// Reads the project's `.mcp.json` and merges or strips the `rift` server entry in memory.
fn plan_mcp_entry(path: PathBuf, remove: bool) -> Result<JsonPlan, RiftError> {
    let existing = read_settings(&path)?;
    let (merged, changed) = merge_mcp_entry(existing, remove).map_err(|source| {
        errors::cli::install_settings_unparsable()
            .path(path.clone())
            .source(source)
            .error()
    })?;
    Ok(JsonPlan {
        path,
        merged,
        changed,
    })
}

/// Writes a planned `.mcp.json` merge or strip.
fn apply_mcp_entry(plan: JsonPlan, remove: bool) -> Result<McpOutcome, RiftError> {
    plan.write()?;
    let JsonPlan { path, changed, .. } = plan;
    Ok(if remove {
        McpOutcome::Stripped { path, changed }
    } else {
        McpOutcome::Merged { path, changed }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;

    use rift_mcp::skill::{SKILL_NAME, SkillForm, TOOLS_REFERENCE_FILE, generate};
    use serde_json::json;

    use super::{
        HOOK_COMMAND, HOOK_MATCHER, InstallScope, SettingsShape, SkillOutcome, errors,
        home_directory, merge_mcp_entry, merge_steer_hook, remove_skill, write_skill,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn home_directory_prefers_home_then_userprofile_and_treats_empty_as_unset() {
        let both: HashMap<&str, OsString> = HashMap::from([
            ("HOME", OsString::from("/people/ada")),
            ("USERPROFILE", OsString::from("C:\\Users\\ada")),
        ]);
        assert_eq!(
            home_directory(&|name| both.get(name).cloned()),
            Some(PathBuf::from("/people/ada"))
        );

        let profile_only: HashMap<&str, OsString> =
            HashMap::from([("USERPROFILE", OsString::from("C:\\Users\\ada"))]);
        assert_eq!(
            home_directory(&|name| profile_only.get(name).cloned()),
            Some(PathBuf::from("C:\\Users\\ada"))
        );

        let empty_home: HashMap<&str, OsString> = HashMap::from([
            ("HOME", OsString::new()),
            ("USERPROFILE", OsString::from("C:\\Users\\ada")),
        ]);
        assert_eq!(
            home_directory(&|name| empty_home.get(name).cloned()),
            Some(PathBuf::from("C:\\Users\\ada"))
        );

        assert_eq!(home_directory(&|_| None), None);
    }

    #[test]
    fn write_skill_writes_both_files_and_reruns_byte_identical() -> TestResult {
        let directory = tempfile::tempdir()?;
        let skill_root = directory
            .path()
            .join(".claude")
            .join("skills")
            .join(SKILL_NAME);
        let generated = generate(&rift_mcp::schema::tool_listing(), SkillForm::Installed)?;
        write_skill(InstallScope::Project, skill_root.clone(), &generated)?;
        let skill_md = fs::read_to_string(skill_root.join("SKILL.md"))?;
        let tools_md =
            fs::read_to_string(skill_root.join("references").join(TOOLS_REFERENCE_FILE))?;
        assert_eq!(skill_md, generated.skill_md);
        assert_eq!(tools_md, generated.tools_md);

        write_skill(InstallScope::Project, skill_root.clone(), &generated)?;
        assert_eq!(fs::read_to_string(skill_root.join("SKILL.md"))?, skill_md);
        Ok(())
    }

    #[test]
    fn install_outcomes_print_their_glyph_lines_and_json() {
        use crate::style::{OutputStyle, Report as _};

        let written = super::InstallOutcome {
            skill: SkillOutcome::Written {
                scope: InstallScope::Project,
                root: "./.claude/skills/rift".into(),
            },
            hook: super::HookOutcome::Merged {
                settings_path: "./.claude/settings.json".into(),
                changed: false,
            },
            mcp: Some(super::McpOutcome::Merged {
                path: "./.mcp.json".into(),
                changed: true,
            }),
        };
        let printed: Vec<String> = written
            .lines(OutputStyle::plain())
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(
            printed,
            [
                "✨ wrote the rift Claude Code skill (project scope) to ./.claude/skills/rift",
                "💤 the PreToolUse steering hook already runs `rift steer` in ./.claude/settings.json",
                "✨ wrote the rift MCP server entry to ./.mcp.json",
                "✅ Claude Code reads the rift skill in this workspace.",
            ]
        );
        assert_eq!(
            written.json(),
            serde_json::json!({
                "outcome": "written",
                "scope": "project",
                "root": "./.claude/skills/rift",
                "hook": {
                    "outcome": "merged",
                    "settings_path": "./.claude/settings.json",
                    "changed": false,
                },
                "mcp": {
                    "outcome": "merged",
                    "path": "./.mcp.json",
                    "changed": true,
                },
            })
        );
        let removed = super::InstallOutcome {
            skill: SkillOutcome::Removed {
                scope: InstallScope::User,
                root: "/home/dev/.claude/skills/rift".into(),
            },
            hook: super::HookOutcome::Stripped {
                settings_path: "/home/dev/.claude/settings.json".into(),
                changed: true,
            },
            mcp: None,
        };
        let printed: Vec<String> = removed
            .lines(OutputStyle::plain())
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(
            printed,
            [
                "🧹 removed the rift Claude Code skill (user scope) from /home/dev/.claude/skills/rift",
                "🧹 removed the PreToolUse steering hook from /home/dev/.claude/settings.json",
            ]
        );
    }

    #[test]
    fn remove_skill_tolerates_a_directory_that_was_never_written() -> TestResult {
        let directory = tempfile::tempdir()?;
        let skill_root = directory
            .path()
            .join(".claude")
            .join("skills")
            .join(SKILL_NAME);
        let outcome = remove_skill(InstallScope::Project, skill_root.clone())?;
        assert_eq!(
            outcome,
            SkillOutcome::Removed {
                scope: InstallScope::Project,
                root: skill_root,
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_skill_writes_through_a_symlinked_skills_directory_without_replacing_it() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let real_skills = directory.path().join(".agents").join("skills");
        fs::create_dir_all(&real_skills)?;
        fs::create_dir(directory.path().join(".claude"))?;
        let claude_skills = directory.path().join(".claude").join("skills");
        std::os::unix::fs::symlink(&real_skills, &claude_skills)?;

        let skill_root = claude_skills.join(SKILL_NAME);
        let generated = generate(&rift_mcp::schema::tool_listing(), SkillForm::Installed)?;
        write_skill(InstallScope::Project, skill_root, &generated)?;

        assert!(
            fs::symlink_metadata(&claude_skills)?
                .file_type()
                .is_symlink(),
            "the skills symlink itself must survive the write"
        );
        assert_eq!(
            fs::read_to_string(real_skills.join(SKILL_NAME).join("SKILL.md"))?,
            generated.skill_md,
            "the write must land through the symlink, in the real directory"
        );
        Ok(())
    }

    #[test]
    fn install_faults_project_their_registry_identity_context_and_source() {
        use std::error::Error as _;
        use std::io;
        use std::path::Path;

        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let write = errors::cli::install_write_failed()
            .path(Path::new("skill/SKILL.md"))
            .source(denied())
            .error();
        assert_eq!(write.slug(), errors::cli::install_write_failed::SLUG);
        assert!(write.to_string().contains("skill/SKILL.md"), "{write}");
        assert!(write.source().is_some(), "{write}");

        let remove = errors::cli::install_remove_failed()
            .path(Path::new("skill"))
            .source(denied())
            .error();
        assert_eq!(remove.slug(), errors::cli::install_remove_failed::SLUG);
        assert!(remove.to_string().contains("skill"), "{remove}");
        assert!(remove.source().is_some(), "{remove}");

        let home = errors::cli::install_home_unresolved()
            .checked("HOME, USERPROFILE")
            .error();
        assert_eq!(home.slug(), errors::cli::install_home_unresolved::SLUG);
        assert!(home.to_string().contains("USERPROFILE"), "{home}");
        assert!(std::error::Error::source(&home).is_none(), "{home}");

        let template = errors::cli::install_template_missing_tool()
            .tool("search")
            .error();
        assert_eq!(
            template.slug(),
            errors::cli::install_template_missing_tool::SLUG
        );
        assert!(template.to_string().contains("search"), "{template}");
        assert!(std::error::Error::source(&template).is_none(), "{template}");

        let settings = errors::cli::install_settings_unparsable()
            .path(Path::new("x/.claude/settings.json"))
            .source(io::Error::new(io::ErrorKind::InvalidData, "bad json"))
            .error();
        assert_eq!(
            settings.slug(),
            errors::cli::install_settings_unparsable::SLUG
        );
        assert!(settings.to_string().contains("settings.json"), "{settings}");
        assert!(settings.source().is_some(), "{settings}");
    }

    #[test]
    fn settings_shape_display_renders_exact_operator_facing_text() {
        assert_eq!(
            SettingsShape::RootNotObject.to_string(),
            "the document's top level is not a JSON object"
        );
        assert_eq!(
            SettingsShape::HooksNotObject.to_string(),
            "the `hooks` key is not a JSON object"
        );
        assert_eq!(
            SettingsShape::PreToolUseNotArray.to_string(),
            "the `hooks.PreToolUse` key is not a JSON array"
        );
    }

    #[test]
    fn add_steer_hook_creates_the_group_in_a_fresh_document() {
        let (merged, changed) = merge_steer_hook(json!({}), false).expect("must merge");
        assert!(changed);
        assert_eq!(
            merged,
            json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Grep|Glob|Bash",
                        "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                    }],
                },
            })
        );
    }

    #[test]
    fn add_steer_hook_rewrites_the_matcher_an_earlier_install_wrote() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [
                    {"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi"}]},
                    {
                        "matcher": "Grep|Glob",
                        "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                    },
                ],
            },
        });
        let (merged, changed) = merge_steer_hook(existing, false).expect("must merge");
        assert!(changed);
        assert_eq!(
            merged["hooks"]["PreToolUse"],
            json!([
                {"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi"}]},
                {
                    "matcher": HOOK_MATCHER,
                    "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                },
            ])
        );
        let (rerun, rerun_changed) = merge_steer_hook(merged.clone(), false).expect("must merge");
        assert!(!rerun_changed);
        assert_eq!(rerun, merged);
    }

    #[test]
    fn add_steer_hook_moves_a_steering_hook_sharing_its_group() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Grep|Glob",
                    "hooks": [
                        {"type": "command", "command": "echo also"},
                        {"type": "command", "command": HOOK_COMMAND},
                    ],
                }],
            },
        });
        let (merged, changed) = merge_steer_hook(existing, false).expect("must merge");
        assert!(changed);
        assert_eq!(
            merged["hooks"]["PreToolUse"],
            json!([
                {
                    "matcher": "Grep|Glob",
                    "hooks": [{"type": "command", "command": "echo also"}],
                },
                {
                    "matcher": HOOK_MATCHER,
                    "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                },
            ])
        );
    }

    #[test]
    fn add_steer_hook_leaves_a_group_already_under_the_matcher() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": HOOK_MATCHER,
                    "hooks": [
                        {"type": "command", "command": HOOK_COMMAND},
                        {"type": "command", "command": "echo also"},
                    ],
                }],
            },
        });
        let (merged, changed) = merge_steer_hook(existing.clone(), false).expect("must merge");
        assert!(!changed);
        assert_eq!(merged, existing);
    }

    #[test]
    fn add_steer_hook_is_idempotent() {
        let (first, first_changed) = merge_steer_hook(json!({}), false).expect("must merge");
        assert!(first_changed);
        let (second, second_changed) = merge_steer_hook(first.clone(), false).expect("must merge");
        assert!(!second_changed);
        assert_eq!(first, second);
    }

    #[test]
    fn add_steer_hook_preserves_unrelated_hook_groups() {
        let existing = json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi"}]}],
            },
        });
        let (merged, changed) = merge_steer_hook(existing, false).expect("must merge");
        assert!(changed);
        assert_eq!(merged["model"], json!("opus"));
        let groups = merged["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse must stay an array");
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().any(|group| group["matcher"] == json!("Bash")));
        assert!(
            groups
                .iter()
                .any(|group| group["hooks"][0]["command"] == json!(HOOK_COMMAND))
        );
    }

    #[test]
    fn strip_steer_hook_removes_the_group_and_empty_parents() {
        let (installed, _) = merge_steer_hook(json!({}), false).expect("must merge");
        let (stripped, changed) = merge_steer_hook(installed, true).expect("must merge");
        assert!(changed);
        assert_eq!(stripped, json!({}));
    }

    #[test]
    fn strip_steer_hook_keeps_a_sibling_hook_in_the_same_group() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Grep|Glob",
                    "hooks": [
                        {"type": "command", "command": HOOK_COMMAND},
                        {"type": "command", "command": "echo also"},
                    ],
                }],
            },
        });
        let (stripped, changed) = merge_steer_hook(existing, true).expect("must merge");
        assert!(changed);
        let hooks = stripped["hooks"]["PreToolUse"][0]["hooks"]
            .as_array()
            .expect("the sibling group must survive");
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["command"], json!("echo also"));
    }

    #[test]
    fn strip_steer_hook_keeps_a_group_that_arrived_with_no_hooks() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Grep|Glob",
                        "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                    },
                    {"matcher": "Weird", "hooks": []},
                ],
            },
        });
        let (stripped, changed) = merge_steer_hook(existing, true).expect("must merge");
        assert!(changed);
        let groups = stripped["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse must stay an array");
        assert_eq!(groups, &vec![json!({"matcher": "Weird", "hooks": []})]);
    }

    #[test]
    fn strip_steer_hook_on_a_document_with_no_hook_is_a_no_op() {
        let (stripped, changed) =
            merge_steer_hook(json!({"model": "opus"}), true).expect("must merge");
        assert!(!changed);
        assert_eq!(stripped, json!({"model": "opus"}));
    }

    #[test]
    fn strip_steer_hook_on_a_hooks_object_with_no_pretooluse_key_is_a_no_op() {
        let (stripped, changed) = merge_steer_hook(json!({"hooks": {}}), true).expect("must merge");
        assert!(!changed);
        assert_eq!(stripped, json!({"hooks": {}}));
    }

    #[test]
    fn strip_steer_hook_keeps_a_group_with_no_hooks_field() {
        let existing = json!({
            "hooks": {
                "PreToolUse": [
                    {"matcher": "NoHooksField"},
                    {
                        "matcher": "Grep|Glob",
                        "hooks": [{"type": "command", "command": HOOK_COMMAND}],
                    },
                ],
            },
        });
        let (stripped, changed) = merge_steer_hook(existing, true).expect("must merge");
        assert!(changed);
        let groups = stripped["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse must stay an array");
        assert_eq!(groups, &vec![json!({"matcher": "NoHooksField"})]);
    }

    #[test]
    fn merge_steer_hook_refuses_a_non_object_root() {
        assert_eq!(
            merge_steer_hook(json!([1, 2]), false),
            Err(SettingsShape::RootNotObject)
        );
    }

    #[test]
    fn merge_steer_hook_refuses_a_hooks_key_that_is_not_an_object() {
        assert_eq!(
            merge_steer_hook(json!({"hooks": "nope"}), false),
            Err(SettingsShape::HooksNotObject)
        );
    }

    #[test]
    fn merge_steer_hook_refuses_a_pretooluse_key_that_is_not_an_array() {
        assert_eq!(
            merge_steer_hook(json!({"hooks": {"PreToolUse": "nope"}}), false),
            Err(SettingsShape::PreToolUseNotArray)
        );
    }

    #[test]
    fn strip_path_refuses_a_hooks_key_that_is_not_an_object() {
        assert_eq!(
            merge_steer_hook(json!({"hooks": 5}), true),
            Err(SettingsShape::HooksNotObject)
        );
    }

    #[test]
    fn strip_path_refuses_a_pretooluse_key_that_is_not_an_array() {
        assert_eq!(
            merge_steer_hook(json!({"hooks": {"PreToolUse": "nope"}}), true),
            Err(SettingsShape::PreToolUseNotArray)
        );
    }

    #[test]
    fn read_settings_refuses_an_io_failure_that_is_not_a_missing_file() -> TestResult {
        use std::error::Error as _;

        let directory = tempfile::tempdir()?;
        // A directory where a file is expected: `read_to_string` fails with an
        // error other than `NotFound`.
        let settings_path = directory.path().join("settings.json");
        fs::create_dir(&settings_path)?;

        let error = super::read_settings(&settings_path)
            .expect_err("reading a directory as settings.json must refuse");
        assert_eq!(error.slug(), errors::cli::install_settings_unparsable::SLUG);
        assert!(error.source().is_some(), "{error}");
        Ok(())
    }

    #[test]
    fn mcp_entry_merge_creates_the_document_and_is_idempotent() -> TestResult {
        let (created, changed) = merge_mcp_entry(json!({}), false)?;
        assert!(changed);
        assert_eq!(
            created,
            json!({"mcpServers": {"rift": {"command": "rift", "args": ["mcp"]}}})
        );
        let (again, changed) = merge_mcp_entry(created.clone(), false)?;
        assert!(!changed);
        assert_eq!(again, created);
        Ok(())
    }

    #[test]
    fn mcp_entry_merge_keeps_other_servers_and_an_existing_rift_entry() -> TestResult {
        let existing = json!({
            "other": 1,
            "mcpServers": {"docs": {"command": "docs"}},
        });
        let (merged, changed) = merge_mcp_entry(existing, false)?;
        assert!(changed);
        assert_eq!(merged["other"], json!(1));
        assert_eq!(merged["mcpServers"]["docs"], json!({"command": "docs"}));

        let custom =
            json!({"mcpServers": {"rift": {"command": "rift", "args": ["mcp", "--output=all"]}}});
        let (kept, changed) = merge_mcp_entry(custom.clone(), false)?;
        assert!(!changed);
        assert_eq!(kept, custom);
        Ok(())
    }

    #[test]
    fn mcp_entry_strip_removes_only_the_rift_entry() -> TestResult {
        let existing = json!({"mcpServers": {"rift": {"command": "rift"}, "docs": {}}});
        let (stripped, changed) = merge_mcp_entry(existing, true)?;
        assert!(changed);
        assert_eq!(stripped, json!({"mcpServers": {"docs": {}}}));
        let (emptied, changed) = merge_mcp_entry(json!({"mcpServers": {"rift": {}}}), true)?;
        assert!(changed);
        assert_eq!(emptied, json!({}));
        let (absent, changed) = merge_mcp_entry(json!({}), true)?;
        assert!(!changed);
        assert_eq!(absent, json!({}));
        Ok(())
    }

    #[test]
    fn mcp_entry_merge_refuses_unexpected_shapes() {
        assert!(matches!(
            merge_mcp_entry(json!([]), false),
            Err(SettingsShape::RootNotObject)
        ));
        assert!(matches!(
            merge_mcp_entry(json!({"mcpServers": []}), false),
            Err(SettingsShape::McpServersNotObject)
        ));
        assert!(matches!(
            merge_mcp_entry(json!({"mcpServers": []}), true),
            Err(SettingsShape::McpServersNotObject)
        ));
    }
}
