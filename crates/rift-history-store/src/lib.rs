//! The history store: the commits the history task analyzed, kept once per
//! repository so every worktree of it reads them without analyzing them again.
//!
//! The `[providers.history]` strategy selects commits. Each analyzed commit records
//! its comparison base and captured contribution changes, and a commit whose analysis
//! failed records the reason. In a Git
//! repository each derivation has its own tables in the common `.rift/index` file.
//! `history_scopes` maps a derivation to its table prefix. A folder permission refusal
//! returns the typed history store folder error.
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

pub use database::{
    HeldCommit, StoreFiller, StoreReader, StoreReads, StoreSnapshots, StoredCommit,
};
pub use record::{AnalysisFailure, CommitRecord, ContributionRecord, UnanalyzedCommit};
pub use store::{HistoryStore, STORE_FOLDER_NAME, StoreLocation, SweptRevisions};

#[cfg(test)]
mod tests;
