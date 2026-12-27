//! What one analyzed commit writes into the store.

use rift_protocol::read::CommitAuthor;

/// Captured contribution change and the canonical owners established on each side.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionRecord {
    /// Canonical owner before the comparison.
    pub before: Option<rift_protocol::identity::SymbolAddress>,
    /// Canonical owner after the comparison.
    pub after: Option<rift_protocol::identity::SymbolAddress>,
    /// The shared comparison, including exact Source identities and bindings.
    pub change: rift_protocol::change::ContributionChange,
}

/// One analyzed commit, built before the write transaction opens.
#[derive(Clone, Debug, PartialEq)]
pub struct CommitRecord {
    /// The commit id, full lowercase hex.
    pub id: String,
    /// The commit this one was compared with: its first parent, or the
    /// release before it. Absent when the commit was compared with nothing.
    pub base: Option<String>,
    /// Whether history past this commit is out of the store's reach: a
    /// shallow clone's boundary, or a commit compared with nothing although
    /// it has a parent.
    pub boundary: bool,
    /// Whether path coverage establishes this comparison.
    pub complete: bool,
    /// The author the commit records.
    pub author: CommitAuthor,
    /// The committer time, an RFC 3339 date-time carrying the recorded
    /// offset.
    pub committed_at: String,
    /// The committer time in seconds since the Unix epoch, which orders
    /// commits across offsets.
    pub time: i64,
    /// The full commit message.
    pub message: String,
    /// Visible paths changed by the commit, in path order.
    pub paths: Vec<String>,
    /// Captured contribution comparisons against the selected base.
    pub contributions: Vec<ContributionRecord>,
}

/// Why the store holds no comparison for a selected commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalysisFailure {
    /// What ended the analysis, in the words of its error.
    pub reason: String,
    /// Whether the analysis ends the same way each time, as under a limit the commit
    /// exceeds. The history task analyzes the commit of any other failure again.
    pub lasting: bool,
}

/// One selected commit whose analysis failed.
#[derive(Clone, Debug, PartialEq)]
pub struct UnanalyzedCommit {
    /// The commit id, full lowercase hex.
    pub id: String,
    /// The commit it was to be compared with.
    pub base: Option<String>,
    /// Whether history past it is out of the store's reach.
    pub boundary: bool,
    /// Why there is no comparison.
    pub failure: AnalysisFailure,
    /// The commit's own facts and changed paths, where Git still answers both. The record
    /// is not `complete` and holds no contribution.
    pub facts: Option<CommitRecord>,
}
