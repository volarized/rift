//! SPARQL evaluation over Rift's graph model.
//!
//! A caller states one read's facts - symbols, syntax elements, source units, revisions, and the edges
//! between them - as [`GraphFact`] values. [`GraphDatasetBuilder`] writes each fact as triples
//! over the fixed vocabulary under [`VOCABULARY_NAMESPACE`], within [`GraphLimits`].
//! [`GraphQuery::parse`] admits one SPARQL 1.2 query, and
//! [`GraphDataset::evaluate`] answers it as a [`GraphAnswer`].
//!
//! # Examples
//!
//! ```
//! use rift_protocol::read::{Language, SymbolFqdn};
//! use rift_search::sparql::{
//!     GraphAnswer, GraphDataset, GraphFact, GraphLimits, GraphQuery, GraphTerm,
//!     QueryCancellation, SymbolRelation,
//! };
//!
//! let limits = GraphLimits::default();
//! let rust = Language { name: "rust".to_owned(), dialect: None };
//! let main = SymbolFqdn::parse("rift://symbol/local/~/rust/app#main").expect("canonical symbol FQDN");
//! let parse = SymbolFqdn::parse("rift://symbol/local/~/rust/app/parser#parse").expect("canonical symbol FQDN");
//! let mut graph = GraphDataset::builder(limits);
//! graph.insert(GraphFact::Symbol { symbol: &main, kind: "function", language: &rust })?;
//! graph.insert(GraphFact::Relation {
//!     source: &main,
//!     relation: SymbolRelation::Calls,
//!     target: &parse,
//! })?;
//! let dataset = graph.build();
//!
//! let query = GraphQuery::parse("SELECT ?callee { ?caller :kind \"function\" ; :calls ?callee }", &limits)?;
//! let GraphAnswer::Solutions(table) = dataset.evaluate(&query, &QueryCancellation::new())? else {
//!     unreachable!("a SELECT answers solutions");
//! };
//! assert_eq!(table.rows, vec![vec![Some(GraphTerm::Iri(parse.as_str().to_owned()))]]);
//! # Ok::<(), rift_error::RiftError>(())
//! ```

mod admission;
mod dataset;
mod dispatch;
mod evaluation;
mod expression;
mod inventory;
mod limits;
mod presentation;
mod query;
mod query_thread;
mod requirements;
mod retrieval;
mod vocabulary;

#[cfg(test)]
mod conformance_tests;
#[cfg(test)]
mod tests;

/// The named graph of the accepted local publication.
pub const LOCAL_GRAPH: &str = "urn:rift:graph:local";

pub use dataset::{
    FlowCallSite, GraphDataset, GraphDatasetBuilder, GraphFact, HistoryEvent, QueryFlow,
    QueryFlowStep, QueryFlows, RevisionIri, SymbolAddress, SymbolRelation, SyntaxAddress,
    SyntaxFact, SyntaxLocation,
};
pub use evaluation::{GraphAnswer, GraphTerm, QueryCancellation, SolutionTable};
pub use inventory::{
    EdgeReification, OccurrenceSelection, SemanticAdjacency, SemanticEdges, SemanticHeritage,
    SemanticInventory, TypeSelection,
};
pub use limits::{
    ALGEBRA_DEPTH_MAX, ANSWER_BYTES_MAX, BRACKETS_MAX, COMPUTED_BYTES_MAX, EVALUATION_TIMEOUT,
    EXPRESSION_BYTES_MAX, GraphLimits, GraphLimitsBuilder, LITERAL_BYTES_MAX, OPERATORS_MAX,
    PATTERNS_MAX, QUERY_BYTES_MAX, SOLUTIONS_MAX, TRIPLES_MAX,
};
pub use presentation::{QueryField, QueryPresentation};
pub use query::GraphQuery;
pub use requirements::{
    AdjacencySelection, AdjacencyStep, ReachedContributions, SymbolSelection, SyntaxSelection,
};
pub use retrieval::{FLOW_SEEDS_MAX, RetrievalSelection};
pub use vocabulary::{
    PropertyDefinition, VOCABULARY_NAMESPACE, VocabularyClass, VocabularyProperty,
    VocabularyResource, VocabularyValue,
};

mod projection;
pub use projection::QueryAnswerProjection;
