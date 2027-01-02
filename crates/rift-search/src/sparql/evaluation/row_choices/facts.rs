//! The facts that hold under some candidates only, and the choices of candidates each needs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::sync::OnceLock;

use oxrdf::{Dataset, GraphNameRef, NamedNode, NamedOrBlankNode, Term, Triple, Variable};
use rift_protocol::occurrence::OccurrenceCandidate;
use spareval::{
    CancellationToken, ExpressionTerm, InternalQuad, InternalTriple, QueryEvaluationError,
    QueryableDataset,
};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

use crate::sparql::dataset::{GraphDataset, candidate_iri};
use crate::sparql::query::GraphQuery;
use crate::sparql::resolution::SharedCandidates;

/// The candidate chosen at each shared IRI that something needs, both by position.
pub(super) type Choice = BTreeMap<usize, usize>;

/// One term of a matched triple: a constant, or the value of a variable, by its position.
enum Slot {
    Constant(Term),
    Value(usize),
}

/// The subject, predicate and object one pattern matched.
pub(super) struct Matched([Slot; 3]);

impl Matched {
    pub(super) fn all(patterns: &[TriplePattern], variables: &[Variable]) -> Vec<Self> {
        let value = |variable: &Variable| {
            let position = variables.iter().position(|held| held == variable);
            Slot::Value(position.unwrap_or(usize::MAX))
        };
        let term = |pattern: &TermPattern| match pattern {
            TermPattern::NamedNode(iri) => Slot::Constant(iri.clone().into()),
            TermPattern::Literal(literal) => Slot::Constant(literal.clone().into()),
            TermPattern::Variable(variable) => value(variable),
            TermPattern::Triple(_) => Slot::Value(usize::MAX),
        };
        patterns
            .iter()
            .map(|pattern| {
                let predicate = match &pattern.predicate {
                    NamedNodePattern::NamedNode(iri) => Slot::Constant(iri.clone().into()),
                    NamedNodePattern::Variable(variable) => value(variable),
                };
                Self([term(&pattern.subject), predicate, term(&pattern.object)])
            })
            .collect()
    }

    /// The triple this pattern matched in a solution with these `values`.
    fn triple<'a>(&'a self, values: impl Fn(usize) -> Option<&'a Term>) -> Option<Triple> {
        let term = |slot: &'a Slot| match slot {
            Slot::Constant(term) => Some(term),
            Slot::Value(position) => values(*position),
        };
        let [subject, predicate, object] = &self.0;
        let subject = match term(subject)? {
            Term::NamedNode(iri) => NamedOrBlankNode::from(iri.clone()),
            Term::BlankNode(node) => node.clone().into(),
            _ => return None,
        };
        let Term::NamedNode(predicate) = term(predicate)? else {
            return None;
        };
        Some(Triple::new(
            subject,
            predicate.clone(),
            term(object)?.clone(),
        ))
    }
}

/// The facts that hold under some candidates only, and the choices each of them needs.
pub(super) struct ChosenFacts {
    /// The position of each shared IRI in `candidates`.
    pub(super) places: HashMap<String, usize>,
    /// The candidates of each shared IRI that a read fact tells apart.
    pub(super) candidates: Vec<Vec<OccurrenceCandidate>>,
    /// The candidates of each shared IRI that no read fact tells apart.
    pub(super) alike: HashMap<String, Vec<OccurrenceCandidate>>,
    /// The choices that each let a triple hold; none when its candidates never stand together.
    pub(super) needs: HashMap<Triple, Vec<Choice>>,
    /// The predicates of those triples.
    pub(super) predicates: HashSet<NamedNode>,
    /// The graphs of the read facts, in the order their facts are read.
    pub(super) graphs: HashMap<NamedNode, usize>,
    /// Most choices one row may need.
    pub(super) choices_max: usize,
    /// The shared IRIs of the first match or row that needed more.
    pub(super) crossed: OnceLock<Vec<String>>,
}

impl ChosenFacts {
    /// Reads the facts of `shared`, or returns `None` when one holds a value that the evaluator
    /// hands to a function in another spelling: it could then not be found again.
    ///
    /// # Errors
    /// Returns `Cancelled` once `token` is cancelled.
    #[cfg(test)]
    pub(super) fn of(
        dataset: &GraphDataset,
        query: &GraphQuery,
        shared: &SharedCandidates<'_>,
        token: &CancellationToken,
    ) -> Result<Option<Self>, QueryEvaluationError> {
        Self::charged(dataset, query, shared, token, &|_| true)
    }

    pub(super) fn charged(
        dataset: &GraphDataset,
        query: &GraphQuery,
        shared: &SharedCandidates<'_>,
        token: &CancellationToken,
        retain: &dyn Fn(usize) -> bool,
    ) -> Result<Option<Self>, QueryEvaluationError> {
        let bytes = candidate_bytes(
            shared
                .told_apart
                .values()
                .chain(shared.alike.values().filter(|_| !query.is_exact()))
                .flatten()
                .copied(),
        );
        if !retain(bytes) {
            return Err(QueryEvaluationError::Cancelled);
        }
        let owned = |candidates: &BTreeSet<&OccurrenceCandidate>| {
            candidates.iter().map(|held| (*held).clone()).collect()
        };
        let mut facts = Self {
            places: (0..)
                .zip(shared.told_apart.keys())
                .map(|(place, symbol)| (symbol.clone(), place))
                .collect(),
            candidates: shared.told_apart.values().map(owned).collect(),
            alike: shared
                .alike
                .iter()
                .filter(|_| !query.is_exact())
                .map(|(symbol, candidates)| (symbol.clone(), owned(candidates)))
                .collect(),
            needs: HashMap::new(),
            predicates: HashSet::new(),
            graphs: HashMap::new(),
            choices_max: dataset.limits().resolutions_max(),
            crossed: OnceLock::new(),
        };
        let triples = dataset.triples();
        let read = query.admission().predicates.as_ref();
        for (position, (set, graph)) in shared.read.iter().enumerate() {
            if !retain(256 + graph.as_str().len()) {
                return Err(QueryEvaluationError::Cancelled);
            }
            facts.graphs.insert((*graph).clone(), position);
            let choice = facts.choice(set);
            for triple in triples.quads_for_graph_name(*graph).map(Triple::from) {
                if token.is_cancelled() {
                    return Err(QueryEvaluationError::Cancelled);
                }
                if read.is_some_and(|read| !read.contains(&triple.predicate))
                    || triples.contains(triple.as_ref().in_graph(GraphNameRef::DefaultGraph))
                {
                    continue;
                }
                if !is_found_again(triples, &triple) {
                    return Ok(None);
                }
                if !facts.needs.contains_key(&triple) {
                    let bytes = 512
                        + super::super::term_bytes(triple.subject.as_ref().into())
                        + triple.predicate.as_str().len()
                        + super::super::term_bytes(triple.object.as_ref());
                    if !retain(bytes) {
                        return Err(QueryEvaluationError::Cancelled);
                    }
                }
                if !facts.predicates.contains(&triple.predicate)
                    && !retain(256 + triple.predicate.as_str().len())
                {
                    return Err(QueryEvaluationError::Cancelled);
                }
                facts.predicates.insert(triple.predicate.clone());
                let needs = facts.needs.entry(triple).or_default();
                if let Some(choice) = &choice
                    && !needs.contains(choice)
                {
                    if !retain(256 + choice.len().saturating_mul(128)) {
                        return Err(QueryEvaluationError::Cancelled);
                    }
                    needs.push(choice.clone());
                }
            }
        }
        Ok(Some(facts))
    }

    /// The choice that keeps every candidate of `set`; `None` when two of them share an IRI.
    fn choice(&self, set: &BTreeSet<OccurrenceCandidate>) -> Option<Choice> {
        let mut choice = Choice::new();
        for candidate in set {
            let Some(place) = self.places.get(&candidate_iri(candidate)) else {
                continue;
            };
            let kept = self.candidates[*place]
                .iter()
                .position(|held| held == candidate)?;
            if choice.insert(*place, kept).is_some() {
                return None;
            }
        }
        Some(choice)
    }

    /// The choices that each let every triple of a match hold: none for a match that no choice
    /// allows, the empty choice for one that every choice allows. Returns `None` and keeps the
    /// IRIs in `crossed` when the match needs more than one read evaluates.
    pub(super) fn choices<'a>(
        &self,
        patterns: &'a [Matched],
        values: impl Fn(usize) -> Option<&'a Term>,
    ) -> Option<BTreeSet<Choice>> {
        let mut choices = BTreeSet::from([Choice::new()]);
        // The facts of the fewest candidates first: they leave the others the least to combine.
        let mut needed = patterns
            .iter()
            .filter_map(|pattern| self.needs.get(&pattern.triple(&values)?))
            .collect::<Vec<_>>();
        needed.sort_by_key(|needs| needs.len());
        for needs in needed {
            let mut next = BTreeSet::new();
            for (held, need) in choices
                .iter()
                .flat_map(|held| needs.iter().map(move |need| (held, need)))
            {
                if need
                    .iter()
                    .any(|(place, kept)| held.get(place).is_some_and(|held| held != kept))
                {
                    continue;
                }
                let mut both = held.clone();
                both.extend(need);
                next.insert(both);
                if next.len() > self.choices_max {
                    self.cross(next.iter().flat_map(BTreeMap::keys));
                    return None;
                }
            }
            choices = next;
        }
        Some(choices)
    }

    /// Keeps the IRIs at `places` as the ones between whose candidates the choices are too many.
    pub(super) fn cross<'a>(&self, places: impl Iterator<Item = &'a usize>) {
        let places = places.collect::<BTreeSet<_>>();
        let mut addresses = self
            .places
            .iter()
            .filter(|(_, place)| places.contains(place))
            .map(|(address, _)| address.clone())
            .collect::<Vec<_>>();
        addresses.sort_unstable();
        let _ = self.crossed.set(addresses);
    }

    /// Whether a choice keeps a candidate that resolver facts tell apart. Those tie the
    /// candidates of different IRIs to each other, which a choice for one row does not see.
    pub(super) fn has_resolver_facts(&self, choices: &BTreeSet<Choice>) -> bool {
        choices
            .iter()
            .flatten()
            .any(|(place, kept)| !self.candidates[*place][*kept].binding.is_empty())
    }
}

pub(super) fn candidate_bytes<'a>(
    candidates: impl IntoIterator<Item = &'a OccurrenceCandidate>,
) -> usize {
    candidates.into_iter().fold(0usize, |bytes, candidate| {
        let bindings = candidate
            .binding
            .facts()
            .iter()
            .fold(0usize, |sum, (key, value)| {
                sum.saturating_add(256)
                    .saturating_add(key.len())
                    .saturating_add(value.len())
            });
        bytes
            .saturating_add(512)
            .saturating_add(candidate.owner.as_str().len().saturating_mul(2))
            .saturating_add(candidate.provider.len())
            .saturating_add(candidate.member.len())
            .saturating_add(bindings)
    })
}

/// Whether the evaluator hands the object of `triple` to a function as it is written. It reads
/// a number, truth value or time by its value, so `01` arrives as `1` and would then name
/// another fact of the same subject.
fn is_found_again(facts: &Dataset, triple: &Triple) -> bool {
    let is_kept = |term: &Term| Term::from(ExpressionTerm::from(term.clone())) == *term;
    match &triple.object {
        Term::Literal(literal) if *literal.datatype() == oxrdf::vocab::xsd::STRING => true,
        Term::Literal(_) => facts
            .quads_for_subject(&triple.subject)
            .filter(|other| other.predicate == triple.predicate)
            .all(|other| is_kept(&other.object)),
        _ => true,
    }
}

/// The facts of every candidate, read as one default graph. A fact that several graphs hold is
/// read once, and the graphs follow each other as in a merge of them all.
pub(super) struct EveryCandidate<'a> {
    pub(super) facts: &'a Dataset,
    pub(super) graphs: &'a HashMap<NamedNode, usize>,
    pub(super) token: &'a CancellationToken,
}

impl<'a> QueryableDataset<'a> for EveryCandidate<'a> {
    type InternalTerm = Term;
    type Error = Infallible;

    fn internal_quads_for_pattern(
        &self,
        subject: Option<&Term>,
        predicate: Option<&Term>,
        object: Option<&Term>,
        graph_name: Option<Option<&Term>>,
    ) -> impl Iterator<Item = Result<InternalQuad<Term>, Infallible>> + use<'a> {
        let (facts, graphs, token) = (self.facts, self.graphs, self.token);
        let read = facts.internal_quads_for_pattern(subject, predicate, object, graph_name);
        let mut chosen = Vec::new();
        if matches!(graph_name, Some(None)) && !graphs.is_empty() {
            let named = facts.internal_quads_for_pattern(subject, predicate, object, None);
            for Ok(quad) in named.take_while(|_| !token.is_cancelled()) {
                if let Some(Term::NamedNode(graph)) = &quad.graph_name
                    && let Some(position) = graphs.get(graph)
                {
                    chosen.push((*position, InternalTriple::from(quad)));
                }
            }
            chosen.sort_by_key(|(position, _)| *position);
        }
        let mut seen = HashSet::new();
        let merges = !chosen.is_empty();
        let chosen = chosen.into_iter().map(|(_, triple)| {
            Ok(InternalQuad {
                subject: triple.subject,
                predicate: triple.predicate,
                object: triple.object,
                graph_name: None,
            })
        });
        read.chain(chosen).filter(move |quad| match quad {
            Ok(quad) if merges => seen.insert(InternalTriple {
                subject: quad.subject.clone(),
                predicate: quad.predicate.clone(),
                object: quad.object.clone(),
            }),
            _ => true,
        })
    }

    fn internalize_term(&self, term: Term) -> Result<Term, Infallible> {
        Ok(term)
    }

    fn externalize_term(&self, term: Term) -> Result<Term, Infallible> {
        Ok(term)
    }
}

#[cfg(test)]
mod tests;
