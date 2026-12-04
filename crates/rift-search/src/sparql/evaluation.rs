//! Evaluation of one admitted query over one dataset, within its answer and time bounds.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use oxrdf::{BaseDirection, Term, TermRef, Triple};
use rift_error::{RiftError, errors};
use rift_protocol::query::{RdfDirection, RdfTerm, RdfTriple};
use spareval::{
    CancellationToken, QueryEvaluationError, QueryEvaluator, QueryResults, QuerySolutionIter,
    QueryTripleIter,
};

use super::dataset::GraphDataset;
use super::expression::ExpressionBudget;
use super::limits::GraphLimits;
use super::query::GraphQuery;
use super::query_thread::{self, Watch};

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

/// One RDF term of an answer.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum GraphTerm {
    /// An IRI, such as a symbol FQDN.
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

/// The rows of a `SELECT` answer, in evaluation order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SolutionTable {
    /// The projected variable names, without `?`.
    pub variables: Vec<String>,
    /// One entry per solution, one value per variable; `None` leaves the variable unbound.
    pub rows: Vec<Vec<Option<GraphTerm>>>,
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
        TermRef::NamedNode(iri) => RdfTerm::Iri {
            value: iri.as_str().to_owned(),
        },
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
    /// Evaluates `query` within this dataset's bounds.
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
    ///
    /// An answer that needs more solutions, triples, or term bytes than the bounds allow is
    /// not refused: it ends at the bound with every solution it holds, the evaluation writes
    /// the cut to the log once, and the caller pages what it holds.
    /// - `query_deadline_exceeded` when evaluation outlasts the evaluation timeout.
    /// - `query_cancelled` when `cancellation` was cancelled by its holder.
    /// - `query_evaluation_failed` for every other evaluation failure, such as an unknown
    ///   function, and when the query thread cannot start.
    pub fn evaluate(
        &self,
        query: &GraphQuery,
        cancellation: &QueryCancellation,
    ) -> Result<GraphAnswer, RiftError> {
        let limits = self.limits();
        let expired = AtomicBool::new(false);
        let budget = ExpressionBudget::new(limits, cancellation.0.clone());
        let watch = Watch {
            timeout: limits.evaluation_timeout(),
            token: &cancellation.0,
            expired: &expired,
        };
        let deadline = Deadline::after(limits);
        let outcome = query_thread::run(Some(watch), || {
            self.evaluate_here(query, cancellation, &budget, deadline, &expired)
        })?;
        match outcome {
            Ok((answer, cut)) => {
                if let Some(cut) = cut {
                    cut.record();
                }
                Ok(answer)
            }
            Err(Failure::Evaluation(error)) => {
                Err(evaluation_failure(error, &budget, &expired, limits))
            }
        }
    }

    /// Evaluates `query` on the calling thread, leaving cancellation causes to the caller.
    fn evaluate_here(
        &self,
        query: &GraphQuery,
        cancellation: &QueryCancellation,
        budget: &ExpressionBudget,
        deadline: Deadline,
        expired: &AtomicBool,
    ) -> Result<(GraphAnswer, Option<AnswerCut>), Failure> {
        let evaluator = QueryEvaluator::new().with_cancellation_token(cancellation.0.clone());
        let evaluator = budget.bound(evaluator, query.separators());
        let results = evaluator
            .prepare(query.query())
            .execute(self.triples())
            .map_err(Failure::Evaluation)?;
        let checkpoint = Checkpoint {
            budget,
            deadline,
            expired,
        };
        let (answer, cut) = match results {
            QueryResults::Boolean(value) => (GraphAnswer::Boolean(value), None),
            QueryResults::Solutions(solutions) => {
                let (table, cut) = collect_solutions(solutions, &checkpoint, self.limits())?;
                (GraphAnswer::Solutions(table), cut)
            }
            QueryResults::Graph(triples) => {
                let (graph, cut) = collect_triples(triples, &checkpoint, self.limits())?;
                (GraphAnswer::Graph(graph), cut)
            }
        };
        checkpoint.observe()?;
        Ok((answer, cut))
    }
}

/// Why an evaluation stopped before answering.
enum Failure {
    /// spareval failed, cancellation included; the cause is decided after the thread joins.
    Evaluation(QueryEvaluationError),
}

/// The checks one evaluation makes between solutions.
struct Checkpoint<'a> {
    budget: &'a ExpressionBudget,
    deadline: Deadline,
    expired: &'a AtomicBool,
}

impl Checkpoint<'_> {
    /// Fails as cancelled once the deadline passed or a string crossed its bound.
    fn observe(&self) -> Result<(), Failure> {
        if self.deadline.has_passed() {
            self.expired.store(true, Ordering::Relaxed);
        }
        if self.expired.load(Ordering::Relaxed) || self.budget.crossing().is_some() {
            return Err(Failure::Evaluation(QueryEvaluationError::Cancelled));
        }
        Ok(())
    }
}

/// Collects at most the solution and term byte bounds, observing the checkpoint per solution.
///
/// A solution past either bound ends the collection: the answer holds the solutions before
/// it, and the cut comes back beside it for the caller to record once.
fn collect_solutions(
    solutions: QuerySolutionIter<'_>,
    checkpoint: &Checkpoint<'_>,
    limits: &GraphLimits,
) -> Result<(SolutionTable, Option<AnswerCut>), Failure> {
    let variables = solutions
        .variables()
        .iter()
        .map(|variable| variable.as_str().to_owned())
        .collect();
    let mut rows = Vec::new();
    let mut answer_bytes = 0_usize;
    for solution in solutions {
        checkpoint.observe()?;
        let solution = solution.map_err(Failure::Evaluation)?;
        let row_bytes = solution
            .values()
            .iter()
            .flatten()
            .map(|term| term_bytes(term.as_ref()));
        answer_bytes = row_bytes.fold(answer_bytes, usize::saturating_add);
        if let Some(cut) = AnswerCut::crossed("solutions", rows.len(), answer_bytes, limits) {
            return Ok((SolutionTable { variables, rows }, Some(cut)));
        }
        rows.push(
            solution
                .values()
                .iter()
                .map(|value| value.as_ref().map(GraphTerm::from))
                .collect(),
        );
    }
    Ok((SolutionTable { variables, rows }, None))
}

/// Collects the library's RDF graph without changing its blank node labels, up to the
/// triple and term byte bounds, as [`collect_solutions`] does.
fn collect_triples(
    triples: QueryTripleIter<'_>,
    checkpoint: &Checkpoint<'_>,
    limits: &GraphLimits,
) -> Result<(Vec<Triple>, Option<AnswerCut>), Failure> {
    let mut graph = Vec::new();
    let mut answer_bytes = 0_usize;
    for triple in triples {
        checkpoint.observe()?;
        let triple = triple.map_err(Failure::Evaluation)?;
        answer_bytes = answer_bytes
            .saturating_add(term_bytes(triple.subject.as_ref().into()))
            .saturating_add(triple.predicate.as_str().len())
            .saturating_add(term_bytes(triple.object.as_ref()));
        if let Some(cut) = AnswerCut::crossed("triples", graph.len(), answer_bytes, limits) {
            return Ok((graph, Some(cut)));
        }
        graph.push(triple);
    }
    Ok((graph, None))
}

/// The answer bound one more solution or triple would cross, with the value it bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AnswerCut {
    bound: &'static str,
    limit: usize,
    held: usize,
}

impl AnswerCut {
    /// The bound `count` held rows plus the next one, at `answer_bytes` term bytes, cross.
    fn crossed(
        kind: &'static str,
        count: usize,
        answer_bytes: usize,
        limits: &GraphLimits,
    ) -> Option<Self> {
        let crossed = [
            (kind, count.saturating_add(1), limits.solutions_max()),
            ("answer bytes", answer_bytes, limits.answer_bytes_max()),
        ];
        crossed
            .into_iter()
            .find(|(_, required, limit)| required > limit)
            .map(|(bound, _, limit)| Self {
                bound,
                limit,
                held: count,
            })
    }

    /// Writes the one record naming the bound, its value, and the rows the answer holds.
    fn record(self) {
        rift_tracing::warn!(
            component = "search",
            operation = "search.evaluate",
            bound = self.bound,
            limit = self.limit,
            held = self.held,
            "a SPARQL answer reached its bound; the answer holds the rows before it"
        );
    }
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
        QueryEvaluationError::Cancelled if expired.load(Ordering::Relaxed) => {
            let timeout_ms =
                u64::try_from(limits.evaluation_timeout().as_millis()).unwrap_or(u64::MAX);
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

/// The instant evaluation must end by; `None` when the timeout passes the clock's range.
#[derive(Clone, Copy, Debug)]
struct Deadline(Option<Instant>);

impl Deadline {
    fn after(limits: &GraphLimits) -> Self {
        Self(Instant::now().checked_add(limits.evaluation_timeout()))
    }

    fn has_passed(self) -> bool {
        self.0.is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl From<&Term> for GraphTerm {
    fn from(term: &Term) -> Self {
        match term {
            Term::NamedNode(iri) => Self::Iri(iri.as_str().to_owned()),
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
