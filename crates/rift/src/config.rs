//! Workspace configuration writes and language server recommendations.

mod editing;
mod property;
mod recommendations;

#[cfg(test)]
#[path = "config/recommendation_output_tests.rs"]
mod recommendation_output_tests;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration_naming};
use rift_core::constants::WORKSPACE_CONFIGURATION_FILE;
use rift_core::is_command_word;
use rift_core::line::{LineEnding, lines_inclusive};
use rift_error::{RiftError, errors, shown::indented_lines};
use rift_protocol::configuration::{CONFIGURATION_FILE_BYTES_MAX, WorkspaceConfiguration};
use rift_server::{LspRecommendation, LspRecommendationStatus};
use toml_edit::{Document, DocumentMut, Item, TomlError, Value};

use self::property::Application;

use crate::server::{self, ServerOutcome};
use crate::style::{
    Format, Glyph, Output, OutputStyle, Report, Role, StatusLine, Stream, Table, Verbosity,
};
use rift_mcp::ServerPresence;
use rift_protocol::lock::{ServerIndexStatus, ServerLock};

#[derive(Debug, Subcommand)]
pub(super) enum ConfigCommand {
    /// Set one property of this project's rift.toml, checked against the configuration schema.
    Set {
        /// Dotted property path, such as telemetry.disabled or languages.python.lsp.embedded.
        property: String,
        /// The value: taken as written where the property takes a string, unless it starts a list
        /// or a table the property also takes; otherwise parsed as a TOML value.
        #[arg(allow_hyphen_values = true)]
        value: String,
        /// Write ~/.rift/config.toml; its telemetry properties apply to every project.
        #[arg(long)]
        user: bool,
        /// Write the configuration in this project folder instead of the current directory. A
        /// relative folder resolves against the current directory, `..` included.
        #[arg(long, value_name = "DIR", conflicts_with = "user")]
        path: Option<PathBuf>,
        /// Write the file only: a running server keeps a value that needs a restart until
        /// `rift server restart`.
        #[arg(long)]
        no_restart: bool,
    },
    /// Print the commands that install and select a language server for each detected language.
    Recommend,
}

/// What a completed `rift config` command prints.
#[derive(Debug)]
pub(super) enum ConfigOutcome {
    /// `rift config set` wrote the file, and `server` says what became of the server that
    /// reads it.
    Written {
        written: Written,
        server: ServerAction,
    },
    /// The file at `path` already holds `value` at `property`: nothing was written.
    Unchanged {
        path: PathBuf,
        property: String,
        value: String,
    },
    Recommendations(recommendations::Recommendations),
}

/// One property `rift config set` wrote.
#[derive(Debug)]
pub(super) struct Written {
    /// The written file.
    path: PathBuf,
    /// The folder whose server reads the file.
    folder: PathBuf,
    /// The dotted property path.
    property: String,
    /// The new value, as TOML.
    value: String,
    /// The keys of the property, in order.
    keys: Vec<String>,
    /// How a running server applies the property.
    application: Application,
}

/// What `rift config set` did about the server of the folder it wrote.
#[derive(Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum ServerAction {
    /// The server read the property when it started: it stopped, and a new server started
    /// with the new value.
    Restarted {
        stopped: Box<ServerOutcome>,
        started: Box<ServerOutcome>,
    },
    /// No server serves the folder; its next start reads the new value.
    NotRunning,
    /// Nothing restarted: `--no-restart` kept the running server, which keeps the value it
    /// started with until it restarts, or the server does not restart for the written file.
    Skipped {
        /// The value the running server started with, as TOML; none when its lock document
        /// does not record the property or the server has not published it yet.
        #[serde(skip)]
        running: Option<String>,
        /// The folder whose `rift.toml` the server reads for the property when it does not
        /// read the written file: the root of the main worktree, or of the written folder's
        /// own worktree for `[providers.history]`.
        #[serde(skip_serializing_if = "Option::is_none")]
        root: Option<PathBuf>,
    },
    /// The running server applies the new value without a restart, or reads it before every
    /// request.
    AppliesLive,
    /// `rift mcp` reads the property when it starts: each agent reconnects its MCP client.
    ReconnectClients,
    /// The file already held the value: nothing written, nothing restarted.
    Unchanged,
}

impl Report for ConfigOutcome {
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::Written { written, server } => written_lines(written, server, style),
            Self::Unchanged {
                property, value, ..
            } => vec![
                StatusLine::new(Glyph::Write)
                    .value(property.clone())
                    .text(" is already ")
                    .value(value.clone())
                    .text(". Nothing written, nothing restarted."),
            ],
            Self::Recommendations(recommendations) => recommendation_lines(recommendations, style),
        }
    }

    fn quiet_lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        self.lines(style)
    }

    fn json(&self) -> serde_json::Value {
        let document = match self {
            Self::Written { written, server } => ConfigDocument::Written {
                path: written.path.clone(),
                server,
            },
            Self::Unchanged {
                path,
                property,
                value,
            } => ConfigDocument::Unchanged {
                path: path.clone(),
                property: property.clone(),
                value: value.clone(),
                server: &ServerAction::Unchanged,
            },
            Self::Recommendations(recommendations) => ConfigDocument::Recommendations {
                root: rift_core::without_verbatim_prefix(&recommendations.root).to_path_buf(),
                recommendations: recommendations
                    .items
                    .iter()
                    .map(RecommendationDocument::of)
                    .collect(),
            },
        };
        serde_json::to_value(document).unwrap_or_default()
    }
}

/// The lines of a written property; a restart printed its first lines while it ran, so its
/// outcome adds the started server alone.
fn written_lines(written: &Written, server: &ServerAction, style: OutputStyle) -> Vec<StatusLine> {
    let Written {
        path,
        folder,
        property,
        value,
        application,
        ..
    } = written;
    let mut lines = match server {
        ServerAction::Restarted { started, .. } => return started.lines(style),
        _ => vec![written_line(path)],
    };
    match server {
        ServerAction::Restarted { .. } | ServerAction::Unchanged => {}
        ServerAction::Skipped {
            root: Some(root), ..
        } => {
            let root = command_folder(root);
            let plain = [property, value, root.as_str()]
                .into_iter()
                .all(is_command_word);
            let read = if rift_mcp::repository::set_per_worktree(&written.keys) {
                "at the worktree's root"
            } else {
                "of the main worktree"
            };
            let hint = StatusLine::new(Glyph::Hint)
                .text("Nothing restarted. The server reads rift.toml ")
                .text(read);
            if plain {
                lines.extend([
                    hint.text(" only:"),
                    StatusLine::bare(),
                    StatusLine::bare()
                        .plain("    ")
                        .command(format!("rift config set --path {root} {property} {value}")),
                ]);
            } else {
                lines.push(
                    hint.text(" only; set ")
                        .value(format!("{property} = {value}"))
                        .text(" there."),
                );
            }
        }
        ServerAction::NotRunning => lines.push(
            StatusLine::new(Glyph::Idle)
                .text("No rift server runs for ")
                .value(server::folder_name(folder))
                .text(". Its next start reads ")
                .value(format!("{property} = {value}"))
                .text("."),
        ),
        ServerAction::Skipped {
            running,
            root: None,
        } => {
            lines.extend(restart_lines(property, running.as_deref()));
        }
        ServerAction::AppliesLive => {
            let applies = match application {
                Application::Live => " now and rebuilds the index. No restart is needed.",
                Application::ServerLive => " now. No restart is needed.",
                _ => return lines,
            };
            lines.push(
                StatusLine::new(Glyph::Hint)
                    .text("The running server applies ")
                    .value(property.clone())
                    .text(applies),
            );
        }
        ServerAction::ReconnectClients => {
            let table = property.split('.').next().unwrap_or(property);
            lines.push(
                StatusLine::new(Glyph::Hint)
                    .text(format!("Agents read [{table}] when "))
                    .command("rift mcp")
                    .text(" starts. Reconnect the MCP client of each agent."),
            );
        }
    }
    lines
}

/// The lines for a value the running server takes at its next start; `running` is the value
/// it keeps until then, where it is known.
fn restart_lines(property: &str, running: Option<&str>) -> [StatusLine; 3] {
    let hint = StatusLine::new(Glyph::Hint);
    let kept = match running {
        Some(running) => hint
            .text("The running server keeps ")
            .value(format!("{property} = {running}")),
        None => hint
            .text("The running server may keep its value of ")
            .value(property.to_owned()),
    };
    [
        kept.text(" until it restarts:"),
        StatusLine::bare(),
        StatusLine::bare()
            .plain("    ")
            .command("rift server restart"),
    ]
}

/// The line that names the file `rift config set` wrote.
fn written_line(path: &Path) -> StatusLine {
    StatusLine::new(Glyph::Write)
        .text("configuration written: ")
        .value(path.display().to_string())
}

/// `rift config --json`.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum ConfigDocument<'a> {
    /// `rift config set` wrote the configuration file at `path`; `server` says what became of
    /// the server that reads it.
    Written {
        path: PathBuf,
        server: &'a ServerAction,
    },
    /// `rift config set` found `value` at `property` in the file at `path` and wrote nothing.
    Unchanged {
        path: PathBuf,
        property: String,
        value: String,
        server: &'a ServerAction,
    },
    /// `rift config recommend` found these language servers for the project at `root`.
    Recommendations {
        root: PathBuf,
        recommendations: Vec<RecommendationDocument>,
    },
}

/// Where one language's recommendation stands.
#[derive(Clone, Copy, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecommendationState {
    /// The language already selects an engine.
    Configured,
    /// The proposed folder overlaps a different registered project.
    Overlapping,
    /// No installed supported executable was found, and Rift knows no install command.
    Unavailable,
    /// No installed executable; the command that installs it and the commands that select it.
    Missing,
    /// An installed executable, and the commands that select it.
    Available,
    /// An engine this build serves in process, and the commands that select it.
    Embedded,
}

/// One language of `rift config recommend --json`.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RecommendationDocument {
    language: String,
    root: String,
    origin: String,
    state: RecommendationState,
    /// The executable or embedded engine; empty for `configured` and `overlapping`.
    server: String,
    /// The command that installs a missing server, run before `commands`.
    install: Option<String>,
    /// The `rift config set` commands, one per property, that apply the recommendation, in
    /// order. Empty when nothing is to change.
    commands: Vec<String>,
    /// The `property = value` lines to write by hand, values as JSON strings, when a name or
    /// path is not plain enough for a printed command. Empty when `commands` applies.
    settings: Vec<String>,
}

impl RecommendationDocument {
    fn of(recommendation: &LspRecommendation) -> Self {
        let (state, server) = recommendation_state(&recommendation.status);
        Self {
            language: recommendation.language.clone(),
            root: recommendation.root.clone(),
            origin: recommendation.origin.clone(),
            state,
            server,
            install: recommendation.status.install().map(str::to_owned),
            commands: recommendation.status.commands().to_vec(),
            settings: recommendation.settings.clone(),
        }
    }
}

impl RecommendationState {
    const fn name(self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Overlapping => "overlapping",
            Self::Unavailable => "unavailable",
            Self::Missing => "missing",
            Self::Available => "available",
            Self::Embedded => "embedded",
        }
    }
}

/// The state column and the server column of one recommendation.
fn recommendation_state(status: &LspRecommendationStatus) -> (RecommendationState, String) {
    match status {
        LspRecommendationStatus::Configured => (RecommendationState::Configured, String::new()),
        LspRecommendationStatus::Overlapping => (RecommendationState::Overlapping, String::new()),
        LspRecommendationStatus::Unavailable { program } => {
            (RecommendationState::Unavailable, program.clone())
        }
        LspRecommendationStatus::Missing { program, .. } => {
            (RecommendationState::Missing, program.clone())
        }
        LspRecommendationStatus::Available { program, .. } => {
            (RecommendationState::Available, program.clone())
        }
        LspRecommendationStatus::Embedded { engine, .. } => (
            RecommendationState::Embedded,
            match engine {
                rift_protocol::configuration::EmbeddedEngine::Ty => "ty".to_owned(),
            },
        ),
    }
}

/// One grouped layout for terminals, pipes, and quiet output.
fn recommendation_lines(
    recommendations: &recommendations::Recommendations,
    style: OutputStyle,
) -> Vec<StatusLine> {
    let root = rift_core::without_verbatim_prefix(&recommendations.root)
        .display()
        .to_string();
    if recommendations.items.is_empty() {
        return vec![
            StatusLine::new(Glyph::Idle)
                .text("no supported language server recommendations for visible project files"),
        ];
    }
    let mut lines = vec![
        StatusLine::new(Glyph::Info)
            .value(recommendations.items.len().to_string())
            .text(if recommendations.items.len() == 1 {
                " language server recommended for "
            } else {
                " language servers recommended for "
            })
            .value(root),
        StatusLine::bare(),
    ];
    if style.verbosity == Verbosity::Quiet {
        let grouped = grouped_recommendation_lines(&recommendations.items, style);
        if grouped.is_empty() {
            lines.truncate(1);
            return lines;
        }
        return grouped;
    }
    let mut table = Table::new(&[
        ("LANGUAGE", false),
        ("ROOT", false),
        ("ORIGIN", false),
        ("SERVER", false),
        ("STATE", false),
    ]);
    for recommendation in &recommendations.items {
        let (state, server) = recommendation_state(&recommendation.status);
        let role = match &recommendation.status {
            LspRecommendationStatus::Available { .. }
            | LspRecommendationStatus::Embedded { .. } => Some(Role::Success),
            LspRecommendationStatus::Missing { .. }
            | LspRecommendationStatus::Unavailable { .. }
            | LspRecommendationStatus::Overlapping => Some(Role::Warning),
            LspRecommendationStatus::Configured => None,
        };
        table.row(vec![
            (recommendation.language.clone(), None),
            (recommendation.root.clone(), None),
            (recommendation_origin(&recommendation.origin), None),
            (server, None),
            (state.name().to_owned(), role),
        ]);
    }
    lines.extend(table.lines());
    lines.push(StatusLine::bare());
    lines.extend(grouped_recommendation_lines(&recommendations.items, style));
    lines
}

/// Keep the table bounded while retaining the path's start and file name where they fit.
fn recommendation_origin(origin: &str) -> String {
    use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

    const MAX_WIDTH: usize = 48;
    if origin.width() <= MAX_WIDTH {
        return origin.to_owned();
    }
    let filename = origin.rsplit('/').next().unwrap_or(origin);
    // Reserve a useful path prefix even when the file name itself is very long.
    let suffix_budget = filename.width().min(MAX_WIDTH - 9);
    let mut suffix_start = origin.len();
    let mut suffix_width = 0;
    for (index, character) in origin.char_indices().rev() {
        let width = character.width().unwrap_or(0);
        if suffix_width + width > suffix_budget {
            break;
        }
        suffix_start = index;
        suffix_width += width;
    }
    let prefix_budget = MAX_WIDTH - suffix_width - 1;
    let mut prefix_end = 0;
    let mut prefix_width = 0;
    for (index, character) in origin.char_indices() {
        let width = character.width().unwrap_or(0);
        if prefix_width + width > prefix_budget {
            break;
        }
        prefix_end = index + character.len_utf8();
        prefix_width += width;
    }
    format!("{}…{}", &origin[..prefix_end], &origin[suffix_start..])
}

/// First table appearance selects group order and ownership of shared commands.
fn grouped_recommendation_lines(
    items: &[LspRecommendation],
    style: OutputStyle,
) -> Vec<StatusLine> {
    use rift_protocol::read::Language;

    let mut groups: Vec<(String, Vec<&LspRecommendation>)> = Vec::new();
    for item in items {
        if matches!(item.status, LspRecommendationStatus::Configured) {
            continue;
        }
        let language = Language::from_identity_segment(&item.language)
            .map_or_else(|_| item.language.clone(), |language| language.name);
        if let Some((_, members)) = groups.iter_mut().find(|(name, _)| *name == language) {
            members.push(item);
        } else {
            groups.push((language, vec![item]));
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![StatusLine::new(Glyph::Hint).text("Config recommendations:")];
    let mut seen = BTreeSet::new();
    for (language, mut members) in groups {
        members.sort_by(|left, right| left.root.cmp(&right.root));
        lines.push(StatusLine::bare().value(format!("{language}:")));
        lines.extend(recommendation_server_lines(&members));
        let previous_groups = seen.clone();
        let mut installs_above = BTreeSet::new();
        // Install every root's server before selecting any engine in this language.
        for member in &members {
            if let Some(install) = member.status.install() {
                if seen.insert(install) {
                    lines.push(StatusLine::bare().plain("    ").command(install));
                } else if previous_groups.contains(install) {
                    installs_above.insert(member.root.as_str());
                }
            }
        }
        if !installs_above.is_empty() {
            lines.push(StatusLine::bare().plain(format!(
                "    install command listed above (roots: {})",
                shown_roots(&installs_above.into_iter().collect::<Vec<_>>())
            )));
        }
        let mut listed_above = BTreeSet::new();
        for member in &members {
            for command in member.status.commands() {
                if seen.insert(command.as_str()) {
                    lines.push(StatusLine::bare().plain("    ").command(command));
                } else if previous_groups.contains(command.as_str()) {
                    listed_above.insert(member.root.as_str());
                }
            }
        }
        for member in &members {
            for setting in &member.settings {
                if seen.insert(setting.as_str()) {
                    lines
                        .push(StatusLine::bare().plain(format!("    set in rift.toml: {setting}")));
                }
            }
        }
        if !listed_above.is_empty() {
            lines.push(StatusLine::bare().plain(format!(
                "    command listed above (roots: {})",
                shown_roots(&listed_above.into_iter().collect::<Vec<_>>())
            )));
        }
        lines.extend(recommendation_scope_lines(&members));
        lines.extend(recommendation_warning_lines(&members, style));
    }
    lines
}

/// The project folders of one line, their hidden characters written as escapes.
fn shown_roots(roots: &[&str]) -> String {
    rift_core::visible(&roots.join(", ")).into_owned()
}

/// Retain each scope's affected roots, including groups with shared commands.
fn recommendation_scope_lines(members: &[&LspRecommendation]) -> Vec<StatusLine> {
    use rift_protocol::read::SearchScope;

    let mut lines = Vec::new();
    let mut scopes: Vec<(&SearchScope, Vec<&str>)> = Vec::new();
    for member in members {
        let (LspRecommendationStatus::Missing { scope, .. }
        | LspRecommendationStatus::Available { scope, .. }
        | LspRecommendationStatus::Embedded { scope, .. }) = &member.status
        else {
            continue;
        };
        if let Some((_, roots)) = scopes.iter_mut().find(|(value, _)| *value == scope) {
            if !roots.contains(&member.root.as_str()) {
                roots.push(&member.root);
            }
        } else {
            scopes.push((scope, vec![&member.root]));
        }
    }
    for (scope, roots) in scopes {
        let roots = shown_roots(&roots);
        let guidance = match scope {
            SearchScope::ProfileLocal { name } => {
                format!(
                    "local:{name} (primary source excludes this project folder; roots: {roots})"
                )
            }
            SearchScope::NamedLocal { name } => format!("local@{name} (roots: {roots})"),
            _ => continue,
        };
        lines.push(StatusLine::bare().plain(format!("    scope: {guidance}")));
    }
    lines
}

/// Keep a server visible even when another language owns its shared command.
fn recommendation_server_lines(members: &[&LspRecommendation]) -> Vec<StatusLine> {
    let mut lines = Vec::new();
    let mut servers: Vec<(String, Vec<&str>)> = Vec::new();
    for member in members {
        let (_, server) = recommendation_state(&member.status);
        if server.is_empty() {
            continue;
        }
        if let Some((_, roots)) = servers.iter_mut().find(|(name, _)| *name == server) {
            if !roots.contains(&member.root.as_str()) {
                roots.push(&member.root);
            }
        } else {
            servers.push((server, vec![&member.root]));
        }
    }
    for (server, roots) in servers {
        lines.push(StatusLine::bare().plain(format!(
            "    server: {server} (roots: {})",
            shown_roots(&roots)
        )));
    }
    lines
}

/// One warning per message, retaining every root affected by it.
fn recommendation_warning_lines(
    members: &[&LspRecommendation],
    style: OutputStyle,
) -> Vec<StatusLine> {
    let mut lines = Vec::new();
    let mut warnings: Vec<(String, Vec<&str>)> = Vec::new();
    for member in members {
        let message = match &member.status {
            LspRecommendationStatus::Unavailable { program } => format!(
                "executable unavailable: {program}; install it for this project and \
                 rerun rift config recommend"
            ),
            LspRecommendationStatus::Overlapping => "profile roots overlap; use separate \
                project folders before applying a recommendation"
                .to_owned(),
            _ => continue,
        };
        if let Some((_, roots)) = warnings.iter_mut().find(|(text, _)| *text == message) {
            if !roots.contains(&member.root.as_str()) {
                roots.push(&member.root);
            }
        } else {
            warnings.push((message, vec![&member.root]));
        }
    }
    for (message, roots) in warnings {
        let glyph = if style.glyphs {
            Glyph::Warn.emoji().to_owned()
        } else {
            format!("[{}]", Glyph::Warn.name())
        };
        lines.push(StatusLine::bare().plain(format!("    {glyph} ")).styled(
            Role::Warning,
            format!("{message} (roots: {})", shown_roots(&roots)),
        ));
    }
    lines
}

/// The line `rift config set` prints before it writes the file or reports a refusal; an equal
/// value prints only its unchanged report.
fn writing_line() -> StatusLine {
    StatusLine::new(Glyph::Write).text("Writing the configuration")
}

/// Runs `command` in the folder `root`: a set writes the file, then restarts the server of the
/// folder when the property needs it and `--no-restart` is absent.
///
/// # Errors
///
/// Returns the refusal of the write, or `config_restart_failed` once the file holds the new
/// value and the restart did not complete.
pub(super) async fn run(
    command: ConfigCommand,
    root: PathBuf,
    home: Option<PathBuf>,
    output: Output,
) -> Result<ConfigOutcome, RiftError> {
    let no_restart = matches!(
        command,
        ConfigCommand::Set {
            no_restart: true,
            ..
        }
    );
    let change = crate::update::run_blocking(move || {
        change(&command, &root, home.as_deref(), || {
            output.start_line(&writing_line());
        })
    })
    .await?;
    match change {
        Change::Written(written) => {
            let server = server_action(&written, no_restart, &output).await?;
            Ok(ConfigOutcome::Written { written, server })
        }
        Change::Done(outcome) => Ok(outcome),
    }
}

/// What a `rift config` command did before any server step.
#[derive(Debug)]
enum Change {
    /// A set wrote the file.
    Written(Written),
    /// The complete outcome: an unchanged value or the recommendations.
    Done(ConfigOutcome),
}

/// Runs the file half of `command`; `writing` runs once, before a set writes the file or
/// returns its refusal, and never when the file already holds the value.
fn change(
    command: &ConfigCommand,
    root: &Path,
    home: Option<&Path>,
    writing: impl FnOnce(),
) -> Result<Change, RiftError> {
    if matches!(command, ConfigCommand::Recommend) {
        return recommendations::recommend(root)
            .map(ConfigOutcome::Recommendations)
            .map(Change::Done);
    }
    let mut writing = Some(writing);
    let mut announce = || {
        if let Some(writing) = writing.take() {
            writing();
        }
    };
    let set = set_property(command, root, home, &mut announce);
    if !matches!(set, Ok(Change::Done(ConfigOutcome::Unchanged { .. }))) {
        announce();
    }
    set
}

/// What the write of `written` does to the server of its folder: a restart runs here, and
/// prints its first lines as it goes.
async fn server_action(
    written: &Written,
    no_restart: bool,
    output: &Output,
) -> Result<ServerAction, RiftError> {
    match written.application {
        Application::ClientReconnect => return Ok(ServerAction::ReconnectClients),
        Application::EveryRequest => return Ok(ServerAction::AppliesLive),
        Application::ServerLive | Application::Live | Application::ServerStart => {}
    }
    // The server follows only the rift.toml at the main worktree's root for its own settings,
    // `--no-restart` or not. A linked worktree's own file sets its history provider from the
    // next start on; the server reads no other folder's file.
    let main = matches!(
        written.application,
        Application::ServerStart | Application::ServerLive
    )
    .then(|| rift_mcp::repository::other_than_main_worktree(&written.folder))
    .flatten();
    let root = if rift_mcp::repository::set_per_worktree(&written.keys) {
        rift_mcp::repository::other_than_worktree_root(&written.folder)
    } else {
        main.clone()
    };
    if let Some(root) = root {
        return Ok(ServerAction::Skipped {
            running: None,
            root: Some(rift_core::without_verbatim_prefix(&root).to_path_buf()),
        });
    }
    let lock = match rift_mcp::probe(&written.folder) {
        ServerPresence::Serving(lock) => Some(lock),
        ServerPresence::Starting => None,
        ServerPresence::Stale(_) | ServerPresence::Absent => return Ok(ServerAction::NotRunning),
    };
    let action = match written.application {
        Application::ServerStart if no_restart || main.is_some() => {
            // The hold the write published keeps the server of a repository from restarting.
            ServerAction::Skipped {
                running: lock
                    .as_deref()
                    .and_then(|lock| running_value(lock, &written.keys)),
                root: None,
            }
        }
        Application::ServerStart => return restart(written, lock.as_deref(), output).await,
        _ => ServerAction::AppliesLive,
    };
    Ok(action)
}

/// Asks the running server of the repository whose main worktree's root is `folder` to keep
/// its settings while that root's `rift.toml` holds `document`, before the file holds it: the
/// server restarts on a server-start change of that file unless the change is held for its
/// process. Another folder, or a folder no server runs for, holds nothing. With
/// `command_restarts` the hold covers the restart this command makes itself.
///
/// # Errors
///
/// `config_hold_failed` when the server cannot be named or the hold cannot be written.
fn hold_server_settings(
    folder: &Path,
    document: &str,
    command_restarts: bool,
) -> Result<Option<rift_mcp::repository::ConfigurationHoldWrite>, RiftError> {
    if rift_mcp::repository::other_than_main_worktree(folder).is_some() {
        return Ok(None);
    }
    let state_directory = rift_mcp::repository::serving_state_directory(folder);
    let server = match rift_mcp::probe(folder) {
        ServerPresence::Serving(lock) => Some(lock.pid),
        ServerPresence::Starting => {
            rift_mcp::election_record(&state_directory).map(|record| record.pid)
        }
        ServerPresence::Stale(_) | ServerPresence::Absent => return Ok(None),
    };
    server
        .map_or_else(
            || {
                Err(std::io::Error::other(
                    "the starting server has not recorded its process yet",
                ))
            },
            |server| {
                if command_restarts {
                    rift_mcp::repository::hold_configuration_until_restart(folder, server, document)
                } else {
                    rift_mcp::repository::hold_configuration(folder, server, document)
                }
            },
        )
        .map_err(|source| hold_failure(folder, source))
}

fn hold_failure(folder: &Path, source: std::io::Error) -> RiftError {
    errors::cli::config_hold_failed()
        .path(
            rift_mcp::repository::serving_state_directory(folder)
                .join(rift_mcp::repository::CONFIGURATION_HOLD_FILE_NAME),
        )
        .source(source)
        .error()
}

/// The value the server that published `lock` started with at `keys`, as TOML: the lock
/// records the `[server]` table it accepted, so only a `server.*` property has one.
fn running_value(lock: &ServerLock, keys: &[String]) -> Option<String> {
    let (table, keys) = keys.split_first()?;
    if table != "server" {
        return None;
    }
    let mut value = &serde_json::to_value(&lock.server).ok()?;
    for key in keys {
        value = value.get(key)?;
    }
    toml_value(value).map(toml_text)
}

/// Restarts the server of the written folder, printing the written file, the restart, and the
/// stop as each completes; `lock` names the serving server, none while it is still starting.
async fn restart(
    written: &Written,
    lock: Option<&ServerLock>,
    output: &Output,
) -> Result<ServerAction, RiftError> {
    progress(
        output,
        &[
            written_line(&written.path),
            StatusLine::new(Glyph::Wait)
                .text("Restarting the rift server, so that it uses ")
                .value(format!("{} = {}", written.property, written.value)),
        ],
    );
    // The stop ends an index build in progress at once: its progress is read first.
    let build = match lock {
        Some(lock) => rift_mcp::request_status(lock, &written.folder)
            .await
            .and_then(|status| status.index)
            .filter(|index| index.indexing),
        None => None,
    };
    let (stopped, started) = server::restart_then(&written.folder, output, |stopped| {
        let mut lines = Vec::new();
        if let (Some(build), ServerOutcome::Stopped) = (&build, stopped) {
            lines.push(build_stopped_line(build));
        }
        lines.extend(stopped.lines(output.stdout));
        progress(output, &lines);
    })
    .await
    .map_err(|cause| errors::cli::config_restart_failed().source(cause).error())?;
    Ok(ServerAction::Restarted {
        stopped: Box::new(stopped),
        started: Box::new(started),
    })
}

/// The line that says the stop ended the index build `build` names, with the share of its
/// files prepared once the server counted them.
fn build_stopped_line(build: &ServerIndexStatus) -> StatusLine {
    let line = StatusLine::new(Glyph::Halt).text("Index build stopped");
    let line = match (build.prepared, build.total) {
        (Some(prepared), Some(total)) if total > 0 => line
            .text(" at ")
            .value(format!("{}%", prepared.min(total) * 100 / total)),
        _ => line,
    };
    line.text("; the new server starts it again")
}

/// Writes `lines` on stdout while the command runs, where its outcome lines go; nothing under
/// `--json` or `--quiet`.
fn progress(output: &Output, lines: &[StatusLine]) {
    if output.stdout.format == Format::Human && output.stdout.verbosity != Verbosity::Quiet {
        output.write(Stream::Stdout, lines);
    }
}

/// Writes the property a `rift config set` names; `writing` runs before the file changes.
fn set_property(
    command: &ConfigCommand,
    root: &Path,
    home: Option<&Path>,
    writing: &mut dyn FnMut(),
) -> Result<Change, RiftError> {
    let ConfigCommand::Set {
        property,
        value,
        user,
        path: folder,
        no_restart,
    } = command
    else {
        unreachable!("recommendation commands return before configuration writes")
    };
    let project = folder.as_deref().map(|folder| project_folder(root, folder));
    if let Some(project) = &project
        && !project.is_dir()
    {
        return Err(invalid(
            project,
            "--path",
            "project path must name an existing directory",
        ));
    }
    let root = project.as_deref().unwrap_or(root);
    let path = if *user {
        home.filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                errors::cli::config_home_unresolved()
                    .checked("operating system home directory")
                    .error()
            })?
            .join(rift_mcp::telemetry::USER_CONFIGURATION_FILE)
    } else {
        root.join(WORKSPACE_CONFIGURATION_FILE)
    };
    let (keys, value) = property::resolve(&path, property, value, *user)?;
    let file = written_file(folder.as_deref());
    let target = if *user {
        Target::User
    } else {
        Target::Project { root, file: &file }
    };
    let property = keys.join(".");
    let given = toml_text(value.clone());
    let application = property::application(&keys, *user);
    let hold = application == Application::ServerStart && !*user;
    let mut hold_write = None;
    let projects = project_entries(&keys, &value);
    let written = set(&path, &keys, value, target, writing, &mut |document| {
        for (name, folder) in &projects {
            rift_mcp::index_management::accept_project(root, (name, folder), home)?;
        }
        if hold {
            match hold_server_settings(root, document, !*no_restart) {
                Ok(write) => hold_write = write,
                Err(error) if *no_restart => return Err(error),
                // This command restarts the server. Without the hold the server's own watch
                // may restart it first, on the same values.
                Err(_) => {}
            }
        }
        Ok(())
    });
    let written = match written {
        Ok(written) => written,
        Err(error) => {
            if let Some(write) = hold_write {
                write
                    .rollback()
                    .map_err(|source| hold_failure(root, source))?;
            }
            return Err(error);
        }
    };
    drop(hold_write);
    let path = printed_file(&path);
    if written == Write::Unchanged {
        return Ok(Change::Done(ConfigOutcome::Unchanged {
            path,
            property,
            value: given,
        }));
    }
    Ok(Change::Written(Written {
        path,
        folder: root.to_path_buf(),
        property,
        value: given,
        keys,
        application,
    }))
}

/// The `[projects]` entries a set of `keys` to `value` writes, as name and folder.
fn project_entries(keys: &[String], value: &Value) -> Vec<(String, String)> {
    let entry = |name: &str, folder: &Value| Some((name.to_owned(), folder.as_str()?.to_owned()));
    match keys {
        [table, name] if table == "projects" => entry(name, value).into_iter().collect(),
        [table] if table == "projects" => value
            .as_inline_table()
            .into_iter()
            .flat_map(toml_edit::InlineTable::iter)
            .filter_map(|(name, folder)| entry(name, folder))
            .collect(),
        _ => Vec::new(),
    }
}

/// `path` as every output names it: from the file system root, as a pipe or another folder
/// reads it, with its folder resolved, so one folder has one spelling whatever path named it.
/// The file keeps its own name.
fn printed_file(path: &Path) -> PathBuf {
    let resolved = path
        .parent()
        .zip(path.file_name())
        .and_then(|(folder, name)| {
            // A bare file name has the empty folder, which names the current one.
            let folder = Some(folder)
                .filter(|folder| !folder.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Some(fs::canonicalize(folder).ok()?.join(name))
        });
    let printed = resolved
        .or_else(|| std::path::absolute(path).ok())
        .unwrap_or_else(|| path.to_path_buf());
    rift_core::without_verbatim_prefix(&printed).to_path_buf()
}

/// `folder` as a printed command names it: with `/` between the folders on Windows too, where
/// every shell that runs the command reads `C:/work` as `C:\work` and a POSIX shell drops each
/// `\`.
fn command_folder(folder: &Path) -> String {
    let folder = rift_core::without_verbatim_prefix(folder).to_string_lossy();
    if cfg!(windows) {
        folder.replace('\\', "/")
    } else {
        folder.into_owned()
    }
}

/// `value` as TOML text, without the spacing around it.
fn toml_text(mut value: Value) -> String {
    value.decor_mut().clear();
    value.to_string()
}

/// A JSON value of the configuration as the TOML value it was read from.
fn toml_value(value: &serde_json::Value) -> Option<Value> {
    Some(match value {
        serde_json::Value::Null => return None,
        serde_json::Value::Bool(value) => Value::from(*value),
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(integer) => Value::from(integer),
            None => Value::from(number.as_f64()?),
        },
        serde_json::Value::String(text) => Value::from(text.as_str()),
        serde_json::Value::Array(items) => Value::Array(
            items
                .iter()
                .map(toml_value)
                .collect::<Option<toml_edit::Array>>()?,
        ),
        serde_json::Value::Object(fields) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, field) in fields {
                if let Some(field) = toml_value(field) {
                    table.insert(key, field);
                }
            }
            Value::InlineTable(table)
        }
    })
}

/// The `--path` folder below `root`, without the `.` parts the two paths carry inside.
fn project_folder(root: &Path, folder: &Path) -> PathBuf {
    root.join(folder).components().collect()
}

/// How a refusal names the project file `rift config set` writes: below the `--path` folder as
/// given, or the root's own file.
fn written_file(path: Option<&Path>) -> String {
    path.map_or_else(
        || WORKSPACE_CONFIGURATION_FILE.to_owned(),
        |path| {
            let folder = path
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            format!("{folder}/{WORKSPACE_CONFIGURATION_FILE}")
        },
    )
}

/// The file one write edits and the load the written file must pass.
#[derive(Clone, Copy)]
enum Target<'a> {
    /// The user file, named `~/.rift/config.toml`.
    User,
    /// The root file of the project at `root`, named `file`.
    Project { root: &'a Path, file: &'a str },
}

/// The refusal of a TOML file that does not parse, with the parser's excerpt of the file and
/// the mark below the character it stopped at. A tab of the file is one space there, as the
/// parser counts it, so the mark stays in place.
pub(super) fn toml_invalid(error: &TomlError) -> RiftError {
    let excerpt = error.to_string().replace('\t', " ");
    errors::core::configuration_toml_invalid()
        .excerpt(indented_lines(&excerpt))
        .error()
}

/// The refusal to set `field` in the file at `path`, which does not parse.
fn unparsable(path: &Path, field: &str, error: &TomlError) -> RiftError {
    errors::core::configuration_invalid()
        .file(rift_server::home_relative(path))
        .field(field)
        .cause(toml_invalid(error))
        .error()
}

pub(super) fn invalid(path: &Path, field: &str, detail: &str) -> RiftError {
    errors::core::configuration_invalid()
        .file(rift_server::home_relative(path))
        .field(field)
        .detail(detail)
        .error()
}

/// What one `set` did to the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Write {
    /// The file now holds the new value.
    Written,
    /// The file already held an equal value; its bytes stay as they were.
    Unchanged,
}

/// Writes `value` at `keys`, or nothing when the file already holds an equal value; `target`
/// names the load the written file must pass, `writing` runs once the file is to change, and
/// `before_write` receives the accepted document before the file holds it: its refusal
/// writes nothing.
fn set(
    path: &Path,
    keys: &[String],
    value: Value,
    target: Target<'_>,
    writing: &mut dyn FnMut(),
    before_write: &mut dyn FnMut(&str) -> Result<(), RiftError>,
) -> Result<Write, RiftError> {
    let raw = read(path).map_err(|source| write_failure(path, source))?;
    let named: Vec<&str> = keys.iter().map(String::as_str).collect();
    if editing::holds(&raw, &named, &value) {
        return Ok(Write::Unchanged);
    }
    writing();
    let rendered = edit(path, &raw, keys, value, target)?;
    before_write(&rendered)?;
    persist(path, &rendered).map_err(|source| write_failure(path, source))?;
    Ok(Write::Written)
}

fn write_failure(path: &Path, source: std::io::Error) -> RiftError {
    errors::cli::config_write_failed()
        .path(path)
        .source(source)
        .error()
}

fn read(path: &Path) -> std::io::Result<String> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(std::io::Error::other(
            "configuration path is a symbolic link; use a regular file",
        ));
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    let mut raw = String::new();
    file.take(CONFIGURATION_FILE_BYTES_MAX + 1)
        .read_to_string(&mut raw)?;
    Ok(raw)
}

/// Replaces the file at `path` by `rendered` in one step.
///
/// The rename is `std::fs::rename`, not `NamedTempFile::persist`: on Windows `persist` is
/// refused with `Access is denied` while another process, such as the running server, reads
/// the file. `std::fs::rename` then renames with POSIX semantics, which replaces it.
fn persist(path: &Path, rendered: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(metadata) = fs::metadata(path) {
        staged.as_file().set_permissions(metadata.permissions())?;
    }
    staged.write_all(rendered.as_bytes())?;
    staged.as_file().sync_all()?;
    let staged = staged
        .into_temp_path()
        .keep()
        .map_err(|error| error.error)?;
    fs::rename(&staged, path).inspect_err(|_| {
        // The refused rename leaves the staged file; the error names the target.
        let _ = fs::remove_file(&staged);
    })
}

/// `raw` with the property at `keys` set to `value`, accepted as a whole configuration: as the
/// root file of a project exactly as loading accepts it, or as the user file.
fn edit(
    path: &Path,
    raw: &str,
    keys: &[String],
    value: Value,
    target: Target<'_>,
) -> Result<String, RiftError> {
    let property = keys.join(".");
    if raw.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
        return Err(invalid(
            path,
            &property,
            "configuration exceeds the file byte limit",
        ));
    }
    let document = Document::parse(raw).map_err(|error| unparsable(path, &property, &error))?;
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let rendered = match editing::lookup(&document, &keys) {
        Some(item) if item.as_value().is_none() => replace_table(path, raw, &keys, value)?,
        _ => editing::set(path, raw, &keys, value)?,
    };
    if rendered.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
        return Err(invalid(
            path,
            &property,
            "configuration exceeds the file byte limit",
        ));
    }
    match target {
        Target::Project { root, file } => rift_server::accept_root_document(root, file, &rendered)?,
        Target::User => accept_configuration_naming::<WorkspaceConfiguration>(
            &format!("~/{}", rift_mcp::telemetry::USER_CONFIGURATION_FILE),
            Some(&rendered),
            &ConfigurationEnvironment::default(),
            &[],
        )?
        .configuration()
        .validate()
        .map_err(|violation| rift_core::configuration_violation_error(&violation))?,
    }
    Ok(rendered)
}

/// Replaces a whole `[table]` with `value`, so a table property is set in one step.
/// The comment above the replaced header stays above the new key.
fn replace_table(path: &Path, raw: &str, keys: &[&str], value: Value) -> Result<String, RiftError> {
    let property = keys.join(".");
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|error| unparsable(path, &property, &error))?;
    let (last, parents) = keys
        .split_last()
        .unwrap_or_else(|| unreachable!("properties carry at least one key"));
    let mut table = document.as_table_mut() as &mut dyn toml_edit::TableLike;
    for key in parents {
        table = table
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| invalid(path, &property, "configuration key must contain a table"))?;
    }
    let comment = table
        .get(last)
        .and_then(Item::as_table)
        .and_then(|replaced| replaced.decor().prefix())
        .and_then(|prefix| prefix.as_str())
        .map(str::to_owned);
    table.insert(last, Item::Value(value));
    if let (Some(comment), Some(mut key)) = (comment, table.key_mut(last)) {
        key.leaf_decor_mut().set_prefix(comment);
    }
    Ok(document.to_string())
}

fn line_ending(raw: &str) -> &'static str {
    lines_inclusive(raw)
        .find_map(LineEnding::of)
        .unwrap_or(LineEnding::Lf)
        .as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::rendered;

    #[test]
    fn test_stopped_build_reports_forty_percent_and_the_next_start() {
        let build = ServerIndexStatus {
            indexing: true,
            prepared: Some(2),
            total: Some(5),
            ..Default::default()
        };
        assert_eq!(
            build_stopped_line(&build).render(OutputStyle::plain()),
            "✋ Index build stopped at 40%; the new server starts it again"
        );
    }

    #[test]
    fn test_main_worktree_command_prints_only_for_plain_words() {
        let hint = |main: &str, value: &str| {
            let written = Written {
                path: PathBuf::from(main).join("rift.toml"),
                folder: PathBuf::from("/work/example-project"),
                property: "server.workspaces".to_owned(),
                value: value.to_owned(),
                keys: keys(),
                application: Application::ServerStart,
            };
            let server = ServerAction::Skipped {
                running: None,
                root: Some(PathBuf::from(main)),
            };
            rendered(
                &written_lines(&written, &server, OutputStyle::plain()),
                OutputStyle::plain(),
            )
        };
        let plain = hint("/work/main", "19");
        assert!(
            plain.ends_with("    rift config set --path /work/main server.workspaces 19\n"),
            "{plain}"
        );
        for (main, value) in [
            ("/work/a;touch x", "19"),
            ("/work/a b", "19"),
            ("/work/main", "\"a b\""),
            ("/work/main", "-1"),
            ("/work/a\nb", "19"),
        ] {
            let text = hint(main, value);
            assert!(!text.contains("rift config set"), "{text}");
            assert_eq!(text.matches("Nothing restarted").count(), 1, "{text:?}");
            assert!(text.ends_with(" there.\n"), "{text:?}");
        }
    }

    fn disable(user: bool) -> ConfigCommand {
        ConfigCommand::Set {
            property: "telemetry.disabled".to_owned(),
            value: "true".to_owned(),
            user,
            path: None,
            no_restart: false,
        }
    }

    fn keys() -> Vec<String> {
        vec!["telemetry".to_owned(), "disabled".to_owned()]
    }

    fn edit_disabled(raw: &str, disabled: bool) -> Result<String, RiftError> {
        edit(
            Path::new("rift.toml"),
            raw,
            &keys(),
            Value::from(disabled),
            Target::User,
        )
    }

    /// The byte-preserving splice alone, before the whole configuration is accepted.
    fn splice(raw: &str, disabled: bool) -> Result<String, RiftError> {
        editing::set(
            Path::new("rift.toml"),
            raw,
            &["telemetry", "disabled"],
            Value::from(disabled),
        )
    }

    fn set_disabled(path: &Path, disabled: bool) -> Result<(), RiftError> {
        set(
            path,
            &keys(),
            Value::from(disabled),
            Target::User,
            &mut || {},
            &mut |_| Ok(()),
        )
        .map(drop)
    }

    /// The step before the write receives the new document while the file still holds the
    /// old one, and its refusal writes nothing.
    #[test]
    fn test_config_before_write_runs_before_the_file_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("rift.toml");
        fs::write(&path, "[telemetry]\ndisabled = false\n")?;
        let mut seen = None;
        set(
            &path,
            &keys(),
            Value::from(true),
            Target::User,
            &mut || {},
            &mut |document| {
                seen = Some((document.to_owned(), fs::read_to_string(&path).ok()));
                Ok(())
            },
        )?;
        assert_eq!(
            seen,
            Some((
                "[telemetry]\ndisabled = true\n".to_owned(),
                Some("[telemetry]\ndisabled = false\n".to_owned())
            ))
        );
        let refused = set(
            &path,
            &keys(),
            Value::from(false),
            Target::User,
            &mut || {},
            &mut |_| {
                Err(errors::cli::config_home_unresolved()
                    .checked("test")
                    .error())
            },
        );
        assert!(refused.is_err());
        assert_eq!(fs::read_to_string(&path)?, "[telemetry]\ndisabled = true\n");
        Ok(())
    }

    #[test]
    fn test_config_write_is_atomic_and_user_scope_requires_home()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("rift.toml");
        fs::write(&path, "# retained\n[source]\nrespect_gitignore = false\n")?;
        change(&disable(false), root.path(), None, || {})?;
        assert!(
            fs::read_to_string(&path)?
                .starts_with("# retained\n[source]\nrespect_gitignore = false\n")
        );
        fs::write(&path, "[broken")?;
        assert!(set_disabled(&path, true).is_err());
        assert_eq!(fs::read_to_string(&path)?, "[broken");
        for home in [None, Some(Path::new(""))] {
            assert!(change(&disable(true), root.path(), home, || {}).is_err());
        }
        Ok(())
    }

    /// The running server may read the file at any moment; the write goes through and leaves
    /// that reader the old text.
    #[test]
    fn test_config_write_replaces_a_file_another_reader_holds_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("rift.toml");
        fs::write(&path, "[telemetry]\ndisabled = false\n")?;
        let mut reader = fs::File::open(&path)?;
        set_disabled(&path, true)?;
        assert_eq!(fs::read_to_string(&path)?, "[telemetry]\ndisabled = true\n");
        let mut held = String::new();
        reader.read_to_string(&mut held)?;
        assert_eq!(held, "[telemetry]\ndisabled = false\n");
        assert_eq!(
            fs::read_dir(root.path())?.count(),
            1,
            "no staged file stays"
        );
        Ok(())
    }

    fn refused_location(error: &RiftError) -> Option<String> {
        error
            .context()
            .find(|(key, _)| *key == "location")
            .map(|(_, value)| value)
    }

    const UNKNOWN_TABLE: &str = "[search.vector]\ndisabled = false\n";

    /// A refused user file is named by its place below the home folder.
    #[test]
    fn test_a_refused_user_file_names_it_below_home() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        fs::create_dir(home.path().join(".rift"))?;
        fs::write(home.path().join(".rift/config.toml"), UNKNOWN_TABLE)?;
        let error = change(&disable(true), root.path(), Some(home.path()), || {})
            .expect_err("the unknown table is refused");
        assert_eq!(
            refused_location(&error).as_deref(),
            Some("~/.rift/config.toml:1:9")
        );
        Ok(())
    }

    /// A refused `--path` file is named below the folder as given.
    #[test]
    fn test_a_refused_path_file_names_it_below_its_folder() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("sub"))?;
        fs::write(root.path().join("sub/rift.toml"), UNKNOWN_TABLE)?;
        let command = ConfigCommand::Set {
            property: "telemetry.disabled".to_owned(),
            value: "true".to_owned(),
            user: false,
            path: Some(PathBuf::from("sub")),
            no_restart: false,
        };
        let error =
            change(&command, root.path(), None, || {}).expect_err("the unknown table is refused");
        assert_eq!(
            refused_location(&error).as_deref(),
            Some("sub/rift.toml:1:9")
        );
        Ok(())
    }

    #[test]
    fn test_project_folder_below_the_current_folder_names_the_written_file_once() {
        let file =
            project_folder(Path::new("."), Path::new("./a/./b")).join(WORKSPACE_CONFIGURATION_FILE);
        let expected: PathBuf = [".", "a", "b", WORKSPACE_CONFIGURATION_FILE]
            .iter()
            .collect();
        assert_eq!(file, expected);
    }

    #[test]
    fn test_user_config_creates_parent_and_preserves_false_as_local_choice()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let command = disable(true);
        let Change::Written(Written { path, .. }) =
            change(&command, root.path(), Some(home.path()), || {})?
        else {
            panic!("set must return the written path");
        };
        let folder = fs::canonicalize(home.path().join(".rift"))?;
        assert_eq!(
            path,
            rift_core::without_verbatim_prefix(&folder.join("config.toml"))
        );
        assert_eq!(fs::read_dir(home.path().join(".rift"))?.count(), 1);
        assert!(!root.path().join("rift.toml").exists());
        set_disabled(&path, false)?;
        assert!(fs::read_to_string(path)?.contains("disabled = false"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_config_write_refuses_a_symbolic_link_without_replacing_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target.toml");
        let path = root.path().join("rift.toml");
        fs::write(&target, "# unchanged\n")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(set_disabled(&path, true).is_err());
        assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target)?, "# unchanged\n");
        Ok(())
    }

    #[test]
    fn test_config_edit_preserves_other_values_comments_and_inline_tables() {
        for original in [
            "# source\n[source]\nrespect_gitignore = false # keep\n\n[telemetry]\ndisabled = false # choice\n",
            "telemetry = { disabled = false } # choice\n[source]\nrespect_gitignore = false # keep\n",
            "telemetry.disabled = false # choice\n[source]\nrespect_gitignore = false # keep\n",
        ] {
            let changed = splice(original, true).expect("valid config");
            assert!(changed.contains("respect_gitignore = false # keep"));
            assert!(changed.contains("# choice"));
            assert!(changed.contains("disabled = true"));
        }
    }

    #[test]
    fn test_config_edit_preserves_line_endings_order_and_missing_trailing_newline() {
        for ending in ["\n", "\r\n"] {
            let original = format!(
                "# keep{ending}[telemetry]{ending}disabled = false # choice{ending}[source]{ending}respect_gitignore = false"
            );
            let changed = splice(&original, true).expect("accepted TOML");
            assert_eq!(
                changed,
                original.replacen("disabled = false", "disabled = true", 1)
            );
        }
    }

    /// Each line of the excerpt is indented, so a line of the file cannot pass for one that
    /// Rift writes, and a hidden character stays an escape.
    #[test]
    fn a_syntax_error_of_a_toml_file_shows_the_line_and_its_mark() {
        let raw = "[source]\n\tinclude\u{202e} = []\r\n";
        let error = Document::parse(raw).expect_err("the document does not parse");
        let refused = super::unparsable(Path::new("rift.toml"), "source.include", &error);
        assert!(!refused.to_string().contains('\n'), "{refused}");
        let causes = rift_error::causes(&refused);
        let [cause] = causes.as_slice() else {
            panic!("the syntax error is the one cause: {causes:?}");
        };
        let mut lines = cause.lines();
        assert!(
            lines
                .next()
                .is_some_and(|line| line.starts_with("TOML syntax is invalid: ")),
            "{cause}"
        );
        assert!(lines.clone().all(|line| line.starts_with("  ")), "{cause}");
        assert!(
            lines
                .clone()
                .any(|line| line.contains(" |  include\\u{202e} = [")),
            "{cause}"
        );
        assert!(
            lines.any(|line| line.trim_start().starts_with('|') && line.contains('^')),
            "{cause}"
        );
        assert!(!cause.contains(['\r', '\t', '\u{202e}']), "{cause}");
    }

    #[test]
    fn test_config_edit_keeps_interleaved_dotted_keys_and_adds_missing_setting() {
        let original = "source.respect_gitignore = false\nserver.limits.cpu = 4\nsource.excludes = ['skip']\ntelemetry.disabled = false";
        assert_eq!(
            splice(original, true).expect("accepted document"),
            original.replacen("disabled = false", "disabled = true", 1)
        );
        for original in [
            "[telemetry] # choice",
            "telemetry = {} # choice",
            "[telemetry.child]\nvalue = true\n",
            "telemetry.other = true\n",
        ] {
            let changed = splice(original, true).expect("accepted table");
            let accepted = Document::parse(changed.as_str()).expect("valid rendered TOML");
            assert_eq!(
                accepted
                    .as_table()
                    .get("telemetry")
                    .and_then(Item::as_table_like)
                    .and_then(|table| table.get("disabled"))
                    .and_then(Item::as_bool),
                Some(true),
                "original={original:?}; changed={changed:?}"
            );
            assert!(changed.contains("# choice") || !original.contains("# choice"));
        }
    }

    #[test]
    fn test_table_replacement_keeps_its_leading_comment() -> Result<(), RiftError> {
        let raw = "[source]\nrespect_gitignore = false # source\n\n# rust server: keep\n[languages.rust.lsp]\ncommand = ['old-server']\n";
        let keys = ["languages", "rust", "lsp"].map(str::to_owned);
        let value = "{ package_manager = 'cargo' }"
            .parse::<Value>()
            .expect("inline table");
        let rendered = edit(Path::new("rift.toml"), raw, &keys, value, Target::User)?;
        assert!(
            rendered.starts_with("[source]\nrespect_gitignore = false # source\n"),
            "{rendered}"
        );
        assert!(rendered.contains("# rust server: keep\n"), "{rendered}");
        assert!(!rendered.contains("old-server"), "{rendered}");
        assert!(rendered.contains("package_manager = 'cargo'"), "{rendered}");
        Ok(())
    }

    #[test]
    fn test_config_edit_refuses_malformed_wrong_types_and_oversized_documents() {
        for raw in [
            "[broken",
            "telemetry = 1",
            "[source]\nrespect_gitignore = 'yes'",
        ] {
            assert!(edit_disabled(raw, true).is_err());
        }
        assert!(edit_disabled(&"x".repeat(256 * 1024 + 1), true).is_err());
    }

    #[test]
    fn test_config_insertion_preserves_headers_and_missing_final_newline() {
        for ending in ["\n", "\r\n"] {
            let header = format!("[telemetry] # retained{ending}");
            assert_eq!(
                splice(&header, true).expect("accepted table"),
                format!("{header}disabled = true{ending}")
            );
            let original = format!("# retained{ending}[source]{ending}respect_gitignore = false");
            assert_eq!(
                splice(&original, true).expect("accepted document"),
                format!("{original}{ending}[telemetry]{ending}disabled = true{ending}")
            );
        }
    }

    #[test]
    fn test_config_write_refusals_preserve_existing_files() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("rift.toml");
        let limit = usize::try_from(CONFIGURATION_FILE_BYTES_MAX)?;
        let original = format!("#{}", "x".repeat(limit - 1));
        fs::write(&path, &original)?;
        assert!(set_disabled(&path, true).is_err());
        assert_eq!(fs::read_to_string(&path)?, original);
        assert!(set_disabled(&path.join("config.toml"), true).is_err());
        assert_eq!(fs::read_to_string(&path)?, original);
        Ok(())
    }

    #[test]
    fn test_config_updates_preserve_every_unrelated_byte() {
        let cases = [
            "# disabled = false stays in this comment\ntelemetry.'disabled' = false # change only this value\nsource.excludes = ['# keep', 'disabled = false']\n",
            "telemetry = { # table comment\n  disabled = false, # setting comment\n  keep = { x = 1_000, y = 'literal # text' },\n} # after table\n[source] # table order\nrespect_gitignore = true",
            "# header\n[telemetry] # table comment\n\n'disabled'\t=\tfalse # setting comment\n[source]\nexcludes = [\n  'keep', # array comment\n]\n",
        ];
        for raw in cases {
            for ending in ["\n", "\r\n"] {
                let original = raw.replace('\n', ending);
                let target = if original.contains("telemetry.'disabled' = false") {
                    "telemetry.'disabled' = false"
                } else if original.contains("'disabled'\t=\tfalse") {
                    "'disabled'\t=\tfalse"
                } else {
                    "  disabled = false"
                };
                let expected = original.replacen(target, &target.replace("false", "true"), 1);
                assert_eq!(
                    splice(&original, true).expect("accepted document"),
                    expected
                );
            }
        }
    }

    #[test]
    fn test_missing_inline_setting_keeps_comments_dotted_order_and_values() {
        let cases = [
            (
                "telemetry={} # empty\n",
                "telemetry={ disabled = true } # empty\n",
            ),
            (
                "telemetry = { # empty table comment\n} # after\n",
                "telemetry = { disabled = true # empty table comment\n} # after\n",
            ),
            (
                "telemetry = { z.b = 1, keep = '# literal', z.a = [1, 2], } # after",
                "telemetry = { disabled = true, z.b = 1, keep = '# literal', z.a = [1, 2], } # after",
            ),
            (
                "telemetry = {\n  # existing key comment\n  keep = { x = 1_000, y = 'literal # text' },\n} # after table\n[source]\nrespect_gitignore = true\n",
                "telemetry = { disabled = true,\n  # existing key comment\n  keep = { x = 1_000, y = 'literal # text' },\n} # after table\n[source]\nrespect_gitignore = true\n",
            ),
        ];
        for (original, expected) in cases {
            for ending in ["\n", "\r\n"] {
                assert_eq!(
                    splice(&original.replace('\n', ending), true).expect("accepted document"),
                    expected.replace('\n', ending)
                );
            }
        }
    }
}
