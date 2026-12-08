//! One index over the lexical search tier.
//!
//! [`SearchIndex`] owns the lexical index on the index database, so a caller drives
//! search through it and never opens the store itself.
//!
//! Nothing here knows what a server is. The caller drives
//! [`SearchIndex::replace_lexical`] and [`SearchIndex::apply_lexical`] on whatever task
//! it likes.

use std::path::Path;
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_index::{DatabaseName, DatabasePool, DatabaseReadings, WorkspaceDatabase};
use rift_index::{
    LexicalChange, LexicalIndexLimits, LexicalRanking, LexicalSearchIndex, PatternCandidates,
    RevisionScoped, TrigramBatch,
};
use rift_ranking::{
    BodyTerms, FileRowFrequencies, IndexDocument, ParsedQuery, Prefilter, QueryPhase, RankingInput,
};

/// The ranking inputs one query phase produced, best first.
///
/// Neither input carries a score across this boundary: the caller fuses them
/// with the identifier ranking it built itself, so all inputs meet in one
/// place under one set of weights.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreRanking {
    inputs: Vec<RankingInput>,
    lexical_truncated_at: Option<u32>,
}

impl StoreRanking {
    /// Names the inputs one phase produced and the bound the full-text ranking
    /// stopped at.
    #[must_use]
    pub const fn new(inputs: Vec<RankingInput>, lexical_truncated_at: Option<u32>) -> Self {
        Self {
            inputs,
            lexical_truncated_at,
        }
    }

    /// The inputs, in the order the store ran them.
    #[must_use]
    pub fn inputs(&self) -> &[RankingInput] {
        &self.inputs
    }

    /// The inputs, owned.
    #[must_use]
    pub fn into_inputs(self) -> Vec<RankingInput> {
        self.inputs
    }

    /// The bound the full-text ranking stopped at while its store held a
    /// match past it, or `None` when it ranked every match.
    #[must_use]
    pub const fn lexical_truncated_at(&self) -> Option<u32> {
        self.lexical_truncated_at
    }
}

/// The lexical search tier over the index database.
#[derive(Debug)]
pub struct SearchIndex {
    database: Arc<WorkspaceDatabase>,
    lexical: LexicalSearchIndex,
    limits: LexicalIndexLimits,
}

impl SearchIndex {
    /// Opens the index database below `state_directory` and attaches the lexical tier.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the index database cannot be opened or its layout
    /// cannot be created.
    ///
    /// # Cancel safety
    ///
    /// Cancellation may leave the database file created without its layout. Opening
    /// again retries safely: the layout is created in one transaction.
    pub async fn open(
        state_directory: &Path,
        limits: LexicalIndexLimits,
    ) -> Result<Self, RiftError> {
        let pool = DatabasePool::new(limits.pool_slots(), limits.busy_timeout_ms());
        let database = WorkspaceDatabase::open(
            &DatabaseName::Index.path(state_directory),
            DatabaseName::Index,
            pool,
        )
        .await?;
        Ok(Self::attached(database, limits))
    }

    /// Attaches the lexical tier to the open index database.
    #[must_use]
    pub fn attached(database: Arc<WorkspaceDatabase>, limits: LexicalIndexLimits) -> Self {
        let lexical = LexicalSearchIndex::attached(Arc::clone(&database), limits);
        Self {
            database,
            lexical,
            limits,
        }
    }

    /// Stops the index database's worker by the shared shutdown deadline.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] if the worker fails or cannot stop before the deadline.
    pub async fn shutdown(&self, deadline: tokio::time::Instant) -> Result<(), RiftError> {
        self.database.shutdown(deadline).await
    }

    /// Merges the index's search tables and checkpoints its write-ahead log, through the
    /// database's one writer, reporting each step to `progress`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when a merge fails or a reader keeps the log from truncating.
    pub async fn compact(
        &self,
        progress: &(dyn Fn(rift_protocol::lock::IndexCompactStep) + Sync),
    ) -> Result<(), RiftError> {
        self.database.compact_index(progress).await
    }

    /// Keeps readings for the index database.
    #[must_use]
    pub fn database_readings(&self) -> Vec<Arc<DatabaseReadings>> {
        vec![self.database.readings()]
    }

    /// The bounds the lexical tier enforces on what it is handed.
    #[must_use]
    pub const fn lexical_limits(&self) -> LexicalIndexLimits {
        self.limits
    }
    /// Replaces the whole lexical set and stamps `tree_revision`, in one transaction,
    /// recording no file digest.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation before the commit leaves the previous unit set and stamp intact.
    pub async fn replace_lexical(
        &self,
        documents: &[IndexDocument],
        tree_revision: &str,
    ) -> Result<(), RiftError> {
        self.lexical.replace_all(documents, tree_revision).await
    }

    /// Replaces lexical documents and their documentation metadata atomically.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses either collection.
    pub async fn replace_lexical_with_documentation(
        &self,
        documents: &[IndexDocument],
        tree_revision: &str,
        documentation: &rift_index::DocumentationCollection,
    ) -> Result<(), RiftError> {
        self.lexical
            .replace_all_with_documentation(documents, tree_revision, documentation)
            .await
    }

    /// The content digest each stored file's lexical rows were derived from, when those
    /// rows were derived under `derivation_revision`; `None` when no stored row can be
    /// kept.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses the read.
    ///
    /// # Cancel safety
    ///
    /// Cancellation performs no writes.
    pub async fn recorded_lexical_files(
        &self,
        derivation_revision: &str,
    ) -> Result<Option<rift_index::WorkspaceDigests>, RiftError> {
        self.lexical.recorded_files(derivation_revision).await
    }

    /// Deletes every lexical row and recorded digest and stamps no publication under
    /// `derivation_revision`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation before the commit leaves every row and the stamp intact.
    pub async fn clear_lexical(&self, derivation_revision: &str) -> Result<(), RiftError> {
        self.lexical.clear(derivation_revision).await
    }

    /// Applies one change set's lexical units and digests and stamps `stamp`, in one
    /// transaction, leaving the documentation metadata as it is.
    ///
    /// A rebuild that named the files it read pays one delete and one insert batch per
    /// changed path, against a rewrite of every indexed unit.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation before the commit leaves the previous unit set and stamp intact.
    pub async fn apply_lexical(
        &self,
        change: &LexicalChange,
        stamp: &rift_index::LexicalStamp,
    ) -> Result<(), RiftError> {
        self.lexical.apply(change, stamp).await
    }

    /// Applies lexical changes and documentation metadata in one transaction.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses either collection.
    pub async fn apply_lexical_with_documentation(
        &self,
        change: &LexicalChange,
        stamp: &rift_index::LexicalStamp,
        documentation: &rift_index::DocumentationCollection,
    ) -> Result<(), RiftError> {
        self.lexical
            .apply_with_documentation(change, stamp, documentation)
            .await
    }

    /// Runs the store's ranking inputs for one query phase, best first.
    ///
    /// A query carrying no member returns no input: the full-text ranking has
    /// no term to match.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation performs no writes; the store issues read-only queries.
    pub async fn rank(
        &self,
        tree_revision: &str,
        query: &ParsedQuery,
        phase: QueryPhase,
        limit: u32,
    ) -> Result<RevisionScoped<StoreRanking>, RiftError> {
        self.rank_with_path(tree_revision, query, phase, limit, None)
            .await
    }

    /// Ranks the lexical store within an exact project path when supplied.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::rank`].
    pub async fn rank_with_path(
        &self,
        tree_revision: &str,
        query: &ParsedQuery,
        phase: QueryPhase,
        limit: u32,
        path: Option<&ProjectPath>,
    ) -> Result<RevisionScoped<StoreRanking>, RiftError> {
        Ok(
            match self
                .lexical
                .search_with_path(tree_revision, query, phase, limit, path)
                .await?
            {
                RevisionScoped::Matched(lexical) => {
                    RevisionScoped::Matched(Self::rank_with_lexical(query, lexical))
                }
                RevisionScoped::OtherRevision(stored) => RevisionScoped::OtherRevision(stored),
                RevisionScoped::NoRevision => RevisionScoped::NoRevision,
            },
        )
    }

    /// Completes a ranking from the lexical result of one captured tree.
    #[must_use]
    pub fn rank_with_lexical(query: &ParsedQuery, lexical: LexicalRanking) -> StoreRanking {
        if query.is_empty() {
            return StoreRanking::new(Vec::new(), None);
        }
        let lexical_truncated_at = lexical.truncated_at();
        StoreRanking::new(vec![lexical.into_input()], lexical_truncated_at)
    }

    /// How many file rows the lexical tier holds for `tree_revision`, and how many of them
    /// hold each of `terms`: the document frequencies a body match scores declarations
    /// with.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation performs no writes; the store reads in one read-only transaction.
    pub async fn file_row_frequencies(
        &self,
        tree_revision: &str,
        terms: &BodyTerms,
    ) -> Result<RevisionScoped<FileRowFrequencies>, RiftError> {
        self.lexical
            .file_row_frequencies(tree_revision, terms)
            .await
    }

    /// The files a regex pattern's prefilter selects from the lexical tier's trigram index,
    /// for the tree stamped `tree_revision`; see [`LexicalSearchIndex::pattern_candidates`].
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation performs no writes; the store reads in one read-only transaction.
    pub async fn pattern_candidates(
        &self,
        tree_revision: &str,
        prefilter: &Prefilter,
        line_bound: bool,
        rows_max: u32,
    ) -> Result<RevisionScoped<PatternCandidates>, RiftError> {
        self.lexical
            .pattern_candidates(tree_revision, prefilter, line_bound, rows_max)
            .await
    }

    /// Indexes the oldest file rows the lexical tier's trigram index lacks, in one bounded
    /// transaction; see [`LexicalSearchIndex::index_trigrams`].
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation before the commit leaves the index and the lacking rows as they were.
    pub async fn index_trigrams(&self) -> Result<TrigramBatch, RiftError> {
        self.lexical.index_trigrams().await
    }

    /// The tree revision the lexical tier is stamped with.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the lexical store refuses.
    ///
    /// # Cancel safety
    ///
    /// Cancellation performs no writes; this issues one read-only lookup.
    pub async fn tree_revision(&self) -> Result<Option<String>, RiftError> {
        self.lexical.tree_revision().await
    }
}

#[cfg(test)]
mod store_error_tests {
    use rift_core::ProjectPath;
    use rift_error::{RiftError, errors};
    use rift_index::{
        DatabaseName, DatabasePool, LexicalIndexLimits, LexicalSearchIndex, WorkspaceDatabase,
    };
    use rift_ranking::{
        DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument,
        SearchableField,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// The bound one document crosses, so the refusal carries limit evidence.
    fn one_unit_limits() -> LexicalIndexLimits {
        LexicalIndexLimits::new(1, 1 << 20, 32, 4, 1_000)
    }

    /// One symbol document, named and carrying its signature.
    fn symbol(
        identity: &str,
        path: &str,
        name: &str,
        signature: &str,
    ) -> Result<IndexDocument, Box<dyn std::error::Error>> {
        let fields = DocumentFields::empty()
            .with(SearchableField::Name, name)
            .with(SearchableField::Signature, signature);
        let digest = fields.digest();
        Ok(IndexDocument::new(
            DocumentIdentity::new(identity)?,
            DocumentLocation::Project(ProjectPath::new(path.to_owned())?),
            DocumentKind::Symbol,
            digest,
            fields,
        )?)
    }

    async fn refusal() -> Result<RiftError, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = WorkspaceDatabase::open(
            &directory.path().join("db"),
            DatabaseName::Index,
            DatabasePool::new(4, 1_000),
        )
        .await?;
        let index = LexicalSearchIndex::attached(database, one_unit_limits());
        let documents = [
            symbol(
                "rift://declaration/rust/a.rs/first",
                "a.rs",
                "first",
                "fn first() {}",
            )?,
            symbol(
                "rift://declaration/rust/a.rs/second",
                "a.rs",
                "second",
                "fn second() {}",
            )?,
        ];
        let refused = index
            .replace_all(&documents, "revision")
            .await
            .expect_err("two documents must cross a units_max of one");
        Ok(refused)
    }

    #[tokio::test]
    async fn a_store_refusal_keeps_its_action_once() -> TestResult {
        let error = refusal().await?;
        assert_eq!(error.slug(), errors::index::lexical_unit_limit::SLUG);
        let message = error.to_string();

        let action = "reduce indexed units below 1 and retry";
        assert_eq!(error.action(), action);
        assert_eq!(
            message.matches(action).count(),
            1,
            "the action must appear once: {message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_store_refusal_keeps_its_field_and_numbers() -> TestResult {
        let error = refusal().await?;
        let context = error.context().collect::<Vec<_>>();
        assert!(context.contains(&("field", "units_max".to_owned())));
        assert!(context.contains(&("observed", "2".to_owned())));
        assert!(context.contains(&("maximum", "1".to_owned())));
        Ok(())
    }

    #[tokio::test]
    async fn a_store_refusal_renders_its_explanation_once() -> TestResult {
        let message = refusal().await?.to_string();

        let explanation = "lexical index received more units";
        assert_eq!(
            message.matches(explanation).count(),
            1,
            "the explanation must appear once: {message}"
        );
        Ok(())
    }
}
