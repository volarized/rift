//! Local index commands and their terminal output.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use rift_error::RiftError;
use rift_mcp::index_management::{self, IndexInfo, IndexProgress, SyncMode, SyncResult};
use rift_protocol::configuration::HISTORY_REVISIONS_MAX;

const SYNC_REVISIONS_DEFAULT: u64 = 3;
const TICK_INTERVAL: Duration = Duration::from_millis(80);

#[derive(Debug, clap::Subcommand)]
pub(super) enum IndexCommand {
    /// Build source and documentation indexes and analyze recent Git revisions.
    #[command(group(clap::ArgGroup::new("mode").required(true).args(["initial", "full"])))]
    Sync {
        /// Reuse existing rows while building the workspace baseline.
        #[arg(long)]
        initial: bool,
        /// Rewrite the index and reanalyze the selected revisions.
        #[arg(long)]
        full: bool,
        /// Most Git revisions selected from the default branch or release window.
        #[arg(
            long,
            default_value_t = SYNC_REVISIONS_DEFAULT,
            value_name = "N",
            value_parser = clap::value_parser!(u64).range(1..=HISTORY_REVISIONS_MAX)
        )]
        max_revisions: u64,
        /// Run the sync in a detached process.
        #[arg(long)]
        background: bool,
    },
    /// Remove indexed Git revisions outside the retained windows.
    Prune {
        /// Apply to the repository and its worktrees.
        #[arg(long, required = true)]
        all: bool,
        /// Limit pruning to histories stored in linked worktrees.
        #[arg(long)]
        only_worktrees: bool,
        /// Keep this many recent revisions from the default branch or release window.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=HISTORY_REVISIONS_MAX))]
        revisions: u64,
    },
    /// Compact the workspace and repository indexes.
    Compact,
    /// Show index sizes, worktree totals, and sync status.
    Info,
}

#[derive(Debug)]
pub(super) enum IndexOutcome {
    Synced(SyncResult),
    Launched(u32),
    Pruned(usize),
    /// Compaction finished; `repository` names the shared index of a Git repository.
    Compacted {
        repository: bool,
    },
    Info(IndexInfo),
}

pub(super) async fn run(command: IndexCommand) -> Result<IndexOutcome, RiftError> {
    let root = Path::new(".");
    match command {
        IndexCommand::Sync {
            initial,
            full,
            max_revisions,
            background,
        } => {
            let mode = if full {
                SyncMode::Full
            } else {
                debug_assert!(initial);
                SyncMode::Initial
            };
            if background {
                return super::update::run_blocking(move || {
                    index_management::spawn_sync(root, mode, max_revisions)
                })
                .await
                .map(IndexOutcome::Launched);
            }
            let progress = Progress::new();
            let report = |stage| progress.report(stage);
            let result = Box::pin(index_management::sync(
                root,
                super::BUILD_CHECKOUT,
                mode,
                max_revisions,
                &report,
            ))
            .await;
            let _ = progress.terminal.clear();
            result.map(IndexOutcome::Synced)
        }
        IndexCommand::Prune {
            all,
            only_worktrees,
            revisions,
        } => {
            debug_assert!(all);
            super::update::run_blocking(move || {
                index_management::prune(root, only_worktrees, revisions)
            })
            .await
            .map(IndexOutcome::Pruned)
        }
        IndexCommand::Compact => index_management::compact(root)
            .await
            .map(|repository| IndexOutcome::Compacted { repository }),
        IndexCommand::Info => super::update::run_blocking(move || index_management::info(root))
            .await
            .map(IndexOutcome::Info),
    }
}

/// Two aligned stages that render together while a foreground sync runs.
struct Progress {
    terminal: MultiProgress,
    docs: ProgressBar,
    source: ProgressBar,
}

impl Progress {
    fn new() -> Self {
        let terminal = MultiProgress::with_draw_target(ProgressDrawTarget::stderr());
        let style = ProgressStyle::with_template("{prefix:6} [{spinner}] {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner())
            .tick_strings(&[".   ", "..  ", "... ", "....", "    ", "done"]);
        let docs = terminal.add(
            ProgressBar::new_spinner()
                .with_style(style.clone())
                .with_prefix("docs")
                .with_message("waiting for source"),
        );
        docs.enable_steady_tick(TICK_INTERVAL);
        let source = terminal.add(
            ProgressBar::new_spinner()
                .with_style(style)
                .with_prefix("source")
                .with_message("preparing"),
        );
        source.enable_steady_tick(TICK_INTERVAL);
        Self {
            terminal,
            docs,
            source,
        }
    }

    fn report(&self, stage: IndexProgress) {
        match stage {
            IndexProgress::SourcePrepared => {
                self.source.set_message("writing");
                self.docs.set_message("writing");
            }
            IndexProgress::DocumentationWritten => self.docs.finish_with_message("indexed"),
            IndexProgress::SourceIndexed => self.source.finish_with_message("indexed"),
        }
    }
}

impl fmt::Display for IndexOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Synced(result) => write!(
                formatter,
                "Indexed {}. Analyzed {} Git revision{}.",
                counts_text(result.counts.symbols, result.counts.edges),
                result.revisions_written,
                if result.revisions_written == 1 {
                    ""
                } else {
                    "s"
                }
            ),
            Self::Launched(pid) => write!(formatter, "Started index sync (pid {pid})."),
            Self::Pruned(removed) => write!(
                formatter,
                "Removed {removed} indexed Git revision{}.",
                if *removed == 1 { "" } else { "s" }
            ),
            Self::Compacted { repository: true } => {
                formatter.write_str("Compacted the repository index.")
            }
            Self::Compacted { repository: false } => {
                formatter.write_str("Compacted the workspace index.")
            }
            Self::Info(info) => display_info(info, formatter),
        }
    }
}

fn display_info(info: &IndexInfo, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    let size = info
        .workspaces
        .iter()
        .fold(info.shared_index_bytes, |total, workspace| {
            total.saturating_add(workspace.bytes)
        });
    let recorded = info
        .workspaces
        .iter()
        .filter_map(|workspace| workspace.counts.as_ref());
    let (symbols, edges, counted) = recorded.fold(
        (0_u64, 0_u64, 0_usize),
        |(symbols, edges, counted), current| {
            (
                symbols.saturating_add(current.symbols),
                edges.saturating_add(current.edges),
                counted + 1,
            )
        },
    );
    let background = if info.workspaces.iter().any(|workspace| workspace.syncing) {
        "running"
    } else {
        "idle"
    };
    writeln!(formatter, "Index: {}", index_bytes(size))?;
    writeln!(formatter, "Worktrees: {}", info.workspaces.len())?;
    writeln!(formatter, "Index sync: {background}")?;
    if counted == 0 {
        writeln!(formatter, "Indexed totals: unknown")?;
    } else {
        writeln!(
            formatter,
            "Indexed totals: {} ({counted}/{} worktrees)",
            counts_text(symbols, edges),
            info.workspaces.len()
        )?;
    }
    write!(
        formatter,
        "Shared repository index: {}",
        index_bytes(info.shared_index_bytes)
    )?;
    for workspace in &info.workspaces {
        writeln!(formatter)?;
        write!(
            formatter,
            "{} | {}",
            workspace.root.display(),
            index_bytes(workspace.bytes)
        )?;
        if let Some(counts) = &workspace.counts {
            write!(
                formatter,
                " | {}",
                counts_text(counts.symbols, counts.edges)
            )?;
        } else {
            write!(formatter, " | totals unknown")?;
        }
        if workspace.syncing {
            write!(formatter, " | syncing")?;
        }
    }
    Ok(())
}

fn counts_text(symbols: u64, edges: u64) -> String {
    let symbol_suffix = if symbols == 1 { "" } else { "s" };
    let edge_suffix = if edges == 1 { "" } else { "s" };
    format!("{symbols} symbol{symbol_suffix}, {edges} edge{edge_suffix}")
}

fn index_bytes(bytes: u64) -> String {
    const BYTES_PER_MB: u64 = 1_000_000;
    if bytes >= BYTES_PER_MB {
        return super::progress::rendered_bytes(bytes);
    }
    let hundredths = bytes / (BYTES_PER_MB / 100);
    format!("0.{hundredths:02} MB")
}

#[cfg(test)]
mod tests {
    use super::{IndexCommand, IndexOutcome};
    use crate::{Cli, CliCommand};
    use clap::Parser;

    #[test]
    fn compaction_names_the_index_it_compacted() {
        assert_eq!(
            IndexOutcome::Compacted { repository: true }.to_string(),
            "Compacted the repository index."
        );
        assert_eq!(
            IndexOutcome::Compacted { repository: false }.to_string(),
            "Compacted the workspace index."
        );
        let parsed = Cli::try_parse_from(["rift", "index", "compact"]).expect("compact");
        assert!(matches!(
            parsed.command,
            Some(CliCommand::Index {
                command: IndexCommand::Compact
            })
        ));
    }

    #[test]
    fn sync_requires_one_mode_and_defaults_to_three_revisions() {
        let initial =
            Cli::try_parse_from(["rift", "index", "sync", "--initial"]).expect("initial sync");
        assert!(matches!(
            initial.command,
            Some(CliCommand::Index {
                command: IndexCommand::Sync {
                    initial: true,
                    full: false,
                    max_revisions: 3,
                    background: false,
                }
            })
        ));
        let full = Cli::try_parse_from([
            "rift",
            "index",
            "sync",
            "--full",
            "--max-revisions=7",
            "--background",
        ])
        .expect("background sync");
        assert!(matches!(
            full.command,
            Some(CliCommand::Index {
                command: IndexCommand::Sync {
                    initial: false,
                    full: true,
                    max_revisions: 7,
                    background: true,
                }
            })
        ));
        for flags in [
            vec![],
            vec!["--initial", "--full"],
            vec!["--full", "--max-revisions=0"],
        ] {
            assert!(
                Cli::try_parse_from(["rift", "index", "sync"].into_iter().chain(flags)).is_err()
            );
        }
    }

    #[test]
    fn prune_requires_explicit_scope_and_retention() {
        for flags in [
            vec!["--revisions=3"],
            vec!["--all"],
            vec!["--all", "--revisions=0"],
        ] {
            assert!(
                Cli::try_parse_from(["rift", "index", "prune"].into_iter().chain(flags)).is_err()
            );
        }
        assert!(
            Cli::try_parse_from([
                "rift",
                "index",
                "prune",
                "--all",
                "--only-worktrees",
                "--revisions=3",
            ])
            .is_ok()
        );
    }

    #[test]
    fn index_sizes_always_use_megabytes_or_larger_units() {
        assert_eq!(super::index_bytes(0), "0.00 MB");
        assert_eq!(super::index_bytes(123_456), "0.12 MB");
        assert_eq!(super::index_bytes(12_000_000), "12 MB");
        assert_eq!(super::index_bytes(3_100_000_000), "3.1 GB");
    }
}
