//! Evaluation of one admitted query over one dataset, within its answer and time bounds.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use oxrdf::{BaseDirection, GraphName, Term, TermRef, Triple};
use rift_error::{RiftError, errors};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::query::{RdfDirection, RdfTerm, RdfTriple};
use rift_protocol::symbol_read::SymbolUnavailableReason;
use spareval::{
    CancellationToken, QueryEvaluationError, QueryEvaluator, QueryResults, QuerySolutionIter,
    QueryTripleIter,
};
use spargebra::Query;

use super::dataset::GraphDataset;
use super::expression::ExpressionBudget;
use super::limits::GraphLimits;
use super::query::GraphQuery;
use super::query_thread::{self, Watch};
use super::resolution::{Resolutions, SharedCandidates};

mod row_choices;

#[cfg(test)]
pub(super) use row_choices::matches_by_row;

/// Cancellation one evaluation observes. Cancelling it ends the evaluation at spareval's next
/// check with `query_cancelled`; the evaluation deadline and the expression byte bound cancel
/// it too, so one token serves one evaluation.
#[derive(Clone, Default)]
pub struct QueryCancellation(CancellationToken);

impl QueryCancellation {
    /// A token no one has cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels every evaluation holding this token.
    pub fn cancel(&self) {
        self.0.cancel();
    }

    /// Whether the token is cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

impl std::fmt::Debug for QueryCancellation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("QueryCancellation")
            .field(&self.is_cancelled())
            .finish()
    }
}

/// One RDF term of an answer. Terms are ordered by their kind, then by their text, so rows
/// can be compared as sets; the order has no meaning in a query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphTerm {
    /// An IRI, such as a symbol address.
    Iri(String),
    /// A blank node label, stable within one answer.
    BlankNode(String),
    /// A literal.
    Literal {
        /// The lexical form.
        value: String,
        /// The datatype IRI; `rdf:langString` for a language-tagged string.
        datatype: String,
        /// The language tag, when present.
        language: Option<String>,
        /// The base direction, when present.
        direction: Option<RdfDirection>,
    },
    /// An RDF 1.2 triple term.
    Triple(Box<Triple>),
}

impl GraphTerm {
    /// The parts that tell one term from another: its kind, its text, and a literal's
    /// datatype, language and direction.
    fn parts(&self) -> (u8, Cow<'_, str>, &str, Option<&str>, Option<bool>) {
        match self {
            Self::Iri(iri) => (0, iri.into(), "", None, None),
            Self::BlankNode(label) => (1, label.into(), "", None, None),
            Self::Literal {
                value,
                datatype,
                language,
                direction,
            } => (
                2,
                value.into(),
                datatype.as_str(),
                language.as_deref(),
                direction.map(|direction| direction == RdfDirection::Rtl),
            ),
            Self::Triple(triple) => (3, triple.to_string().into(), "", None, None),
        }
    }
}

impl Ord for GraphTerm {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.parts().cmp(&other.parts())
    }
}

impl PartialOrd for GraphTerm {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The rows of a `SELECT` answer, in evaluation order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SolutionTable {
    /// The projected variable names, without `?`.
    pub variables: Vec<String>,
    /// One entry per solution, one value per variable; `None` leaves the variable unbound.
    pub rows: Vec<Vec<Option<GraphTerm>>>,
    /// The candidates a row holds under, by row position: those its shared symbol IRIs stand
    /// for, and those every resolution observing it keeps. A row no choice changes has none.
    pub candidates: BTreeMap<usize, BTreeSet<OccurrenceCandidate>>,
}

/// The answer to one admitted query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphAnswer {
    /// The solutions of a `SELECT`.
    Solutions(SolutionTable),
    /// The truth of an `ASK`.
    Boolean(bool),
    /// The RDF graph of a `CONSTRUCT` or `DESCRIBE` answer.
    Graph(Vec<Triple>),
}

impl From<GraphAnswer> for rift_protocol::query::QueryAnswer {
    fn from(answer: GraphAnswer) -> Self {
        match answer {
            GraphAnswer::Solutions(table) => {
                let bindings = table
                    .rows
                    .into_iter()
                    .map(|row| {
                        table
                            .variables
                            .iter()
                            .zip(row)
                            .filter_map(|(name, term)| term.map(|term| (name.clone(), term.into())))
                            .collect()
                    })
                    .collect();
                Self::Bindings {
                    variables: table.variables,
                    bindings,
                }
            }
            GraphAnswer::Boolean(value) => Self::Boolean { value },
            GraphAnswer::Graph(graph) => Self::Graph {
                triples: graph.iter().map(wire_triple).collect(),
            },
        }
    }
}

impl From<GraphTerm> for RdfTerm {
    fn from(term: GraphTerm) -> Self {
        match term {
            GraphTerm::Iri(value) => Self::Iri { value },
            GraphTerm::BlankNode(value) => Self::BlankNode {
                value,
                providers: std::collections::BTreeSet::default(),
            },
            GraphTerm::Literal {
                value,
                datatype,
                language,
                direction,
            } => match language {
                Some(language) => Self::LanguageLiteral {
                    value,
                    language,
                    direction,
                },
                None => Self::Literal { value, datatype },
            },
            GraphTerm::Triple(triple) => Self::Triple {
                value: Box::new(wire_triple(&triple)),
            },
        }
    }
}

fn wire_triple(triple: &Triple) -> RdfTriple {
    RdfTriple {
        subject: wire_term(triple.subject.as_ref().into()),
        predicate: RdfTerm::Iri {
            value: triple.predicate.as_str().to_owned(),
        },
        object: wire_term(triple.object.as_ref()),
    }
}

fn wire_term(term: TermRef<'_>) -> RdfTerm {
    match term {
        TermRef::Triple(triple) => RdfTerm::Triple {
            value: Box::new(wire_triple(triple)),
        },
        TermRef::NamedNode(iri) => GraphTerm::named(iri.as_str()).into(),
        TermRef::BlankNode(node) => RdfTerm::BlankNode {
            value: node.as_str().to_owned(),
            providers: BTreeSet::new(),
        },
        TermRef::Literal(literal) => GraphTerm::Literal {
            value: literal.value().to_owned(),
            datatype: literal.datatype().as_str().to_owned(),
            language: literal.language().map(str::to_owned),
            direction: literal.direction().map(rdf_direction),
        }
        .into(),
    }
}

const fn rdf_direction(direction: BaseDirection) -> RdfDirection {
    match direction {
        BaseDirection::Ltr => RdfDirection::Ltr,
        BaseDirection::Rtl => RdfDirection::Rtl,
    }
}

impl GraphDataset {
    /// Evaluates `query` within this dataset's bounds, once per candidate resolution.
    ///
    /// A `SELECT` of positive patterns answers the rows any resolution observes. Every other
    /// form answers only what every resolution agrees on: `selection` reports resolutions that
    /// answer differently, `result_bound` more resolutions than one read evaluates. Candidates
    /// that no fact the query can read tells apart make no resolution of their own.
    ///
    /// Past that bound, row plans combine the candidates of each match. Graph
    /// answers must also agree on the facts of each described subject.
    ///
    /// Evaluation runs on the query thread while the calling thread holds the deadline: at the
    /// evaluation timeout it cancels `cancellation`, which spareval checks at every dataset read
    /// and inside its join loops, and every solution is checked against the deadline as well.
    /// The string functions that can outgrow their arguments refuse a value past the expression
    /// byte bound before computing it. The call blocks; an async caller runs it on its bounded
    /// blocking pool.
    ///
    /// # Errors
    ///
    /// - `query_answer_limit` when one computed string needs more expression bytes than
    ///   allowed.
    /// - `query_combination_limit` when one match needs more combinations of candidates than
    ///   that bound; it names their IRIs.
    /// - `query_deadline_exceeded` when evaluation outlasts the evaluation timeout.
    /// - `query_cancelled` when `cancellation` was cancelled by its holder.
    /// - `query_evaluation_failed` for every other evaluation failure, such as an unknown
    ///   function, and when the query thread cannot start.
    pub fn evaluate(
        &self,
        query: &GraphQuery,
        cancellation: &QueryCancellation,
    ) -> Result<Result<GraphAnswer, SymbolUnavailableReason>, RiftError> {
        // `GRAPH` answers nothing when the local graph is empty. A fact that holds for every
        // candidate proves that it is not. Without one, any fact can decide it.
        let settled = || {
            let mut facts = self
                .triples()
                .quads_for_graph_name(oxrdf::GraphNameRef::DefaultGraph);
            facts.next().is_some()
        };
        let decided = !query.names_local_graph() || settled();
        let predicates = query.admission().predicates.as_ref().filter(|_| decided);
        let most = self.limits().resolutions_max();
        let limits = self.limits();
        let expired = AtomicBool::new(false);
        let budget = ExpressionBudget::new(limits, cancellation.0.clone());
        let watch = limits.evaluation_deadline().map(|(end, _)| Watch {
            timeout: end.saturating_duration_since(Instant::now()),
            token: &cancellation.0,
            expired: &expired,
        });
        let checkpoint = Checkpoint {
            budget: &budget,
            deadline: limits.evaluation_deadline().map(|(end, _)| end),
            expired: &expired,
        };
        let evaluator = QueryEvaluator::new().with_cancellation_token(cancellation.0.clone());
        let evaluator = budget.bound(evaluator, query.separators());
        let named_local = query.names_local_graph();
        let outcome = query_thread::run(watch, || {
            let evaluated = query.for_evaluation()?;
            match Resolutions::settled(
                self.choices(),
                most,
                &evaluated,
                &cancellation.0,
                || checkpoint.observe(),
                |query, graphs| {
                    self.evaluate_here(&evaluator, query, graphs, &checkpoint, named_local)
                },
            ) {
                Ok(Some(answer)) => return Ok(Ok(Ok(answer))),
                Err(error) => return Ok(Err(error)),
                Ok(None) => {}
            }
            let read = |graph: &oxrdf::NamedNode| {
                if !decided {
                    return Ok(true);
                }
                for fact in self.triples().quads_for_graph_name(graph) {
                    checkpoint.observe()?;
                    if predicates.is_none_or(|read| read.contains(&fact.predicate))
                        && (!query.is_exact() || query.reads_candidate(&fact))
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            let shared = match SharedCandidates::scan(self.choices(), read, || checkpoint.observe())
            {
                Ok(shared) => shared,
                Err(error) => return Ok(Err(error)),
            };
            let resolutions = Resolutions::of(&shared, most, &cancellation.0);
            if let Err(error) = checkpoint.observe() {
                return Ok(Err(error));
            }
            let query = evaluated;
            Ok::<_, RiftError>(match resolutions {
                Ok(resolutions) => resolutions.answer(&query, |query, graphs| {
                    self.evaluate_here(&evaluator, query, graphs, &checkpoint, named_local)
                }),
                Err(reason) => {
                    let token = &cancellation.0;
                    row_choices::exact_answer(self, &query, &shared, &evaluator, token, &checkpoint)
                        .and_then(|answer| match answer {
                            Some(answer) => Ok(Ok(answer)),
                            None if query.is_exact() => Ok(Err(reason)),
                            None => row_choices::answer(
                                self,
                                &query,
                                &shared,
                                &evaluator,
                                token,
                                &checkpoint,
                            )
                            .map(|table| table.map(GraphAnswer::Solutions).ok_or(reason)),
                        })
                }
            })
        })??;
        match outcome {
            Ok(answer) => Ok(answer),
            Err(Failure::Selection) => Ok(Err(SymbolUnavailableReason::Selection)),
            Err(Failure::Evaluation(error)) => {
                Err(evaluation_failure(error, &budget, &expired, limits))
            }
            Err(Failure::Choices(addresses)) => errors::search::query_combination_limit()
                .addresses(addresses.join(", "))
                .limit(most)
                .fail(),
        }
    }

    /// Evaluates `query` over the default graph `graphs` merge, on the calling thread, leaving
    /// cancellation causes to the caller. A query that names its own dataset keeps it.
    fn evaluate_here(
        &self,
        evaluator: &QueryEvaluator,
        query: &Query,
        graphs: &[GraphName],
        checkpoint: &Checkpoint<'_>,
        named_local: bool,
    ) -> Result<GraphAnswer, Failure> {
        let mut local;
        let dataset = if named_local {
            local = self.triples().clone();
            let graph = oxrdf::NamedNode::new_unchecked(super::LOCAL_GRAPH);
            for selected in graphs {
                for quad in self.triples().quads_for_graph_name(selected) {
                    local.insert(oxrdf::TripleRef::from(quad.as_ref()).in_graph(&graph));
                }
            }
            &local
        } else {
            self.triples()
        };
        let mut prepared = evaluator.prepare(query);
        if query.dataset().is_none() {
            prepared.dataset_mut().set_default_graph(graphs.to_vec());
        }
        let results = prepared
            .execute(self.graphs(dataset))
            .map_err(Failure::Evaluation)?;
        let answer = match results {
            QueryResults::Boolean(value) => GraphAnswer::Boolean(value),
            QueryResults::Solutions(solutions) => {
                GraphAnswer::Solutions(collect_solutions(solutions, checkpoint)?)
            }
            QueryResults::Graph(triples) => {
                GraphAnswer::Graph(collect_triples(triples, checkpoint)?)
            }
        };
        checkpoint.observe()?;
        Ok(answer)
    }
}

/// Why an evaluation stopped before answering.
enum Failure {
    /// Candidate resolutions disagree about the graph to return.
    Selection,
    /// spareval failed, cancellation included; the cause is decided after the thread joins.
    Evaluation(QueryEvaluationError),
    /// One match needs more choices than one read evaluates between the candidates of these IRIs.
    Choices(Vec<String>),
}

/// The checks one evaluation makes between solutions.
struct Checkpoint<'a> {
    budget: &'a ExpressionBudget,
    deadline: Option<Instant>,
    expired: &'a AtomicBool,
}

impl Checkpoint<'_> {
    fn scratch(&self, bytes: usize) -> Result<(), Failure> {
        if !self.budget.scratch(bytes) {
            return Err(Failure::Evaluation(QueryEvaluationError::Cancelled));
        }
        self.observe()
    }

    fn retain(&self, bytes: usize) -> Result<(), Failure> {
        if !self.budget.retain(bytes) {
            return Err(Failure::Evaluation(QueryEvaluationError::Cancelled));
        }
        self.observe()
    }

    /// Fails as cancelled once the deadline passed or a string crossed its bound.
    fn observe(&self) -> Result<(), Failure> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            self.expired.store(true, Ordering::Relaxed);
        }
        if self.expired.load(Ordering::Relaxed) || self.budget.cancelled() {
            return Err(Failure::Evaluation(QueryEvaluationError::Cancelled));
        }
        Ok(())
    }
}

/// Collects every solution, observing cancellation and the deadline between rows.
fn collect_solutions(
    solutions: QuerySolutionIter<'_>,
    checkpoint: &Checkpoint<'_>,
) -> Result<SolutionTable, Failure> {
    let variables = solutions
        .variables()
        .iter()
        .map(|variable| variable.as_str().to_owned())
        .collect();
    let mut rows = Vec::new();
    for solution in solutions {
        checkpoint.observe()?;
        let solution = solution.map_err(Failure::Evaluation)?;
        rows.push(
            solution
                .values()
                .iter()
                .map(|value| value.as_ref().map(GraphTerm::from))
                .collect(),
        );
    }
    Ok(SolutionTable {
        variables,
        rows,
        candidates: BTreeMap::new(),
    })
}

/// Collects every RDF triple without changing its blank node labels.
fn collect_triples(
    triples: QueryTripleIter<'_>,
    checkpoint: &Checkpoint<'_>,
) -> Result<Vec<Triple>, Failure> {
    let mut graph = Vec::new();
    for triple in triples {
        checkpoint.observe()?;
        graph.push(triple.map_err(Failure::Evaluation)?);
    }
    Ok(graph)
}

/// The registered refusal one spareval failure maps to.
fn evaluation_failure(
    error: QueryEvaluationError,
    budget: &ExpressionBudget,
    expired: &AtomicBool,
    limits: &GraphLimits,
) -> RiftError {
    match error {
        QueryEvaluationError::Cancelled if let Some((bound, limit)) = budget.crossing() => {
            errors::search::query_answer_limit()
                .bound(bound)
                .limit(limit)
                .error()
        }
        QueryEvaluationError::Cancelled
            if expired.load(Ordering::Relaxed)
                && let Some((_, budget)) = limits.evaluation_deadline() =>
        {
            let timeout_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
            errors::search::query_deadline_exceeded()
                .timeout_ms(timeout_ms)
                .error()
        }
        QueryEvaluationError::Cancelled => errors::search::query_cancelled().error(),
        error => errors::search::query_evaluation_failed()
            .detail(error.to_string())
            .source(error)
            .error(),
    }
}

impl GraphTerm {
    /// The term an answer prints for the graph node `iri`. The node of a commit or a served
    /// working tree prints as its id, a plain string; every other node prints as its IRI.
    fn named(iri: &str) -> Self {
        match super::dataset::revision_spelling(iri) {
            Some(spelling) => Self::Literal {
                value: spelling.to_owned(),
                datatype: oxrdf::vocab::xsd::STRING.as_str().to_owned(),
                language: None,
                direction: None,
            },
            None => Self::Iri(iri.to_owned()),
        }
    }
}

impl From<&Term> for GraphTerm {
    fn from(term: &Term) -> Self {
        match term {
            Term::NamedNode(iri) => Self::named(iri.as_str()),
            Term::BlankNode(syntax_element) => Self::BlankNode(syntax_element.as_str().to_owned()),
            Term::Literal(literal) => Self::Literal {
                value: literal.value().to_owned(),
                datatype: literal.datatype().as_str().to_owned(),
                language: literal.language().map(str::to_owned),
                direction: literal.direction().map(rdf_direction),
            },
            Term::Triple(triple) => Self::Triple(triple.clone()),
        }
    }
}

/// Counts the text an RDF term carries, including a literal's datatype and language.
pub(super) fn term_bytes(mut term: TermRef<'_>) -> usize {
    let mut bytes = 0_usize;
    loop {
        let terminal = match term {
            TermRef::NamedNode(iri) => iri.as_str().len(),
            TermRef::BlankNode(node) => node.as_str().len(),
            TermRef::Literal(literal) => literal
                .value()
                .len()
                .saturating_add(literal.datatype().as_str().len())
                .saturating_add(literal.language().map_or(0, str::len))
                .saturating_add(usize::from(literal.direction().is_some()) * 3),
            TermRef::Triple(triple) => {
                bytes = bytes
                    .saturating_add(term_bytes(triple.subject.as_ref().into()))
                    .saturating_add(triple.predicate.as_str().len());
                term = triple.object.as_ref();
                continue;
            }
        };
        return bytes.saturating_add(terminal);
    }
}
