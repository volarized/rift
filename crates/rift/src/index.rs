//! Local index commands and their terminal output.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use rift_error::{RiftError, errors};
use rift_mcp::index_management::{
    self, IndexProgress, SyncMode, SyncRun, SyncWarning, SyncWarningKind,
};
use rift_protocol::configuration::HISTORY_REVISIONS_MAX;
use rift_protocol::lock::{
    IndexCompactStep, IndexSyncMode, IndexSyncRequest, IndexSyncStatus, IndexSyncStep, ServerLock,
};
use rift_tracing::Readings;

use crate::style::{
    BlockRecords, Format, Glyph, Output, OutputStyle, Report, Role, SPINNER_TICK, StatusLine,
    Stream, Verbosity, begin_status_block, end_status_block, finished_style, log_prefix,
    running_style, size, status_target, thousands,
};

mod each;
mod info;

pub(super) use info::InfoReport;

use each::{EntryResult, IndexEntry, IndexOperation};

/// Which indexes an index command acts on: the current project's own by default.
#[derive(Clone, Copy, Debug, clap::Args)]
pub(super) struct IndexSelection {
    /// Also include every registered project and its profiles.
    #[arg(long)]
    projects: bool,
}

/// Which worktrees a sync builds, besides the folder it runs in.
#[derive(Clone, Debug, Default, clap::Args)]
pub(super) struct WorktreeSelection {
    /// Sync the worktree this value names, as `worktree=` does in a read context: `.`, a Git
    /// worktree name, or a folder. Repeat the option for more worktrees.
    #[arg(long, value_name = "WORKTREE")]
    worktree: Vec<String>,
    /// Sync the newest worktrees, up to `[server] workspaces`. With `--projects`, the newest
    /// worktrees of every project.
    #[arg(long)]
    worktrees: bool,
    /// Sync the registered project this name gives instead of the current project.
    #[arg(long, value_name = "NAME", conflicts_with = "projects")]
    project: Option<String>,
}

impl WorktreeSelection {
    /// The arguments a detached driver runs this selection with, after `index sync`.
    fn driver_arguments(&self, projects: bool) -> Vec<String> {
        let mut arguments = Vec::new();
        if projects {
            arguments.push("--projects".to_owned());
        }
        if self.worktrees {
            arguments.push("--worktrees".to_owned());
        }
        for value in &self.worktree {
            arguments.push(format!("--worktree={}", absolute_folder(value)));
        }
        if let Some(name) = &self.project {
            arguments.push(format!("--project={name}"));
        }
        arguments
    }

    /// Whether the selection names worktrees.
    pub(crate) const fn names_worktrees(&self) -> bool {
        self.worktrees || !self.worktree.is_empty()
    }
}

#[derive(Debug, clap::Subcommand)]
pub(super) enum IndexCommand {
    /// Build source and documentation indexes and analyze recent Git revisions. When a
    /// server serves the workspace, the sync runs in that server and the command follows it.
    Sync {
        /// Reuse existing rows while building the workspace baseline (default).
        #[arg(long, conflicts_with = "full")]
        initial: bool,
        /// Rewrite the index and reanalyze the selected revisions.
        #[arg(long)]
        full: bool,
        /// Most Git revisions to index in total, newest first, across the default branch or
        /// release window and every worktree. Without it, the sync indexes the revisions that
        /// `max_revisions` in `[providers.history]` keeps, 100 by default.
        #[arg(
            long,
            value_name = "N",
            value_parser = clap::value_parser!(u64).range(1..=HISTORY_REVISIONS_MAX)
        )]
        max_revisions: Option<u64>,
        /// Run the sync in a detached process.
        #[arg(long)]
        background: bool,
        #[command(flatten)]
        selection: IndexSelection,
        #[command(flatten)]
        worktrees: WorktreeSelection,
    },
    /// Remove indexed Git revisions outside the selected history and live checkouts.
    Prune {
        #[command(flatten)]
        selection: IndexSelection,
    },
    /// Compact the workspace and repository indexes. When a server serves the workspace, the
    /// compaction runs in that server between rebuilds and the command follows it.
    Compact {
        #[command(flatten)]
        selection: IndexSelection,
    },
    /// Show the index size, totals, and sync status of the current project and the projects
    /// it serves.
    Info {
        /// Open the projects inside the current project, with their profiles and worktrees.
        #[arg(long)]
        projects: bool,
        /// List the worktrees of the current project.
        #[arg(long)]
        worktrees: bool,
    },
}

/// What a completed index command prints.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum IndexOutcome {
    /// A foreground sync published the workspace index and analyzed Git revisions.
    Synced {
        symbols: u64,
        edges: u64,
        pages: u64,
        revisions: u64,
        /// The files the sync left out, held unparsed, or split into chunks, by kind.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<SyncWarning>,
        /// Why the worktree is not marked as indexed: its state could not be read or stored.
        #[serde(skip_serializing_if = "Option::is_none")]
        unmarked: Option<String>,
        #[serde(skip)]
        elapsed: Duration,
    },
    /// A background sync started as process `pid`.
    Launched {
        pid: u32,
        /// Whether the workspace's server runs the sync, which records its errors in the
        /// server log rather than `.rift/index-sync.log`.
        #[serde(skip)]
        served: bool,
    },
    /// A prune removed `revisions` and changed the history stores from `bytes_before` to
    /// `bytes_after`.
    Pruned {
        revisions: u64,
        bytes_before: u64,
        bytes_after: u64,
        /// Bytes the visited stores keep on their freelists, which a compaction returns.
        free_bytes: u64,
    },
    /// Compaction finished; `repository` names the shared index of a Git repository.
    Compacted {
        repository: bool,
        bytes_before: u64,
        bytes_after: u64,
    },
    /// Sizes, totals, and sync status of the listed project folders' indexes.
    Info(InfoReport),
    /// A sync of the current project and every index it serves, one entry per index.
    SyncedProjects(SyncReport),
    /// A sync of selected worktrees, one entry per worktree, with how many are indexed.
    SyncedWorktrees(WorktreeSyncReport),
    /// A compaction of the current project and every index it serves, one entry per index.
    CompactedProjects(CompactReport),
    /// A prune of the current project and every index it serves, one entry per index.
    PrunedProjects(PruneReport),
}

/// What pruning one index removed and did to its history stores' size.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename = "pruned")]
pub(super) struct PruneOutcome {
    revisions: u64,
    bytes_before: u64,
    bytes_after: u64,
    /// Bytes the visited stores keep on their freelists, which a compaction returns.
    free_bytes: u64,
}

impl From<PruneOutcome> for IndexOutcome {
    fn from(pruned: PruneOutcome) -> Self {
        Self::Pruned {
            revisions: pruned.revisions,
            bytes_before: pruned.bytes_before,
            bytes_after: pruned.bytes_after,
            free_bytes: pruned.free_bytes,
        }
    }
}

/// `rift index prune --projects`: each index's own outcome and the summed counts and sizes of
/// those that pruned.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(super) struct PruneReport {
    indexes: Vec<IndexEntry<PruneOutcome>>,
    revisions: u64,
    bytes_before: u64,
    bytes_after: u64,
    free_bytes: u64,
    /// Indexes whose prune failed.
    failed: usize,
}

impl PruneReport {
    fn read(indexes: Vec<IndexEntry<PruneOutcome>>) -> Self {
        let mut report = Self {
            indexes: Vec::new(),
            revisions: 0,
            bytes_before: 0,
            bytes_after: 0,
            free_bytes: 0,
            failed: each::failed(&indexes),
        };
        for index in &indexes {
            if let EntryResult::Done(done) = &index.result {
                report.revisions = report.revisions.saturating_add(done.revisions);
                report.bytes_before = report.bytes_before.saturating_add(done.bytes_before);
                report.bytes_after = report.bytes_after.saturating_add(done.bytes_after);
                report.free_bytes = report.free_bytes.saturating_add(done.free_bytes);
            }
        }
        report.indexes = indexes;
        report
    }

    fn lines(&self) -> Vec<StatusLine> {
        let mut lines: Vec<_> = self
            .indexes
            .iter()
            .map(|index| match &index.result {
                EntryResult::Done(done) => reclaimed(
                    StatusLine::new(Glyph::Clean)
                        .value(index.label.clone())
                        .text(": removed ")
                        .value(counted(done.revisions, "revision", "revisions"))
                        .text("."),
                    done.bytes_before,
                    done.bytes_after,
                ),
                EntryResult::Failed(failed) => each::failed_line(&index.label, &failed.error),
            })
            .collect();
        let total = self.indexes.len();
        let line = StatusLine::new(if self.failed == 0 {
            Glyph::Clean
        } else {
            Glyph::Warn
        })
        .text("Removed ")
        .value(counted(
            self.revisions,
            "indexed Git revision",
            "indexed Git revisions",
        ))
        .text(" in ")
        .value(counted(
            u64::try_from(total - self.failed).unwrap_or(u64::MAX),
            "index",
            "indexes",
        ))
        .text(".");
        let line = reclaimed(line, self.bytes_before, self.bytes_after);
        lines.push(if self.failed == 0 {
            line
        } else {
            line.text(" ")
                .value(format!("{} of {total}", self.failed))
                .text(" failed.")
        });
        lines
    }
}

/// What compacting one index did to its size.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename = "compacted")]
pub(super) struct CompactOutcome {
    /// Whether the shared repository index of a Git repository was compacted.
    repository: bool,
    bytes_before: u64,
    bytes_after: u64,
}

/// `rift index compact --projects`: each index's own outcome and the summed sizes of those that
/// compacted.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(super) struct CompactReport {
    indexes: Vec<IndexEntry<CompactOutcome>>,
    bytes_before: u64,
    bytes_after: u64,
    /// Indexes whose compaction failed.
    failed: usize,
}

impl CompactReport {
    fn read(indexes: Vec<IndexEntry<CompactOutcome>>) -> Self {
        let (bytes_before, bytes_after) =
            indexes
                .iter()
                .fold((0_u64, 0_u64), |(before, after), index| {
                    match &index.result {
                        EntryResult::Done(done) => (
                            before.saturating_add(done.bytes_before),
                            after.saturating_add(done.bytes_after),
                        ),
                        EntryResult::Failed(_) => (before, after),
                    }
                });
        Self {
            failed: each::failed(&indexes),
            indexes,
            bytes_before,
            bytes_after,
        }
    }

    fn lines(&self) -> Vec<StatusLine> {
        let mut lines: Vec<_> = self
            .indexes
            .iter()
            .map(|index| match &index.result {
                EntryResult::Done(done) => StatusLine::new(Glyph::Clean)
                    .value(index.label.clone())
                    .text(": ")
                    .value(size(done.bytes_before))
                    .text(" to ")
                    .value(size(done.bytes_after))
                    .text("."),
                EntryResult::Failed(failed) => each::failed_line(&index.label, &failed.error),
            })
            .collect();
        let total = self.indexes.len();
        let line = StatusLine::new(if self.failed == 0 {
            Glyph::Clean
        } else {
            Glyph::Warn
        })
        .text("Compacted ")
        .value(counted(
            u64::try_from(total - self.failed).unwrap_or(u64::MAX),
            "index",
            "indexes",
        ))
        .text(".");
        let line = reclaimed(line, self.bytes_before, self.bytes_after);
        lines.push(if self.failed == 0 {
            line
        } else {
            line.text(" ")
                .value(format!("{} of {total}", self.failed))
                .text(" failed.")
        });
        lines
    }
}

/// `rift index sync --projects`: each index's own outcome and the totals of those that synced.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(super) struct SyncReport {
    indexes: Vec<IndexEntry<SyncOutcome>>,
    symbols: u64,
    edges: u64,
    pages: u64,
    revisions: u64,
    /// Indexes whose sync failed.
    failed: usize,
    #[serde(skip)]
    elapsed: Duration,
}

/// What a sync of one index ended with: published, or started in the background.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum SyncOutcome {
    Synced {
        symbols: u64,
        edges: u64,
        pages: u64,
        revisions: u64,
        /// The files the sync left out, held unparsed, or split into chunks, by kind.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<SyncWarning>,
        /// Why the worktree is not marked as indexed: its state could not be read or stored.
        #[serde(skip_serializing_if = "Option::is_none")]
        unmarked: Option<String>,
        #[serde(skip)]
        elapsed: Duration,
    },
    Launched {
        pid: u32,
        #[serde(skip)]
        served: bool,
    },
}

impl From<SyncOutcome> for IndexOutcome {
    fn from(outcome: SyncOutcome) -> Self {
        match outcome {
            SyncOutcome::Synced {
                symbols,
                edges,
                pages,
                revisions,
                warnings,
                unmarked,
                elapsed,
            } => Self::Synced {
                symbols,
                edges,
                pages,
                revisions,
                warnings,
                unmarked,
                elapsed,
            },
            SyncOutcome::Launched { pid, served } => Self::Launched { pid, served },
        }
    }
}

impl SyncReport {
    fn read(indexes: Vec<IndexEntry<SyncOutcome>>, elapsed: Duration) -> Self {
        let mut report = Self {
            indexes: Vec::new(),
            symbols: 0,
            edges: 0,
            pages: 0,
            revisions: 0,
            failed: each::failed(&indexes),
            elapsed,
        };
        for index in &indexes {
            if let EntryResult::Done(SyncOutcome::Synced {
                symbols,
                edges,
                pages,
                revisions,
                ..
            }) = &index.result
            {
                report.symbols = report.symbols.saturating_add(*symbols);
                report.edges = report.edges.saturating_add(*edges);
                report.pages = report.pages.saturating_add(*pages);
                report.revisions = report.revisions.saturating_add(*revisions);
            }
        }
        report.indexes = indexes;
        report
    }

    fn lines(&self) -> Vec<StatusLine> {
        let mut lines: Vec<_> = self
            .indexes
            .iter()
            .map(|index| match &index.result {
                EntryResult::Done(SyncOutcome::Synced {
                    symbols,
                    edges,
                    revisions,
                    ..
                }) => StatusLine::new(Glyph::Ok)
                    .value(index.label.clone())
                    .text(": ")
                    .value(counted(*symbols, "symbol", "symbols"))
                    .text(", ")
                    .value(counted(*edges, "edge", "edges"))
                    .text(", ")
                    .value(counted(*revisions, "Git revision", "Git revisions"))
                    .text("."),
                EntryResult::Done(SyncOutcome::Launched { pid, .. }) => {
                    StatusLine::new(Glyph::Start)
                        .value(index.label.clone())
                        .text(": started (pid ")
                        .value(pid.to_string())
                        .text(").")
                }
                EntryResult::Failed(failed) => each::failed_line(&index.label, &failed.error),
            })
            .collect();
        let total = self.indexes.len();
        let line = StatusLine::new(if self.failed == 0 {
            Glyph::Ok
        } else {
            Glyph::Warn
        })
        .text("Indexed ")
        .value(counted(self.symbols, "symbol", "symbols"))
        .text(", ")
        .value(counted(self.edges, "edge", "edges"))
        .text(" in ")
        .value(counted(
            u64::try_from(total - self.failed).unwrap_or(u64::MAX),
            "index",
            "indexes",
        ))
        .text(". Analyzed ")
        .value(counted(self.revisions, "Git revision", "Git revisions"))
        .text(".");
        let line = if self.failed == 0 {
            line
        } else {
            line.text(" ")
                .value(format!("{} of {total}", self.failed))
                .text(" failed.")
        };
        lines.push(
            line.text(" ")
                .styled(Role::Muted, format!("({:.1}s)", self.elapsed.as_secs_f64())),
        );
        lines
    }
}

/// The summed size of every index file `rift index info` counts.
fn index_size(root: &Path) -> Result<u64, RiftError> {
    let info = index_management::info(root)?;
    Ok(info
        .workspaces
        .iter()
        .fold(info.shared_index_bytes(), |total, row| {
            total.saturating_add(row.bytes)
        }))
}

pub(super) async fn run(
    command: IndexCommand,
    output: &Output,
    readings: Option<Readings>,
) -> Result<IndexOutcome, RiftError> {
    let root = Path::new(".");
    match command {
        IndexCommand::Sync {
            initial: _,
            full,
            max_revisions,
            background,
            selection,
            worktrees,
        } => {
            let mode = if full {
                SyncMode::Full
            } else {
                SyncMode::Initial
            };
            let sync = (mode, max_revisions);
            if worktrees.names_worktrees() || worktrees.project.is_some() {
                return sync_worktrees(
                    &worktrees,
                    selection.projects,
                    (sync, background),
                    (output, readings),
                )
                .await;
            }
            if !selection.projects {
                return sync_and_record(
                    (&SyncRun::default(), root),
                    sync,
                    background,
                    output,
                    readings,
                )
                .await
                .map(IndexOutcome::from);
            }
            if background {
                return launch_projects(sync).await;
            }
            sync_projects(sync, output, readings).await
        }
        IndexCommand::Prune { selection } => {
            let mut run = PruneCommand::default();
            if !selection.projects {
                let result = prune_index(&mut run, &each::Target::current(), output).await;
                run.warn_skipped(output).await?;
                return result.map(IndexOutcome::from);
            }
            let entries = each::for_each_index(output, async |target: &each::Target| {
                prune_index(&mut run, target, output).await
            })
            .await?;
            run.warn_skipped(output).await?;
            let failure = each::incomplete(IndexOperation::Prune, &entries);
            let outcome = IndexOutcome::PrunedProjects(PruneReport::read(entries));
            if let Some(failure) = failure {
                output.report(IndexOperation::Prune.command(), &outcome);
                return Err(failure);
            }
            Ok(outcome)
        }
        IndexCommand::Compact { selection } => {
            if !selection.projects {
                return compact_index(root, output).await.map(|compacted| {
                    IndexOutcome::Compacted {
                        repository: compacted.repository,
                        bytes_before: compacted.bytes_before,
                        bytes_after: compacted.bytes_after,
                    }
                });
            }
            let entries = each::for_each_index(output, async |target: &each::Target| {
                compact_index(&target.root, output).await
            })
            .await?;
            let failure = each::incomplete(IndexOperation::Compact, &entries);
            let outcome = IndexOutcome::CompactedProjects(CompactReport::read(entries));
            if let Some(failure) = failure {
                output.report(IndexOperation::Compact.command(), &outcome);
                return Err(failure);
            }
            Ok(outcome)
        }
        IndexCommand::Info {
            projects,
            worktrees,
        } => info::read(projects, worktrees)
            .await
            .map(IndexOutcome::Info),
    }
}

/// Syncs the index at `root`: in the server that serves it, else in this process, as the
/// next sync of `run`.
async fn sync_index(
    (run, root): (&SyncRun, &Path),
    (mode, max_revisions): (SyncMode, Option<u64>),
    background: bool,
    output: &Output,
    readings: Option<Readings>,
) -> Result<SyncOutcome, RiftError> {
    if let Some(lock) = rift_mcp::read_serving(root) {
        let request = IndexSyncRequest {
            mode: match mode {
                SyncMode::Full => IndexSyncMode::Full,
                SyncMode::Initial => IndexSyncMode::Initial,
            },
            max_revisions,
        };
        return served_sync((&lock, root), request, background, output).await;
    }
    if background {
        let launch = root.to_path_buf();
        return super::update::run_blocking(move || {
            index_management::spawn_sync(&launch, (mode, max_revisions), &[])
        })
        .await
        .map(|pid| SyncOutcome::Launched { pid, served: false })
        .map_err(|error| served_refusal(root, error));
    }
    let started = Instant::now();
    let progress = Arc::new(SyncProgress::new(*output, readings));
    let ticker = progress.tick_every(READING_INTERVAL);
    let report = |stage| progress.report(stage);
    let result = Box::pin(index_management::sync_in(
        run,
        root,
        super::BUILD_CHECKOUT,
        (mode, max_revisions),
        &report,
    ))
    .await;
    ticker.abort();
    let _ = ticker.await;
    let result = result.map_err(|error| served_refusal(root, error))?;
    let revisions = u64::try_from(result.revisions_written).unwrap_or(u64::MAX);
    let pages = progress.finish();
    drop(progress);
    warn(output, &result.warnings);
    Ok(SyncOutcome::Synced {
        symbols: result.counts.symbols,
        edges: result.counts.edges,
        pages,
        revisions,
        warnings: result.warnings,
        unmarked: None,
        elapsed: started.elapsed(),
    })
}

/// Syncs the current project and every index it serves, one after another so one sync
/// holds memory at a time. A failed index leaves the others to sync; the outcome is
/// printed whole before the error that names each failed index.
async fn sync_projects(
    sync: (SyncMode, Option<u64>),
    output: &Output,
    readings: Option<Readings>,
) -> Result<IndexOutcome, RiftError> {
    let started = Instant::now();
    let run = SyncRun::default();
    let entries = each::for_each_index(output, async |target: &each::Target| {
        Box::pin(sync_and_record(
            (&run, &target.root),
            sync,
            false,
            output,
            readings.clone(),
        ))
        .await
    })
    .await?;
    let failure = each::incomplete(IndexOperation::Sync, &entries);
    let outcome = IndexOutcome::SyncedProjects(SyncReport::read(entries, started.elapsed()));
    if let Some(failure) = failure {
        output.report(IndexOperation::Sync.command(), &outcome);
        return Err(failure);
    }
    Ok(outcome)
}

/// Syncs the worktrees `worktrees` selects in the current project, the project it names, or
/// with `projects` every project, one after another. One selected folder answers as a plain
/// sync does; more answer as a report of one entry each.
async fn sync_worktrees(
    worktrees: &WorktreeSelection,
    projects: bool,
    (sync, background): ((SyncMode, Option<u64>), bool),
    (output, readings): (&Output, Option<Readings>),
) -> Result<IndexOutcome, RiftError> {
    let started = Instant::now();
    let bases = if projects || worktrees.project.is_some() {
        let mut bases = each::served_targets()
            .await?
            .into_iter()
            .filter(|target| target.profile.is_none())
            .collect::<Vec<_>>();
        if let Some(name) = &worktrees.project {
            bases.retain(|target| target.project.as_deref() == Some(name.as_str()));
            if bases.is_empty() {
                return errors::cli::index_operation_incomplete()
                    .operation("sync")
                    .failed(1_u64)
                    .total(1_u64)
                    .detail(format!("no registered project is named {name}"))
                    .fail();
            }
        }
        bases
    } else {
        vec![each::Target::current()]
    };
    let selection = worktrees.clone();
    let selected =
        super::update::run_blocking(move || selected_worktrees(bases, &selection)).await?;
    if worktrees.names_worktrees() && !background {
        return sync_listed_worktrees(selected, worktrees, sync, (output, readings)).await;
    }
    let targets: Vec<each::Target> = selected.into_iter().map(|(target, _)| target).collect();
    let run = SyncRun::over(targets.iter().map(|target| target.root.clone()).collect());
    if let [target] = targets.as_slice()
        && !projects
        && worktrees.project.is_none()
    {
        return sync_and_record((&run, &target.root), sync, background, output, readings)
            .await
            .map(IndexOutcome::from);
    }
    // Unserved targets build one after another in one detached driver that carries the whole
    // selection, never one process each.
    let driven = background
        && targets
            .iter()
            .any(|target| rift_mcp::read_serving(&target.root).is_none());
    if driven {
        let launch = worktrees.driver_arguments(projects);
        let root = project_root(Path::new("."));
        return super::update::run_blocking(move || {
            index_management::spawn_sync(&root, sync, &launch)
        })
        .await
        .map(|pid| IndexOutcome::Launched { pid, served: false });
    }
    let entries = each::for_each_target(output, targets, async |target: &each::Target| {
        Box::pin(sync_and_record(
            (&run, &target.root),
            sync,
            background,
            output,
            readings.clone(),
        ))
        .await
    })
    .await;
    let failure = each::incomplete(IndexOperation::Sync, &entries);
    let outcome = IndexOutcome::SyncedProjects(SyncReport::read(entries, started.elapsed()));
    if let Some(failure) = failure {
        output.report(IndexOperation::Sync.command(), &outcome);
        return Err(failure);
    }
    Ok(outcome)
}

/// The first eight hex digits of a commit id.
fn short_head(head: &str) -> &str {
    head.get(..8).unwrap_or(head)
}

/// The name a worktree is listed by: its Git name, `.` for the main worktree.
fn worktree_name(entry: &index_management::WorktreeEntry) -> &str {
    entry.name.as_deref().unwrap_or(".")
}

/// Prints `line` on stderr, where the stage lines print: with the time where stderr cannot
/// redraw, as the other stage lines of a log read.
fn progress_line(output: &Output, line: &StatusLine) {
    if output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet {
        let prefix = if output.stderr.redraw {
            String::new()
        } else {
            log_prefix()
        };
        output.write_text(
            Stream::Stderr,
            &format!("{prefix}{}\n", line.render(output.stderr)),
        );
    }
}

/// `output` with the stage lines of a sync left out: a worktree sync prints its own lines.
const fn without_stages(output: &Output) -> Output {
    let mut quiet = *output;
    quiet.stderr.verbosity = Verbosity::Quiet;
    quiet
}

/// One repository a worktree sync touches, with the worktrees it held when the sync began.
struct SyncedRepository {
    /// The folder of the main worktree.
    main: PathBuf,
    /// How many worktrees the repository's server keeps indexed.
    limit: u64,
    /// The worktrees as the last read found them.
    states: Vec<index_management::WorktreeEntry>,
}

/// Reads the worktrees of the repository that holds `folder`.
async fn read_worktrees(
    folder: PathBuf,
) -> Result<Vec<index_management::WorktreeEntry>, RiftError> {
    super::update::run_blocking(move || index_management::worktree_states(&folder)).await
}

/// The line that opens a worktree sync: what builds and where, or that nothing is to be built.
fn worktree_header(
    first: &SyncedRepository,
    plan: &[(each::Target, usize, bool)],
    newest: bool,
    repositories: &[SyncedRepository],
) -> String {
    let building: Vec<_> = plan.iter().filter(|(_, _, skipped)| !skipped).collect();
    if building.is_empty() {
        return "Nothing to do: every selected worktree is indexed already".to_owned();
    }
    let place = if rift_mcp::read_serving(&first.main).is_some() {
        " in the server of "
    } else {
        " of "
    };
    let place = format!("{place}{}", shown_folder(&first.main));
    let total = u64::try_from(first.states.len()).unwrap_or(u64::MAX);
    if newest && total > first.limit {
        return format!(
            "Indexing the {} newest of {total} worktrees{place}",
            first.limit
        );
    }
    if let [(target, index, _)] = building.as_slice() {
        let name = repositories[*index]
            .states
            .iter()
            .find(|entry| entry.root == target.root)
            .map_or("?", worktree_name);
        return format!("Indexing worktree {}{place}", rift_core::visible(name));
    }
    let count = u64::try_from(building.len()).unwrap_or(u64::MAX);
    format!(
        "Indexing {}{place}",
        counted(count, "worktree", "worktrees")
    )
}

/// The repositories the selected worktrees belong to, and for each worktree the repository
/// it is in and whether the sync skips it.
async fn plan_worktrees(
    selected: Vec<(each::Target, bool)>,
    reindex: bool,
) -> Result<(Vec<SyncedRepository>, Vec<(each::Target, usize, bool)>), RiftError> {
    let mut repositories: Vec<SyncedRepository> = Vec::new();
    let mut plan = Vec::new();
    for (target, skippable) in selected {
        let states = read_worktrees(target.root.clone()).await?;
        let main = states
            .iter()
            .find(|entry| entry.name.is_none())
            .map_or_else(|| target.root.clone(), |entry| entry.root.clone());
        let index = if let Some(index) = repositories
            .iter()
            .position(|repository| repository.main == main)
        {
            index
        } else {
            let limit = worktree_limit(&main, &states)?;
            repositories.push(SyncedRepository {
                main,
                limit,
                states: states.clone(),
            });
            repositories.len() - 1
        };
        let entry = states
            .iter()
            .find(|entry| entry.root == target.root)
            .cloned();
        // A sync skips a worktree only when its index matches the live files and nothing asks
        // for another build: not a full sync, not a revision window.
        let current = !reindex
            && skippable
            && match entry {
                Some(entry) => {
                    super::update::run_blocking(move || index_management::worktree_current(&entry))
                        .await?
                }
                None => false,
            };
        plan.push((target, index, current));
    }
    Ok((repositories, plan))
}

/// Prints a line for each worktree that leaves the index of `repository` when the worktree at
/// `built` is indexed.
fn print_leavers(output: &Output, repository: &SyncedRepository, built: &Path) {
    let limit = usize::try_from(repository.limit).unwrap_or(usize::MAX);
    for left in index_management::leaving_worktrees(&repository.states, built, limit) {
        progress_line(
            output,
            &StatusLine::new(Glyph::Eject)
                .text("Worktree ")
                .value(rift_core::visible(worktree_name(&left)).into_owned())
                .text(format!(
                    " leaves the index: the oldest of the {}, last active {}",
                    repository.limit,
                    activity_date(left.activity)
                )),
        );
    }
}

/// The line that says which index a build starts from and how many files differ from it.
fn start_line(start: &index_management::SyncStart) -> StatusLine {
    let name = rift_core::visible(start.from.as_deref().unwrap_or("."));
    let line = StatusLine::new(Glyph::Info).text("Starts from the index of ");
    let line = if start.own {
        line.value(name.into_owned()).text(" on disk")
    } else {
        line.text("worktree ").value(name.into_owned())
    };
    line.text(", ")
        .value(counted(start.files_differ, "file", "files"))
        .text(if start.files_differ == 1 {
            " differs"
        } else {
            " differ"
        })
}

/// The line of a worktree the sync skipped for being indexed at its `HEAD`.
fn skipped_line(name: &str, head: Option<String>) -> StatusLine {
    StatusLine::new(Glyph::Skip)
        .text("Worktree ")
        .value(name.to_owned())
        .text(" is indexed at HEAD ")
        .value(short_head(&head.unwrap_or_default()).to_owned())
}

/// The line of a worktree the sync built.
fn built_line(
    name: &str,
    head: &str,
    (symbols, edges): (u64, u64),
    elapsed: Duration,
) -> StatusLine {
    StatusLine::new(Glyph::Ok)
        .text("Worktree ")
        .value(name.to_owned())
        .text(" indexed at HEAD ")
        .value(short_head(head).to_owned())
        .text(": ")
        .value(counted(symbols, "symbol", "symbols"))
        .text(", ")
        .value(counted(edges, "edge", "edges"))
        .text(", ")
        .value(format!("{:.1} s", elapsed.as_secs_f64()))
}

/// A worktree as it is before a sync, with the number of worktrees its repository keeps
/// indexed.
type WorktreeBeforeSync = (index_management::MeasuredWorktree, usize);

/// The worktree at `root` as it is now. `None` where `root` is no worktree: a folder outside
/// Git. A project folder has its own state within each checkout.
///
/// # Errors
/// Reports a worktree state or a working tree status that cannot be read.
async fn worktree_before_sync(root: &Path) -> Result<Option<WorktreeBeforeSync>, RiftError> {
    let root = root.to_path_buf();
    super::update::run_blocking(move || {
        let Some(measured) = index_management::MeasuredWorktree::read(&root)? else {
            return Ok(None);
        };
        let limit = worktree_limit(&root, &index_management::worktree_states(&root)?)?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        Ok(Some((measured, limit)))
    })
    .await
}

/// Runs `build`, a sync of the worktree `before` was read from, and stores the worktree as
/// indexed when it succeeds: at the commit and the working tree `before` holds, so that a
/// commit or an edit made while the build runs leaves the worktree to the next sync. Answers
/// what `build` ended with, and why the state could not be stored, if so.
async fn build_and_record(
    before: Option<WorktreeBeforeSync>,
    build: impl Future<Output = Result<SyncOutcome, RiftError>>,
) -> (Result<SyncOutcome, RiftError>, Option<RiftError>) {
    let result = build.await;
    let (Ok(SyncOutcome::Synced { symbols, edges, .. }), Some((measured, limit))) =
        (&result, before)
    else {
        return (result, None);
    };
    let totals = (*symbols, *edges);
    let stored = super::update::run_blocking(move || {
        index_management::record_worktree_synced(measured, totals, limit)
    })
    .await;
    (result, stored.err())
}

/// Syncs the index at `root` as [`sync_index`] does and stores the worktree there as indexed,
/// so that `rift index info` names it as such without a server. The index is built also when
/// the state cannot be read or stored: a line on stderr and the outcome's `unmarked` say why.
/// A background sync stores the state in the process that builds.
async fn sync_and_record(
    (run, root): (&SyncRun, &Path),
    sync: (SyncMode, Option<u64>),
    background: bool,
    output: &Output,
    readings: Option<Readings>,
) -> Result<SyncOutcome, RiftError> {
    let syncing = Box::pin(sync_index((run, root), sync, background, output, readings));
    if background {
        return syncing.await;
    }
    let (before, unread) = match worktree_before_sync(root).await {
        Ok(before) => (before, None),
        Err(error) => (None, Some(error)),
    };
    let (mut result, unstored) = build_and_record(before, syncing).await;
    if let Ok(SyncOutcome::Synced { unmarked, .. }) = &mut result
        && let Some(error) = unread.or(unstored)
    {
        let reason = error.to_string();
        progress_line(
            output,
            &StatusLine::new(Glyph::Warn)
                .text("The index is built, but its worktree is not marked as indexed: ")
                .text(reason.as_str()),
        );
        *unmarked = Some(reason);
    }
    result
}

/// Syncs the selected worktrees in the foreground, one after another, and reports each:
/// the worktrees that leave the index, the index the build starts from, the worktree built,
/// and how many of the repository's worktrees are indexed now. A worktree only the newest
/// selection reached is skipped while its index matches its files; a full sync or a revision
/// window skips none.
///
/// The worktrees of one repository build together, the main one first, so that the linked
/// ones can be laid over its index; see [`SyncRun`].
async fn sync_listed_worktrees(
    selected: Vec<(each::Target, bool)>,
    worktrees: &WorktreeSelection,
    sync: (SyncMode, Option<u64>),
    (output, readings): (&Output, Option<Readings>),
) -> Result<IndexOutcome, RiftError> {
    let reindex = matches!(sync.0, SyncMode::Full) || sync.1.is_some();
    let (mut repositories, plan) = plan_worktrees(selected, reindex).await?;
    if let Some(first) = repositories.first() {
        let line = worktree_header(first, &plan, worktrees.worktrees, &repositories);
        progress_line(output, &StatusLine::new(Glyph::Library).text(line));
    }
    let stages = without_stages(output);
    let mut synced: Vec<(PathBuf, Duration)> = Vec::new();
    let mut failures = Vec::new();
    let built = plan.iter().filter(|(_, _, skipped)| !skipped);
    let run = SyncRun::over(built.map(|(target, ..)| target.root.clone()).collect());
    let mut order: Vec<_> = plan.iter().collect();
    order.sort_by_key(|(target, index, _)| (*index, target.root != repositories[*index].main));
    for (target, index, skipped) in order {
        let entry = repositories[*index]
            .states
            .iter()
            .find(|entry| entry.root == target.root)
            .cloned();
        let name = entry.as_ref().map_or_else(
            || shown_folder(&target.root),
            |entry| rift_core::visible(worktree_name(entry)).into_owned(),
        );
        if *skipped {
            progress_line(
                output,
                &skipped_line(&name, entry.and_then(|entry| entry.head)),
            );
            continue;
        }
        print_leavers(output, &repositories[*index], &target.root);
        let root = target.root.clone();
        if let Some(start) =
            super::update::run_blocking(move || index_management::sync_start(&root)).await?
        {
            progress_line(output, &start_line(&start));
        }
        let syncing = Box::pin(sync_index(
            (&run, &target.root),
            sync,
            false,
            &stages,
            readings.clone(),
        ));
        // Read before the build: nobody waits for a build whose state cannot be stored then.
        let before = worktree_before_sync(&target.root).await?;
        let (result, unstored) = build_and_record(before, syncing).await;
        if let Some(error) = unstored {
            return Err(error);
        }
        let after = read_worktrees(target.root.clone()).await?;
        let repository = &mut repositories[*index];
        repository.states = after;
        match result {
            Ok(SyncOutcome::Synced {
                symbols,
                edges,
                elapsed,
                warnings,
                ..
            }) => {
                warn(output, &warnings);
                let head = repository
                    .states
                    .iter()
                    .find(|entry| entry.root == target.root)
                    .and_then(|entry| entry.built.clone())
                    .unwrap_or_default();
                progress_line(output, &built_line(&name, &head, (symbols, edges), elapsed));
                synced.push((target.root.clone(), elapsed));
            }
            Ok(SyncOutcome::Launched { .. }) => {}
            Err(error) => {
                if let Some(refusal) = typed_refusal(error, &name, &mut failures, output) {
                    return Err(refusal);
                }
            }
        }
    }
    worktree_outcome(
        (&plan, &repositories, &synced, failures),
        worktrees.worktrees,
        output,
    )
}

/// What a worktree sync ends with: the plan, the repositories as they stand, the builds that
/// finished, and the failures.
type WorktreeResult<'a> = (
    &'a [(each::Target, usize, bool)],
    &'a [SyncedRepository],
    &'a [(PathBuf, Duration)],
    Vec<(String, each::Failed)>,
);

/// The answer of a worktree sync: the report with the note of the limit, or, when a worktree
/// failed, the report followed by the incomplete-operation error that names each failure.
fn worktree_outcome(
    (plan, repositories, synced, failures): WorktreeResult<'_>,
    newest: bool,
    output: &Output,
) -> Result<IndexOutcome, RiftError> {
    let report = WorktreeSyncReport::read(
        plan.iter()
            .map(|(target, index, _)| (target.root.clone(), *index))
            .collect(),
        repositories,
        synced,
        newest,
    );
    if newest && report.unindexed() > 0 {
        let older = report.unindexed();
        progress_line(
            output,
            &StatusLine::new(Glyph::Caution).text(format!(
                "{} not indexed.",
                counted(older, "older worktree is", "older worktrees are")
            )),
        );
    }
    let outcome = IndexOutcome::SyncedWorktrees(report);
    if let Some(error) = each::summary(
        IndexOperation::Sync,
        plan.len(),
        failures
            .iter()
            .map(|(name, failure)| (name.as_str(), failure)),
    ) {
        output.report(IndexOperation::Sync.command(), &outcome);
        return Err(error);
    }
    Ok(outcome)
}

/// Sorts the failure of one worktree's sync: the server's limit refusal is returned as it is,
/// typed, because it has a message and an action of its own and stops the sync; any other
/// failure is printed and noted in `failures` for the incomplete-operation error at the end.
fn typed_refusal(
    error: RiftError,
    name: &str,
    failures: &mut Vec<(String, each::Failed)>,
    output: &Output,
) -> Option<RiftError> {
    if error.slug() == errors::cli::index_worktree_limit::SLUG {
        return Some(error);
    }
    let failure = each::Failed::from_error(error);
    progress_line(output, &each::failed_line(name, &failure.error));
    failures.push((name.to_owned(), failure));
    None
}

/// The day, as `2026-11-02`, of an activity time in milliseconds since the Unix epoch.
fn activity_date(activity: u64) -> String {
    i64::try_from(activity)
        .ok()
        .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
        .map_or_else(String::new, |time| {
            time.to_string().chars().take(10).collect()
        })
}

/// `rift index sync --worktree` and `--worktrees`: the worktrees the sync selected as they
/// stand, and how many of the repository's worktrees are indexed.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(super) struct WorktreeSyncReport {
    worktrees: Vec<SyncedWorktree>,
    indexed: u64,
    total: u64,
    /// How many worktrees the server keeps indexed.
    #[serde(skip)]
    limit: u64,
    /// The newest worktree that is not indexed, which the note offers to index.
    #[serde(skip)]
    next: Option<String>,
    /// Whether the note under the count is printed.
    #[serde(skip)]
    note: bool,
}

/// One worktree a sync selected, as it stands after the sync.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct SyncedWorktree {
    /// The `worktree=` value that names it in a read context.
    context: String,
    path: PathBuf,
    /// The branch it has; absent in the sense of `null` when `HEAD` is detached.
    branch: Option<String>,
    head: Option<String>,
    /// `indexed`, `indexing`, `queued` or `not_indexed`.
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edges: Option<u64>,
    /// How long this sync took; absent for a worktree it skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
}

impl WorktreeSyncReport {
    fn read(
        selected: Vec<(PathBuf, usize)>,
        repositories: &[SyncedRepository],
        synced: &[(PathBuf, Duration)],
        note: bool,
    ) -> Self {
        let mut report = Self {
            worktrees: Vec::new(),
            indexed: 0,
            total: 0,
            limit: repositories.first().map_or(0, |first| first.limit),
            next: None,
            note,
        };
        for (position, repository) in repositories.iter().enumerate() {
            for entry in &repository.states {
                report.total += 1;
                if matches!(entry.state, index_management::WorktreeState::Indexed { .. }) {
                    report.indexed += 1;
                } else if report.next.is_none() && position == 0 {
                    report.next = Some(worktree_name(entry).to_owned());
                }
            }
        }
        for (root, index) in selected {
            let Some(entry) = repositories[index]
                .states
                .iter()
                .find(|entry| entry.root == root)
            else {
                continue;
            };
            let (state, symbols, edges) = match &entry.state {
                index_management::WorktreeState::Indexed { symbols, edges, .. } => {
                    ("indexed", Some(*symbols), Some(*edges))
                }
                index_management::WorktreeState::Indexing { .. } => ("indexing", None, None),
                index_management::WorktreeState::Queued => ("queued", None, None),
                index_management::WorktreeState::NotIndexed => ("not_indexed", None, None),
            };
            report.worktrees.push(SyncedWorktree {
                context: format!("worktree={}", worktree_name(entry)),
                path: rift_core::without_verbatim_prefix(&entry.root).to_path_buf(),
                branch: entry.branch.clone(),
                head: entry.head.clone(),
                state: state.to_owned(),
                symbols,
                edges,
                elapsed_ms: synced
                    .iter()
                    .find(|(folder, _)| *folder == root)
                    .map(|(_, elapsed)| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
            });
        }
        report
    }

    /// The worktrees the limit leaves out of the index.
    const fn unindexed(&self) -> u64 {
        self.total - self.indexed
    }

    /// Whether the limit, not a build, keeps worktrees out of the index.
    const fn limited(&self) -> bool {
        self.unindexed() > 0 && self.total > self.limit
    }

    fn lines(&self) -> Vec<StatusLine> {
        let star = if self.limited() { " *" } else { "" };
        let mut lines = vec![
            StatusLine::bare()
                .plain("Worktrees: ")
                .value(format!("{}/{}", self.indexed, self.total))
                .plain(format!(" indexed{star}")),
        ];
        let (true, true, Some(next)) = (self.note, self.limited(), self.next.as_deref()) else {
            return lines;
        };
        let text = |line: &str| StatusLine::bare().plain(line.to_owned());
        lines.extend([
            text(""),
            text(&format!(
                "* This server keeps the {} newest worktrees indexed. Raise the limit in rift.toml by running:",
                self.limit
            )),
            text(""),
            StatusLine::bare()
                .plain("    ")
                .command(format!("rift config set server.workspaces {}", self.total)),
            text(""),
            text("  The running server uses the new limit at once. It does not restart."),
            text(""),
        ]);
        match rift_core::index_sync_command(next) {
            Some(command) => lines.extend([
                text("  Or index a specific worktree by running (the oldest indexed worktree leaves the index):"),
                text(""),
                StatusLine::bare().plain("    ").command(command),
            ]),
            None => lines.push(text(
                "  Or read a specific worktree directly to index it (the oldest indexed worktree leaves the index).",
            )),
        }
        lines
    }
}

/// The worktree folders `selection` names in each base project, the newest ones up to the
/// project's `[server] workspaces` first; a base with no worktree option stays as it is. A
/// folder only the newest selection reached is marked: a sync skips it while it is indexed at
/// its current `HEAD`.
fn selected_worktrees(
    bases: Vec<each::Target>,
    selection: &WorktreeSelection,
) -> Result<Vec<(each::Target, bool)>, RiftError> {
    let mut targets: Vec<(each::Target, bool)> = Vec::new();
    for base in bases {
        if !selection.names_worktrees() {
            targets.push((base, false));
            continue;
        }
        let states = index_management::worktree_states(&base.root)?;
        let mut folders = Vec::new();
        if selection.worktrees {
            let limit = worktree_limit(&base.root, &states)?;
            let limit = usize::try_from(limit).unwrap_or(usize::MAX).max(1);
            folders.extend(
                states
                    .iter()
                    .take(limit)
                    .map(|entry| (entry.root.clone(), true)),
            );
        }
        for value in &selection.worktree {
            let named = absolute_folder(value);
            let folder = index_management::project_worktree_folder(&base.root, &named)
                .map_err(|error| unknown_worktree(error, value, &states))?;
            folders.push((folder, false));
        }
        for (folder, newest) in folders {
            if newest && !folder.is_dir() {
                eprintln!(
                    "skipping worktree {}: project folder missing",
                    shown_folder(&folder)
                );
                continue;
            }
            let folder = if newest {
                index_management::project_worktree_folder(&base.root, &folder.to_string_lossy())?
            } else {
                folder
            };
            if let Some((_, skippable)) =
                targets.iter_mut().find(|(target, _)| target.root == folder)
            {
                *skippable &= newest;
                continue;
            }
            let name = states
                .iter()
                .find(|entry| entry.root == folder)
                .map_or_else(
                    || shown_folder(&folder),
                    |entry| entry.name.clone().unwrap_or_else(|| ".".to_owned()),
                );
            targets.push((
                each::Target {
                    label: format!("{} worktree {name}", base.label),
                    project: base.project.clone(),
                    profile: base.profile.clone(),
                    path: folder.clone(),
                    root: folder,
                },
                newest,
            ));
        }
    }
    Ok(targets)
}

/// `folder` as a status line names it.
fn shown_folder(folder: &Path) -> String {
    let folder = rift_core::without_verbatim_prefix(folder).display();
    rift_core::visible(&folder.to_string()).into_owned()
}

/// The refusal of a `--worktree` value the repository has no worktree for, listing the
/// worktrees as `worktree=` values with their folders and branches.
fn unknown_worktree(
    error: RiftError,
    value: &str,
    states: &[index_management::WorktreeEntry],
) -> RiftError {
    if error.slug() != errors::server::context_worktree_unknown::SLUG {
        return error;
    }
    let context = |entry: &index_management::WorktreeEntry| {
        format!(
            "worktree={}",
            rift_core::visible(entry.name.as_deref().unwrap_or("."))
        )
    };
    let widest = |text: &dyn Fn(&index_management::WorktreeEntry) -> usize| {
        states.iter().map(text).max().unwrap_or(0)
    };
    let contexts = widest(&|entry| context(entry).chars().count());
    let folders = widest(&|entry| shown_folder(&entry.root).chars().count());
    let rows = states
        .iter()
        .map(|entry| {
            format!(
                "  {:<contexts$} | {:<folders$} | {}",
                context(entry),
                shown_folder(&entry.root),
                rift_core::visible(entry.branch.as_deref().unwrap_or("detached")),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let project = states
        .iter()
        .find(|entry| entry.name.is_none())
        .map_or(Path::new("."), |entry| {
            rift_core::without_verbatim_prefix(&entry.root)
        });
    errors::cli::index_worktree_unknown()
        .project(project)
        .worktree(value)
        .worktrees(rows)
        .error()
}

/// How many worktrees the repository holds at once: the running server's `[server]
/// workspaces`, else the one the main worktree's configuration sets, never the invoking
/// linked worktree's own.
fn worktree_limit(
    root: &Path,
    states: &[index_management::WorktreeEntry],
) -> Result<u64, RiftError> {
    if let Some(lock) = rift_mcp::read_serving(root) {
        return Ok(lock.server.workspaces);
    }
    let main = states
        .iter()
        .find(|entry| entry.name.is_none())
        .map_or(root, |entry| entry.root.as_path());
    Ok(rift_server::load_configuration(main)?.server.workspaces)
}

/// `value` as an absolute folder when it names a relative path that exists, which a
/// `worktree=` context takes only in absolute form; any other value is unchanged.
fn absolute_folder(value: &str) -> String {
    if value != "."
        && value.contains(['/', '\\'])
        && !Path::new(value).is_absolute()
        && let Ok(folder) = std::fs::canonicalize(value)
    {
        return folder.display().to_string();
    }
    value.to_owned()
}

/// Starts one detached process that runs `rift index sync --projects`, so the indexes sync one
/// after another rather than all at once.
async fn launch_projects(sync: (SyncMode, Option<u64>)) -> Result<IndexOutcome, RiftError> {
    let root = project_root(Path::new("."));
    super::update::run_blocking(move || {
        index_management::spawn_sync(&root, sync, &["--projects".to_owned()])
    })
    .await
    .map(|pid| IndexOutcome::Launched { pid, served: false })
}

/// Compacts the index at `root`: in the server that serves it, between its rebuilds, else
/// in this process. Prints each step as it runs.
async fn compact_index(root: &Path, output: &Output) -> Result<CompactOutcome, RiftError> {
    let progress = StepProgress::new(*output);
    let measured = root.to_path_buf();
    let bytes_before = super::update::run_blocking(move || index_size(&measured)).await?;
    let repository = match rift_mcp::read_serving(root) {
        Some(lock) => served_compact((&lock, root), &progress).await,
        None => index_management::compact(root, &|step| progress.compact_step(step)).await,
    };
    progress.finish();
    let repository = repository?;
    let measured = root.to_path_buf();
    let bytes_after = super::update::run_blocking(move || index_size(&measured)).await?;
    Ok(CompactOutcome {
        repository,
        bytes_before,
        bytes_after,
    })
}

/// Hands the compaction of the workspace at `root` to the server `lock` records and
/// follows it until it ends, showing each step the server passes.
async fn served_compact(
    (lock, root): (&ServerLock, &Path),
    progress: &StepProgress,
) -> Result<bool, RiftError> {
    let failed = |detail: String| {
        errors::cli::index_compact_failed()
            .detail(format!(
                "server 127.0.0.1:{} (pid {}): {detail}",
                lock.port, lock.pid
            ))
            .error()
    };
    let mut tables = (0, 0);
    let mut status = rift_mcp::request_index_compact(lock, root)
        .await
        .map_err(|failure| failed(failure.to_string()))?;
    loop {
        if status.tables_total > 0 && tables != (status.tables_done, status.tables_total) {
            tables = (status.tables_done, status.tables_total);
            progress.compact_step(IndexCompactStep::Tables {
                done: tables.0,
                total: tables.1,
            });
        }
        if let Some(step) = status.step {
            progress.compact_step(step);
        }
        if status.state.ended() {
            break;
        }
        tokio::time::sleep(SERVED_POLL_INTERVAL).await;
        status = rift_mcp::read_index_compact(lock, root, status.id)
            .await
            .map_err(|failure| {
                failed(format!(
                    "the server stopped answering before the compaction ended: {failure}"
                ))
            })?;
    }
    match status.failure {
        Some(failure) => Err(errors::cli::index_compact_failed()
            .server_slug(failure.slug)
            .detail(failure.message)
            .error()),
        None => Ok(status.repository),
    }
}

#[derive(Default)]
struct PruneCommand {
    work: index_management::PruneRun,
    previous: BTreeMap<String, u64>,
    projects: BTreeMap<String, SkippedWorktrees>,
}

struct SkippedWorktrees {
    root: PathBuf,
    reasons: BTreeMap<PathBuf, String>,
    served: Option<(usize, String)>,
}

impl PruneCommand {
    fn skipped(&mut self, project: &str, root: &Path) -> &mut SkippedWorktrees {
        self.projects
            .entry(project.to_owned())
            .or_insert_with(|| SkippedWorktrees {
                root: project_root(root),
                reasons: BTreeMap::new(),
                served: None,
            })
    }

    async fn warn_skipped(&self, output: &Output) -> Result<(), RiftError> {
        for (project, skipped) in &self.projects {
            if output.stderr.format == Format::Human
                && output.stderr.verbosity != Verbosity::Quiet
                && let Some((count, example)) = skipped.served.clone().or_else(|| {
                    skipped.reasons.keys().next().map(|path| {
                        (
                            skipped.reasons.len(),
                            path.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                        )
                    })
                })
            {
                let worktrees = counted(count as u64, "worktree", "worktrees");
                output.write(
                    Stream::Stderr,
                    &[StatusLine::new(Glyph::Warn)
                        .value(project.clone())
                        .text(format!(" skipped {worktrees}, including "))
                        .value(example)
                        .text(". Kept shared history.")],
                );
            }
            if !skipped.reasons.is_empty() {
                index_management::log_prune_skips(&skipped.root, &skipped.reasons).await?;
            }
        }
        Ok(())
    }
}

const PRUNE_UPDATE: Duration = Duration::from_millis(450);

/// Names the served index on the bar even while it replaces the previous status line.
async fn prune_index(
    run: &mut PruneCommand,
    target: &each::Target,
    output: &Output,
) -> Result<PruneOutcome, RiftError> {
    let progress = Arc::new(StepProgress::new(*output));
    let project = target
        .project
        .as_ref()
        .map_or(index_management::IndexScope::Current, |name| {
            index_management::IndexScope::Project(name.clone())
        })
        .to_string();
    let pruning = prune_target(run, target, &project, &progress);
    // A single SQLite statement can outlast the time between two bar updates.
    // Keep showing elapsed time until it commits and the next count is known.
    tokio::pin!(pruning);
    let started = Instant::now();
    let mut ticks = tokio::time::interval(PRUNE_UPDATE);
    let pruned = loop {
        tokio::select! {
            result = &mut pruning => break result,
            _ = ticks.tick() => progress.refresh(&target.label, started.elapsed()),
        }
    };
    progress.finish();
    pruned.map(|pruned| prune_outcome(output, pruned))
}

/// The outcome of `pruned`, after a line on stderr when the history stores were left whole.
fn prune_outcome(output: &Output, pruned: index_management::Pruned) -> PruneOutcome {
    if pruned.history_kept {
        let line = StatusLine::new(Glyph::Warn).text(
            "Stored Git revisions stay: Rift reads no commits in the reftable reference format.",
        );
        progress_line(output, &line);
    }
    PruneOutcome {
        revisions: u64::try_from(pruned.revisions).unwrap_or(u64::MAX),
        bytes_before: pruned.bytes_before,
        bytes_after: pruned.bytes_after,
        free_bytes: pruned.free_bytes,
    }
}

async fn prune_target(
    run: &mut PruneCommand,
    target: &each::Target,
    project: &str,
    progress: &Arc<StepProgress>,
) -> Result<index_management::Pruned, RiftError> {
    let shown = Arc::clone(progress);
    let root = target.root.clone();
    let label = target.label.clone();
    let message = format!("checking {label} worktree history");
    let mut work = std::mem::take(&mut run.work);
    let (finished, result) = super::update::run_blocking(move || {
        if let Some(lock) = rift_mcp::read_serving(&root) {
            return Ok((work, Err((Box::new(lock), served_prune_root(&root)))));
        }
        let result = work.prune(
            &root,
            &|visited, total| shown.step(visited, total, &message),
            &|action, counts| shown.action(action, Some(&label), counts),
        );
        Ok((work, Ok(result)))
    })
    .await?;
    run.work = finished;
    match result {
        Err((lock, root)) => {
            progress.action("pruning repository history", Some(&target.label), None);
            let previous = run.previous.get(project).copied();
            let status = served_prune((&lock, &root), target, previous, progress).await?;
            run.previous.insert(project.to_owned(), status.id);
            if status.skipped.is_some() {
                run.skipped(project, &target.root).served = status.skipped;
            }
            status
                .result
                .ok_or_else(|| prune_refused("missing prune result"))
        }
        Ok(pruned) => {
            if !run.work.skipped().is_empty() {
                let reasons = run.work.skipped().clone();
                run.skipped(project, &target.root).reasons.extend(reasons);
            }
            pruned
        }
    }
}

/// The worktree whose server runs a repository prune: the main one, so no linked worktree is
/// opened for it. The main worktree never leaves its place, so with one place `root` runs it.
fn served_prune_root(root: &Path) -> PathBuf {
    let checkout =
        rift_mcp::repository::other_than_worktree_root(root).unwrap_or_else(|| root.to_path_buf());
    rift_mcp::repository::repository_serving(&checkout)
        .filter(|serving| serving.server.workspaces > 1)
        .map_or(checkout, |serving| serving.authority_root)
}

/// Follows one repository prune in the server `lock` records.
async fn served_prune(
    (lock, served): (&ServerLock, &Path),
    target: &each::Target,
    previous: Option<u64>,
    progress: &StepProgress,
) -> Result<rift_mcp::PruneStatus, RiftError> {
    let folder = target.profile.as_ref().map(|_| target.root.clone());
    let mut status = match rift_mcp::request_project_prune(lock, served, folder, previous).await {
        Ok(status) => status,
        Err(failure) => {
            rift_mcp::request_storage_refusal(lock, served).await?;
            return Err(prune_refused(failure));
        }
    };
    loop {
        if let Some((action, counts)) = &status.progress {
            progress.action(action, Some(&target.label), *counts);
        }
        if status.state.ended() {
            break;
        }
        tokio::time::sleep(SERVED_POLL_INTERVAL).await;
        status = rift_mcp::read_index_prune(lock, served, status.id)
            .await
            .map_err(prune_refused)?;
    }
    if let Some(failure) = status.failure {
        return Err(errors::cli::index_operation_incomplete()
            .operation("prune")
            .failed(1_u64)
            .total(1_u64)
            .server_slug(failure.slug)
            .detail(failure.message)
            .error());
    }
    Ok(status)
}

fn prune_refused(detail: impl std::fmt::Display) -> RiftError {
    errors::cli::index_operation_incomplete()
        .operation("prune")
        .failed(1_u64)
        .total(1_u64)
        .detail(detail.to_string())
        .error()
}

/// The steps of a long index command: a bar reading `N of X` and the step's action,
/// redrawn over the start line on a terminal, or one timestamped line per step
/// where it cannot redraw. Nothing under `--quiet` or `--json`. While it shows, stderr
/// records route around it as around a sync's stage lines.
struct StepProgress {
    output: Output,
    drawn: Option<(MultiProgress, ProgressBar)>,
    shown: Mutex<Option<StepState>>,
}

/// The counted work or action currently drawn.
#[derive(Clone, PartialEq, Eq)]
enum StepState {
    Count {
        number: usize,
        total: usize,
    },
    Action {
        name: String,
        counts: Option<(usize, usize)>,
        printed: Instant,
    },
}

impl StepProgress {
    /// Opens the steps on the command's start row.
    fn new(output: Output) -> Self {
        let shows =
            output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet;
        let drawn = (shows && output.stderr.redraw).then(|| {
            let terminal = MultiProgress::with_draw_target(status_target());
            let bar = terminal.add(
                ProgressBar::no_length()
                    .with_style(running_style())
                    .with_message("waiting for the index..."),
            );
            bar.enable_steady_tick(SPINNER_TICK);
            (terminal, bar)
        });
        if shows {
            let records = if output.stderr.verbosity == Verbosity::Verbose {
                BlockRecords::Suspend
            } else {
                BlockRecords::Hold
            };
            begin_status_block(drawn.as_ref().map(|(terminal, _)| terminal), records);
        }
        Self {
            output,
            drawn,
            shown: Mutex::new(None),
        }
    }

    /// Whether the steps print at all.
    fn shows(&self) -> bool {
        self.output.stderr.format == Format::Human
            && self.output.stderr.verbosity != Verbosity::Quiet
    }

    /// Shows completed tables, or the action running between counted loops.
    fn compact_step(&self, step: IndexCompactStep) {
        if let IndexCompactStep::Tables { done, total } = step {
            self.step(done, total, step.action());
            return;
        }
        self.action(step.action(), None, None);
    }

    fn action(&self, name: &str, label: Option<&str>, counts: Option<(usize, usize)>) {
        if !self.shows() {
            return;
        }
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(StepState::Action {
            name: previous,
            counts: prior,
            printed,
        }) = shown.as_ref()
            && name == previous
        {
            if *prior == counts {
                return;
            }
            // Redraw every batch on a terminal. On a pipe keep the first and
            // last counts, and sample the rest twice a second.
            if self.drawn.is_none()
                && prior.is_some()
                && counts.is_some_and(|(done, total)| done < total)
                && printed.elapsed() < PRUNE_UPDATE
            {
                return;
            }
        }
        *shown = Some(StepState::Action {
            name: name.to_owned(),
            counts,
            printed: Instant::now(),
        });
        let message = label.map_or_else(|| name.to_owned(), |label| format!("{label} {name}"));
        self.show_action(message, counts);
    }

    fn refresh(&self, label: &str, elapsed: Duration) {
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.shows() || elapsed < PRUNE_UPDATE {
            return;
        }
        let (name, counts) = match shown.as_mut() {
            Some(StepState::Action {
                name,
                counts,
                printed,
            }) => {
                if printed.elapsed() < PRUNE_UPDATE {
                    return;
                }
                *printed = Instant::now();
                (name.as_str(), *counts)
            }
            Some(StepState::Count { number, total }) => {
                ("checking worktree history", Some((*number, *total)))
            }
            None => ("checking worktree history", None),
        };
        let message = format!("{label} {name} ({:.1} s)", elapsed.as_secs_f64());
        self.show_action(message, counts);
    }

    fn show_action(&self, mut message: String, counts: Option<(usize, usize)>) {
        if let Some((done, total)) = counts {
            message = format!(
                "{message} {} of {}",
                thousands(done as u64),
                thousands(total as u64)
            );
        }
        if let Some((_, bar)) = &self.drawn {
            if let Some((done, total)) = counts {
                bar.set_style(
                    ProgressStyle::with_template("   {bar:20} {wide_msg}")
                        .unwrap_or_else(|_| ProgressStyle::default_bar()),
                );
                bar.set_length(total as u64);
                bar.set_position(done as u64);
            } else {
                bar.set_style(running_style());
            }
            bar.set_message(message);
        } else {
            self.print_step(&StatusLine::new(Glyph::Clean).text(message));
        }
    }

    /// Shows step `number` of `total` doing `action`, once it differs from the step shown.
    fn step(&self, number: usize, total: usize, action: &str) {
        {
            let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
            if *shown == Some(StepState::Count { number, total }) {
                return;
            }
            *shown = Some(StepState::Count { number, total });
        }
        match &self.drawn {
            Some((_, bar)) => {
                bar.set_style(
                    ProgressStyle::with_template("   {bar:20} {pos} of {len} {wide_msg}")
                        .unwrap_or_else(|_| ProgressStyle::default_bar()),
                );
                bar.set_length(u64::try_from(total).unwrap_or(u64::MAX));
                bar.set_position(u64::try_from(number).unwrap_or(u64::MAX));
                bar.set_message(action.to_owned());
            }
            None if self.shows() => {
                let line = StatusLine::new(Glyph::Clean)
                    .value(format!("{number} of {total}"))
                    .text(" ")
                    .text(action.to_owned());
                self.print_step(&line);
            }
            None => {}
        }
    }

    /// Prints one step where stderr cannot redraw.
    fn print_step(&self, line: &StatusLine) {
        self.output.write_text(
            Stream::Stderr,
            &format!("{}{}\n", log_prefix(), line.render(self.output.stderr)),
        );
    }

    /// Clears the bar; the outcome lines follow.
    fn finish(&self) {
        if let Some((_, bar)) = &self.drawn {
            bar.finish_and_clear();
        }
    }
}

impl Drop for StepProgress {
    /// Clears a bar left drawn by an early error or a panic, so no "waiting" line stays above
    /// what follows, and hands stderr records back to the plain stream, as a sync's stage
    /// lines do.
    fn drop(&mut self) {
        if let Some((_, bar)) = &self.drawn
            && !bar.is_finished()
        {
            bar.finish_and_clear();
        }
        if self.shows() {
            end_status_block();
        }
    }
}

/// The project that holds `folder`: the folder of the configuration that applies there,
/// which is the first ancestor holding `.git`, else the nearest `rift.toml`.
fn project_root(folder: &Path) -> std::path::PathBuf {
    let configuration = rift_server::configuration_file(folder);
    configuration
        .parent()
        .map_or_else(|| folder.to_path_buf(), Path::to_path_buf)
}

/// The error of a sync the serving server refused: the worktree limit with the held count,
/// or the address of the server that did not take it.
fn refused_sync(listening: String, pid: u32, failure: &rift_mcp::JobRequestFailure) -> RiftError {
    if let rift_mcp::JobRequestFailure::Workspace(rift_mcp::WorkspaceRefusal::Limit {
        limit,
        held,
    }) = *failure
    {
        return errors::cli::index_worktree_limit()
            .limit(u64::try_from(limit).unwrap_or(u64::MAX))
            .held(u64::try_from(held).unwrap_or(u64::MAX))
            .error();
    }
    errors::cli::index_sync_served()
        .listening(listening)
        .pid(pid)
        .detail(failure.to_string())
        .error()
}

/// How often a sync handed to the serving server reads how far it got.
const SERVED_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Hands the sync of the workspace at `root` to the server `lock` records and follows it
/// until it ends, printing its steps as a local sync prints them; with `background`,
/// returns once the server took it.
async fn served_sync(
    (lock, root): (&ServerLock, &Path),
    request: IndexSyncRequest,
    background: bool,
    output: &Output,
) -> Result<SyncOutcome, RiftError> {
    let started = Instant::now();
    let selected = root.to_path_buf();
    super::update::run_blocking(move || rift_server::load_configuration(&selected).map(drop))
        .await?;
    let mut status = rift_mcp::request_index_sync(lock, root, request)
        .await
        .map_err(|failure| refused_sync(format!("127.0.0.1:{}", lock.port), lock.pid, &failure))?;
    if background {
        return Ok(SyncOutcome::Launched {
            pid: lock.pid,
            served: true,
        });
    }
    let progress = Arc::new(SyncProgress::new(*output, None));
    let ticker = progress.tick_every(READING_INTERVAL);
    let mut reported = 0;
    let mut placed = None;
    let ended = loop {
        progress.observe(&status, &mut reported);
        // A queued sync is followed as a running one: it waits for its turn, and its
        // place prints each time it moves.
        if status.position != placed {
            placed = status.position;
            if let Some(place) = placed {
                queued_line(output, place);
            }
        }
        if status.state.ended() {
            break status;
        }
        tokio::time::sleep(SERVED_POLL_INTERVAL).await;
        status = match rift_mcp::read_index_sync(lock, root, status.id).await {
            Ok(status) => status,
            Err(failure) => {
                ticker.abort();
                let _ = ticker.await;
                return errors::cli::index_sync_failed()
                    .detail(format!(
                        "the server stopped answering before the sync ended: {failure}"
                    ))
                    .fail();
            }
        };
    };
    ticker.abort();
    let _ = ticker.await;
    if let Some(failure) = ended.failure {
        return Err(sync_failure(failure));
    }
    let pages = progress.finish();
    drop(progress);
    warn(output, &ended.warnings);
    Ok(SyncOutcome::Synced {
        symbols: ended.symbols,
        edges: ended.edges,
        pages,
        revisions: ended.revisions,
        warnings: ended.warnings,
        unmarked: None,
        elapsed: started.elapsed(),
    })
}

fn sync_failure(failure: rift_protocol::lock::IndexJobFailure) -> RiftError {
    if let Some(configuration) = failure.configuration {
        return configuration.into_error();
    }
    errors::cli::index_sync_failed()
        .server_slug(failure.slug)
        .detail(failure.message)
        .error()
}

/// Prints on stderr where a sync waits among the builds of the server, where the stage
/// lines print.
fn queued_line(output: &Output, place: u64) {
    let shows =
        output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet;
    if shows {
        output.write(
            Stream::Stderr,
            &[StatusLine::new(Glyph::Wait).value(format!("queued, place {place}"))],
        );
    }
}

/// Names a sync refused because a server holds the workspace election, with the holder's
/// address once its lock document is published.
fn served_refusal(root: &Path, error: RiftError) -> RiftError {
    if error.slug() != errors::mcp::election_already_serving::SLUG {
        return error;
    }
    let (listening, pid, detail) = match rift_mcp::read_serving(root) {
        Some(lock) => (
            Some(format!("127.0.0.1:{}", lock.port)),
            Some(lock.pid),
            None,
        ),
        None => (
            None,
            None,
            Some("the server is starting and has not published its address yet"),
        ),
    };
    errors::cli::index_sync_served()
        .maybe_listening(listening)
        .maybe_pid(pid)
        .maybe_detail(detail)
        .error()
}

/// How often a foreground sync reads its counters while it runs.
const READING_INTERVAL: Duration = Duration::from_millis(100);

/// One stage line of a foreground sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Source,
    Docs,
    History,
}

impl Stage {
    const ALL: [Self; 3] = [Self::Source, Self::Docs, Self::History];

    /// The stage name, padded so the stage lines align.
    const fn label(self) -> &'static str {
        match self {
            Self::Source => "source ",
            Self::Docs => "docs   ",
            Self::History => "history",
        }
    }

    const fn glyph(self) -> Glyph {
        match self {
            Self::Source | Self::Docs => Glyph::Data,
            Self::History => Glyph::Info,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Source => 0,
            Self::Docs => 1,
            Self::History => 2,
        }
    }
}

/// Where a stage stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageState {
    Waiting,
    Running,
    Finished,
}

/// The counts a stage line shows, read from the `rift-tracing` counters, and the files
/// the running source step finished of the files it covers, which the sync reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    symbols: u64,
    edges: u64,
    pages: u64,
    revisions: u64,
    files: u64,
    files_total: u64,
}

impl Counts {
    /// The counts added after `baseline`.
    const fn since(self, baseline: Self) -> Self {
        Self {
            symbols: self.symbols.saturating_sub(baseline.symbols),
            edges: self.edges.saturating_sub(baseline.edges),
            pages: self.pages.saturating_sub(baseline.pages),
            revisions: self.revisions.saturating_sub(baseline.revisions),
            files: self.files,
            files_total: self.files_total,
        }
    }

    fn read(readings: Option<&Readings>) -> Self {
        let Some(readings) = readings else {
            return Self::default();
        };
        let snapshot = readings.collect();
        let sum = |name| snapshot.sum(name, &[]).unwrap_or(0);
        Self {
            symbols: sum("index.symbols"),
            edges: sum("index.edges"),
            pages: sum("index.pages"),
            revisions: sum("history.revisions"),
            files: 0,
            files_total: 0,
        }
    }
}

/// The text of one stage line in `state` with `counts`.
fn stage_line(stage: Stage, stage_state: StageState, counts: Counts) -> StatusLine {
    let line = StatusLine::new(stage.glyph()).plain(format!("{} ", stage.label()));
    let with_count = |line: StatusLine, value: u64, unit: &str| {
        line.plain("  ")
            .value(thousands(value))
            .styled(Role::Muted, format!(" {unit}"))
    };
    // Files show once the running step counted the files it covers.
    let with_files = |line: StatusLine| {
        if counts.files_total == 0 {
            return line;
        }
        line.plain("  ")
            .value(thousands(counts.files))
            .plain("/")
            .value(thousands(counts.files_total))
            .styled(Role::Muted, " files")
    };
    match (stage, stage_state) {
        (Stage::Docs, StageState::Waiting) => line.plain("waiting for source..."),
        (Stage::Source, StageState::Waiting) => with_files(line.plain("preparing...")),
        (Stage::Source, StageState::Running) => {
            let line = with_files(line.plain("writing..."));
            let line = with_count(line, counts.symbols, "symbols");
            with_count(line, counts.edges, "edges")
        }
        (Stage::Source, StageState::Finished) => {
            let line = with_count(line.plain("indexed"), counts.symbols, "symbols");
            with_count(line, counts.edges, "edges")
        }
        (Stage::Docs, StageState::Running) => line.plain("writing..."),
        (Stage::Docs, StageState::Finished) => {
            with_count(line.plain("indexed"), counts.pages, "pages")
        }
        (Stage::History, StageState::Waiting | StageState::Running) => with_count(
            line.plain("analyzing..."),
            counts.revisions,
            "Git revisions",
        ),
        (Stage::History, StageState::Finished) => {
            with_count(line.plain("analyzed"), counts.revisions, "Git revisions")
        }
    }
}

/// The stage lines of a foreground sync: spinners updated in place on a terminal, or one
/// timestamped line per finished stage where spinners cannot run.
struct SyncProgress {
    output: Output,
    readings: Option<Readings>,
    /// The counts the serving server reported, read in place of `readings` when the sync
    /// runs in that server.
    served: Mutex<Option<Counts>>,
    /// The files the running source step finished and the files it covers, as the sync
    /// last reported them.
    files: Mutex<(u64, u64)>,
    /// The process counters when this sync started: an earlier sync in this process
    /// already counted them.
    baseline: Counts,
    drawn: Option<(MultiProgress, [ProgressBar; 3])>,
    states: Mutex<[StageState; 3]>,
}

impl SyncProgress {
    fn new(output: Output, readings: Option<Readings>) -> Self {
        let shows =
            output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet;
        let states = [
            StageState::Waiting,
            StageState::Waiting,
            StageState::Running,
        ];
        let drawn = (shows && output.stderr.redraw).then(|| {
            let terminal = MultiProgress::with_draw_target(status_target());
            let bars = Stage::ALL.map(|stage| {
                let bar = terminal.add(
                    ProgressBar::new_spinner()
                        .with_style(running_style())
                        .with_message(
                            stage_line(stage, states[stage.index()], Counts::default())
                                .render(output.stderr),
                        ),
                );
                bar.enable_steady_tick(SPINNER_TICK);
                bar
            });
            (terminal, bars)
        });
        if shows {
            let records = if output.stderr.verbosity == Verbosity::Verbose {
                BlockRecords::Suspend
            } else {
                BlockRecords::Hold
            };
            begin_status_block(drawn.as_ref().map(|(terminal, _)| terminal), records);
        }
        let baseline = Counts::read(readings.as_ref());
        Self {
            output,
            readings,
            served: Mutex::new(None),
            files: Mutex::new((0, 0)),
            baseline,
            drawn,
            states: Mutex::new(states),
        }
    }

    /// The counts the stage lines show: the server's for a served sync, else this
    /// process's readings.
    fn counts(&self) -> Counts {
        let served = *self.served.lock().unwrap_or_else(PoisonError::into_inner);
        let counts =
            served.unwrap_or_else(|| Counts::read(self.readings.as_ref()).since(self.baseline));
        let (files, files_total) = *self.files.lock().unwrap_or_else(PoisonError::into_inner);
        Counts {
            files,
            files_total,
            ..counts
        }
    }

    fn take_files(&self, files: u64, files_total: u64) {
        *self.files.lock().unwrap_or_else(PoisonError::into_inner) = (files, files_total);
    }

    /// Takes the serving server's counts and reports each step it passed after the first
    /// `reported`.
    fn observe(&self, status: &IndexSyncStatus, reported: &mut usize) {
        *self.served.lock().unwrap_or_else(PoisonError::into_inner) = Some(Counts {
            symbols: status.symbols,
            edges: status.edges,
            pages: status.pages,
            revisions: status.revisions,
            files: 0,
            files_total: 0,
        });
        for step in status.reached.iter().skip(*reported) {
            self.report(match step {
                IndexSyncStep::SourcePrepared => IndexProgress::SourcePrepared {
                    symbols: status.symbols,
                    edges: status.edges,
                },
                IndexSyncStep::DocumentationWritten => IndexProgress::DocumentationWritten {
                    pages: status.pages,
                },
                IndexSyncStep::SourceIndexed => IndexProgress::SourceIndexed,
                IndexSyncStep::WaitingForIndexWriter => IndexProgress::WaitingForIndexWriter,
                IndexSyncStep::IndexWriterWaitEnded => IndexProgress::IndexWriterWaitEnded,
            });
        }
        *reported = status.reached.len();
        // After the steps: a step that starts the write over clears the files first.
        self.take_files(status.files, status.files_total);
    }

    /// Whether the stage lines print at all.
    fn shows(&self) -> bool {
        self.output.stderr.format == Format::Human
            && self.output.stderr.verbosity != Verbosity::Quiet
    }

    /// Redraws every running stage with the current counts.
    fn redraw(&self) {
        let Some((_, bars)) = &self.drawn else {
            return;
        };
        let counts = self.counts();
        let states = *self.states.lock().unwrap_or_else(PoisonError::into_inner);
        for stage in Stage::ALL {
            if states[stage.index()] != StageState::Finished {
                bars[stage.index()].set_message(
                    stage_line(stage, states[stage.index()], counts).render(self.output.stderr),
                );
            }
        }
    }

    /// Starts a task that redraws the running stages every `interval`.
    fn tick_every(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        let progress = Arc::clone(self);
        tokio::spawn(async move {
            if progress.drawn.is_none() {
                return;
            }
            let mut ticks = tokio::time::interval(interval);
            loop {
                ticks.tick().await;
                progress.redraw();
            }
        })
    }

    /// Moves `stage` to `state`, and leaves its finished line in place.
    fn advance(&self, stage: Stage, stage_state: StageState) {
        {
            let mut held = self.states.lock().unwrap_or_else(PoisonError::into_inner);
            held[stage.index()] = stage_state;
        }
        if stage_state != StageState::Finished {
            self.redraw();
            return;
        }
        let line = stage_line(stage, stage_state, self.counts());
        match &self.drawn {
            Some((_, bars)) => {
                let bar = &bars[stage.index()];
                bar.set_style(finished_style());
                bar.finish_with_message(line.render(self.output.stderr));
            }
            None if self.shows() => self.output.write_text(
                Stream::Stderr,
                &format!("{}{}\n", log_prefix(), line.render(self.output.stderr)),
            ),
            None => {}
        }
    }

    fn report(&self, stage: IndexProgress) {
        match stage {
            IndexProgress::Files { done, total } => self.take_files(done, total),
            IndexProgress::SourcePrepared { .. } => {
                // The write counts its own files from none.
                self.take_files(0, 0);
                self.advance(Stage::Source, StageState::Running);
                self.advance(Stage::Docs, StageState::Running);
            }
            IndexProgress::DocumentationWritten { .. } => {
                self.advance(Stage::Docs, StageState::Finished);
            }
            IndexProgress::SourceIndexed => self.advance(Stage::Source, StageState::Finished),
            IndexProgress::WaitingForIndexWriter | IndexProgress::IndexWriterWaitEnded
                if self.shows() =>
            {
                let (glyph, message) = if stage == IndexProgress::WaitingForIndexWriter {
                    (Glyph::Wait, rift_protocol::lock::INDEX_WRITER_WAIT_MESSAGE)
                } else {
                    (Glyph::Info, rift_protocol::lock::INDEX_WRITER_WAIT_ENDED)
                };
                let show = || {
                    self.output
                        .write(Stream::Stderr, &[StatusLine::new(glyph).text(message)]);
                };
                if let Some((terminal, _)) = &self.drawn {
                    terminal.suspend(show);
                } else {
                    show();
                }
            }
            IndexProgress::WaitingForIndexWriter | IndexProgress::IndexWriterWaitEnded => {}
        }
    }

    /// Finishes the history line; answers the documentation pages the sync counted.
    fn finish(&self) -> u64 {
        self.advance(Stage::History, StageState::Finished);
        self.counts().pages
    }
}

impl Drop for SyncProgress {
    /// Clears the stage lines an early error or a panic left running, keeping the finished
    /// ones, and hands stderr records back to the plain stream, so the block's own terminal
    /// drops with it and ends its last line.
    fn drop(&mut self) {
        if let Some((_, bars)) = &self.drawn {
            for bar in bars.iter().filter(|bar| !bar.is_finished()) {
                bar.finish_and_clear();
            }
        }
        if self.shows() {
            end_status_block();
        }
    }
}

/// Prints `warnings` on stderr below the ended block, one group per kind, where the stage
/// lines print.
fn warn(output: &Output, warnings: &[SyncWarning]) {
    let shows =
        output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet;
    if shows && !warnings.is_empty() {
        output.write(Stream::Stderr, &warning_lines(warnings));
    }
}

/// Paths one warning group names before it counts the rest.
const WARNED_PATHS_MAX: usize = 5;

/// The lines of `warnings`: per kind, a count, up to [`WARNED_PATHS_MAX`] paths and a count
/// of the rest, then the kind's hint. A history warning with no paths is a fill that
/// stopped before it ended, so its line names no count.
fn warning_lines(warnings: &[SyncWarning]) -> Vec<StatusLine> {
    let mut lines = Vec::new();
    for warning in warnings {
        if warning.kind == SyncWarningKind::HistoryUnfilled && warning.paths.is_empty() {
            lines.push(
                StatusLine::new(Glyph::Warn).value("retained revisions left out of history search"),
            );
            lines.push(StatusLine::new(Glyph::Hint).text(warning.kind.hint()));
            continue;
        }
        let count = u64::try_from(warning.paths.len()).unwrap_or(u64::MAX);
        let (one, many) = match warning.kind {
            SyncWarningKind::LeftOut => {
                ("file left out of the index", "files left out of the index")
            }
            SyncWarningKind::HeldUnparsed => (
                "file held unparsed in the index",
                "files held unparsed in the index",
            ),
            SyncWarningKind::HistoryUnfilled => (
                "retained revision file left out of history search",
                "retained revision files left out of history search",
            ),
            SyncWarningKind::Chunked => (
                "file past search.text.max_chunk, indexed in chunks",
                "files past search.text.max_chunk, indexed in chunks",
            ),
        };
        lines.push(StatusLine::new(Glyph::Warn).value(counted(count, one, many)));
        for path in warning.paths.iter().take(WARNED_PATHS_MAX) {
            lines.push(StatusLine::bare().plain("   ").value(path.clone()));
        }
        let rest = warning.paths.len().saturating_sub(WARNED_PATHS_MAX);
        if rest > 0 {
            lines.push(
                StatusLine::bare()
                    .plain("   ")
                    .styled(Role::Muted, format!("and {} more", thousands(rest as u64))),
            );
        }
        lines.push(StatusLine::new(Glyph::Hint).text(warning.kind.hint()));
    }
    lines
}

/// A count and its noun, singular for one.
fn counted(count: u64, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        thousands(count),
        if count == 1 { one } else { many }
    )
}

/// The size change of a prune or compact: `Reclaimed 312 MB (2.4 GB to 2.1 GB).`
fn reclaimed(line: StatusLine, before: u64, after: u64) -> StatusLine {
    let line = line
        .text(" Reclaimed ")
        .value(size(before.saturating_sub(after)));
    if before == after && before == 0 {
        return line.text(".");
    }
    line.text(" (")
        .value(size(before))
        .text(" to ")
        .value(size(after))
        .text(").")
}

impl Report for IndexOutcome {
    fn names_command(&self) -> bool {
        !matches!(self, Self::SyncedWorktrees(_) | Self::Info(_))
    }

    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::Synced {
                symbols,
                edges,
                revisions,
                elapsed,
                ..
            } => vec![
                StatusLine::new(Glyph::Ok)
                    .text("Indexed ")
                    .value(counted(*symbols, "symbol", "symbols"))
                    .text(", ")
                    .value(counted(*edges, "edge", "edges"))
                    .text(". Analyzed ")
                    .value(counted(*revisions, "Git revision", "Git revisions"))
                    .text(". ")
                    .styled(Role::Muted, format!("({:.1}s)", elapsed.as_secs_f64())),
            ],
            Self::Launched { pid, served } => vec![
                StatusLine::new(Glyph::Start)
                    .text("Started index sync (pid ")
                    .value(pid.to_string())
                    .text(")."),
                if *served {
                    StatusLine::new(Glyph::Hint)
                        .command("rift index info")
                        .text(" shows when it finishes; ")
                        .command("rift server logs --level warn")
                        .text(" shows its errors.")
                } else {
                    StatusLine::new(Glyph::Hint)
                        .command("rift index info")
                        .text(" shows when it finishes; errors land in ")
                        .value(".rift/index-sync.log")
                        .text(".")
                },
            ],
            Self::Pruned {
                revisions,
                bytes_before,
                bytes_after,
                free_bytes,
            } => {
                let glyph = if *revisions == 0 {
                    Glyph::Idle
                } else {
                    Glyph::Clean
                };
                let line = StatusLine::new(glyph)
                    .text("Removed ")
                    .value(counted(
                        *revisions,
                        "indexed Git revision",
                        "indexed Git revisions",
                    ))
                    .text(".");
                // Pages a prune freed but the files keep are space the compaction returns.
                if *free_bytes > 0 && bytes_before.saturating_sub(*bytes_after) < *free_bytes {
                    return vec![
                        line.text(" ")
                            .value(size(*free_bytes))
                            .text(" can be reclaimed with ")
                            .command("rift index compact")
                            .text("."),
                    ];
                }
                vec![reclaimed(line, *bytes_before, *bytes_after)]
            }
            Self::Compacted {
                repository,
                bytes_before,
                bytes_after,
            } => {
                let line = StatusLine::new(Glyph::Clean).text(if *repository {
                    "Compacted the repository index."
                } else {
                    "Compacted the workspace index."
                });
                vec![reclaimed(line, *bytes_before, *bytes_after)]
            }
            Self::Info(info) => info.lines(),
            Self::SyncedProjects(report) => report.lines(),
            Self::SyncedWorktrees(report) => report.lines(),
            Self::CompactedProjects(report) => report.lines(),
            Self::PrunedProjects(report) => report.lines(),
        }
    }

    fn quiet_lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::SyncedWorktrees(report) => report.lines().into_iter().take(1).collect(),
            _ => crate::style::quiet(self.lines(style)),
        }
    }

    fn details(&self) -> Vec<StatusLine> {
        let detail = |label: &str, value: u64| {
            StatusLine::bare()
                .plain("   ")
                .styled(Role::Muted, format!("{label}  "))
                .value(thousands(value))
        };
        match self {
            Self::Synced { pages, .. } => vec![detail("documentation pages", *pages)],
            Self::Pruned {
                bytes_before,
                bytes_after,
                free_bytes,
                ..
            } => vec![
                detail("bytes before", *bytes_before),
                detail("bytes after ", *bytes_after),
                detail("free bytes  ", *free_bytes),
            ],
            Self::Compacted {
                bytes_before,
                bytes_after,
                ..
            } => vec![
                detail("bytes before", *bytes_before),
                detail("bytes after ", *bytes_after),
            ],
            Self::SyncedProjects(report) => vec![detail("documentation pages", report.pages)],
            Self::CompactedProjects(report) => vec![
                detail("bytes before", report.bytes_before),
                detail("bytes after ", report.bytes_after),
            ],
            Self::PrunedProjects(report) => vec![
                detail("bytes before", report.bytes_before),
                detail("bytes after ", report.bytes_after),
                detail("free bytes  ", report.free_bytes),
            ],
            Self::Launched { .. } | Self::Info(_) | Self::SyncedWorktrees(_) => Vec::new(),
        }
    }

    fn json(&self) -> serde_json::Value {
        match self {
            Self::SyncedWorktrees(report) => serde_json::to_value(report).unwrap_or_default(),
            Self::Info(report) => serde_json::to_value(report).unwrap_or_default(),
            _ => serde_json::to_value(self).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{IndexCommand, IndexOutcome, IndexSelection, refused_sync, typed_refusal};
    use crate::style::{Output, OutputStyle, Report as _, Verbosity};
    use crate::{Cli, CliCommand};
    use clap::Parser;
    use rift_error::errors;

    /// The outcome's lines as `style` renders them.
    fn printed(outcome: &IndexOutcome, style: OutputStyle) -> Vec<String> {
        outcome
            .lines(style)
            .iter()
            .map(|line| line.render(style))
            .collect()
    }

    /// A history warning names its files, and one with no files says the fill stopped
    /// short without a count. Both give the same hint.
    #[test]
    fn history_warnings_name_their_files_or_the_stopped_fill() {
        use rift_protocol::lock::{SyncWarning, SyncWarningKind};

        let style = OutputStyle::plain();
        let lines = |paths: Vec<String>| {
            super::warning_lines(&[SyncWarning {
                kind: SyncWarningKind::HistoryUnfilled,
                paths,
            }])
            .iter()
            .map(|line| line.render(style))
            .collect::<Vec<_>>()
        };
        let hint = SyncWarningKind::HistoryUnfilled.hint();
        let named = lines(vec!["src/lib.rs".to_owned()]);
        assert_eq!(named.len(), 3, "{named:?}");
        assert!(named[0].ends_with("1 retained revision file left out of history search"));
        assert!(named[1].ends_with("src/lib.rs"));
        assert!(named[2].ends_with(hint));
        let stopped = lines(Vec::new());
        assert_eq!(stopped.len(), 2, "{stopped:?}");
        assert!(stopped[0].ends_with("retained revisions left out of history search"));
        assert!(stopped[1].ends_with(hint));
    }

    /// Syncs the repository at `root` with a build that is held until `during` has run, and
    /// answers whether the stored state matches the worktree afterwards.
    async fn current_after_a_held_build(
        root: &std::path::Path,
        during: impl FnOnce(),
    ) -> Result<bool, Box<dyn std::error::Error>> {
        use rift_mcp::index_management::{worktree_current, worktree_states};

        let (started, starts) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let build = async move {
            started.send(()).expect("the test waits for the build");
            released.await.expect("the test releases the build");
            Ok(super::SyncOutcome::Synced {
                symbols: 1,
                edges: 0,
                pages: 0,
                revisions: 0,
                warnings: Vec::new(),
                unmarked: None,
                elapsed: std::time::Duration::ZERO,
            })
        };
        let edit = async move {
            starts.await.expect("the build starts");
            during();
            release.send(()).expect("the build is held");
        };
        let before = super::worktree_before_sync(root).await?;
        let ((result, unstored), ()) = tokio::join!(super::build_and_record(before, build), edit);
        result?;
        assert!(unstored.is_none(), "{unstored:?}");
        let entry = worktree_states(root)?
            .into_iter()
            .next()
            .ok_or("no worktree")?;
        Ok(worktree_current(&entry)?)
    }

    /// The stored state is the one before the build: an edit or a commit made while the build
    /// runs, which it may have read or missed, leaves the worktree to the next sync.
    #[tokio::test]
    async fn an_edit_or_a_commit_during_a_build_is_not_recorded_as_indexed()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_history::fixture::{commit_all, init};

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let source = root.join("lib.rs");
        init(&root);
        std::fs::write(&source, "pub fn beacon() {}\n")?;
        commit_all(&root, "first");

        assert!(current_after_a_held_build(&root, || ()).await?);
        let edited = current_after_a_held_build(&root, || {
            std::fs::write(&source, "pub fn beacon(flag: bool) {}\n").expect("edit");
        })
        .await?;
        assert!(!edited, "the edit made during the build is not indexed");
        assert!(current_after_a_held_build(&root, || ()).await?);
        let committed = current_after_a_held_build(&root, || commit_all(&root, "second")).await?;
        assert!(
            !committed,
            "the commit made during the build is not indexed"
        );
        Ok(())
    }

    #[test]
    fn index_stage_frames_fit_a_fixed_terminal_width() {
        use crate::progress::tests::RecordingTerminal;

        let terminal = RecordingTerminal::new(40);
        let message = super::stage_line(
            super::Stage::Source,
            super::StageState::Running,
            super::Counts {
                symbols: 123_456_789,
                edges: 987_654_321,
                ..super::Counts::default()
            },
        )
        .render(OutputStyle::plain());
        for style in [super::running_style(), super::finished_style()] {
            let bar = indicatif::ProgressBar::new_spinner()
                .with_style(style)
                .with_message(message.clone());
            bar.set_draw_target(indicatif::ProgressDrawTarget::term_like(Box::new(
                terminal.clone(),
            )));
            bar.force_draw();
            bar.finish_and_clear();
        }
        let frames: Vec<_> = terminal
            .frames()
            .into_iter()
            .filter(|frame| !frame.is_empty())
            .collect();
        assert_eq!(
            frames,
            [
                "⠁ 📦 source  writing...  123,456,789 sym",
                "📦 source  writing...  123,456,789 symbo",
            ]
        );
    }

    #[test]
    fn compact_table_progress_redraws_the_completed_count() {
        use crate::progress::tests::RecordingTerminal;
        use rift_protocol::lock::IndexCompactStep;
        let terminal = RecordingTerminal::new(80);
        let output = crate::style::Output {
            stderr: OutputStyle {
                redraw: true,
                ..OutputStyle::plain()
            },
            ..crate::style::Output::plain()
        };
        let progress = super::StepProgress::new(output);
        let (block, bar) = progress.drawn.as_ref().expect("terminal progress");
        block.set_draw_target(indicatif::ProgressDrawTarget::term_like(Box::new(
            terminal.clone(),
        )));
        bar.disable_steady_tick();
        for done in 0..=2 {
            progress.compact_step(IndexCompactStep::Tables { done, total: 2 });
            bar.force_draw();
        }
        let frames = terminal.frames();
        for done in 0..=2 {
            assert!(
                frames
                    .iter()
                    .any(|frame| frame.contains(&format!("{done} of 2 tables"))),
                "{frames:?}"
            );
        }
        assert_eq!(bar.position(), 2);
        assert_eq!(bar.length(), Some(2));
        progress.finish();
    }

    #[test]
    fn dropped_progress_clears_the_bars_an_early_error_left_running() {
        let output = crate::style::Output {
            stderr: OutputStyle {
                redraw: true,
                ..OutputStyle::plain()
            },
            ..crate::style::Output::plain()
        };
        let step = super::StepProgress::new(output);
        let bar = step
            .drawn
            .as_ref()
            .map(|(_, bar)| bar.clone())
            .expect("drawn");
        drop(step);
        assert!(bar.is_finished(), "the waiting bar is cleared");

        let sync = super::SyncProgress::new(output, None);
        let (_, bars) = sync.drawn.as_ref().expect("drawn");
        let bars = bars.clone();
        sync.report(super::IndexProgress::SourcePrepared {
            symbols: 0,
            edges: 0,
        });
        sync.report(super::IndexProgress::SourceIndexed);
        drop(sync);
        assert!(
            bars.iter().all(indicatif::ProgressBar::is_finished),
            "the running stages are cleared and the finished one stays finished"
        );
    }

    #[test]
    fn compaction_names_the_index_it_compacted_and_the_space_it_reclaimed() {
        assert_eq!(
            printed(
                &IndexOutcome::Compacted {
                    repository: true,
                    bytes_before: 3_400_000_000,
                    bytes_after: 2_200_000_000,
                },
                OutputStyle::plain()
            ),
            ["🧹 Compacted the repository index. Reclaimed 1.2 GB (3.4 GB to 2.2 GB)."]
        );
        assert_eq!(
            printed(
                &IndexOutcome::Compacted {
                    repository: false,
                    bytes_before: 0,
                    bytes_after: 0,
                },
                OutputStyle::plain()
            ),
            ["🧹 Compacted the workspace index. Reclaimed 0.00 MB."]
        );
        let parsed = Cli::try_parse_from(["rift", "index", "compact"]).expect("compact");
        assert!(matches!(
            parsed.command,
            Some(CliCommand::Index {
                command: IndexCommand::Compact {
                    selection: IndexSelection { projects: false }
                }
            })
        ));
    }

    #[test]
    fn a_served_sync_renders_the_same_configuration_as_the_precheck()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("rift.toml");
        std::fs::write(&file, "[server]\nnum_worker = 2\n")?;
        let error = rift_server::load_configuration(root.path()).expect_err("wrong key");
        let failure = rift_protocol::lock::IndexJobFailure {
            slug: error.slug().as_str().to_owned(),
            message: error.to_string(),
            configuration: rift_protocol::lock::ConfigurationFailure::read(&error).map(Box::new),
        };
        let sent = serde_json::to_vec(&failure)?;
        std::fs::write(file, "[server]\nlimits.cpu = 2\n")?;
        let direct = crate::CliError::Index(error);
        let served = crate::CliError::Index(super::sync_failure(serde_json::from_slice(&sent)?));
        assert_eq!(served.rendered(), direct.rendered());
        assert_eq!(
            serde_json::to_value(served.document("index sync"))?,
            serde_json::to_value(direct.document("index sync"))?
        );
        Ok(())
    }

    /// A sync the server refused for the worktree limit names the limit and the held count,
    /// not the server that did not take it.
    /// The limit refusal of the server stops a worktree sync as the typed error it is; any
    /// other failure is noted for the incomplete-operation error.
    #[test]
    fn failed_indexes_share_one_configuration_diagnostic() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("rift.toml"), "[server]\nnum_worker = 2\n")?;
        let failure = super::each::Failed::from_error(
            rift_server::load_configuration(root.path()).expect_err("wrong key"),
        );
        let summary = super::each::summary(
            super::IndexOperation::Sync,
            2,
            [("local", &failure), ("local:dev", &failure)].into_iter(),
        )
        .expect("failed indexes");
        let error = crate::CliError::Index(summary);
        let document = serde_json::to_value(error.document("index sync"))?;
        let diagnostics = document["error"]["diagnostics"]
            .as_array()
            .expect("diagnostics");
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0]["key"], "server.num_worker");
        let text = error.rendered();
        assert_eq!(text.matches("num_worker = 2").count(), 1);
        for label in ["local", "local:dev"] {
            assert!(
                text.contains(&format!("{label}: {}", failure.error)),
                "{text}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_worktree_sync_returns_the_limit_refusal_typed() {
        let output = Output {
            stdout: OutputStyle::plain(),
            stderr: OutputStyle {
                verbosity: Verbosity::Quiet,
                ..OutputStyle::plain()
            },
        };
        let mut failures = Vec::new();
        let limit = refused_sync(
            "127.0.0.1:1".to_owned(),
            1,
            &rift_mcp::JobRequestFailure::Workspace(rift_mcp::WorkspaceRefusal::Limit {
                limit: 16,
                held: 16,
            }),
        );
        let refusal = typed_refusal(limit, "codex-1", &mut failures, &output).expect("typed");
        assert_eq!(refusal.slug(), errors::cli::index_worktree_limit::SLUG);
        assert!(failures.is_empty());
        let other = errors::cli::index_sync_served()
            .listening("127.0.0.1:1")
            .pid(1_u32)
            .detail("refused")
            .error();
        assert!(typed_refusal(other, "codex-1", &mut failures, &output).is_none());
        assert_eq!(failures.len(), 1);
    }

    #[test]
    fn a_sync_refused_for_the_worktree_limit_names_the_limit() {
        let refused = super::refused_sync(
            "127.0.0.1:1".to_owned(),
            1,
            &rift_mcp::JobRequestFailure::Workspace(rift_mcp::WorkspaceRefusal::Limit {
                limit: 16,
                held: 16,
            }),
        );

        assert_eq!(refused.slug(), errors::cli::index_worktree_limit::SLUG);
        assert!(
            refused.to_string().starts_with(
                "the server of this repository keeps 16 worktrees and holds 16, and each has a read in progress"
            ),
            "{refused}"
        );
    }

    /// A sync refused because a server holds the workspace election reads its own code and
    /// says what to do, not `internal_error`.
    #[test]
    fn a_sync_refused_by_a_serving_process_names_its_own_code() {
        let root = tempfile::tempdir().expect("temporary workspace");
        let refused =
            super::served_refusal(root.path(), errors::mcp::election_already_serving().error());

        assert_eq!(refused.slug(), errors::cli::index_sync_served::SLUG);
        assert_eq!(crate::cli_code(&refused), "index_sync_served");
        let error = crate::CliError::Index(refused);
        let rendered = error.rendered();
        assert_eq!(
            rendered,
            concat!(
                "[error] a rift server serves this workspace and did not take the sync: detail the server is starting and has not published its address yet\n\n",
                "    code: index_sync_served\n",
                "    hint: wait until `rift server status` reports serving and retry, or run `rift server stop` and sync again\n",
            )
        );
        let other = errors::mcp::election_storage_failed()
            .operation("read")
            .path(root.path())
            .source(std::io::Error::other("denied"))
            .error();
        assert_eq!(
            super::served_refusal(root.path(), other).slug(),
            errors::mcp::election_storage_failed::SLUG
        );
    }

    #[test]
    fn sync_defaults_to_initial_and_the_configured_revisions() {
        let default = Cli::try_parse_from(["rift", "index", "sync"]).expect("default sync");
        assert!(matches!(
            default.command,
            Some(CliCommand::Index {
                command: IndexCommand::Sync {
                    initial: false,
                    full: false,
                    max_revisions: None,
                    background: false,
                    selection: IndexSelection { projects: false },
                    worktrees: _,
                }
            })
        ));
        let initial =
            Cli::try_parse_from(["rift", "index", "sync", "--initial"]).expect("initial sync");
        assert!(matches!(
            initial.command,
            Some(CliCommand::Index {
                command: IndexCommand::Sync {
                    initial: true,
                    full: false,
                    max_revisions: None,
                    background: false,
                    selection: IndexSelection { projects: false },
                    worktrees: _,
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
            "--projects",
        ])
        .expect("background sync");
        assert!(matches!(
            full.command,
            Some(CliCommand::Index {
                command: IndexCommand::Sync {
                    initial: false,
                    full: true,
                    max_revisions: Some(7),
                    background: true,
                    selection: IndexSelection { projects: true },
                    worktrees: _,
                }
            })
        ));
        for flags in [
            vec!["--initial", "--full"],
            vec!["--full", "--initial"],
            vec!["--max-revisions=0"],
            vec!["--max-revisions=100001"],
            vec!["--project=oss", "--projects"],
        ] {
            assert!(
                Cli::try_parse_from(["rift", "index", "sync"].into_iter().chain(flags)).is_err()
            );
        }
    }

    #[test]
    fn start_line_escapes_the_worktree_name() {
        let start = rift_mcp::index_management::SyncStart {
            from: Some("a\u{1b}[31m\u{202e}b".to_owned()),
            own: false,
            files_differ: 2,
        };
        let text = super::start_line(&start).render(OutputStyle::plain());
        assert!(text.contains("a\\u{1b}[31m\\u{202e}b"), "{text}");
        assert!(!text.contains(['\u{1b}', '\u{202e}']));
    }

    /// #2080: the main worktree would keep the only place, and its linked worktree none.
    #[test]
    fn a_served_prune_leaves_a_single_place_to_its_linked_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("linked");
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&main, "source");
        let folder = linked.to_str().ok_or("linked path")?;
        rift_history::fixture::git(&main, &["worktree", "add", "-q", "--detach", folder]);
        assert_eq!(super::served_prune_root(&linked), main);
        std::fs::write(main.join("rift.toml"), "[server]\nworkspaces = 1\n")?;
        assert_eq!(super::served_prune_root(&linked), linked);
        Ok(())
    }

    #[test]
    fn worktree_sync_keeps_distinct_project_targets() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        for name in ["web", "api"] {
            std::fs::create_dir_all(root.join("packages").join(name))?;
            std::fs::write(
                root.join("packages").join(name).join("lib.rs"),
                "pub fn beacon() {}",
            )?;
        }
        rift_history::fixture::commit_all(&root, "add projects");
        let bases = || {
            ["web", "api"]
                .map(|name| super::each::Target {
                    project: Some(name.to_owned()),
                    profile: None,
                    path: root.join("packages").join(name),
                    root: root.join("packages").join(name),
                    label: name.to_owned(),
                })
                .into_iter()
                .collect()
        };
        for selection in [
            super::WorktreeSelection {
                worktree: vec![".".to_owned()],
                ..Default::default()
            },
            super::WorktreeSelection {
                worktrees: true,
                ..Default::default()
            },
        ] {
            let selected = super::selected_worktrees(bases(), &selection)?;
            assert_eq!(selected.len(), 2);
            assert_eq!(selected[0].0.root, root.join("packages/web"));
            assert_eq!(selected[1].0.root, root.join("packages/api"));
        }
        Ok(())
    }

    #[test]
    fn newest_worktrees_skip_a_checkout_without_the_project_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        std::fs::write(root.join("seed.rs"), "pub fn seed() {}")?;
        rift_history::fixture::commit_all(&root, "initial files");
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("linked&literal%20");
        rift_history::fixture::git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("UTF-8 path")?,
                "HEAD",
            ],
        );
        let project = root.join("packages/web");
        std::fs::create_dir_all(&project)?;
        let bases = || {
            vec![super::each::Target {
                project: Some("web".to_owned()),
                profile: None,
                path: project.clone(),
                root: project.clone(),
                label: "web".to_owned(),
            }]
        };
        let selected = super::selected_worktrees(
            bases(),
            &super::WorktreeSelection {
                worktrees: true,
                ..Default::default()
            },
        )?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.root, project);
        let explicit = super::WorktreeSelection {
            worktree: vec![linked.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let error = super::selected_worktrees(bases(), &explicit)
            .expect_err("explicit selection must have the project folder");
        assert_eq!(
            error.slug(),
            errors::server::context_project_folder_missing::SLUG
        );
        std::fs::create_dir_all(linked.join("packages/web"))?;
        let selected = super::selected_worktrees(
            bases(),
            &super::WorktreeSelection {
                worktrees: true,
                ..Default::default()
            },
        )?;
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().any(|(target, _)| {
            target.root
                == linked
                    .canonicalize()
                    .expect("linked root")
                    .join("packages/web")
        }));
        Ok(())
    }

    #[test]
    fn sync_takes_worktree_options() {
        let parsed = Cli::try_parse_from([
            "rift",
            "index",
            "sync",
            "--worktree=codex-1",
            "--worktree",
            ".",
            "--worktrees",
            "--project=oss",
        ])
        .expect("worktree sync");
        let Some(CliCommand::Index {
            command: IndexCommand::Sync { worktrees, .. },
        }) = parsed.command
        else {
            panic!("sync command");
        };
        assert_eq!(worktrees.worktree, ["codex-1", "."]);
        assert!(worktrees.worktrees);
        assert_eq!(worktrees.project.as_deref(), Some("oss"));
    }

    #[test]
    fn prune_takes_its_scope_as_an_option() {
        for (flags, projects) in [(vec![], false), (vec!["--projects"], true)] {
            let parsed = Cli::try_parse_from(["rift", "index", "prune"].into_iter().chain(flags))
                .expect("prune");
            let Some(CliCommand::Index {
                command: IndexCommand::Prune { selection },
            }) = parsed.command
            else {
                panic!("prune command");
            };
            assert_eq!(selection.projects, projects);
        }
    }

    #[test]
    fn prune_and_sync_outcomes_report_counts_and_sizes() {
        let plain = OutputStyle::plain();
        assert_eq!(
            printed(
                &IndexOutcome::Pruned {
                    revisions: 4,
                    bytes_before: 2_400_000_000,
                    bytes_after: 2_088_000_000,
                    free_bytes: 0,
                },
                plain
            ),
            ["🧹 Removed 4 indexed Git revisions. Reclaimed 312 MB (2.4 GB to 2 GB)."]
        );
        assert_eq!(
            printed(
                &IndexOutcome::Pruned {
                    revisions: 0,
                    bytes_before: 0,
                    bytes_after: 0,
                    free_bytes: 0,
                },
                plain
            ),
            ["💤 Removed 0 indexed Git revisions. Reclaimed 0.00 MB."]
        );
        assert_eq!(
            printed(
                &IndexOutcome::Pruned {
                    revisions: 4,
                    bytes_before: 2_400_000_000,
                    bytes_after: 2_400_000_000,
                    free_bytes: 312_000_000,
                },
                plain
            ),
            [
                "🧹 Removed 4 indexed Git revisions. 312 MB can be reclaimed with rift index compact."
            ]
        );
        let synced = IndexOutcome::Synced {
            symbols: 18_234,
            edges: 40_112,
            pages: 212,
            revisions: 1,
            warnings: Vec::new(),
            unmarked: None,
            elapsed: std::time::Duration::from_millis(12_400),
        };
        assert_eq!(
            printed(&synced, plain),
            ["✅ Indexed 18,234 symbols, 40,112 edges. Analyzed 1 Git revision. (12.4s)"]
        );
        assert_eq!(
            synced.json(),
            serde_json::json!({
                "outcome": "synced",
                "symbols": 18_234,
                "edges": 40_112,
                "pages": 212,
                "revisions": 1,
            })
        );
        assert_eq!(
            printed(
                &IndexOutcome::Launched {
                    pid: 51_234,
                    served: false
                },
                plain
            ),
            [
                "🚀 Started index sync (pid 51234).",
                "💡 rift index info shows when it finishes; errors land in .rift/index-sync.log."
            ]
        );
        assert_eq!(
            printed(
                &IndexOutcome::Launched {
                    pid: 51_234,
                    served: true
                },
                plain
            ),
            [
                "🚀 Started index sync (pid 51234).",
                "💡 rift index info shows when it finishes; rift server logs --level warn shows its errors."
            ]
        );
    }

    #[test]
    fn verbose_details_name_the_counts_and_sizes_the_lines_leave_out() {
        let details: Vec<String> = IndexOutcome::Compacted {
            repository: true,
            bytes_before: 3_400_000,
            bytes_after: 2_200_000,
        }
        .details()
        .iter()
        .map(|line| line.render(OutputStyle::plain()))
        .collect();
        assert_eq!(
            details,
            ["   bytes before  3,400,000", "   bytes after   2,200,000"]
        );
    }

    #[test]
    fn stage_lines_read_the_counts_they_are_given() {
        let counts = super::Counts {
            symbols: 9_412,
            edges: 21_880,
            pages: 212,
            revisions: 2,
            ..super::Counts::default()
        };
        let plain = OutputStyle::plain();
        let line = |stage, state| super::stage_line(stage, state, counts).render(plain);
        assert_eq!(
            line(super::Stage::Source, super::StageState::Running),
            "📦 source  writing...  9,412 symbols  21,880 edges"
        );
        let counting = super::Counts {
            files: 1_234,
            files_total: 5_000,
            ..counts
        };
        let line = |stage, state| super::stage_line(stage, state, counting).render(plain);
        assert_eq!(
            line(super::Stage::Source, super::StageState::Waiting),
            "📦 source  preparing...  1,234/5,000 files"
        );
        assert_eq!(
            line(super::Stage::Source, super::StageState::Running),
            "📦 source  writing...  1,234/5,000 files  9,412 symbols  21,880 edges"
        );
        assert_eq!(
            line(super::Stage::Docs, super::StageState::Waiting),
            "📦 docs    waiting for source..."
        );
        assert_eq!(
            line(super::Stage::Docs, super::StageState::Finished),
            "📦 docs    indexed  212 pages"
        );
        assert_eq!(
            line(super::Stage::History, super::StageState::Running),
            "🔍 history analyzing...  2 Git revisions"
        );
        let prefix = crate::style::log_prefix();
        assert!(prefix.starts_with("[rift]["), "{prefix}");
        assert_eq!(prefix.len(), "[rift][12:04:31] ".len(), "{prefix}");
    }
}
