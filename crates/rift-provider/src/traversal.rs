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
//! keeps every claim, so ambiguity never reads as reachability. An end outside the project can
//! also be reached by name: the last hop is then a use whose claims all name it by syntax.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use rift_protocol::{
    identity::{SourceAddress, SourceTarget, SymbolAddress},
    occurrence::{OccurrenceCandidate, OccurrenceTarget, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind},
    search::TraversalDirection,
    symbol_read::SymbolUnavailableReason,
};

/// Identity of a visit: candidate, contribution and callable scope.
type VisitKey = (OccurrenceCandidate, Option<String>, Option<String>);

trait Visit {
    fn key(&self) -> VisitKey;
    fn owns(&self, record: &StoredOccurrence) -> bool;
    fn entered_by(&self, record: &StoredOccurrence) -> bool;
}

impl Visit for OccurrenceTarget {
    fn key(&self) -> VisitKey {
        (
            self.candidate.clone(),
            self.source.as_ref().map(ToString::to_string),
            self.scope.as_ref().map(ToString::to_string),
        )
    }

    /// Whether `record` is a claim this visit owns: its owner is this candidate at this
    /// contribution, and its use lies inside this callable scope.
    fn owns(&self, record: &StoredOccurrence) -> bool {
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

/// The part of a worker reservation shared by evidence, the reach and the page.
#[derive(Clone, Default)]
pub struct FlowBudget {
    guard: Option<std::sync::Arc<FlowGuard>>,
}

struct FlowGuard {
    left: std::sync::atomic::AtomicUsize,
    stopped: Box<dyn Fn() -> bool + Send + Sync>,
}

impl FlowBudget {
    /// Shares a byte allowance and the caller's cancellation and deadline checks.
    pub fn new(bytes: usize, stopped: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            guard: Some(std::sync::Arc::new(FlowGuard {
                left: std::sync::atomic::AtomicUsize::new(bytes),
                stopped: Box::new(stopped),
            })),
        }
    }

    /// Checks the caller and reserves space before growing the walk.
    ///
    /// # Errors
    /// Returns a typed bound if the caller stopped or this growth cannot fit.
    pub fn charge(&self, bytes: usize) -> Result<(), SymbolUnavailableReason> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(guard) = &self.guard {
            if (guard.stopped)() {
                return Err(SymbolUnavailableReason::ResultBound);
            }
            if bytes == 0 {
                return Ok(());
            }
            guard
                .left
                .fetch_update(Relaxed, Relaxed, |left| left.checked_sub(bytes))
                .map_err(|_| SymbolUnavailableReason::ResultBound)?;
        }
        Ok(())
    }

    /// Charges a copy of the variable-sized evidence without building a wire buffer.
    ///
    /// # Errors
    /// Returns a bound or a malformed evidence refusal.
    pub fn record(&self, row: &StoredOccurrence) -> Result<(), SymbolUnavailableReason> {
        struct Count(usize);
        impl std::io::Write for Count {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(buf.len());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        if self.guard.is_none() {
            return Ok(());
        }
        let mut size = Count(std::mem::size_of_val(row));
        serde_json::to_writer(&mut size, row)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        self.charge(size.0)
    }
}

/// Supplies the claims of reached visits. A walk asks once per distinct visit.
pub trait FlowEvidence {
    /// The reservation of this read, if the caller supplies one.
    fn budget(&self) -> FlowBudget {
        FlowBudget::default()
    }

    /// Whether this address can be a name-only library endpoint.
    fn outside(&self, _address: &SymbolAddress) -> bool {
        false
    }

    /// Reads the claims of `visit` in `direction`.
    ///
    /// # Errors
    /// Returns the typed cause when the visit's publication cannot be read.
    fn claims(
        &mut self,
        visit: &OccurrenceTarget,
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
    /// Addresses outside the project the end selects. A visit accepted there carries the
    /// release it was accepted at, unless `by_name` holds.
    pub external: BTreeSet<SymbolAddress>,
    /// Whether a use that names an address of `external` by syntax alone reaches the end, as
    /// the use of a library symbol does whose declaration nothing supplied.
    pub by_name: bool,
}

impl FlowEnd {
    /// Whether a flow reaching `visit` ends at this endpoint.
    #[must_use]
    pub fn accepts(&self, visit: &OccurrenceTarget) -> bool {
        let candidate = self.candidates.contains(&visit.candidate);
        let source = self.source.as_ref().is_none_or(|source| {
            visit.scope.as_ref() == Some(source)
                || (visit.scope.is_none() && visit.source.as_ref() == Some(source))
        });
        let external = visit.revision.is_some() && self.external.contains(&visit.symbol);
        (candidate && source) || external || self.accepts_name(visit)
    }

    /// Whether `target` is an address of this end that a use can reach by its name.
    fn accepts_name(&self, target: &OccurrenceTarget) -> bool {
        self.by_name && target.source.is_none() && self.external.contains(&target.symbol)
    }
}

/// Page of a flow walk.
#[derive(Clone, Copy, Debug)]
pub struct FlowWalkLimits {
    /// Flows to show on this page.
    pub flows_max: usize,
    /// Flows of the preceding pages, walked and left out.
    pub skip: usize,
}

/// One step of a walked flow: where it stands and the exact kind of the claim that reached it.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkStep {
    /// The visit of this step.
    pub visit: OccurrenceTarget,
    /// Exact kind of the claim from the step before. Absent on the first step.
    pub kind: Option<ExactKind>,
}

/// A physical occurrence whose branch stopped, with every claim it carried.
#[derive(Clone, Debug, PartialEq)]
pub struct StoppedOccurrence {
    /// The visit the branch stopped at: the owner outgoing, the target incoming.
    pub visit: OccurrenceTarget,
    /// The competing claims, in publication order.
    pub claims: Vec<StoredOccurrence>,
}

impl StoppedOccurrence {
    /// The symbol whose call stopped here when the `calls` claims alone name several possible
    /// targets. Claims of other relations at the same occurrence do not count.
    #[must_use]
    pub fn ambiguous_caller(&self) -> Option<&SymbolAddress> {
        let calls = self
            .claims
            .iter()
            .filter(|claim| claim.kinds.contains(&EdgeKind::Calls));
        match established(calls.clone()) {
            Err(StopCause::SeveralTargets) => calls
                .filter_map(|claim| claim.owner.as_ref())
                .map(|owner| &owner.symbol)
                .next(),
            Ok(_) | Err(StopCause::NoEstablishedTarget) => None,
        }
    }
}

/// Why a branch stops at one physical occurrence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopCause {
    /// No claim of the occurrence establishes a relation.
    NoEstablishedTarget,
    /// The claims name several possible targets: providers disagree, or one symbol address
    /// has targets that differ in candidate, contribution or callable scope.
    SeveralTargets,
}

/// Flows found by one walk, the branches it stopped, and what interrupted it.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowWalk {
    /// Distinct flows, shortest first, then in step order of their visits.
    pub flows: Vec<Vec<WalkStep>>,
    /// Stopped branches, with every competing claim.
    pub stopped: Vec<StoppedOccurrence>,
    /// Whether the evidence of every read visit covered each use inside it.
    pub covered: bool,
    /// Flows in all pages. Absent when the walk ended before it counted them all.
    pub total: Option<usize>,
    /// Visits whose claims the walk read.
    pub visited: usize,
}

/// One established hop from a visit, with the admitted claims that establish it.
#[derive(Clone, Debug)]
struct Hop {
    kind: ExactKind,
    to: usize,
    claims: Vec<StoredOccurrence>,
}

struct Node {
    visit: OccurrenceTarget,
    hops: Vec<Hop>,
}

/// The visits reached from the starts, each with its hops.
#[derive(Default)]
struct Reach {
    budget: FlowBudget,
    open: bool,
    /// Where the walk ends. A reach without an end accepts no visit.
    end: FlowEnd,
    nodes: Vec<Node>,
    index: BTreeMap<VisitKey, usize>,
    stopped: Vec<StoppedOccurrence>,
    covered: bool,
}

impl Reach {
    /// A reach holding the distinct `starts`, and their node indices in order.
    fn from_starts(starts: Vec<OccurrenceTarget>) -> (Self, Vec<usize>) {
        let mut reach = Self {
            covered: true,
            ..Self::default()
        };
        let mut origins = Vec::new();
        for start in starts {
            origins.push(reach.node(start));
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
    ) -> Result<(), SymbolUnavailableReason> {
        self.budget.charge(0)?;
        let visit = self.nodes[index].visit.clone();
        let outside = visit.revision.is_some() || self.end.accepts_name(&visit);
        if outside && filter.direction == TraversalDirection::Out {
            // A target accepted outside the project is the last hop: the walk does not enter it.
            return Ok(());
        }
        let claims = evidence.claims(&visit, filter.direction)?;
        for record in &claims.records {
            self.budget.record(record)?;
            self.budget.charge(
                std::mem::size_of::<Node>()
                    + std::mem::size_of::<VisitKey>()
                    + std::mem::size_of::<Hop>(),
            )?;
            if self.open
                && record.target.source.is_none()
                && evidence.outside(&record.target.symbol)
            {
                self.end.external.insert(record.target.symbol.clone());
                self.end.by_name = true;
            }
        }
        self.covered &= claims.complete;
        let hops = match filter.direction {
            TraversalDirection::Out => hops(&visit, claims, filter, self),
            TraversalDirection::In => callers(&visit, claims, filter, self),
        };
        self.nodes[index].hops = hops?;
        Ok(())
    }

    /// The node of `visit`, added when new.
    fn node(&mut self, visit: OccurrenceTarget) -> usize {
        let key = visit.key();
        if let Some(index) = self.index.get(&key) {
            return *index;
        }
        let index = self.nodes.len();
        self.nodes.push(Node {
            visit,
            hops: Vec::new(),
        });
        self.index.insert(key, index);
        index
    }

    /// Keeps every claim of a stopped branch.
    fn stop(&mut self, visit: &OccurrenceTarget, claims: Vec<StoredOccurrence>) {
        self.stopped.push(StoppedOccurrence {
            visit: visit.clone(),
            claims,
        });
    }
}

/// Walks from `starts` to the visits `end` accepts over the claims `evidence` supplies that
/// `filter` follows.
///
/// The walk reads each reached visit once, then lists simple flows through visits that can
/// reach the end. A repeated visit ends a path only when the end accepts it, so a nonempty
/// flow can return to its start. The listing ends at `ends_at` or after
/// [`FLOW_STEPS_MAX`] hops, whichever comes first.
///
/// # Errors
/// Returns the typed cause when a reached visit's claims cannot be read, and
/// [`SymbolUnavailableReason::ResultBound`] when the listing ends before the page is full or
/// the evidence ends before every reached visit is read.
pub fn walk(
    starts: Vec<OccurrenceTarget>,
    end: &FlowEnd,
    evidence: &mut impl FlowEvidence,
    limits: FlowWalkLimits,
    filter: &FlowFilter,
    ends_at: Option<Instant>,
) -> Result<FlowWalk, SymbolUnavailableReason> {
    let traversal = DirectedTraversal::read(starts, Some(end), evidence, filter)?;
    let DirectedTraversal { reach, origins, .. } = traversal;
    let (flows, total) = list_flows(&reach, &origins, Some(end), limits, ends_at)?;
    Ok(FlowWalk {
        flows,
        visited: reach.nodes.len(),
        stopped: reach.stopped,
        covered: reach.covered,
        total,
    })
}

/// Directed call paths from the supplied visits to an endpoint or the ends of branches.
pub struct DirectedTraversal {
    reach: Reach,
    origins: Vec<usize>,
    incoming: bool,
    open: bool,
}

impl DirectedTraversal {
    /// Reads each reachable visit once, using the same evidence as the flows tool.
    ///
    /// # Errors
    /// Returns unreadable evidence.
    pub fn read(
        starts: Vec<OccurrenceTarget>,
        end: Option<&FlowEnd>,
        evidence: &mut impl FlowEvidence,
        filter: &FlowFilter,
    ) -> Result<Self, SymbolUnavailableReason> {
        let budget = evidence.budget();
        budget.charge(
            starts
                .len()
                .saturating_mul(std::mem::size_of::<Node>() + std::mem::size_of::<VisitKey>()),
        )?;
        let (mut reach, mut origins) = Reach::from_starts(starts);
        reach.budget = budget;
        reach.open = end.is_none();
        reach.end = end.cloned().unwrap_or_default();
        let mut queue = origins.iter().copied().collect::<VecDeque<_>>();
        let mut read = BTreeSet::new();
        while let Some(index) = queue.pop_front() {
            if !read.insert(index) {
                continue;
            }
            reach.expand(index, evidence, filter)?;
            for hop in &reach.nodes[index].hops {
                reach.budget.charge(size_of::<usize>())?;
                queue.push_back(hop.to);
            }
        }
        for index in 0..reach.nodes.len() {
            let mut hops = std::mem::take(&mut reach.nodes[index].hops);
            let mut sorted = BTreeMap::new();
            for hop in hops.drain(..) {
                reach.budget.charge(std::mem::size_of::<VisitKey>())?;
                sorted.insert((reach.nodes[hop.to].visit.key(), hop.kind.clone()), hop);
            }
            reach.nodes[index].hops = sorted.into_values().collect();
        }
        let mut ordered = BTreeMap::new();
        for origin in origins.drain(..) {
            reach.budget.charge(size_of::<VisitKey>())?;
            ordered.insert(reach.nodes[origin].visit.key(), origin);
        }
        origins.extend(ordered.into_values());
        Ok(Self {
            reach,
            origins,
            incoming: filter.direction == TraversalDirection::In,
            open: end.is_none(),
        })
    }

    /// Addresses whose engine claims can contribute to these paths.
    pub fn inputs(&self) -> impl Iterator<Item = &SymbolAddress> {
        self.reach.nodes.iter().map(|node| &node.visit.symbol)
    }

    /// Returns a page in caller to callee order with the evidence of each hop.
    ///
    /// # Errors
    /// Returns a bound error when the walk ends before the page is full.
    pub fn page(
        self,
        limits: FlowWalkLimits,
        ends_at: Option<Instant>,
    ) -> Result<RankedFlows, SymbolUnavailableReason> {
        let reach = self.reach;
        let (flows, total) = list_flows(
            &reach,
            &self.origins,
            (!self.open).then_some(&reach.end),
            limits,
            ends_at,
        )?;
        let mut paths = Vec::new();
        for mut steps in flows {
            let mut claims = Vec::new();
            for pair in steps.windows(2) {
                let from = reach.index[&pair[0].visit.key()];
                let to = reach.index[&pair[1].visit.key()];
                let hop = reach.nodes[from]
                    .hops
                    .iter()
                    .find(|hop| hop.to == to && Some(&hop.kind) == pair[1].kind.as_ref())
                    .ok_or(SymbolUnavailableReason::Selection)?;
                for record in &hop.claims {
                    reach.budget.record(record)?;
                }
                claims.push(hop.claims.clone());
            }
            if self.incoming {
                steps.reverse();
                claims.reverse();
                let mut kind = None;
                for step in &mut steps {
                    std::mem::swap(&mut step.kind, &mut kind);
                }
            }
            paths.push(RankedFlow {
                steps,
                claims,
                score: 1.0,
            });
        }
        Ok(RankedFlows {
            paths,
            more: total.is_none_or(|total| total > limits.skip.saturating_add(limits.flows_max)),
            stopped: reach.stopped,
            covered: reach.covered,
        })
    }
}

/// Bounds of one reach.
#[derive(Clone, Copy, Debug)]
pub struct FlowReachLimits {
    /// Most hops from a start to a reported visit.
    pub depth_max: usize,
}

/// One hop of a reached path: the visits it joins in walk order, and the admitted claims it
/// followed.
#[derive(Clone, Debug, PartialEq)]
pub struct ReachedStep {
    /// The visit the hop leaves.
    pub from: OccurrenceTarget,
    /// The visit the hop arrives at.
    pub to: OccurrenceTarget,
    /// Exact kind of the followed claims.
    pub kind: ExactKind,
    /// The admitted claims of the physical occurrence that establish the hop.
    pub claims: Vec<StoredOccurrence>,
}

/// One visit a reach found, with the hops of its shortest path from a start.
#[derive(Clone, Debug, PartialEq)]
pub struct ReachedVisit {
    /// The reached visit.
    pub visit: OccurrenceTarget,
    /// Hops from a start to `visit`, at least one.
    pub path: Vec<ReachedStep>,
}

/// Visits reached from the starts within a depth, the branches stopped on the way, and what
/// interrupted the reach.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowReach {
    /// Reached visits other than the starts, nearest first, then in discovery order.
    pub reached: Vec<ReachedVisit>,
    /// Stopped branches, with every competing claim.
    pub stopped: Vec<StoppedOccurrence>,
    /// Whether the evidence of every read visit covered each use in its direction.
    pub covered: bool,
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
    starts: Vec<OccurrenceTarget>,
    evidence: &mut impl FlowEvidence,
    limits: FlowReachLimits,
    filter: &FlowFilter,
) -> Result<FlowReach, SymbolUnavailableReason> {
    let (mut reach, origins) = Reach::from_starts(starts);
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
        reach.expand(index, evidence, filter)?;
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
fn deferred(visit: &OccurrenceTarget, scopes: &[SourceAddress], record: &StoredOccurrence) -> bool {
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
    budget: &FlowBudget,
) -> Result<BTreeMap<(String, String), Vec<StoredOccurrence>>, SymbolUnavailableReason> {
    let mut occurrences = BTreeMap::<(String, String), Vec<StoredOccurrence>>::new();
    for record in records {
        budget.charge(0)?;
        let key = (
            record.source.without_range().to_string(),
            record.key.clone(),
        );
        occurrences.entry(key).or_default().push(record);
    }
    Ok(occurrences)
}

/// Outgoing hops from `visit` over its owned claims, one group per physical occurrence.
fn hops(
    visit: &OccurrenceTarget,
    claims: VisitClaims,
    filter: &FlowFilter,
    reach: &mut Reach,
) -> Result<Vec<Hop>, SymbolUnavailableReason> {
    let VisitClaims {
        records, scopes, ..
    } = claims;
    let owned = records.into_iter().filter(|record| {
        filter.follows(record) && visit.owns(record) && !deferred(visit, &scopes, record)
    });
    let mut hops = Vec::new();
    for claims in occurrences(owned, &reach.budget)?.into_values() {
        reach.budget.charge(0)?;
        if library_disagreement(&claims, &reach.end) {
            reach.stop(visit, claims);
            continue;
        }
        match established(&claims) {
            Ok(targets) => {
                for (kind, target) in targets {
                    let key = target.key();
                    let establishing = claims
                        .iter()
                        .filter(|claim| {
                            admitted(claim) && claim.kind == kind && claim.target.key() == key
                        })
                        .cloned()
                        .collect();
                    let to = reach.node(target);
                    hops.push(Hop {
                        kind,
                        to,
                        claims: establishing,
                    });
                }
            }
            Err(StopCause::NoEstablishedTarget) if names_end(&claims, &reach.end) => {
                for claim in claims {
                    hops.push(Hop {
                        kind: claim.kind.clone(),
                        to: reach.node(claim.target.clone()),
                        claims: vec![claim],
                    });
                }
            }
            Err(_) => reach.stop(visit, claims),
        }
    }
    sorted(hops, &reach.budget)
}

/// After library aliases have been joined, an engine cannot establish a different
/// declaration at the same use. Keep the competing claims in the stopped branch.
fn library_disagreement(claims: &[StoredOccurrence], end: &FlowEnd) -> bool {
    if claims.len() < 2 {
        return false;
    }
    let named = claims.iter().filter(|claim| {
        claim.provider == EdgeProvider::Static
            && claim.derivation == EdgeDerivation::Syntax
            && claim.target.source.is_none()
            && (claim.target.revision.is_some() || end.accepts_name(&claim.target))
            && claim.kinds.iter().any(|kind| {
                matches!(
                    kind,
                    EdgeKind::Calls | EdgeKind::References | EdgeKind::HasType
                )
            })
    });
    let mut resolved = claims.iter().filter(|claim| {
        claim.provider != EdgeProvider::Static && claim.derivation == EdgeDerivation::Resolution
    });
    let Some(first) = resolved.next() else {
        return false;
    };
    let mut named = named.peekable();
    if named.peek().is_none() {
        return false;
    }
    named.any(|claim| {
        claim.target.symbol != first.target.symbol
            || claim
                .target
                .revision
                .as_ref()
                .is_some_and(|revision| Some(revision) != first.target.revision.as_ref())
    }) || resolved.any(|claim| {
        claim.target.symbol != first.target.symbol || claim.target.revision != first.target.revision
    })
}

/// Whether every one of `claims`, those of one physical occurrence, names by syntax the same
/// address outside the project, and `end` accepts it by its name.
fn names_end(claims: &[StoredOccurrence], end: &FlowEnd) -> bool {
    let named = claims.first().map(|claim| &claim.target.symbol);
    claims.iter().all(|claim| {
        claim.derivation == EdgeDerivation::Syntax
            && named == Some(&claim.target.symbol)
            && end.accepts_name(&claim.target)
    })
}

/// Incoming hops to `visit`: from the owner of each physical occurrence whose established
/// targets include the visit. The owner stands in the innermost recorded scope around the use.
fn callers(
    visit: &OccurrenceTarget,
    claims: VisitClaims,
    filter: &FlowFilter,
    reach: &mut Reach,
) -> Result<Vec<Hop>, SymbolUnavailableReason> {
    let VisitClaims {
        records, scopes, ..
    } = claims;
    let followed = records.into_iter().filter(|record| filter.follows(record));
    let mut hops = Vec::new();
    for claims in occurrences(followed, &reach.budget)?.into_values() {
        reach.budget.charge(0)?;
        if !claims.iter().any(|record| visit.entered_by(record)) {
            continue;
        }
        match established(&claims) {
            Ok(targets)
                if targets
                    .iter()
                    .any(|(_, target)| target.key() == visit.key()) => {}
            Ok(_) => continue,
            Err(StopCause::NoEstablishedTarget) if names_end(&claims, &reach.end) => {}
            Err(_) => {
                reach.stop(visit, claims);
                continue;
            }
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
            let caller = OccurrenceTarget {
                revision: None,
                candidate: owner.candidate.clone(),
                symbol: owner.symbol.clone(),
                source: Some(owner.source.clone()),
                scope,
            };
            let to = reach.node(caller);
            hops.push(Hop {
                kind: record.kind.clone(),
                to,
                claims: vec![record.clone()],
            });
        }
    }
    sorted(hops, &reach.budget)
}

/// Hops in visit order, each distinct hop once with every claim that establishes it.
fn sorted(hops: Vec<Hop>, budget: &FlowBudget) -> Result<Vec<Hop>, SymbolUnavailableReason> {
    let mut groups = BTreeMap::<(usize, ExactKind), Vec<StoredOccurrence>>::new();
    for mut hop in hops {
        budget.charge(size_of::<Hop>())?;
        groups
            .entry((hop.to, hop.kind))
            .or_default()
            .append(&mut hop.claims);
    }
    groups
        .into_iter()
        .map(|((to, kind), claims)| {
            budget.charge(0)?;
            Ok(Hop { kind, to, claims })
        })
        .collect()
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

/// The established targets of one physical occurrence, or the cause that stops its branch.
///
/// Only admitted claims establish a target. Every original kind stays distinct. Each symbol address
/// agreeing providers name is an established dispatch target. The branch stops when no claim
/// is admitted, when providers name different targets, or when one symbol address has several
/// targets that differ in candidate, contribution or callable scope.
fn established<'a>(
    claims: impl IntoIterator<Item = &'a StoredOccurrence>,
) -> Result<Vec<(ExactKind, OccurrenceTarget)>, StopCause> {
    let mut providers = BTreeMap::<EdgeProvider, BTreeSet<VisitKey>>::new();
    let mut targets = BTreeMap::<TargetKey, (ExactKind, OccurrenceTarget)>::new();
    for claim in claims.into_iter().filter(|claim| admitted(claim)) {
        let visit = claim.target.clone();
        let key = (claim.kind.clone(), visit.key());
        providers
            .entry(claim.provider)
            .or_default()
            .insert(visit.key());
        targets.insert(key, (claim.kind.clone(), visit));
    }
    let mut agreed = providers.values();
    let first = agreed.next().ok_or(StopCause::NoEstablishedTarget)?;
    if agreed.any(|other| other != first) || competing_targets(targets.values()) {
        return Err(StopCause::SeveralTargets);
    }
    Ok(targets.into_values().collect())
}

type TargetKey = (ExactKind, VisitKey);

/// Whether two targets share a symbol address but differ in candidate, contribution or
/// callable scope.
fn competing_targets<'a>(targets: impl Iterator<Item = &'a (ExactKind, OccurrenceTarget)>) -> bool {
    let mut kept = BTreeMap::<&SymbolAddress, VisitKey>::new();
    targets.into_iter().any(|(_, visit)| {
        let key = visit.key();
        *kept.entry(&visit.symbol).or_insert_with(|| key.clone()) != key
    })
}

/// Most hops one flow walk may try. A walk past it answers the page it filled without a
/// total; a page it did not fill ends with [`SymbolUnavailableReason::ResultBound`].
pub const FLOW_STEPS_MAX: usize = 1 << 20;

/// Hops a flow walk tries between two reads of the clock.
const FLOW_STEPS_PER_CLOCK_READ: usize = 1 << 10;

/// A partial flow: the nodes it passed and the kinds of the hops between them.
#[derive(Clone)]
struct Partial {
    nodes: Vec<usize>,
    kinds: Vec<ExactKind>,
}

/// The one path a flow walk stands on: its nodes, the hop to try next at each of them, and
/// which nodes of the reach it holds.
struct Path {
    nodes: Vec<usize>,
    next: Vec<usize>,
    held: Vec<bool>,
}

impl Path {
    /// An empty path over a reach of `nodes` nodes.
    fn over(nodes: usize) -> Self {
        Self {
            nodes: Vec::new(),
            next: Vec::new(),
            held: vec![false; nodes],
        }
    }

    fn push(&mut self, node: usize) {
        self.nodes.push(node);
        self.next.push(0);
        self.held[node] = true;
    }

    /// Leaves the last node.
    fn pop(&mut self) {
        self.next.pop();
        if let Some(node) = self.nodes.pop() {
            self.held[node] = false;
        }
    }

    /// The next hop to try from the last node, or `None` when it has no other.
    fn take_hop<'reach>(&mut self, reach: &'reach Reach) -> Option<&'reach Hop> {
        let hop = reach.nodes[*self.nodes.last()?]
            .hops
            .get(*self.next.last()?)?;
        *self.next.last_mut()? += 1;
        Some(hop)
    }

    /// The steps of this path, its last taken hop included.
    fn steps(&self, reach: &Reach) -> Vec<WalkStep> {
        let start = self.nodes.first().map(|origin| WalkStep {
            visit: reach.nodes[*origin].visit.clone(),
            kind: None,
        });
        let taken = self
            .nodes
            .iter()
            .zip(&self.next)
            .filter_map(|(node, next)| {
                let hop = reach.nodes[*node].hops.get(next.checked_sub(1)?)?;
                Some(WalkStep {
                    visit: reach.nodes[hop.to].visit.clone(),
                    kind: Some(hop.kind.clone()),
                })
            });
        start.into_iter().chain(taken).collect()
    }
}

/// Lists one page, shortest first, and counts the flows of every page. Each pass walks the
/// flows of one length; the next pass takes the shortest length a flow cut in this one can
/// have, and the walk ends when a pass cut none.
///
/// The count is `None` when the walk reaches [`FLOW_STEPS_MAX`] or `ends_at` first.
fn list_flows(
    reach: &Reach,
    origins: &[usize],
    end: Option<&FlowEnd>,
    limits: FlowWalkLimits,
    ends_at: Option<Instant>,
) -> Result<(Vec<Vec<WalkStep>>, Option<usize>), SymbolUnavailableReason> {
    if limits.flows_max == 0 {
        return Err(SymbolUnavailableReason::Selection);
    }
    let distances = distances_to_end(reach, end)?;
    let mut path = Path::over(reach.nodes.len());
    let mut flows = Vec::new();
    let mut found = 0_usize;
    let mut steps = 0_usize;
    let mut length = Some(2_usize);
    while let Some(walked) = length {
        length = None;
        for origin in origins {
            path.push(*origin);
            while !path.nodes.is_empty() {
                let Some(hop) = path.take_hop(reach) else {
                    path.pop();
                    continue;
                };
                reach.budget.charge(0)?;
                steps += 1;
                let late = steps.is_multiple_of(FLOW_STEPS_PER_CLOCK_READ)
                    && ends_at.is_some_and(|ends_at| Instant::now() >= ends_at);
                if steps > FLOW_STEPS_MAX || late {
                    return if flows.len() == limits.flows_max {
                        Ok((flows, None))
                    } else {
                        Err(SymbolUnavailableReason::ResultBound)
                    };
                }
                let nodes = path.nodes.len() + 1;
                // An open path closes at its first repeated visit. It has the
                // same final hop as a tool walk to that repeated endpoint.
                if end.is_none() && path.held[hop.to] {
                    if nodes == walked {
                        found += 1;
                        if found > limits.skip && flows.len() < limits.flows_max {
                            reach
                                .budget
                                .charge(nodes.saturating_mul(std::mem::size_of::<WalkStep>()))?;
                            flows.push(path.steps(reach));
                        }
                    } else if nodes > walked {
                        length = length.into_iter().chain([nodes]).min();
                    }
                    continue;
                }
                match distances[hop.to] {
                    Some(0) if nodes == walked => {
                        found += 1;
                        if found > limits.skip && flows.len() < limits.flows_max {
                            reach
                                .budget
                                .charge(nodes.saturating_mul(std::mem::size_of::<WalkStep>()))?;
                            flows.push(path.steps(reach));
                        }
                    }
                    Some(distance) if distance > 0 && !path.held[hop.to] => {
                        let shortest = nodes + distance;
                        if shortest <= walked {
                            path.push(hop.to);
                        } else {
                            length = length.into_iter().chain([shortest]).min();
                        }
                    }
                    Some(_) | None => {}
                }
            }
        }
    }
    Ok((flows, Some(found)))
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

/// Fewest hops from each node to a visit `end` accepts, zero for an accepted one; `None`
/// where no path leads.
fn distances_to_end(
    reach: &Reach,
    end: Option<&FlowEnd>,
) -> Result<Vec<Option<usize>>, SymbolUnavailableReason> {
    reach.budget.charge(reach.nodes.len().saturating_mul(96))?;
    let mut callers = BTreeMap::<usize, Vec<usize>>::new();
    for (index, node) in reach.nodes.iter().enumerate() {
        for hop in &node.hops {
            reach.budget.charge(3 * std::mem::size_of::<usize>())?;
            callers.entry(hop.to).or_default().push(index);
        }
    }
    let mut distances = vec![None; reach.nodes.len()];
    let mut queue = VecDeque::new();
    for (index, node) in reach.nodes.iter().enumerate() {
        reach.budget.charge(0)?;
        if end.map_or_else(|| node.hops.is_empty(), |end| end.accepts(&node.visit)) {
            queue.push_back((index, 0));
        }
    }
    if end.is_none() {
        // Peel acyclic prefixes. Only a node that still has an incoming
        // edge can close a cycle. One more hop is a safe lower bound there.
        let mut incoming = vec![0usize; reach.nodes.len()];
        for (&node, from) in &callers {
            incoming[node] = from.len();
        }
        let mut roots = incoming
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| (n == 0).then_some(i))
            .collect::<Vec<_>>();
        while let Some(root) = roots.pop() {
            for hop in &reach.nodes[root].hops {
                reach.budget.charge(0)?;
                incoming[hop.to] -= 1;
                if incoming[hop.to] == 0 {
                    roots.push(hop.to);
                }
            }
        }
        for (index, count) in incoming.into_iter().enumerate() {
            if count != 0 && !reach.nodes[index].hops.is_empty() {
                queue.push_back((index, 1));
            }
        }
    }
    while let Some((index, distance)) = queue.pop_front() {
        reach.budget.charge(0)?;
        if distances[index].is_some() {
            continue;
        }
        distances[index] = Some(distance);
        for caller in callers.get(&index).into_iter().flatten() {
            reach.budget.charge(0)?;
            queue.push_back((*caller, distance + 1));
        }
    }
    Ok(distances)
}

#[cfg(test)]
mod tests;

mod ranked;
pub use ranked::{RankedFlow, RankedFlows, RankedSeed, RankedTraversal};
