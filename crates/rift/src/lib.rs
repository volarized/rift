//! Rift CLI: the command tree and the process the `rift` executable runs.

mod config;
mod index;
mod install;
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
use rift_tracing::{StderrPolicy, TracingRuntime};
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
    /// Set this project's or the user's configuration.
    Config {
        #[command(subcommand)]
        command: config::ConfigCommand,
    },
    /// Serve agents over stdio MCP by proxying this workspace's rift server.
    Mcp {
        /// Forwards text and structured tool answers with `all`, and text alone with `text`.
        #[arg(long, value_enum, default_value_t = mcp::OutputMode::Text, value_name = "MODE")]
        output: mcp::OutputMode,
        /// Adds a local project for this connection as `name=path`, replacing a saved
        /// registration of the same name.
        #[arg(long, value_name = "NAME=PATH")]
        extra: Vec<String>,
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
    /// Generate or remove a coding agent's Rift skill and MCP server entry.
    Install {
        /// Which agent's skill to generate.
        target: install::InstallTarget,
        /// Install under the operator's home directory instead of this workspace.
        #[arg(long)]
        user: bool,
        /// Delete what the command wrote instead of writing it.
        #[arg(long)]
        remove: bool,
    },
    /// Write or remove the Rift skill in any agent's skills folder.
    Skill {
        #[command(subcommand)]
        command: skill::SkillCommand,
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
    /// foreground sync shows its counts, a prune reads its store sizes, and a foreground server
    /// answers its status request from its own readings.
    const fn reads_counters(&self) -> bool {
        self.records_logs()
            || matches!(
                &self.command,
                Some(CliCommand::Index {
                    command: index::IndexCommand::Sync {
                        background: false,
                        ..
                    } | index::IndexCommand::Prune { .. }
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

    /// Whether this command serves repository workspaces through one process.
    const fn serves_repository(&self) -> bool {
        matches!(
            &self.command,
            Some(CliCommand::Server {
                command: server::ServerCommand::Start {
                    foreground: true,
                    repository: true,
                    ..
                }
            })
        )
    }
}

/// The folder whose `[logs]` table sets this process's capture, sampling, and retention.
///
/// Under repository serving one process holds one runtime, so its process-wide `[logs]`
/// values come from the main worktree that `select_server_configuration` takes `[server]`
/// from. Every other command, and a repository start whose selection fails (which the
/// start then refuses), reads `start`.
fn logs_root(cli: &Cli, start: &Path) -> PathBuf {
    if !cli.serves_repository() {
        return start.to_path_buf();
    }
    match rift_mcp::repository::select_server_configuration(start, None) {
        Ok(rift_mcp::repository::ServerConfigurationSelection::Repository {
            authority_root,
            ..
        }) => authority_root,
        _ => start.to_path_buf(),
    }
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
/// outcome or its error. Must run inside a Tokio runtime.
pub async fn run_process() -> ExitCode {
    let (cli, path) = parse();
    let output = Output::of_process(cli.color, cli.format(), cli.verbosity());
    let serves = cli.records_logs();
    let logs = serves.then(|| rift_mcp::logs_configuration(&logs_root(&cli, Path::new("."))));
    let mut tracing_builder = tracing_builder(serves, logs.as_ref())
        .stderr_color(output.stderr.color)
        .stderr_verbose(cli.verbose);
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
    let succeeded = match run(cli, output, drain, retention_records, export, readings).await {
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
    Install(rift_error::RiftError),
    Skill(rift_error::RiftError),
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
            | Self::Install(error)
            | Self::Skill(error) => cli_code(error),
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
            | Self::Install(error)
            | Self::Skill(error) => error.slug().as_str().to_owned(),
        }
    }

    /// The failure headline, its bounded cause chain, and the registry code and action.
    /// A pipe or a terminal without glyph support reads ASCII branches and `[error]`.
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        let error = self.registered();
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
        let causes = rift_error::causes(self);
        for (index, cause) in causes.iter().enumerate() {
            let last = index + 1 == causes.len();
            let branch = match (glyphs, last) {
                (true, false) => "├─▶",
                (true, true) => "╰─▶",
                (false, false) => "|->",
                (false, true) => "`->",
            };
            lines.push(
                StatusLine::bare()
                    .plain(format!("{branch} {cause}"))
                    .hanging_indent(4),
            );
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
            | Self::Install(error)
            | Self::Skill(error) => error,
        }
    }

    /// The plain form a pipe reads, with its line endings.
    #[cfg(test)]
    fn rendered(&self) -> String {
        style::rendered(&self.lines(OutputStyle::plain()), OutputStyle::plain())
    }

    /// The failure as the one JSON document `--json` writes to stderr.
    fn document(&self, path: &str) -> ErrorDocument {
        ErrorDocument {
            command: path.to_owned(),
            error: ErrorFields {
                code: self.code(),
                slug: self.slug(),
                message: self.to_string(),
                causes: rift_error::causes(self),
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
        CliOutcome::Update(outcome) => output.report(path, outcome),
        CliOutcome::Install(outcome) => output.report(path, outcome),
        CliOutcome::Skill(outcome) => output.report(path, outcome),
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
        "rift.cli.index_sync_failed" => "index_sync_failed",
        "rift.cli.index_sync_served" => "index_sync_served",
        "rift.cli.server_already_serving" => "server_already_serving",
        "rift.cli.server_spawn_failed" | "rift.cli.server_start_exited" => "server_start_failed",
        "rift.cli.server_start_timed_out" => "server_start_timed_out",
        "rift.cli.server_election_unreleased"
        | "rift.cli.server_stop_request_failed"
        | "rift.cli.server_stop_refused"
        | "rift.cli.server_stop_timed_out" => "server_stop_failed",
        "rift.cli.server_logs_unavailable" => "server_logs_unavailable",
        "rift.cli.install_home_unresolved" => "install_home_unresolved",
        "rift.cli.install_template_missing_tool" => "install_template_missing_tool",
        "rift.cli.install_write_failed" => "install_write_failed",
        "rift.cli.install_remove_failed" => "install_remove_failed",
        "rift.cli.install_settings_unparsable" => "install_settings_unparsable",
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
            | Self::Install(error)
            | Self::Skill(error) => error.fmt(formatter),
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
            | Self::Install(error)
            | Self::Skill(error) => Some(error),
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
    Update(update::UpdateOutcome),
    Install(install::InstallOutcome),
    Skill(skill::SkillInstallOutcome),
}

/// Applies the accepted process-wide log table before any startup record is emitted.
fn tracing_builder(
    serves: bool,
    logs: Option<&rift_protocol::configuration::LogsConfiguration>,
) -> rift_tracing::TracingRuntimeBuilder {
    let builder = TracingRuntime::builder().stderr(StderrPolicy::of_process(serves));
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
        None => Ok(Some(CliOutcome::Help(HelpOutcome::new()))),
        Some(CliCommand::Config { command }) => {
            let home = std::env::home_dir();
            let result = update::run_blocking(move || {
                config::run(&command, Path::new("."), home.as_deref())
            })
            .await;
            result
                .map(CliOutcome::Config)
                .map(Some)
                .map_err(CliError::Config)
        }
        Some(CliCommand::Mcp { output, extra }) => {
            rift_mcp::serve_proxy(
                Path::new("."),
                BUILD_CHECKOUT,
                output.into(),
                &extra,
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
        Some(CliCommand::Server { command }) => {
            server::run(command, drain, retention_records, export, &output)
                .await
                .map(|outcome| outcome.map(CliOutcome::Server))
                .map_err(CliError::Server)
        }
        Some(CliCommand::Update) => update::update(&output)
            .await
            .map(CliOutcome::Update)
            .map(Some)
            .map_err(CliError::Update),
        Some(CliCommand::Install {
            target,
            user,
            remove,
        }) => install::run(target, user, remove)
            .map(CliOutcome::Install)
            .map(Some)
            .map_err(CliError::Install),
        Some(CliCommand::Skill { command }) => skill::run(command)
            .map(CliOutcome::Skill)
            .map(Some)
            .map_err(CliError::Skill),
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
        let (runtime, drain) = super::tracing_builder(true, Some(&logs))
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

        let repository =
            Cli::try_parse_from(["rift", "server", "start", "--foreground", "--repository"])
                .expect("repository start parses");
        let root = super::logs_root(&repository, &linked);
        assert_eq!(
            root,
            std::fs::canonicalize(main.path()).expect("canonical main root")
        );
        assert_eq!(rift_mcp::logs_configuration(&root).retention_records, 200);

        let workspace = Cli::try_parse_from(["rift", "server", "start", "--foreground"])
            .expect("workspace start parses");
        let root = super::logs_root(&workspace, &linked);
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
        "  config   🔧 Set this project's or the user's configuration\n",
        "  mcp      🔌 Serve agents over stdio MCP by proxying this workspace's rift server\n",
        "  index    📚 Build and inspect the local workspace index\n",
        "  server   🌐 Manage this workspace's HTTP MCP server\n",
        "  update   🆕 Replace current Rift binary with latest official release\n",
        "  install  🧩 Generate or remove a coding agent's Rift skill and MCP server entry\n",
        "  skill    📜 Write or remove the Rift skill in any agent's skills folder\n",
        "  help     Print this message or the help of the given subcommand(s)\n",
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
        let outcome = super::run(
            cli,
            super::Output::plain(),
            None,
            1_000,
            rift_tracing::OtlpExport::default(),
            None,
        )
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
    fn install_cli_error_preserves_message_source_and_code() {
        let install = rift_error::errors::cli::install_home_unresolved()
            .checked("HOME, USERPROFILE")
            .error();
        let code = install.slug();
        assert_eq!(code, rift_error::errors::cli::install_home_unresolved::SLUG);
        let error = CliError::Install(install);
        assert_eq!(error.code(), "install_home_unresolved");
        assert!(error.to_string().contains("USERPROFILE"), "{error}");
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
                "config", "mcp", "index", "server", "update", "install", "skill", "help"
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
                        repository: false,
                        auth,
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
        assert!(Cli::try_parse_from(["rift", "server", "start", "--repository"]).is_err());
        let repository_start =
            Cli::try_parse_from(["rift", "server", "start", "--foreground", "--repository"])
                .expect("hidden repository foreground start must parse");
        assert!(matches!(
            repository_start.command,
            Some(CliCommand::Server {
                command: super::server::ServerCommand::Start {
                    foreground: true,
                    repository: true,
                    ..
                }
            })
        ));
        assert!(Cli::try_parse_from(["rift", "server", "stop", "--repository"]).is_ok());
        assert!(Cli::try_parse_from(["rift", "server", "status", "--repository"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["rift", "server", "stop"])
                .expect("stop must parse")
                .command,
            Some(CliCommand::Server {
                command: super::server::ServerCommand::Stop { repository: false }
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
                command: super::server::ServerCommand::Status { repository: false }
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
                    repository: false,
                    auth: super::server::AuthMode::Skip,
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
    fn configuration_shape_unknown_nested_table_rendered() {
        assert_eq!(
            configuration_shape_error("[search.vector]\ndisabled = false\n").rendered(),
            concat!(
                "[error] workspace configuration does not match its documented shape: accepted busy_timeout, default_scope, journal_size_limit, lexical, pattern_candidate_rows, pattern_compiled_size, pattern_matches_per_file, pattern_verified_size, pool_slots, query, ranking, results, symbol_alternatives_lowercase_work, symbol_alternatives_work, text, example {\"query\":{\"local_symbol_inventory\":true,\"page_limit\":\"4mb\",\"retained_views\":256,\"retained_size\":\"8gb\"},\"default_scope\":\"local\",\"results\":1000,\"symbol_alternatives_work\":16777216,\"symbol_alternatives_lowercase_work\":12,\"text\":{\"include\":[\"**\"],\"max_chunk\":\"1mb\",\"large_files\":\"split\",\"excluded_lockfiles\":[\"Cargo.lock\",\"uv.lock\",\"package-lock.json\",\"bun.lock\",\"pnpm-lock.yaml\",\"yarn.lock\",\"poetry.lock\",\"Pipfile.lock\",\"composer.lock\",\"Gemfile.lock\",\"go.sum\",\"deno.lock\"]},\"lexical\":{\"max_content\":\"16mb\",\"max_matches\":1000,\"max_documentation\":\"256mb\",\"units_max\":1000000,\"transaction_units\":5000,\"transaction_size\":\"16mb\",\"mmap_size\":\"1gb\"},\"ranking\":{\"identifier_weight\":0.35,\"lexical_weight\":0.35},\"pool_slots\":4,\"busy_timeout\":\"5s\",\"journal_size_limit\":\"64mb\",\"pattern_compiled_size\":\"1mb\",\"pattern_candidate_rows\":10000,\"pattern_verified_size\":\"128mb\",\"pattern_matches_per_file\":1000}, key search.vector, location line 1 column 9\n",
                "`-> `search.vector` at rift.toml line 1 column 9 is not a documented key\n",
                "\n",
                "    code: configuration_invalid\n",
                "    hint: remove `search.vector` or rename it to a documented key\n",
            )
        );
    }

    #[test]
    fn configuration_shape_unknown_key_rendered() {
        assert_eq!(
            configuration_shape_error("[telemetry]\nmisspelled = false\n").rendered(),
            concat!(
                "[error] workspace configuration does not match its documented shape: accepted disabled, example {\"disabled\":false}, key telemetry.misspelled, location line 2 column 1\n",
                "|-> `telemetry.misspelled` at rift.toml line 2 column 1 is not a documented key\n",
                "`-> accepted: disabled\n",
                "\n",
                "    code: configuration_invalid\n",
                "    hint: remove `telemetry.misspelled` or rename it to a documented key\n",
            )
        );
    }

    #[test]
    fn configuration_shape_wrong_type_rendered() {
        assert_eq!(
            configuration_shape_error("[search]\nresults = false\n").rendered(),
            concat!(
                "[error] workspace configuration does not match its documented shape: example 1000, key search.results, location line 2 column 11\n",
                "`-> `search.results` at rift.toml line 2 column 11 has the wrong type: expected integer, found boolean\n",
                "\n",
                "    code: configuration_invalid\n",
                "    hint: set `search.results` to an accepted value, then retry\n",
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
                "[error] workspace configuration does not match\n",
                "        its documented shape: accepted\n",
                "        busy_timeout, default_scope,\n",
                "        journal_size_limit, lexical,\n",
                "        pattern_candidate_rows,\n",
                "        pattern_compiled_size,\n",
                "        pattern_matches_per_file,\n",
                "        pattern_verified_size, pool_slots,\n",
                "        query, ranking, results,\n",
                "        symbol_alternatives_lowercase_work,\n",
                "        symbol_alternatives_work, text, example\n",
                "        {\"query\":{\"local_symbol_inventory\":true,\n",
                "        \"page_limit\":\"4mb\",\"retained_views\":256,\n",
                "        \"retained_size\":\"8gb\"},\"default_scope\":\"\n",
                "        local\",\"results\":1000,\"symbol_alternativ\n",
                "        es_work\":16777216,\"symbol_alternatives_l\n",
                "        owercase_work\":12,\"text\":{\"include\":[\"**\n",
                "        \"],\"max_chunk\":\"1mb\",\"large_files\":\"spli\n",
                "        t\",\"excluded_lockfiles\":[\"Cargo.lock\",\"u\n",
                "        v.lock\",\"package-lock.json\",\"bun.lock\",\"\n",
                "        pnpm-lock.yaml\",\"yarn.lock\",\"poetry.lock\n",
                "        \",\"Pipfile.lock\",\"composer.lock\",\"Gemfil\n",
                "        e.lock\",\"go.sum\",\"deno.lock\"]},\"lexical\"\n",
                "        :{\"max_content\":\"16mb\",\"max_matches\":100\n",
                "        0,\"max_documentation\":\"256mb\",\"units_max\n",
                "        \":1000000,\"transaction_units\":5000,\"tran\n",
                "        saction_size\":\"16mb\",\"mmap_size\":\"1gb\"},\n",
                "        \"ranking\":{\"identifier_weight\":0.35,\"lex\n",
                "        ical_weight\":0.35},\"pool_slots\":4,\"busy_\n",
                "        timeout\":\"5s\",\"journal_size_limit\":\"64mb\n",
                "        \",\"pattern_compiled_size\":\"1mb\",\"pattern\n",
                "        _candidate_rows\":10000,\"pattern_verified\n",
                "        _size\":\"128mb\",\"pattern_matches_per_file\n",
                "        \":1000}, key search.vector, location\n",
                "        line 1 column 9\n",
                "`-> `search.vector` at rift.toml line 1 column 9\n",
                "    is not a documented key\n",
                "\n",
                "    code: configuration_invalid\n",
                "    hint: remove `search.vector` or rename it to\n",
                "    a documented key\n",
            )
        );
        assert!(text.lines().all(|line| line.width() <= 48));
    }

    #[test]
    fn configuration_shape_invalid_value_rendered() {
        assert_eq!(
            configuration_shape_error("[search]\ndefault_scope = \"everything\"\n").rendered(),
            concat!(
                "[error] workspace configuration does not match its documented shape: accepted all, global, local, example \"local\", key search.default_scope, location line 2 column 17\n",
                "|-> `search.default_scope` at rift.toml line 2 column 17 has an invalid value: expected string\n",
                "`-> accepted: all, global, local\n",
                "\n",
                "    code: configuration_invalid\n",
                "    hint: set `search.default_scope` to an accepted value, then retry\n",
            )
        );
    }

    #[test]
    fn configuration_shape_invalid_toml_document_rendered() {
        assert_eq!(
            configuration_shape_error("[search\n").rendered(),
            concat!(
                "[error] workspace configuration does not match its documented shape: accepted dependencies, documentation, execution, global, languages, logs, lsp, mcp, package, profiles, providers, search, server, source, telemetry, location line 1 column 8\n",
                "`-> invalid TOML document at rift.toml line 1 column 8\n",
                "\n",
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
        assert_eq!(
            document["error"]["message"],
            "workspace configuration does not match its documented shape: accepted disabled, example {\"disabled\":false}, key telemetry.misspelled, location line 2 column 1; remove `telemetry.misspelled` or rename it to a documented key"
        );
        assert_eq!(
            document["error"]["causes"],
            serde_json::json!([
                "`telemetry.misspelled` at rift.toml line 2 column 1 is not a documented key",
                "accepted: disabled",
            ])
        );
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
                "\x1b[1m\x1b[31m× workspace configuration does not match its\x1b[0m\n",
                "  \x1b[1m\x1b[31mdocumented shape: accepted busy_timeout,\x1b[0m\n",
                "  \x1b[1m\x1b[31mdefault_scope, journal_size_limit, lexical,\x1b[0m\n",
                "  \x1b[1m\x1b[31mpattern_candidate_rows, pattern_compiled_size,\x1b[0m\n",
                "  \x1b[1m\x1b[31mpattern_matches_per_file,\x1b[0m\n",
                "  \x1b[1m\x1b[31mpattern_verified_size, pool_slots, query,\x1b[0m\n",
                "  \x1b[1m\x1b[31mranking, results,\x1b[0m\n",
                "  \x1b[1m\x1b[31msymbol_alternatives_lowercase_work,\x1b[0m\n",
                "  \x1b[1m\x1b[31msymbol_alternatives_work, text, example\x1b[0m\n",
                "  \x1b[1m\x1b[31m{\"query\":{\"local_symbol_inventory\":true,\"page_\x1b[0m\n",
                "  \x1b[1m\x1b[31mlimit\":\"4mb\",\"retained_views\":256,\"retained_si\x1b[0m\n",
                "  \x1b[1m\x1b[31mze\":\"8gb\"},\"default_scope\":\"local\",\"results\":1\x1b[0m\n",
                "  \x1b[1m\x1b[31m000,\"symbol_alternatives_work\":16777216,\"symbo\x1b[0m\n",
                "  \x1b[1m\x1b[31ml_alternatives_lowercase_work\":12,\"text\":{\"inc\x1b[0m\n",
                "  \x1b[1m\x1b[31mlude\":[\"**\"],\"max_chunk\":\"1mb\",\"large_files\":\"\x1b[0m\n",
                "  \x1b[1m\x1b[31msplit\",\"excluded_lockfiles\":[\"Cargo.lock\",\"uv.\x1b[0m\n",
                "  \x1b[1m\x1b[31mlock\",\"package-lock.json\",\"bun.lock\",\"pnpm-loc\x1b[0m\n",
                "  \x1b[1m\x1b[31mk.yaml\",\"yarn.lock\",\"poetry.lock\",\"Pipfile.loc\x1b[0m\n",
                "  \x1b[1m\x1b[31mk\",\"composer.lock\",\"Gemfile.lock\",\"go.sum\",\"de\x1b[0m\n",
                "  \x1b[1m\x1b[31mno.lock\"]},\"lexical\":{\"max_content\":\"16mb\",\"ma\x1b[0m\n",
                "  \x1b[1m\x1b[31mx_matches\":1000,\"max_documentation\":\"256mb\",\"u\x1b[0m\n",
                "  \x1b[1m\x1b[31mnits_max\":1000000,\"transaction_units\":5000,\"tr\x1b[0m\n",
                "  \x1b[1m\x1b[31mansaction_size\":\"16mb\",\"mmap_size\":\"1gb\"},\"ran\x1b[0m\n",
                "  \x1b[1m\x1b[31mking\":{\"identifier_weight\":0.35,\"lexical_weigh\x1b[0m\n",
                "  \x1b[1m\x1b[31mt\":0.35},\"pool_slots\":4,\"busy_timeout\":\"5s\",\"j\x1b[0m\n",
                "  \x1b[1m\x1b[31mournal_size_limit\":\"64mb\",\"pattern_compiled_si\x1b[0m\n",
                "  \x1b[1m\x1b[31mze\":\"1mb\",\"pattern_candidate_rows\":10000,\"patt\x1b[0m\n",
                "  \x1b[1m\x1b[31mern_verified_size\":\"128mb\",\"pattern_matches_pe\x1b[0m\n",
                "  \x1b[1m\x1b[31mr_file\":1000}, key search.vector, location\x1b[0m\n",
                "  \x1b[1m\x1b[31mline 1 column 9\x1b[0m\n",
                "╰─▶ `search.vector` at rift.toml line 1 column 9\n",
                "    is not a documented key\n",
                "\n",
                "    code: configuration_invalid\n",
                "    \x1b[32mhint: remove `search.vector` or rename it to\x1b[0m\n",
                "    \x1b[32ma documented key\x1b[0m\n",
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
    fn install_command_parses_target_scope_and_removal() {
        let parsed =
            Cli::try_parse_from(["rift", "install", "claude"]).expect("install claude must parse");
        let rendered = format!("{parsed:?}");
        let Some(CliCommand::Install {
            target,
            user,
            remove,
        }) = parsed.command
        else {
            panic!("install must parse into the install subcommand: {rendered}");
        };
        assert!(matches!(target, super::install::InstallTarget::Claude));
        assert!(!user);
        assert!(!remove);

        let scoped = Cli::try_parse_from(["rift", "install", "claude", "--user", "--remove"])
            .expect("install claude --user --remove must parse");
        let scoped_rendered = format!("{scoped:?}");
        let Some(CliCommand::Install { user, remove, .. }) = scoped.command else {
            panic!("install must parse into the install subcommand: {scoped_rendered}");
        };
        assert!(user);
        assert!(remove);

        assert!(
            Cli::try_parse_from(["rift", "install", "codex"]).is_err(),
            "codex is not a served install target yet"
        );
        assert!(
            Cli::try_parse_from(["rift", "install"]).is_err(),
            "install without a target must fail"
        );
    }

    #[test]
    fn skill_install_command_parses_path_and_removal() {
        let parsed = Cli::try_parse_from(["rift", "skill", "install", "--path", ".agents/skills"])
            .expect("skill install --path must parse");
        let rendered = format!("{parsed:?}");
        let Some(CliCommand::Skill {
            command: super::skill::SkillCommand::Install { path, remove },
        }) = parsed.command
        else {
            panic!("skill install must parse into the skill subcommand: {rendered}");
        };
        assert_eq!(path, std::path::Path::new(".agents/skills"));
        assert!(!remove);

        let removal = Cli::try_parse_from([
            "rift",
            "skill",
            "install",
            "--path",
            ".github/skills",
            "--remove",
        ])
        .expect("skill install --path --remove must parse");
        let Some(CliCommand::Skill {
            command: super::skill::SkillCommand::Install { remove, .. },
        }) = removal.command
        else {
            panic!("skill install --remove must parse into the skill subcommand");
        };
        assert!(remove);

        assert!(
            Cli::try_parse_from(["rift", "skill", "install"]).is_err(),
            "skill install without --path must fail"
        );
    }
}
