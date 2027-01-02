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
mod reference_format;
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

pub use commits::{ChangedBlob, ChangedBlobs, CommitFacts, TagTarget, TaggedCommit, WindowCommit};
pub use git_index::{GitIndexSnapshot, GitIndexSource};
pub use names::{log_second_spelling, served_name};
pub use repository::{RecordedSubmodules, Repository, ResolvedRevision, TreeFile, WorkingTreeRows};
pub use spelling::served_form;
pub use status::saved_bytes;
pub use working::{WorkingForm, WorkingForms};
pub use worktrees::{GitWorktree, NamedRevision, RevisionNames};

/// Whether `error` leaves the live files readable without Git history: no repository, or
/// one in a format whose commits this build does not read. A damaged one is none of these.
#[must_use]
pub fn is_live_only(error: &rift_error::RiftError) -> bool {
    matches!(
        error.slug(),
        rift_error::errors::history::unversioned::SLUG
            | rift_error::errors::history::object_format::SLUG
            | rift_error::errors::history::reference_format::SLUG
    )
}
