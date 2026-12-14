//! Ranked pages over the same candidate-bound graph as endpoint walks.

use super::{
    BTreeMap, BTreeSet, EdgeKind, FlowEvidence, FlowFilter, FlowWalkLimits, Hop, OccurrenceTarget,
    Partial, Reach, StoppedOccurrence, StoredOccurrence, SymbolAddress, SymbolUnavailableReason,
    TraversalDirection, VecDeque, Visit, VisitKey, WalkStep, sorted,
};

/// One retrieval match, retaining its exact candidate and contribution.
#[derive(Clone, Debug)]
pub struct RankedSeed {
    /// Selected visit.
    pub visit: OccurrenceTarget,
    /// Finite, nonnegative retrieval score.
    pub score: f64,
}

/// A ranked path and every original claim establishing each hop.
#[derive(Clone, Debug)]
pub struct RankedFlow {
    /// Ordered candidate visits.
    pub steps: Vec<WalkStep>,
    /// Strongest matched score plus one quarter of the second distinct match.
    pub score: f64,
    /// Original claims per hop, in step order.
    pub claims: Vec<Vec<StoredOccurrence>>,
}

/// A displayed page from the full connected claim graph.
#[derive(Clone, Debug)]
pub struct RankedFlows {
    /// Paths in descending score and then candidate order.
    pub paths: Vec<RankedFlow>,
    /// Opaque continuation over the same publication and seeds.
    pub next_cursor: Option<String>,
    /// Original claims at stopped branches.
    pub stopped: Vec<StoppedOccurrence>,
    /// Whether every visited provider answered.
    pub covered: bool,
}

/// Reads the connected call graph once per candidate and direction, then enumerates one
/// ranked page with a depth-first continuation. Enumeration retains only the current path.
///
/// # Errors
/// Refuses unreadable evidence or a cursor outside this graph.
pub struct RankedTraversal {
    graph: Reach,
    scores: BTreeMap<VisitKey, f64>,
}

impl RankedTraversal {
    /// Captures every connected candidate claim in both directions.
    ///
    /// # Errors
    /// Returns unreadable publication evidence.
    pub fn read(
        seeds: Vec<RankedSeed>,
        evidence: &mut impl FlowEvidence,
    ) -> Result<Self, SymbolUnavailableReason> {
        let (mut graph, _) =
            Reach::from_starts(seeds.iter().map(|seed| seed.visit.clone()).collect());
        let mut scores = BTreeMap::<VisitKey, f64>::new();
        for seed in seeds {
            if seed.score.is_finite() && seed.score >= 0.0 {
                scores
                    .entry(seed.visit.key())
                    .and_modify(|score| *score = score.max(seed.score))
                    .or_insert(seed.score);
            }
        }
        let mut pending = (0..graph.nodes.len()).collect::<VecDeque<_>>();
        let mut read = BTreeSet::new();
        let mut outgoing = BTreeMap::<usize, Vec<Hop>>::new();
        while let Some(node) = pending.pop_front() {
            if !read.insert(node) {
                continue;
            }
            for direction in [TraversalDirection::Out, TraversalDirection::In] {
                graph.expand(
                    node,
                    evidence,
                    &FlowFilter {
                        direction,
                        kinds: BTreeSet::from([EdgeKind::Calls]),
                    },
                )?;
                for hop in std::mem::take(&mut graph.nodes[node].hops) {
                    pending.push_back(hop.to);
                    let (from, hop) = if direction == TraversalDirection::Out {
                        (node, hop)
                    } else {
                        (hop.to, Hop { to: node, ..hop })
                    };
                    outgoing.entry(from).or_default().push(hop);
                }
            }
        }
        for (node, hops) in outgoing {
            let mut hops = sorted(hops);
            hops.sort_by_key(|hop| (graph.nodes[hop.to].visit.key(), hop.kind.clone()));
            graph.nodes[node].hops = hops;
        }
        Ok(Self { graph, scores })
    }

    /// Every reached address whose engine claims can contribute to these paths.
    pub fn inputs(&self) -> impl Iterator<Item = &SymbolAddress> {
        self.graph.nodes.iter().map(|node| &node.visit.symbol)
    }

    /// Enumerates one ranked page from the retained full graph.
    ///
    /// # Errors
    /// Refuses a malformed continuation.
    pub fn page(&self, page: FlowWalkLimits<'_>) -> Result<RankedFlows, SymbolUnavailableReason> {
        let (paths, next_cursor) = ranked_page(&self.graph, &self.scores, page)?;
        Ok(RankedFlows {
            paths,
            next_cursor,
            stopped: self.graph.stopped.clone(),
            covered: self.graph.covered,
        })
    }
}

fn path_score(path: &[usize], graph: &Reach, seeds: &BTreeMap<VisitKey, f64>) -> Option<f64> {
    let mut seen = BTreeSet::new();
    let mut matches = path
        .iter()
        .filter_map(|node| {
            let visit = &graph.nodes[*node].visit;
            seeds
                .get(&visit.key())
                .copied()
                .filter(|_| seen.insert(visit.candidate.clone()))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| right.total_cmp(left));
    Some((matches.first()? + 0.25 * matches.get(1).copied().unwrap_or_default()).min(f64::MAX))
}

fn maximal(path: &[usize], graph: &Reach, seeds: &BTreeMap<VisitKey, f64>) -> bool {
    let same_matches =
        |node: usize| path.contains(&node) || seeds.contains_key(&graph.nodes[node].visit.key());
    let first = path[0];
    let last = path[path.len() - 1];
    graph.nodes[last]
        .hops
        .iter()
        .all(|hop| same_matches(hop.to))
        && graph.nodes.iter().enumerate().all(|(node, visit)| {
            !visit.hops.iter().any(|hop| hop.to == first) || same_matches(node)
        })
}

fn ranked_page(
    graph: &Reach,
    seeds: &BTreeMap<VisitKey, f64>,
    page: FlowWalkLimits<'_>,
) -> Result<(Vec<RankedFlow>, Option<String>), SymbolUnavailableReason> {
    if page.flows_max == 0 {
        return Err(SymbolUnavailableReason::Selection);
    }
    let mut levels = seeds.values().copied().collect::<Vec<_>>();
    for (left, score) in seeds {
        for (right, second) in seeds {
            if left.0 != right.0 && score >= second {
                levels.push((score + 0.25 * second).min(f64::MAX));
            }
        }
    }
    levels.sort_by(|left, right| right.total_cmp(left));
    levels.dedup();
    let mut origins = (0..graph.nodes.len()).collect::<Vec<_>>();
    origins.sort_by_key(|node| graph.nodes[*node].visit.key());
    let mut state = match page.cursor {
        Some(cursor) => cursor
            .split('.')
            .map(|part| usize::from_str_radix(part, 16))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| SymbolUnavailableReason::Selection)?,
        None => vec![0, 0, 0],
    };
    if state.len() < 3
        || state.len() > graph.nodes.len() + 2
        || state[0] > levels.len()
        || state[1] > origins.len()
    {
        return Err(SymbolUnavailableReason::Selection);
    }
    let mut paths = Vec::new();
    while state[0] < levels.len() {
        if state[1] >= origins.len() {
            state = vec![state[0] + 1, 0, 0];
            continue;
        }
        let mut partial = Partial {
            nodes: vec![origins[state[1]]],
            kinds: Vec::new(),
        };
        let mut claims = Vec::new();
        for choice in &state[2..state.len() - 1] {
            let node = partial.nodes[partial.nodes.len() - 1];
            let hop = choice
                .checked_sub(1)
                .and_then(|choice| graph.nodes[node].hops.get(choice))
                .ok_or(SymbolUnavailableReason::Selection)?;
            if partial.nodes.contains(&hop.to) {
                return Err(SymbolUnavailableReason::Selection);
            }
            claims.push(hop.claims.clone());
            partial = partial.extended(hop);
        }
        let node = partial.nodes[partial.nodes.len() - 1];
        let next = state.len() - 1;
        let Some(hop) = graph.nodes[node].hops.get(state[next]) else {
            state.pop();
            if state.len() == 2 {
                state[1] += 1;
                state.push(0);
            }
            continue;
        };
        state[next] += 1;
        if partial.nodes.contains(&hop.to) {
            continue;
        }
        claims.push(hop.claims.clone());
        let extended = partial.extended(hop);
        if path_score(&extended.nodes, graph, seeds).is_some_and(|score| score > levels[state[0]]) {
            continue;
        }
        state.push(0);
        if path_score(&extended.nodes, graph, seeds) == Some(levels[state[0]])
            && maximal(&extended.nodes, graph, seeds)
        {
            paths.push(RankedFlow {
                steps: extended.steps(graph),
                score: levels[state[0]],
                claims,
            });
            if paths.len() == page.flows_max {
                return Ok((
                    paths,
                    Some(
                        state
                            .iter()
                            .map(|value| format!("{value:x}"))
                            .collect::<Vec<_>>()
                            .join("."),
                    ),
                ));
            }
        }
    }
    Ok((paths, None))
}
