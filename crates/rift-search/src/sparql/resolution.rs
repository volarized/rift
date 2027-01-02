//! Viable candidate resolutions of one dataset, and the answers that hold across them.
//!
//! A symbol IRI can stand for several candidates. A fact that holds for one of them is
//! written under that candidate, in a graph of its own. A resolution keeps one candidate per
//! shared IRI and evaluates over the graphs that hold under it, so inside one resolution an
//! IRI names one candidate: joins, paths, projection, `DISTINCT` and forwarded variables
//! agree on it through the evaluator's own term equality.

use std::collections::{BTreeMap, BTreeSet};

use super::dataset::candidate_iri;
use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::{Graph, GraphName, NamedNode, Triple};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::symbol_read::SymbolUnavailableReason;
use spargebra::Query;

use super::evaluation::{GraphAnswer, GraphTerm, SolutionTable};
use super::query::GraphQuery;

type Row = Vec<Option<GraphTerm>>;
/// Candidates with the same readable graphs. Empty when the resolver admits none.
type Picks<'a> = BTreeMap<String, Vec<&'a OccurrenceCandidate>>;
/// One value per resolver fact.
type World<'a> = BTreeMap<&'a str, &'a str>;

/// The candidates of every IRI that stands for more than one, and the graphs a query reads.
pub(super) struct SharedCandidates<'a> {
    /// The read graphs, with the candidates each holds under.
    pub(super) read: Vec<(&'a BTreeSet<OccurrenceCandidate>, &'a NamedNode)>,
    /// The candidates of each shared IRI that a fact the query reads tells apart.
    pub(super) told_apart: BTreeMap<String, BTreeSet<&'a OccurrenceCandidate>>,
    /// The candidates of each shared IRI that no fact the query reads tells apart.
    pub(super) alike: BTreeMap<String, BTreeSet<&'a OccurrenceCandidate>>,
}

/// Every viable resolution of one dataset, and the graphs each evaluates over.
pub(super) struct Resolutions<'a> {
    viable: Vec<Resolution<'a>>,
    every: Vec<GraphName>,
    /// The candidates of each shared IRI that no fact the query reads tells apart.
    alike: BTreeMap<String, BTreeSet<&'a OccurrenceCandidate>>,
}

/// The graphs that hold together, and every choice of candidates they hold under.
struct Resolution<'a> {
    kept: Vec<(World<'a>, Picks<'a>)>,
    graphs: Vec<GraphName>,
}

impl<'a> Resolutions<'a> {
    /// Try facts shared by every resolution before enumerating choices. The evaluator
    /// applies the offset itself. Only a positive witness or a full unordered slice
    /// can stand without reading the remaining graphs.
    pub(super) fn settled<E>(
        choices: &'a BTreeMap<BTreeSet<OccurrenceCandidate>, NamedNode>,
        most: usize,
        query: &GraphQuery,
        token: &spareval::CancellationToken,
        observe: impl Fn() -> Result<(), E>,
        run: impl Fn(&Query, &[GraphName]) -> Result<GraphAnswer, E>,
    ) -> Result<Option<GraphAnswer>, E> {
        if !choices.is_empty() && query.admits_witness() {
            if let answer @ GraphAnswer::Boolean(true) =
                run(query.query(), &[GraphName::DefaultGraph])?
            {
                return Ok(Some(answer));
            }
        } else if !choices.is_empty()
            && query.symbol_scan().is_some()
            && query.symbol_selection().is_some()
            // Keep the candidate annotations of shared IRIs even on a settled row.
            && let Ok(settled) = Self::of(&SharedCandidates::scan(choices, |_| Ok(false), observe)?, most, token)
            && let Ok(GraphAnswer::Solutions(table)) = settled.answer(query, &run)?
            && query.unsliced().2.is_some_and(|limit| u64::try_from(table.rows.len()).ok() == Some(limit))
        {
            return Ok(Some(GraphAnswer::Solutions(table)));
        }
        Ok(None)
    }
}

impl<'a> SharedCandidates<'a> {
    /// Only the graphs `read` accepts hold a fact the query can read, so the other ones, and
    /// the IRIs that only they mention, tell no candidates apart.
    #[cfg(test)]
    pub(super) fn of(
        choices: &'a BTreeMap<BTreeSet<OccurrenceCandidate>, NamedNode>,
        read: impl Fn(&NamedNode) -> bool,
    ) -> Self {
        Self::scan(
            choices,
            |graph| Ok::<_, std::convert::Infallible>(read(graph)),
            || Ok(()),
        )
        .expect("infallible scan")
    }

    pub(super) fn scan<E>(
        choices: &'a BTreeMap<BTreeSet<OccurrenceCandidate>, NamedNode>,
        mut reads: impl FnMut(&NamedNode) -> Result<bool, E>,
        observe: impl Fn() -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut read = Vec::new();
        let mut told_apart = BTreeSet::new();
        for (set, graph) in choices {
            observe()?;
            if reads(graph)? {
                read.push((set, graph));
                told_apart.extend(set.iter().map(candidate_iri));
            }
        }
        let mut shared = BTreeMap::<String, BTreeSet<&OccurrenceCandidate>>::new();
        for candidate in choices.keys().flatten() {
            observe()?;
            shared
                .entry(candidate_iri(candidate))
                .or_default()
                .insert(candidate);
        }
        shared.retain(|_, candidates| candidates.len() > 1);
        let (told_apart, alike) = shared
            .into_iter()
            .partition::<BTreeMap<_, _>, _>(|(symbol, _)| told_apart.contains(symbol));
        Ok(Self {
            read,
            told_apart,
            alike,
        })
    }
}

impl<'a> Resolutions<'a> {
    /// Enumerates one resolution per value of each resolver fact that tells candidates of a
    /// shared IRI apart, times the candidates those facts still leave at one IRI.
    ///
    /// # Errors
    /// Returns `result_bound` past `resolutions_max`.
    pub(super) fn of(
        shared: &SharedCandidates<'a>,
        resolutions_max: usize,
        token: &spareval::CancellationToken,
    ) -> Result<Self, SymbolUnavailableReason> {
        let SharedCandidates {
            read,
            told_apart: shared,
            alike,
        } = shared;
        let mut facts = BTreeMap::<&str, Vec<&str>>::new();
        for (name, value) in shared
            .values()
            .flatten()
            .flat_map(|candidate| candidate.binding.facts())
        {
            if token.is_cancelled() {
                return Err(SymbolUnavailableReason::ResultBound);
            }
            let values = facts.entry(name).or_default();
            if !values.contains(&value.as_str()) {
                values.push(value);
            }
        }
        let visible = read
            .iter()
            .flat_map(|(set, _)| set.iter())
            .collect::<BTreeSet<_>>();
        let mut worlds = vec![World::new()];
        for (name, values) in facts {
            worlds = extended(&worlds, &name, &values, resolutions_max)?;
        }
        let mut viable = BTreeMap::<Vec<&NamedNode>, Vec<(World<'a>, Picks<'a>)>>::new();
        // Different resolver worlds can leave exactly the same readable graphs.
        // Bound each expansion and the union of graph sets, retaining all witnesses.
        for world in &worlds {
            let mut picks = vec![Picks::new()];
            for (symbol, candidates) in shared {
                if token.is_cancelled() {
                    return Err(SymbolUnavailableReason::ResultBound);
                }
                let mut admitted = Vec::new();
                let mut silent = Vec::new();
                for &candidate in candidates {
                    if token.is_cancelled() {
                        return Err(SymbolUnavailableReason::ResultBound);
                    }
                    if !candidate
                        .binding
                        .facts()
                        .iter()
                        .all(|(name, value)| world.get(name.as_str()) == Some(&value.as_str()))
                    {
                        continue;
                    }
                    if visible.contains(candidate) {
                        admitted.push(vec![candidate]);
                    } else {
                        silent.push(candidate);
                    }
                }
                if admitted.is_empty() || !silent.is_empty() {
                    admitted.push(silent);
                }
                picks = extended(&picks, symbol, &admitted, resolutions_max)?;
            }
            for picks in picks {
                if token.is_cancelled() {
                    return Err(SymbolUnavailableReason::ResultBound);
                }
                let held = read.iter().filter(|(set, _)| holds(set, &picks));
                viable
                    .entry(held.map(|(_, graph)| *graph).collect())
                    .or_default()
                    .push((world.clone(), picks));
                if viable.len() > resolutions_max {
                    return Err(SymbolUnavailableReason::ResultBound);
                }
            }
        }
        let graphs = |nodes: &mut dyn Iterator<Item = &NamedNode>| {
            std::iter::once(GraphName::DefaultGraph)
                .chain(nodes.map(|graph| graph.clone().into()))
                .collect::<Vec<_>>()
        };
        Ok(Self {
            every: graphs(&mut read.iter().map(|(_, graph)| *graph)),
            viable: viable
                .into_iter()
                .map(|(held, kept)| Resolution {
                    kept,
                    graphs: graphs(&mut held.into_iter()),
                })
                .collect(),
            alike: alike.clone(),
        })
    }

    /// Answers `query` by `run`, which evaluates one query over one default graph.
    ///
    /// A `SELECT` of positive patterns answers every row some resolution observes, in the
    /// query's order, each with the candidates it holds under. Every other form must answer
    /// the same in every resolution, graphs compared up to blank node renaming.
    ///
    /// # Errors
    /// Returns `run`'s failure; resolutions that answer differently are `selection`.
    pub(super) fn answer<E>(
        &self,
        query: &GraphQuery,
        run: impl Fn(&Query, &[GraphName]) -> Result<GraphAnswer, E>,
    ) -> Result<Result<GraphAnswer, SymbolUnavailableReason>, E> {
        let mut answers = self
            .viable
            .iter()
            .map(|resolution| run(query.query(), &resolution.graphs));
        if self.viable.len() == 1 || query.is_exact() {
            let Some(mut first) = answers.next().transpose()? else {
                return Ok(Err(SymbolUnavailableReason::Selection));
            };
            for next in answers {
                let next = next?;
                let same = if query.is_ordered() && matches!(first, GraphAnswer::Solutions(_)) {
                    first == next
                } else {
                    agree(&first, &next)
                };
                if !same {
                    return Ok(Err(SymbolUnavailableReason::Selection));
                }
            }
            if let GraphAnswer::Solutions(table) = &mut first
                && !query.is_exact()
                && !self.alike.is_empty()
            {
                let only = BTreeSet::from([0]);
                for (position, row) in table.rows.iter().enumerate() {
                    let candidates = self.candidates(row, &only);
                    if !candidates.is_empty() {
                        table.candidates.insert(position, candidates);
                    }
                }
            }
            return Ok(Ok(first));
        }
        drop(answers);
        self.observed(query, run)
    }

    /// Every row some resolution observes, as often as the resolution observing it most, in
    /// the order the query gives the rows of every graph together, within its outer slice.
    fn observed<E>(
        &self,
        query: &GraphQuery,
        run: impl Fn(&Query, &[GraphName]) -> Result<GraphAnswer, E>,
    ) -> Result<Result<GraphAnswer, SymbolUnavailableReason>, E> {
        let (unsliced, offset, limit) = query.unsliced();
        let mut observed = BTreeMap::<Row, (usize, BTreeSet<usize>)>::new();
        let mut rows = Vec::new();
        let mut variables = Vec::new();
        let held = self.viable.iter().map(|resolution| &resolution.graphs);
        let worlds = std::iter::once(&self.every).chain(held);
        for (position, graphs) in worlds.enumerate() {
            let GraphAnswer::Solutions(table) = run(&unsliced, graphs)? else {
                return Ok(Err(SymbolUnavailableReason::Selection));
            };
            if let Some(resolution) = position.checked_sub(1) {
                for (row, count) in tally(&table.rows) {
                    let (most, by) = observed.entry(row.clone()).or_default();
                    *most = (*most).max(count);
                    by.insert(resolution);
                }
            }
            // The union of every graph orders the rows; a row it lacks keeps its own place.
            rows.push(table.rows);
            variables = table.variables;
        }
        let mut table = SolutionTable {
            variables,
            rows: Vec::new(),
            candidates: BTreeMap::new(),
        };
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        let limit = limit.map_or(usize::MAX, |limit| {
            usize::try_from(limit).unwrap_or(usize::MAX)
        });
        let mut skipped = 0_usize;
        for row in rows.into_iter().flatten() {
            let Some((left, by)) = observed.get_mut(&row).filter(|(left, _)| *left > 0) else {
                continue;
            };
            *left -= 1;
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if table.rows.len() == limit {
                break;
            }
            let candidates = self.candidates(&row, by);
            if !candidates.is_empty() {
                table.candidates.insert(table.rows.len(), candidates);
            }
            table.rows.push(row);
        }
        Ok(Ok(GraphAnswer::Solutions(table)))
    }

    /// The candidates `row` holds under: those kept at the shared IRIs it names, and those
    /// every resolution in `by` keeps when another resolution lacks the row. At an IRI whose
    /// candidates the query can't tell apart, those are all that agree with the resolver facts.
    fn candidates(&self, row: &Row, by: &BTreeSet<usize>) -> BTreeSet<OccurrenceCandidate> {
        let choices = || {
            by.iter()
                .flat_map(|resolution| &self.viable[*resolution].kept)
        };
        let named = || {
            row.iter().filter_map(|term| match term {
                Some(GraphTerm::Iri(iri)) => Some(iri),
                _ => None,
            })
        };
        let mut found = choices()
            .flat_map(|(_, picks)| named().filter_map(|iri| picks.get(iri)).flatten().copied())
            .collect::<BTreeSet<_>>();
        let alike = named().filter_map(|iri| self.alike.get(iri));
        found.extend(alike.flatten().filter(|candidate| {
            choices().any(|(world, _)| {
                let mut facts = candidate.binding.facts().iter();
                facts.all(|(name, value)| world.get(name.as_str()).is_none_or(|kept| kept == value))
            })
        }));
        if by.len() < self.viable.len() {
            let mut always = choices().map(|(_, picks)| {
                picks
                    .values()
                    .filter(|group| group.len() == 1)
                    .flatten()
                    .copied()
                    .collect::<BTreeSet<_>>()
            });
            let first = always.next().unwrap_or_default();
            found.extend(always.fold(first, |held, next| &held & &next));
        }
        found.into_iter().cloned().collect()
    }
}

/// Every map in `partial`, once per value of `key`.
fn extended<K: Clone + Ord, V: Clone>(
    partial: &[BTreeMap<K, V>],
    key: &K,
    values: &[V],
    most: usize,
) -> Result<Vec<BTreeMap<K, V>>, SymbolUnavailableReason> {
    if partial.len().saturating_mul(values.len()) > most {
        return Err(SymbolUnavailableReason::ResultBound);
    }
    Ok(partial
        .iter()
        .flat_map(|held| {
            values.iter().map(move |value| {
                let mut next = held.clone();
                next.insert(key.clone(), value.clone());
                next
            })
        })
        .collect())
}

/// Whether every fact written under `set` stands under `picks`.
fn holds(set: &BTreeSet<OccurrenceCandidate>, picks: &Picks<'_>) -> bool {
    set.iter().all(|candidate| {
        picks
            .get(&candidate_iri(candidate))
            .is_none_or(|pick| pick.contains(&candidate))
    })
}

fn tally(rows: &[Row]) -> BTreeMap<&Row, usize> {
    let mut counts = BTreeMap::new();
    for row in rows {
        *counts.entry(row).or_default() += 1;
    }
    counts
}

/// Whether two resolutions answer the same: equal booleans, equal bags of rows, or graphs
/// equal up to blank node renaming.
fn agree(left: &GraphAnswer, right: &GraphAnswer) -> bool {
    let canonical = |triples: &[Triple]| {
        let mut graph = triples.iter().cloned().collect::<Graph>();
        graph.canonicalize(CanonicalizationAlgorithm::Unstable);
        graph
    };
    match (left, right) {
        (GraphAnswer::Solutions(left), GraphAnswer::Solutions(right)) => {
            left.variables == right.variables
                && left.rows.len() == right.rows.len()
                && (left.rows == right.rows || tally(&left.rows) == tally(&right.rows))
        }
        (GraphAnswer::Graph(left), GraphAnswer::Graph(right)) => {
            canonical(left) == canonical(right)
        }
        _ => left == right,
    }
}

#[cfg(test)]
mod tests;
