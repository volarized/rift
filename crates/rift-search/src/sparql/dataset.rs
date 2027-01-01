//! The in-memory dataset one graph query is evaluated over.

use std::collections::{BTreeMap, BTreeSet};

use oxrdf::vocab::rdf;
use oxrdf::{BlankNode, Dataset, GraphNameRef, Literal, NamedNode, NamedOrBlankNode, Term, Triple};
use rift_error::{RiftError, errors};
use rift_protocol::identity::{
    NAMESPACE_URI_PREFIX, SourceAddress, SymbolAddressNamespace, SymbolNamespace,
};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::{Language, SymbolAddress as LogicalSymbolAddress, TextRange};
use rift_protocol::source_bytes::{SourceContent, SourceRead};

use super::evaluation::QueryCancellation;
use super::limits::GraphLimits;
use super::vocabulary::{VocabularyClass, VocabularyProperty as Property};

mod flows;
mod occurrences;
mod reified_edges;
mod retrieval;
mod services;

pub use flows::QueryFlows;
pub use occurrences::{occurrence_candidates, occurrence_edge};

/// IRI prefix of the graph holding the facts of one set of candidates.
const CHOICE_GRAPH_PREFIX: &str = "urn:rift:graph:choice:";
/// The graph of every set of candidates facts were written under.
pub(super) type ChoiceGraphs = BTreeMap<BTreeSet<OccurrenceCandidate>, NamedNode>;

/// IRI prefix of a symbol FQDN.
const SYMBOL_PREFIX: &str = "rift://symbol/";
/// IRI prefix of a source file address.
const SOURCE_UNIT_PREFIX: &str = rift_protocol::identity::SOURCE_ADDRESS_PREFIX;
/// Prefix of the graph node of a git commit, which the dataset also types `Commit`. An answer
/// prints the commit id alone.
const COMMIT_PREFIX: &str = "urn:rift:commit:";
/// Prefix of the graph node of a served working tree. An answer prints `<origin>.<serial>` alone.
const TREE_PREFIX: &str = "urn:rift:tree:";

/// What an answer prints for the graph node `iri` of a commit or a served working tree: the
/// commit id or `<origin>.<serial>`. A release node is its Package URL and prints as written.
pub(super) fn revision_spelling(iri: &str) -> Option<&str> {
    iri.strip_prefix(COMMIT_PREFIX)
        .or_else(|| iri.strip_prefix(TREE_PREFIX))
}

/// The graph node of one revision a history or dependency fact names: a commit, a package or
/// runtime release, or a served working tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevisionIri(NamedNode);

impl RevisionIri {
    /// The graph node of `revision`. A release is its Package URL, such as
    /// `pkg:cargo/demo@1.0.0`.
    ///
    /// # Errors
    ///
    /// Returns `graph_identity_invalid` when the revision does not spell an IRI.
    pub fn of(revision: &rift_protocol::revision::Revision) -> Result<Self, RiftError> {
        use rift_protocol::revision::RevisionPoint;
        let value = match revision.point() {
            RevisionPoint::Commit(id) | RevisionPoint::Reference(id) => {
                format!("{COMMIT_PREFIX}{id}")
            }
            RevisionPoint::Tree(tree) => format!("{TREE_PREFIX}{tree}"),
            RevisionPoint::Release(..) | RevisionPoint::Staged => revision.to_string(),
        };
        match NamedNode::new(value) {
            Ok(node) => Ok(Self(node)),
            Err(_) => errors::search::graph_identity_invalid()
                .identity(revision.to_string())
                .expected("a commit id, a Package URL or a served working tree")
                .fail(),
        }
    }

    /// The revision this graph node stands for.
    ///
    /// # Errors
    ///
    /// Returns `read_invalid` when the node spells no revision.
    pub fn revision(&self) -> Result<rift_protocol::revision::Revision, RiftError> {
        use rift_protocol::revision::Revision;
        let value = self.as_str();
        if let Some(commit) = value.strip_prefix(COMMIT_PREFIX) {
            return Revision::parse(commit);
        }
        match value.strip_prefix(TREE_PREFIX) {
            Some(tree) => Revision::tree(tree),
            None => Revision::parse(value),
        }
    }

    /// The graph node as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Whether this revision is a git commit.
    #[must_use]
    pub fn is_commit(&self) -> bool {
        self.as_str().starts_with(COMMIT_PREFIX)
    }
}

/// Where one syntax element sits in the model. A syntax element has no identity of its own: its address
/// names it, and the dataset writes it as a blank node labeled by that address.
#[derive(Clone, Copy, Debug)]
pub enum SyntaxAddress<'a> {
    /// A syntax element inside a symbol contribution.
    Contribution {
        /// The symbol the contribution belongs to.
        symbol: &'a LogicalSymbolAddress,
        /// The contribution's item extent.
        span: SyntaxLocation<'a>,
        /// The revision at which the contribution was read.
        revision: &'a RevisionIri,
        /// The syntax element's preorder position inside the contribution, its own syntax element at 0.
        index: u64,
    },
    /// A syntax element outside every declaration, such as a file's outermost syntax element.
    Unit {
        /// The source unit holding it.
        unit: &'a SourceAddress,
        /// The syntax element's preorder position among the unit's syntax elements outside every declaration.
        index: u64,
    },
}

/// The place a syntax element is written at the read's revision.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxLocation<'a> {
    /// The source unit holding the syntax element.
    pub unit: &'a SourceAddress,
    /// The syntax element's bytes in that unit.
    pub range: &'a TextRange,
}

/// The facts one syntax element carries.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxFact<'a> {
    /// Where the syntax element sits.
    pub address: SyntaxAddress<'a>,
    /// The syntax kind.
    pub kind: &'a str,
    /// The syntax element's language.
    pub language: &'a Language,
    /// The enclosing syntax element, absent for a file's outermost syntax element.
    pub parent: Option<SyntaxAddress<'a>>,
    /// Where the syntax element is written at the read's revision.
    pub location: Option<SyntaxLocation<'a>>,
    /// The syntax element's exact source text.
    pub source: Option<&'a str>,
}

/// A directed edge from one symbol to another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolRelation {
    /// The source invokes the target.
    Calls,
    /// The source mentions the target.
    References,
    /// The source brings the target into scope.
    Imports,
    /// The source is another name for the target.
    Aliases,
    /// The source inherits from the target.
    Extends,
    /// The source fulfils the target's interface.
    Implements,
    /// The source contains the target within its scope.
    Contains,
    /// The source replaces the target inherited from a supertype.
    Overrides,
    /// The source declares the target.
    Declares,
    /// The source reads the target's value.
    Reads,
    /// The source assigns to the target.
    Writes,
    /// The source is typed by the target.
    HasType,
    /// The source was renamed from the target.
    RenamedFrom,
}

/// What a revision did to a symbol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryEvent {
    /// The revision added the symbol.
    Introduced,
    /// The revision changed the symbol.
    Changed,
    /// The revision deleted the symbol.
    Removed,
}

/// The address of a logical symbol in one captured publication.
#[derive(Clone, Copy, Debug)]
pub enum SymbolNode<'a> {
    /// An established canonical symbol address.
    Established(&'a LogicalSymbolAddress),
    /// The original contribution of a symbol without an established identity.
    Unestablished(&'a rift_core::ContributionReference),
}

impl SymbolNode<'_> {
    /// The stable blank node used for a symbol without an established address.
    #[must_use]
    pub fn blank(reference: &rift_core::ContributionReference) -> BlankNode {
        structural_blank_node(&[
            "symbol",
            reference.provider().as_str(),
            reference.symbol().as_str(),
        ])
    }
}

/// One fact a graph dataset holds. Every resource a fact names is typed with its class, so a
/// query reaches it through `rdf:type` whichever fact introduced it.
#[derive(Clone, Copy, Debug)]
pub enum GraphFact<'a> {
    /// A symbol with its kind and language.
    Symbol {
        /// The symbol FQDN.
        symbol: &'a LogicalSymbolAddress,
        /// The declaration kind.
        kind: &'a str,
        /// The symbol's language.
        language: &'a Language,
    },
    /// The name established by a library address without a declaration.
    SymbolName {
        /// The dependency or standard library symbol.
        symbol: &'a LogicalSymbolAddress,
        /// The name the address establishes.
        name: &'a str,
    },
    /// The portable presentation of a captured logical symbol.
    SymbolDetails {
        /// The symbol's address in this selection.
        address: SymbolNode<'a>,
        /// The symbol's name, as written in source.
        name: &'a str,
        /// The declaration kind.
        kind: &'a str,
        /// The symbol's language.
        language: &'a Language,
        /// The original selected revision.
        revision: &'a RevisionIri,
    },
    /// A syntax element.
    SyntaxElement(SyntaxFact<'a>),
    /// An edge between two symbols.
    Relation {
        /// The edge's source symbol.
        source: &'a LogicalSymbolAddress,
        /// What the edge states.
        relation: SymbolRelation,
        /// The edge's target symbol.
        target: &'a LogicalSymbolAddress,
    },
    /// A syntax element that uses a symbol.
    Usage {
        /// The used symbol.
        symbol: &'a LogicalSymbolAddress,
        /// The syntax element using it.
        syntax_element: SyntaxAddress<'a>,
    },
    /// A workspace manifest's declared package namespace.
    PackageNamespace(&'a SymbolAddressNamespace),
    /// One physical usage.
    Occurrence {
        /// Usage content that tells this usage apart from every other of the answer.
        key: &'a str,
        /// Target, enclosing symbol and source span.
        occurrence: &'a rift_protocol::edge_read::QueryOccurrence,
        /// Exact source bytes at this occurrence, when acquired.
        source: Option<&'a str>,
    },
    /// A revision's effect on a symbol.
    History {
        /// The symbol.
        symbol: &'a LogicalSymbolAddress,
        /// What the revision did.
        event: HistoryEvent,
        /// The revision.
        revision: &'a RevisionIri,
    },
    /// Two symbols changed in the same commits.
    CoChange {
        /// One symbol.
        symbol: &'a LogicalSymbolAddress,
        /// The symbol it changed with.
        other: &'a LogicalSymbolAddress,
        /// How many commits changed both.
        commit_count: u64,
    },
    /// A workspace revision depends on a package or runtime revision.
    Uses {
        /// The depending revision.
        revision: &'a RevisionIri,
        /// The revision depended on.
        dependency: &'a RevisionIri,
    },
}

/// The triples one graph query is evaluated over.
#[derive(Debug)]
pub struct GraphDataset {
    dataset: Dataset,
    services: std::collections::HashMap<Term, services::Facts>,
    limits: GraphLimits,
    choices: ChoiceGraphs,
}

impl GraphDataset {
    /// Starts an empty dataset evaluated within `limits`.
    pub fn builder(limits: GraphLimits) -> GraphDatasetBuilder {
        GraphDatasetBuilder {
            dataset: Dataset::new(),
            services: std::collections::HashMap::new(),
            limits,
            edge_reifiers: std::collections::BTreeMap::new(),
            choices: ChoiceGraphs::new(),
            under: None,
            cancellation: QueryCancellation::new(),
        }
    }

    /// The number of triples held.
    #[must_use]
    pub fn triple_count(&self) -> usize {
        self.dataset.len()
            + self
                .services
                .values()
                .map(services::Facts::len)
                .sum::<usize>()
    }

    pub(super) fn graphs<'a>(&'a self, dataset: &'a Dataset) -> services::Graphs<'a> {
        services::Graphs {
            dataset,
            services: &self.services,
        }
    }

    /// The bounds this dataset is evaluated within.
    #[must_use]
    pub const fn limits(&self) -> &GraphLimits {
        &self.limits
    }

    /// The triples, for evaluation.
    pub(super) const fn triples(&self) -> &Dataset {
        &self.dataset
    }

    /// The graph of every set of candidates facts were written under.
    pub(super) const fn choices(&self) -> &ChoiceGraphs {
        &self.choices
    }

    /// A dataset holding arbitrary triples, for conformance cases outside the vocabulary.
    #[cfg(test)]
    pub(super) fn from_triples(
        triples: impl IntoIterator<Item = Triple>,
        limits: GraphLimits,
    ) -> Self {
        let dataset = triples
            .into_iter()
            .map(|triple| triple.in_graph(oxrdf::GraphName::DefaultGraph))
            .collect();
        Self {
            dataset,
            services: std::collections::HashMap::new(),
            limits,
            choices: ChoiceGraphs::new(),
        }
    }
}

/// Accumulates [`GraphFact`]s.
#[derive(Debug)]
#[must_use]
pub struct GraphDatasetBuilder {
    dataset: Dataset,
    services: std::collections::HashMap<Term, services::Facts>,
    limits: GraphLimits,
    edge_reifiers: std::collections::BTreeMap<reified_edges::EdgeEvidence, usize>,
    choices: ChoiceGraphs,
    /// The graph facts are written to while [`Self::insert_under`] runs.
    under: Option<NamedNode>,
    /// Ends the inserts once it is cancelled.
    cancellation: QueryCancellation,
}

impl GraphDatasetBuilder {
    #[cfg(test)]
    fn triple_count(&self) -> usize {
        self.dataset.len()
            + self
                .services
                .values()
                .map(services::Facts::len)
                .sum::<usize>()
    }

    /// Refuses every fact with `query_cancelled` once `cancellation` was cancelled, so that
    /// writing many of them ends soon after the request that asked for them.
    pub fn cancelled_by(self, cancellation: &QueryCancellation) -> Self {
        Self {
            cancellation: cancellation.clone(),
            ..self
        }
    }

    /// Adds the commit and release events and the co-changed symbols from an acquired symbol
    /// history.
    ///
    /// # Errors
    /// Returns an identity or graph admission refusal.
    pub fn insert_history(
        &mut self,
        history: &rift_protocol::read::SymbolHistory,
    ) -> Result<(), RiftError> {
        use rift_protocol::read::HistoryEdge;

        for edge in &history.edges {
            let (event, revision) = match edge {
                HistoryEdge::IntroducedIn { commit } => {
                    (HistoryEvent::Introduced, &commit.revision)
                }
                HistoryEdge::ChangedIn { commit, .. } => (HistoryEvent::Changed, &commit.revision),
                HistoryEdge::RemovedIn { commit } => (HistoryEvent::Removed, &commit.revision),
                HistoryEdge::IntroducedInRelease { revision } => {
                    (HistoryEvent::Introduced, revision)
                }
                HistoryEdge::ChangedInRelease { revision, .. } => (HistoryEvent::Changed, revision),
                HistoryEdge::RemovedInRelease { revision } => (HistoryEvent::Removed, revision),
                HistoryEdge::CoChanges { symbol, commits } => {
                    self.insert(GraphFact::CoChange {
                        symbol: &history.symbol,
                        other: symbol,
                        commit_count: *commits,
                    })?;
                    continue;
                }
                HistoryEdge::RenamedFrom { .. } => continue,
            };
            self.insert(GraphFact::History {
                symbol: &history.symbol,
                event,
                revision: &RevisionIri::of(revision)?,
            })?;
        }
        Ok(())
    }

    /// Adds one fact's triples, all or none.
    ///
    /// A triple the dataset already holds is not added again, so repeating a fact is free.
    ///
    /// # Errors
    ///
    /// Returns `graph_identity_invalid` when an identity is not an IRI of its expected form, and
    /// `query_cancelled` as [`Self::cancelled_by`] says; the dataset then holds none of the
    /// fact's triples.
    pub fn insert(&mut self, fact: GraphFact<'_>) -> Result<(), RiftError> {
        let mut written = TripleWriter::default();
        fact.write_triples(&mut written)?;
        self.insert_fact(written.0, GraphNameRef::DefaultGraph)
    }

    /// Writes the facts `write` inserts under `candidates`: they hold only where the symbol
    /// IRI of each candidate's owner stands for that candidate. Facts of a named graph keep it.
    pub fn insert_under<T>(
        &mut self,
        candidates: BTreeSet<OccurrenceCandidate>,
        write: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let next = self.choices.len();
        let graph = self
            .choices
            .entry(candidates)
            .or_insert_with(|| NamedNode::new_unchecked(format!("{CHOICE_GRAPH_PREFIX}{next}")));
        let outer = self.under.replace(graph.clone());
        let written = write(self);
        self.under = outer;
        written
    }

    /// Moves the facts written under candidates that are each alone at their symbol into the
    /// default graph: no choice changes them. Stops between two sets of candidates once
    /// `cancelled` holds, and returns whether it reached the end.
    fn settle_sole_candidates(&mut self, cancelled: &dyn Fn() -> bool) -> bool {
        let mut held = BTreeMap::<String, BTreeSet<&OccurrenceCandidate>>::new();
        for candidate in self.choices.keys().flatten() {
            held.entry(candidate_iri(candidate))
                .or_default()
                .insert(candidate);
        }
        let sole = |set: &BTreeSet<OccurrenceCandidate>| {
            set.iter()
                .all(|candidate| held[&candidate_iri(candidate)].len() == 1)
        };
        let settled = self.choices.keys().filter(|set| sole(set)).cloned();
        for set in settled.collect::<Vec<_>>() {
            if cancelled() {
                return false;
            }
            let Some(graph) = self.choices.remove(&set) else {
                continue;
            };
            for quad in self
                .dataset
                .quads_for_graph_name(&graph)
                .collect::<Vec<_>>()
            {
                self.dataset.remove(&quad);
                let triple = oxrdf::TripleRef::from(quad.as_ref());
                self.dataset
                    .insert(triple.in_graph(GraphNameRef::DefaultGraph));
            }
        }
        true
    }

    /// Moves each triple that every candidate of a shared symbol IRI has into the default graph:
    /// no choice between them changes it. An IRI stays as it is when each of its candidates has
    /// resolver facts, since a resolution can then keep none of them. Stops between two IRIs
    /// once `cancelled` holds, and returns whether it reached the end.
    fn settle_common_facts(&mut self, cancelled: &dyn Fn() -> bool) -> bool {
        let mut shared = BTreeMap::<String, BTreeSet<&OccurrenceCandidate>>::new();
        for candidate in self.choices.keys().flatten() {
            shared
                .entry(candidate_iri(candidate))
                .or_default()
                .insert(candidate);
        }
        let own_graph = |candidate: &&OccurrenceCandidate| {
            let alone = BTreeSet::from([(*candidate).clone()]);
            self.choices.get(&alone).cloned()
        };
        let graphs = shared
            .values()
            .filter(|candidates| {
                candidates.len() > 1
                    && candidates
                        .iter()
                        .any(|candidate| candidate.binding.facts().is_empty())
            })
            .filter_map(|candidates| candidates.iter().map(own_graph).collect())
            .collect::<Vec<Vec<NamedNode>>>();
        for graphs in graphs {
            if cancelled() {
                return false;
            }
            let Some((first, others)) = graphs.split_first() else {
                continue;
            };
            let common = self
                .dataset
                .quads_for_graph_name(first)
                .map(Triple::from)
                .filter(|triple| {
                    others
                        .iter()
                        .all(|graph| self.dataset.contains(triple.as_ref().in_graph(graph)))
                })
                .collect::<Vec<_>>();
            for triple in common {
                for graph in &graphs {
                    self.dataset.remove(triple.as_ref().in_graph(graph));
                }
                self.dataset
                    .insert(triple.as_ref().in_graph(GraphNameRef::DefaultGraph));
            }
        }
        true
    }

    /// Adds the triples of one fact, unless the query was cancelled.
    fn insert_fact(
        &mut self,
        triples: Vec<Triple>,
        graph: GraphNameRef<'_>,
    ) -> Result<(), RiftError> {
        if self.cancellation.is_cancelled() {
            return errors::search::query_cancelled().fail();
        }
        self.insert_triples(triples, graph);
        Ok(())
    }

    fn insert_triples(&mut self, triples: Vec<Triple>, graph: GraphNameRef<'_>) {
        let graph = match (&self.under, graph) {
            (Some(under), GraphNameRef::DefaultGraph) => under.as_ref().into(),
            _ => graph,
        };
        for triple in triples {
            self.dataset.insert(triple.in_graph(graph));
        }
    }

    /// Adds the syntax elements a source read places in one contribution of `symbol`, numbered in
    /// pre-order from the contribution's own element at 0.
    ///
    /// # Errors
    /// Returns `search_coverage_unavailable` when the read carries no text or syntax, or no element
    /// spans the contribution, and a graph admission refusal for an oversized element.
    pub fn insert_contribution_syntax(
        &mut self,
        symbol: &LogicalSymbolAddress,
        revision: &RevisionIri,
        contribution: SyntaxLocation<'_>,
        read: &SourceRead,
        include_source: bool,
    ) -> Result<(), RiftError> {
        let unavailable = || {
            errors::server::search_coverage_unavailable()
                .operation("source syntax")
                .error()
        };
        let [SourceContent::Text { uri, text, .. }] = read.contents.as_slice() else {
            return Err(unavailable());
        };
        let offset = uri.range().map_or(0, |range| range.start);
        let held = read
            .syntax
            .as_deref()
            .ok_or_else(unavailable)?
            .iter()
            .filter(|element| {
                element
                    .contribution
                    .as_ref()
                    .and_then(SourceAddress::range)
                    .is_some_and(|range| range == contribution.range)
            })
            .collect::<Vec<_>>();
        if held
            .first()
            .is_none_or(|root| &root.range != contribution.range)
        {
            return Err(unavailable());
        }
        let address = |index| SyntaxAddress::Contribution {
            symbol,
            span: contribution,
            revision,
            index,
        };
        let mut positions = std::collections::BTreeMap::new();
        for (position, element) in (0_u64..).zip(&held) {
            let source = element
                .range
                .start
                .checked_sub(offset)
                .zip(element.range.end.checked_sub(offset))
                .and_then(|(start, end)| {
                    text.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
                })
                .ok_or_else(unavailable)?;
            let parent = element
                .parent
                .and_then(|parent| positions.get(&parent).copied());
            positions.insert(element.index, position);
            self.insert(GraphFact::SyntaxElement(SyntaxFact {
                address: address(position),
                kind: &element.kind.0,
                language: &element.language,
                parent: parent.map(address),
                location: Some(SyntaxLocation {
                    unit: contribution.unit,
                    range: &element.range,
                }),
                source: include_source.then_some(source),
            }))?;
        }
        Ok(())
    }

    /// Adds the item extent and optional excerpt of a captured contribution.
    ///
    /// # Errors
    /// Returns an identity or graph admission refusal.
    pub fn insert_contribution_excerpt(
        &mut self,
        id: &LogicalSymbolAddress,
        revision: &RevisionIri,
        location: SyntaxLocation<'_>,
        index: u64,
        source: Option<&str>,
    ) -> Result<(), RiftError> {
        let mut out = TripleWriter::default();
        let syntax_element = out.syntax_element(SyntaxAddress::Contribution {
            symbol: id,
            span: location,
            revision,
            index,
        })?;
        out.location(&syntax_element, location.unit, location.range)?;
        if let Some(source) = source {
            out.literal(&syntax_element, Property::Source, source);
        }
        self.insert_fact(out.0, GraphNameRef::DefaultGraph)
    }

    /// Publishes the default local facts under their named graph.
    pub fn publish_local_graph(&mut self) {
        let graph = NamedNode::new_unchecked(super::LOCAL_GRAPH);
        let triples = self
            .dataset
            .quads_for_graph_name(GraphNameRef::DefaultGraph)
            .map(|quad| Triple::new(quad.subject, quad.predicate, quad.object))
            .collect();
        self.insert_triples(triples, (&graph).into());
    }

    /// Accepts the dataset.
    #[must_use]
    pub fn build(mut self) -> GraphDataset {
        self.settle_sole_candidates(&|| false);
        self.settle_common_facts(&|| false);
        self.settled()
    }

    /// Accepts the dataset as [`Self::build`] does, and stops soon after `cancellation`.
    ///
    /// # Errors
    ///
    /// Returns `query_cancelled` once `cancellation` was cancelled.
    pub fn build_cancellable(
        mut self,
        cancellation: &QueryCancellation,
    ) -> Result<GraphDataset, RiftError> {
        let cancelled = || cancellation.is_cancelled();
        if !self.settle_sole_candidates(&cancelled) || !self.settle_common_facts(&cancelled) {
            return errors::search::query_cancelled().fail();
        }
        Ok(self.settled())
    }

    fn settled(self) -> GraphDataset {
        GraphDataset {
            dataset: self.dataset,
            services: self.services,
            limits: self.limits,
            choices: self.choices,
        }
    }
}

impl GraphFact<'_> {
    /// Writes this fact's triples.
    fn write_triples(&self, out: &mut TripleWriter) -> Result<(), RiftError> {
        match *self {
            Self::Symbol {
                symbol,
                kind,
                language,
            } => {
                let symbol = out.symbol(symbol)?;
                out.literal(&symbol, Property::Kind, kind);
                out.literal(&symbol, Property::Language, &language.identity_segment());
            }
            Self::SymbolName { symbol, name } => {
                let subject = out.symbol(symbol)?;
                out.literal(&subject, Property::Name, name);
            }
            Self::SymbolDetails {
                address,
                name,
                kind,
                language,
                revision,
            } => {
                let subject: NamedOrBlankNode = match address {
                    SymbolNode::Established(symbol) => out.symbol(symbol)?.into(),
                    SymbolNode::Unestablished(reference) => out
                        .typed(SymbolNode::blank(reference), VocabularyClass::Symbol)
                        .into(),
                };
                out.literal(&subject, Property::Name, name);
                out.literal(&subject, Property::Kind, kind);
                out.literal(&subject, Property::Language, &language.identity_segment());
                let revision = out.revision(revision);
                out.link(&subject, Property::Revision, revision);
            }
            Self::PackageNamespace(package) => out.package_namespace(package)?,
            Self::SyntaxElement(syntax_element) => syntax_element.write_triples(out)?,
            Self::Relation {
                source,
                relation,
                target,
            } => {
                let (source, target) = (out.symbol(source)?, out.symbol(target)?);
                out.link(&source, relation.property(), target);
            }
            Self::Usage {
                symbol,
                syntax_element,
            } => {
                let (symbol, syntax_element) =
                    (out.symbol(symbol)?, out.syntax_element(syntax_element)?);
                out.link(&symbol, Property::Usages, syntax_element);
            }
            Self::Occurrence {
                key,
                occurrence,
                source,
            } => {
                let target = out.symbol(&occurrence.target)?;
                let usage = out.typed(
                    structural_blank_node(&["occurrence", key]),
                    VocabularyClass::Occurrence,
                );
                out.link(&target, Property::Usages, usage.clone());
                out.literal(&usage, Property::Kind, occurrence.kind.as_ref());
                out.location(&usage, &occurrence.source.unit, &occurrence.source.range)?;
                if let Some(source) = source {
                    out.literal(&usage, Property::Source, source);
                }
                if let Some(enclosing) = &occurrence.enclosing {
                    let enclosing = out.symbol(enclosing)?;
                    out.link(&usage, Property::Of, enclosing);
                }
            }
            Self::History {
                symbol,
                event,
                revision,
            } => {
                let (symbol, revision) = (out.symbol(symbol)?, out.revision(revision));
                out.link(&symbol, event.property(), revision);
            }
            Self::CoChange {
                symbol,
                other,
                commit_count,
            } => {
                let (symbol, other) = (out.symbol(symbol)?, out.symbol(other)?);
                out.co_change(symbol, other, commit_count);
            }
            Self::Uses {
                revision,
                dependency,
            } => {
                let (revision, dependency) = (out.revision(revision), out.revision(dependency));
                out.link(&revision, Property::Uses, dependency);
            }
        }
        Ok(())
    }
}

impl SyntaxFact<'_> {
    /// Writes the syntax element's triples, its range as a blank node labeled by its syntax element and bytes.
    fn write_triples(&self, out: &mut TripleWriter) -> Result<(), RiftError> {
        let syntax_element = out.syntax_element(self.address)?;
        out.literal(&syntax_element, Property::Kind, self.kind);
        out.literal(
            &syntax_element,
            Property::Language,
            &self.language.identity_segment(),
        );
        if let Some(parent) = self.parent {
            let parent = out.syntax_element(parent)?;
            out.link(&syntax_element, Property::Parent, parent);
        }
        if let Some(source) = self.source {
            out.literal(&syntax_element, Property::Source, source);
        }
        if let Some(SyntaxLocation { unit, range }) = self.location {
            out.location(&syntax_element, unit, range)?;
        }
        Ok(())
    }
}

impl SymbolRelation {
    const fn property(self) -> Property {
        match self {
            Self::Calls => Property::Calls,
            Self::References => Property::References,
            Self::Imports => Property::Imports,
            Self::Aliases => Property::Aliases,
            Self::Extends => Property::Extends,
            Self::Implements => Property::Implements,
            Self::Contains => Property::Contains,
            Self::Overrides => Property::Overrides,
            Self::Declares => Property::Declares,
            Self::Reads => Property::Reads,
            Self::Writes => Property::Writes,
            Self::HasType => Property::HasType,
            Self::RenamedFrom => Property::RenamedFrom,
        }
    }
}

impl HistoryEvent {
    const fn property(self) -> Property {
        match self {
            Self::Introduced => Property::IntroducedIn,
            Self::Changed => Property::ChangedIn,
            Self::Removed => Property::RemovedIn,
        }
    }
}

/// The triples one fact writes. Every resource it names is typed with its class.
#[derive(Default)]
struct TripleWriter(Vec<Triple>);

impl TripleWriter {
    /// Writes `resource rdf:type class` and returns `resource`.
    fn typed<R: Clone + Into<NamedOrBlankNode>>(
        &mut self,
        resource: R,
        class: VocabularyClass,
    ) -> R {
        self.0
            .push(Triple::new(resource.clone(), rdf::TYPE, class.iri()));
        resource
    }

    fn unit(&mut self, unit: &SourceAddress) -> Result<NamedNode, RiftError> {
        let iri = identity_iri(unit.as_str(), SOURCE_UNIT_PREFIX)?;
        Ok(self.typed(iri, VocabularyClass::SourceUnit))
    }

    fn package_namespace(&mut self, package: &SymbolAddressNamespace) -> Result<(), RiftError> {
        if !matches!(package, SymbolNamespace::Package { .. }) {
            return errors::search::graph_identity_invalid()
                .identity(package.namespace_iri()?)
                .expected("rift://namespace/<authority>/<package>")
                .fail();
        }
        let local = self.namespace(&SymbolNamespace::Local)?;
        let package = self.namespace(package)?;
        self.link(&local, Property::PackageNamespace, package);
        Ok(())
    }

    fn namespace(&mut self, namespace: &SymbolAddressNamespace) -> Result<NamedNode, RiftError> {
        let iri = identity_iri(&namespace.namespace_iri()?, NAMESPACE_URI_PREFIX)?;
        Ok(self.typed(iri, VocabularyClass::Namespace))
    }

    fn symbol(&mut self, symbol: &LogicalSymbolAddress) -> Result<NamedNode, RiftError> {
        let iri = identity_iri(symbol.as_str(), SYMBOL_PREFIX)?;
        Ok(self.typed(iri, VocabularyClass::Symbol))
    }

    /// Writes the syntax element at `address` with its parent contribution or source unit and index.
    fn syntax_element(&mut self, address: SyntaxAddress<'_>) -> Result<BlankNode, RiftError> {
        let (element, index) = match address {
            SyntaxAddress::Contribution {
                symbol,
                span,
                revision,
                index,
            } => {
                let symbol = self.symbol(symbol)?;
                let contribution = self.contribution(&symbol, span, revision)?;
                let element = structural_blank_node(&[contribution.as_str(), &index.to_string()]);
                self.link(&element, Property::Of, symbol);
                self.link(&element, Property::Contribution, contribution);
                (element, index)
            }
            SyntaxAddress::Unit { unit, index } => {
                let unit = self.unit(unit)?;
                let element = structural_blank_node(&[unit.as_str(), "-", &index.to_string()]);
                self.link(&element, Property::Unit, unit);
                (element, index)
            }
        };
        self.link(&element, Property::Index, Literal::from(index));
        Ok(self.typed(element, VocabularyClass::SyntaxElement))
    }

    fn contribution(
        &mut self,
        symbol: &NamedNode,
        span: SyntaxLocation<'_>,
        revision: &RevisionIri,
    ) -> Result<BlankNode, RiftError> {
        let unit = self.unit(span.unit)?;
        let revision = self.revision(revision);
        let label = structural_blank_node(&[
            unit.as_str(),
            &span.range.start.to_string(),
            &span.range.end.to_string(),
            revision.as_str(),
        ]);
        let contribution = self.typed(label, VocabularyClass::Occurrence);
        self.link(&contribution, Property::Of, symbol.clone());
        self.literal(&contribution, Property::Kind, "definition");
        self.link(&contribution, Property::Unit, unit);
        self.link(
            &contribution,
            Property::Start,
            Literal::from(span.range.start),
        );
        self.link(&contribution, Property::End, Literal::from(span.range.end));
        self.link(&contribution, Property::Revision, revision);
        Ok(contribution)
    }

    fn location(
        &mut self,
        subject: &BlankNode,
        unit: &SourceAddress,
        range: &TextRange,
    ) -> Result<(), RiftError> {
        self.location_with(subject, Property::Range, unit, range)
    }

    fn location_with(
        &mut self,
        subject: &BlankNode,
        property: Property,
        unit: &SourceAddress,
        range: &TextRange,
    ) -> Result<(), RiftError> {
        let unit = self.unit(unit)?;
        let (start, end) = (range.start.to_string(), range.end.to_string());
        let location = structural_blank_node(&[subject.as_str(), unit.as_str(), &start, &end]);
        self.link(subject, property, location.clone());
        self.link(&location, Property::Unit, unit);
        self.link(&location, Property::Start, Literal::from(range.start));
        self.link(&location, Property::End, Literal::from(range.end));
        Ok(())
    }

    /// Types a revision `Revision`, and `Commit` when it is a git commit.
    fn revision(&mut self, revision: &RevisionIri) -> NamedNode {
        let iri = self.typed(revision.0.clone(), VocabularyClass::Revision);
        if revision.is_commit() {
            self.typed(iri, VocabularyClass::Commit)
        } else {
            iri
        }
    }

    /// Writes `subject property object`.
    fn link(
        &mut self,
        subject: &(impl Clone + Into<NamedOrBlankNode>),
        property: Property,
        object: impl Into<Term>,
    ) {
        self.0
            .push(Triple::new(subject.clone(), property.iri(), object));
    }

    /// Writes `subject property "value"`.
    fn literal(
        &mut self,
        subject: &(impl Clone + Into<NamedOrBlankNode>),
        property: Property,
        value: &str,
    ) {
        self.link(
            subject,
            property,
            Literal::new_simple_literal(value.to_owned()),
        );
    }

    /// Writes `a :coChanges b` and its commit count on a reifier.
    fn co_change(&mut self, symbol: NamedNode, other: NamedNode, commit_count: u64) {
        let predicate = Property::CoChanges.iri();
        let reifier = structural_blank_node(&[predicate.as_str(), symbol.as_str(), other.as_str()]);
        let fact = Triple::new(symbol, predicate, other);
        self.0.push(fact.clone());
        self.0
            .push(Triple::new(reifier.clone(), rdf::REIFIES, fact));
        self.link(&reifier, Property::CommitCount, Literal::from(commit_count));
    }
}

/// A blank node labeled by the complete, length-delimited structural fields.
fn structural_blank_node(parts: &[&str]) -> BlankNode {
    let mut label = String::from("b");
    push_fields(&mut label, parts);
    BlankNode::new_unchecked(label)
}

/// A blank node below `parent`, labeled by the length of the label of `parent`, the fields that
/// lead from there to the node, and the label of `parent` itself. Each level adds its own fields
/// alone, however deep the node is. A text answer cuts labels to the width that tells them
/// apart, so what differs stands before what the labels share.
fn nested_blank_node(parent: &BlankNode, parts: &[&str]) -> BlankNode {
    let parent = parent.as_str();
    // Every other label begins with another letter. The label of `parent` begins with a letter
    // and a field with a digit, so the fields end where it begins.
    let mut label = format!("n{}_", parent.len());
    push_fields(&mut label, parts);
    label.push_str(parent);
    BlankNode::new_unchecked(label)
}

fn push_fields(label: &mut String, parts: &[&str]) {
    use std::fmt::Write as _;

    for part in parts {
        write!(label, "{}_", part.len()).expect("String accepts formatted fields");
        label.push_str(&data_encoding::HEXLOWER.encode(part.as_bytes()));
        label.push('_');
    }
}

/// Accepts `value` as an IRI under `prefix`.
fn identity_iri(value: &str, prefix: &str) -> Result<NamedNode, RiftError> {
    match NamedNode::new(value.to_owned()) {
        Ok(iri) if value.len() > prefix.len() && value.starts_with(prefix) => Ok(iri),
        Ok(_) | Err(_) => errors::search::graph_identity_invalid()
            .identity(value)
            .expected(format!("{prefix}..."))
            .fail(),
    }
}

/// The public symbol IRI, or the internal key of a document without a public address.
pub(super) fn symbol_iri(symbol: &LogicalSymbolAddress) -> Result<String, RiftError> {
    identity_iri(symbol.as_str(), SYMBOL_PREFIX).map(|node| node.as_str().to_owned())
}

/// The admitted logical address of a candidate.
pub(super) fn candidate_iri(candidate: &OccurrenceCandidate) -> String {
    candidate.owner.to_string()
}

#[cfg(test)]
mod structural_key_tests {
    use super::{nested_blank_node, structural_blank_node};

    #[test]
    fn a_nested_blank_node_adds_its_own_fields_to_the_label_of_its_parent() {
        let parent = structural_blank_node(&["graph", "7"]);
        let mut node = parent.clone();
        for _ in 0..16 {
            let below = nested_blank_node(&node, &["range", "0"]);
            let added = below.as_str().strip_suffix(node.as_str());
            let own = format!("n{}_5_72616e6765_1_30_", node.as_str().len());
            assert_eq!(added, Some(own.as_str()));
            node = below;
        }
        assert!(oxrdf::BlankNode::new(node.as_str().to_owned()).is_ok());

        // Where one level ends and the next begins is part of the label.
        let nodes = [
            structural_blank_node(&["graph", "7", "range", "0"]),
            nested_blank_node(&parent, &["range", "0"]),
            nested_blank_node(&nested_blank_node(&parent, &["range"]), &["0"]),
            nested_blank_node(&parent, &["range0", ""]),
        ];
        let labels = nodes.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(labels.len(), nodes.len());
    }

    #[test]
    fn blank_node_keys_preserve_fields_and_boundaries_at_every_length() {
        for fields in [
            vec!["ab", "c"],
            vec!["a", "bc"],
            vec!["", "a"],
            vec!["a", ""],
        ] {
            let node = structural_blank_node(&fields);
            let mut encoded = node.as_str().strip_prefix('b').expect("structural prefix");
            for field in fields {
                let (length, rest) = encoded.split_once('_').expect("length");
                assert_eq!(length.parse::<usize>().expect("field length"), field.len());
                let (hex, rest) = rest.split_once('_').expect("field");
                assert_eq!(
                    data_encoding::HEXLOWER
                        .decode(hex.as_bytes())
                        .expect("field bytes"),
                    field.as_bytes()
                );
                encoded = rest;
            }
            assert!(encoded.is_empty());
        }
        assert_ne!(
            structural_blank_node(&["ab", "c"]),
            structural_blank_node(&["a", "bc"])
        );
        let address = "module/".repeat(10_000);
        let node = structural_blank_node(&[&address]);
        assert!(node.as_str().ends_with(&format!(
            "{}_",
            data_encoding::HEXLOWER.encode(address.as_bytes())
        )));
        assert!(oxrdf::BlankNode::new(node.as_str().to_owned()).is_ok());
    }
}
