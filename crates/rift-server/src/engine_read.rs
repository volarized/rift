//! Edge traversal through configured language engines: incoming references,
//! and outgoing calls through call hierarchy.

mod inventory;
pub use inventory::{
    EngineInventory, EngineInventoryAnswer, EngineInventoryFile, EngineInventoryScope,
    EngineInventorySelection, PackageEdge, ReferenceSites, infers_types,
};
use rift_protocol::index::StoredEdge;

use std::collections::{BTreeMap, BTreeSet};

use lsp_types::{CallHierarchyOutgoingCall, Location, Position, Range, Uri};
use rift_core::ProjectPath;
use rift_error::errors;
use rift_index::IndexedFile;
use rift_lsp::capabilities::PositionEncoding;
use rift_lsp::position::LineIndex;
use rift_lsp::session::EngineSession;
use rift_lsp::uri::TreeRoot;
use rift_protocol::edge_read::QueryOccurrence;
use rift_protocol::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, GraphHop, HopDirection,
    Language, ReadWarning, SearchParams, SearchParamsTarget, SearchTraversal, SourceAddress,
    SourceUnitSpan, Symbol, SymbolAddress, TextRange, TraversalDirection,
};
use rift_syntax::SyntaxSymbol;
use tokio::time::Instant;

use crate::callee::{
    CalleeDeclaration, CalleeFile, CalleeRoots, NamedCallee, PackageCallee, callee_file,
};
use crate::engine::{EnginePool, EngineSlot, EngineWalkDeadline, OutgoingAnswer, SessionFuture};
use crate::read::{ReadService, RiftError, symbol_fqdn};
use crate::traversal::{engine_kind, graph_bindings, reach_symbols, validate_traversal};

/// References and calls resolved from one published source revision.
#[derive(Debug, Default)]
pub struct EngineReferences {
    revision: Option<String>,
    incoming: BTreeMap<SymbolAddress, Vec<GraphHop>>,
    outgoing: BTreeMap<SymbolAddress, Vec<GraphHop>>,
    /// Callees in package files, each waiting for the global API to name its declaration.
    package_callees: Vec<PackageCallee>,
    /// The package declarations the global API named, each the end of an outgoing edge.
    package_declarations: BTreeMap<SymbolAddress, PackageDeclaration>,
    /// Edges to callees the walk could not name: under no root, answered by no
    /// declaration, or left unasked.
    dropped_callees: u64,
    /// Engines whose answer the walk took unconfirmed, quiet past `settle_delay`.
    unconfirmed: BTreeSet<String>,
    analysis_unavailable: Option<ReadWarning>,
    registry_unresolved: bool,
}

impl EngineReferences {
    /// Whether the engines contributed any traversal edges.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.incoming.values().all(Vec::is_empty) && self.outgoing.values().all(Vec::is_empty)
    }

    /// The warning this read carries when the engine tier contributed nothing it could
    /// stand behind. Absent when every consulted engine answered.
    #[must_use]
    pub fn analysis_unavailable(&self) -> Option<&ReadWarning> {
        self.analysis_unavailable.as_ref()
    }

    /// Every warning the engine tier adds to this read, in wire order: the dropped
    /// contribution, unresolved registry roots, the callees an outgoing walk dropped,
    /// then the engines it took unconfirmed. Empty when every consulted engine answered in full.
    #[must_use]
    pub fn warnings(&self) -> Vec<ReadWarning> {
        let mut warnings: Vec<ReadWarning> = self.analysis_unavailable.iter().cloned().collect();
        if self.registry_unresolved {
            warnings.push(ReadWarning::PackageContextDegraded {
                resolver: "cargo".to_owned(),
                reason: "Cargo cache source folders do not establish the registry endpoint; their callees are unavailable.".to_owned(),
            });
        }
        if self.dropped_callees > 0 {
            warnings.push(callees_dropped_warning(self.dropped_callees));
        }
        if !self.unconfirmed.is_empty() {
            warnings.push(readiness_unconfirmed_warning(&self.unconfirmed));
        }
        warnings
    }

    /// Drops every edge the engines contributed and records why.
    ///
    /// An engine answering about bytes the served revision does not carry holds an
    /// older view of the whole tree, not of one location, so the edges it already gave
    /// for this read are dropped with the rest. The indexed edges answer, and
    /// the warning names the analysis that is missing from them. What the dropped
    /// answers said about callees and readiness leaves with them.
    fn degrade(&mut self, warning: ReadWarning) {
        self.incoming.clear();
        self.outgoing.clear();
        self.package_callees.clear();
        self.package_declarations.clear();
        self.dropped_callees = 0;
        self.unconfirmed.clear();
        self.analysis_unavailable = Some(warning);
    }

    #[cfg(test)]
    pub(crate) fn from_incoming(incoming: BTreeMap<SymbolAddress, Vec<GraphHop>>) -> Self {
        Self {
            incoming,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn from_outgoing(outgoing: BTreeMap<SymbolAddress, Vec<GraphHop>>) -> Self {
        Self {
            outgoing,
            ..Self::default()
        }
    }

    /// The claims the engines made for this read, one row per providing engine at each
    /// physical occurrence, for the occurrence publication a walk reads.
    pub(crate) fn claims(&self) -> rift_index::ProviderClaims {
        let rows = self
            .incoming
            .values()
            .chain(self.outgoing.values())
            .flatten()
            .flat_map(|hop| {
                let edge = &hop.edge;
                edge.providers.iter().map(move |provider| StoredEdge {
                    from: edge.from.clone(),
                    kind: edge.kind.clone(),
                    kinds: edge.kinds.clone(),
                    to: edge.to.clone(),
                    occurrence: edge.occurrence.clone(),
                    target_source: edge.target_source.clone(),
                    target_revision: edge.target_revision.clone(),
                    provider: *provider,
                    derivation: edge.derivation,
                    confidence: edge.confidence,
                    producer: edge.producer.clone(),
                    extensions: edge.extensions.clone(),
                })
            })
            .collect();
        rift_index::ProviderClaims {
            refusals: BTreeSet::new(),
            rows,
            coverage: BTreeMap::new(),
            declared: Vec::new(),
        }
    }

    pub(crate) fn resolved(&self, symbol: &SymbolAddress) -> bool {
        self.incoming
            .keys()
            .chain(self.outgoing.keys())
            .any(|identity| identity.as_str() == symbol.as_str())
    }

    pub(crate) fn outgoing(&self, symbol: &SymbolAddress) -> &[GraphHop] {
        self.outgoing.get(symbol).map_or(&[], Vec::as_slice)
    }

    /// The callees the walk found in package files, in the order it met them, each
    /// waiting for [`Self::name_package_callees`] or [`Self::drop_package_callees`].
    #[must_use]
    pub fn package_callees(&self) -> &[PackageCallee] {
        &self.package_callees
    }

    /// Name only positions that must be read from the installation. Keep the others
    /// for the batch of published positions.
    pub fn name_installed_positions(
        &mut self,
        named: impl FnMut(&PackageCallee) -> Option<CalleeDeclaration>,
    ) {
        let (installed, published) = std::mem::take(&mut self.package_callees)
            .into_iter()
            .partition(PackageCallee::needs_installed_position);
        self.package_callees = installed;
        self.name_package_callees(named);
        self.package_callees = published;
    }

    /// Ends each waiting callee's edge at the declaration `named` answers for it, with its
    /// kind and the exact package that holds it, and counts the callees `named` answers
    /// nothing for as dropped.
    ///
    /// A caller keeps one edge per callee declaration, whatever the number of calls the
    /// engine named for it. The walk does not continue from a package declaration: the
    /// local index holds no declaration of it to ask an engine about.
    pub fn name_package_callees(
        &mut self,
        mut named: impl FnMut(&PackageCallee) -> Option<CalleeDeclaration>,
    ) {
        for callee in std::mem::take(&mut self.package_callees) {
            let answered = named(&callee).and_then(|declaration| {
                let held = PackageDeclaration {
                    symbol: callee.symbol(&declaration)?,
                    unit: callee.unit(&declaration.origin)?,
                };
                Some((declaration.id, held))
            });
            let Some((end, declaration)) = answered else {
                self.dropped_callees = self.dropped_callees.saturating_add(1);
                continue;
            };
            let edges = self.outgoing.entry(callee.caller().clone()).or_default();
            if !edges.iter().any(|edge| edge.edge.to == end) {
                edges.push(call_hop(
                    callee.caller(),
                    end.clone(),
                    callee.edge_provider(),
                ));
                edges.sort_by(|left, right| left.edge.to.cmp(&right.edge.to));
            }
            self.package_declarations.entry(end).or_insert(declaration);
        }
    }

    /// Counts every waiting callee as dropped: the global API is off or did not answer.
    pub fn drop_package_callees(&mut self) {
        let waiting = u64::try_from(self.package_callees.len()).unwrap_or(u64::MAX);
        self.dropped_callees = self.dropped_callees.saturating_add(waiting);
        self.package_callees.clear();
    }

    /// The package declaration an outgoing edge ends at, `None` for a project one.
    pub(crate) fn package_declaration(
        &self,
        symbol: &SymbolAddress,
    ) -> Option<&PackageDeclaration> {
        self.package_declarations.get(symbol)
    }

    pub(crate) fn validate_revision(&self, reads: &ReadService) -> Result<(), RiftError> {
        if self
            .revision
            .as_deref()
            .is_some_and(|revision| revision != reads.engine_revision())
        {
            return Err(
                rift_protocol::symbol_read::SymbolUnavailableReason::ReadFailed.read_error(
                    "engine references",
                    &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                        "source revision changed before search",
                    ),
                ),
            );
        }
        Ok(())
    }
}

/// A package declaration an outgoing edge ends at: the symbol its hit carries, and the
/// package file holding it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PackageDeclaration {
    pub(crate) symbol: Symbol,
    pub(crate) unit: SourceAddress,
}

/// Whether this search can request references from a configured language engine.
///
/// The indexed walk includes intermediate declarations that a depth-two traversal can
/// reach before its first engine request. No engine starts during this check.
///
/// # Errors
///
/// Returns the same request validation errors as the reference resolver.
pub fn uses_engine_references(
    reads: &ReadService,
    engines: &EnginePool,
    params: &SearchParams,
) -> Result<bool, RiftError> {
    reads.validate_engine_search(params)?;
    let Some((traversal, seed)) = reference_traversal(params) else {
        return Ok(false);
    };
    validate_traversal(traversal)?;
    reads.require_syntax(Some(seed), None)?;
    reachable_reference_source(reads, seed, traversal, |identity| {
        Ok(!reference_sources(reads, engines, identity)?.is_empty())
    })
}

fn reachable_reference_source(
    reads: &ReadService,
    seed: &SymbolAddress,
    traversal: &SearchTraversal,
    has_source: impl Fn(&SymbolAddress) -> Result<bool, RiftError>,
) -> Result<bool, RiftError> {
    if has_source(seed)? {
        return Ok(true);
    }
    if traversal.depth == 1 {
        return Ok(false);
    }
    let mut prior = traversal.clone();
    prior.depth -= 1;
    let discovered = reach_symbols(reads, seed, &prior, &EngineReferences::default())?.discovered;
    for (identity, _) in discovered {
        if has_source(&identity)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The traversal a configured engine may answer for, with the declaration it starts at:
/// references for an incoming walk, calls for an outgoing one. A walk riding beside
/// `change` names no `seed` and reaches no engine: the server refuses it before any engine
/// is asked.
fn reference_traversal(params: &SearchParams) -> Option<(&SearchTraversal, &SymbolAddress)> {
    let traversal = params.traversal.as_ref()?;
    let seed = traversal.seed.as_ref()?;
    let current = !crate::read::is_git_revision(params.revision.as_ref());
    let symbols = matches!(
        params.target,
        SearchParamsTarget::All | SearchParamsTarget::Symbol
    );
    let served =
        traversal.kinds.is_empty() || traversal.kinds.contains(&engine_kind(traversal.direction));
    (current && symbols && served).then_some((traversal, seed))
}

type ReferenceSource<'source> = (
    &'source EngineSlot,
    &'source IndexedFile,
    &'source SyntaxSymbol,
);

fn reference_sources<'source>(
    reads: &'source ReadService,
    engines: &'source EnginePool,
    identity: &SymbolAddress,
) -> Result<Vec<ReferenceSource<'source>>, RiftError> {
    Ok(edge_declarations(reads, identity)?
        .into_iter()
        .filter_map(|matched| {
            let slot = engines.engine_for(matched.file.syntax().language())?;
            Some((slot, matched.file, matched.symbol))
        })
        .collect())
}

/// Resolves incoming references or outgoing calls while retaining every indexed
/// edge.
///
/// Only current-tree symbol traversals that name no kind, or name the engine kind of
/// their direction, consult engines: `references` incoming, `calls` outgoing.
/// The traversal's requested depth selects the engine requests. Each
/// exchange uses the selected engine's retry and restart policy. The caller applies
/// its request deadline and validates the captured tree again before using the result.
/// Engines without references support leave the indexed answer unchanged.
///
/// An engine answering about bytes the served revision does not carry has its whole
/// contribution dropped: the result holds
/// the indexed edges and an `engine_analysis_unavailable` warning naming what is
/// missing. No such condition refuses the read, because no resend of the same request
/// clears it.
///
/// A walk waits for each engine's readiness until `deadline`, in either direction; a
/// wait spent before the engine reads ready drops the engine's contribution with an
/// `engine_analysis_unavailable` warning and keeps the session loading.
///
/// An outgoing walk addresses each callee's file through `roots`. A callee in a package
/// file waits in [`EngineReferences::package_callees`] for the global API to name its
/// declaration, and the walk does not continue from it.
///
/// # Errors
///
/// Returns invalid traversal or engine failure, and refuses an outgoing seed the ready
/// engine prepares no call hierarchy item at, naming the seed's kind.
///
/// # Cancel safety
///
/// Dropping the future keeps the selected session while it reads intact, and the next
/// exchange on it closes the document this walk left open; a session with a frame cut
/// part-written is discarded. No source file is written.
pub async fn resolve_engine_references(
    reads: &ReadService,
    engines: &EnginePool,
    params: &SearchParams,
    (deadline, roots): (Instant, &CalleeRoots),
) -> Result<EngineReferences, RiftError> {
    if !uses_engine_references(reads, engines, params)? {
        return Ok(EngineReferences::default());
    }
    let Some((traversal, seed)) = reference_traversal(params) else {
        return Ok(EngineReferences::default());
    };
    validate_traversal(traversal)?;
    let mut references = EngineReferences {
        revision: Some(reads.engine_revision().to_owned()),
        registry_unresolved: matches!(traversal.direction, TraversalDirection::Out)
            && roots.registry_unresolved(),
        ..EngineReferences::default()
    };
    let mut pending = vec![seed.clone()];
    let mut requested = BTreeSet::new();
    for depth in 0..traversal.depth {
        let extended = match traversal.direction {
            TraversalDirection::In => {
                Box::pin(extend_references(
                    reads,
                    engines,
                    &mut references,
                    pending,
                    &mut requested,
                    deadline,
                ))
                .await?
            }
            TraversalDirection::Out => {
                let walk = OutgoingWalk {
                    seed,
                    deadline,
                    roots,
                };
                Box::pin(extend_callees(
                    reads,
                    engines,
                    &mut references,
                    pending,
                    &mut requested,
                    walk,
                ))
                .await?
            }
        };
        if let Some(warning) = extended {
            references.degrade(warning);
            return Ok(references);
        }
        if depth + 1 == traversal.depth {
            break;
        }
        let mut step = traversal.clone();
        step.depth = depth + 1;
        pending = reach_symbols(reads, seed, &step, &references)?
            .discovered
            .into_iter()
            .map(|(symbol, _)| symbol)
            .collect();
    }
    Ok(references)
}

async fn extend_references(
    reads: &ReadService,
    engines: &EnginePool,
    references: &mut EngineReferences,
    pending: Vec<SymbolAddress>,
    requested: &mut BTreeSet<SymbolAddress>,
    deadline: Instant,
) -> Result<Option<ReadWarning>, RiftError> {
    for identity in pending {
        if !requested.insert(identity.clone()) {
            continue;
        }
        let resolved = Box::pin(resolve_symbol_references(
            reads, engines, &identity, deadline,
        ))
        .await?;
        let edges = match resolved {
            SymbolReferences::Resolved { edges, unconfirmed } => {
                references.unconfirmed.extend(unconfirmed);
                edges
            }
            SymbolReferences::NotServed => continue,
            SymbolReferences::Unmapped { language, detail } => {
                return Ok(Some(engine_analysis_warning(language, detail)));
            }
        };
        references.incoming.insert(identity, edges);
    }
    if !references.unconfirmed.is_empty() {
        rift_tracing::info!(
            component = "engine",
            unconfirmed = ?references.unconfirmed,
            "incoming walk took unconfirmed answers"
        );
    }
    Ok(None)
}

/// What one seed's engine request contributed to a traversal.
enum SymbolReferences {
    /// The edges the engine resolved, possibly none, and the seed's language.
    Resolved {
        /// Incoming edges the engine named, mapped into the served tree.
        edges: Vec<GraphHop>,
        /// Engines whose answers the read took unconfirmed.
        unconfirmed: BTreeSet<String>,
    },
    /// No engine serves this seed, or the one that does advertises no references
    /// capability. The indexed answer stands unchanged, and carries no warning: the
    /// caller asked for edges, not for an engine.
    NotServed,
    /// The engine answered about bytes the served revision does not carry, so nothing it
    /// said maps into the tree this read serves.
    Unmapped {
        /// The seed declaration's language, the one whose engine answered.
        language: Language,
        /// What did not fit the served bytes.
        detail: String,
    },
}

/// The warning a read carries once the engine tier's contribution is dropped.
fn engine_analysis_warning(language: Language, detail: impl Into<String>) -> ReadWarning {
    ReadWarning::EngineAnalysisUnavailable {
        language: Some(language),
        detail: detail.into(),
    }
}

/// The warning an outgoing walk carries for the edges it dropped at callees it named no
/// declaration for.
fn callees_dropped_warning(callees: u64) -> ReadWarning {
    ReadWarning::CalleesDropped {
        callees,
        detail: "the language engine named callees outside the project and every installed \
                 package, or at a position the global index answered no declaration at, so \
                 the walk carries no edge to them"
            .to_owned(),
    }
}

/// The warning a walk carries when it took an answer from engines whose readiness was
/// unconfirmed, naming them.
fn readiness_unconfirmed_warning(processes: &BTreeSet<String>) -> ReadWarning {
    let named = processes
        .iter()
        .map(|process| format!("`{process}`"))
        .collect::<Vec<_>>()
        .join(", ");
    ReadWarning::EngineReadinessUnconfirmed {
        processes: processes.iter().cloned().collect(),
        detail: format!(
            "the walk took answers from {named} without progress evidence that the engine \
             had settled: it announced no work since it started or was last told of a \
             changed file, and stayed quiet past `settle_delay`"
        ),
    }
}

/// One outgoing edge per callee id.
///
/// Engine items that map to one declaration merge, so the walk reaches each
/// callee once. The embedded ty engine answers each overload stub of a
/// callee as its own item (`max` six times from `builtins.pyi`), and each
/// overload is its own declaration (`max`, `max~1`, and on), so overloads
/// stay apart. A call of the seed to itself draws no edge, as an incoming
/// reference from inside the seed draws none.
fn callee_hops(
    seed: &SymbolAddress,
    callees: impl IntoIterator<Item = SymbolAddress>,
    provider: EdgeProvider,
    mut corroborated: BTreeMap<SymbolAddress, SourceUnitSpan>,
) -> Vec<GraphHop> {
    callees
        .into_iter()
        .filter(|callee| callee != seed)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|callee| {
            let occurrence = corroborated.remove(&callee);
            let mut hop = call_hop(seed, callee, provider);
            hop.edge.occurrence = occurrence;
            hop
        })
        .collect()
}

/// The outgoing edge from `from` to the declaration `to` it calls.
fn call_hop(from: &SymbolAddress, to: SymbolAddress, provider: EdgeProvider) -> GraphHop {
    GraphHop {
        edge: graph_edge(from, to, EdgeKind::Calls, None, provider).into(),
        direction: HopDirection::Out,
    }
}

/// Where one outgoing walk stands: the seed a refusal names, the instant each engine's
/// readiness wait ends, and the package roots its callees' files are addressed through.
#[derive(Clone, Copy)]
struct OutgoingWalk<'walk> {
    seed: &'walk SymbolAddress,
    deadline: Instant,
    roots: &'walk CalleeRoots,
}

async fn extend_callees(
    reads: &ReadService,
    engines: &EnginePool,
    references: &mut EngineReferences,
    pending: Vec<SymbolAddress>,
    requested: &mut BTreeSet<SymbolAddress>,
    walk: OutgoingWalk<'_>,
) -> Result<Option<ReadWarning>, RiftError> {
    for identity in pending {
        if !requested.insert(identity.clone()) {
            continue;
        }
        let resolved = resolve_symbol_callees(reads, engines, &identity, walk).await?;
        let (edges, held) = match resolved {
            SymbolCallees::Resolved {
                edges,
                held,
                dropped,
                unconfirmed,
            } => {
                references.dropped_callees = references.dropped_callees.saturating_add(dropped);
                references.unconfirmed.extend(unconfirmed);
                (edges, held)
            }
            SymbolCallees::NotServed => continue,
            SymbolCallees::Unprepared { kind } if identity == *walk.seed => {
                return errors::server::read_unsupported()
                    .capability(format!(
                        "outgoing traversal from a declaration of kind `{kind}` (the language \
                     engine prepares no call hierarchy item at the seed)"
                    ))
                    .fail();
            }
            SymbolCallees::Unprepared { .. } => {
                references.outgoing.insert(identity, Vec::new());
                continue;
            }
            SymbolCallees::Unmapped { language, detail } => {
                return Ok(Some(engine_analysis_warning(language, detail)));
            }
        };
        references.outgoing.insert(identity, edges);
        references.package_callees.extend(held);
    }
    if !references.unconfirmed.is_empty() || references.dropped_callees > 0 {
        rift_tracing::info!(
            component = "engine",
            unconfirmed = ?references.unconfirmed,
            dropped_callees = references.dropped_callees,
            "outgoing walk took unconfirmed answers or dropped callees outside every root"
        );
    }
    Ok(None)
}

/// What one symbol's outgoing calls contributed to a walk.
enum SymbolCallees {
    /// The callees the engine named inside this tree and in package files, and the count
    /// it named under no root.
    Resolved {
        /// Mapped calls retaining each report's provider and occurrence evidence.
        edges: Vec<GraphHop>,
        /// Callees in package files, waiting for the global API to name them.
        held: Vec<PackageCallee>,
        /// Callees under no root, or outside every declaration of a project file.
        dropped: u64,
        /// Engines whose answers the walk took unconfirmed.
        unconfirmed: BTreeSet<String>,
    },
    /// No engine serves this declaration, or the one that does advertises no call
    /// hierarchy.
    NotServed,
    /// The ready engine prepared no call hierarchy item at the declaration.
    Unprepared {
        /// The declaration's kind, which a refused seed names.
        kind: &'static str,
    },
    /// The engine answered about bytes the served revision does not carry.
    Unmapped {
        /// The declaration's language, the one whose engine answered.
        language: Language,
        /// What did not fit the served bytes.
        detail: String,
    },
}

async fn resolve_symbol_callees(
    reads: &ReadService,
    engines: &EnginePool,
    identity: &SymbolAddress,
    walk: OutgoingWalk<'_>,
) -> Result<SymbolCallees, RiftError> {
    let mut edges = Vec::new();
    let mut held = Vec::new();
    let mut dropped = 0_u64;
    let mut unconfirmed = BTreeSet::new();
    let mut served = false;
    let mut unprepared = None;
    for source in reference_sources(reads, engines, identity)? {
        match Box::pin(resolve_binding_callees(reads, identity, source, walk)).await? {
            SymbolCallees::Resolved {
                edges: calls,
                held: packages,
                dropped: missing,
                unconfirmed: processes,
            } => {
                served = true;
                edges.extend(calls);
                held.extend(packages);
                dropped = dropped.saturating_add(missing);
                unconfirmed.extend(processes);
            }
            SymbolCallees::NotServed => {}
            SymbolCallees::Unprepared { kind } => unprepared = Some(kind),
            failure @ SymbolCallees::Unmapped { .. } => return Ok(failure),
        }
    }
    if served {
        deduplicate_engine_hops(&mut edges);
        held.sort_by_key(|callee| {
            (
                callee.caller().clone(),
                callee.path().clone(),
                callee.position().line,
                callee.position().character,
            )
        });
        held.dedup();
        Ok(SymbolCallees::Resolved {
            edges,
            held,
            dropped,
            unconfirmed,
        })
    } else if let Some(kind) = unprepared {
        Ok(SymbolCallees::Unprepared { kind })
    } else {
        Ok(SymbolCallees::NotServed)
    }
}

async fn resolve_binding_callees(
    reads: &ReadService,
    identity: &SymbolAddress,
    (slot, file, symbol): ReferenceSource<'_>,
    walk: OutgoingWalk<'_>,
) -> Result<SymbolCallees, RiftError> {
    let language = file.syntax().language().clone();
    let target = ReferenceTarget::new(slot.workspace_root(), reads.index().root(), file, symbol)?;
    let answered = Box::pin(calls_on_engine(
        slot,
        &target,
        TraversalDirection::Out,
        false,
        walk.deadline,
    ))
    .await;
    let (report, unconfirmed) = match answered {
        Ok(OutgoingAnswer::Ready(report)) => (report, None),
        Ok(OutgoingAnswer::Unconfirmed(report)) => (report, Some(slot.name().to_owned())),
        Ok(OutgoingAnswer::Unprepared) => {
            return Ok(SymbolCallees::Unprepared { kind: symbol.kind });
        }
        Err(error) if error.slug() == errors::lsp::engine_capability_absent::SLUG => {
            return Ok(SymbolCallees::NotServed);
        }
        Err(error) => return error.fail(),
    };
    let trees = [slot.workspace_root(), reads.index().root()];
    match map_callees(
        reads,
        report,
        identity,
        (walk.roots, &trees),
        slot.edge_provider(),
        Some(file),
    ) {
        Ok(MappedCallees {
            callees,
            corroborated,
            held,
            dropped,
        }) => Ok(SymbolCallees::Resolved {
            edges: callee_hops(identity, callees, slot.edge_provider(), corroborated),
            held,
            dropped,
            unconfirmed: unconfirmed.into_iter().collect(),
        }),
        Err(error) if error.slug() == errors::server::read_engine_answer::SLUG => {
            Ok(SymbolCallees::Unmapped {
                language,
                detail: error.detail(),
            })
        }
        Err(error) => error.fail(),
    }
}

/// Where the file an engine was asked about can lie: below the workspace root the engine was
/// started with, or below that root with its symbolic links resolved.
#[derive(Clone, Debug)]
struct EngineFile {
    path: ProjectPath,
    roots: [TreeRoot; 2],
}

impl EngineFile {
    /// Whether `uri` names this file. Engines spell one address in several ways: a
    /// percent-encoded `@` or `(`, or a drive letter in lower case. The decoded project paths
    /// are compared, so an address outside both roots names no file.
    fn is_named_by(&self, uri: &Uri) -> bool {
        self.roots.iter().any(|root| {
            root.project_path(uri)
                .is_ok_and(|named| named.stored_name() == self.path.stored_name())
        })
    }

    /// Whether `uri` names no file of the project.
    fn is_outside(&self, uri: &Uri) -> bool {
        self.roots
            .iter()
            .all(|root| root.project_path(uri).is_err())
    }

    /// Logs that `declarations` of this file have no edges of `operation` from the engine,
    /// which prepared items at addresses outside the project alone, such as `uri`.
    fn warn_of_unplaced_items(&self, operation: &str, declarations: usize, uri: &Uri) {
        rift_tracing::warn!(
            component = "engine",
            operation,
            path = %self.path,
            declarations,
            uri = uri.as_str(),
            "engine prepared declarations at addresses outside the project"
        );
    }
}

/// Every callee one outgoing calls answer named.
struct CalleeReport {
    calls: Vec<CallHierarchyOutgoingCall>,
    encoding: PositionEncoding,
}

async fn calls_on_engine(
    slot: &EngineSlot,
    target: &ReferenceTarget,
    direction: TraversalDirection,
    exact_seed: bool,
    deadline: Instant,
) -> Result<OutgoingAnswer<CalleeReport>, RiftError> {
    let target_file = target.file.clone();
    let utf8 = target.utf8;
    let utf16 = target.utf16;
    slot.request_outgoing(
        target.opening(),
        move |session: &mut EngineSession| {
            let file = target_file.clone();
            Box::pin(async move {
                let encoding = session.capabilities().position_encoding;
                let position = match encoding {
                    PositionEncoding::Utf8 => utf8,
                    PositionEncoding::Utf16 => utf16,
                };
                let items = session.prepare_call_hierarchy(&file.path, position).await?;
                let Some(first) = items.first() else {
                    return Ok(None);
                };
                if items.iter().all(|item| file.is_outside(&item.uri)) {
                    file.warn_of_unplaced_items("callHierarchy", 1, &first.uri);
                }
                let mut calls = Vec::new();
                let mut exact_caller = true;
                for item in items {
                    let selected = file.is_named_by(&item.uri)
                        && item.selection_range.start <= position
                        && position < item.selection_range.end;
                    if exact_seed && !selected {
                        return Err(graph_call_coverage());
                    }
                    exact_caller &= selected;
                    match direction {
                        TraversalDirection::Out => {
                            calls.extend(session.outgoing_calls(item).await?);
                        }
                        TraversalDirection::In => {
                            calls.extend(edge_incoming_calls(session, item).await?);
                        }
                    }
                }
                // The call walk can use neighbors from a prepared item outside the
                // selected declaration. Its ranges cannot verify occurrences in this file.
                if !exact_caller {
                    for call in &mut calls {
                        call.from_ranges.clear();
                    }
                }
                Ok(Some(CalleeReport { calls, encoding }))
            })
        },
        target.closing(),
        deadline,
    )
    .await
    .map_err(|error| slot.request_failure(&target.language, error))
}

async fn edge_incoming_calls(
    session: &mut EngineSession,
    item: lsp_types::CallHierarchyItem,
) -> Result<Vec<CallHierarchyOutgoingCall>, RiftError> {
    let incoming = session.incoming_calls(item.clone()).await?;
    let mut calls = Vec::new();
    for call in incoming {
        let outgoing = session.outgoing_calls(call.from.clone()).await?;
        let matching = outgoing
            .iter()
            .filter(|outgoing| edge_same_callee(&item, &outgoing.to))
            .collect::<Vec<_>>();
        if matching.is_empty() {
            continue;
        }
        let incoming_unlocated = call.from_ranges.is_empty();
        let outgoing_unlocated = matching
            .iter()
            .any(|outgoing| outgoing.from_ranges.is_empty());
        let ranges: Vec<_> = call
            .from_ranges
            .into_iter()
            .filter(|incoming| {
                outgoing_unlocated
                    || matching.iter().any(|outgoing| {
                        outgoing
                            .from_ranges
                            .iter()
                            .any(|outgoing| edge_call_ranges_overlap(incoming, outgoing))
                    })
            })
            .collect();
        if incoming_unlocated || !ranges.is_empty() {
            calls.push(CallHierarchyOutgoingCall {
                to: call.from,
                from_ranges: ranges,
            });
        }
    }
    Ok(calls)
}

fn edge_same_callee(
    left: &lsp_types::CallHierarchyItem,
    right: &lsp_types::CallHierarchyItem,
) -> bool {
    left.uri == right.uri && left.selection_range == right.selection_range
}

fn edge_call_ranges_overlap(left: &Range, right: &Range) -> bool {
    left.start < right.end && right.start < left.end
}

/// What one outgoing calls answer maps to.
struct MappedCallees {
    /// The project declarations holding each callee's name, one per call.
    callees: Vec<SymbolAddress>,
    corroborated: BTreeMap<SymbolAddress, SourceUnitSpan>,
    /// The callees in package files, one per call.
    held: Vec<PackageCallee>,
    /// The callees under no root, or outside every declaration of a project file.
    dropped: u64,
}

/// Maps each callee the engine named: a project file's callee to the declaration holding
/// its name, and a package file's callee, or a typeshed stub's, to the position the global
/// API names its declaration at. A callee under no root, or outside every declaration of
/// its project file, is counted.
fn map_callees(
    reads: &ReadService,
    report: CalleeReport,
    caller: &SymbolAddress,
    (roots, trees): (&CalleeRoots, &[&std::path::Path]),
    provider: EdgeProvider,
    caller_file: Option<&IndexedFile>,
) -> Result<MappedCallees, RiftError> {
    let calls = report.calls;
    let mut mapped = MappedCallees {
        callees: Vec::new(),
        corroborated: BTreeMap::new(),
        held: Vec::new(),
        dropped: 0,
    };
    let mut observations = caller_file.map(|file| WalkCallSites::new(file, report.encoding));
    for call in &calls {
        let item = &call.to;
        let named = NamedCallee {
            provider,
            uri: &item.uri,
            name: &item.name,
            position: item.selection_range.start,
            encoding: report.encoding,
        };
        let file = callee_file(roots, trees, caller, named).map_err(|error| {
            errors::server::read_task()
                .operation("callee URI conversion")
                .detail(error.detail())
                .error()
        })?;
        let declaration = match file {
            CalleeFile::Project(path) => project_declaration(
                reads,
                &path,
                (item.selection_range, report.encoding),
                "engine calls",
            )?,
            CalleeFile::Package(held) => {
                if let Some(sites) = &mut observations {
                    sites.record(&call.from_ranges, None);
                }
                mapped.held.push(held);
                continue;
            }
            CalleeFile::Unaddressed => None,
        };
        if let Some(sites) = &mut observations {
            sites.record(&call.from_ranges, declaration.as_ref());
        }
        match declaration {
            Some(declaration) => mapped.callees.push(declaration),
            None => mapped.dropped += 1,
        }
    }
    if let Some(sites) = observations {
        mapped.corroborated =
            sites.corroborate(&reads.edges_at(caller, TraversalDirection::Out)?.list());
    }
    Ok(mapped)
}

/// Location evidence from one prepared caller, independent of traversal reachability.
struct WalkCallSites<'source> {
    file: &'source IndexedFile,
    text: &'source str,
    index: Option<LineIndex<'source>>,
    unit: SourceAddress,
    encoding: PositionEncoding,
    invalid: bool,
    targets: BTreeMap<(u64, u64), Option<SymbolAddress>>,
}

impl<'source> WalkCallSites<'source> {
    fn new(file: &'source IndexedFile, encoding: PositionEncoding) -> Self {
        Self {
            file,
            text: file.source(),
            index: None,
            unit: crate::read::file_id(file.path()),
            encoding,
            invalid: false,
            targets: BTreeMap::new(),
        }
    }

    fn record(&mut self, ranges: &[Range], target: Option<&SymbolAddress>) {
        if ranges.is_empty() {
            return;
        }
        let index = self.index.get_or_insert_with(|| LineIndex::new(self.text));
        for range in ranges {
            let (Ok(start), Ok(end)) = (
                index.byte_offset(self.encoding, range.start),
                index.byte_offset(self.encoding, range.end),
            ) else {
                self.invalid = true;
                return;
            };
            if start >= end {
                continue;
            }
            // Repeated reports of the same target agree. A different or unresolved
            // target at these bytes cannot independently verify a stored attribution.
            self.targets
                .entry((start as u64, end as u64))
                .and_modify(|prior| {
                    if prior.as_ref() != target {
                        *prior = None;
                    }
                })
                .or_insert_with(|| target.cloned());
        }
    }

    fn corroborate(
        self,
        outgoing: &[&crate::read::CapturedEdge],
    ) -> BTreeMap<SymbolAddress, SourceUnitSpan> {
        let mut corroborated = BTreeMap::new();
        if self.invalid || self.targets.is_empty() {
            return corroborated;
        }
        let mut seen = BTreeSet::new();
        // The walk uses the first stored edge of this kind for a neighbor.
        for edge in outgoing {
            if edge.kind() != EdgeKind::Calls || !seen.insert(edge.to()) {
                continue;
            }
            let span = edge.occurrence();
            let (start, end) = (span.range().start(), span.range().end());
            if self
                .targets
                .get(&(start, end))
                .and_then(Option::as_ref)
                .is_some_and(|target| target.as_str() == edge.to().as_str())
                && span.unit().to_string() == self.unit.as_str()
            {
                corroborated.insert(
                    SymbolAddress::parse(edge.to().as_str()).expect("canonical symbol FQDN"),
                    SourceUnitSpan {
                        unit: self.unit.clone(),
                        range: self.file.original_range(TextRange { start, end }),
                    },
                );
            }
        }
        corroborated
    }
}

mod call_evidence;
mod heritage_edges;

use call_evidence::CapturedCalls;

/// Calls established for one selected local declaration.
#[derive(Clone, Debug, Default)]
pub struct GraphCalls {
    /// Canonical neighbors in the current tree.
    pub local: Vec<(SymbolAddress, Vec<SourceUnitSpan>)>,
    /// Original edges with their analysis and physical occurrences.
    pub edges: Vec<StoredEdge>,
    /// Outgoing targets in admitted dependency sources, awaiting exact identity resolution.
    pub packages: Vec<(PackageCallee, Vec<SourceUnitSpan>)>,
    /// Whether static capture or a configured engine covered the requested direction.
    pub complete: bool,
    /// Original observations linked to a captured authored call site.
    pub corroboration: Vec<CallCorroboration>,
    /// Typed warnings from the engine edge read.
    pub edge_warnings: Vec<ReadWarning>,
}

fn original_span(reads: &ReadService, span: &mut SourceUnitSpan) {
    if let Some(path) = span
        .unit
        .local_path()
        .and_then(|path| ProjectPath::new(path).ok())
        && let Some(file) = reads.index().file(&path)
    {
        span.range = file.original_range(span.range.clone());
    }
}

fn original_edges(reads: &ReadService, edges: &mut [StoredEdge]) {
    for edge in edges {
        for span in [&mut edge.occurrence, &mut edge.target_source]
            .into_iter()
            .flatten()
        {
            original_span(reads, span);
        }
    }
}

impl GraphReferences {
    fn original_ranges(&mut self, reads: &ReadService) {
        original_edges(reads, &mut self.edges);
        for row in &mut self.occurrences {
            original_span(reads, &mut row.source);
            if let Some(span) = &mut row.target_source {
                original_span(reads, span);
            }
        }
    }
}

impl GraphCalls {
    fn original_ranges(&mut self, reads: &ReadService) {
        original_edges(reads, &mut self.edges);
        for spans in self
            .local
            .iter_mut()
            .map(|(_, sites)| sites)
            .chain(self.packages.iter_mut().map(|(_, sites)| sites))
        {
            for span in spans {
                original_span(reads, span);
            }
        }
        for row in &mut self.corroboration {
            let mut token = SourceUnitSpan {
                unit: row.authored.unit.clone(),
                range: row.callee.clone(),
            };
            original_span(reads, &mut token);
            row.callee = token.range;
            original_span(reads, &mut row.authored);
            original_span(reads, &mut row.observed);
        }
    }

    /// Number of retained call targets, occurrences, and observations.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.local
            .iter()
            .map(|(_, ranges)| ranges.len().saturating_add(1))
            .chain(
                self.packages
                    .iter()
                    .map(|(_, ranges)| ranges.len().saturating_add(1)),
            )
            .fold(self.corroboration.len(), usize::saturating_add)
    }

    /// Adds calls and keeps both answers' coverage and observations.
    pub fn merge(&mut self, other: Self) {
        self.complete &= other.complete;
        self.edges.extend(other.edges);
        self.local.extend(other.local);
        self.packages.extend(other.packages);
        self.corroboration.extend(other.corroboration);
        self.edge_warnings.extend(other.edge_warnings);
    }

    /// Names a package call with the analysis that produced it.
    ///
    /// # Panics
    /// Panics if an established symbol has a noncanonical FQDN.
    pub fn name_package_call(
        &mut self,
        callee: &PackageCallee,
        target: SymbolAddress,
        occurrences: Vec<SourceUnitSpan>,
        (contribution, revision): (
            Option<SourceUnitSpan>,
            Option<rift_protocol::revision::Revision>,
        ),
    ) {
        let seed = SymbolAddress::parse(callee.caller().as_str()).expect("canonical symbol FQDN");
        let before = self.edges.len();
        self.push_local(
            &seed,
            target,
            occurrences,
            TraversalDirection::Out,
            callee.edge_provider(),
        );
        for edge in &mut self.edges[before..] {
            edge.target_source.clone_from(&contribution);
            edge.target_revision.clone_from(&revision);
        }
    }

    fn push_local(
        &mut self,
        seed: &SymbolAddress,
        neighbor: SymbolAddress,
        occurrences: Vec<SourceUnitSpan>,
        direction: TraversalDirection,
        provider: EdgeProvider,
    ) {
        let (from, to) = match direction {
            TraversalDirection::Out => (seed, &neighbor),
            TraversalDirection::In => (&neighbor, seed),
        };
        if occurrences.is_empty() {
            self.edges.push(graph_edge(
                from,
                to.clone(),
                EdgeKind::Calls,
                None,
                provider,
            ));
        } else {
            self.edges.extend(occurrences.iter().map(|span| {
                graph_edge(
                    from,
                    to.clone(),
                    EdgeKind::Calls,
                    Some(span.clone()),
                    provider,
                )
            }));
        }
        self.local.push((neighbor, occurrences));
    }
}

fn graph_edge(
    from: &SymbolAddress,
    to: SymbolAddress,
    kind: EdgeKind,
    occurrence: Option<SourceUnitSpan>,
    provider: EdgeProvider,
) -> StoredEdge {
    StoredEdge {
        target_source: None,
        target_revision: None,
        from: from.clone(),
        to,
        kind: ExactKind(kind.as_ref().to_owned()),
        kinds: vec![kind],
        occurrence,
        provider,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
        producer: None,
        extensions: Extensions::default(),
    }
}

/// An engine's original destination before projection into canonical adjacency.
#[derive(Clone, Debug, PartialEq)]
pub enum CallDestination {
    /// Canonical local declaration.
    Local(SymbolAddress),
    /// Address in an admitted dependency's source.
    Dependency(Box<PackageCallee>),
}

/// Provider that supplied an independently observed call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallProvider {
    /// Configured language engine.
    Engine,
    /// A configured engine's incoming references at the authored callee.
    EngineReferences,
    /// Language-specific extractor.
    Extractor,
}

/// Independent call evidence attached to the same authored site.
#[derive(Clone, Debug)]
pub struct CallCorroboration {
    /// Invocation span supplied by static resolution.
    pub authored: SourceUnitSpan,
    /// Authored callee selection, excluding invocation arguments.
    pub callee: TextRange,
    /// Original engine span.
    pub observed: SourceUnitSpan,
    /// Target selected by static resolution.
    pub static_target: SymbolAddress,
    /// Original engine target.
    pub engine_target: CallDestination,
    /// Origin of the observation combined with the static call.
    pub provider: CallProvider,
    /// Whether the evidence establishes the same target.
    pub agrees: bool,
}

/// Reads every adjacent call and its physical call sites in the selected direction.
///
/// # Errors
/// Refuses missing readiness, an unaddressed callee, or work outside the accepted bounds.
pub async fn graph_calls(
    reads: &ReadService,
    engines: &EnginePool,
    roots: &CalleeRoots,
    seed: &SymbolAddress,
    direction: TraversalDirection,
    deadline: Instant,
) -> Result<GraphCalls, RiftError> {
    reads.require_syntax(Some(seed), None)?;
    let unavailable = graph_call_coverage;
    let identity = SymbolAddress::parse(seed.as_str()).map_err(|_| unavailable())?;
    let declarations = edge_declarations(reads, &identity)?;
    if declarations.is_empty() {
        return Err(unavailable());
    }
    if direction == TraversalDirection::Out
        && declarations.iter().any(|declaration| {
            engines
                .engine_for(declaration.file.syntax().language())
                .is_some()
        })
    {
        return Box::pin(inventory::outgoing_calls(
            reads, engines, roots, seed, deadline,
        ))
        .await;
    }
    let static_calls = CapturedCalls::read(reads, &identity, direction)?;
    let mut combined = GraphCalls {
        complete: true,
        ..GraphCalls::default()
    };
    let mut observed = false;
    for declaration in declarations {
        let answer = Box::pin(graph_calls_for_declaration(
            reads,
            engines,
            roots,
            &identity,
            declaration,
            direction,
            deadline,
        ))
        .await?;
        let Some(answer) = answer else {
            combined.complete &= static_calls.is_complete();
            continue;
        };
        observed = true;
        combined.complete &= answer.complete;
        combined.edges.extend(answer.edges);
        combined.local.extend(answer.local);
        combined.packages.extend(answer.packages);
        combined.edge_warnings.extend(answer.edge_warnings);
        combined.corroboration.extend(answer.corroboration);
    }
    let answer = if observed {
        static_calls.combine(combined)
    } else {
        static_calls.answer().ok_or_else(unavailable)?
    };
    let mut answer = if direction == TraversalDirection::Out {
        Box::pin(call_evidence::confirm_reference_sites(
            reads,
            engines,
            seed,
            answer,
            &mut call_evidence::TargetReferences::default(),
            deadline,
        ))
        .await
    } else {
        answer
    };
    answer.original_ranges(reads);
    Ok(answer)
}

async fn graph_calls_for_declaration(
    reads: &ReadService,
    engines: &EnginePool,
    roots: &CalleeRoots,
    identity: &SymbolAddress,
    declaration: rift_index::SymbolMatch<'_>,
    direction: TraversalDirection,
    deadline: Instant,
) -> Result<Option<GraphCalls>, RiftError> {
    let file = declaration.file;
    let Some(slot) = engines.engine_for(file.syntax().language()) else {
        return Ok(None);
    };
    let request = ReferenceTarget::new(
        slot.workspace_root(),
        reads.index().root(),
        file,
        declaration.symbol,
    )?;
    let answered = match Box::pin(calls_on_engine(slot, &request, direction, true, deadline)).await
    {
        Ok(answered) => answered,
        Err(error)
            if graph_engine_method_missing(&error)
                || error.slug() == errors::server::search_coverage_unavailable::SLUG =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let (report, edge_warning) = match answered {
        OutgoingAnswer::Ready(report) => (report, None),
        OutgoingAnswer::Unconfirmed(report) => (
            report,
            Some(readiness_unconfirmed_warning(&BTreeSet::from([slot
                .name()
                .to_owned()]))),
        ),
        OutgoingAnswer::Unprepared => return Ok(None),
    };
    let engine = map_graph_calls(
        reads,
        roots,
        identity,
        report,
        &CallGraphSource {
            provider: slot.edge_provider(),
            trees: [slot.workspace_root(), reads.index().root()],
            source: file.source(),
            unit: crate::read::file_id(file.path()),
            direction,
            seed_contribution: Some(symbol_contribution(file, declaration.symbol)),
        },
    );
    match engine {
        Ok(mut engine) => {
            engine.edge_warnings.extend(edge_warning);
            Ok(Some(engine))
        }
        Err(error) if error.slug() == errors::server::search_coverage_unavailable::SLUG => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads the calls the captured static pass established for one declaration, without a
/// language engine. `complete` holds only when static capture covers the declaration.
///
/// # Errors
/// Refuses a seed that is not a canonical identity.
pub fn captured_graph_calls(
    reads: &ReadService,
    seed: &SymbolAddress,
    direction: TraversalDirection,
) -> Result<GraphCalls, RiftError> {
    let identity = SymbolAddress::parse(seed.as_str()).map_err(|_| graph_call_coverage())?;
    let mut answer = CapturedCalls::read(reads, &identity, direction)?
        .answer()
        .unwrap_or_default();
    answer.original_ranges(reads);
    Ok(answer)
}

struct CallGraphSource<'source> {
    trees: [&'source std::path::Path; 2],
    source: &'source str,
    unit: SourceAddress,
    direction: TraversalDirection,
    provider: EdgeProvider,
    seed_contribution: Option<SourceUnitSpan>,
}

fn map_graph_calls(
    reads: &ReadService,
    roots: &CalleeRoots,
    identity: &SymbolAddress,
    report: CalleeReport,
    held: &CallGraphSource<'_>,
) -> Result<GraphCalls, RiftError> {
    let unavailable = graph_call_coverage;
    let mut result = GraphCalls {
        complete: true,
        ..GraphCalls::default()
    };
    let seed = SymbolAddress::parse(identity.as_str()).expect("canonical symbol FQDN");
    let captured = held
        .unit
        .local_path()
        .map(ProjectPath::new)
        .transpose()?
        .and_then(|path| reads.index().file(&path));
    let outgoing = if held.direction == TraversalDirection::Out {
        captured.map(|file| (file, identity))
    } else {
        None
    };
    for call in report.calls {
        let item = &call.to;
        let at = NamedCallee {
            provider: held.provider,
            uri: &item.uri,
            name: &item.name,
            position: item.selection_range.start,
            encoding: report.encoding,
        };
        let neighbor = callee_file(roots, &held.trees, identity, at)?;
        let (source, unit, incoming_file) = match (&neighbor, held.direction) {
            (_, TraversalDirection::Out) => (held.source, held.unit.clone(), None),
            (CalleeFile::Project(path), TraversalDirection::In) => {
                let Some(file) = engine_file(reads, path) else {
                    result.complete = false;
                    continue;
                };
                (file.source(), crate::read::file_id(file.path()), Some(file))
            }
            _ => {
                result.complete = false;
                continue;
            }
        };
        let index = LineIndex::new(source);
        let located = !call.from_ranges.is_empty();
        let occurrences = graph_call_site_spans(
            reads,
            (source, &unit, &index),
            (report.encoding, call.from_ranges),
            outgoing,
        )?;
        if located && occurrences.is_empty() {
            continue;
        }
        if let Some(file) = incoming_file
            && located
        {
            let range = item.selection_range;
            let start = index.byte_offset(report.encoding, range.start)? as u64;
            let end = index.byte_offset(report.encoding, range.end)? as u64;
            if start > end {
                return Err(unavailable());
            }
            place_incoming_call_sites(
                reads,
                file,
                (start, end),
                &seed,
                (held.provider, held.seed_contribution.as_ref()),
                occurrences,
                &mut result,
            )?;
            continue;
        }
        push_reported_graph_call(
            reads,
            neighbor,
            &seed,
            (item.selection_range, report.encoding),
            held,
            occurrences,
            &mut result,
        )?;
    }
    Ok(result)
}

fn push_reported_graph_call(
    reads: &ReadService,
    neighbor: CalleeFile,
    seed: &SymbolAddress,
    selection: (Range, PositionEncoding),
    held: &CallGraphSource<'_>,
    occurrences: Vec<SourceUnitSpan>,
    result: &mut GraphCalls,
) -> Result<(), RiftError> {
    match neighbor {
        CalleeFile::Project(path) => {
            let target = match held.direction {
                TraversalDirection::Out => {
                    project_definition_target(reads, &path, selection, false)?
                        .map(|(id, contribution)| (id, Some(contribution)))
                }
                TraversalDirection::In => {
                    project_declaration(reads, &path, selection, "graph calls")?
                        .map(|id| (id, held.seed_contribution.clone()))
                }
            };
            if let Some((target, contribution)) = target {
                let before = result.edges.len();
                result.push_local(seed, target, occurrences, held.direction, held.provider);
                for edge in &mut result.edges[before..] {
                    edge.target_source.clone_from(&contribution);
                }
            } else {
                result.complete = false;
            }
        }
        CalleeFile::Package(target) => result.packages.push((target, occurrences)),
        CalleeFile::Unaddressed => result.complete = false,
    }
    Ok(())
}

/// Converts every provider location once.
fn graph_call_site_spans(
    reads: &ReadService,
    (source, unit, index): (&str, &SourceAddress, &LineIndex),
    (encoding, ranges): (PositionEncoding, Vec<Range>),
    outgoing: Option<(&IndexedFile, &SymbolAddress)>,
) -> Result<Vec<SourceUnitSpan>, RiftError> {
    let mut occurrences = Vec::new();
    for range in ranges {
        let start = index.byte_offset(encoding, range.start)?;
        let end = index.byte_offset(encoding, range.end)?;
        if source.get(start..end).is_none() {
            return Err(graph_call_coverage());
        }
        if let Some((file, identity)) = outgoing
            && edge_enclosing_symbol(reads, file, start as u64, end as u64)?
                .is_some_and(|caller| caller.as_str() != identity.as_str())
        {
            continue;
        }
        occurrences.push(SourceUnitSpan {
            unit: unit.clone(),
            range: TextRange {
                start: start as u64,
                end: end as u64,
            },
        });
    }
    Ok(occurrences)
}

fn place_incoming_call_sites(
    reads: &ReadService,
    file: &IndexedFile,
    (selection_start, selection_end): (u64, u64),
    seed: &SymbolAddress,
    (provider, contribution): (EdgeProvider, Option<&SourceUnitSpan>),
    occurrences: Vec<SourceUnitSpan>,
    result: &mut GraphCalls,
) -> Result<(), RiftError> {
    let direction = TraversalDirection::In;
    let Some(reported) = file.enclosing_symbol(selection_start, selection_end) else {
        result.complete = false;
        return Ok(());
    };
    let Some(reported_id) = symbol_fqdn(reads.index(), crate::search::declared(file, reported))?
    else {
        result.complete = false;
        return Ok(());
    };
    let mut callers = BTreeMap::<_, Vec<_>>::new();
    for occurrence in occurrences {
        let Some(scope) = incoming_call_scope(file, reported, &occurrence.range) else {
            result.complete = false;
            continue;
        };
        let caller = if !std::ptr::eq(scope, reported)
            && scope
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Callable)
        {
            if scope.name_range.is_none() {
                result.complete = false;
                continue;
            }
            symbol_fqdn(reads.index(), crate::search::declared(file, scope))?
        } else {
            // Static call evidence can establish a non-callable initializer as the caller.
            Some(reported_id.clone())
        };
        let Some(caller) = caller else {
            result.complete = false;
            continue;
        };
        callers.entry(caller).or_default().push(occurrence);
    }
    let before = result.edges.len();
    for (caller, occurrences) in callers {
        result.push_local(seed, caller, occurrences, direction, provider);
    }
    for edge in &mut result.edges[before..] {
        edge.target_source = contribution.cloned();
    }
    Ok(())
}

fn incoming_call_scope<'file>(
    file: &'file IndexedFile,
    reported: &SyntaxSymbol,
    range: &TextRange,
) -> Option<&'file SyntaxSymbol> {
    if range.start >= range.end {
        return None;
    }
    // An engine can group sites from a nested callable into its parent's item.
    // The same captured declaration must hold both ends of the call range.
    let first = file.enclosing_symbol(range.start, range.start + 1)?;
    let last = file.enclosing_symbol(range.end - 1, range.end)?;
    (std::ptr::eq(first, last)
        && first.item_range.start <= range.start
        && range.end <= first.item_range.end
        && (std::ptr::eq(first, reported)
            || first.item_range != reported.item_range
                && reported.item_range.encloses(first.item_range)))
    .then_some(first)
}

fn graph_engine_method_missing(error: &RiftError) -> bool {
    error.slug() == errors::lsp::engine_capability_absent::SLUG
        || (error.slug() == errors::lsp::engine_refused_terminal::SLUG
            && error.context().any(|(key, value)| {
                key == "code"
                    && value.parse::<i64>() == Ok(rift_lsp::correlation::METHOD_NOT_FOUND_CODE)
            }))
}

fn graph_call_coverage() -> RiftError {
    errors::server::search_coverage_unavailable()
        .operation("graph calls")
        .error()
}

/// Reprepares and reads a call target from the same admitted installed bytes.
///
/// # Errors
/// Refuses missing readiness, a different prepared position or an unaddressed callee.
pub async fn installed_graph_calls(
    reads: &ReadService,
    engines: &EnginePool,
    roots: &CalleeRoots,
    seed: &SymbolAddress,
    target: (&PackageCallee, &Language, &SourceAddress, &str),
    deadline: Instant,
) -> Result<GraphCalls, RiftError> {
    let (callee, language, unit, text) = target;
    let slot = engines
        .engine_for(language)
        .ok_or_else(graph_call_coverage)?;
    let uri = callee.document().ok_or_else(graph_call_coverage)?.clone();
    let offset = callee.byte_offset(text)?;
    let index = LineIndex::new(text);
    let utf8 = index.position(PositionEncoding::Utf8, offset)?;
    let utf16 = index.position(PositionEncoding::Utf16, offset)?;
    let source: std::sync::Arc<str> = text.into();
    let open_uri = uri.clone();
    let close_uri = uri.clone();
    let language_id = language.name.clone();
    let result = slot.request_outgoing(
        move |session| {
            let uri = open_uri.clone();
            let source = std::sync::Arc::clone(&source);
            let language_id = language_id.clone();
            Box::pin(async move { session.open_uri(uri, &language_id, source.to_string()).await })
        },
        move |session| {
            let uri = uri.clone();
            Box::pin(async move {
                let encoding = session.capabilities().position_encoding;
                let position = match encoding {
                    PositionEncoding::Utf8 => utf8,
                    PositionEncoding::Utf16 => utf16,
                };
                let items = session.prepare_call_hierarchy_uri(uri.clone(), position).await?;
                let [item] = items.as_slice() else {
                    return Err(graph_call_coverage());
                };
                if item.uri != uri || !(item.selection_range.start <= position && position < item.selection_range.end) {
                    return Err(graph_call_coverage());
                }
                let calls = session.outgoing_calls(item.clone()).await?;
                Ok(Some(CalleeReport { calls, encoding }))
            })
        },
        move |session| {
            let uri = close_uri.clone();
            Box::pin(async move {
                if let Err(error) = session.close_uri(&uri).await {
                    rift_tracing::warn!(component = "engine", error = %error, "engine document close failed");
                }
            })
        },
        deadline,
    ).await.map_err(|error| slot.request_failure(language, error))?;
    let OutgoingAnswer::Ready(report) = result else {
        return Err(graph_call_coverage());
    };
    let identity = SymbolAddress::parse(seed.as_str()).map_err(|_| graph_call_coverage())?;
    let mut answer = map_graph_calls(
        reads,
        roots,
        &identity,
        report,
        &CallGraphSource {
            seed_contribution: None,
            provider: slot.edge_provider(),
            trees: [slot.workspace_root(), reads.index().root()],
            source: text,
            unit: unit.clone(),
            direction: TraversalDirection::Out,
        },
    )?;
    answer.original_ranges(reads);
    if let Some(map) =
        rift_core::source_text::byte_map(std::path::Path::new(callee.path().as_str()), text)?
    {
        for span in answer
            .local
            .iter_mut()
            .flat_map(|(_, sites)| sites)
            .chain(answer.packages.iter_mut().flat_map(|(_, sites)| sites))
            .chain(
                answer
                    .edges
                    .iter_mut()
                    .filter_map(|edge| edge.occurrence.as_mut()),
            )
        {
            if &span.unit == unit {
                span.range = map
                    .original_range(&span.range)
                    .ok_or_else(graph_call_coverage)?;
            }
        }
    }
    Ok(answer)
}

async fn resolve_symbol_references(
    reads: &ReadService,
    engines: &EnginePool,
    identity: &SymbolAddress,
    deadline: Instant,
) -> Result<SymbolReferences, RiftError> {
    let mut edges = Vec::new();
    let mut unconfirmed = BTreeSet::new();
    let mut served = false;
    for source in reference_sources(reads, engines, identity)? {
        match Box::pin(resolve_binding_references(
            reads, identity, source, deadline,
        ))
        .await?
        {
            SymbolReferences::Resolved {
                edges: references,
                unconfirmed: processes,
            } => {
                served = true;
                edges.extend(references);
                unconfirmed.extend(processes);
            }
            SymbolReferences::NotServed => {}
            failure @ SymbolReferences::Unmapped { .. } => return Ok(failure),
        }
    }
    if !served {
        return Ok(SymbolReferences::NotServed);
    }
    deduplicate_engine_hops(&mut edges);
    Ok(SymbolReferences::Resolved { edges, unconfirmed })
}

fn deduplicate_engine_hops(edges: &mut Vec<GraphHop>) {
    edges.sort_by(|left, right| {
        (
            &left.edge.from,
            &left.edge.to,
            &left.edge.occurrence,
            &left.edge.providers,
        )
            .cmp(&(
                &right.edge.from,
                &right.edge.to,
                &right.edge.occurrence,
                &right.edge.providers,
            ))
    });
    edges.dedup();
}

async fn resolve_binding_references(
    reads: &ReadService,
    identity: &SymbolAddress,
    (slot, file, symbol): ReferenceSource<'_>,
    deadline: Instant,
) -> Result<SymbolReferences, RiftError> {
    let language = file.syntax().language().clone();
    let target = ReferenceTarget::new(slot.workspace_root(), reads.index().root(), file, symbol)?;
    let sources = DocumentSources::default();
    let answered = Box::pin(references_on_engine(
        slot,
        &target,
        (false, &sources),
        deadline,
    ))
    .await;
    let (report, unconfirmed) = match answered {
        Ok((report, unconfirmed)) => (report, unconfirmed.then(|| slot.name().to_owned())),
        Err(error) if error.slug() == errors::lsp::engine_capability_absent::SLUG => {
            return Ok(SymbolReferences::NotServed);
        }
        Err(error) => return error.fail(),
    };
    symbol_references(
        map_references(
            reads,
            identity,
            report,
            slot.workspace_root(),
            slot.edge_provider(),
        ),
        language,
        unconfirmed,
    )
}

/// What one mapped engine answer contributes to the read.
///
/// An answer the served bytes cannot carry drops the engine's contribution and
/// leaves the indexed edges standing. Every other failure is the engine
/// tier's own, and still refuses the read: a broken document URI or a workspace
/// root the server cannot address says nothing about the engine's revision, and
/// degrading it would hide a defect behind a warning.
fn symbol_references(
    mapped: Result<Vec<GraphHop>, RiftError>,
    language: Language,
    unconfirmed: Option<String>,
) -> Result<SymbolReferences, RiftError> {
    match mapped {
        Ok(edges) => Ok(SymbolReferences::Resolved {
            edges,
            unconfirmed: unconfirmed.into_iter().collect(),
        }),
        Err(error) if error.slug() == errors::server::read_engine_answer::SLUG => {
            Ok(SymbolReferences::Unmapped {
                language,
                detail: error.detail(),
            })
        }
        Err(error) => error.fail(),
    }
}

#[derive(Debug)]
struct ReferenceTarget {
    file: EngineFile,
    language: Language,
    source: String,
    utf8: Position,
    utf16: Position,
}

impl ReferenceTarget {
    /// The `begin` step of an exchange about this target: opens its file, with the index's
    /// bytes, on each live session the exchange runs on.
    fn opening(
        &self,
    ) -> impl for<'session> FnMut(
        &'session mut EngineSession,
    ) -> SessionFuture<'session, Result<(), RiftError>>
    + use<> {
        let path = self.file.path.clone();
        let language = self.language.name.clone();
        let source = self.source.clone();
        move |session: &mut EngineSession| {
            let path = path.clone();
            let language = language.clone();
            let source = source.clone();
            Box::pin(async move { session.open(&path, &language, source).await })
        }
    }

    /// The `finish` step of an exchange about this target: closes its file.
    ///
    /// A failed closing notification changes nothing the exchange already holds, and the
    /// failure stays recorded in the engine log.
    fn closing(
        &self,
    ) -> impl for<'session> FnMut(&'session mut EngineSession) -> SessionFuture<'session, ()> + use<>
    {
        let path = self.file.path.clone();
        move |session: &mut EngineSession| {
            let path = path.clone();
            Box::pin(async move {
                if let Err(error) = session.close(&path).await {
                    rift_tracing::warn!(
                        component = "engine",
                        operation = "textDocument/didClose",
                        %error,
                        "engine document close failed"
                    );
                }
            })
        }
    }

    fn new(
        workspace_root: &std::path::Path,
        canonical_root: &std::path::Path,
        file: &IndexedFile,
        symbol: &SyntaxSymbol,
    ) -> Result<Self, RiftError> {
        let mut target = Self::file(workspace_root, canonical_root, file)?;
        let offset = declaration_name_offset(file, symbol)?;
        let index = LineIndex::new(file.source());
        target.utf8 = index.position(PositionEncoding::Utf8, offset)?;
        target.utf16 = index.position(PositionEncoding::Utf16, offset)?;
        Ok(target)
    }

    fn file(
        workspace_root: &std::path::Path,
        canonical_root: &std::path::Path,
        file: &IndexedFile,
    ) -> Result<Self, RiftError> {
        let root = |root| {
            TreeRoot::new(root).map_err(|error| {
                errors::server::read_task()
                    .operation("reference URI conversion")
                    .detail(error.detail())
                    .error()
            })
        };
        Ok(Self {
            file: EngineFile {
                path: file.path().clone(),
                roots: [root(workspace_root)?, root(canonical_root)?],
            },
            language: file.syntax().language().clone(),
            source: file.source().to_owned(),
            utf8: Position::default(),
            utf16: Position::default(),
        })
    }
}

type ReferenceDefinitions = BTreeMap<(String, u32, u32), Vec<Location>>;

/// The indexed files an engine exchange may open by path, each with the index's bytes.
///
/// A `textDocument/*` request names an open document: the base protocol guarantees answers
/// only for documents the client opened, and typescript-language-server answers `null` for
/// one it was not told about. An exchange that asks about a position in another file opens
/// that file from here first.
#[derive(Clone, Debug, Default)]
pub struct DocumentSources(std::sync::Arc<BTreeMap<ProjectPath, std::sync::Arc<IndexedFile>>>);

impl DocumentSources {
    /// The files `reads` indexes.
    #[must_use]
    pub fn of(reads: &ReadService) -> Self {
        Self(std::sync::Arc::new(
            reads
                .index()
                .shared_files()
                .map(|(path, file)| (path.clone(), std::sync::Arc::clone(file)))
                .collect(),
        ))
    }

    fn file(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.0
            .get(path)
            .map(AsRef::as_ref)
            .filter(|file| file.path().stored_name() == path.stored_name())
    }
}

/// Opens each document of `paths` the session does not hold open and `sources` holds, and
/// answers the paths it opened, which the caller closes after its requests.
async fn open_documents(
    session: &mut EngineSession,
    sources: &DocumentSources,
    paths: BTreeSet<&ProjectPath>,
) -> Result<Vec<ProjectPath>, RiftError> {
    let mut opened = Vec::new();
    for path in paths {
        if session.is_open(path) {
            continue;
        }
        let Some(file) = sources.file(path) else {
            continue;
        };
        session
            .open(
                path,
                &file.syntax().language().name,
                file.source().to_owned(),
            )
            .await?;
        opened.push(path.clone());
    }
    Ok(opened)
}

fn reference_key(location: &Location) -> (String, u32, u32) {
    (
        location.uri.as_str().to_owned(),
        location.range.start.line,
        location.range.start.character,
    )
}

async fn reference_definitions(
    session: &mut EngineSession,
    locations: &[Location],
    maximum: usize,
    sources: &DocumentSources,
) -> Result<ReferenceDefinitions, RiftError> {
    let mut definitions = BTreeMap::new();
    if !session.capabilities().definitions.definition {
        return Ok(definitions);
    }
    let positions: BTreeMap<_, _> = locations
        .iter()
        .filter_map(|location| {
            let path = session.root().project_path(&location.uri).ok()?;
            Some((reference_key(location), (path, location.range.start)))
        })
        .collect();
    let positions: Vec<_> = positions.into_iter().collect();
    for chunk in positions.chunks(maximum.clamp(1, rift_lsp::correlation::PENDING_REQUESTS_MAX)) {
        let requests: Vec<_> = chunk.iter().map(|(_, position)| position.clone()).collect();
        let paths = requests.iter().map(|(path, _)| path).collect();
        let opened = open_documents(session, sources, paths).await?;
        let answers = session.definition_batch(&requests).await;
        for path in &opened {
            session.close(path).await?;
        }
        let answers = answers?;
        definitions.extend(
            chunk
                .iter()
                .zip(answers)
                .map(|((key, _), answer)| (key.clone(), answer)),
        );
    }
    Ok(definitions)
}

#[derive(PartialEq)]
struct ReferenceReport {
    definitions: std::sync::Arc<ReferenceDefinitions>,
    locations: Vec<Location>,
    encoding: PositionEncoding,
    full: bool,
}

async fn references_on_engine(
    slot: &EngineSlot,
    target: &ReferenceTarget,
    (resolve_targets, sources): (bool, &DocumentSources),
    deadline: impl Into<EngineWalkDeadline>,
) -> Result<(ReferenceReport, bool), RiftError> {
    let request_path = target.file.path.clone();
    let sources = sources.clone();
    let utf8 = target.utf8;
    let utf16 = target.utf16;
    let answer = slot
        .request_outgoing(
            target.opening(),
            move |session: &mut EngineSession| {
                let path = request_path.clone();
                let sources = sources.clone();
                Box::pin(async move {
                    let encoding = session.capabilities().position_encoding;
                    let position = match encoding {
                        PositionEncoding::Utf8 => utf8,
                        PositionEncoding::Utf16 => utf16,
                    };
                    let mut locations = session.references(&path, position).await?;
                    locations.sort_by(|left, right| {
                        (
                            left.uri.as_str(),
                            left.range.start.line,
                            left.range.start.character,
                            left.range.end.line,
                            left.range.end.character,
                        )
                            .cmp(&(
                                right.uri.as_str(),
                                right.range.start.line,
                                right.range.start.character,
                                right.range.end.line,
                                right.range.end.character,
                            ))
                    });
                    locations.dedup();
                    let definitions = if resolve_targets {
                        reference_definitions(
                            session,
                            &locations,
                            rift_lsp::correlation::PENDING_REQUESTS_MAX,
                            &sources,
                        )
                        .await?
                    } else {
                        BTreeMap::new()
                    };
                    Ok(Some(ReferenceReport {
                        definitions: definitions.into(),
                        locations,
                        encoding,
                        full: true,
                    }))
                })
            },
            target.closing(),
            deadline,
        )
        .await
        .map_err(|error| slot.request_failure(&target.language, error))?;
    match answer {
        OutgoingAnswer::Ready(report) => Ok((report, false)),
        OutgoingAnswer::Unconfirmed(report) => Ok((report, true)),
        OutgoingAnswer::Unprepared => Err(graph_reference_coverage()),
    }
}

/// Physical usages and provider coverage for one local declaration.
#[derive(Clone, Debug)]
pub struct GraphReferences {
    /// Captured physical usages.
    pub occurrences: Vec<QueryOccurrence>,
    /// Reference edges with their analysis and physical occurrences.
    pub edges: Vec<StoredEdge>,
    /// Whether a configured provider covered the request.
    pub complete: bool,
    /// Typed warnings from the engine edge read.
    pub edge_warnings: Vec<ReadWarning>,
}

/// Reads physical usages from captured source and configured engines.
///
/// # Errors
/// Refuses missing coverage or work outside the accepted bounds.
pub async fn graph_references(
    reads: &ReadService,
    engines: &EnginePool,
    target: &SymbolAddress,
    require_caller: bool,
    deadline: impl Into<EngineWalkDeadline>,
) -> Result<GraphReferences, RiftError> {
    reads.require_syntax(Some(target), None)?;
    let captured = captured_graph_references(reads, target, require_caller)?;
    let language = target.language();
    if engines.engine_for(&language).is_none() {
        return Ok(GraphReferences {
            complete: captured.complete && reads.static_edges_complete()?,
            ..captured
        });
    }
    match Box::pin(engine_graph_references(
        reads,
        engines,
        target,
        require_caller,
        deadline,
    ))
    .await
    {
        Ok(mut engine) => {
            engine.original_ranges(reads);
            Ok(GraphReferences {
                occurrences: merge_reference_occurrences(captured.occurrences, engine.occurrences),
                edges: captured.edges.into_iter().chain(engine.edges).collect(),
                complete: captured.complete && engine.complete,
                edge_warnings: engine.edge_warnings,
            })
        }
        Err(error)
            if error.slug() == errors::server::search_coverage_unavailable::SLUG
                && !captured.occurrences.is_empty() =>
        {
            Ok(GraphReferences {
                complete: false,
                ..captured
            })
        }
        Err(error) => Err(error),
    }
}

/// Reads the physical usages the captured static pass resolved for one local declaration,
/// without a language engine.
///
/// # Errors
/// Refuses an invalid captured path or source address.
pub fn captured_graph_references(
    reads: &ReadService,
    target: &SymbolAddress,
    require_caller: bool,
) -> Result<GraphReferences, RiftError> {
    let mut occurrences = Vec::new();
    let mut complete = true;
    let captured = reads.edges_at(target, TraversalDirection::In)?;
    let captured = captured.list();
    for usage in reads.index().static_usage_evidence(target) {
        let binding = usage.binding;
        let range = usage.range;
        let path = ProjectPath::new(binding.unit().key().as_str())?;
        let Some(file) = reads
            .index()
            .file(&path)
            .filter(|file| file.file_key() == &usage.file_key)
        else {
            complete = false;
            continue;
        };
        let captured_edge = captured.iter().find(|edge| {
            edge.occurrence().unit() == binding.unit()
                && edge.occurrence().range().start() <= range.start
                && range.end <= edge.occurrence().range().end()
        });
        let enclosing = match captured_edge {
            Some(edge) => Some(edge.from().clone()),
            None => edge_enclosing_symbol(reads, file, range.start, range.end)?,
        };
        if require_caller && enclosing.is_none() {
            continue;
        }
        occurrences.push(QueryOccurrence {
            target_source: usage.target_source.map(Into::into),
            target_revision: usage.target_revision.cloned(),
            target: target.clone(),
            enclosing,
            source: SourceUnitSpan {
                unit: crate::read::file_id(&path),
                range: TextRange {
                    start: range.start,
                    end: range.end,
                },
            },
            kind: EdgeKind::References,
        });
    }
    for row in &mut occurrences {
        original_span(reads, &mut row.source);
        if let Some(span) = &mut row.target_source {
            original_span(reads, span);
        }
    }
    Ok(GraphReferences {
        edges: reference_edges(&occurrences, EdgeProvider::Static),
        occurrences,
        complete,
        edge_warnings: Vec::new(),
    })
}

fn merge_reference_occurrences(
    captured: Vec<QueryOccurrence>,
    engine: Vec<QueryOccurrence>,
) -> Vec<QueryOccurrence> {
    let mut occurrences = BTreeMap::new();
    for occurrence in engine.into_iter().chain(captured) {
        let key = (
            occurrence.source.unit.clone(),
            occurrence.source.range.start,
            occurrence.source.range.end,
            occurrence.target_revision.clone(),
        );
        let mut occurrence = occurrence;
        if let Some(held) = occurrences.get(&key)
            && occurrence.target_source.is_none()
        {
            let held: &QueryOccurrence = held;
            occurrence.target_source.clone_from(&held.target_source);
        }
        occurrences.insert(key, occurrence);
    }
    occurrences.into_values().collect()
}

/// Complete physical usages from configured engines for one local declaration.
///
/// # Errors
/// Refuses missing readiness or an uncovered source location.
async fn engine_graph_references(
    reads: &ReadService,
    engines: &EnginePool,
    target: &SymbolAddress,
    require_caller: bool,
    deadline: impl Into<EngineWalkDeadline>,
) -> Result<GraphReferences, RiftError> {
    let unavailable = graph_reference_coverage;
    let declarations = edge_declarations(reads, target)?;
    if declarations.is_empty() {
        return Err(unavailable());
    }
    let mut complete = true;
    let mut found = BTreeMap::new();
    let mut edges = Vec::new();
    let mut edge_warnings = Vec::new();
    let sources = DocumentSources::of(reads);
    let deadline = deadline.into();
    for declaration in declarations {
        let file = declaration.file;
        let slot = engines
            .engine_for(file.syntax().language())
            .ok_or_else(unavailable)?;
        let request = ReferenceTarget::new(
            slot.workspace_root(),
            reads.index().root(),
            file,
            declaration.symbol,
        )?;
        let (report, unconfirmed) = Box::pin(references_on_engine(
            slot,
            &request,
            (true, &sources),
            deadline,
        ))
        .await
        .map_err(|error| {
            if graph_engine_method_missing(&error) {
                unavailable()
            } else {
                error
            }
        })?;
        if !report.full {
            return Err(unavailable());
        }
        if unconfirmed {
            let processes = BTreeSet::from([slot.name().to_owned()]);
            edge_warnings.push(readiness_unconfirmed_warning(&processes));
        }
        let mapped = map_inventory_references(
            reads,
            target,
            report,
            slot.workspace_root(),
            require_caller,
            slot.edge_provider(),
        )?;
        edges.extend(mapped.edges);
        complete &= mapped.complete;
        edge_warnings.extend(mapped.edge_warnings);
        for occurrence in mapped.occurrences {
            let key = (
                occurrence.source.unit.to_string(),
                occurrence.source.range.start,
                occurrence.source.range.end,
            );
            found.insert(key, occurrence);
        }
    }
    Ok(GraphReferences {
        occurrences: found.into_values().collect(),
        edges,
        complete,
        edge_warnings,
    })
}

/// Maps the local part of an engine reference answer into the captured index.
fn map_inventory_references(
    reads: &ReadService,
    target: &SymbolAddress,
    report: ReferenceReport,
    workspace_root: &std::path::Path,
    require_caller: bool,
    provider: EdgeProvider,
) -> Result<GraphReferences, RiftError> {
    let mut mapping = ReferenceMapping::new(reads, workspace_root, report.encoding, provider)?;
    map_inventory_references_with_mapping(target, report, require_caller, &mut mapping)
}

fn map_inventory_references_with_mapping(
    target: &SymbolAddress,
    report: ReferenceReport,
    require_caller: bool,
    mapping: &mut ReferenceMapping<'_>,
) -> Result<GraphReferences, RiftError> {
    let reads = mapping.reads;
    if report.encoding != mapping.encoding {
        return Err(graph_reference_coverage());
    }
    let excluded: BTreeSet<_> = edge_declarations(reads, target)?
        .into_iter()
        .filter_map(|declaration| {
            declaration
                .symbol
                .name_range
                .map(|range| (declaration.file.path().clone(), range.start, range.end))
        })
        .collect();
    let mut dropped = 0_u64;
    let mut found = BTreeMap::new();
    for location in report.locations {
        let path = mapping.roots[0]
            .project_path(&location.uri)
            .or_else(|_| mapping.roots[1].project_path(&location.uri));
        let path = match path {
            Ok(path) => path,
            Err(error) if error.slug() == errors::lsp::uri_outside_root::SLUG => continue,
            Err(error) => return Err(error),
        };
        let Some(file) = engine_file(reads, &path) else {
            continue;
        };
        let (start, end) = mapping.range(file, location.range)?;
        if file.source().get(start..end).is_none() {
            return Err(graph_reference_coverage());
        }
        let key = (path, start as u64, end as u64);
        // An engine can name a quoted property key without its quotes: a location inside
        // the declaration's own name is that declaration, not a reference to it.
        let declared = excluded
            .iter()
            .any(|(path, from, to)| *path == key.0 && *from <= key.1 && key.2 <= *to);
        if declared || found.contains_key(&key) {
            continue;
        }
        let resolved = mapping.targets(&report.definitions, &location)?;
        if resolved.is_empty() {
            dropped += 1;
        }
        let Some(target_source) = resolved.get(target) else {
            continue;
        };
        let enclosing = edge_enclosing_symbol(reads, file, key.1, key.2)?;
        if require_caller && enclosing.is_none() {
            continue;
        }
        found.insert(
            key.clone(),
            QueryOccurrence {
                target_source: target_source.clone(),
                target_revision: None,
                target: target.clone(),
                enclosing,
                source: SourceUnitSpan {
                    unit: crate::read::file_id(file.path()),
                    range: TextRange {
                        start: key.1,
                        end: key.2,
                    },
                },
                kind: EdgeKind::References,
            },
        );
    }
    let occurrences: Vec<_> = found.into_values().collect();
    Ok(GraphReferences {
        edges: reference_edges(&occurrences, mapping.provider),
        occurrences,
        complete: report.full && dropped == 0,
        edge_warnings: if dropped == 0 {
            Vec::new()
        } else {
            vec![ReadWarning::EngineAnalysisUnavailable {
                language: None,
                detail: format!(
                    "the language engine did not resolve a local definition for {dropped} reference locations; those locations were dropped"
                ),
            }]
        },
    })
}

type DefinitionLocationKey = (String, u32, u32, u32, u32);

/// Reuses only positions and definitions from one captured inventory.
struct ReferenceMapping<'a> {
    reads: &'a ReadService,
    roots: [TreeRoot; 2],
    encoding: PositionEncoding,
    provider: EdgeProvider,
    positions: BTreeMap<ProjectPath, LineIndex<'a>>,
    definitions: BTreeMap<DefinitionLocationKey, Option<(SymbolAddress, SourceUnitSpan)>>,
    #[cfg(test)]
    line_index_builds: usize,
    #[cfg(test)]
    definition_resolutions: usize,
}

impl<'a> ReferenceMapping<'a> {
    fn new(
        reads: &'a ReadService,
        workspace_root: &std::path::Path,
        encoding: PositionEncoding,
        provider: EdgeProvider,
    ) -> Result<Self, RiftError> {
        Ok(Self {
            reads,
            roots: [
                TreeRoot::new(workspace_root)?,
                TreeRoot::new(reads.index().root())?,
            ],
            encoding,
            provider,
            positions: BTreeMap::new(),
            definitions: BTreeMap::new(),
            #[cfg(test)]
            line_index_builds: 0,
            #[cfg(test)]
            definition_resolutions: 0,
        })
    }

    fn range(&mut self, file: &'a IndexedFile, range: Range) -> Result<(usize, usize), RiftError> {
        let positions = match self.positions.entry(file.path().clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                #[cfg(test)]
                {
                    self.line_index_builds += 1;
                }
                entry.insert(LineIndex::new(file.source()))
            }
        };
        Ok((
            positions.byte_offset(self.encoding, range.start)?,
            positions.byte_offset(self.encoding, range.end)?,
        ))
    }

    fn targets(
        &mut self,
        definitions: &ReferenceDefinitions,
        location: &Location,
    ) -> Result<BTreeMap<SymbolAddress, Option<SourceUnitSpan>>, RiftError> {
        let mut resolved = BTreeMap::new();
        for definition in definitions
            .get(&reference_key(location))
            .into_iter()
            .flatten()
        {
            if let Some((symbol, contribution)) = self.definition(definition)? {
                let held = resolved
                    .entry(symbol)
                    .or_insert_with(|| Some(contribution.clone()));
                if held.as_ref() != Some(&contribution) {
                    *held = None;
                }
            }
        }
        Ok(resolved)
    }

    fn definition(
        &mut self,
        location: &Location,
    ) -> Result<Option<(SymbolAddress, SourceUnitSpan)>, RiftError> {
        let key = (
            location.uri.as_str().to_owned(),
            location.range.start.line,
            location.range.start.character,
            location.range.end.line,
            location.range.end.character,
        );
        if let Some(symbol) = self.definitions.get(&key) {
            return Ok(symbol.clone());
        }
        let path = self.roots[0]
            .project_path(&location.uri)
            .or_else(|_| self.roots[1].project_path(&location.uri));
        let mut symbol = None;
        if let Ok(path) = path
            && let Some(file) = engine_file(self.reads, &path)
        {
            let (start, end) = self.range(file, location.range)?;
            symbol = project_definition_at(self.reads, file, (start as u64, end as u64), false)?;
        }
        #[cfg(test)]
        {
            self.definition_resolutions += 1;
        }
        self.definitions.insert(key, symbol.clone());
        Ok(symbol)
    }
}

fn edge_declarations<'read>(
    reads: &'read ReadService,
    identity: &SymbolAddress,
) -> Result<Vec<rift_index::SymbolMatch<'read>>, RiftError> {
    let mut declarations = graph_bindings(reads.index(), identity)?;
    declarations.retain(|declaration| declaration.symbol.name_range.is_some());
    Ok(declarations)
}

fn edge_enclosing_symbol(
    reads: &ReadService,
    file: &IndexedFile,
    start: u64,
    end: u64,
) -> Result<Option<SymbolAddress>, RiftError> {
    if let Some(symbol) = file.enclosing_symbol(start, end) {
        return symbol_fqdn(reads.index(), crate::search::declared(file, symbol));
    }
    let placement = rift_syntax::DocumentPlacement::project_path(file.path())?;
    reads.unit_module(placement.unit())
}

fn reference_edges(occurrences: &[QueryOccurrence], provider: EdgeProvider) -> Vec<StoredEdge> {
    occurrences
        .iter()
        .filter_map(|occurrence| {
            let mut edge = graph_edge(
                occurrence.enclosing.as_ref()?,
                occurrence.target.clone(),
                EdgeKind::References,
                Some(occurrence.source.clone()),
                provider,
            );
            edge.target_source.clone_from(&occurrence.target_source);
            edge.target_revision.clone_from(&occurrence.target_revision);
            Some(edge)
        })
        .collect()
}

fn graph_reference_coverage() -> RiftError {
    errors::server::search_coverage_unavailable()
        .operation("graph references")
        .error()
}

fn map_references(
    reads: &ReadService,
    target: &SymbolAddress,
    report: ReferenceReport,
    workspace_root: &std::path::Path,
    provider: EdgeProvider,
) -> Result<Vec<GraphHop>, RiftError> {
    let locations = report.locations;
    let root = TreeRoot::new(workspace_root).map_err(|error| {
        errors::server::read_task()
            .operation("reference root conversion")
            .detail(error.detail())
            .error()
    })?;
    let mut uses = BTreeMap::new();
    for location in locations {
        let at = EngineLocation {
            uri: &location.uri,
            range: location.range,
            encoding: report.encoding,
        };
        if let Some((caller, mut occurrence)) = reference_caller(reads, &root, at)?
            && caller.as_str() != target.as_str()
        {
            original_span(reads, &mut occurrence);
            let key = (
                occurrence.unit.as_str().to_owned(),
                occurrence.range.start,
                occurrence.range.end,
            );
            uses.entry(key).or_insert((caller, occurrence));
        }
    }
    Ok(uses
        .into_values()
        .map(|(caller, occurrence)| GraphHop {
            edge: graph_edge(
                &caller,
                target.clone(),
                EdgeKind::References,
                Some(occurrence),
                provider,
            )
            .into(),
            direction: HopDirection::In,
        })
        .collect())
}

/// One range an engine named in a file, with the position encoding it counts in.
#[derive(Clone, Copy)]
struct EngineLocation<'location> {
    uri: &'location Uri,
    range: Range,
    encoding: PositionEncoding,
}

/// The declaration whose complete span, attached documentation included, holds one
/// reference location, with the location's own span: the caller and occurrence an incoming
/// hop names. `None` for a location outside the served tree or outside every declaration of
/// its file.
fn reference_caller(
    reads: &ReadService,
    root: &TreeRoot,
    at: EngineLocation<'_>,
) -> Result<Option<(SymbolAddress, SourceUnitSpan)>, RiftError> {
    let relative = root.project_path(at.uri).or_else(|error| {
        if error.slug() == errors::lsp::uri_outside_root::SLUG {
            TreeRoot::new(reads.index().root())?.project_path(at.uri)
        } else {
            error.fail()
        }
    });
    let path = match relative {
        Ok(path) => path,
        Err(error) if error.slug() == errors::lsp::uri_outside_root::SLUG => return Ok(None),
        Err(error) => return error.fail(),
    };
    Ok(
        project_declaration_at(reads, &path, (at.range, at.encoding), "engine references")?.map(
            |(caller, range)| {
                let unit = crate::read::file_id(&path);
                (caller, SourceUnitSpan { unit, range })
            },
        ),
    )
}

/// The declaration of the project file at `path` whose complete span, attached
/// documentation included, holds `range`: the caller holding a reference, or the callee
/// whose name an outgoing call names. `None` for a file this tree does not index, or a
/// range outside every declaration of it.
fn project_declaration(
    reads: &ReadService,
    path: &ProjectPath,
    selection: (Range, PositionEncoding),
    operation: &'static str,
) -> Result<Option<SymbolAddress>, RiftError> {
    Ok(project_declaration_at(reads, path, selection, operation)?.map(|(symbol, _)| symbol))
}

/// A URI names the directory entry the engine read. A second spelling can
/// contain unrelated declarations even though it has the same project address.
fn engine_file<'a>(reads: &'a ReadService, path: &ProjectPath) -> Option<&'a IndexedFile> {
    reads
        .index()
        .file(path)
        .filter(|file| file.path().stored_name() == path.stored_name())
}

/// [`project_declaration`] with the byte range `range` spans in that file.
fn project_declaration_at(
    reads: &ReadService,
    path: &ProjectPath,
    (range, encoding): (Range, PositionEncoding),
    operation: &'static str,
) -> Result<Option<(SymbolAddress, TextRange)>, RiftError> {
    let Some(file) = engine_file(reads, path) else {
        return Ok(None);
    };
    let index = LineIndex::new(file.source());
    let convert = |position| {
        index.byte_offset(encoding, position).map_err(|error| {
            errors::server::read_engine_answer()
                .operation(operation)
                .detail(error.detail())
                .error()
        })
    };
    let start = convert(range.start)? as u64;
    let end = convert(range.end)? as u64;
    if start > end {
        return errors::server::read_engine_answer()
            .operation(operation)
            .detail("an engine range ends before it starts")
            .fail();
    }
    let Some(symbol) = file.enclosing_symbol(start, end) else {
        return Ok(None);
    };
    Ok(
        symbol_fqdn(reads.index(), crate::search::declared(file, symbol))?
            .map(|declared| (declared, TextRange { start, end })),
    )
}

/// Names an engine definition only when its range belongs to a declaration's name.
fn project_definition(
    reads: &ReadService,
    path: &ProjectPath,
    selection: (Range, PositionEncoding),
    require_type: bool,
) -> Result<Option<SymbolAddress>, RiftError> {
    Ok(project_definition_target(reads, path, selection, require_type)?.map(|(id, _)| id))
}

fn project_definition_target(
    reads: &ReadService,
    path: &ProjectPath,
    (range, encoding): (Range, PositionEncoding),
    require_type: bool,
) -> Result<Option<(SymbolAddress, SourceUnitSpan)>, RiftError> {
    let Some(file) = engine_file(reads, path) else {
        return Ok(None);
    };
    let lines = LineIndex::new(file.source());
    let start = lines.byte_offset(encoding, range.start)? as u64;
    let end = lines.byte_offset(encoding, range.end)? as u64;
    project_definition_at(reads, file, (start, end), require_type)
}

fn project_definition_at(
    reads: &ReadService,
    file: &IndexedFile,
    (start, end): (u64, u64),
    require_type: bool,
) -> Result<Option<(SymbolAddress, SourceUnitSpan)>, RiftError> {
    let Some(symbol) = file.enclosing_symbol(start, end) else {
        return Ok(None);
    };
    let Some(name) = symbol.name_range else {
        return Ok(None);
    };
    let named =
        (name.start <= start && end <= name.end) || (start <= name.start && name.end <= end);
    if !named
        || symbol
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Module)
        || (require_type
            && !symbol
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Type))
    {
        return Ok(None);
    }
    Ok(
        symbol_fqdn(reads.index(), crate::search::declared(file, symbol))?
            .map(|id| (id, symbol_contribution(file, symbol))),
    )
}

fn symbol_contribution(file: &IndexedFile, symbol: &SyntaxSymbol) -> SourceUnitSpan {
    SourceUnitSpan {
        unit: crate::read::file_id(file.path()),
        range: TextRange {
            start: symbol.item_range.start,
            end: symbol.item_range.end,
        },
    }
}

/// Reads the exact name range retained by the syntax provider.
fn declaration_name_offset(file: &IndexedFile, symbol: &SyntaxSymbol) -> Result<usize, RiftError> {
    let range = symbol.name_range.ok_or_else(|| {
        errors::server::read_unsupported()
            .capability("declaration name range")
            .error()
    })?;
    let invalid = || {
        errors::server::read_task()
            .operation("reference position conversion")
            .detail("declaration name range exceeds indexed source")
            .error()
    };
    let start = usize::try_from(range.start).map_err(|_| invalid())?;
    let end = usize::try_from(range.end).map_err(|_| invalid())?;
    if file.source().get(start..end).is_none() {
        return invalid().fail();
    }
    Ok(start)
}

#[cfg(test)]
#[path = "../tests/process_lifecycle.rs"]
#[expect(dead_code, reason = "Each suite selects only its process fixtures.")]
mod process_lifecycle;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::collections::BTreeSet;
    use std::fs;

    use lsp_types::{Location, Position, Range};
    use rift_core::{ProjectPath, SourceVisibility, TextFileInclusion};
    use rift_error::errors;
    use rift_index::WorkspaceIndexLimits;
    use rift_lsp::capabilities::PositionEncoding;
    use rift_lsp::uri::TreeRoot;
    use rift_protocol::configuration::{HistoryConfiguration, LspConfiguration};
    use rift_protocol::read::{EdgeProvider, ExactKind, SearchParams, SymbolAddress};
    use serde_json::json;

    use super::{
        CalleeReport, EngineReferences, ReferenceReport, declaration_name_offset, map_callees,
        map_references, resolve_engine_references,
    };
    use crate::callee::{CalleeDeclaration, CalleeRoots};
    use crate::search::StoreAnswer;
    use crate::{EnginePool, LspProcessKey, ReadService};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A walk deadline no test reaches.
    fn far() -> tokio::time::Instant {
        tokio::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    /// A walk's far deadline, with no installed package to address a callee through.
    fn walk() -> (tokio::time::Instant, &'static CalleeRoots) {
        static NO_PACKAGES: std::sync::OnceLock<CalleeRoots> = std::sync::OnceLock::new();
        (far(), NO_PACKAGES.get_or_init(CalleeRoots::default))
    }

    #[test]
    fn callee_hops_keep_one_edge_per_callee_id() {
        let id = |name: &str| {
            SymbolAddress::parse(&(format!("rift://symbol/python/lib.py#{name}")))
                .expect("canonical symbol FQDN")
        };
        let hops = super::callee_hops(
            &id("seed"),
            ["max", "maximum", "max", "join", "seed", "maximum"].map(id),
            EdgeProvider::Engine,
            BTreeMap::new(),
        );
        let reached: Vec<_> = hops
            .iter()
            .map(|hop| hop.edge.to.as_str().rsplit('#').next().unwrap_or_default())
            .collect();
        assert_eq!(reached, ["join", "max", "maximum"]);
        for hop in &hops {
            assert_eq!(hop.direction, rift_protocol::read::HopDirection::Out);
            assert_eq!(hop.edge.from, id("seed"));
            assert_eq!(hop.edge.kinds, [rift_protocol::read::EdgeKind::Calls]);
        }
    }

    #[test]
    fn outgoing_walk_attributes_only_the_exact_selected_engine_call() -> TestResult {
        use rift_lsp::position::LineIndex;
        use rift_protocol::read::{EdgeKind, SearchTraversal, TraversalDirection};

        let directory = tempfile::tempdir()?;
        let source =
            "pub fn beacon() {}\npub fn caller() { beacon(); beacon(); }\npub fn decoy() {}\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let caller = symbol(&reads, "caller");
        let target = symbol(&reads, "beacon");
        let caller_id = rift_protocol::identity::SymbolAddress::parse(caller.as_str())?;
        let target_id = rift_protocol::identity::SymbolAddress::parse(target.as_str())?;
        let file = reads
            .index()
            .file(&ProjectPath::new("lib.rs")?)
            .ok_or("caller file")?;
        let store = reads.edges()?;
        let selected: Vec<_> = store
            .outgoing(&caller_id)
            .into_iter()
            .filter(|edge| edge.to() == &target_id && edge.kind() == EdgeKind::Calls)
            .collect();
        let [first, second] = selected.as_slice() else {
            return Err("two distinct authored calls expected".into());
        };
        let line = LineIndex::new(source);
        let mut exact = item(location(directory.path(), "lib.rs", 0, 7, 13), "beacon");
        exact.from_ranges.push(utf16_call_range(&line, first)?);
        let mut other = exact.clone();
        other.from_ranges = vec![utf16_call_range(&line, second)?];
        let mut neighbor = exact.clone();
        neighbor.from_ranges.clear();
        let mut ambiguous = item(location(directory.path(), "lib.rs", 2, 7, 12), "decoy");
        ambiguous.from_ranges.clone_from(&exact.from_ranges);
        let mut overflow = exact.clone();
        overflow
            .from_ranges
            .resize(10_000 + 1, utf16_call_range(&line, first)?);
        let traversal: SearchTraversal = serde_json::from_value(json!({
            "seed": caller, "direction": TraversalDirection::Out, "kinds": ["calls"], "depth": 1
        }))?;
        let roots = CalleeRoots::default();
        for (label, calls, lsp) in [
            ("same occurrence", vec![exact.clone()], true),
            ("different occurrence", vec![other], false),
            ("neighbor only", vec![neighbor], false),
            ("multiple destinations", vec![exact, ambiguous], false),
            (
                "repeated locations retain corroboration",
                vec![overflow],
                true,
            ),
            ("ready empty", Vec::new(), false),
        ] {
            let mapped = map_callees(
                &reads,
                CalleeReport {
                    calls,
                    encoding: PositionEncoding::Utf16,
                },
                &caller_id,
                (&roots, &[directory.path()]),
                EdgeProvider::Lsp,
                Some(file),
            )?;
            let hops = super::callee_hops(
                &caller,
                mapped.callees,
                EdgeProvider::Lsp,
                mapped.corroborated,
            );
            let engine =
                EngineReferences::from_outgoing(BTreeMap::from([(caller_id.clone(), hops)]));
            let reach = super::reach_symbols(&reads, &caller_id, &traversal, &engine)?;
            assert_selected_call_providers(&reads, &reach.discovered, first, label, lsp);
        }
        let reach =
            super::reach_symbols(&reads, &caller_id, &traversal, &EngineReferences::default())?;
        assert_selected_call_providers(&reads, &reach.discovered, first, "no engine", false);
        Ok(())
    }

    fn utf16_call_range(
        line: &rift_lsp::position::LineIndex<'_>,
        edge: &crate::read::CapturedEdge,
    ) -> Result<Range, Box<dyn std::error::Error>> {
        let bytes = edge.occurrence().range();
        Ok(Range::new(
            line.position(PositionEncoding::Utf16, usize::try_from(bytes.start())?)?,
            line.position(PositionEncoding::Utf16, usize::try_from(bytes.end())?)?,
        ))
    }

    fn assert_selected_call_providers(
        reads: &ReadService,
        discovered: &[(SymbolAddress, Vec<rift_protocol::read::GraphHop>)],
        stored: &crate::read::CapturedEdge,
        label: &str,
        lsp: bool,
    ) {
        let mut paths = discovered.iter().filter(|(id, _)| id == stored.to());
        let Some((_, path)) = paths.next() else {
            panic!("{label}: target expected")
        };
        assert!(paths.next().is_none(), "{label}: one target expected");
        let [hop] = path.as_slice() else {
            panic!("{label}: one hop expected")
        };
        let mut occurrence = stored.to_protocol().occurrence.expect("stored occurrence");
        occurrence.unit = reads
            .local_context()
            .expect("read context")
            .qualify_source(&occurrence.unit)
            .expect("occurrence in context");
        assert_eq!(hop.edge.occurrence, Some(occurrence), "{label}");
        let mut expected = std::collections::BTreeSet::from([EdgeProvider::Static]);
        if lsp {
            expected.insert(EdgeProvider::Lsp);
        }
        assert_eq!(hop.edge.providers, expected, "{label}");
    }

    #[test]
    fn declarations_keep_identities_beside_a_variance_parse_error() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("package.json"),
            r#"{"name":"beacon"}"#,
        )?;
        fs::write(
            directory.path().join("index.ts"),
            // A declaration whose own value is unreadable keeps no identity; a variance
            // annotation no longer serves, since its declaration keeps one (D26).
            "export const Broken = { value: (globalThis as any)?.value ?? }\n\
             export function target() {}\nexport function caller() { target(); }\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let language = rift_protocol::read::Language::from_identity_segment("typescript")?;
        assert!(!reads.index().identity_coverage_complete(&language)?);
        for name in ["caller", "target"] {
            assert!(!super::graph_bindings(reads.index(), &symbol(&reads, name))?.is_empty());
        }
        assert!(reads.static_edges_complete()?);
        assert!(reads.edge_identity_warning().is_some());
        Ok(())
    }

    /// One call hierarchy item naming `name` at `location`.
    fn item(location: Location, name: &str) -> lsp_types::CallHierarchyOutgoingCall {
        lsp_types::CallHierarchyOutgoingCall {
            to: lsp_types::CallHierarchyItem {
                name: name.to_owned(),
                kind: lsp_types::SymbolKind::FUNCTION,
                tags: None,
                detail: None,
                uri: location.uri,
                range: location.range,
                selection_range: location.range,
                data: None,
            },
            from_ranges: Vec::new(),
        }
    }

    #[test]
    fn graph_calls_keep_mapped_occurrences_when_an_endpoint_is_unaddressed() -> TestResult {
        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let source = "pub fn beacon() {}\npub fn larger() { beacon(); }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let mut valid = item(location(directory.path(), "lib.rs", 0, 7, 13), "beacon");
        valid
            .from_ranges
            .push(Range::new(Position::new(1, 18), Position::new(1, 24)));
        let absent = item(location(outside.path(), "lib.rs", 0, 7, 13), "outside");
        let report = CalleeReport {
            calls: vec![absent, valid],
            encoding: PositionEncoding::Utf16,
        };
        let caller = symbol(&reads, "larger");
        let roots = CalleeRoots::default();
        let held = super::CallGraphSource {
            seed_contribution: None,
            provider: EdgeProvider::Lsp,
            trees: [directory.path(), directory.path()],
            source,
            unit: crate::read::file_id(&ProjectPath::new("lib.rs")?),
            direction: rift_protocol::read::TraversalDirection::Out,
        };
        let graph = super::map_graph_calls(&reads, &roots, &caller, report, &held)?;
        assert!(!graph.complete);
        let [(target, sites)] = graph.local.as_slice() else {
            panic!("expected the mapped callee and its call site");
        };
        assert_eq!(target, &symbol(&reads, "beacon"));
        let [site] = sites.as_slice() else {
            panic!("expected one original call site");
        };
        assert_eq!(site.unit, held.unit);
        assert_eq!(
            source.get(usize::try_from(site.range.start)?..usize::try_from(site.range.end)?),
            Some("beacon")
        );
        Ok(())
    }

    #[test]
    fn graph_calls_keep_only_sites_owned_by_the_selected_callable() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source = "pub fn leaf() {}\npub fn root() { let nested = || { leaf(); }; leaf(); }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let line = source.lines().nth(1).ok_or("caller line")?;
        let nested = u32::try_from(line.find("leaf()").ok_or("nested call")?)?;
        let direct = u32::try_from(line.rfind("leaf()").ok_or("direct call")?)?;
        let mut call = item(location(directory.path(), "lib.rs", 0, 7, 11), "leaf");
        call.from_ranges = vec![
            Range::new(Position::new(1, nested), Position::new(1, nested + 4)),
            Range::new(Position::new(1, direct), Position::new(1, direct + 4)),
        ];
        let held = super::CallGraphSource {
            seed_contribution: None,
            provider: rift_protocol::read::EdgeProvider::Engine,
            trees: [directory.path(), directory.path()],
            source,
            unit: crate::read::file_id(&ProjectPath::new("lib.rs")?),
            direction: rift_protocol::read::TraversalDirection::Out,
        };
        let expected = u64::try_from(source.rfind("leaf()").ok_or("direct call")?)?;
        for (name, ranges, start) in [
            ("root", call.from_ranges.clone(), Some(expected)),
            ("root", vec![call.from_ranges[0]], None),
            (
                "nested",
                call.from_ranges.clone(),
                Some(u64::try_from(source.find("leaf();").ok_or("nested call")?)?),
            ),
        ] {
            let seed = symbol(&reads, name);
            let mut observed = call.clone();
            observed.from_ranges = ranges;
            let graph = super::map_graph_calls(
                &reads,
                &CalleeRoots::default(),
                &seed,
                CalleeReport {
                    calls: vec![observed],
                    encoding: PositionEncoding::Utf16,
                },
                &held,
            )?;
            if let Some(start) = start {
                let [(_, sites)] = graph.local.as_slice() else {
                    return Err("one callee".into());
                };
                assert_eq!(
                    sites.len(),
                    1,
                    "a nested closure owns its own call: {sites:?}"
                );
                assert_eq!(sites[0].range.start, start);
            } else {
                assert!(
                    graph.local.is_empty(),
                    "a filtered site is not an unlocated neighbor"
                );
            }
            assert!(graph.complete);
        }

        Ok(())
    }

    const INCOMING_CALLERS_SOURCE: &str = r"pub fn leaf() {}

pub fn only_nested() {
    let nested = || { leaf(); };
    nested();
}

pub fn both() {
    let inner = || { leaf(); };
    inner();
    leaf();
}

pub fn direct() {
    leaf();
}

pub fn siblings() {
    let first = || { leaf(); };
    let second = || { leaf(); };
    first();
    second();
}

pub fn unlocated() {}
";

    #[test]
    fn incoming_graph_calls_keep_the_physical_caller_of_each_site() -> TestResult {
        use rift_protocol::read::TraversalDirection;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let source = INCOMING_CALLERS_SOURCE;
        fs::write(root.join("lib.rs"), source)?;
        let reads = reads(root)?;
        let target = symbol(&reads, "leaf");
        let seed = rift_protocol::identity::SymbolAddress::parse(target.as_str())?;
        let unit = crate::read::file_id(&ProjectPath::new("lib.rs")?);
        // Rust-analyzer groups a named closure into its enclosing function's call item.
        let nested_site = Range::new(Position::new(3, 22), Position::new(3, 26));
        let inner_site = Range::new(Position::new(8, 21), Position::new(8, 25));
        let both_site = Range::new(Position::new(10, 4), Position::new(10, 8));
        let direct_site = Range::new(Position::new(14, 4), Position::new(14, 8));
        let first_site = Range::new(Position::new(18, 21), Position::new(18, 25));
        let second_site = Range::new(Position::new(19, 22), Position::new(19, 26));
        let mut only_nested = item(location(root, "lib.rs", 2, 7, 18), "only_nested");
        only_nested.from_ranges = vec![nested_site];
        let mut both = item(location(root, "lib.rs", 7, 7, 11), "both");
        both.from_ranges = vec![inner_site, both_site];
        let mut direct = item(location(root, "lib.rs", 13, 7, 13), "direct");
        direct.from_ranges = vec![direct_site];
        let mut siblings = item(location(root, "lib.rs", 17, 7, 15), "siblings");
        siblings.from_ranges = vec![first_site, second_site];
        let mut crossing = siblings.clone();
        crossing.from_ranges = vec![Range::new(first_site.start, second_site.end)];
        let mut unrelated = direct.clone();
        unrelated.from_ranges = vec![nested_site];
        let mut empty = direct.clone();
        empty.from_ranges = vec![Range::new(direct_site.start, direct_site.start)];
        let missing = item(location(root, "missing.rs", 0, 7, 14), "missing");
        let unlocated = item(location(root, "lib.rs", 24, 7, 16), "unlocated");
        let held = super::CallGraphSource {
            seed_contribution: None,
            trees: [root, root],
            source,
            unit: unit.clone(),
            direction: TraversalDirection::In,
            provider: EdgeProvider::Lsp,
        };
        let index = rift_lsp::LineIndex::new(source);
        let mut expected = BTreeMap::from([(symbol(&reads, "unlocated"), Vec::new())]);
        for (caller, range) in [
            ("nested", nested_site),
            ("inner", inner_site),
            ("both", both_site),
            ("direct", direct_site),
            ("first", first_site),
            ("second", second_site),
        ] {
            let start = index.byte_offset(PositionEncoding::Utf16, range.start)?;
            let end = index.byte_offset(PositionEncoding::Utf16, range.end)?;
            assert_eq!(source.get(start..end), Some("leaf"));
            expected.insert(
                symbol(&reads, caller),
                vec![rift_protocol::read::SourceUnitSpan {
                    unit: unit.clone(),
                    range: rift_protocol::read::TextRange {
                        start: u64::try_from(start)?,
                        end: u64::try_from(end)?,
                    },
                }],
            );
        }
        let valid = [only_nested, both, direct, siblings, unlocated];
        for omitted in [
            None,
            Some(crossing),
            Some(unrelated),
            Some(empty),
            Some(missing),
        ] {
            let complete = omitted.is_none();
            let calls = valid.iter().cloned().chain(omitted).collect();
            let answer = super::map_graph_calls(
                &reads,
                &CalleeRoots::default(),
                &seed,
                CalleeReport {
                    calls,
                    encoding: PositionEncoding::Utf16,
                },
                &held,
            )?;
            assert_eq!(
                answer.local.into_iter().collect::<BTreeMap<_, _>>(),
                expected
            );
            assert_eq!(answer.edges.len(), expected.len());
            for edge in answer.edges {
                assert_eq!(edge.to, target);
                assert_eq!(edge.provider, EdgeProvider::Lsp);
                let sites = expected.get(&edge.from).ok_or("stored call owner")?;
                assert_eq!(edge.occurrence.as_ref(), sites.first());
            }
            assert_eq!(answer.complete, complete);
        }
        Ok(())
    }

    /// Each callee maps to the declaration holding its name when the tree indexes that
    /// file; a vendored stub and a file below an installed package's root wait for the
    /// global API, and a file outside every root and a file the tree does not index are
    /// counted instead, one per call.
    #[test]
    fn callee_mapping_holds_project_and_package_callees_and_counts_the_rest() -> TestResult {
        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let installed = tempfile::tempdir()?;
        let source = "pub fn beacon() {}\n\npub fn larger() { beacon(); }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let beacon = location(directory.path(), "lib.rs", 0, 7, 13);
        let stub = Location {
            uri: "vendored://stdlib/json/__init__.pyi".parse()?,
            range: beacon.range,
        };
        let package = rift_core::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "serde".to_owned(),
            version: "1.0.228".to_owned(),
        };
        let roots = CalleeRoots::from_packages(vec![rift_lsp::uri::PackageRoot::new(
            TreeRoot::new(installed.path())?,
            package.clone(),
        )]);
        let calls = vec![
            item(beacon, "beacon"),
            item(stub, "loads"),
            item(
                location(installed.path(), "src/de.rs", 4, 11, 22),
                "deserialize",
            ),
            item(location(outside.path(), "lib.rs", 0, 7, 13), "beacon"),
            item(location(directory.path(), "absent.rs", 0, 0, 1), "absent"),
        ];
        let report = CalleeReport {
            calls,
            encoding: PositionEncoding::Utf16,
        };
        let caller = symbol(&reads, "larger");
        let mapped = map_callees(
            &reads,
            report,
            &caller,
            (&roots, &[directory.path()]),
            EdgeProvider::Lsp,
            None,
        )?;
        assert_eq!(mapped.callees, [symbol(&reads, "beacon")]);
        assert_eq!(mapped.dropped, 2);
        let held: Vec<(String, String, u32, u32)> = mapped
            .held
            .iter()
            .map(|callee| {
                (
                    format!("{}/{}", callee.package().manager(), callee.package().name()),
                    callee.path().as_str().to_owned(),
                    callee.position().line,
                    callee.position().character,
                )
            })
            .collect();
        assert_eq!(
            held,
            [
                (
                    "stdlib/python".to_owned(),
                    "json/__init__.pyi".to_owned(),
                    0,
                    7
                ),
                ("cargo/serde".to_owned(), "src/de.rs".to_owned(), 4, 11),
            ]
        );
        assert!(
            mapped
                .held
                .iter()
                .all(|callee| callee.encoding() == PositionEncoding::Utf16)
        );
        Ok(())
    }

    /// A callee range outside the served bytes is an engine answer fault.
    #[test]
    fn callee_mapping_names_an_unmappable_answer_an_engine_answer_fault() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let past_the_line = location(directory.path(), "lib.rs", 0, 80, 81);
        let caller = symbol(&reads, "beacon");
        {
            let calls = vec![item(past_the_line.clone(), "beacon")];
            let report = CalleeReport {
                calls,
                encoding: PositionEncoding::Utf16,
            };
            let roots = CalleeRoots::default();
            let Err(error) = map_callees(
                &reads,
                report,
                &caller,
                (&roots, &[directory.path()]),
                EdgeProvider::Lsp,
                None,
            ) else {
                panic!("an unmappable answer is refused");
            };
            assert!(
                error.slug() == errors::server::read_engine_answer::SLUG,
                "{error}"
            );
        }
        Ok(())
    }

    /// One callee a walk holds for the global API, from a typeshed stub the embedded
    /// engine names.
    fn held_stub(
        stub: &str,
        name: &str,
    ) -> Result<crate::callee::PackageCallee, Box<dyn std::error::Error>> {
        let caller =
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/python/app.py#hello")?;
        let uri: lsp_types::Uri = format!("vendored://stdlib/{stub}").parse()?;
        let call = crate::callee::NamedCallee {
            provider: EdgeProvider::Engine,
            uri: &uri,
            name,
            position: Position {
                line: 1,
                character: 4,
            },
            encoding: PositionEncoding::Utf8,
        };
        match crate::callee::callee_file(&CalleeRoots::default(), &[], &caller, call)? {
            crate::callee::CalleeFile::Package(held) => Ok(held),
            _ => Err("a typeshed stub is held for the global API".into()),
        }
    }

    /// A named callee ends one edge per declaration however many calls named it, carries
    /// the package declaration its hit reads, and every callee named nothing drops.
    #[test]
    fn named_package_callees_end_one_edge_each_and_the_rest_drop() -> TestResult {
        let caller =
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/python/app.py#hello")?;
        let len = SymbolAddress::parse("rift://symbol/python/builtins/len")
            .expect("canonical symbol FQDN");
        let python = rift_protocol::read::RuntimeIdentity {
            runtime: "cpython".to_owned(),
            version: "3.12.9".to_owned(),
        };
        let mut references = EngineReferences {
            package_callees: vec![
                held_stub("builtins.pyi", "len")?,
                held_stub("builtins.pyi", "len")?,
                held_stub("json/__init__.pyi", "loads")?,
            ],
            ..EngineReferences::default()
        };
        assert_eq!(references.package_callees().len(), 3);
        references.name_package_callees(|callee| {
            (callee.path().as_str() == "builtins.pyi").then(|| CalleeDeclaration {
                target_source: None,
                id: len.clone(),
                kind: ExactKind("function".to_owned()),
                origin: rift_core::SourceLocation::Stdlib {
                    runtime: Some(python.clone()),
                },
                revision: python.release().expect("runtime release"),
                target_origin: None,
            })
        });
        let edges: Vec<&SymbolAddress> = references
            .outgoing(&caller)
            .iter()
            .map(|edge| &edge.edge.to)
            .collect();
        assert_eq!(edges, [&len], "one edge per callee declaration");
        assert_eq!(references.dropped_callees, 1, "`loads` is named nothing");
        assert!(references.package_callees().is_empty());
        let declaration = references
            .package_declaration(&len)
            .ok_or("the edge's end is a package declaration")?;
        assert_eq!(
            declaration.unit.to_string(),
            "rift://source?namespace=stdlib&runtime=cpython&path=builtins.pyi"
        );
        assert_eq!(declaration.symbol.name, "len");
        assert_eq!(declaration.symbol.kind.0, "function", "the stored kind");

        references.package_callees = vec![held_stub("json/__init__.pyi", "loads")?];
        references.drop_package_callees();
        assert_eq!(references.dropped_callees, 2);
        assert!(references.package_callees().is_empty());

        references.package_callees = vec![held_stub("builtins.pyi", "len")?];
        references.degrade(super::engine_analysis_warning(
            rift_protocol::read::Language {
                name: "python".to_owned(),
                dialect: None,
            },
            "dropped",
        ));
        assert!(references.package_callees().is_empty());
        assert!(
            references.package_declaration(&len).is_none(),
            "a dropped contribution takes its package declarations with it"
        );
        Ok(())
    }

    /// The engine tier's warnings ride in wire order, and a dropped contribution takes
    /// what its answers said about callees and readiness with it.
    #[test]
    fn engine_warnings_name_dropped_callees_and_unconfirmed_engines_until_degraded() {
        let mut references = EngineReferences {
            dropped_callees: 2,
            unconfirmed: ["rust".to_owned(), "python".to_owned()].into(),
            ..EngineReferences::default()
        };
        let wire = serde_json::to_value(references.warnings()).expect("warnings serialize");
        assert_eq!(wire[0]["code"], "callees_dropped", "{wire}");
        assert_eq!(wire[0]["callees"], 2, "{wire}");
        assert_eq!(wire[1]["code"], "engine_readiness_unconfirmed", "{wire}");
        assert_eq!(wire[1]["processes"], json!(["python", "rust"]), "{wire}");
        assert!(
            wire[1]["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("`python`, `rust`")),
            "{wire}"
        );

        references.degrade(super::engine_analysis_warning(
            super::Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            "character out of range",
        ));
        let wire = serde_json::to_value(references.warnings()).expect("warnings serialize");
        assert_eq!(
            wire.as_array().map(Vec::len),
            Some(1),
            "only the dropped contribution is named: {wire}"
        );
        assert_eq!(wire[0]["code"], "engine_analysis_unavailable", "{wire}");
        assert!(EngineReferences::default().warnings().is_empty());
    }

    #[test]
    fn unresolved_registry_roots_keep_one_warning_when_engine_answers_are_dropped() {
        let mut references = EngineReferences {
            registry_unresolved: true,
            ..EngineReferences::default()
        };
        let warnings = references.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(
            matches!(&warnings[0], rift_protocol::read::ReadWarning::PackageContextDegraded { resolver, reason } if resolver == "cargo" && reason.len() < 256)
        );
        references.degrade(super::engine_analysis_warning(
            super::Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            "character out of range",
        ));
        let warnings = references.warnings();
        assert_eq!(warnings.len(), 2);
        assert!(
            matches!(&warnings[1], rift_protocol::read::ReadWarning::PackageContextDegraded { resolver, .. } if resolver == "cargo")
        );
    }

    /// An outgoing walk keeps the refusals an incoming walk draws: beside `rev`, beside
    /// `change`, and with `scope: "global"`.
    #[test]
    fn an_outgoing_walk_keeps_the_incoming_walk_refusals() {
        let seed = crate::traversal::tests::graph_identity("beacon");
        for (extra, slug, context_key, context_value) in [
            (
                json!({"revision": "main"}),
                errors::server::read_unsupported::SLUG,
                "capability",
                "traversal at a revision",
            ),
            (
                json!({"change": {"from": {"revision": "baseline"}}}),
                errors::server::read_unsupported::SLUG,
                "capability",
                crate::search::CHANGE_TRAVERSAL_CAPABILITY,
            ),
            (
                json!({"scope": "global"}),
                errors::server::read_invalid::SLUG,
                "violation",
                "the edge graph serves the project alone",
            ),
        ] {
            for direction in ["in", "out"] {
                let mut request = json!({"traversal": {"seed": seed, "direction": direction}});
                for (key, value) in extra.as_object().expect("an object") {
                    request[key] = value.clone();
                }
                let params: SearchParams =
                    serde_json::from_value(request.clone()).expect("search request");
                let refused =
                    crate::search::validate_search(&params).expect_err("the walk refuses");
                assert_eq!(refused.slug(), slug, "{request}: {refused}");
                assert!(
                    refused
                        .context()
                        .any(|(key, value)| key == context_key && value == context_value),
                    "{request}: {refused}"
                );
            }
        }
    }

    #[test]
    fn engine_uris_select_only_the_indexed_spelling() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("lib.rs"), "pub fn kept() {}")?;
        fs::write(root.join("cafe\u{301}.ts"), "export function beacon() {}")?;
        let reads = reads(root)?;
        let served = ProjectPath::new("café.ts")?;
        let file = reads.index().file(&served).ok_or("indexed file")?;
        let tree = TreeRoot::new(root)?;
        let uri = tree.document_uri(file.path())?;
        assert!(uri.as_str().ends_with("/cafe%CC%81.ts"));
        let named = tree.project_path(&uri)?;
        assert_eq!(named, served);
        assert!(super::engine_file(&reads, &named).is_some());
        let other = tree.project_path(&tree.document_uri(&served)?)?;
        assert!(super::engine_file(&reads, &other).is_none());
        Ok(())
    }

    fn reads(root: &std::path::Path) -> Result<ReadService, crate::RiftError> {
        let manifest = root.join("Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )
        .map_err(|source| {
            errors::index::workspace_filesystem()
                .path(&manifest)
                .source(source)
                .error()
        })?;
        ReadService::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
    }

    fn python_module_metadata(root: &std::path::Path, modules: &str) -> std::io::Result<()> {
        fs::write(
            root.join("pyproject.toml"),
            format!(
                "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules={modules}\n"
            ),
        )
    }

    fn symbol(reads: &ReadService, name: &str) -> SymbolAddress {
        crate::read::tests::declared_fqdn(reads, name).expect("symbol FQDN")
    }

    fn request(seed: &SymbolAddress) -> SearchParams {
        serde_json::from_value(json!({"target":"symbol","traversal":{"seed":seed,"direction":"in","kinds":["references"]}})).expect("traversal request")
    }

    fn location(root: &std::path::Path, path: &str, line: u32, start: u32, end: u32) -> Location {
        let tree = TreeRoot::new(root).expect("tree root");
        let path = ProjectPath::new(path).expect("project path");
        Location {
            uri: tree.document_uri(&path).expect("document URI"),
            range: Range {
                start: Position {
                    line,
                    character: start,
                },
                end: Position {
                    line,
                    character: end,
                },
            },
        }
    }

    fn pool(root: &std::path::Path, language: &str, configuration: LspConfiguration) -> EnginePool {
        let key = LspProcessKey::named("test");
        EnginePool::new(
            root,
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([(language.to_owned(), key)]),
        )
    }

    #[test]
    fn exact_name_range_ignores_attributes_comments_and_strings() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source =
            "#[beacon]\n/// beacon\npub fn /* beacon */ beacon() { let text = \"beacon\"; }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let file = reads
            .index()
            .file(&ProjectPath::new("lib.rs")?)
            .expect("indexed file");
        let declaration = file
            .syntax()
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "beacon")
            .expect("declaration");
        let offset = declaration_name_offset(file, declaration)?;
        assert_eq!(offset, source.find("beacon()").expect("name token"));
        let mut invalid = declaration.clone();
        invalid.name_range.as_mut().expect("name range").end = u64::MAX;
        assert!(declaration_name_offset(file, &invalid).is_err());
        invalid.name_range = None;
        assert!(declaration_name_offset(file, &invalid).is_err());
        Ok(())
    }

    #[test]
    fn definition_mapping_requires_a_declared_name() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn caller() -> u32 { 0 }\n",
        )?;
        let reads = reads(directory.path())?;
        let path = ProjectPath::new("lib.rs")?;
        let location = Range::new(Position::new(0, 19), Position::new(0, 22));
        assert!(
            super::project_definition(&reads, &path, (location, PositionEncoding::Utf8), false)?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn graph_reference_mapping_keeps_local_locations_beside_outside_locations() -> TestResult {
        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let target = symbol(&reads, "beacon");
        let report = ReferenceReport {
            definitions: BTreeMap::from([(
                super::reference_key(&location(directory.path(), "lib.rs", 1, 18, 24)),
                vec![location(directory.path(), "lib.rs", 0, 7, 13)],
            )])
            .into(),
            locations: vec![
                location(outside.path(), "other.rs", 0, 0, 3),
                location(directory.path(), "lib.rs", 0, 7, 13),
                location(directory.path(), "not_indexed.rs", 0, 0, 3),
                location(directory.path(), "lib.rs", 1, 18, 24),
            ],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        let answer = super::map_inventory_references(
            &reads,
            &target,
            report,
            directory.path(),
            true,
            EdgeProvider::Lsp,
        )?;
        assert!(answer.complete);
        assert_eq!(answer.occurrences.len(), 1);
        assert_eq!(
            answer.occurrences[0].enclosing,
            Some(symbol(&reads, "caller"))
        );
        assert_eq!(answer.occurrences[0].target, target);
        Ok(())
    }

    /// typescript-language-server names a quoted property key without its quotes, among
    /// the references of that key and as its definition.
    #[test]
    fn a_location_inside_the_declared_name_is_not_a_reference_to_it() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("headers.js"),
            "function value() { return 1; }\nvar headers = {\n  'etag': value()\n};\n",
        )?;
        let reads = reads(directory.path())?;
        let target = symbol(&reads, "etag");
        let key = location(directory.path(), "headers.js", 2, 3, 7);
        let report = ReferenceReport {
            definitions: BTreeMap::from([(super::reference_key(&key), vec![key.clone()])]).into(),
            locations: vec![key],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        let answer = super::map_inventory_references(
            &reads,
            &target,
            report,
            directory.path(),
            false,
            EdgeProvider::Lsp,
        )?;
        assert!(
            answer.occurrences.is_empty(),
            "the key's own name is no reference: {:?}",
            answer.occurrences
        );
        assert!(answer.complete);
        Ok(())
    }

    #[test]
    fn inventory_references_follow_definitions_for_two_seeds_in_one_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn first() {}\npub fn second() {}\npub fn caller() { first(); second(); unknown(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let first = symbol(&reads, "first");
        let second = symbol(&reads, "second");
        let locations = vec![
            location(directory.path(), "lib.rs", 2, 18, 23),
            location(directory.path(), "lib.rs", 2, 27, 33),
            location(directory.path(), "lib.rs", 2, 37, 44),
        ];
        let definitions = BTreeMap::from([
            (
                super::reference_key(&locations[0]),
                vec![location(directory.path(), "lib.rs", 0, 7, 12)],
            ),
            (
                super::reference_key(&locations[1]),
                vec![location(directory.path(), "lib.rs", 1, 7, 13)],
            ),
        ]);
        // A server can return the same structural-property occurrences for both seeds.
        let mut mapping = super::ReferenceMapping::new(
            &reads,
            directory.path(),
            PositionEncoding::Utf8,
            EdgeProvider::Lsp,
        )?;
        for (target, start) in [(first, 55), (second, 64)] {
            let report = ReferenceReport {
                definitions: definitions.clone().into(),
                locations: locations.clone(),
                encoding: PositionEncoding::Utf8,
                full: true,
            };
            let answer =
                super::map_inventory_references_with_mapping(&target, report, true, &mut mapping)?;
            assert_eq!(answer.occurrences.len(), 1, "{answer:?}");
            assert_eq!(answer.occurrences[0].target, target);
            assert_eq!(answer.occurrences[0].source.range.start, start);
            assert!(!answer.complete);
            assert_eq!(answer.edge_warnings.len(), 1);
        }
        assert_eq!(
            mapping.line_index_builds, 1,
            "one captured file is indexed once across seeds"
        );
        assert_eq!(
            mapping.definition_resolutions, 2,
            "each returned definition is resolved once across seeds"
        );
        Ok(())
    }

    #[test]
    fn reference_mapping_retains_cross_file_callers_and_deduplicates() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\nmod caller;\n",
        )?;
        fs::write(
            directory.path().join("caller.rs"),
            "pub fn caller() { beacon(); beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let seed = symbol(&reads, "beacon");
        let target = rift_protocol::identity::SymbolAddress::parse(seed.as_str())?;
        let own = location(directory.path(), "lib.rs", 0, 7, 13);
        let caller = location(directory.path(), "caller.rs", 0, 18, 24);
        let other = location(directory.path(), "caller.rs", 0, 28, 34);
        let canonical = location(reads.index().root(), "caller.rs", 0, 18, 24);
        let report = ReferenceReport {
            definitions: BTreeMap::new().into(),
            locations: vec![own, caller.clone(), other, caller, canonical],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        let edges = map_references(&reads, &target, report, directory.path(), EdgeProvider::Lsp)?;
        let occurrences: Vec<_> = edges
            .iter()
            .map(|hop| {
                hop.edge
                    .occurrence
                    .as_ref()
                    .map(|span| (span.range.start, span.range.end))
            })
            .collect();
        assert_eq!(occurrences, [Some((18, 24)), Some((28, 34))]);
        for hop in &edges {
            assert_eq!(hop.edge.from, symbol(&reads, "caller"));
            assert_eq!(hop.edge.to, seed);
            assert_eq!(
                hop.edge.kinds,
                vec![rift_protocol::read::EdgeKind::References]
            );
        }
        Ok(())
    }

    #[test]
    fn reference_mapping_refuses_invalid_ranges() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let seed = symbol(&reads, "beacon");
        for (start, end) in [(80, 81), (10, 2)] {
            let report = ReferenceReport {
                definitions: BTreeMap::new().into(),
                locations: vec![location(directory.path(), "lib.rs", 0, start, end)],
                encoding: PositionEncoding::Utf16,
                full: true,
            };
            assert!(
                map_references(&reads, &seed, report, directory.path(), EdgeProvider::Lsp).is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn reference_mapping_skips_unindexed_files_and_refuses_non_file_uris() -> TestResult {
        let directory = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let target = symbol(&reads, "beacon");
        let report = ReferenceReport {
            definitions: BTreeMap::new().into(),
            locations: vec![
                location(outside.path(), "lib.rs", 0, 0, 1),
                location(directory.path(), "absent.rs", 0, 0, 1),
            ],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        assert!(
            map_references(&reads, &target, report, directory.path(), EdgeProvider::Lsp)?
                .is_empty()
        );
        let mut refused = location(directory.path(), "lib.rs", 0, 0, 1);
        refused.uri = "https://example.com/lib.rs".parse()?;
        let report = ReferenceReport {
            definitions: BTreeMap::new().into(),
            locations: vec![refused],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        let error = map_references(&reads, &target, report, directory.path(), EdgeProvider::Lsp)
            .expect_err("scheme refused");
        assert_eq!(error.slug(), errors::lsp::uri_scheme_refused::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "scheme" && value == "https" })
        );
        Ok(())
    }

    /// An unmappable answer degrades; every other mapping failure still
    /// refuses, because it says nothing about what revision the engine holds.
    #[test]
    fn only_an_unmappable_answer_degrades_the_engine_contribution() {
        let language = super::Language {
            name: "rust".to_owned(),
            dialect: None,
        };
        assert!(matches!(
            super::symbol_references(Ok(Vec::new()), language.clone(), None),
            Ok(super::SymbolReferences::Resolved { edges, .. }) if edges.is_empty()
        ));
        let unmapped = super::symbol_references(
            errors::server::read_engine_answer()
                .operation("engine references")
                .detail("character out of range")
                .fail(),
            language.clone(),
            None,
        );
        assert!(matches!(
            unmapped,
            Ok(super::SymbolReferences::Unmapped { detail, .. })
                if detail.contains("character out of range")
        ));
        let refused = super::symbol_references(
            errors::server::read_task()
                .operation("reference URI conversion")
                .detail("scheme refused")
                .fail(),
            language,
            None,
        );
        assert!(
            refused.is_err(),
            "a failure that is not the engine's revision still refuses the read"
        );
    }

    #[tokio::test]
    async fn reference_sources_require_indexed_declaration_name_ranges() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("settings.toml"), "beacon = 7\n")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(json!({"command":"/refused-engine"}))?;
        let engines = pool(directory.path(), "toml", configuration);
        assert_eq!(
            crate::read::tests::declared_fqdn(&reads, "beacon")?.as_str(),
            "rift://symbol/toml/settings.toml#beacon"
        );
        let language = rift_protocol::read::Language::from_identity_segment("toml")?;
        let identity = |name: &str| {
            rift_protocol::identity::SymbolAddress::new(
                &language,
                &rift_protocol::identity::SymbolPath::file("settings.toml", vec![name.to_owned()]),
            )
        };
        let target = identity("beacon")?;
        let file = reads
            .index()
            .file(&ProjectPath::new("settings.toml")?)
            .expect("indexed file");
        assert!(
            file.syntax()
                .symbols()
                .iter()
                .all(|symbol| symbol.name_range.is_none())
        );
        assert!(matches!(
            Box::pin(super::resolve_symbol_references(
                &reads,
                &engines,
                &target,
                far()
            ))
            .await?,
            super::SymbolReferences::NotServed
        ));
        let absent = identity("absent")?;
        assert!(matches!(
            Box::pin(super::resolve_symbol_references(
                &reads,
                &engines,
                &absent,
                far()
            ))
            .await?,
            super::SymbolReferences::NotServed
        ));
        assert_eq!(
            engines.state_for_key(&LspProcessKey::named("test")),
            Some(rift_protocol::map::LspState::Stopped)
        );
        Ok(())
    }

    #[tokio::test]
    async fn embedded_references_resolve_two_incoming_depths() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("main.py"),
            "def beacon() -> int:\n    return 7\n\ndef caller() -> int:\n    return beacon()\n\ndef outer() -> int:\n    return caller()\n",
        )?;
        python_module_metadata(directory.path(), "['main']")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(
            json!({"embedded":"ty","retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}}),
        )?;
        let engines = pool(directory.path(), "python", configuration);
        let mut params = request(&symbol(&reads, "beacon"));
        params.traversal.as_mut().expect("traversal").depth = 2;
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let references = result?;
        let seed = symbol(&reads, "beacon");
        let caller = symbol(&reads, "caller");
        assert_eq!(
            references.incoming[&seed][0].edge.from.as_str().to_owned(),
            caller.as_str()
        );
        assert_eq!(
            references.incoming[&caller][0].edge.from,
            symbol(&reads, "outer")
        );
        let answer =
            reads.search_with_references(&params, &StoreAnswer::identifier_only(), &references)?;
        assert_eq!(answer.results.len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn engine_sources_select_later_configured_bindings_across_pages() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )?;
        fs::write(
            directory.path().join("index.js"),
            "export function open(path) {}\n",
        )?;
        fs::write(
            directory.path().join("index.d.ts"),
            "export declare function open(path: string): void;\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default().with_read_bounds(32)?,
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let identity = SymbolAddress::parse("rift://symbol/javascript/beacon#open")?;
        let bindings = super::graph_bindings(reads.index(), &identity)?;
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].file.path().as_str(), "index.d.ts");
        let configuration: LspConfiguration =
            serde_json::from_value(json!({"command":"/unstarted-engine"}))?;
        let javascript = pool(directory.path(), "javascript", configuration.clone());
        let sources = super::reference_sources(&reads, &javascript, &identity)?;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].1.path().as_str(), "index.js");
        let key = LspProcessKey::named("test");
        let engines = EnginePool::new(
            directory.path(),
            BTreeMap::from([(key.clone(), configuration)]),
            BTreeMap::from([
                ("typescript".to_owned(), key.clone()),
                ("javascript".to_owned(), key),
            ]),
        );
        assert_eq!(
            super::reference_sources(&reads, &engines, &identity)?.len(),
            2
        );
        Ok(())
    }

    #[cfg(unix)]
    fn binding_engine_payloads(
        root: &std::path::Path,
        source: &str,
        name: &str,
        encoding: PositionEncoding,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let at = |needle: &str, encoding| -> Result<Location, Box<dyn std::error::Error>> {
            let start = source.find(needle).ok_or("fixture token")?;
            let name = needle.split('(').next().ok_or("fixture name")?;
            let lines = rift_lsp::position::LineIndex::new(source);
            let mut at = location(root, "index.js", 0, 0, 0);
            at.range = Range::new(
                lines.position(encoding, start)?,
                lines.position(encoding, start + name.len())?,
            );
            Ok(at)
        };
        let references = |name: &str, encoding| -> Result<String, Box<dyn std::error::Error>> {
            let line = format!("function {name}() {{ beacon();");
            let start =
                source.find(&line).ok_or("fixture caller")? + line.len() - "beacon();".len();
            let lines = rift_lsp::position::LineIndex::new(source);
            let mut named = location(root, "index.js", 0, 0, 0);
            named.range = Range::new(
                lines.position(encoding, start)?,
                lines.position(encoding, start + 6)?,
            );
            let shared = source.rfind("beacon();").ok_or("shared reference")?;
            let mut common = named.clone();
            common.range = Range::new(
                lines.position(encoding, shared)?,
                lines.position(encoding, shared + 6)?,
            );
            Ok(serde_json::to_string(&[named, common])?)
        };
        let calls = |name: &str, encoding| -> Result<String, Box<dyn std::error::Error>> {
            Ok(serde_json::to_string(&[
                item(at(&format!("{name}()"), encoding)?, name),
                item(at("shared()", encoding)?, "shared"),
            ])?)
        };
        Ok((references(name, encoding)?, calls(name, encoding)?))
    }

    #[cfg(unix)]
    fn binding_engine_fixture() -> Result<
        (
            tempfile::TempDir,
            tempfile::TempDir,
            ReadService,
            EnginePool,
        ),
        Box<dyn std::error::Error>,
    > {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )?;
        let source = "export function beacon() {}\n/* 🦀 */ export function first() { beacon(); }\n/* 🦀 */ export function second() { beacon(); }\n/* 🦀 */ export function shared() { beacon(); }\n";
        fs::write(directory.path().join("index.js"), source)?;
        fs::write(
            directory.path().join("index.d.ts"),
            "export declare function beacon(): void;\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let seed = symbol(&reads, "beacon");
        assert_eq!(super::graph_bindings(reads.index(), &seed)?.len(), 2);
        let engine = tempfile::tempdir()?;
        let script = engine.path().join("bindings.sh");
        let (first_references, first_calls) =
            binding_engine_payloads(directory.path(), source, "first", PositionEncoding::Utf8)?;
        let (second_references, second_calls) =
            binding_engine_payloads(directory.path(), source, "second", PositionEncoding::Utf16)?;
        let text = r#"first_references='FIRST_REFERENCES'
second_references='SECOND_REFERENCES'
first_calls='FIRST_CALLS'
second_calls='SECOND_CALLS'
encoding=$1
case "$encoding" in utf-8) references=$first_references; calls=$first_calls ;; *) references=$second_references; calls=$second_calls ;; esac
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"positionEncoding\":\"$encoding\",\"referencesProvider\":true,\"callHierarchyProvider\":true}}}" ;;
    *'"method":"textDocument/references"'*)
      result=$references
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}" ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      case "$encoding" in utf-8) start=24; end=30 ;; *) start=16; end=22 ;; esac
      line=0
      uri=${body#*\"uri\":\"}; uri=${uri%%\"*}
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"name\":\"beacon\",\"kind\":12,\"uri\":\"$uri\",\"range\":{\"start\":{\"line\":$line,\"character\":$start},\"end\":{\"line\":$line,\"character\":$end}},\"selectionRange\":{\"start\":{\"line\":$line,\"character\":$start},\"end\":{\"line\":$line,\"character\":$end}}}]}" ;;
    *'"method":"callHierarchy/outgoingCalls"'*)
      result=$calls
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}" ;;
    *'"method":"exit"'*) break ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#
            .replace("FIRST_REFERENCES", &first_references)
            .replace("SECOND_REFERENCES", &second_references)
            .replace("FIRST_CALLS", &first_calls)
            .replace("SECOND_CALLS", &second_calls);
        fs::write(&script, text)?;
        let configuration = |encoding| {
            serde_json::from_value(json!({
                "command": ["sh", script.display().to_string(), encoding], "settle_delay": "1ms",
                "retry": {"attempts": 2, "delay": "1ms", "delay_limit": "1ms"}
            }))
        };
        let typescript = LspProcessKey::named("typescript");
        let javascript = LspProcessKey::named("javascript");
        let engines = EnginePool::new(
            directory.path(),
            BTreeMap::from([
                (typescript.clone(), configuration("utf-8")?),
                (javascript.clone(), configuration("utf-16")?),
            ]),
            BTreeMap::from([
                ("typescript".to_owned(), typescript),
                ("javascript".to_owned(), javascript),
            ]),
        );
        Ok((directory, engine, reads, engines))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engine_walks_merge_every_binding_and_deduplicate_shared_facts() -> TestResult {
        let (_directory, _engine, reads, engines) = binding_engine_fixture()?;
        let seed = symbol(&reads, "beacon");
        for (params, incoming) in [(request(&seed), true), (outgoing_request(&seed), false)] {
            let answer =
                Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
            let answer = answer?;
            assert!(answer.analysis_unavailable().is_none());
            let hops = if incoming {
                &answer.incoming[&seed]
            } else {
                &answer.outgoing[&seed]
            };
            let neighbors = hops
                .iter()
                .map(|hop| {
                    if incoming {
                        hop.edge.from.clone()
                    } else {
                        hop.edge.to.clone()
                    }
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                neighbors,
                ["first", "second", "shared"]
                    .map(|name| symbol(&reads, name))
                    .into()
            );
            assert_eq!(hops.len(), 3, "a shared fact occurs once");
        }
        engines.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn engine_reference_locations_are_deduplicated_without_a_cut() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let count = 10_000 + 1;
        let locations = vec![location(directory.path(), "lib.rs", 1, 18, 24); count];
        let locations = serde_json::to_string(&locations)?;
        let script = directory.path().join("edge_responses.sh");
        let engine = r#"locations='$EDGE_LOCATIONS'
frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true}}}" ;;
    *'"method":"exit"'*) break ;;
    *'"method":"textDocument/references"'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$locations}" ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#.replace("$EDGE_LOCATIONS", &locations);
        fs::write(&script, engine)?;
        let mut fixture = super::process_lifecycle::retrying(
            super::process_lifecycle::answers(&[], &["rust"]),
            2,
        );
        fixture.configuration.command = Some(
            rift_protocol::configuration::CommandInput::ProgramAndArguments(vec![
                "sh".to_owned(),
                "edge_responses.sh".to_owned(),
            ]),
        );
        let engines = pool(directory.path(), "rust", fixture.configuration);
        let result = Box::pin(resolve_engine_references(
            &reads,
            &engines,
            &request(&symbol(&reads, "beacon")),
            walk(),
        ))
        .await;
        engines.shutdown().await;
        let references = result?;
        assert!(!references.incoming.is_empty());
        assert!(references.analysis_unavailable().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn reference_edges_keep_results_across_engine_requests() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("main.py"),
            "def beacon() -> int:\n    return 7\n\ndef caller() -> int:\n    return beacon()\n",
        )?;
        python_module_metadata(directory.path(), "['main']")?;
        let reads = reads(directory.path())?;
        let target = symbol(&reads, "beacon");
        let prior = symbol(&reads, "caller");
        let report = ReferenceReport {
            definitions: BTreeMap::new().into(),
            locations: vec![location(directory.path(), "main.py", 4, 11, 17)],
            encoding: PositionEncoding::Utf16,
            full: true,
        };
        let edge =
            map_references(&reads, &target, report, directory.path(), EdgeProvider::Lsp)?.remove(0);
        let prior_edges = (0..10_000)
            .map(|index| {
                let mut edge = edge.clone();
                edge.edge.from = SymbolAddress::parse(
                    &(format!("rift://symbol/python/prior.py#caller_{index}")),
                )
                .expect("canonical symbol FQDN");
                edge.edge.to = SymbolAddress::parse(prior.as_str()).expect("canonical symbol FQDN");
                edge
            })
            .collect();
        let mut references =
            EngineReferences::from_incoming(BTreeMap::from([(prior.clone(), prior_edges)]));
        let configuration = serde_json::from_value(
            json!({"embedded":"ty","retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}}),
        )?;
        let engines = pool(directory.path(), "python", configuration);
        let mut requested = std::collections::BTreeSet::from([prior]);
        let result = Box::pin(super::extend_references(
            &reads,
            &engines,
            &mut references,
            vec![target.clone()],
            &mut requested,
            far(),
        ))
        .await;
        engines.shutdown().await;
        assert!(result?.is_none());
        assert!(references.incoming.contains_key(&target));
        Ok(())
    }

    #[test]
    fn references_reject_another_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let references = EngineReferences {
            revision: Some("other".to_owned()),
            ..EngineReferences::default()
        };
        let refused = reads
            .search_with_references(
                &request(&symbol(&reads, "beacon")),
                &StoreAnswer::identifier_only(),
                &references,
            )
            .expect_err("references from another publication are refused");
        assert_eq!(refused.slug(), errors::server::read_unavailable::SLUG);
        assert!(
            refused
                .context()
                .any(|(key, value)| { key == "operation" && value == "engine references" })
        );
        assert!(refused.context().any(|(key, value)| {
            key == "detail" && value == "source revision changed before search"
        }));
        Ok(())
    }

    #[tokio::test]
    async fn no_selected_engine_refuses_the_walk() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let params = request(&symbol(&reads, "beacon"));
        let engines = EnginePool::new(directory.path(), BTreeMap::new(), BTreeMap::new());
        assert!(!super::uses_engine_references(&reads, &engines, &params)?);
        let references =
            Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await?;
        assert!(references.is_empty());
        let refused = reads
            .search_with_references(&params, &StoreAnswer::identifier_only(), &references)
            .expect_err("no engine answered, so the walk has no edge source");
        assert_eq!(refused.slug(), errors::server::read_unsupported::SLUG);
        assert!(refused.context().any(|(key, value)| {
            key == "capability" && value == crate::traversal::TRAVERSAL_CAPABILITY
        }));
        Ok(())
    }

    #[tokio::test]
    async fn configured_engine_failure_preserves_its_error() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(
            json!({"command":"/refused-engine","retry":{"attempts":1},"restart":{"attempts":0}}),
        )?;
        let engines = pool(directory.path(), "rust", configuration);
        let result = Box::pin(resolve_engine_references(
            &reads,
            &engines,
            &request(&symbol(&reads, "beacon")),
            walk(),
        ))
        .await;
        engines.shutdown().await;
        let error = result.expect_err("absolute program is refused");
        assert_eq!(error.slug(), errors::lsp::engine_program_absolute::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "program" && value == "/refused-engine" })
        );
        Ok(())
    }

    #[tokio::test]
    async fn embedded_engine_resolves_cross_file_reference_without_writes() -> TestResult {
        let directory = tempfile::tempdir()?;
        let declaration = "def beacon() -> int:\n    return 7\n";
        let caller = "from helper import beacon\n\ndef caller() -> int:\n    return beacon()\n";
        fs::write(directory.path().join("helper.py"), declaration)?;
        fs::write(directory.path().join("main.py"), caller)?;
        python_module_metadata(directory.path(), "['main','helper']")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(
            json!({"embedded":"ty","retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}}),
        )?;
        let engines = pool(directory.path(), "python", configuration);
        let params = request(&symbol(&reads, "beacon"));
        let resolved = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let references = resolved?;
        assert!(
            !references.is_empty(),
            "engine must contribute the cross-file reference"
        );
        let answer =
            reads.search_with_references(&params, &StoreAnswer::identifier_only(), &references)?;
        assert!(
            answer
                .results
                .iter()
                .any(|hit| hit.path.as_ref().is_some_and(|path| path.0 == "main.py"))
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("helper.py"))?,
            declaration
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("main.py"))?,
            caller
        );
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn absent_references_capability_refuses_the_walk() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\npub fn caller() { beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let params = request(&symbol(&reads, "beacon"));
        let mut fixture = super::process_lifecycle::answers(&[], &["rust"]);
        let rift_protocol::configuration::CommandInput::ProgramAndArguments(command) = fixture
            .configuration
            .command
            .as_mut()
            .expect("process command")
        else {
            panic!("fixture uses arguments");
        };
        command[2] = command[2].replace("referencesProvider\":true", "referencesProvider\":null");
        // true and null have identical byte lengths, so the fixture's frame stays valid.
        let engines = pool(directory.path(), "rust", fixture.configuration);
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let references = result?;
        assert!(references.is_empty());
        let refused = reads
            .search_with_references(&params, &StoreAnswer::identifier_only(), &references)
            .expect_err("an engine without the references capability answers no edge");
        assert_eq!(refused.slug(), errors::server::read_unsupported::SLUG);
        assert!(refused.context().any(|(key, value)| {
            key == "capability" && value == crate::traversal::TRAVERSAL_CAPABILITY
        }));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engine_refusal_remains_a_typed_read_failure() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let response = super::process_lifecycle::refused_response(1, -32602, "references refused");
        let mut fixture = super::process_lifecycle::answers(&[response], &["rust"]);
        fixture.retry.attempts = 1;
        let engines = pool(directory.path(), "rust", fixture.configuration);
        let result = Box::pin(resolve_engine_references(
            &reads,
            &engines,
            &request(&symbol(&reads, "beacon")),
            walk(),
        ))
        .await;
        engines.shutdown().await;
        let error = result.expect_err("engine refused references");
        assert_eq!(error.slug(), errors::lsp::engine_refused_terminal::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "method" && value == "textDocument/references" })
        );
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "code" && value == "-32602" })
        );
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "message" && value == "references refused" })
        );
        Ok(())
    }
    #[tokio::test]
    async fn invalid_search_refuses_before_selected_engine_launch() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(json!({"command":"/refused-engine"}))?;
        let engines = pool(directory.path(), "rust", configuration);
        let base = request(&symbol(&reads, "beacon"));
        for invalid in [
            json!({"scope":"global"}),
            json!({"query":""}),
            json!({"max_results":0}),
            json!({"paths":{"include":["["]}}),
        ] {
            let mut value = serde_json::to_value(&base)?;
            value
                .as_object_mut()
                .expect("request")
                .extend(invalid.as_object().expect("overrides").clone());
            let params = serde_json::from_value(value)?;
            let expected = reads
                .search(&params, &StoreAnswer::identifier_only())
                .expect_err("invalid search");
            let error = Box::pin(resolve_engine_references(&reads, &engines, &params, walk()))
                .await
                .expect_err("invalid search before engine");
            assert_eq!(error.slug(), expected.slug());
            assert_eq!(
                error.context().collect::<Vec<_>>(),
                expected.context().collect::<Vec<_>>()
            );
            assert_eq!(error.detail(), expected.detail());
        }
        engines.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn resolved_empty_references_answer_an_empty_walk() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("helper.py"),
            "def beacon() -> int:\n    return 7\n",
        )?;
        python_module_metadata(directory.path(), "['helper']")?;
        let reads = ReadService::build_with_languages(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &rift_core::LanguageFileSelections::default(),
            HistoryConfiguration::default(),
            rift_protocol::dependencies::DependenciesConfiguration::default(),
        )?;
        let configuration = serde_json::from_value(
            json!({"embedded":"ty","retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}}),
        )?;
        let engines = pool(directory.path(), "python", configuration);
        let params = request(&symbol(&reads, "beacon"));
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let references = result?;
        assert!(references.is_empty());
        let seed = params
            .traversal
            .as_ref()
            .and_then(|traversal| traversal.seed.as_ref())
            .expect("the request names a seed");
        assert!(references.resolved(seed));
        assert!(
            reads
                .search_with_references(&params, &StoreAnswer::identifier_only(), &references)?
                .results
                .is_empty()
        );
        Ok(())
    }
    #[test]
    fn engine_eligibility_preserves_indexed_only_searches() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let configuration = serde_json::from_value(json!({"command":"/refused-engine"}))?;
        let engines = pool(directory.path(), "rust", configuration);
        let base = request(&symbol(&reads, "beacon"));
        assert!(super::uses_engine_references(&reads, &engines, &base)?);
        let mut calls = base.clone();
        calls.traversal.as_mut().expect("traversal").kinds =
            vec![rift_protocol::read::EdgeKind::Calls];
        let mut files = base;
        files.target = rift_protocol::read::SearchParamsTarget::File;
        for params in [calls, files] {
            assert!(!super::uses_engine_references(&reads, &engines, &params)?);
        }
        assert_eq!(
            engines.state_for_key(&LspProcessKey::named("test")),
            Some(rift_protocol::map::LspState::Stopped)
        );
        Ok(())
    }

    #[test]
    fn depth_two_reaches_engine_configured_caller_of_unconfigured_seed() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn leaf() {}\npub fn branch() { leaf(); }\npub fn top() { branch(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let seed = SymbolAddress::parse(symbol(&reads, "leaf").as_str())?;
        let caller = SymbolAddress::parse(symbol(&reads, "branch").as_str())?;
        let mut traversal = request(&seed).traversal.expect("traversal");
        traversal.kinds = vec![rift_protocol::read::EdgeKind::Calls];
        let selected = |identity: &SymbolAddress| identity == &caller;
        assert!(!selected(&seed));
        assert!(!super::reachable_reference_source(
            &reads,
            &seed,
            &traversal,
            |identity| Ok(selected(identity))
        )?);
        traversal.depth = 2;
        assert!(super::reachable_reference_source(
            &reads,
            &seed,
            &traversal,
            |identity| Ok(selected(identity))
        )?);
        traversal.kinds = vec![rift_protocol::read::EdgeKind::Implements];
        assert!(!super::reachable_reference_source(
            &reads,
            &seed,
            &traversal,
            |identity| Ok(selected(identity))
        )?);
        Ok(())
    }

    /// A `sh` engine answering each request from its method alone: `initialize` with the
    /// capabilities `CAPABILITIES` spells, a call hierarchy prepare through the `PREPARE`
    /// step, outgoing calls through the `OUTGOING` step, `exit` by exiting, and every other
    /// request, `shutdown` included, with `null`.
    #[cfg(unix)]
    const METHOD_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in *'"uri":"'*) uri=${body#*\"uri\":\"}; uri=${uri%%\"*} ;; *) uri= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":CAPABILITIES}}" ;;
    *'"method":"textDocument/prepareCallHierarchy"'*)
      PREPARE ;;
    *'"method":"callHierarchy/outgoingCalls"'*)
      OUTGOING ;;
    *'"method":"exit"'*)
      exit 0 ;;
    *'"id":'[0-9]*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn graph_references_keep_only_captured_engine_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon() {}\nfn caller() { beacon(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let locations = vec![
            location(directory.path(), "lib.rs", 1, 14, 20),
            location(directory.path(), "excluded.rs", 0, 0, 6),
        ];
        let payload = serde_json::to_string(&locations)?.replace('"', "\\\"");
        let definition = serde_json::to_string(&[location(directory.path(), "lib.rs", 0, 7, 13)])?
            .replace('"', "\\\"");
        let step = format!(
            "    *'\"method\":\"textDocument/references\"'*)\n      frame \"{{\\\"jsonrpc\\\":\\\"2.0\\\",\\\"id\\\":$id,\\\"result\\\":{payload}}}\" ;;\n    *'\"method\":\"textDocument/definition\"'*)\n      frame \"{{\\\"jsonrpc\\\":\\\"2.0\\\",\\\"id\\\":$id,\\\"result\\\":{definition}}}\" ;;\n    *'\"method\":\"exit\"'*)"
        );
        let script = directory.path().join("engine.sh");
        let text = METHOD_ENGINE
            .replace(
                "CAPABILITIES",
                r#"{\"referencesProvider\":true,\"definitionProvider\":true}"#,
            )
            .replace("PREPARE", ":")
            .replace("OUTGOING", ":")
            .replace("    *'\"method\":\"exit\"'*)", &step);
        fs::write(&script, text)?;
        let configuration = serde_json::from_value(json!({
            "command": ["sh", script.display().to_string()],
            "settle_delay": "1ms",
            "retry": {"attempts": 2, "delay": "1ms", "delay_limit": "1ms"}
        }))?;
        let engines = pool(directory.path(), "rust", configuration);
        let target = symbol(&reads, "beacon");
        let result = Box::pin(super::graph_references(
            &reads,
            &engines,
            &target,
            true,
            far(),
        ))
        .await;
        engines.shutdown().await;
        let answer = result?;
        assert!(answer.complete, "{answer:?}");
        assert_eq!(answer.occurrences.len(), 1, "{answer:?}");
        assert_eq!(
            answer.occurrences[0].enclosing,
            Some(symbol(&reads, "caller"))
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graph_calls_restore_only_independently_confirmed_callee_sites() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn leaf() {}\npub fn other() {}\npub fn root() { leaf(); }\n",
        )?;
        let reads = reads(directory.path())?;
        let uri = location(directory.path(), "lib.rs", 2, 7, 11).uri;
        let range = json!({"start":{"line":2,"character":7},"end":{"line":2,"character":11}});
        let prepared =
            json!([{"name":"root","kind":12,"uri":uri,"range":range,"selectionRange":range}]);
        let mut outgoing = item(location(directory.path(), "lib.rs", 1, 7, 12), "other");
        outgoing
            .from_ranges
            .push(Range::new(Position::new(2, 16), Position::new(2, 20)));
        let response = |value: &serde_json::Value| -> Result<String, Box<dyn std::error::Error>> {
            let payload = serde_json::to_string(value)?.replace('"', "\\\"");
            Ok(format!(
                "frame \"{{\\\"jsonrpc\\\":\\\"2.0\\\",\\\"id\\\":$id,\\\"result\\\":{payload}}}\""
            ))
        };
        for confirmed in [false, true] {
            let references = if confirmed {
                serde_json::to_value([location(directory.path(), "lib.rs", 2, 16, 20)])?
            } else {
                json!([])
            };
            let reference_step = format!(
                "    *'\"method\":\"textDocument/references\"'*)\n      references_read=1\n      {} ;;\n    *'\"method\":\"textDocument/definition\"'*)\n      if [ \"$references_read\" = 1 ]; then {} ; else {} ; fi ;;\n    *'\"method\":\"exit\"'*)",
                response(&references)?,
                response(&serde_json::to_value([location(
                    directory.path(),
                    "lib.rs",
                    0,
                    7,
                    11
                )])?)?,
                response(&serde_json::to_value([location(
                    directory.path(),
                    "lib.rs",
                    1,
                    7,
                    12
                )])?)?,
            );
            let text = METHOD_ENGINE
                .replace(
                    "CAPABILITIES",
                    r#"{\"referencesProvider\":true,\"definitionProvider\":true,\"callHierarchyProvider\":true}"#,
                )
                .replace("PREPARE", &response(&prepared)?)
                .replace("OUTGOING", &response(&serde_json::to_value([&outgoing])?)?)
                .replace("    *'\"method\":\"exit\"'*)", &reference_step);
            let engine = tempfile::tempdir()?;
            let script = engine.path().join("engine.sh");
            fs::write(&script, text)?;
            let configuration = serde_json::from_value(json!({
                "command":["sh",script.display().to_string()], "settle_delay":"1ms",
                "retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}
            }))?;
            let engines = pool(directory.path(), "rust", configuration);
            let result = Box::pin(super::graph_calls(
                &reads,
                &engines,
                &CalleeRoots::default(),
                &symbol(&reads, "root"),
                rift_protocol::read::TraversalDirection::Out,
                far(),
            ))
            .await;
            engines.shutdown().await;
            let graph = result?;
            assert!(
                !graph.complete,
                "the original disagreement remains incomplete"
            );
            assert_eq!(
                graph
                    .local
                    .iter()
                    .any(|(target, _)| target == &symbol(&reads, "leaf")),
                confirmed
            );
            assert_eq!(
                graph.edges.iter().any(|edge| {
                    edge.from == symbol(&reads, "root")
                        && edge.to == symbol(&reads, "leaf")
                        && edge.kinds == [rift_protocol::read::EdgeKind::Calls]
                        && edge.provider == EdgeProvider::Lsp
                }),
                confirmed,
                "a confirmed call retains the provider edge: {:?}",
                graph.edges
            );
            assert!(graph.corroboration.iter().any(|record| !record.agrees));
            assert_eq!(
                graph.corroboration.iter().any(|record| record.agrees),
                confirmed
            );
        }
        Ok(())
    }

    /// The range [`METHOD_ENGINE`] names every item at, `beacon` on line 0.
    #[cfg(unix)]
    const METHOD_ENGINE_RANGE: &str =
        r#"{\"start\":{\"line\":0,\"character\":7},\"end\":{\"line\":0,\"character\":13}}"#;

    /// The capabilities of a [`METHOD_ENGINE`] serving call hierarchy.
    #[cfg(unix)]
    const CALL_HIERARCHY: &str = r#"{\"callHierarchyProvider\":true}"#;

    /// The `PREPARE` step of a [`METHOD_ENGINE`] preparing one `beacon` item in the
    /// requested document.
    #[cfg(unix)]
    const PREPARED_BEACON: &str = r#"frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"name\":\"beacon\",\"kind\":12,\"uri\":\"$uri\",\"range\":RANGE,\"selectionRange\":RANGE}]}""#;

    /// The steps one [`METHOD_ENGINE`] takes: the capabilities it advertises, and how it
    /// answers a prepare and an outgoing calls request.
    #[cfg(unix)]
    struct MethodSteps<'step> {
        capabilities: &'step str,
        prepare: &'step str,
        outgoing: &'step str,
    }

    /// A pool running [`METHOD_ENGINE`] for Rust over `root` under `steps`, its script
    /// written below `engine`.
    #[cfg(unix)]
    fn method_engine(
        root: &std::path::Path,
        engine: &std::path::Path,
        steps: &MethodSteps<'_>,
    ) -> Result<EnginePool, Box<dyn std::error::Error>> {
        let script = engine.join("engine.sh");
        let text = METHOD_ENGINE
            .replace("CAPABILITIES", steps.capabilities)
            .replace("PREPARE", steps.prepare)
            .replace("OUTGOING", steps.outgoing)
            .replace("RANGE", METHOD_ENGINE_RANGE);
        fs::write(&script, text)?;
        let table = json!({
            "command": ["sh", script.display().to_string()],
            "settle_delay": "10ms",
            "retry": {"attempts": 2, "delay": "1ms", "delay_limit": "1ms"},
        });
        let configuration = serde_json::from_value(table)?;
        Ok(pool(root, "rust", configuration))
    }

    #[cfg(unix)]
    fn outgoing_request(seed: &SymbolAddress) -> SearchParams {
        serde_json::from_value(json!({"target":"symbol","traversal":{"seed":seed,"direction":"out","kinds":["calls"]}})).expect("traversal request")
    }

    /// An outgoing walk skips a declaration it already asked about and one no engine
    /// serves: a declaration the index does not hold, and one whose engine advertises no
    /// call hierarchy. None of them draws an edge or a warning.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_outgoing_walk_skips_requested_and_unserved_declarations() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source = "pub fn beacon() {}\npub fn caller() { beacon(); }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let references_only = r#"{\"referencesProvider\":true}"#;
        let steps = MethodSteps {
            capabilities: references_only,
            prepare: ":",
            outgoing: ":",
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let beacon = symbol(&reads, "beacon");
        let caller = symbol(&reads, "caller");
        let absent = rift_protocol::identity::SymbolAddress::parse(
            &crate::traversal::tests::graph_identity("absent"),
        )?;
        let mut references = EngineReferences::default();
        let mut requested = std::collections::BTreeSet::from([caller.clone()]);
        let (deadline, roots) = walk();
        let walk = super::OutgoingWalk {
            seed: &caller,
            deadline,
            roots,
        };
        let pending = vec![caller.clone(), absent.clone(), beacon.clone()];
        let extended = Box::pin(super::extend_callees(
            &reads,
            &engines,
            &mut references,
            pending,
            &mut requested,
            walk,
        ))
        .await;
        engines.shutdown().await;
        assert_eq!(extended?, None);
        assert!(references.is_empty(), "{references:?}");
        assert!(references.warnings().is_empty(), "{references:?}");
        assert_eq!(
            requested,
            std::collections::BTreeSet::from([absent, beacon, caller])
        );
        Ok(())
    }

    /// Every returned callee is mapped even when many reports name the same callee.
    #[cfg(unix)]
    #[tokio::test]
    async fn outgoing_calls_keep_the_full_engine_contribution() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let count = 10_000 + 1;
        let range = json!({"start":{"line":0,"character":7},"end":{"line":0,"character":13}});
        let callee = json!({"name":"beacon","kind":12,"uri":"file:///elsewhere/lib.rs","range":range,"selectionRange":range});
        let calls = engine.path().join("calls.json");
        let answer = vec![json!({"to": callee, "fromRanges": []}); count];
        fs::write(&calls, serde_json::to_string(&answer)?)?;
        let outgoing = r#"prefix="{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":"
      size=$(wc -c < 'CALLS')
      printf 'Content-Length: %d\r\n\r\n%s' "$(( ${#prefix} + $size + 1 ))" "$prefix"
      cat 'CALLS'
      printf '}'"#
            .replace("CALLS", &calls.display().to_string());
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: PREPARED_BEACON,
            outgoing: &outgoing,
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let params = outgoing_request(&symbol(&reads, "beacon"));
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let references = result?;
        assert_eq!(references.dropped_callees, u64::try_from(count)?);
        assert!(references.analysis_unavailable().is_none());
        Ok(())
    }

    /// An engine can spell the address of a file otherwise than the request did. Every
    /// spelling that decodes to the file names it, below either root; an address of another
    /// file, or outside both roots, does not.
    #[test]
    fn an_engine_file_is_named_by_every_spelling_of_its_address() -> TestResult {
        let file = |roots: [&str; 2], path: &str| -> Result<_, crate::RiftError> {
            Ok(super::EngineFile {
                path: ProjectPath::new(path)?,
                roots: [
                    TreeRoot::from_slash_form(roots[0])?,
                    TreeRoot::from_slash_form(roots[1])?,
                ],
            })
        };
        let unix = file(["/work/app", "/private/work/app"], "a b/@scope/(id).ts")?;
        let windows = file(["c:/work/app", "C:/work/app"], "src/lib.rs")?;
        for (file, named, uri) in [
            (&unix, true, "file:///work/app/a%20b/%40scope/%28id%29.ts"),
            (&unix, true, "file:///work/app/a%20b/@scope/(id).ts"),
            (
                &unix,
                true,
                "file:///private/work/app/a%20b/@scope/%28id%29.ts",
            ),
            (&unix, false, "file:///work/app/a%20b/@scope/id.ts"),
            (&unix, false, "file:///work/app/x/../a%20b/@scope/(id).ts"),
            (&windows, true, "file:///C:/work/app/src/lib.rs"),
            (&windows, true, "file:///c:/work/app/src/lib.rs"),
            (&windows, true, "file:///c%3A/work/app/src/lib.rs"),
            (&windows, false, "file:///d:/work/app/src/lib.rs"),
        ] {
            let uri = rift_lsp::uri::parse_uri(uri)?;
            assert_eq!(file.is_named_by(&uri), named, "{}", uri.as_str());
        }
        for (outside, uri) in [
            (false, "file:///work/app/other.ts"),
            (true, "file:///work/application/a%20b/@scope/(id).ts"),
            (true, "file:///work/app/%2E%2E/secret.ts"),
            (true, "file://host/work/app/a%20b/@scope/(id).ts"),
            (true, "untitled:/work/app/a%20b/@scope/(id).ts"),
        ] {
            let uri = rift_lsp::uri::parse_uri(uri)?;
            assert_eq!(unix.is_outside(&uri), outside, "{}", uri.as_str());
            assert!(!unix.is_named_by(&uri), "{}", uri.as_str());
        }
        Ok(())
    }

    /// An engine that writes `@`, `(` and `)` as they are in the address it answers prepares
    /// the declaration it was asked about, so its calls are read.
    #[cfg(unix)]
    #[tokio::test]
    async fn calls_are_read_from_an_item_whose_address_is_spelled_otherwise() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("app@1 (copy)");
        fs::create_dir(&root)?;
        fs::write(
            root.join("lib.rs"),
            "pub fn beacon() { leaf(); }\npub fn leaf() {}\n",
        )?;
        let reads = reads(&root)?;
        let mut leaf = item(location(&root, "lib.rs", 1, 7, 11), "leaf");
        leaf.from_ranges
            .push(Range::new(Position::new(0, 18), Position::new(0, 22)));
        let payload = serde_json::to_string(&[leaf])?.replace('"', "\\\"");
        let outgoing =
            format!(r#"frame "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{payload}}}""#);
        let prepare = format!(
            "uri=$(printf '%s' \"$uri\" | sed 's/%40/@/g; s/%28/(/g; s/%29/)/g')\n      \
             {PREPARED_BEACON}"
        );
        let engine = tempfile::tempdir()?;
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: &prepare,
            outgoing: &outgoing,
        };
        let engines = method_engine(&root, engine.path(), &steps)?;
        let result = Box::pin(super::graph_calls(
            &reads,
            &engines,
            &CalleeRoots::default(),
            &symbol(&reads, "beacon"),
            rift_protocol::read::TraversalDirection::Out,
            far(),
        ))
        .await;
        engines.shutdown().await;
        let graph = result?;
        assert!(
            graph.corroboration.iter().any(|record| record.agrees),
            "the engine's call confirms the captured one: {graph:?}"
        );
        Ok(())
    }

    /// An outgoing calls answer outside the method's shape refuses the walk with the
    /// engine's error. The engine closed its input before it answered, so closing the
    /// document after the exchange fails too; the close failure is logged, and the
    /// refusal stands.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_outgoing_answer_outside_the_method_shape_refuses_the_walk() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let outgoing = r#"exec 0<&-
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":7}""#;
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: PREPARED_BEACON,
            outgoing,
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let params = outgoing_request(&symbol(&reads, "beacon"));
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let error = result.expect_err("an answer outside the shape refuses the walk");
        assert_eq!(error.slug(), errors::lsp::engine_result_invalid::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "method" && value == "callHierarchy/outgoingCalls" })
        );
        assert!(
            std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<serde_json::Error>())
                .is_some()
        );
        Ok(())
    }

    /// A callee URI the address rules refuse, a `file` URI naming a host, refuses the walk
    /// as the server's own failure rather than dropping the engine's contribution: it says
    /// nothing about the revision the engine read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_callee_uri_the_rules_refuse_refuses_the_walk() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let outgoing = r#"frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":[{\"to\":{\"name\":\"beacon\",\"kind\":12,\"uri\":\"file://build-host/ws/lib.rs\",\"range\":RANGE,\"selectionRange\":RANGE},\"fromRanges\":[]}]}""#;
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: PREPARED_BEACON,
            outgoing,
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let params = outgoing_request(&symbol(&reads, "beacon"));
        let result = Box::pin(resolve_engine_references(&reads, &engines, &params, walk())).await;
        engines.shutdown().await;
        let error = result.expect_err("a refused callee URI refuses the walk");
        assert!(error.slug() == errors::server::read_task::SLUG, "{error}");
        Ok(())
    }

    /// A declaration past the seed that the engine prepares no call hierarchy item at keeps
    /// an empty callee list, where the seed would refuse.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unprepared_declaration_past_the_seed_keeps_an_empty_callee_list() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source = "pub fn beacon() {}\npub fn caller() { beacon(); }\n";
        fs::write(directory.path().join("lib.rs"), source)?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: r#"frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}""#,
            outgoing: ":",
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let caller = symbol(&reads, "caller");
        let beacon = symbol(&reads, "beacon");
        let mut references = EngineReferences::default();
        let mut requested = std::collections::BTreeSet::new();
        let (deadline, roots) = walk();
        let walk = super::OutgoingWalk {
            seed: &caller,
            deadline,
            roots,
        };
        let extended = Box::pin(super::extend_callees(
            &reads,
            &engines,
            &mut references,
            vec![beacon.clone()],
            &mut requested,
            walk,
        ))
        .await;
        engines.shutdown().await;
        assert_eq!(extended?, None);
        assert_eq!(references.outgoing.get(&beacon), Some(&Vec::new()));
        Ok(())
    }

    /// An outgoing walk retains the edges of every engine request.
    #[tokio::test]
    async fn callee_edges_keep_results_across_engine_requests() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source =
            "def beacon() -> int:\n    return 7\n\ndef caller() -> int:\n    return beacon()\n";
        fs::write(directory.path().join("main.py"), source)?;
        python_module_metadata(directory.path(), "['main']")?;
        let reads = reads(directory.path())?;
        let caller = symbol(&reads, "caller");
        let prior = symbol(&reads, "beacon");
        let prior_edges = (0..10_000)
            .map(|index| {
                let end = SymbolAddress::parse(
                    &(format!("rift://symbol/python/prior.py#callee_{index}")),
                )
                .expect("canonical symbol FQDN");
                super::call_hop(
                    &SymbolAddress::parse(prior.as_str()).expect("canonical symbol FQDN"),
                    end,
                    EdgeProvider::Engine,
                )
            })
            .collect();
        let mut references = EngineReferences {
            outgoing: BTreeMap::from([(prior.clone(), prior_edges)]),
            ..EngineReferences::default()
        };
        let table =
            json!({"embedded":"ty","retry":{"attempts":2,"delay":"1ms","delay_limit":"1ms"}});
        let configuration = serde_json::from_value(table)?;
        let engines = pool(directory.path(), "python", configuration);
        let mut requested = std::collections::BTreeSet::from([prior]);
        let (deadline, roots) = walk();
        let walk = super::OutgoingWalk {
            seed: &caller,
            deadline,
            roots,
        };
        let extended = Box::pin(super::extend_callees(
            &reads,
            &engines,
            &mut references,
            vec![caller.clone()],
            &mut requested,
            walk,
        ))
        .await;
        engines.shutdown().await;
        assert!(extended?.is_none());
        assert!(!references.outgoing(&caller).is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_expired_outgoing_request_fails_with_engine_progress() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let reads = reads(directory.path())?;
        let engine = tempfile::tempdir()?;
        let steps = MethodSteps {
            capabilities: CALL_HIERARCHY,
            prepare: PREPARED_BEACON,
            outgoing: ":",
        };
        let engines = method_engine(directory.path(), engine.path(), &steps)?;
        let beacon = symbol(&reads, "beacon");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let result = Box::pin(super::inventory::outgoing_calls(
            &reads,
            &engines,
            &CalleeRoots::default(),
            &beacon,
            deadline,
        ))
        .await;
        engines.shutdown().await;
        let error = result.expect_err("an expired engine read must fail");
        assert_eq!(
            error.slug(),
            rift_error::errors::server::read_unavailable::SLUG
        );
        assert!(error.detail().contains("language engine test"), "{error}");
        assert!(
            error.detail().contains("read readiness deadline elapsed"),
            "{error}"
        );
        Ok(())
    }
}
