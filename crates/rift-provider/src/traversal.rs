//! Flow traversal over candidate-bound occurrence claims.
//!
//! A walk stands at visits: one candidate, its optional exact contribution, and an optional
//! callable scope inside that contribution. An outgoing walk follows the established claims a
//! visit owns to their targets; an incoming walk follows the established claims that target a
//! visit back to their owners. A filter keeps the claims of the requested relations. A recorded
//! callable scope, such as a closure or generator body, runs only through a
//! claim that enters it, so the visit around it does not own the uses inside it. Resolved
//! claims establish every relation; syntax establishes structural relations only; heuristic
//! observations establish none. A physical occurrence whose claims compete stops its branch and
//! keeps every claim, so ambiguity never reads as reachability.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rift_protocol::{
    identity::{SourceAddress, SourceTarget, SymbolAddress},
    occurrence::{OccurrenceCandidate, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind},
    search::TraversalDirection,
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

    /// Whether `record` targets this visit: this candidate, at this contribution, entering this
    /// callable scope. A visit without a scope is not entered by a claim into a nested scope.
    fn entered_by(&self, record: &StoredOccurrence) -> bool {
        let target = &record.target;
        let source = self
            .source
            .as_ref()
            .is_none_or(|source| target.source.as_ref() == Some(source));
        target.candidate == self.candidate && source && target.scope == self.scope
    }
}

/// Which claims a walk follows: their direction and their portable relations.
#[derive(Clone, Debug)]
pub struct FlowFilter {
    /// `out` follows the claims a visit owns to their targets; `in` follows the claims that
    /// target a visit back to their owners.
    pub direction: TraversalDirection,
    /// Relations followed. Empty follows every relation.
    pub kinds: BTreeSet<EdgeKind>,
}

impl FlowFilter {
    /// Follows every outgoing relation.
    #[must_use]
    pub const fn outgoing() -> Self {
        Self {
            direction: TraversalDirection::Out,
            kinds: BTreeSet::new(),
        }
    }

    /// Whether `record` carries a followed relation.
    fn follows(&self, record: &StoredOccurrence) -> bool {
        self.kinds.is_empty() || record.kinds.iter().any(|kind| self.kinds.contains(kind))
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

/// The claims of one visit in one direction, the callable scopes recorded around them, and
/// whether their providers covered every use.
///
/// Outgoing, the records are the claims the visit owns and the scopes are recorded inside the
/// visit. Incoming, the records are every claim at each occurrence that targets the visit, and
/// the scopes are recorded inside the owners of those occurrences.
#[derive(Clone, Debug, Default)]
pub struct VisitClaims {
    /// Original provider claims. Claims outside the visit's direction are ignored.
    pub records: Vec<StoredOccurrence>,
    /// Recorded callable scopes, such as closure and generator bodies. Their uses run only when
    /// a claim enters the scope, so the visit around them does not own them.
    pub scopes: Vec<SourceAddress>,
    /// Whether every use in the visit's direction has a claim. A gap can hide a step.
    pub complete: bool,
}

/// Supplies the claims of reached visits. A walk asks once per distinct visit.
pub trait FlowEvidence {
    /// Reads the claims of `visit` in `direction`.
    ///
    /// # Errors
    /// Returns the typed cause when the visit's publication cannot be read.
    fn claims(
        &mut self,
        visit: &FlowVisit,
        direction: TraversalDirection,
    ) -> Result<VisitClaims, SymbolUnavailableReason>;
}

/// The visits a flow can end at.
#[derive(Clone, Debug, Default)]
pub struct FlowEnd {
    /// Selected candidates of the end endpoint.
    pub candidates: BTreeSet<OccurrenceCandidate>,
    /// Exact contribution or callable scope the end selects.
    pub source: Option<SourceAddress>,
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
    /// The visit the branch stopped at: the owner outgoing, the target incoming.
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

/// One established hop from a visit, with the admitted claims that establish it.
#[derive(Clone, Debug)]
struct Hop {
    kind: ExactKind,
    to: usize,
    claims: Vec<StoredOccurrence>,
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
    /// A reach holding the distinct `starts`, and their node indices in order.
    fn from_starts(starts: Vec<FlowVisit>, visits_max: usize) -> (Self, Vec<usize>) {
        let mut reach = Self {
            covered: true,
            ..Self::default()
        };
        let mut origins = Vec::new();
        for start in starts {
            if let Some(index) = reach.node(start, visits_max) {
                origins.push(index);
            }
        }
        origins.sort_unstable();
        origins.dedup();
        (reach, origins)
    }

    /// Reads the claims of the node at `index` once and records its hops.
    fn expand(
        &mut self,
        index: usize,
        evidence: &mut impl FlowEvidence,
        filter: &FlowFilter,
        visits_max: usize,
    ) -> Result<(), SymbolUnavailableReason> {
        let visit = self.nodes[index].visit.clone();
        let claims = evidence.claims(&visit, filter.direction)?;
        self.covered &= claims.complete;
        let hops = match filter.direction {
            TraversalDirection::Out => hops(&visit, claims, filter, self, visits_max),
            TraversalDirection::In => callers(&visit, claims, filter, self, visits_max),
        };
        self.nodes[index].hops = hops;
        Ok(())
    }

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

/// Walks from `starts` to the visits `end` accepts over the claims `evidence` supplies that
/// `filter` follows.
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
    filter: &FlowFilter,
) -> Result<FlowWalk, SymbolUnavailableReason> {
    let (mut reach, origins) = Reach::from_starts(starts, limits.visits_max);
    let mut queue = origins.iter().copied().collect::<VecDeque<_>>();
    let mut read = BTreeSet::new();
    while let Some(index) = queue.pop_front() {
        if !read.insert(index) {
            continue;
        }
        reach.expand(index, evidence, filter, limits.visits_max)?;
        queue.extend(reach.nodes[index].hops.iter().map(|hop| hop.to));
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

/// Bounds of one reach.
#[derive(Clone, Copy, Debug)]
pub struct FlowReachLimits {
    /// Most hops from a start to a reported visit.
    pub depth_max: usize,
    /// Most visits the reach holds.
    pub visits_max: usize,
}

/// One hop of a reached path: the visits it joins in walk order, and the admitted claims it
/// followed.
#[derive(Clone, Debug, PartialEq)]
pub struct ReachedStep {
    /// The visit the hop leaves.
    pub from: FlowVisit,
    /// The visit the hop arrives at.
    pub to: FlowVisit,
    /// Exact kind of the followed claims.
    pub kind: ExactKind,
    /// The admitted claims of the physical occurrence that establish the hop.
    pub claims: Vec<StoredOccurrence>,
}

/// One visit a reach found, with the hops of its shortest path from a start.
#[derive(Clone, Debug, PartialEq)]
pub struct ReachedVisit {
    /// The reached visit.
    pub visit: FlowVisit,
    /// Hops from a start to `visit`, at least one.
    pub path: Vec<ReachedStep>,
}

/// Visits reached from the starts within a depth, the branches stopped on the way, and what
/// interrupted the reach.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowReach {
    /// Reached visits other than the starts, nearest first, then in discovery order.
    pub reached: Vec<ReachedVisit>,
    /// Stopped branches, at most [`FLOW_UNRESOLVED_MAX`].
    pub stopped: Vec<StoppedOccurrence>,
    /// Whether the evidence of every read visit covered each use in its direction.
    pub covered: bool,
    /// Whether the visit bound cut the reach.
    pub bounded: bool,
    /// Visits whose claims the reach read.
    pub visited: usize,
}

/// Reaches every visit within `limits.depth_max` hops of `starts` over the claims `evidence`
/// supplies that `filter` follows. Each reached visit keeps its shortest path; a start is never
/// reported. Only visits nearer than the depth bound have their claims read.
///
/// # Errors
/// Returns the typed cause when a reached visit's claims cannot be read.
pub fn reach(
    starts: Vec<FlowVisit>,
    evidence: &mut impl FlowEvidence,
    limits: FlowReachLimits,
    filter: &FlowFilter,
) -> Result<FlowReach, SymbolUnavailableReason> {
    let (mut reach, origins) = Reach::from_starts(starts, limits.visits_max);
    let mut depths = origins
        .iter()
        .map(|origin| (*origin, 0))
        .collect::<BTreeMap<_, _>>();
    let mut parents = BTreeMap::<usize, (usize, usize)>::new();
    let mut found = Vec::new();
    let mut queue = if limits.depth_max == 0 {
        VecDeque::new()
    } else {
        origins.iter().copied().collect::<VecDeque<_>>()
    };
    let mut visited = 0;
    while let Some(index) = queue.pop_front() {
        visited += 1;
        reach.expand(index, evidence, filter, limits.visits_max)?;
        let next = depths[&index] + 1;
        for (position, hop) in reach.nodes[index].hops.iter().enumerate() {
            if depths.contains_key(&hop.to) {
                continue;
            }
            depths.insert(hop.to, next);
            parents.insert(hop.to, (index, position));
            found.push(hop.to);
            if next < limits.depth_max {
                queue.push_back(hop.to);
            }
        }
    }
    let reached = found
        .into_iter()
        .map(|index| ReachedVisit {
            visit: reach.nodes[index].visit.clone(),
            path: reach.path_to(index, &parents),
        })
        .collect();
    Ok(FlowReach {
        reached,
        stopped: reach.stopped,
        covered: reach.covered,
        bounded: reach.bounded,
        visited,
    })
}

impl Reach {
    /// The hops from a start to the node at `index` along `parents`.
    fn path_to(
        &self,
        mut index: usize,
        parents: &BTreeMap<usize, (usize, usize)>,
    ) -> Vec<ReachedStep> {
        let mut path = Vec::new();
        while let Some(&(parent, position)) = parents.get(&index) {
            let hop = &self.nodes[parent].hops[position];
            path.push(ReachedStep {
                from: self.nodes[parent].visit.clone(),
                to: self.nodes[index].visit.clone(),
                kind: hop.kind.clone(),
                claims: hop.claims.clone(),
            });
            index = parent;
        }
        path.reverse();
        path
    }
}

/// Whether `record` runs inside a recorded callable scope nested in `visit`, which only a
/// claim entering that scope reaches.
fn deferred(visit: &FlowVisit, scopes: &[SourceAddress], record: &StoredOccurrence) -> bool {
    scopes.iter().any(|scope| {
        let nested = visit
            .scope
            .as_ref()
            .is_none_or(|own| own.to_string() != scope.to_string() && encloses(own, scope));
        nested && encloses(scope, &record.source)
    })
}

/// Claims grouped by physical occurrence: the same unit and the same occurrence key.
fn occurrences(
    records: impl Iterator<Item = StoredOccurrence>,
) -> BTreeMap<(String, String), Vec<StoredOccurrence>> {
    let mut occurrences = BTreeMap::<(String, String), Vec<StoredOccurrence>>::new();
    for record in records {
        let key = (
            record.source.without_range().to_string(),
            record.key.clone(),
        );
        occurrences.entry(key).or_default().push(record);
    }
    occurrences
}

/// Outgoing hops from `visit` over its owned claims, one group per physical occurrence.
fn hops(
    visit: &FlowVisit,
    claims: VisitClaims,
    filter: &FlowFilter,
    reach: &mut Reach,
    visits_max: usize,
) -> Vec<Hop> {
    let VisitClaims {
        records, scopes, ..
    } = claims;
    let owned = records.into_iter().filter(|record| {
        filter.follows(record) && visit.owns(record) && !deferred(visit, &scopes, record)
    });
    let mut hops = Vec::new();
    for claims in occurrences(owned).into_values() {
        let claims = subsumed(claims);
        match established(&claims) {
            Some(targets) => {
                for (kind, target) in targets {
                    let key = target.key();
                    let establishing = claims
                        .iter()
                        .filter(|claim| {
                            admitted(claim) && claim.kind == kind && target_key(claim) == key
                        })
                        .cloned()
                        .collect();
                    if let Some(to) = reach.node(target, visits_max) {
                        hops.push(Hop {
                            kind,
                            to,
                            claims: establishing,
                        });
                    }
                }
            }
            None => reach.stop(visit, claims),
        }
    }
    sorted(hops)
}

/// Incoming hops to `visit`: from the owner of each physical occurrence whose established
/// targets include the visit. The owner stands in the innermost recorded scope around the use.
fn callers(
    visit: &FlowVisit,
    claims: VisitClaims,
    filter: &FlowFilter,
    reach: &mut Reach,
    visits_max: usize,
) -> Vec<Hop> {
    let VisitClaims {
        records, scopes, ..
    } = claims;
    let followed = records.into_iter().filter(|record| filter.follows(record));
    let mut hops = Vec::new();
    for claims in occurrences(followed).into_values() {
        if !claims.iter().any(|record| visit.entered_by(record)) {
            continue;
        }
        let claims = subsumed(claims);
        let Some(targets) = established(&claims) else {
            reach.stop(visit, claims);
            continue;
        };
        let key = visit.key();
        if !targets.iter().any(|(_, target)| target.key() == key) {
            continue;
        }
        for record in claims.iter().filter(|record| visit.entered_by(record)) {
            let Some(owner) = &record.owner else {
                continue;
            };
            let scope = scopes
                .iter()
                .filter(|scope| encloses(&owner.source, scope) && encloses(scope, &record.source))
                .min_by_key(|scope| {
                    scope
                        .range()
                        .map_or(u64::MAX, |range| range.end - range.start)
                })
                .cloned();
            let caller = FlowVisit {
                candidate: owner.candidate.clone(),
                symbol: owner.symbol.clone(),
                source: Some(owner.source.clone()),
                scope,
            };
            if let Some(from) = reach.node(caller, visits_max) {
                hops.push(Hop {
                    kind: record.kind.clone(),
                    to: from,
                    claims: vec![record.clone()],
                });
            }
        }
    }
    sorted(hops)
}

/// Hops in visit order, each distinct hop once with every claim that establishes it.
fn sorted(mut hops: Vec<Hop>) -> Vec<Hop> {
    hops.sort_by(|left, right| (left.to, &left.kind).cmp(&(right.to, &right.kind)));
    hops.dedup_by(|later, kept| {
        let same = later.to == kept.to && later.kind == kept.kind;
        if same {
            kept.claims.append(&mut later.claims);
        }
        same
    });
    hops
}

/// The visit key of the target `claim` names.
fn target_key(claim: &StoredOccurrence) -> VisitKey {
    (
        claim.target.candidate.clone(),
        claim.target.source.as_ref().map(ToString::to_string),
        claim.target.scope.as_ref().map(ToString::to_string),
    )
}

/// Whether `claim` establishes its relation: a resolved claim always, a syntax claim only for
/// a structural relation, a heuristic claim never.
fn admitted(claim: &StoredOccurrence) -> bool {
    match claim.derivation {
        EdgeDerivation::Resolution => true,
        EdgeDerivation::Syntax => {
            !claim.kinds.is_empty()
                && claim.kinds.iter().all(|kind| {
                    matches!(
                        kind,
                        EdgeKind::Contains | EdgeKind::Declares | EdgeKind::Augments
                    )
                })
        }
        EdgeDerivation::Heuristic => false,
    }
}

/// The claims of one physical occurrence with each generic `references` claim folded into the
/// specific relation another admitted claim names for the same target there.
///
/// `references` is the generic relation: a use that calls, imports or extends a target also
/// references it. When one claim at an occurrence names a target with a specific kind, a
/// `references` claim for that same target states no second step: it joins the specific
/// relation, once per specific kind, and its provider establishes that step too. A
/// `references` claim for a target no specific claim names keeps its own kind.
fn subsumed(claims: Vec<StoredOccurrence>) -> Vec<StoredOccurrence> {
    let generic = |claim: &StoredOccurrence| claim.kinds == [EdgeKind::References];
    let mut specific = BTreeMap::<VisitKey, BTreeMap<ExactKind, Vec<EdgeKind>>>::new();
    for claim in claims
        .iter()
        .filter(|claim| admitted(claim) && !generic(claim))
    {
        specific
            .entry(target_key(claim))
            .or_default()
            .insert(claim.kind.clone(), claim.kinds.clone());
    }
    let mut folded = Vec::with_capacity(claims.len());
    for claim in claims {
        match specific
            .get(&target_key(&claim))
            .filter(|_| generic(&claim))
        {
            Some(kinds) => folded.extend(kinds.iter().map(|(kind, portable)| {
                let mut joined = claim.clone();
                joined.kind = kind.clone();
                joined.kinds.clone_from(portable);
                joined
            })),
            None => folded.push(claim),
        }
    }
    folded
}

/// The established targets of one physical occurrence, or `None` when its branch stops.
///
/// Only admitted claims establish a target, after [`subsumed`] folded each generic
/// `references` claim into the specific relation it repeats. Each distinct symbol address
/// agreeing providers name is an established dispatch target. The branch stops when no claim
/// is admitted, when providers name different targets, or when one symbol address has several
/// targets that differ in candidate, contribution or callable scope.
fn established(claims: &[StoredOccurrence]) -> Option<Vec<(ExactKind, FlowVisit)>> {
    let mut providers = BTreeMap::<EdgeProvider, BTreeSet<TargetKey>>::new();
    let mut targets = BTreeMap::<TargetKey, (ExactKind, FlowVisit)>::new();
    for claim in claims.iter().filter(|claim| admitted(claim)) {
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
    if agreed.any(|other| other != first) || competing_targets(targets.values()) {
        return None;
    }
    Some(targets.into_values().collect())
}

type TargetKey = (ExactKind, VisitKey);

/// Whether two targets share a symbol address but differ in candidate, contribution or
/// callable scope.
fn competing_targets<'a>(targets: impl Iterator<Item = &'a (ExactKind, FlowVisit)>) -> bool {
    let mut kept = BTreeMap::<&SymbolAddress, VisitKey>::new();
    targets.into_iter().any(|(_, visit)| {
        let key = visit.key();
        *kept.entry(&visit.symbol).or_insert_with(|| key.clone()) != key
    })
}

/// A partial flow: the nodes it passed and the kinds of the hops between them.
#[derive(Clone)]
struct Partial {
    nodes: Vec<usize>,
    kinds: Vec<ExactKind>,
}

/// Ordering key of one flow within its length: its visits and kinds in step order.
type StepOrder = Vec<(VisitKey, Option<ExactKind>)>;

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
        let mut found = BTreeMap::new();
        let mut next = Vec::new();
        let room = limits.flows_max - flows.len();
        for partial in &layer {
            listing.extend(partial, room, &mut found, &mut next);
        }
        flows.extend(
            found
                .into_values()
                .map(|partial: Partial| partial.steps(reach)),
        );
        layer = next;
    }
    let listed = flows.len() >= limits.flows_max || !listing.cut;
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
    /// Extends `partial` by each hop of its last visit. An accepted visit ends a flow kept in
    /// `found`, which holds at most `room` flows, the first in step order. An open visit that
    /// can still reach the end continues in `next`. Every extension counts toward the bound.
    fn extend(
        &mut self,
        partial: &Partial,
        room: usize,
        found: &mut BTreeMap<StepOrder, Partial>,
        next: &mut Vec<Partial>,
    ) {
        let last = partial.nodes[partial.nodes.len() - 1];
        for hop in &self.reach.nodes[last].hops {
            let accepted = self.end.accepts(&self.reach.nodes[hop.to].visit);
            let open = self.reaching.contains(&hop.to) && !partial.nodes.contains(&hop.to);
            if !accepted && !open {
                continue;
            }
            if self.extensions >= self.limits.extensions_max
                || (!accepted && partial.nodes.len() + 1 >= self.limits.steps_max)
            {
                self.cut = true;
                continue;
            }
            self.extensions += 1;
            let extended = partial.extended(hop);
            if accepted {
                found.insert(extended.order(self.reach), extended);
                if found.len() > room {
                    found.pop_last();
                }
            } else {
                next.push(extended);
            }
        }
    }
}

impl Partial {
    fn order(&self, reach: &Reach) -> StepOrder {
        self.nodes
            .iter()
            .enumerate()
            .map(|(position, node)| {
                let kind = position
                    .checked_sub(1)
                    .and_then(|previous| self.kinds.get(previous))
                    .cloned();
                (reach.nodes[*node].visit.key(), kind)
            })
            .collect()
    }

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
        .filter(|(_, node)| end.accepts(&node.visit))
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
