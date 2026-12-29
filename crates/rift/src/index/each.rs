//! One index operation repeated over the current project and every index it serves.

use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_mcp::index_management::{self, IndexScope};

use crate::style::{Format, Glyph, Output, StatusLine, Stream, Verbosity, log_prefix};

/// The index operation repeated over each served index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IndexOperation {
    Sync,
    Compact,
    Prune,
}

impl IndexOperation {
    /// The operation as its error and its lines name it.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Compact => "compaction",
            Self::Prune => "prune",
        }
    }

    /// The command path its outcome document carries.
    pub(super) const fn command(self) -> &'static str {
        match self {
            Self::Sync => "index sync",
            Self::Compact => "index compact",
            Self::Prune => "index prune",
        }
    }
}

/// One index's entry of a repeated operation: which index, and what the operation answered.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(super) struct IndexEntry<T> {
    /// The registered project the index belongs to; absent for the current project.
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    /// The profile the index serves; absent for a project's own index.
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    path: PathBuf,
    #[serde(flatten)]
    pub(super) result: EntryResult<T>,
    /// The served address: `local`, `local:dev`, `local@oss`, `local@oss:dev`.
    #[serde(skip)]
    pub(super) label: String,
}

/// What the operation on one index answered.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub(super) enum EntryResult<T> {
    Done(T),
    Failed(Failed),
}

/// An index whose operation failed, with the error it reported.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename = "failed")]
pub(super) struct Failed {
    pub(super) error: String,
    #[serde(skip)]
    configuration: Option<RiftError>,
}

impl Failed {
    pub(super) fn from_error(error: RiftError) -> Self {
        match crate::ConfigurationProblem::read(&error) {
            Some(problem) => Self {
                error: problem.location(),
                configuration: Some(error),
            },
            None => Self {
                error: error.to_string(),
                configuration: None,
            },
        }
    }
}

/// One index an operation visits: whom it belongs to, where it is, and how it is named.
#[derive(Debug)]
pub(super) struct Target {
    /// The registered project the index belongs to; absent for the current project.
    pub(super) project: Option<String>,
    /// The profile the index serves; absent for a project's own index.
    pub(super) profile: Option<String>,
    /// The folder reported for the index.
    pub(super) path: PathBuf,
    /// The folder the operation runs at.
    pub(super) root: PathBuf,
    /// The served address, with the worktree when one is named.
    pub(super) label: String,
}

impl Target {
    /// The current project's own index.
    pub(super) fn current() -> Self {
        Self {
            project: None,
            profile: None,
            path: PathBuf::from("."),
            root: PathBuf::from("."),
            label: IndexScope::Current.to_string(),
        }
    }
}

/// The current project and every index it serves, as targets.
pub(super) async fn served_targets() -> Result<Vec<Target>, RiftError> {
    let home = std::env::home_dir();
    let indexes = super::super::update::run_blocking(move || {
        index_management::served_indexes(&super::project_root(Path::new(".")), home.as_deref())
    })
    .await?;
    Ok(indexes
        .into_iter()
        .map(|(scope, path)| Target {
            project: scope.project().map(str::to_owned),
            profile: scope.profile().map(str::to_owned),
            root: if scope == IndexScope::Current {
                PathBuf::from(".")
            } else {
                path.clone()
            },
            label: scope.to_string(),
            path,
        })
        .collect())
}

/// Runs `act` on the current project and then on each index it serves, one at a time so
/// one operation holds memory at a time. A failed index leaves the others to run. Each
/// index is announced on stderr before `act` runs, where the stage lines print.
pub(super) async fn for_each_index<T>(
    output: &Output,
    act: impl AsyncFnMut(&Path) -> Result<T, RiftError>,
) -> Result<Vec<IndexEntry<T>>, RiftError> {
    let targets = served_targets().await?;
    Ok(for_each_target(output, targets, act).await)
}

/// Runs `act` on each target, as [`for_each_index`] does.
pub(super) async fn for_each_target<T>(
    output: &Output,
    targets: Vec<Target>,
    mut act: impl AsyncFnMut(&Path) -> Result<T, RiftError>,
) -> Vec<IndexEntry<T>> {
    let shows =
        output.stderr.format == Format::Human && output.stderr.verbosity != Verbosity::Quiet;
    let mut entries = Vec::with_capacity(targets.len());
    for target in targets {
        if shows {
            let line = StatusLine::new(Glyph::Data)
                .text("index ")
                .value(target.label.clone());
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
        let result = match act(&target.root).await {
            Ok(done) => EntryResult::Done(done),
            Err(error) => EntryResult::Failed(Failed::from_error(error)),
        };
        entries.push(IndexEntry {
            project: target.project,
            profile: target.profile,
            path: target.path,
            result,
            label: target.label,
        });
    }
    entries
}

/// The indexes whose operation failed.
pub(super) fn failed<T>(entries: &[IndexEntry<T>]) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(entry.result, EntryResult::Failed(_)))
        .count()
}

/// The error naming each index whose `operation` failed, when any did.
pub(super) fn incomplete<T>(
    operation: IndexOperation,
    entries: &[IndexEntry<T>],
) -> Option<RiftError> {
    let failures = entries.iter().filter_map(|entry| match &entry.result {
        EntryResult::Failed(failure) => Some((entry.label.as_str(), failure)),
        EntryResult::Done(_) => None,
    });
    summary(operation, entries.len(), failures)
}

/// Each failed index points to its file. The details travel once per file.
pub(super) fn summary<'a>(
    operation: IndexOperation,
    total: usize,
    failures: impl Iterator<Item = (&'a str, &'a Failed)>,
) -> Option<RiftError> {
    let mut details = Vec::new();
    let mut files = std::collections::BTreeMap::new();
    for (name, failure) in failures {
        details.push(format!("{name}: {}", failure.error));
        if let Some(error) = &failure.configuration {
            files.entry(&failure.error).or_insert(error);
        }
    }
    (!details.is_empty()).then(|| {
        let mut error = errors::cli::index_operation_incomplete()
            .operation(operation.name())
            .failed(u64::try_from(details.len()).unwrap_or(u64::MAX))
            .total(u64::try_from(total).unwrap_or(u64::MAX))
            .detail(details.join("; "))
            .error();
        for cause in files.into_values() {
            error = error.with(rift_error::ErrorContext::with_flags(
                "configuration",
                rift_error::ErrorValue::cause(cause.clone()),
                false,
                false,
            ));
        }
        error
    })
}

/// The line of a failed index.
pub(super) fn failed_line(label: &str, error: &str) -> StatusLine {
    StatusLine::new(Glyph::Error)
        .value(label.to_owned())
        .text(": ")
        .text(error.to_owned())
}
