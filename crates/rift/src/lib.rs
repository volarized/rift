//! Rift CLI: the command tree and the process the `rift` executable runs.

mod config;
mod configure;
mod index;
mod mcp;
mod progress;
pub mod reference;
mod server;
mod skill;
mod style;
mod update;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgMatches, Command, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use rift_mcp::McpErrorExt as _;
use rift_tracing::{StderrAudience, StderrPolicy, TracingRuntime};
use style::{ColorChoice, Format, Glyph, Output, OutputStyle, Role, StatusLine, Stream, Verbosity};

/// The checkout this binary was built from, as `build.rs` recorded it. Every server and
/// proxy this binary runs names its build through it.
const BUILD_CHECKOUT: rift_mcp::BuildCheckout =
    rift_mcp::BuildCheckout::recorded(env!("RIFT_BUILD_COMMIT"), env!("RIFT_BUILD_DIRTY"));

#[derive(Debug, Parser)]
#[command(
    name = "rift",
    version = env!("CARGO_PKG_VERSION"),
    about = "Codebase intelligence layer"
)]
struct Cli {
    /// When to color output: `auto` follows the terminal, `NO_COLOR`, and `CLICOLOR_FORCE`.
    #[arg(long, global = true, value_enum, default_value_t = ColorChoice::Auto, value_name = "WHEN")]
    color: ColorChoice,
    /// Print one JSON document instead of status lines.
    #[arg(long, global = true)]
    json: bool,
    /// Print the outcome's last line and errors only.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,
    /// Print detail lines, and debug records on stderr unless `RUST_LOG` is set.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    #[command(name = "__python-engine", hide = true)]
    PythonEngine,
    /// Set this project's or the user's configuration.
    Config {
        #[command(subcommand)]
        command: config::ConfigCommand,
    },
    /// Serve agents over stdio MCP by proxying this workspace's rift server.
    #[command(args_conflicts_with_subcommands = true)]
    Mcp {
        #[command(subcommand)]
        command: Option<mcp::McpCommand>,
        /// Forwards text and structured tool answers with `all`, and text alone with `text`.
        #[arg(long, value_enum, default_value_t = mcp::OutputMode::Text, value_name = "MODE")]
        output: mcp::OutputMode,
        /// Adds a project for this connection as `name=path`, replacing a saved `[projects]`
        /// entry of the same name.
        #[arg(long = "project", value_name = "NAME=PATH")]
        projects: Vec<String>,
    },
    /// Build and inspect the local workspace index.
    Index {
        #[command(subcommand)]
        command: index::IndexCommand,
    },
    /// Manage this workspace's HTTP MCP server.
    Server {
        #[command(subcommand)]
        command: server::ServerCommand,
    },
    /// Replace current Rift binary with latest official release.
    Update,
    /// Write the Rift skill or MCP server entry where coding agents read them.
    Configure {
        #[command(subcommand)]
        command: configure::ConfigureCommand,
    },
    /// Delete the backup binary left behind by a Windows self-update.
    ///
    /// Windows cannot delete a running executable, so after replacement the
    /// updater spawns the new binary as a detached cleanup child that retries
    /// deleting the renamed old binary until the parent process releases it.
    /// The name must match `CLEANUP_SUBCOMMAND` in `update.rs`.
    #[cfg(windows)]
    #[command(name = "__cleanup-update", hide = true)]
    __CleanupUpdate { parent_pid: u32 },
}

impl CliCommand {
    /// Whether this is `rift mcp hook`, whose output Claude Code reads.
    const fn is_hook(&self) -> bool {
        matches!(
            self,
            Self::Mcp {
                command: Some(mcp::McpCommand::Hook),
                ..
            }
        )
    }

    /// The action printed before command dispatch, using the command tree's variants; none for
    /// `rift config set`, which prints its own once it knows the file changes.
    fn start_line(&self) -> Option<StatusLine> {
        let (glyph, text) = match self {
            Self::PythonEngine
            | Self::Config {
                command: config::ConfigCommand::Set { .. },
            } => return None,
            Self::Config {
                command: config::ConfigCommand::Recommend,
            } => (Glyph::Info, "Checking configuration recommendations"),
            Self::Mcp { .. } => (Glyph::Start, "Starting the rift MCP proxy"),
            Self::Index { command } => match command {
                // A sync of worktrees opens with its own line, which names what builds.
                index::IndexCommand::Sync { worktrees, .. } if worktrees.names_worktrees() => {
                    return None;
                }
                index::IndexCommand::Sync { .. } => (Glyph::Data, "Syncing the index"),
                index::IndexCommand::Compact { .. } => (Glyph::Clean, "Compacting the index"),
                index::IndexCommand::Prune { .. } => {
                    (Glyph::Clean, "Pruning indexed Git revisions")
                }
                index::IndexCommand::Info { .. } => (Glyph::Info, "Reading index information"),
            },
            Self::Server { command } => match command {
                server::ServerCommand::Start { .. } => return Some(server::starting_line()),
                server::ServerCommand::Stop => (
                    Glyph::Stop,
                    "Stopping the rift server for this workspace...",
                ),
                server::ServerCommand::Restart => (
                    Glyph::Wait,
                    "Restarting the rift server for this workspace...",
                ),
                server::ServerCommand::List => (Glyph::Info, "Reading running rift servers"),
                server::ServerCommand::Status => (Glyph::Info, "Reading the rift server status"),
                server::ServerCommand::Logs { .. } => (Glyph::Info, "Reading the rift server logs"),
            },
            Self::Update => return Some(progress::checking_release()),
            Self::Configure { command } => match command {
                configure::ConfigureCommand::Skill { remove: true, .. } => {
                    (Glyph::Clean, "Removing the Rift skill")
                }
                configure::ConfigureCommand::Skill { remove: false, .. } => {
                    (Glyph::Write, "Writing the Rift skill")
                }
                configure::ConfigureCommand::Mcp { remove: true, .. } => {
                    (Glyph::Clean, "Removing the rift MCP server entry")
                }
                configure::ConfigureCommand::Mcp { remove: false, .. } => {
                    (Glyph::Write, "Writing the rift MCP server entry")
                }
            },
            #[cfg(windows)]
            Self::__CleanupUpdate { .. } => (Glyph::Clean, "Removing the backup binary"),
        };
        Some(StatusLine::new(glyph).text(text))
    }
}

impl Cli {
    /// The answer format the flags select.
    const fn format(&self) -> Format {
        if self.json {
            Format::Json
        } else {
            Format::Human
        }
    }

    /// The verbosity the flags select.
    const fn verbosity(&self) -> Verbosity {
        if self.quiet {
            Verbosity::Quiet
        } else if self.verbose {
            Verbosity::Verbose
        } else {
            Verbosity::Normal
        }
    }

    /// Whether this command reads the `rift-tracing` instruments it records while it runs: a
    /// foreground sync shows its counts, and a foreground server
    /// answers its status request from its own readings.
    const fn reads_counters(&self) -> bool {
        self.records_logs()
            || matches!(
                &self.command,
                Some(CliCommand::Index {
                    command: index::IndexCommand::Sync {
                        background: false,
                        ..
                    }
                })
            )
    }

    /// Whether this command owns the workspace server's log drain.
    const fn records_logs(&self) -> bool {
        matches!(
            &self.command,
            Some(CliCommand::Server {
                command: server::ServerCommand::Start {
                    foreground: true,
                    ..
                }
            })
        )
    }

    /// Who reads this command's standard error: the log of a foreground server, or the log an
    /// MCP client keeps of `rift mcp`, whose stdout carries the protocol; every other command
    /// prints its own progress and outcome on that terminal.
    const fn stderr_audience(&self) -> StderrAudience {
        match &self.command {
            Some(
                CliCommand::Mcp { .. }
                | CliCommand::Server {
                    command:
                        server::ServerCommand::Start {
                            foreground: true, ..
                        },
                },
            ) => StderrAudience::ServerLog,
            _ => StderrAudience::Command,
        }
    }

    /// Whether this command serves in this process.
    const fn serves_foreground(&self) -> bool {
        matches!(
            &self.command,
            Some(CliCommand::Server {
                command: server::ServerCommand::Start {
                    foreground: true,
                    ..
                }
            })
        )
    }
}

/// The folder whose `[logs]` table sets this process's capture, sampling, and retention.
///
/// One process serves every worktree of a Git repository and holds one runtime, so its
/// process-wide `[logs]` values come from the root that supplies its `[server]` table, the
/// main worktree. Every other command, and a server outside Git, reads `start`.
fn logs_root(cli: &Cli, start: &Path) -> PathBuf {
    if !cli.serves_foreground() {
        return start.to_path_buf();
    }
    rift_mcp::repository::repository_serving(start)
        .map_or_else(|| start.to_path_buf(), |serving| serving.authority_root)
}

#[cfg(test)]
fn cli_command() -> Command {
    command()
}

/// The command tree as `rift` parses and prints it: help styled by role, and each top-level
/// command's description led by its help glyph.
#[must_use]
pub fn command() -> Command {
    let command = Cli::command().styles(style::help_styles());
    style::HELP_GLYPHS
        .iter()
        .fold(command, |command, (name, glyph)| {
            command.mut_subcommand(name, |subcommand| {
                let about = subcommand
                    .get_about()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                subcommand.about(format!("{glyph} {about}"))
            })
        })
}

/// The command path below `rift` the matches name, such as `server status`; empty for
/// `rift` alone.
fn command_path(matches: &ArgMatches) -> String {
    let mut path = Vec::new();
    let mut current = matches;
    while let Some((name, next)) = current.subcommand() {
        path.push(name);
        current = next;
    }
    path.join(" ")
}

/// Parses the process arguments; clap prints a refusal and exits 2.
fn parse() -> (Cli, String) {
    let matches = command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    if cli.json && matches!(cli.command, Some(CliCommand::Mcp { .. })) {
        command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "`--json` does not apply to `rift mcp`; `--output` selects its answer format",
            )
            .exit();
    }
    (cli, command_path(&matches))
}

/// The process status a foreground server leaves with when its serving ended cleanly.
const SERVED_EXIT_STATUS: i32 = 0;
/// The process status a foreground server leaves with when its serving failed.
const FAILED_EXIT_STATUS: i32 = 1;

/// Runs the `rift` process: parses the arguments, runs the command, and prints its
/// outcome or its error.
#[must_use]
pub fn run_process() -> ExitCode {
    let (cli, path) = parse();
    if matches!(cli.command, Some(CliCommand::PythonEngine)) {
        return match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                runtime.block_on(rift_server::serve_python_engine(|_| {}));
                ExitCode::SUCCESS
            }
            Err(_) => ExitCode::FAILURE,
        };
    }
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if cli.serves_foreground() {
        let root = Path::new(".");
        let limits = rift_mcp::repository::repository_serving(root).map_or_else(
            || {
                rift_server::load_configuration(root)
                    .map(|configuration| configuration.server.limits)
                    .unwrap_or_default()
            },
            |serving| serving.server.limits,
        );
        let cpu = usize::try_from(limits.cpu).unwrap_or(1);
        builder.worker_threads(cpu).max_blocking_threads(cpu);
    }
    match builder.enable_all().build() {
        Ok(runtime) => runtime.block_on(Box::pin(run_command(cli, path))),
        Err(error) => {
            eprintln!("rift: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run_command(cli: Cli, path: String) -> ExitCode {
    let output = Output::of_process(cli.color, cli.format(), cli.verbosity());
    // The hook's stdout and stderr belong to Claude Code, which reads its answer alone.
    if let Some(line) = cli
        .command
        .as_ref()
        .filter(|command| !command.is_hook())
        .and_then(CliCommand::start_line)
    {
        output.start_line(&line);
    }
    // Validate before a foreground server leaves the selected worktree and
    // before server log records can follow the JSON refusal on stderr.
    if matches!(
        &cli.command,
        Some(CliCommand::Server {
            command: server::ServerCommand::Start { .. }
        })
    ) && let Err(error) = server::validate_start(Path::new("."))
    {
        report_error(&output, &path, &CliError::Server(error));
        return ExitCode::FAILURE;
    }
    let serves = cli.records_logs();
    let logs = serves.then(|| rift_mcp::logs_configuration(&logs_root(&cli, Path::new("."))));
    let mut tracing_builder = tracing_builder(serves, cli.stderr_audience(), logs.as_ref())
        .stderr_color(output.stderr.color)
        .stderr_verbose(cli.verbose)
        .stderr_writer(style::RecordStderr::new);
    if cli.reads_counters() {
        tracing_builder = tracing_builder.readings();
    }
    // The process installs once; a refusal means something installed tracing before it, and
    // that installation stays in place while the process reports the refusal and leaves.
    let (tracing_runtime, drain) = match tracing_builder.install() {
        Ok(installed) => installed,
        Err(error) => {
            eprintln!("rift: {error}");
            return ExitCode::FAILURE;
        }
    };
    let retention_records = logs.map_or(0, |logs| logs.retention_records);
    let export = tracing_runtime.export();
    let readings = tracing_runtime.readings();
    let held = style::HeldRecords::new(output);
    let running = run(cli, output, drain, retention_records, export, readings);
    let ran = Box::pin(running).await;
    drop(held);
    let succeeded = match ran {
        Ok(outcome) => {
            if let Some(outcome) = outcome {
                report(&output, &path, &outcome);
            }
            true
        }
        Err(error) => {
            report_error(&output, &path, &error);
            false
        }
    };
    if serves {
        // A foreground server's index build, a lane's pass, or a lexical transaction can
        // still be running when serving ends. Returning would drop the runtime, and that
        // drop waits for every `spawn_blocking` task to return and for every running task
        // to yield, which nothing can cancel; the server's outcome is already printed, its
        // log drain stopped, and its lock document retired, so the process leaves here.
        //
        // Both steps are recorded before exit: the tracing shutdown, then the exit with
        // its status. A process the operating system keeps after the exit record, such as
        // Windows waiting for a database thread's pending file flush to complete, shows as
        // the time between that record and the close of its stderr.
        let status = if succeeded {
            SERVED_EXIT_STATUS
        } else {
            FAILED_EXIT_STATUS
        };
        let deadline = tokio::time::Instant::now() + rift_tracing::OTLP_SHUTDOWN_TIMEOUT;
        let _ = rift_mcp::stop_stage("tracing shutdown", deadline, async {
            let _ = tracing_runtime.shutdown().await;
            Ok::<(), rift_error::RiftError>(())
        })
        .await;
        rift_tracing::info!(
            component = "mcp",
            operation = "server.stop",
            stage = "process exit",
            status,
            "process exits"
        );
        std::process::exit(status);
    }
    // Flushes buffered spans and metric points before the process returns, which drops
    // every other local first.
    let _ = tracing_runtime.shutdown().await;
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug)]
enum CliError {
    Config(rift_error::RiftError),
    Index(rift_error::RiftError),
    Mcp(rift_mcp::McpFailure),
    Server(rift_error::RiftError),
    Update(rift_error::RiftError),
    Configure(rift_error::RiftError),
}

impl CliError {
    /// Returns stable command code for operator output.
    fn code(&self) -> String {
        match self {
            Self::Mcp(error) => error.wire_code(),
            Self::Config(error)
            | Self::Index(error)
            | Self::Update(error)
            | Self::Server(error)
            | Self::Configure(error) => cli_code(error),
        }
    }

    /// The registry slug the failure carries.
    fn slug(&self) -> String {
        match self {
            Self::Mcp(error) => error.slug().as_str().to_owned(),
            Self::Config(error)
            | Self::Index(error)
            | Self::Update(error)
            | Self::Server(error)
            | Self::Configure(error) => error.slug().as_str().to_owned(),
        }
    }

    /// The failure headline, its bounded cause chain, and the registry code and action.
    /// A pipe or a terminal without glyph support reads ASCII branches and `[error]`.
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        let error = self.registered();
        if let Some(problem) = ConfigurationProblem::read(error) {
            return problem.lines(style);
        }
        let diagnostics = index_diagnostics(error);
        // A worktree the repository does not have is answered as the CLI reference shows: the
        // refusal and the list of worktrees, with no code and no hint.
        if error.slug() == rift_error::errors::cli::index_worktree_unknown::SLUG {
            return format!("error: {}", error.detail())
                .lines()
                .map(|line| StatusLine::bare().plain(line))
                .collect();
        }
        let glyphs = style.terminal && style.glyphs;
        let color = style.terminal && style.color;
        let headline = if glyphs {
            format!("× {}", error.detail())
        } else {
            format!("[{}] {}", Glyph::Error.name(), error.detail())
        };
        let mut lines = vec![
            if color {
                StatusLine::bare().styled(Role::Failure, headline)
            } else {
                StatusLine::bare().plain(headline)
            }
            .hanging_indent(if glyphs { 2 } else { 8 }),
        ];
        let causes = if diagnostics.is_empty() {
            rift_error::causes(self)
        } else {
            for diagnostic in diagnostics {
                lines.extend(diagnostic.lines(style));
            }
            Vec::new()
        };
        for (index, cause) in causes.iter().enumerate() {
            let last = index + 1 == causes.len();
            let branch = match (glyphs, last) {
                (true, false) => "├─▶",
                (true, true) => "╰─▶",
                (false, false) => "|->",
                (false, true) => "`->",
            };
            for (row, text) in cause.split('\n').enumerate() {
                let lead = if row == 0 { branch } else { "   " };
                lines.push(
                    StatusLine::bare()
                        .plain(format!("{lead} {text}"))
                        .hanging_indent(4),
                );
            }
        }
        lines.push(StatusLine::bare());
        lines.push(StatusLine::bare().plain(format!("    code: {}", self.code())));
        if style.verbosity == Verbosity::Verbose {
            lines.push(StatusLine::bare().plain(format!("    slug: {}", self.slug())));
        }
        let action = error.visible_action();
        if !action.is_empty() {
            let hint = format!("hint: {action}");
            lines.push(if color {
                StatusLine::bare().plain("    ").styled(Role::Success, hint)
            } else {
                StatusLine::bare().plain(format!("    {hint}"))
            });
        }
        lines
            .into_iter()
            .flat_map(|line| line.wrapped(style.width.filter(|_| style.terminal)))
            .collect()
    }

    /// The registered failure, including its detail and suggested action.
    fn registered(&self) -> &rift_error::RiftError {
        match self {
            Self::Mcp(error) => error.registered(),
            Self::Config(error)
            | Self::Index(error)
            | Self::Server(error)
            | Self::Update(error)
            | Self::Configure(error) => error,
        }
    }

    /// The plain form a pipe reads, with its line endings.
    #[cfg(test)]
    fn rendered(&self) -> String {
        style::rendered(&self.lines(OutputStyle::plain()), OutputStyle::plain())
    }

    /// The failure as the one JSON document `--json` writes to stderr.
    fn document(&self, path: &str) -> ErrorDocument {
        let configuration = ConfigurationProblem::read(self.registered());
        let diagnostics = index_diagnostics(self.registered());
        ErrorDocument {
            command: path.to_owned(),
            error: ErrorFields {
                code: self.code(),
                slug: self.slug(),
                message: configuration
                    .as_ref()
                    .map_or_else(|| self.to_string(), ConfigurationProblem::headline),
                causes: if diagnostics.is_empty() {
                    rift_error::causes(self)
                } else {
                    Vec::new()
                },
                configuration,
                diagnostics,
            },
        }
    }
}

/// The document `--json` writes to stderr when a command fails.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct ErrorDocument {
    /// The command path below `rift`, such as `server stop`.
    command: String,
    error: ErrorFields,
}

/// What failed, as the error registry names it.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct ErrorFields {
    /// The command code the `code:` line prints.
    code: String,
    /// The registry slug.
    slug: String,
    /// The registry message with its evidence.
    message: String,
    /// Each cause below the failure, outermost first.
    causes: Vec<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    configuration: Option<ConfigurationProblem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<ConfigurationProblem>,
}

/// The configuration fields shared by a single refusal and an index summary.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct ConfigurationProblem {
    path: String,
    revision: Option<String>,
    line: usize,
    column: usize,
    key: Option<String>,
    accepted: Vec<String>,
    problem: String,
    hint: String,
    #[serde(skip)]
    excerpt: Vec<(usize, String)>,
}

impl ConfigurationProblem {
    fn read(error: &rift_error::RiftError) -> Option<Self> {
        let failure = rift_protocol::lock::ConfigurationFailure::read(error)?;
        Some(Self {
            path: failure.path,
            revision: failure.revision,
            line: failure.diagnostic.line,
            column: failure.diagnostic.column,
            key: failure.key,
            accepted: failure.accepted.map_or_else(Vec::new, |list| {
                list.split(", ").map(str::to_owned).collect()
            }),
            problem: failure.diagnostic.problem,
            hint: failure.remedy,
            excerpt: failure.diagnostic.lines,
        })
    }

    fn location(&self) -> String {
        let mut place = format!(
            "{}:{}:{}",
            rift_core::visible(&self.path),
            self.line,
            self.column
        );
        if let Some(revision) = &self.revision {
            place.push_str(" at ");
            place.push_str(revision);
        }
        place
    }

    fn headline(&self) -> String {
        let key = self.key.as_deref().map_or_else(String::new, |name| {
            format!("{} - ", rift_core::visible(name))
        });
        format!(
            "{} - {key}{}",
            self.location(),
            rift_core::visible(&self.problem)
        )
    }

    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        use unicode_width::UnicodeWidthStr as _;
        let color = style.terminal && style.color;
        let glyph = if style.terminal && style.glyphs {
            "×"
        } else {
            "[error]"
        };
        let headline = format!("{glyph} {}", self.headline());
        let mut lines = vec![if color {
            StatusLine::bare().styled(Role::Failure, headline)
        } else {
            StatusLine::bare().plain(headline)
        }];
        for (number, text) in &self.excerpt {
            let prefix = format!("    {number} | ");
            lines.push(StatusLine::bare().plain(format!("{prefix}{}", rift_core::visible(text))));
            if *number == self.line {
                let start = text
                    .char_indices()
                    .nth(self.column - 1)
                    .map_or(text.len(), |(i, _)| i);
                let key = self.key.as_deref().and_then(|path| path.rsplit('.').next());
                let (at, width) = key
                    .and_then(|key| {
                        // An unknown key has its own parser span. For a wrong
                        // value the span starts after the assignment instead.
                        let offset = if text[start..].starts_with(key) {
                            start
                        } else {
                            let (name, _) = text[..start].rsplit_once('=')?;
                            name.rfind(key)?
                        };
                        Some((offset, key.width().max(1)))
                    })
                    .unwrap_or((start, 1));
                let padding = prefix.len() + rift_core::visible(&text[..at]).width();
                lines.push(StatusLine::bare().plain(format!(
                    "{}{}",
                    " ".repeat(padding),
                    "^".repeat(width)
                )));
            }
        }
        lines.push(StatusLine::bare().plain("    code: configuration_invalid"));
        if style.verbosity == Verbosity::Verbose {
            lines.push(StatusLine::bare().plain("    slug: rift.core.configuration_malformed"));
            if !self.accepted.is_empty() {
                lines.push(
                    StatusLine::bare().plain(format!("    accepted: {}", self.accepted.join(", "))),
                );
            }
        }
        let hint = format!("hint: {}", self.hint);
        lines.push(if color {
            StatusLine::bare().plain("    ").styled(Role::Success, hint)
        } else {
            StatusLine::bare().plain(format!("    {hint}"))
        });
        lines
            .into_iter()
            .flat_map(|line| line.wrapped(style.width.filter(|_| style.terminal)))
            .collect()
    }
}

fn index_diagnostics(error: &rift_error::RiftError) -> Vec<ConfigurationProblem> {
    error
        .fields()
        .iter()
        .filter_map(|field| match field.value() {
            rift_error::ErrorValue::Cause(cause) if field.key() == "configuration" => {
                ConfigurationProblem::read(cause)
            }
            _ => None,
        })
        .collect()
}

/// The help `rift` prints with no command, and the line that says where to start.
#[derive(Debug)]
struct HelpOutcome {
    /// The help with clap's styles as ANSI bytes; the writer strips them when color is off.
    help: String,
}

impl HelpOutcome {
    fn new() -> Self {
        Self {
            help: command().render_help().ansi().to_string(),
        }
    }
}

impl style::Report for HelpOutcome {
    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        let mut lines: Vec<StatusLine> = self
            .help
            .trim_end()
            .lines()
            .map(|line| StatusLine::bare().plain(line))
            .collect();
        lines.push(StatusLine::bare());
        lines.push(
            StatusLine::new(Glyph::Hint)
                .text("Start with ")
                .command("rift index sync --initial")
                .text(", then point your agent at ")
                .command("rift mcp")
                .text("."),
        );
        lines
    }

    fn json(&self) -> serde_json::Value {
        serde_json::to_value(HelpDocument::Help { help: plain_help() }).unwrap_or_default()
    }
}

/// The help as `--json` carries it: the command tree's own text, with no glyph and no
/// escape byte.
fn plain_help() -> String {
    Cli::command().render_help().to_string()
}

/// `rift --json` with no command.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum HelpDocument {
    /// The help text.
    Help { help: String },
}

/// Writes a completed command's outcome on stdout in the selected format.
fn report(output: &Output, path: &str, outcome: &CliOutcome) {
    match outcome {
        // `rift` with no command answers as `help` names it.
        CliOutcome::Help(outcome) => output.report("help", outcome),
        CliOutcome::Config(outcome) => output.report(path, outcome),
        CliOutcome::Index(outcome) => output.report(path, outcome),
        CliOutcome::Server(outcome) => output.report(path, outcome),
        CliOutcome::Update(run) => run.report(output, path),
        CliOutcome::Configure(outcome) => output.report(path, outcome),
    }
}

/// Writes a failed command's error on stderr in the selected format.
fn report_error(output: &Output, path: &str, error: &CliError) {
    match output.stderr.format {
        Format::Json => output.write_text(
            Stream::Stderr,
            &format!(
                "{}\n",
                serde_json::to_string(&error.document(path)).unwrap_or_default()
            ),
        ),
        Format::Human => output.write(Stream::Stderr, &error.lines(output.stderr)),
    }
}

fn cli_code(error: &rift_error::RiftError) -> String {
    match error.slug().as_str() {
        "rift.mcp.election_already_serving" => "election_already_serving",
        "rift.cli.config_hold_failed" => "config_hold_failed",
        "rift.cli.config_restart_failed" => "config_restart_failed",
        "rift.cli.index_compact_failed" => "index_compact_failed",
        "rift.cli.index_operation_incomplete" => "index_operation_incomplete",
        "rift.cli.index_sync_failed" => "index_sync_failed",
        "rift.cli.index_sync_served" => "index_sync_served",
        "rift.cli.index_worktree_limit" => "index_worktree_limit",
        "rift.cli.index_worktree_unknown" => "index_worktree_unknown",
        "rift.cli.server_already_serving" => "server_already_serving",
        "rift.cli.server_spawn_failed"
        | "rift.cli.server_start_exited"
        | "rift.cli.server_start_refused" => "server_start_failed",
        "rift.cli.server_start_timed_out" | "rift.cli.server_start_unpublished" => {
            "server_start_timed_out"
        }
        "rift.cli.server_election_unreleased"
        | "rift.cli.server_holder_unknown"
        | "rift.cli.server_stop_request_failed"
        | "rift.cli.server_stop_refused"
        | "rift.cli.server_stop_timed_out" => "server_stop_failed",
        "rift.cli.server_logs_unavailable" => "server_logs_unavailable",
        "rift.cli.configure_link_outside" => "configure_link_outside",
        "rift.cli.configure_mcp_agent_folder_missing" => "configure_mcp_agent_folder_missing",
        "rift.cli.configure_mcp_path_unsupported" => "configure_mcp_path_unsupported",
        "rift.cli.configure_mcp_unparsable" => "configure_mcp_unparsable",
        "rift.cli.configure_skill_remove_failed" => "configure_skill_remove_failed",
        "rift.cli.configure_skill_template_missing_tool" => "configure_skill_template_missing_tool",
        "rift.cli.configure_write_failed" => "configure_write_failed",
        "rift.cli.mcp_hook_io_failed" => "mcp_hook_io_failed",
        "rift.cli.update_binary_invalid" => "update_binary_invalid",
        "rift.cli.update_staging_failed" => "update_staging_failed",
        "rift.cli.update_version_invalid"
        | "rift.cli.update_release_tag_invalid"
        | "rift.cli.update_prerelease_unsupported"
        | "rift.cli.update_release_file_inspection_failed"
        | "rift.cli.update_release_file_not_regular"
        | "rift.cli.update_release_file_size_invalid"
        | "rift.cli.update_release_metadata_invalid" => "update_release_invalid",
        "rift.cli.update_checksum_mismatch"
        | "rift.cli.update_checksum_manifest_invalid"
        | "rift.cli.update_checksum_read_failed" => "update_checksum_mismatch",
        "rift.cli.update_download_failed" | "rift.cli.update_download_too_large" => {
            "update_download_failed"
        }
        "rift.cli.update_archive_file_inspection_failed"
        | "rift.cli.update_archive_file_not_regular"
        | "rift.cli.update_archive_file_size_invalid"
        | "rift.cli.update_archive_member_too_large"
        | "rift.cli.update_archive_contents_invalid"
        | "rift.cli.update_archive_extraction_failed" => "update_archive_invalid",
        "rift.cli.update_publish_copy_failed"
        | "rift.cli.update_publish_pending_cleanup"
        | "rift.cli.update_publish_parent_missing"
        | "rift.cli.update_publish_failed" => "update_publish_failed",
        "rift.cli.update_rollback_failed" | "rift.cli.update_rollback_cleanup_failed" => {
            "update_rollback_failed"
        }
        _ => {
            return rift_mcp::wire_code_for_error(error)
                .unwrap_or_else(|| error.slug().as_str().to_owned());
        }
    }
    .to_owned()
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mcp(error) => error.fmt(formatter),
            Self::Config(error)
            | Self::Index(error)
            | Self::Server(error)
            | Self::Update(error)
            | Self::Configure(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mcp(error) => Some(error),
            Self::Config(error)
            | Self::Index(error)
            | Self::Server(error)
            | Self::Update(error)
            | Self::Configure(error) => Some(error),
        }
    }
}

/// What a completed command prints.
#[derive(Debug)]
enum CliOutcome {
    /// `rift` with no command: the help and where to start.
    Help(HelpOutcome),
    Config(config::ConfigOutcome),
    Index(index::IndexOutcome),
    Server(server::ServerOutcome),
    Update(update::UpdateRun),
    Configure(configure::ConfigureOutcome),
}

/// Applies the accepted process-wide log table before any startup record is emitted.
fn tracing_builder(
    serves: bool,
    audience: StderrAudience,
    logs: Option<&rift_protocol::configuration::LogsConfiguration>,
) -> rift_tracing::TracingRuntimeBuilder {
    let builder = TracingRuntime::builder(audience).stderr(StderrPolicy::of_process(serves));
    let Some(logs) = logs else {
        return builder;
    };
    builder
        .capture(&logs.capture)
        .queue_records(
            usize::try_from(logs.queue_records).expect("accepted logs.queue_records fits usize"),
        )
        .flush_interval(Duration::from_millis(logs.flush_interval.milliseconds()))
        .retry_interval(Duration::from_millis(logs.retry_interval.milliseconds()))
        .cardinality_limit(
            u32::try_from(logs.cardinality_limit)
                .expect("accepted logs.cardinality_limit fits u32"),
        )
        .stall_delay(Duration::from_millis(logs.stall_delay.milliseconds()))
        .stderr_limit(logs.stderr_limit.bytes())
}

async fn run(
    cli: Cli,
    output: Output,
    drain: Option<rift_tracing::LogDrain>,
    retention_records: u64,
    export: rift_tracing::OtlpExport,
    readings: Option<rift_tracing::Readings>,
) -> Result<Option<CliOutcome>, CliError> {
    match cli.command {
        Some(CliCommand::PythonEngine) => {
            rift_server::serve_python_engine(|_| {}).await;
            Ok(None)
        }
        None => Ok(Some(CliOutcome::Help(HelpOutcome::new()))),
        Some(CliCommand::Config { command }) => {
            config::run(command, PathBuf::from("."), std::env::home_dir(), output)
                .await
                .map(CliOutcome::Config)
                .map(Some)
                .map_err(CliError::Config)
        }
        Some(CliCommand::Mcp {
            command: Some(mcp::McpCommand::Hook),
            ..
        }) => {
            // The hook belongs to what `rift configure mcp` installs, so its failure reports
            // as one of that command's.
            mcp::run_hook(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|source| {
                CliError::Configure(
                    rift_error::errors::cli::mcp_hook_io_failed()
                        .source(source)
                        .error(),
                )
            })?;
            Ok(None)
        }
        Some(CliCommand::Mcp {
            command: None,
            output,
            projects,
        }) => {
            rift_mcp::serve_proxy(
                Path::new("."),
                BUILD_CHECKOUT,
                output.into(),
                &projects,
                std::env::home_dir().as_deref(),
            )
            .await
            .map_err(|error| CliError::Mcp(error.mcp()))?;
            Ok(None)
        }
        Some(CliCommand::Index { command }) => index::run(command, &output, readings)
            .await
            .map(CliOutcome::Index)
            .map(Some)
            .map_err(CliError::Index),
        Some(CliCommand::Server { command }) => Box::pin(server::run(
            command,
            drain,
            retention_records,
            export,
            &output,
        ))
        .await
        .map(|outcome| outcome.map(CliOutcome::Server))
        .map_err(CliError::Server),
        Some(CliCommand::Update) => update::update(&output)
            .await
            .map(CliOutcome::Update)
            .map(Some)
            .map_err(CliError::Update),
        Some(CliCommand::Configure { command }) => configure::run(command)
            .map(CliOutcome::Configure)
            .map(Some)
            .map_err(CliError::Configure),
        #[cfg(windows)]
        Some(CliCommand::__CleanupUpdate { parent_pid }) => {
            let _ = parent_pid;
            update::cleanup_replaced_binary().map_err(CliError::Update)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::{Cli, CliCommand, CliError, cli_code, cli_command, mcp};
    use clap::Parser;

    #[test]
    fn index_election_refusal_prints_its_registered_code_and_action() {
        let error = CliError::Index(rift_error::errors::mcp::election_already_serving().error());
        assert_eq!(
            error.rendered(),
            "[error] another process already serves this workspace\n\n    code: election_already_serving\n    hint: connect to the serving process or stop it before starting another\n"
        );
    }

    /// A foreground server and `rift mcp` write a log on stderr; every other command writes
    /// its own lines on the operator's terminal.
    #[test]
    fn only_a_foreground_server_and_the_mcp_proxy_write_a_server_log() {
        use rift_tracing::StderrAudience::{Command, ServerLog};
        for (arguments, audience) in [
            (&["rift", "mcp"][..], ServerLog),
            (&["rift", "server", "start", "--foreground"], ServerLog),
            (&["rift", "server", "start"], Command),
            (&["rift", "server", "restart"], Command),
            (&["rift", "server", "logs"], Command),
            (&["rift"], Command),
        ] {
            let cli = Cli::try_parse_from(arguments).expect("the arguments parse");
            assert_eq!(cli.stderr_audience(), audience, "{arguments:?}");
        }
    }

    #[test]
    fn version_prints_the_package_version_alone() {
        let printed = Cli::try_parse_from(["rift", "--version"])
            .expect_err("--version prints and exits")
            .to_string();
        assert_eq!(printed.trim(), concat!("rift ", env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn accepted_log_configuration_bounds_the_startup_queue() {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("rift.toml"),
            concat!(
                "[logs]\nqueue_records = 1\ncapture = \"rift=info\"\n",
                "flush_interval = \"17ms\"\nretry_interval = \"19ms\"\n",
                "cardinality_limit = 2\n",
            ),
        )
        .expect("log configuration");
        let logs = rift_mcp::logs_configuration(directory.path());
        assert_eq!(logs.queue_records, 1);
        assert_eq!(logs.flush_interval.milliseconds(), 17);
        assert_eq!(logs.retry_interval.milliseconds(), 19);
        assert_eq!(logs.cardinality_limit, 2);
        let (runtime, drain) =
            super::tracing_builder(true, rift_tracing::StderrAudience::ServerLog, Some(&logs))
                .install()
                .expect("runtime");
        let mut drain = drain.expect("capture returns a drain");
        rift_tracing::info!("filling the queue");
        rift_tracing::info!("filling the queue");
        assert_eq!(
            drain.lane().unwritten(),
            2,
            "one queued record and one loss"
        );
        assert_eq!(
            drain.queued_records().len(),
            1,
            "the accepted queue bound reaches startup capture"
        );
        drop(drain);
        runtime.shutdown().await.expect("runtime stops");
    }

    /// One git command in `root` with a fixed identity and signing off.
    fn git(root: &std::path::Path, arguments: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Rift Fixture",
                "-c",
                "user.email=fixture@rift.invalid",
            ])
            .args(arguments)
            .status()
            .expect("git must run");
        assert!(status.success(), "git {arguments:?} must succeed");
    }

    /// A linked worktree whose `[logs]` differs from the main worktree's: repository
    /// serving reads the main worktree's table, and a workspace start reads its own.
    #[test]
    fn repository_serving_reads_logs_from_the_main_worktree() {
        let main = tempfile::tempdir().expect("main worktree");
        git(main.path(), &["init", "-q"]);
        std::fs::write(main.path().join("lib.rs"), "pub fn beacon() {}\n").expect("source");
        git(main.path(), &["add", "lib.rs"]);
        git(main.path(), &["commit", "-qm", "add source"]);
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = linked_parent.path().join("linked");
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        std::fs::write(
            main.path().join("rift.toml"),
            "[logs]\nretention_records = 200\n",
        )
        .expect("main configuration");
        std::fs::write(
            linked.join("rift.toml"),
            "[logs]\nretention_records = 300\n",
        )
        .expect("linked configuration");

        let serving = Cli::try_parse_from(["rift", "server", "start", "--foreground"])
            .expect("foreground start parses");
        let root = super::logs_root(&serving, &linked);
        assert_eq!(
            root,
            std::fs::canonicalize(main.path()).expect("canonical main root")
        );
        assert_eq!(rift_mcp::logs_configuration(&root).retention_records, 200);

        let status = Cli::try_parse_from(["rift", "server", "status"]).expect("status parses");
        let root = super::logs_root(&status, &linked);
        assert_eq!(root, linked);
        assert_eq!(rift_mcp::logs_configuration(&root).retention_records, 300);
    }

    #[test]
    fn the_help_document_carries_no_glyph_and_no_escape() {
        use super::style::Report as _;

        let document = super::HelpOutcome::new().json();
        assert_eq!(document["outcome"], "help");
        let help = document["help"].as_str().expect("help text");
        assert!(help.contains("Usage: rift"), "{help}");
        assert!(help.is_ascii(), "{help}");
    }

    #[test]
    fn help_keeps_its_text_with_color_off() {
        let help = super::cli_command().render_help().to_string();
        assert_eq!(help.trim_end(), HELP);
    }

    /// `rift --help` with color off.
    const HELP: &str = concat!(
        "Codebase intelligence layer\n",
        "\n",
        "Usage: rift [OPTIONS] [COMMAND]\n",
        "\n",
        "Commands:\n",
        "  config     🔧 Set this project's or the user's configuration\n",
        "  mcp        🔌 Serve agents over stdio MCP by proxying this workspace's rift server\n",
        "  index      📚 Build and inspect the local workspace index\n",
        "  server     🌐 Manage this workspace's HTTP MCP server\n",
        "  update     🆕 Replace current Rift binary with latest official release\n",
        "  configure  🧩 Write the Rift skill or MCP server entry where coding agents read them\n",
        "  help       Print this message or the help of the given subcommand(s)\n",
        "\n",
        "Options:\n",
        "      --color <WHEN>  When to color output: `auto` follows the terminal, `NO_COLOR`, and `CLICOLOR_FORCE` [default: auto] [possible values: auto, always, never]\n",
        "      --json          Print one JSON document instead of status lines\n",
        "  -q, --quiet         Print the outcome's last line and errors only\n",
        "  -v, --verbose       Print detail lines, and debug records on stderr unless `RUST_LOG` is set\n",
        "  -h, --help          Print help\n",
        "  -V, --version       Print version",
    );

    #[test]
    fn empty_invocation_remains_valid() {
        assert!(Cli::try_parse_from(["rift"]).is_ok());
    }

    #[tokio::test]
    async fn empty_invocation_prints_the_help_and_where_to_start() {
        let cli = Cli::try_parse_from(["rift"]).expect("empty invocation must parse");
        let outcome = Box::pin(super::run(
            cli,
            super::Output::plain(),
            None,
            1_000,
            rift_tracing::OtlpExport::default(),
            None,
        ))
        .await
        .expect("empty invocation must succeed");
        let Some(super::CliOutcome::Help(help)) = outcome else {
            panic!("an empty invocation prints the help: {outcome:?}");
        };
        // The help carries clap's styles; the writer strips them when color is off.
        let printed: Vec<String> = super::style::Report::lines(&help, super::OutputStyle::plain())
            .iter()
            .map(|line| {
                anstream::adapter::strip_str(&line.render(super::OutputStyle::plain())).to_string()
            })
            .collect();
        assert!(
            printed[0].contains("Codebase intelligence layer"),
            "{printed:?}"
        );
        assert!(
            printed.iter().any(|line| line.starts_with("Usage: rift")),
            "{printed:?}"
        );
        assert_eq!(
            printed.last().map(String::as_str),
            Some("💡 Start with rift index sync --initial, then point your agent at rift mcp.")
        );
    }

    #[test]
    fn mcp_cli_error_preserves_message_and_source() {
        let error = CliError::Mcp(rift_mcp::McpFailure::new(
            rift_error::errors::mcp::proxy_unexpected_quit().error(),
        ));
        assert!(
            error.to_string().contains("MCP service ended unexpectedly"),
            "{error}"
        );
        assert!(error.source().is_some());
    }

    #[test]
    fn update_cli_error_preserves_message_and_source() {
        let failure = super::update::error_for_test();
        assert_eq!(
            failure.slug(),
            rift_error::errors::cli::update_release_tag_invalid::SLUG
        );
        let error = CliError::Update(failure);
        assert_eq!(error.code(), "update_release_invalid");
        assert_eq!(
            error.to_string(),
            "release tag `vinvalid` is invalid: expected the form `vMAJOR.MINOR.PATCH`, such as `v0.0.2`: source unexpected character 'i' while parsing major version number; use a stable release tag of the form `vMAJOR.MINOR.PATCH`"
        );
        assert!(rift_error::causes(&error).iter().any(|cause| {
            cause == "unexpected character 'i' while parsing major version number"
        }));
        assert!(
            error
                .rendered()
                .starts_with("[error] release tag `vinvalid` is invalid:")
        );
        assert!(error.source().is_some());
    }

    #[test]
    fn cli_error_code_matches_wrapped_legacy_errors() {
        let update = super::update::error_for_test();
        let update_code = cli_code(&update);
        assert!(!update_code.is_empty());
        assert_eq!(CliError::Update(update).code(), update_code);

        let mcp =
            rift_mcp::McpFailure::new(rift_error::errors::mcp::proxy_unexpected_quit().error());
        let mcp_code = mcp.wire_code();
        assert!(!mcp_code.is_empty());
        assert_eq!(CliError::Mcp(mcp).code(), mcp_code);
    }

    #[test]
    fn update_outcome_prints_through_the_cli_outcome() {
        use super::style::Report as _;

        let outcome = super::update::UpdateOutcome::Current(semver::Version::new(0, 0, 11));
        let lines = outcome.lines(super::OutputStyle::plain());
        let rendered = lines[0].words();
        assert!(rendered.contains("latest version"), "{rendered}");
    }

    #[test]
    fn help_identifies_executable_and_mcp_command() {
        let mut command = cli_command();
        command.build();
        assert_eq!(command.get_name(), "rift");
        assert!(command.get_about().is_some());
        // Windows adds the hidden `__cleanup-update` subcommand, which help never lists.
        assert_eq!(
            command
                .get_subcommands()
                .filter(|subcommand| !subcommand.is_hide_set())
                .map(clap::Command::get_name)
                .collect::<Vec<_>>(),
            [
                "config",
                "mcp",
                "index",
                "server",
                "update",
                "configure",
                "help"
            ]
        );
    }

    fn parsed_output(arguments: &[&str]) -> mcp::OutputMode {
        let parsed = Cli::try_parse_from(arguments).expect("mcp must parse");
        let Some(CliCommand::Mcp { output, .. }) = parsed.command else {
            panic!("expected the mcp command, got {:?}", parsed.command);
        };
        output
    }

    #[test]
    fn mcp_command_defaults_to_text_output() {
        assert_eq!(parsed_output(&["rift", "mcp"]), mcp::OutputMode::Text);
    }

    #[test]
    fn mcp_command_accepts_each_output_spelling() {
        for (arguments, expected) in [
            (
                ["rift", "mcp", "--output=all"].as_slice(),
                mcp::OutputMode::All,
            ),
            (
                ["rift", "mcp", "--output", "all"].as_slice(),
                mcp::OutputMode::All,
            ),
            (
                ["rift", "mcp", "--output=text"].as_slice(),
                mcp::OutputMode::Text,
            ),
            (
                ["rift", "mcp", "--output", "text"].as_slice(),
                mcp::OutputMode::Text,
            ),
        ] {
            assert_eq!(parsed_output(arguments), expected, "{arguments:?}");
        }
    }

    #[test]
    fn mcp_command_rejects_unknown_output_and_other_flags() {
        for arguments in [
            ["rift", "mcp", "--output=json"].as_slice(),
            ["rift", "mcp", "--output"].as_slice(),
            ["rift", "mcp", "--blocking-queue-timeout-ms", "1250"].as_slice(),
            ["rift", "mcp", "--root", "."].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(arguments).is_err(),
                "an unknown value or flag is rejected before the proxy starts; blocking bounds live in \
                 rift.toml's [server] table, not CLI flags: {arguments:?}"
            );
        }
    }

    #[test]
    fn update_command_accepts_no_extra_arguments() {
        let parsed = Cli::try_parse_from(["rift", "update"]).expect("update must parse");
        assert!(matches!(parsed.command, Some(CliCommand::Update)));
        assert!(Cli::try_parse_from(["rift", "update", "--version", "v0.0.2"]).is_err());
    }

    #[test]
    fn server_commands_parse_with_their_exact_surface() {
        for (arguments, foreground) in [
            (["rift", "server", "start"].as_slice(), false),
            (["rift", "server", "start", "--foreground"].as_slice(), true),
        ] {
            let parsed = Cli::try_parse_from(arguments).expect("start must parse");
            let Some(CliCommand::Server {
                command:
                    super::server::ServerCommand::Start {
                        foreground: parsed_flag,
                        auth,
                        ..
                    },
            }) = parsed.command
            else {
                panic!("start must parse into the server subcommand: {parsed:?}");
            };
            assert_eq!(parsed_flag, foreground);
            assert_eq!(
                auth,
                super::server::AuthMode::Token,
                "an unflagged start checks its token"
            );
        }
        assert!(matches!(
            Cli::try_parse_from(["rift", "server", "stop"])
                .expect("stop must parse")
                .command,
            Some(CliCommand::Server {
                command: super::server::ServerCommand::Stop
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["rift", "server", "restart"])
                .expect("restart must parse")
                .command,
            Some(CliCommand::Server {
                command: super::server::ServerCommand::Restart
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["rift", "server", "status"])
                .expect("status must parse")
                .command,
            Some(CliCommand::Server {
                command: super::server::ServerCommand::Status
            })
        ));
        assert!(
            Cli::try_parse_from(["rift", "server"]).is_err(),
            "server without a subcommand must fail"
        );
        assert!(
            Cli::try_parse_from(["rift", "server", "start", "--port", "12000"]).is_err(),
            "the serving port is elected, not flagged"
        );
        assert!(
            Cli::try_parse_from(["rift", "server", "stop", "--foreground"]).is_err(),
            "--foreground belongs to start alone"
        );
    }

    /// `--auth skip` serves every loopback request unchecked, so it is
    /// accepted only in the process the operator is watching: a detached
    /// start that carried it would leave an unchecked server behind.
    #[test]
    fn skipping_the_token_check_needs_a_foreground_start() {
        let refused = Cli::try_parse_from(["rift", "server", "start", "--auth", "skip"])
            .expect_err("--auth skip without --foreground must be refused");
        let rendered = refused.to_string();
        assert!(rendered.contains("--foreground"), "{rendered}");
        assert!(rendered.contains("--auth"), "{rendered}");

        let parsed =
            Cli::try_parse_from(["rift", "server", "start", "--auth", "skip", "--foreground"])
                .expect("--auth skip beside --foreground must parse");
        let Some(CliCommand::Server {
            command:
                super::server::ServerCommand::Start {
                    foreground: true,
                    auth: super::server::AuthMode::Skip,
                    ..
                },
        }) = parsed.command
        else {
            panic!("the flagged start must carry both values: {parsed:?}");
        };
    }

    #[test]
    fn the_logs_command_parses_its_filters() {
        let plain = Cli::try_parse_from(["rift", "server", "logs"]).expect("logs must parse");
        let rendered = format!("{plain:?}");
        let Some(CliCommand::Server {
            command:
                super::server::ServerCommand::Logs {
                    follow,
                    tail,
                    since,
                    until,
                    level,
                    component,
                },
        }) = plain.command
        else {
            panic!("logs must parse into the server subcommand: {rendered}");
        };
        assert!(!follow);
        assert_eq!(tail, super::server::TailCount::All);
        assert_eq!(since, None);
        assert_eq!(until, None);
        assert_eq!(level, None);
        assert_eq!(component, None);
    }

    #[test]
    fn a_filtered_logs_read_parses_every_option() {
        let parsed = Cli::try_parse_from([
            "rift",
            "server",
            "logs",
            "-f",
            "-n",
            "20",
            "--level",
            "warn",
            "--component",
            "index",
            "--since",
            "10m",
            "--until",
            "2026-10-04T20:42:58Z",
        ])
        .expect("a filtered logs read must parse");
        let rendered = format!("{parsed:?}");
        let Some(CliCommand::Server {
            command:
                super::server::ServerCommand::Logs {
                    follow,
                    tail,
                    since,
                    until,
                    level,
                    component,
                },
        }) = parsed.command
        else {
            panic!("logs must parse into the server subcommand: {rendered}");
        };
        assert!(follow);
        assert_eq!(tail, super::server::TailCount::Newest(20));
        assert_eq!(
            since,
            Some(super::server::LogsBound::Age(
                rift_protocol::configuration::Duration::from_millis(600_000)
            ))
        );
        assert_eq!(
            until,
            Some(super::server::LogsBound::At(
                "2026-10-04T20:42:58Z"
                    .parse()
                    .expect("the timestamp parses")
            ))
        );
        assert_eq!(level, Some(super::server::LogLevel::Warn));
        assert_eq!(component.as_deref(), Some("index"));
    }

    #[test]
    fn a_logs_read_refuses_values_outside_their_documented_forms() {
        for arguments in [
            ["rift", "server", "logs", "--tail", "0"].as_slice(),
            ["rift", "server", "logs", "--tail", "many"].as_slice(),
            ["rift", "server", "logs", "--level", "loud"].as_slice(),
            ["rift", "server", "logs", "--since", "10"].as_slice(),
        ] {
            assert!(
                Cli::try_parse_from(arguments).is_err(),
                "{arguments:?} must be refused"
            );
        }
    }

    #[test]
    fn only_a_foreground_server_records_workspace_logs() {
        let foreground = Cli::try_parse_from(["rift", "server", "start", "--foreground"])
            .expect("foreground start must parse");
        assert!(foreground.records_logs());

        for arguments in [
            ["rift", "mcp"].as_slice(),
            ["rift", "server", "start"].as_slice(),
            ["rift", "server", "stop"].as_slice(),
            ["rift", "server", "restart"].as_slice(),
            ["rift", "server", "status"].as_slice(),
            ["rift", "server", "logs", "--follow"].as_slice(),
            ["rift", "update"].as_slice(),
        ] {
            let command = Cli::try_parse_from(arguments).expect("command must parse");
            assert!(
                !command.records_logs(),
                "{arguments:?} must not allocate the workspace log queue"
            );
        }
    }

    #[test]
    fn server_cli_error_preserves_registry_identity() {
        let error = CliError::Server(
            rift_error::errors::cli::server_start_timed_out()
                .waited(rift_mcp::START_WAIT_MAX)
                .error(),
        );
        assert_eq!(error.code(), "server_start_timed_out");
        assert!(error.to_string().contains("--foreground"));
        assert!(error.source().is_some());
    }

    #[derive(Debug)]
    struct ErrorCause {
        message: &'static str,
        source: Option<Box<Self>>,
    }

    impl std::fmt::Display for ErrorCause {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.message)
        }
    }

    impl std::error::Error for ErrorCause {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source.as_deref().map(|source| source as _)
        }
    }

    fn tree_error(causes: bool, hint: bool) -> CliError {
        let fields = if causes {
            vec![rift_error::ErrorContext::with_flags(
                "source",
                rift_error::ErrorValue::source(ErrorCause {
                    message: "Another process is already serving this workspace.",
                    source: Some(Box::new(ErrorCause {
                        message: "Could not acquire exclusive server lock.",
                        source: None,
                    })),
                }),
                false,
                false,
            )]
        } else {
            vec![]
        };
        CliError::Index(rift_error::RiftError::new(
            rift_error::ErrorSlug::new("rift.cli.index_sync_failed"),
            "Failed to synchronize workspace",
            if hint {
                "Connect to the running server or stop it first."
            } else {
                ""
            },
            fields,
        ))
    }

    fn terminal_error_style() -> super::OutputStyle {
        super::OutputStyle {
            color: true,
            terminal: true,
            ..super::OutputStyle::plain()
        }
    }

    fn configuration_shape_error(raw: &str) -> CliError {
        CliError::Config(
            rift_core::acceptance::accept_configuration::<
                rift_protocol::configuration::WorkspaceConfiguration,
            >(
                Some(raw),
                &rift_core::acceptance::ConfigurationEnvironment::default(),
            )
            .expect_err("invalid configuration"),
        )
    }

    #[test]
    fn configuration_shape_underlines_the_key_before_a_comment() {
        let text = configuration_shape_error("[search.vector] # vector\n").rendered();
        assert!(
            text.contains("    1 | [search.vector] # vector\n                ^^^^^^\n"),
            "{text}"
        );
    }

    #[test]
    fn configuration_shape_unknown_nested_table_rendered() {
        assert_eq!(
            configuration_shape_error("[search.vector]\ndisabled = false\n").rendered(),
            concat!(
                "[error] rift.toml:1:9 - search.vector - not a documented key\n",
                "    1 | [search.vector]\n",
                "                ^^^^^^\n",
                "    2 | disabled = false\n",
                "    code: configuration_invalid\n",
                "    hint: remove the unknown key\n",
            )
        );
    }

    #[test]
    fn configuration_shape_unknown_key_rendered() {
        let error = configuration_shape_error("[telemetry]\ndisableds = false\n# after\n");
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] rift.toml:2:1 - telemetry.disableds - not a documented key\n",
                "    1 | [telemetry]\n",
                "    2 | disableds = false\n",
                "        ^^^^^^^^^\n",
                "    3 | # after\n",
                "    code: configuration_invalid\n",
                "    hint: use disabled or remove the key\n",
            )
        );
        let style = super::OutputStyle {
            verbosity: super::Verbosity::Verbose,
            ..super::OutputStyle::plain()
        };
        assert!(super::style::rendered(&error.lines(style), style).contains("accepted: disabled"));
    }

    #[test]
    fn configuration_shape_key_with_a_line_break_rendered() {
        let error = configuration_shape_error("[telemetry]\n\"agent\\na\" = false\n");
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] rift.toml:2:1 - telemetry.agent\\na - not a documented key\n",
                "    1 | [telemetry]\n",
                "    2 | \"agent\\na\" = false\n",
                "        ^\n",
                "    code: configuration_invalid\n",
                "    hint: remove the unknown key\n",
            )
        );
        let document = error.document("config set");
        assert_eq!(
            document.error.message,
            "rift.toml:2:1 - telemetry.agent\\na - not a documented key"
        );
    }

    #[test]
    fn a_cause_of_several_lines_stays_below_its_branch() {
        let error = CliError::Configure(
            rift_error::errors::cli::configure_mcp_unparsable()
                .path("config.toml")
                .source(
                    rift_error::errors::core::configuration_toml_invalid()
                        .excerpt("line 2\n  2 | [mcp\n    |     ^")
                        .error(),
                )
                .error(),
        );
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] the MCP configuration could not be read as a document `rift configure mcp` can merge into: config.toml\n",
                "`-> TOML syntax is invalid: line 2\n",
                "      2 | [mcp\n",
                "        |     ^; correct the TOML syntax, then retry\n",
                "\n",
                "    code: configure_mcp_unparsable\n",
                "    hint: fix or remove the file, then run `rift configure mcp` again\n",
            )
        );
    }

    #[test]
    fn configuration_shape_wrong_type_rendered() {
        assert_eq!(
            configuration_shape_error("[search]\npool_slots = false\n").rendered(),
            concat!(
                "[error] rift.toml:2:14 - search.pool_slots - wrong type: expected integer, found boolean\n",
                "    1 | [search]\n",
                "    2 | pool_slots = false\n",
                "        ^^^^^^^^^^\n",
                "    code: configuration_invalid\n",
                "    hint: set the key to an accepted value, then retry\n",
            )
        );
    }

    #[test]
    fn configuration_shape_error_wraps_to_terminal_width() {
        use unicode_width::UnicodeWidthStr as _;
        let style = super::style::with_terminal_width(
            super::OutputStyle {
                terminal: true,
                glyphs: false,
                ..super::OutputStyle::plain()
            },
            Some(48),
        );
        let error = configuration_shape_error("[search.vector]\ndisabled = false\n");
        let text = super::style::rendered(&error.lines(style), style);
        assert_eq!(
            text,
            concat!(
                "[error] rift.toml:1:9 - search.vector - not a\n",
                "documented key\n",
                "    1 | [search.vector]\n",
                "                ^^^^^^\n",
                "    2 | disabled = false\n",
                "    code: configuration_invalid\n",
                "    hint: remove the unknown key\n",
            )
        );
        assert!(text.lines().all(|line| line.width() <= 48));
    }

    #[test]
    fn configuration_shape_invalid_value_rendered() {
        assert_eq!(
            configuration_shape_error("[search]\ndefault_scope = \"everything\"\n").rendered(),
            concat!(
                "[error] rift.toml:2:17 - search.default_scope - invalid value: expected string\n",
                "    1 | [search]\n",
                "    2 | default_scope = \"everything\"\n",
                "        ^^^^^^^^^^^^^\n",
                "    code: configuration_invalid\n",
                "    hint: set the key to an accepted value, then retry\n",
            )
        );
    }

    #[test]
    fn configuration_shape_invalid_toml_document_rendered() {
        assert_eq!(
            configuration_shape_error("[search\n").rendered(),
            concat!(
                "[error] rift.toml:1:8 - unclosed table, expected `]`\n",
                "    1 | [search\n",
                "               ^\n",
                "    code: configuration_invalid\n",
                "    hint: correct the TOML syntax, then retry\n",
            )
        );
    }

    #[test]
    fn configuration_shape_json_keeps_diagnostics_in_causes() {
        let error = configuration_shape_error("[telemetry]\nmisspelled = false\n");
        let document =
            serde_json::to_value(error.document("index info")).expect("error serializes");
        let fields = &document["error"];
        assert_eq!(
            fields["message"],
            "rift.toml:2:1 - telemetry.misspelled - not a documented key"
        );
        assert_eq!(
            fields["causes"],
            serde_json::json!(["not a documented key"])
        );
        assert_eq!(fields["path"], "rift.toml");
        assert_eq!(fields["line"], 2);
        assert_eq!(fields["column"], 1);
        assert_eq!(fields["key"], "telemetry.misspelled");
        assert_eq!(fields["accepted"], serde_json::json!(["disabled"]));
    }

    #[test]
    fn committed_configuration_names_the_exact_file_and_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let file = root.join("rift.toml");
        git(&root, &["init", "-q"]);
        std::fs::write(&file, "[server]\nnum_worker = 2\n")?;
        git(&root, &["add", "rift.toml"]);
        git(&root, &["commit", "-qm", "configuration"]);
        let head = std::process::Command::new("git")
            .current_dir(&root)
            .args(["rev-parse", "HEAD"])
            .output()?;
        let revision = std::str::from_utf8(&head.stdout)?.trim();
        let refusal =
            || CliError::Index(rift_server::load_configuration(&root).expect_err("wrong key"));
        let error = refusal();
        let document = serde_json::to_value(error.document("index sync"))?;
        assert_eq!(document["error"]["path"], file.to_string_lossy().as_ref());
        assert_eq!(document["error"]["revision"], revision);
        assert!(
            error
                .rendered()
                .contains(&format!("{}:2:1 at {revision}", file.display()))
        );
        std::fs::write(file, "[server]\nnum_worker = 3\n")?;
        assert_eq!(
            serde_json::to_value(refusal().document("index sync"))?["error"]["revision"],
            serde_json::Value::Null
        );
        Ok(())
    }

    #[test]
    fn configuration_style_wraps_colored_headline_and_hint() {
        let style = super::style::with_terminal_width(
            super::OutputStyle {
                color: true,
                glyphs: true,
                terminal: true,
                ..super::OutputStyle::plain()
            },
            Some(48),
        );
        let error = configuration_shape_error("[search.vector]\ndisabled = false\n");
        assert_eq!(
            super::style::rendered(&error.lines(style), style),
            concat!(
                "\x1b[1m\x1b[31m× rift.toml:1:9 - search.vector - not a\x1b[0m\n",
                "\x1b[1m\x1b[31mdocumented key\x1b[0m\n",
                "    1 | [search.vector]\n",
                "                ^^^^^^\n",
                "    2 | disabled = false\n",
                "    code: configuration_invalid\n",
                "    \x1b[32mhint: remove the unknown key\x1b[0m\n",
            )
        );
    }

    #[test]
    fn style_wraps_tree_error_causes_past_the_branch() {
        let style = super::style::with_terminal_width(
            super::OutputStyle {
                glyphs: true,
                terminal: true,
                ..super::OutputStyle::plain()
            },
            Some(48),
        );
        assert_eq!(
            super::style::rendered(&tree_error(true, false).lines(style), style),
            concat!(
                "× Failed to synchronize workspace\n",
                "├─▶ Another process is already serving this\n",
                "    workspace.\n",
                "╰─▶ Could not acquire exclusive server lock.\n\n",
                "    code: index_sync_failed\n",
            )
        );
    }

    #[test]
    fn a_terminal_error_tree_has_two_causes_code_and_hint() {
        let style = terminal_error_style();
        assert_eq!(
            super::style::rendered(&tree_error(true, true).lines(style), style),
            concat!(
                "\x1b[1m\x1b[31m× Failed to synchronize workspace\x1b[0m\n",
                "├─▶ Another process is already serving this workspace.\n",
                "╰─▶ Could not acquire exclusive server lock.\n\n",
                "    code: index_sync_failed\n",
                "    \x1b[32mhint: Connect to the running server or stop it first.\x1b[0m\n",
            )
        );
    }

    #[test]
    fn an_error_tree_without_causes_keeps_code_and_hint() {
        assert_eq!(
            tree_error(false, true).rendered(),
            concat!(
                "[error] Failed to synchronize workspace\n\n",
                "    code: index_sync_failed\n",
                "    hint: Connect to the running server or stop it first.\n",
            )
        );
    }

    #[test]
    fn an_error_tree_without_a_hint_ends_at_the_code() {
        assert_eq!(
            tree_error(false, false).rendered(),
            concat!(
                "[error] Failed to synchronize workspace\n\n",
                "    code: index_sync_failed\n",
            )
        );
    }

    #[test]
    fn an_error_tree_redacts_sensitive_values_in_its_hint() {
        let error = CliError::Index(rift_error::RiftError::new(
            rift_error::ErrorSlug::new("rift.cli.index_sync_failed"),
            "Failed to synchronize workspace",
            "Rotate secret before retrying.",
            vec![rift_error::ErrorContext::with_flags(
                "token", "secret", false, true,
            )],
        ));
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] Failed to synchronize workspace\n\n",
                "    code: index_sync_failed\n",
                "    hint: Rotate [redacted] before retrying.\n",
            )
        );
    }

    #[test]
    fn an_error_tree_uses_the_glyph_fallback() {
        let style = super::OutputStyle {
            glyphs: false,
            color: false,
            ..terminal_error_style()
        };
        assert_eq!(
            super::style::rendered(&tree_error(true, true).lines(style), style),
            concat!(
                "[error] Failed to synchronize workspace\n",
                "|-> Another process is already serving this workspace.\n",
                "`-> Could not acquire exclusive server lock.\n\n",
                "    code: index_sync_failed\n",
                "    hint: Connect to the running server or stop it first.\n",
            )
        );
    }

    #[test]
    fn a_piped_error_tree_is_ascii_even_with_forced_color() {
        let expected = concat!(
            "[error] Failed to synchronize workspace\n",
            "|-> Another process is already serving this workspace.\n",
            "`-> Could not acquire exclusive server lock.\n\n",
            "    code: index_sync_failed\n",
            "    hint: Connect to the running server or stop it first.\n",
        );
        let error = tree_error(true, true);
        assert_eq!(error.rendered(), expected);
        let style = super::OutputStyle {
            color: true,
            ..super::OutputStyle::plain()
        };
        assert_eq!(super::style::rendered(&error.lines(style), style), expected);
    }

    #[test]
    fn a_verbose_error_tree_adds_the_registry_slug_after_the_code() {
        let style = super::OutputStyle {
            verbosity: super::Verbosity::Verbose,
            ..super::OutputStyle::plain()
        };
        let error = tree_error(true, true);
        assert_eq!(
            super::style::rendered(&error.lines(style), style),
            concat!(
                "[error] Failed to synchronize workspace\n",
                "|-> Another process is already serving this workspace.\n",
                "`-> Could not acquire exclusive server lock.\n\n",
                "    code: index_sync_failed\n",
                "    slug: rift.cli.index_sync_failed\n",
                "    hint: Connect to the running server or stop it first.\n",
            )
        );
    }

    #[test]
    fn a_json_error_document_is_unchanged() {
        let error = tree_error(true, true);
        assert_eq!(
            serde_json::to_string(&error.document("index sync")).expect("a document"),
            r#"{"command":"index sync","error":{"code":"index_sync_failed","slug":"rift.cli.index_sync_failed","message":"Failed to synchronize workspace; Connect to the running server or stop it first.","causes":["Another process is already serving this workspace.","Could not acquire exclusive server lock."]}}"#
        );
    }

    #[test]
    fn a_worktree_limit_refusal_keeps_its_code_fields_and_action() {
        let error = CliError::Index(
            rift_error::errors::cli::index_worktree_limit()
                .limit(16_u64)
                .held(16_u64)
                .error(),
        );
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] the server of this repository keeps 16 worktrees and holds 16, and each has a read in progress\n\n",
                "    code: index_worktree_limit\n",
                "    hint: retry once a read ends, or raise the limit with `rift config set server.workspaces <count>`\n",
            )
        );
        assert_eq!(
            serde_json::to_string(&error.document("index sync")).expect("a document"),
            r#"{"command":"index sync","error":{"code":"index_worktree_limit","slug":"rift.cli.index_worktree_limit","message":"the server of this repository keeps 16 worktrees and holds 16, and each has a read in progress; retry once a read ends, or raise the limit with `rift config set server.workspaces <count>`","causes":[]}}"#
        );
    }

    #[test]
    fn an_invalid_update_archive_prints_one_action() {
        let error =
            CliError::Update(rift_error::errors::cli::update_archive_contents_invalid().error());
        assert_eq!(
            error.rendered(),
            concat!(
                "[error] release archive contents are invalid: expected exactly one binary, README.md, and LICENSE.md member\n\n",
                "    code: update_archive_invalid\n",
                "    hint: retry `rift update`\n",
            )
        );
    }

    #[test]
    fn global_flags_parse_before_and_after_the_command() {
        let parsed = Cli::try_parse_from(["rift", "--json", "server", "status", "--color=never"])
            .expect("global flags parse anywhere");
        assert!(parsed.json);
        assert_eq!(parsed.color, super::ColorChoice::Never);
        assert_eq!(parsed.format(), super::Format::Json);
        let quiet = Cli::try_parse_from(["rift", "index", "info", "-q"]).expect("quiet parses");
        assert_eq!(quiet.verbosity(), super::Verbosity::Quiet);
        let verbose = Cli::try_parse_from(["rift", "-v", "index", "info"]).expect("verbose parses");
        assert_eq!(verbose.verbosity(), super::Verbosity::Verbose);
        for arguments in [
            ["rift", "-q", "-v", "index", "info"].as_slice(),
            ["rift", "--color=sometimes", "index", "info"].as_slice(),
        ] {
            assert!(Cli::try_parse_from(arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn the_command_path_names_each_subcommand() {
        let matches = super::cli_command()
            .try_get_matches_from(["rift", "--json", "server", "status"])
            .expect("matches");
        assert_eq!(super::command_path(&matches), "server status");
        let matches = super::cli_command()
            .try_get_matches_from(["rift"])
            .expect("matches");
        assert_eq!(super::command_path(&matches), "");
    }

    #[test]
    fn unknown_commands_are_rejected() {
        let error = Cli::try_parse_from(["rift", "serve"])
            .expect_err("unknown operational command must fail");
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn configure_subcommands_parse_agent_lists_paths_and_removal() {
        use super::configure::{Agent, ConfigureCommand};

        let parsed = Cli::try_parse_from(["rift", "configure", "skill", "--agent", "claude,codex"])
            .expect("configure skill --agent list must parse");
        let rendered = format!("{parsed:?}");
        let Some(CliCommand::Configure {
            command:
                ConfigureCommand::Skill {
                    agent,
                    path,
                    remove,
                },
        }) = parsed.command
        else {
            panic!("configure skill must parse into the skill subcommand: {rendered}");
        };
        assert_eq!(agent, [Agent::Claude, Agent::Codex]);
        assert_eq!(path, None);
        assert!(!remove);

        let parsed =
            Cli::try_parse_from(["rift", "configure", "mcp", "--path", "a.toml", "--remove"])
                .expect("configure mcp --path --remove must parse");
        let rendered = format!("{parsed:?}");
        let Some(CliCommand::Configure {
            command:
                ConfigureCommand::Mcp {
                    agent,
                    path,
                    remove,
                },
        }) = parsed.command
        else {
            panic!("configure mcp must parse into the mcp subcommand: {rendered}");
        };
        assert!(agent.is_empty());
        assert_eq!(path.as_deref(), Some(std::path::Path::new("a.toml")));
        assert!(remove);

        for arguments in [
            &[
                "rift",
                "configure",
                "skill",
                "--agent",
                "zed",
                "--path",
                "skills",
            ][..],
            &[
                "rift",
                "configure",
                "mcp",
                "--agent",
                "copilot",
                "--path",
                "a.json",
            ][..],
            &["rift", "configure", "mcp", "--agent", "cursor"][..],
            &["rift", "configure"][..],
            &["rift", "configure", "claude"][..],
        ] {
            assert!(
                Cli::try_parse_from(arguments).is_err(),
                "{arguments:?} must be refused"
            );
        }
    }
}

#[cfg(test)]
use rift_server::serve_python_engine;
#[cfg(test)]
#[path = "../../rift-server/tests/internal_python_engine.rs"]
mod internal_python_engine;
