//! The history store: the commits the history task analyzed, kept once per
//! repository so every worktree of it reads them without analyzing them again.
//!
//! The `[providers.history]` strategy selects commits. Each analyzed commit records
//! its comparison base, changed paths, renames and declaration changes. In a Git
//! repository each derivation has its own tables in the common `.rift/index` file.
//! `history_scopes` maps a derivation to its table prefix. A folder permission refusal
//! selects the worktree's fallback index and appears in [`HistoryStore::worktree_fallback`].
//!
//! Each scope has one exclusive filler. Open stores, readers and fillers hold a shared
//! live lock. A sweep takes that lock exclusively before dropping an inactive scope.
//!
//! The full-text table over commit messages is external content over the
//! commit rows, so every delete removes a row's index entries with the
//! `'delete'` command while the row still holds the message they were indexed
//! from.

mod database;
pub mod edges;
mod lock;
mod namespace;
mod record;
mod store;

pub use database::{HeldCommit, StoreFiller, StoreReader, StoreReads, StoredCommit};
pub use record::{ChangedPath, CommitRecord, DeclarationChange, MovedDeclaration, RenamedPath};
pub use store::{HistoryStore, STORE_FOLDER_NAME, StoreLocation, SweptRevisions, WorktreeFallback};

#[cfg(test)]
mod tests;
