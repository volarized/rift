//! Flow traversal over candidate-bound occurrence claims.
//!
//! A walk stands at visits: one candidate, its optional exact contribution, and an optional
//! callable scope inside that contribution. Each hop follows the resolved claims a visit owns.
//! Syntax and heuristic observations establish no hop. A physical occurrence whose claims
//! compete stops its branch and keeps every claim, so ambiguity never reads as reachability.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rift_protocol::{
    identity::{SourceAddress, SourceTarget, SymbolAddress},
    occurrence::{OccurrenceCandidate, StoredOccurrence},
    read::{EdgeDerivation, EdgeProvider, ExactKind},
    symbol_read::SymbolUnavailableReason,
};

/// Most visits one walk reads claims for. Reaching it leaves the walk incomplete.
pub const FLOW_VISITS_MAX: usize = 4096;
/// Most partial paths one walk extends while it lists flows. Reaching it leaves the walk
/// incomplete.
pub const FLOW_PATH_EXTENSIONS_MAX: usize = 65_536;
/// Most stopped occurrences one walk returns. Further stops still leave the walk incomplete.
pub const FLOW_UNRESOLVED_MAX: usize = 64;

/// One place a flow stands: a candidate, an exact contribution, and a callable scope.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowVisit {
    /// Established candidate, including its complete binding.
    pub candidate: OccurrenceCandidate,
    /// Public address of the candidate.
    pub symbol: SymbolAddress,
    /// Exact contribution. Absent selects every contribution of the candidate.
    pub source: Option<SourceAddress>,
    /// Exact callable scope inside `source`, including generated fileless scopes.
    pub scope: Option<SourceAddress>,
}

/// Identity of a visit: candidate, contribution and callable scope.
type VisitKey = (OccurrenceCandidate, Option<String>, Option<String>);

impl FlowVisit {
    fn key(&self) -> VisitKey {
        (
            self.candidate.clone(),
            self.source.as_ref().map(ToString::to_string),
            self.scope.as_ref().map(ToString::to_string),
        )
    }

    /// Whether `record` is a claim this visit owns: its owner is this candidate at this
    /// contribution, and its use lies inside this callable scope.
    #[must_use]
    pub fn owns(&self, record: &StoredOccurrence) -> bool {
        let Some(owner) = &record.owner else {
            return false;
        };
        let candidate = owner.candidate == self.candidate;
        let source = self
            .source
            .as_ref()
            .is_none_or(|source| &owner.source == source);
        let scope = self
            .scope
            .as_ref()
            .is_none_or(|scope| encloses(scope, &record.source));
        candidate && source && scope
    }
}

/// Whether `scope` holds `source`: the same unit, and a byte range inside the scope's range.
/// A fileless scope holds the uses recorded under its own key.
fn encloses(scope: &SourceAddress, source: &SourceAddress) -> bool {
    let same_unit = scope.without_range() == source.without_range();
    let inside = match (scope.range(), source.range()) {
        (Some(scope), Some(source)) => scope.start <= source.start && source.end <= scope.end,
        (None, _) => matches!(scope.target(), SourceTarget::Key(_)),
        (Some(_), None) => false,
    };
    same_unit && inside
}

/// The claims one visit owns and whether its provider covered every use inside it.
#[derive(Clone, Debug, Default)]
pub struct VisitClaims {
    /// Original provider claims. Claims the visit does not own are ignored.
    pub records: Vec<StoredOccurrence>,
    /// Whether every use inside the visit has a claim. A gap can hide a step.
    pub complete: bool,
}

/// Supplies the claims of reached visits. A walk asks once per distinct visit.
pub trait FlowEvidence {
    /// Reads the claims `visit` owns.
    ///
    /// # Errors
    /// Returns the typed cause when the visit's publication cannot be read.
    fn claims(&mut self, visit: &FlowVisit) -> Result<VisitClaims, SymbolUnavailableReason>;
}

/// The visits a flow can end at.
#[derive(Clone, Debug, Default)]
pub struct FlowEnd {
    /// Selected candidates of the end endpoint.
    pub candidates: BTreeSet<OccurrenceCandidate>,
    /// Exact contribution or callable scope the end selects.
    pub source: Option<SourceAddress>,
    /// Whether a flow also ends at a visit with no established hop, the last step of its chain.
    pub leaves: bool,
}

impl FlowEnd {
    /// Whether a flow reaching `visit` ends at this endpoint.
    #[must_use]
    pub fn accepts(&self, visit: &FlowVisit) -> bool {
        let candidate = self.candidates.contains(&visit.candidate);
        let source = self.source.as_ref().is_none_or(|source| {
            visit.scope.as_ref() == Some(source)
                || (visit.scope.is_none() && visit.source.as_ref() == Some(source))
        });
        candidate && source
    }

    /// Whether a flow reaching `node` ends there.
    fn ends_at(&self, node: &Node) -> bool {
        self.accepts(&node.visit) || (self.leaves && node.hops.is_empty())
    }
}

/// Bounds of one walk.
#[derive(Clone, Copy, Debug)]
pub struct FlowWalkLimits {
    /// Most steps in one flow, the first step included.
    pub steps_max: usize,
    /// Most flows listed.
    pub flows_max: usize,
    /// Most visits whose claims the walk reads.
    pub visits_max: usize,
    /// Most partial paths extended while listing flows.
    pub extensions_max: usize,
}

/// One step of a walked flow: where it stands and the exact kind of the claim that reached it.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkStep {
    /// The visit of this step.
    pub visit: FlowVisit,
    /// Exact kind of the claim from the step before. Absent on the first step.
    pub kind: Option<ExactKind>,
}

/// A physical occurrence whose branch stopped, with every claim it carried.
#[derive(Clone, Debug, PartialEq)]
pub struct StoppedOccurrence {
    /// The visit that owns the occurrence.
    pub visit: FlowVisit,
    /// The competing or unresolved claims, in publication order.
    pub claims: Vec<StoredOccurrence>,
}

/// Flows found by one walk, the branches it stopped, and what interrupted it.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowWalk {
    /// Distinct flows, shortest first, then in step order of their visits.
    pub flows: Vec<Vec<WalkStep>>,
    /// Stopped branches, at most [`FLOW_UNRESOLVED_MAX`].
    pub stopped: Vec<StoppedOccurrence>,
    /// Whether the evidence of every read visit covered each use inside it.
    pub covered: bool,
    /// Whether a visit, step or extension bound cut a path the answer would list.
    pub bounded: bool,
    /// Visits whose claims the walk read.
    pub visited: usize,
}

impl FlowWalk {
    /// Whether a coverage gap, bound or stopped branch can change `flows`. A walk that is not
    /// interrupted and found no flow proves that no flow exists.
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        !self.covered || self.bounded || !self.stopped.is_empty()
    }
}

/// One established hop from a visit.
#[derive(Clone, Debug)]
struct Hop {
    kind: ExactKind,
    to: usize,
}

struct Node {
    visit: FlowVisit,
    hops: Vec<Hop>,
}

/// The visits reached from the starts, each with its hops.
#[derive(Default)]
struct Reach {
    nodes: Vec<Node>,
    index: BTreeMap<VisitKey, usize>,
    stopped: Vec<StoppedOccurrence>,
    covered: bool,
    bounded: bool,
}

impl Reach {
    /// The node of `visit`, added when new. `None` when the visit bound is spent.
    fn node(&mut self, visit: FlowVisit, visits_max: usize) -> Option<usize> {
        let key = visit.key();
        if let Some(index) = self.index.get(&key) {
            return Some(*index);
        }
        if self.nodes.len() >= visits_max {
            self.bounded = true;
            return None;
        }
        let index = self.nodes.len();
        self.nodes.push(Node {
            visit,
            hops: Vec::new(),
        });
        self.index.insert(key, index);
        Some(index)
    }

    /// Keeps a stopped branch. Past [`FLOW_UNRESOLVED_MAX`] the branch only clears coverage.
    fn stop(&mut self, visit: &FlowVisit, claims: Vec<StoredOccurrence>) {
        if self.stopped.len() >= FLOW_UNRESOLVED_MAX {
            self.covered = false;
        } else {
            self.stopped.push(StoppedOccurrence {
                visit: visit.clone(),
                claims,
            });
        }
    }
}

/// Walks from `starts` to the visits `end` accepts over the claims `evidence` supplies.
///
/// The walk reads each reached visit once, then lists simple flows through visits that can
/// reach the end. A repeated visit ends a path only when the end accepts it, so a nonempty
/// flow can return to its start.
///
/// # Errors
/// Returns the typed cause when a reached visit's claims cannot be read.
pub fn walk(
    starts: Vec<FlowVisit>,
    end: &FlowEnd,
    evidence: &mut impl FlowEvidence,
    limits: FlowWalkLimits,
) -> Result<FlowWalk, SymbolUnavailableReason> {
    let mut reach = Reach {
        covered: true,
        ..Reach::default()
    };
    let mut queue = VecDeque::new();
    let mut origins = Vec::new();
    for start in starts {
        if let Some(index) = reach.node(start, limits.visits_max) {
            origins.push(index);
            queue.push_back(index);
        }
    }
    origins.sort_unstable();
    origins.dedup();
    let mut read = BTreeSet::new();
    while let Some(index) = queue.pop_front() {
        if !read.insert(index) {
            continue;
        }
        let visit = reach.nodes[index].visit.clone();
        let claims = evidence.claims(&visit)?;
        reach.covered &= claims.complete;
        let hops = hops(&visit, claims.records, &mut reach, limits.visits_max);
        queue.extend(hops.iter().map(|hop| hop.to));
        reach.nodes[index].hops = hops;
    }
    let (flows, listed) = list_flows(&reach, &origins, end, limits);
    Ok(FlowWalk {
        flows,
        visited: read.len(),
        stopped: reach.stopped,
        covered: reach.covered,
        bounded: reach.bounded || !listed,
    })
}

/// Hops from `visit` over its owned claims, one group per physical occurrence.
fn hops(
    visit: &FlowVisit,
    records: Vec<StoredOccurrence>,
    reach: &mut Reach,
    visits_max: usize,
) -> Vec<Hop> {
    let mut occurrences = BTreeMap::<(String, String), Vec<StoredOccurrence>>::new();
    for record in records.into_iter().filter(|record| visit.owns(record)) {
        let key = (
            record.source.without_range().to_string(),
            record.key.clone(),
        );
        occurrences.entry(key).or_default().push(record);
    }
    let mut hops = Vec::new();
    for claims in occurrences.into_values() {
        match established(&claims) {
            Some(targets) => {
                for (kind, target) in targets {
                    if let Some(to) = reach.node(target, visits_max) {
                        hops.push(Hop { kind, to });
                    }
                }
            }
            None => reach.stop(visit, claims),
        }
    }
    hops.sort_by(|left, right| (left.to, &left.kind).cmp(&(right.to, &right.kind)));
    hops.dedup_by(|left, right| left.to == right.to && left.kind == right.kind);
    hops
}

/// The established targets of one physical occurrence, or `None` when its branch stops.
///
/// Only resolved claims establish a target. Each distinct target of agreeing providers is an
/// established dispatch target. The branch stops when no claim is resolved, when providers
/// name different targets, or when targets at one symbol address differ in binding.
fn established(claims: &[StoredOccurrence]) -> Option<Vec<(ExactKind, FlowVisit)>> {
    let mut providers = BTreeMap::<EdgeProvider, BTreeSet<TargetKey>>::new();
    let mut targets = BTreeMap::<TargetKey, (ExactKind, FlowVisit)>::new();
    for claim in claims
        .iter()
        .filter(|claim| claim.derivation == EdgeDerivation::Resolution)
    {
        let visit = FlowVisit {
            candidate: claim.target.candidate.clone(),
            symbol: claim.target.symbol.clone(),
            source: claim.target.source.clone(),
            scope: claim.target.scope.clone(),
        };
        let key = (claim.kind.clone(), visit.key());
        providers
            .entry(claim.provider)
            .or_default()
            .insert(key.clone());
        targets.insert(key, (claim.kind.clone(), visit));
    }
    let mut agreed = providers.values();
    let first = agreed.next()?;
    if agreed.any(|other| other != first) || competing_bindings(targets.values()) {
        return None;
    }
    Some(targets.into_values().collect())
}

type TargetKey = (ExactKind, VisitKey);

/// Whether two targets share a symbol address but differ in candidate binding.
fn competing_bindings<'a>(targets: impl Iterator<Item = &'a (ExactKind, FlowVisit)>) -> bool {
    let mut bindings = BTreeMap::<&SymbolAddress, &OccurrenceCandidate>::new();
    targets.into_iter().any(|(_, visit)| {
        let kept = *bindings.entry(&visit.symbol).or_insert(&visit.candidate);
        kept.binding != visit.candidate.binding
    })
}

/// A partial flow: the nodes it passed and the kinds of the hops between them.
#[derive(Clone)]
struct Partial {
    nodes: Vec<usize>,
    kinds: Vec<ExactKind>,
}

/// Lists simple flows from `origins` to accepted visits, shortest first. The flag reports
/// whether no step or extension bound cut a flow the answer would list.
fn list_flows(
    reach: &Reach,
    origins: &[usize],
    end: &FlowEnd,
    limits: FlowWalkLimits,
) -> (Vec<Vec<WalkStep>>, bool) {
    let mut listing = Listing {
        reach,
        end,
        limits,
        reaching: reaching_end(reach, end),
        extensions: 0,
        cut: false,
    };
    let mut layer = origins
        .iter()
        .filter(|origin| listing.reaching.contains(origin))
        .map(|origin| Partial {
            nodes: vec![*origin],
            kinds: Vec::new(),
        })
        .collect::<Vec<_>>();
    let mut flows = Vec::new();
    while !layer.is_empty() && flows.len() < limits.flows_max {
        let mut found = Vec::new();
        let mut next = Vec::new();
        for partial in &layer {
            listing.extend(partial, &mut found, &mut next);
        }
        found.sort_by_key(|steps| step_order(steps));
        found.dedup();
        flows.extend(found);
        layer = next;
    }
    let listed = flows.len() >= limits.flows_max || !listing.cut;
    flows.truncate(limits.flows_max);
    (flows, listed)
}

/// State of one flow listing: the reach it reads, its bounds, and whether a bound cut a path.
struct Listing<'walk> {
    reach: &'walk Reach,
    end: &'walk FlowEnd,
    limits: FlowWalkLimits,
    reaching: BTreeSet<usize>,
    extensions: usize,
    cut: bool,
}

impl Listing<'_> {
    /// Extends `partial` by each hop of its last visit: an accepted visit ends a flow in
    /// `found`, and an open visit that can still reach the end continues in `next`.
    fn extend(
        &mut self,
        partial: &Partial,
        found: &mut Vec<Vec<WalkStep>>,
        next: &mut Vec<Partial>,
    ) {
        let last = partial.nodes[partial.nodes.len() - 1];
        for hop in &self.reach.nodes[last].hops {
            let extended = partial.extended(hop);
            if self.end.ends_at(&self.reach.nodes[hop.to]) {
                found.push(extended.steps(self.reach));
                continue;
            }
            let open = self.reaching.contains(&hop.to) && !partial.nodes.contains(&hop.to);
            let within = extended.nodes.len() < self.limits.steps_max
                && self.extensions < self.limits.extensions_max;
            self.cut |= open && !within;
            if open && within {
                self.extensions += 1;
                next.push(extended);
            }
        }
    }
}

impl Partial {
    fn extended(&self, hop: &Hop) -> Self {
        let mut extended = self.clone();
        extended.nodes.push(hop.to);
        extended.kinds.push(hop.kind.clone());
        extended
    }

    fn steps(&self, reach: &Reach) -> Vec<WalkStep> {
        self.nodes
            .iter()
            .enumerate()
            .map(|(position, node)| WalkStep {
                visit: reach.nodes[*node].visit.clone(),
                kind: position
                    .checked_sub(1)
                    .and_then(|previous| self.kinds.get(previous))
                    .cloned(),
            })
            .collect()
    }
}

/// Ordering key of a flow within one length: its visits and kinds in step order.
fn step_order(steps: &[WalkStep]) -> Vec<(VisitKey, Option<ExactKind>)> {
    steps
        .iter()
        .map(|step| (step.visit.key(), step.kind.clone()))
        .collect()
}

/// Nodes with a path to a visit `end` accepts, the accepted ones included.
fn reaching_end(reach: &Reach, end: &FlowEnd) -> BTreeSet<usize> {
    let mut callers = BTreeMap::<usize, Vec<usize>>::new();
    for (index, node) in reach.nodes.iter().enumerate() {
        for hop in &node.hops {
            callers.entry(hop.to).or_default().push(index);
        }
    }
    let mut reaching = BTreeSet::new();
    let mut queue = reach
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| end.ends_at(node))
        .map(|(index, _)| index)
        .collect::<VecDeque<_>>();
    while let Some(index) = queue.pop_front() {
        if reaching.insert(index) {
            queue.extend(callers.get(&index).into_iter().flatten().copied());
        }
    }
    reaching
}

#[cfg(test)]
mod tests;
