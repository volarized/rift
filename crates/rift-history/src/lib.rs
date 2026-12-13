//! Version-control access for Rift: reads a workspace's git repository in
//! place, with no checkout and no `git` subprocess.
//!
//! [`Repository`] opens the repository that versions a workspace root,
//! resolves revision spellings to commits, serves the committed tree -
//! paths and blob bytes - and lists the first-parent commits that changed
//! one path, so a read can be answered from any revision without touching
//! the working tree.

mod commits;
mod contribution;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixture;
mod git_index;
mod repository;
mod source;
mod working;
pub use source::{GitSourceFile, GitSourceSelection, GitSourceState, validate_saved_submodule};

pub use commits::{ChangedBlob, ChangedBlobs, CommitFacts, TaggedCommit, WindowCommit};
pub use contribution::HistoryContributionAdapter;
pub use git_index::{GitIndexSnapshot, GitIndexSource};
pub use repository::{
    ChangedFiles, PathHistory, PathRevision, REVISION_TREE_ENTRIES_MAX, Repository,
    ResolvedRevision, TreeFile,
};
pub use working::{WorkingForm, WorkingForms};
