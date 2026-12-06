//! The contract every Rift index answers under.
//!
//! One reader runs one ranking input for one query phase and returns ordered
//! identities. The project index and a later database-backed global index
//! implement the same three methods, so the coordination that runs precise
//! before broad across selected indexes is written once. Storage-specific rows
//! stay behind the implementation.

use std::pin::Pin;

use crate::document::{CorpusRevision, DocumentIdentity, FieldSet, IndexDocument};
use crate::fusion::{RankingInput, RankingInputKind, RankingInputSet};
use crate::query::{ParsedQuery, QueryPhase};
use rift_error::RiftError;

/// A future a reader returns. Readers are asynchronous because some of them
/// hold a database; declaring the future here keeps the contract usable
/// through a trait object, which is what lets one request coordinate several
/// selected indexes.
pub type ReaderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What one index can answer, and what its rows mean.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexCapabilities {
    analyzer_revision: String,
    corpus_revision: CorpusRevision,
    available_fields: FieldSet,
    ranking_inputs: RankingInputSet,
}

impl IndexCapabilities {
    /// States what one index publishes and which inputs it can run.
    #[must_use]
    pub fn new(
        analyzer_revision: impl Into<String>,
        corpus_revision: CorpusRevision,
        available_fields: FieldSet,
        ranking_inputs: RankingInputSet,
    ) -> Self {
        Self {
            analyzer_revision: analyzer_revision.into(),
            corpus_revision,
            available_fields,
            ranking_inputs,
        }
    }

    /// The analyzer revision that derived the documents.
    #[must_use]
    pub fn analyzer_revision(&self) -> &str {
        &self.analyzer_revision
    }

    /// The corpus revision the stored rows carry.
    #[must_use]
    pub const fn corpus_revision(&self) -> &CorpusRevision {
        &self.corpus_revision
    }

    /// The fields this index's documents actually filled.
    #[must_use]
    pub const fn available_fields(&self) -> FieldSet {
        self.available_fields
    }

    /// The ranking inputs this index can run.
    #[must_use]
    pub const fn ranking_inputs(&self) -> RankingInputSet {
        self.ranking_inputs
    }
}

/// One ranking request against one index.
#[derive(Clone, Copy, Debug)]
pub struct RankRequest<'a> {
    query: &'a ParsedQuery,
    input: RankingInputKind,
    phase: QueryPhase,
    bound: usize,
}

impl<'a> RankRequest<'a> {
    /// Names the query, the input to run, the phase to run it in, and the
    /// candidates the caller will keep.
    #[must_use]
    pub const fn new(
        query: &'a ParsedQuery,
        input: RankingInputKind,
        phase: QueryPhase,
        bound: usize,
    ) -> Self {
        Self {
            query,
            input,
            phase,
            bound,
        }
    }

    /// The parsed query every input reads.
    #[must_use]
    pub const fn query(&self) -> &'a ParsedQuery {
        self.query
    }

    /// Which input to run.
    #[must_use]
    pub const fn input(&self) -> RankingInputKind {
        self.input
    }

    /// Which phase to run it in.
    #[must_use]
    pub const fn phase(&self) -> QueryPhase {
        self.phase
    }

    /// Candidates the caller will keep from this input.
    #[must_use]
    pub const fn bound(&self) -> usize {
        self.bound
    }
}

/// One index a query phase can run against.
pub trait IndexReader: Send + Sync {
    /// What this index publishes and which inputs it can run.
    fn capabilities(&self) -> IndexCapabilities;

    /// Runs one ranking input for one phase, best first.
    ///
    /// An input this index does not carry answers with
    /// [`RankingInput::unanswered`] rather than refusing: a missing vector
    /// ranking must leave the identifier and full-text answers usable.
    fn rank<'a>(
        &'a self,
        request: RankRequest<'a>,
    ) -> ReaderFuture<'a, Result<RankingInput, RiftError>>;

    /// Reads one document by its stable identity, or `None` when this index
    /// does not hold it.
    fn document<'a>(
        &'a self,
        identity: &'a DocumentIdentity,
    ) -> ReaderFuture<'a, Result<Option<IndexDocument>, RiftError>>;
}

#[cfg(test)]
mod tests {
    use super::IndexCapabilities;
    use crate::document::{CorpusRevision, FieldSet, SearchableField};
    use crate::fusion::{RankingInputKind, RankingInputSet};

    #[test]
    fn test_capabilities_report_what_they_were_built_with() {
        let held = IndexCapabilities::new(
            "analyzer-0",
            CorpusRevision::current(),
            FieldSet::of(SearchableField::Name),
            RankingInputSet::of(RankingInputKind::Lexical),
        );
        assert_eq!(held.analyzer_revision(), "analyzer-0");
        assert_eq!(held.corpus_revision(), &CorpusRevision::current());
        assert!(held.available_fields().holds(SearchableField::Name));
        assert!(held.ranking_inputs().holds(RankingInputKind::Lexical));
    }
}
