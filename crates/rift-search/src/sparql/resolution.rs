//! Viable candidate resolutions of one dataset, and the answers that hold across them.
//!
//! A symbol IRI can stand for several candidates. A fact that holds for one of them is
//! written under that candidate, in a graph of its own. A resolution keeps one candidate per
//! shared IRI and evaluates over the graphs that hold under it, so inside one resolution an
//! IRI names one candidate: joins, paths, projection, `DISTINCT` and forwarded variables
//! agree on it through the evaluator's own term equality.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use oxrdf::dataset::CanonicalizationAlgorithm;
use oxrdf::{Graph, GraphName, NamedNode, Triple};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::SymbolFqdn;
use rift_protocol::symbol_read::SymbolUnavailableReason;
use spargebra::Query;

use super::evaluation::{GraphAnswer, GraphTerm, SolutionTable};
use super::query::GraphQuery;

/// The most resolutions one read evaluates. A dataset with more is refused whole, so no
/// answer comes from a subset of them.
pub(super) const RESOLUTIONS_MAX: usize = 64;

type Row = Vec<Option<GraphTerm>>;
/// The candidate kept per shared IRI; `None` where the resolver facts admit none.
type Picks<'a> = BTreeMap<&'a SymbolFqdn, Option<&'a OccurrenceCandidate>>;

/// Every viable resolution of one dataset, and the graphs each evaluates over.
pub(super) struct Resolutions<'a> {
    viable: Vec<(Picks<'a>, Vec<GraphName>)>,
    every: Vec<GraphName>,
}

impl<'a> Resolutions<'a> {
    /// Enumerates one resolution per value of each resolver fact that tells candidates of a
    /// shared IRI apart, times the candidates those facts still leave at one IRI.
    ///
    /// # Errors
    /// Returns `result_bound` past [`RESOLUTIONS_MAX`].
    pub(super) fn of(
        choices: &'a BTreeMap<BTreeSet<OccurrenceCandidate>, NamedNode>,
    ) -> Result<Self, SymbolUnavailableReason> {
        let mut shared = BTreeMap::<&SymbolFqdn, BTreeSet<&OccurrenceCandidate>>::new();
        for candidate in choices.keys().flatten() {
            shared
                .entry(&candidate.owner)
                .or_default()
                .insert(candidate);
        }
        shared.retain(|_, candidates| candidates.len() > 1);
        let mut facts = BTreeMap::<&str, Vec<&str>>::new();
        for (name, value) in shared
            .values()
            .flatten()
            .flat_map(|candidate| candidate.binding.facts())
        {
            let values = facts.entry(name).or_default();
            if !values.contains(&value.as_str()) {
                values.push(value);
            }
        }
        let mut worlds = vec![BTreeMap::new()];
        for (name, values) in facts {
            worlds = extended(&worlds, name, &values)?;
        }
        let mut viable = BTreeMap::<Vec<&NamedNode>, Picks<'a>>::new();
        for world in &worlds {
            let mut picks = vec![Picks::new()];
            for (symbol, candidates) in &shared {
                let admitted = candidates
                    .iter()
                    .filter(|candidate| {
                        let mut facts = candidate.binding.facts().iter();
                        facts.all(|(name, value)| world.get(name.as_str()) == Some(&value.as_str()))
                    })
                    .map(|candidate| Some(*candidate))
                    .collect::<Vec<_>>();
                let admitted = if admitted.is_empty() {
                    vec![None]
                } else {
                    admitted
                };
                picks = extended(&picks, *symbol, &admitted)?;
            }
            for picks in picks {
                let held = choices.iter().filter(|(set, _)| holds(set, &picks));
                viable.insert(held.map(|(_, graph)| graph).collect(), picks);
                if viable.len() > RESOLUTIONS_MAX {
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
            every: graphs(&mut choices.values()),
            viable: viable
                .into_iter()
                .map(|(held, picks)| (picks, graphs(&mut held.into_iter())))
                .collect(),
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
            .map(|(_, graphs)| run(query.query(), graphs));
        if self.viable.len() == 1 || query.is_exact() {
            let Some(first) = answers.next().transpose()? else {
                return Ok(Err(SymbolUnavailableReason::Selection));
            };
            for next in answers {
                if !agree(&first, &next?) {
                    return Ok(Err(SymbolUnavailableReason::Selection));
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
        let mut observed = HashMap::<Row, (usize, BTreeSet<usize>)>::new();
        let mut rows = Vec::new();
        let mut variables = Vec::new();
        let worlds = std::iter::once(&self.every).chain(self.viable.iter().map(|(_, held)| held));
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
    /// every resolution in `by` keeps when another resolution lacks the row.
    fn candidates(&self, row: &Row, by: &BTreeSet<usize>) -> BTreeSet<OccurrenceCandidate> {
        let kept = |resolution: &usize| {
            let (picks, _) = &self.viable[*resolution];
            picks
                .iter()
                .filter_map(|(symbol, pick)| Some((*symbol, (*pick)?)))
        };
        let named = |symbol: &SymbolFqdn| {
            row.iter()
                .any(|term| matches!(term, Some(GraphTerm::Iri(iri)) if iri == symbol.as_str()))
        };
        let mut found = by
            .iter()
            .flat_map(kept)
            .filter(|(symbol, _)| named(symbol))
            .map(|(_, candidate)| candidate)
            .collect::<BTreeSet<_>>();
        if by.len() < self.viable.len() {
            let mut always = by.iter().map(|resolution| {
                kept(resolution)
                    .map(|(_, candidate)| candidate)
                    .collect::<BTreeSet<_>>()
            });
            let first = always.next().unwrap_or_default();
            found.extend(always.fold(first, |held, next| &held & &next));
        }
        found.into_iter().cloned().collect()
    }
}

/// Every map in `partial`, once per value of `key`.
fn extended<K: Copy + Ord, V: Copy>(
    partial: &[BTreeMap<K, V>],
    key: K,
    values: &[V],
) -> Result<Vec<BTreeMap<K, V>>, SymbolUnavailableReason> {
    if partial.len().saturating_mul(values.len()) > RESOLUTIONS_MAX {
        return Err(SymbolUnavailableReason::ResultBound);
    }
    Ok(partial
        .iter()
        .flat_map(|held| {
            values.iter().map(move |value| {
                let mut next = held.clone();
                next.insert(key, *value);
                next
            })
        })
        .collect())
}

/// Whether every fact written under `set` stands under `picks`.
fn holds(set: &BTreeSet<OccurrenceCandidate>, picks: &Picks<'_>) -> bool {
    set.iter().all(|candidate| {
        picks
            .get(&candidate.owner)
            .is_none_or(|pick| *pick == Some(candidate))
    })
}

fn tally(rows: &[Row]) -> HashMap<&Row, usize> {
    let mut counts = HashMap::new();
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
            left.variables == right.variables && tally(&left.rows) == tally(&right.rows)
        }
        (GraphAnswer::Graph(left), GraphAnswer::Graph(right)) => {
            canonical(left) == canonical(right)
        }
        _ => left == right,
    }
}

#[cfg(test)]
mod tests;
