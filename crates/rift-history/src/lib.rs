//! Version-control access for Rift: reads a workspace's git repository in
//! place, with no checkout and no `git` subprocess.
//!
//! [`Repository`] opens the repository that versions a workspace root,
//! resolves revision spellings to commits, serves the committed tree -
//! paths and blob bytes - and compares first-parent commit trees, so a read
//! can be answered from any revision without touching
//! the working tree.

mod commits;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixture;
mod git_index;
mod names;
mod repository;
mod source;
mod spelling;
mod status;
mod working;
mod worktrees;
pub use source::{
    GitSourceFile, GitSourceSelection, GitSourceState, PathState, is_saved_folder, saved_submodule,
    validate_saved_submodule,
};

pub use commits::{ChangedBlob, ChangedBlobs, CommitFacts, TaggedCommit, WindowCommit};
pub use git_index::{GitIndexSnapshot, GitIndexSource};
pub use names::served_name;
pub use repository::{RecordedSubmodules, Repository, ResolvedRevision, TreeFile, WorkingTreeRows};
pub use working::{WorkingForm, WorkingForms};
pub use worktrees::{GitWorktree, NamedRevision};
