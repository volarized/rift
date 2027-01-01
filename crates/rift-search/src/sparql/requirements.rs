//! Projection proofs for the facts a graph query needs.

use std::collections::BTreeSet;

use oxrdf::vocab::{rdf, xsd};
use rift_protocol::read::{EdgeKind, SymbolAddress, TraversalDirection};
use spargebra::Query;
use spargebra::algebra::{Expression, OrderExpression, PropertyPathExpression, QueryExpression};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::symbols::SymbolTerms;
use super::{GraphQuery, OccurrenceSelection, VOCABULARY_NAMESPACE};

/// The symbol facts needed by a query that does not read other fact families.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolSelection<'query> {
    /// All captured logical symbols.
    All,
    /// Captured symbols with this exact name.
    Named(&'query str),
    /// Captured symbols with one of these exact names.
    AnyNamed(&'query BTreeSet<String>),
    /// Captured symbols with one of these names and a source in this language.
    NamedIn(&'query BTreeSet<String>, &'query str),
    /// One established canonical identity.
    Identified(&'query str),
    /// Every established identity in a list of symbol addresses.
    AnyIdentified(&'query BTreeSet<String>),
}

/// A lower bound on solution rows can finish a scan of independent symbol subjects.
/// Each qualifying subject supplies at least one row, even if it has several declarations.
#[derive(Debug)]
pub struct SymbolScan<'query> {
    /// Rows needed before the evaluator applies the outer offset and limit.
    pub rows: u64,
    name: Option<&'query str>,
    kind: Option<&'query str>,
    language: Option<&'query str>,
}

impl SymbolScan<'_> {
    /// Whether these details satisfy every literal in the symbol pattern.
    #[must_use]
    pub fn matches(
        &self,
        name: &str,
        kind: &str,
        language: &rift_protocol::read::Language,
    ) -> bool {
        self.name.is_none_or(|value| value == name)
            && self.kind.is_none_or(|value| value == kind)
            && self
                .language
                .is_none_or(|value| value == language.identity_segment())
    }
}

/// Counts distinct terms in query order. Only page facts and unresolved candidate
/// choices need the graph evaluator. A later page repeats the scan on its revision.
#[derive(Debug)]
pub struct NameWindow {
    /// Literal selected by the triple.
    pub name: String,
    /// Whether the last address precedes the first blank label.
    pub descending: bool,
    /// Page size of the projected rows.
    pub size: usize,
    slice: std::ops::Range<usize>,
    page: std::ops::Range<usize>,
    variable_bytes: usize,
    seen: usize,
    /// Count after the query's LIMIT and OFFSET, before tool pagination.
    pub total: usize,
    /// Shared subjects retained for resolution before the requested page.
    pub preceding: usize,
    /// Charge the complete answer against the retained view bound.
    pub omitted_bytes: usize,
    /// Width distinguishing blank labels across the answer.
    pub blank_prefix: usize,
}

impl NameWindow {
    /// Counts one distinct subject. A shared IRI is always projected so an off-page
    /// choice still observes the query's resolution bound.
    pub fn project(&mut self, value: &str, blank: bool, shared: bool) -> bool {
        if shared && self.seen < self.page.start {
            self.preceding += 1;
        }
        let page = self.project_run(1, blank, |_| value.len());
        !page.is_empty() || shared
    }

    /// Counts a sorted run of distinct blank labels. The caller supplies the
    /// total label bytes in any subrange, in query order.
    pub fn project_blanks(
        &mut self,
        count: usize,
        bytes: impl Fn(std::ops::Range<usize>) -> usize,
    ) -> std::ops::Range<usize> {
        self.project_run(count, true, bytes)
    }

    fn project_run(
        &mut self,
        count: usize,
        blank: bool,
        bytes: impl Fn(std::ops::Range<usize>) -> usize,
    ) -> std::ops::Range<usize> {
        let start = self.seen;
        self.seen += count;
        let relative = |position: usize| position.saturating_sub(start).min(count);
        let included = relative(self.slice.start)..relative(self.slice.end);
        let on_page = |position| relative(position).clamp(included.start, included.end);
        let page = on_page(self.page.start)..on_page(self.page.end);
        self.total += included.len();
        if included != page {
            // Variables, canonical IRIs and structural labels need no JSON escaping.
            let envelope = if blank {
                r#"{"":{"type":"blank_node","value":""}},"#
            } else {
                r#"{"":{"type":"iri","value":""}},"#
            };
            for omitted in [included.start..page.start, page.end..included.end] {
                if !omitted.is_empty() {
                    self.omitted_bytes = self
                        .omitted_bytes
                        .saturating_add(
                            omitted
                                .len()
                                .saturating_mul(envelope.len() + self.variable_bytes),
                        )
                        .saturating_add(bytes(omitted));
                }
            }
        }
        page
    }

    /// The number of rows selected for this page.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.page
            .end
            .min(self.slice.end)
            .min(self.seen)
            .saturating_sub(self.page.start)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct HistoryRequirements {
    pub(super) required: bool,
    pub(super) supported: bool,
}

impl HistoryRequirements {
    pub(super) fn include_patterns(
        &mut self,
        patterns: &[TriplePattern],
        symbols: &SymbolTerms<'_>,
    ) {
        self.required |= patterns.iter().any(history_property);
        let selection = history_patterns(patterns, symbols);
        self.supported &= selection.is_some_and(|selection| match selection {
            SymbolSelection::Identified(id) => {
                rift_protocol::identity::SymbolAddress::parse(id).is_ok()
            }
            _ => true,
        });
    }
}

/// Captured syntax elements for the selected physical declarations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxSelection<'query> {
    /// The logical symbols whose declarations supply the syntax elements.
    pub symbols: SymbolSelection<'query>,
    /// The required source unit of the element's range or contribution.
    pub unit: Option<&'query str>,
    /// Whether the pattern requests exact syntax element source text.
    pub source: bool,
}

/// One direction and kind acquired at a path position.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AdjacencyStep {
    /// Required adjacency relative to the current symbol.
    pub direction: TraversalDirection,
    /// Required edge kind.
    pub kind: EdgeKind,
}

/// The declaration item facts required by a reached-symbol pattern.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReachedContributions {
    /// The query can inspect the exact declaration excerpt.
    pub source: bool,
    /// The query can inspect syntax kinds or languages.
    pub syntax_metadata: bool,
}

/// The complete adjacency selected by an anchored query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdjacencySelection {
    /// Canonical start of the walk.
    pub seed: SymbolAddress,
    first_step: AdjacencyStep,
    steps: Vec<AdjacencyStep>,
    /// Maximum number of hops, or a walk to exhaustion.
    pub depth: Option<u32>,
    /// Whether the pattern projects logical facts about reached symbols.
    pub symbol_details: bool,
    /// Declaration item facts selected for reached symbols.
    pub syntax_elements: Option<ReachedContributions>,
    /// Whether physical usage records and their evidence must also be projected.
    pub occurrences: Option<OccurrenceSelection>,
}

impl AdjacencySelection {
    /// The operation required at this path position.
    #[must_use]
    pub fn step(&self, depth: u32) -> AdjacencyStep {
        usize::try_from(depth)
            .ok()
            .and_then(|position| self.steps.get(position))
            .copied()
            .unwrap_or(self.first_step)
    }

    /// Whether an occurrence's enclosing symbol is required for the graph result.
    #[must_use]
    pub fn requires_enclosing(&self) -> bool {
        self.occurrences.is_none_or(|usage| usage.enclosing)
    }

    /// Whether every step goes from a symbol to what it uses.
    fn follows_outgoing(&self) -> bool {
        std::iter::once(&self.first_step)
            .chain(&self.steps)
            .all(|step| step.direction == TraversalDirection::Out)
    }

    /// Whether path positions require different acquisition operations.
    #[must_use]
    pub fn has_distinct_steps(&self) -> bool {
        !self.steps.is_empty()
    }
}

impl GraphQuery {
    /// Selects symbols whose commit or release history the query requires.
    #[must_use]
    pub fn history_selection(&self) -> Option<SymbolSelection<'_>> {
        if !self.admission().history.required {
            return None;
        }
        if let QueryExpression::Bgp { patterns } = query_pattern(self) {
            return history_patterns(patterns, &SymbolTerms::of(patterns));
        }
        self.admission()
            .history
            .supported
            .then_some(SymbolSelection::All)
    }

    /// Proves the parsed expression can be evaluated using symbol facts alone.
    ///
    /// An expression that may inspect other facts requires the full acquisition path.
    #[must_use]
    pub fn symbol_selection(&self) -> Option<SymbolSelection<'_>> {
        if !self.reads_base() {
            return None;
        }
        // The parser projects the body of every query, also one that is left out. A query that
        // names the local graph reads the project, also under a package in its context.
        if !self.names_local_graph()
            && let Query::Describe(query) = self.query()
            && let QueryExpression::Extend {
                inner,
                expression: Expression::NamedNode(target),
                ..
            } = &query.pattern
            && let QueryExpression::Project { inner, .. } = inner.as_ref()
            && matches!(inner.as_ref(), QueryExpression::Bgp { patterns } if patterns.is_empty())
            && rift_protocol::identity::SymbolAddress::parse(target.as_str()).is_ok()
        {
            return Some(SymbolSelection::Identified(target.as_str()));
        }
        let selection = match query_pattern(self) {
            QueryExpression::Bgp { patterns } => {
                symbol_patterns(patterns, &SymbolTerms::of(patterns))
            }
            _ => None,
        };
        let selection = selection.or_else(|| self.symbol_only().then_some(SymbolSelection::All));
        // A list of addresses permits direct lookups even when the names are unknown.
        if self.symbol_only()
            && let Some(addresses) = &self.admission().symbol_addresses
        {
            return Some(SymbolSelection::AnyIdentified(addresses));
        }
        // `VALUES`, `FILTER` and a pattern around an `OPTIONAL` can state the names as well.
        match (selection, &self.admission().symbol_names) {
            (Some(SymbolSelection::All | SymbolSelection::Named(_)), Some(names))
                if self.symbol_only() =>
            {
                if let Some(language) = required_language(query_pattern(self)) {
                    Some(SymbolSelection::NamedIn(names, language))
                } else if selection == Some(SymbolSelection::All) {
                    Some(SymbolSelection::AnyNamed(names))
                } else {
                    selection
                }
            }
            (selection, _) => selection,
        }
    }

    /// Proves how many independent symbol matches suffice for this query. Inspect the
    /// original algebra here. Stripping modifiers as for inventory selection would hide
    /// ordering, aggregation, filters and inner slices that need later facts.
    #[must_use]
    pub fn symbol_scan(&self) -> Option<SymbolScan<'_>> {
        if self.names_local_graph() || self.is_ordered() {
            return None;
        }
        let (expression, ask) = match self.query() {
            Query::Ask(query) if self.admits_witness() => (&query.expression, true),
            Query::Select(query) if !self.is_exact() => (&query.expression, false),
            _ => return None,
        };
        let (inner, rows) = match expression {
            QueryExpression::Slice {
                inner,
                offset,
                limit,
            } => {
                let rows = match limit {
                    Some(0) => 0,
                    _ if ask => offset.checked_add(1)?,
                    Some(limit) => offset.checked_add(*limit)?,
                    None => return None,
                };
                (inner.as_ref(), rows)
            }
            _ if ask => (expression, 1),
            _ => return None,
        };
        let (inner, distinct) = match inner {
            QueryExpression::Distinct { inner } | QueryExpression::Reduced { inner } => {
                (inner.as_ref(), true)
            }
            _ => (inner, false),
        };
        let QueryExpression::Project { inner, variables } = inner else {
            return None;
        };
        let QueryExpression::Bgp { patterns } = inner.as_ref() else {
            return None;
        };
        let first = patterns.first()?;
        let TermPattern::Variable(subject) = &first.subject else {
            return None;
        };
        if distinct && !variables.contains(subject) {
            return None;
        }

        let mut scan = SymbolScan {
            rows,
            name: None,
            kind: None,
            language: None,
        };
        let mut bound = BTreeSet::from([subject]);
        for pattern in patterns {
            if pattern.subject != first.subject {
                return None;
            }
            if is_symbol_class(pattern) {
                continue;
            }
            let field = property(pattern)?;
            match &pattern.object {
                TermPattern::Variable(variable)
                    if matches!(field, "name" | "kind" | "language" | "revision")
                        && bound.insert(variable) => {}
                TermPattern::Literal(value) if *value.datatype() == xsd::STRING => {
                    let slot = match field {
                        "name" => &mut scan.name,
                        "kind" => &mut scan.kind,
                        "language" => &mut scan.language,
                        _ => return None,
                    };
                    if slot.replace(value.value()).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(scan)
    }

    /// The window of a distinct, ordered subject projection over a single name triple.
    #[must_use]
    pub fn ordered_symbol_name(
        &self,
        page: &rift_protocol::read::Pagination,
    ) -> Option<NameWindow> {
        let Query::Select(select) = self.query() else {
            return None;
        };
        if select.dataset.is_some() || self.is_exact() {
            return None;
        }
        let (pattern, offset, limit) = match &select.expression {
            QueryExpression::Slice {
                inner,
                offset,
                limit,
            } => (inner.as_ref(), *offset, *limit),
            pattern => (pattern, 0, None),
        };
        let QueryExpression::Distinct { inner } = pattern else {
            return None;
        };
        let QueryExpression::Project { inner, variables } = inner.as_ref() else {
            return None;
        };
        let QueryExpression::OrderBy { inner, expression } = inner.as_ref() else {
            return None;
        };
        let QueryExpression::Bgp { patterns } = inner.as_ref() else {
            return None;
        };
        let ([variable], [ordering], [triple]) = (
            variables.as_slice(),
            expression.as_slice(),
            patterns.as_slice(),
        ) else {
            return None;
        };
        let (order, descending) = match ordering {
            OrderExpression::Asc(Expression::Variable(order)) => (order, false),
            OrderExpression::Desc(Expression::Variable(order)) => (order, true),
            _ => return None,
        };
        if variable == order
            && matches!(&triple.subject, TermPattern::Variable(subject) if subject == variable)
            && property(triple) == Some("name")
            && let TermPattern::Literal(name) = &triple.object
            && *name.datatype() == xsd::STRING
            && self.reads_base()
            && !self.names_local_graph()
        {
            let offset = usize::try_from(offset).unwrap_or(usize::MAX);
            let limit = limit
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(usize::MAX);
            let size = usize::try_from(page.max_results).unwrap_or(usize::MAX);
            let start = offset.saturating_add(page.offset());
            return Some(NameWindow {
                name: name.value().to_owned(),
                descending,
                size,
                slice: offset..offset.saturating_add(limit),
                page: start..start.saturating_add(size),
                variable_bytes: variable.as_str().len(),
                seen: 0,
                total: 0,
                preceding: 0,
                omitted_bytes: 0,
                blank_prefix: 0,
            });
        }
        None
    }

    /// Proves that a graph pattern needs only the syntax elements of selected declarations.
    #[must_use]
    pub fn syntax_element_selection(&self) -> Option<SyntaxSelection<'_>> {
        let (patterns, parents) = match query_pattern(self) {
            QueryExpression::Bgp { patterns } => (patterns, None),
            QueryExpression::LeftJoin {
                left,
                right,
                expression: None,
            } => {
                let (QueryExpression::Bgp { patterns }, QueryExpression::Bgp { patterns: parents }) =
                    (left.as_ref(), right.as_ref())
                else {
                    return None;
                };
                (patterns, Some(parents))
            }
            _ => return None,
        };
        let owner = patterns.iter().find(|triple| {
            property(triple) == Some("of")
                && patterns.iter().any(|field| {
                    field.subject == triple.subject
                        && (property(field) == Some("index") || is_class(field, "SyntaxElement"))
                })
        })?;
        if let Some(parents) = parents {
            let parent = parents.iter().find(|triple| {
                triple.subject == owner.subject && property(triple) == Some("parent")
            })?;
            if parents.len() != 2
                || !parents.iter().any(|triple| {
                    triple.subject == parent.object && property(triple) == Some("index")
                })
            {
                return None;
            }
        }
        let ranges = patterns
            .iter()
            .filter(|triple| triple.subject == owner.subject && property(triple) == Some("range"))
            .map(|triple| &triple.object)
            .collect::<Vec<_>>();
        let contributions = patterns
            .iter()
            .filter(|triple| {
                triple.subject == owner.subject && property(triple) == Some("contribution")
            })
            .map(|triple| &triple.object)
            .collect::<Vec<_>>();
        let mut name = None;
        let mut source = false;
        for triple in patterns {
            let predicate = property(triple);
            if triple.subject == owner.subject {
                match predicate {
                    Some("of") if triple == owner => {}
                    Some("source") => source = true,
                    Some("range" | "index" | "contribution" | "kind" | "language") => {}
                    _ if is_class(triple, "SyntaxElement") => {}
                    _ => return None,
                }
            } else if triple.subject == owner.object {
                match predicate {
                    Some("name") => {
                        if let TermPattern::Literal(value) = &triple.object {
                            name = Some(value.value());
                        }
                    }
                    Some("kind" | "language" | "revision") => {}
                    _ if is_symbol_class(triple) => {}
                    _ => return None,
                }
            } else if !syntax_location_detail(triple, &ranges, &contributions) {
                return None;
            }
        }
        let symbols = if let TermPattern::NamedNode(syntax_element) = &owner.object {
            rift_protocol::identity::SymbolAddress::parse(syntax_element.as_str()).ok()?;
            SymbolSelection::Identified(syntax_element.as_str())
        } else if let Some(name) = name {
            SymbolSelection::Named(name)
        } else {
            SymbolSelection::All
        };
        let unit = patterns.iter().find_map(|field| {
            if property(field) == Some("unit")
                && (ranges.contains(&&field.subject) || contributions.contains(&&field.subject))
                && let TermPattern::NamedNode(unit) = &field.object
            {
                return Some(unit.as_str());
            }
            None
        });
        Some(SyntaxSelection {
            symbols,
            unit,
            source,
        })
    }

    /// The one symbol whose own facts answer the query.
    #[must_use]
    pub fn selected_symbol(&self) -> Option<&str> {
        let selection = self
            .syntax_element_selection()
            .map(|selected| selected.symbols)
            .or_else(|| self.history_selection())
            .or_else(|| self.symbol_selection());
        match selection {
            Some(SymbolSelection::Identified(id)) => Some(id),
            _ => None,
        }
    }

    /// Whether a query under a package reads the release alone, apart from its services: it
    /// asks for the facts of one symbol, or follows the outgoing edges of one.
    ///
    /// Any other pattern also reads the project: its symbols and edges, the packages its
    /// manifests name, and for an incoming edge its uses of the symbol.
    #[must_use]
    pub fn reads_release_alone(&self) -> bool {
        if !self.reads_base() {
            return true;
        }
        if self.names_local_graph() || self.reads_package_namespaces() {
            return false;
        }
        self.adjacency_selection().map_or_else(
            || self.semantic_inventory().is_none() && self.selected_symbol().is_some(),
            |walk| walk.follows_outgoing(),
        )
    }

    /// Finds a statically anchored path or physical usage selection.
    #[must_use]
    pub fn adjacency_selection(&self) -> Option<AdjacencySelection> {
        let pattern = query_pattern(self);
        if let QueryExpression::Path {
            subject,
            path,
            object,
        } = pattern
        {
            if let Some((kind, reversed, depth)) = uniform_path(path) {
                return adjacency(subject, object, kind, reversed, depth);
            }
            let mut steps = fixed_path(path)?;
            if let Some(seed) = symbol(subject) {
                return layered_adjacency(seed, steps);
            }
            steps.reverse();
            for step in &mut steps {
                step.direction = opposite(step.direction);
            }
            return layered_adjacency(symbol(object)?, steps);
        }
        let mut expressions = vec![pattern];
        let mut triples = Vec::new();
        let mut locations = Vec::new();
        while let Some(expression) = expressions.pop() {
            match expression {
                QueryExpression::Bgp { patterns } => triples.extend(patterns),
                QueryExpression::Join { left, right } => {
                    expressions.extend([left.as_ref(), right.as_ref()]);
                }
                QueryExpression::Path { subject, path, .. } => locations.push((subject, path)),
                QueryExpression::Graph {
                    name: NamedNodePattern::NamedNode(graph),
                    ..
                } if self
                    .retrieval_requests()
                    .iter()
                    .any(|selection| &selection.graph == graph) => {}
                _ => return None,
            }
        }
        if let Some(usage) = usage_selection(&triples, &locations) {
            return Some(usage);
        }
        if !locations.is_empty() {
            return None;
        }
        if !self.edge_reification().is_empty()
            && let Some(selected) = reified_adjacency(&triples)
        {
            return Some(selected);
        }
        let (edges, details): (Vec<_>, Vec<_>) = triples
            .into_iter()
            .partition(|edge| property(edge).and_then(kind).is_some());
        let details = edge_details(&edges, &details)?;
        let (symbol_details, syntax_elements) = endpoint_details(&edges, &details)?;
        let mut selected = adjacency_patterns(&edges).or_else(|| layered_patterns(&edges))?;
        selected.symbol_details = symbol_details;
        selected.syntax_elements = syntax_elements;
        Some(selected)
    }
}

/// Selects one anchored relation and the metadata on its reifier and source spans.
fn reified_adjacency(triples: &[&TriplePattern]) -> Option<AdjacencySelection> {
    let mut reifiers = triples.iter().copied().filter(|pattern| {
        matches!(&pattern.predicate, NamedNodePattern::NamedNode(iri) if *iri == rdf::REIFIES)
    });
    let reifier = reifiers.next()?;
    if reifiers.next().is_some() {
        return None;
    }
    let TermPattern::Triple(relation) = &reifier.object else {
        return None;
    };
    let kind = property(relation).and_then(kind)?;
    let mut spans = Vec::new();
    let mut remaining = Vec::new();
    for &pattern in triples {
        if pattern == reifier || pattern == relation.as_ref() {
            continue;
        }
        match property(pattern) {
            Some("targetContribution" | "occurrence") if pattern.subject == reifier.subject => {
                spans.push(&pattern.object);
            }
            Some(
                "targetRevision" | "derivation" | "provider" | "confidence" | "validFrom"
                | "validTo",
            ) if pattern.subject == reifier.subject => {}
            _ => remaining.push(pattern),
        }
    }
    if remaining.iter().any(|pattern| {
        !matches!(property(pattern), Some("unit" | "start" | "end"))
            || !spans.contains(&&pattern.subject)
    }) {
        return None;
    }
    adjacency(&relation.subject, &relation.object, kind, false, Some(1))
}

fn query_pattern(query: &GraphQuery) -> &QueryExpression {
    let row_expressions_only = query.admission().embedded_patterns == 0;
    let mut expression = match query.query() {
        Query::Select(query) => &query.expression,
        Query::Ask(query) => &query.expression,
        Query::Construct(query) => &query.expression,
        Query::Describe(query) => &query.pattern,
    };
    loop {
        expression = match expression {
            QueryExpression::Graph {
                name: NamedNodePattern::NamedNode(name),
                inner,
            } if name.as_str() == super::LOCAL_GRAPH => inner,
            QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner, .. }
            | QueryExpression::Reduced { inner, .. }
            | QueryExpression::Slice { inner, .. } => inner,
            QueryExpression::Filter { inner, .. }
            | QueryExpression::Extend { inner, .. }
            | QueryExpression::Group { inner, .. }
            | QueryExpression::OrderBy { inner, .. }
                if row_expressions_only =>
            {
                inner
            }
            _ => return expression,
        };
    }
}

fn edge_details<'query>(
    edges: &[&TriplePattern],
    details: &[&'query TriplePattern],
) -> Option<Vec<&'query TriplePattern>> {
    let mut remaining = Vec::new();
    for &detail in details {
        let describes_edge = details.iter().any(|from| {
            property(from) == Some("from")
                && from.subject == detail.subject
                && details.iter().any(|to| {
                    property(to) == Some("to")
                        && to.subject == from.subject
                        && edges
                            .iter()
                            .any(|edge| edge.subject == from.object && edge.object == to.object)
                })
        });
        if describes_edge {
            if !matches!(
                property(detail),
                Some("from" | "to" | "provider" | "kinds" | "derivation" | "kind")
            ) && !is_class(detail, "Edge")
            {
                return None;
            }
        } else {
            remaining.push(detail);
        }
    }
    Some(remaining)
}

fn endpoint_details(
    edges: &[&TriplePattern],
    details: &[&TriplePattern],
) -> Option<(bool, Option<ReachedContributions>)> {
    let endpoint = |term: &TermPattern| {
        edges
            .iter()
            .any(|edge| &edge.subject == term || &edge.object == term)
    };
    let mut syntax_owner = details.iter().filter(|detail| {
        property(detail) == Some("of")
            && endpoint(&detail.object)
            && details.iter().any(|field| {
                field.subject == detail.subject
                    && property(field) == Some("index")
                    && matches!(&field.object, TermPattern::Literal(value) if value.value() == "0")
            })
    });
    let owner = syntax_owner.next().copied();
    if syntax_owner.next().is_some() {
        return None;
    }
    let mut ranges = Vec::new();
    let mut contributions = Vec::new();
    if let Some(owner) = owner {
        ranges.extend(
            details
                .iter()
                .filter(|detail| {
                    detail.subject == owner.subject && property(detail) == Some("range")
                })
                .map(|detail| &detail.object),
        );
        contributions.extend(
            details
                .iter()
                .filter(|field| {
                    field.subject == owner.subject && property(field) == Some("contribution")
                })
                .map(|field| &field.object),
        );
    }
    let mut symbols = false;
    let mut syntax_elements = ReachedContributions::default();
    for &detail in details {
        let predicate = property(detail);
        if endpoint(&detail.subject)
            && (matches!(predicate, Some("name" | "kind" | "language" | "revision"))
                || is_symbol_class(detail))
        {
            symbols = true;
        } else if let Some(owner) = owner.filter(|owner| detail.subject == owner.subject) {
            match predicate {
                Some("of") if detail == owner => {}
                Some("source") => syntax_elements.source = true,
                Some("kind" | "language") => syntax_elements.syntax_metadata = true,
                Some("range" | "index" | "contribution") => {}
                _ if is_class(detail, "SyntaxElement") => {}
                _ => return None,
            }
        } else if !syntax_location_detail(detail, &ranges, &contributions) {
            return None;
        }
    }
    Some((symbols, owner.map(|_| syntax_elements)))
}

fn syntax_location_detail(
    field: &TriplePattern,
    ranges: &[&TermPattern],
    contributions: &[&TermPattern],
) -> bool {
    let predicate = property(field);
    (ranges.contains(&&field.subject) && matches!(predicate, Some("unit" | "start" | "end")))
        || (contributions.contains(&&field.subject)
            && (matches!(
                predicate,
                Some("unit" | "start" | "end" | "revision" | "of" | "kind")
            ) || is_class(field, "Occurrence")))
}

fn property(pattern: &TriplePattern) -> Option<&str> {
    let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
        return None;
    };
    predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE)
}

fn kind(name: &str) -> Option<EdgeKind> {
    match name {
        "calls" => Some(EdgeKind::Calls),
        "references" => Some(EdgeKind::References),
        "imports" => Some(EdgeKind::Imports),
        "aliases" => Some(EdgeKind::Aliases),
        "extends" => Some(EdgeKind::Extends),
        "implements" => Some(EdgeKind::Implements),
        "contains" => Some(EdgeKind::Contains),
        "overrides" => Some(EdgeKind::Overrides),
        "declares" => Some(EdgeKind::Declares),
        "reads" => Some(EdgeKind::Reads),
        "writes" => Some(EdgeKind::Writes),
        "hasType" => Some(EdgeKind::HasType),

        _ => None,
    }
}

fn symbol(term: &TermPattern) -> Option<SymbolAddress> {
    let TermPattern::NamedNode(name) = term else {
        return None;
    };
    SymbolAddress::parse(name.as_str()).ok()
}

fn adjacency(
    subject: &TermPattern,
    object: &TermPattern,
    kind: EdgeKind,
    reversed: bool,
    depth: Option<u32>,
) -> Option<AdjacencySelection> {
    let (source, target) = if reversed {
        (object, subject)
    } else {
        (subject, object)
    };
    let incoming = symbol(target).map(|seed| (seed, TraversalDirection::In));
    let outgoing = symbol(source).map(|seed| (seed, TraversalDirection::Out));
    let (seed, direction) = match kind {
        EdgeKind::References => incoming.or(outgoing)?,
        _ => outgoing.or(incoming)?,
    };
    Some(AdjacencySelection {
        seed,
        first_step: AdjacencyStep { direction, kind },
        steps: Vec::new(),
        depth,
        symbol_details: false,
        syntax_elements: None,
        occurrences: None,
    })
}

fn adjacency_patterns(triples: &[&TriplePattern]) -> Option<AdjacencySelection> {
    let first = triples.first()?;
    let kind = property(first).and_then(kind)?;
    if triples
        .iter()
        .any(|edge| property(edge).and_then(self::kind) != Some(kind))
    {
        return None;
    }
    let directions = match kind {
        EdgeKind::References => [TraversalDirection::In, TraversalDirection::Out],
        _ => [TraversalDirection::Out, TraversalDirection::In],
    };
    let depth = u32::try_from(triples.len()).ok()?;
    for direction in directions {
        fn subject(edge: &TriplePattern) -> &TermPattern {
            &edge.subject
        }
        fn object(edge: &TriplePattern) -> &TermPattern {
            &edge.object
        }
        type Endpoint = fn(&TriplePattern) -> &TermPattern;
        let (start, end): (Endpoint, Endpoint) = match direction {
            TraversalDirection::Out => (subject, object),
            TraversalDirection::In => (object, subject),
        };
        for edge in triples {
            let mut current = start(edge);
            let Some(seed) = symbol(current) else {
                continue;
            };
            let mut remaining = triples.to_vec();
            for _ in 0..triples.len() {
                let mut next = remaining
                    .iter()
                    .enumerate()
                    .filter(|(_, edge)| start(edge) == current);
                let Some((index, edge)) = next.next() else {
                    break;
                };
                if next.next().is_some() {
                    break;
                }
                current = end(edge);
                remaining.swap_remove(index);
            }
            if remaining.is_empty() {
                return Some(AdjacencySelection {
                    seed,
                    first_step: AdjacencyStep { direction, kind },
                    steps: Vec::new(),
                    depth: Some(depth),
                    symbol_details: false,
                    syntax_elements: None,
                    occurrences: None,
                });
            }
        }
    }
    None
}

fn layered_adjacency(seed: SymbolAddress, steps: Vec<AdjacencyStep>) -> Option<AdjacencySelection> {
    Some(AdjacencySelection {
        seed,
        first_step: *steps.first()?,
        depth: Some(u32::try_from(steps.len()).ok()?),
        steps,
        symbol_details: false,
        syntax_elements: None,
        occurrences: None,
    })
}

fn opposite(direction: TraversalDirection) -> TraversalDirection {
    match direction {
        TraversalDirection::In => TraversalDirection::Out,
        TraversalDirection::Out => TraversalDirection::In,
    }
}

fn fixed_path(path: &PropertyPathExpression) -> Option<Vec<AdjacencyStep>> {
    let mut pending = vec![(path, TraversalDirection::Out)];
    let mut steps = Vec::new();
    while let Some((path, direction)) = pending.pop() {
        match path {
            PropertyPathExpression::Link(predicate) => {
                let kind = kind(predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE)?)?;
                steps.push(AdjacencyStep { direction, kind });
            }
            PropertyPathExpression::Inv(path) => pending.push((path, opposite(direction))),
            PropertyPathExpression::Seq(left, right) => {
                let (start, end) = if direction == TraversalDirection::Out {
                    (left, right)
                } else {
                    (right, left)
                };
                pending.extend([(end.as_ref(), direction), (start.as_ref(), direction)]);
            }
            _ => return None,
        }
    }
    Some(steps)
}

fn layered_patterns(triples: &[&TriplePattern]) -> Option<AdjacencySelection> {
    for initial in triples
        .iter()
        .flat_map(|edge| [&edge.subject, &edge.object])
    {
        let Some(seed) = symbol(initial) else {
            continue;
        };
        let mut current = initial;
        let mut remaining = triples.to_vec();
        let mut steps = Vec::new();
        while !remaining.is_empty() {
            let mut next = remaining.iter().enumerate().filter_map(|(index, edge)| {
                let kind = property(edge).and_then(kind)?;
                if &edge.subject == current {
                    Some((
                        index,
                        &edge.object,
                        AdjacencyStep {
                            direction: TraversalDirection::Out,
                            kind,
                        },
                    ))
                } else if &edge.object == current {
                    Some((
                        index,
                        &edge.subject,
                        AdjacencyStep {
                            direction: TraversalDirection::In,
                            kind,
                        },
                    ))
                } else {
                    None
                }
            });
            let Some((index, end, step)) = next.next() else {
                break;
            };
            if next.next().is_some() {
                break;
            }
            current = end;
            steps.push(step);
            remaining.swap_remove(index);
        }
        if remaining.is_empty() {
            return layered_adjacency(seed, steps);
        }
    }
    None
}

fn usage_selection(
    triples: &[&TriplePattern],
    locations: &[(&TermPattern, &PropertyPathExpression)],
) -> Option<AdjacencySelection> {
    let usage = triples
        .iter()
        .find(|triple| property(triple) == Some("usages"))?;
    let seed = symbol(&usage.subject)?;
    let ranges: Vec<_> = triples
        .iter()
        .filter(|triple| triple.subject == usage.object && property(triple) == Some("range"))
        .map(|triple| &triple.object)
        .collect();
    let mut source = false;
    let mut usage_enclosing = false;
    let mut call_kind = false;
    let mut other_kind = false;
    for &triple in triples {
        match property(triple) {
            Some("usages") if triple == *usage => {}
            Some("source") if triple.subject == usage.object => source = true,
            Some("of") if triple.subject == usage.object => usage_enclosing = true,
            Some("kind") if triple.subject == usage.object => {
                let calls = matches!(&triple.object, TermPattern::Literal(value)
                    if value.value() == "calls" && *value.datatype() == xsd::STRING);
                call_kind |= calls;
                other_kind |= !calls;
            }
            Some("range") if triple.subject == usage.object => {}
            Some("unit" | "start" | "end") if ranges.contains(&&triple.subject) => {}
            _ if is_occurrence_class(triple) && triple.subject == usage.object => {}
            _ => return None,
        }
    }
    for &(subject, path) in locations {
        let PropertyPathExpression::Seq(range, field) = path else {
            return None;
        };
        let (PropertyPathExpression::Link(range), PropertyPathExpression::Link(field)) =
            (range.as_ref(), field.as_ref())
        else {
            return None;
        };
        if subject != &usage.object
            || range.as_str().strip_prefix(VOCABULARY_NAMESPACE) != Some("range")
            || !matches!(
                field.as_str().strip_prefix(VOCABULARY_NAMESPACE),
                Some("start" | "end" | "unit")
            )
        {
            return None;
        }
    }
    let kind = if call_kind
        && !other_kind
        && rift_protocol::identity::SymbolAddress::parse(seed.as_str()).is_ok()
    {
        EdgeKind::Calls
    } else {
        EdgeKind::References
    };
    Some(AdjacencySelection {
        seed,
        first_step: AdjacencyStep {
            direction: TraversalDirection::In,
            kind,
        },
        steps: Vec::new(),
        depth: Some(1),
        symbol_details: false,
        syntax_elements: None,
        occurrences: Some(OccurrenceSelection {
            source,
            enclosing: usage_enclosing,
        }),
    })
}

fn is_occurrence_class(pattern: &TriplePattern) -> bool {
    matches!(&pattern.predicate, NamedNodePattern::NamedNode(predicate) if predicate.as_str() == rdf::TYPE.as_str())
        && matches!(&pattern.object, TermPattern::NamedNode(class) if class.as_str().strip_prefix(VOCABULARY_NAMESPACE) == Some("Occurrence"))
}

fn uniform_path(path: &PropertyPathExpression) -> Option<(EdgeKind, bool, Option<u32>)> {
    enum Work<'path> {
        Visit(&'path PropertyPathExpression, bool),
        Combine { sequence: bool },
        Closure,
    }
    let mut work = vec![Work::Visit(path, false)];
    let mut results: Vec<(EdgeKind, bool, Option<u32>)> = Vec::new();
    while let Some(next) = work.pop() {
        match next {
            Work::Visit(path, reversed) => match path {
                PropertyPathExpression::Link(name) => {
                    let kind = kind(name.as_str().strip_prefix(VOCABULARY_NAMESPACE)?)?;
                    results.push((kind, reversed, Some(1)));
                }
                PropertyPathExpression::Inv(path) => work.push(Work::Visit(path, !reversed)),
                PropertyPathExpression::Seq(left, right)
                | PropertyPathExpression::Alt(left, right) => {
                    work.extend([
                        Work::Combine {
                            sequence: matches!(path, PropertyPathExpression::Seq(..)),
                        },
                        Work::Visit(right, reversed),
                        Work::Visit(left, reversed),
                    ]);
                }
                PropertyPathExpression::ZeroOrMorePath(path)
                | PropertyPathExpression::OneOrMorePath(path) => {
                    work.extend([Work::Closure, Work::Visit(path, reversed)]);
                }
                PropertyPathExpression::ZeroOrOnePath(path) => {
                    work.push(Work::Visit(path, reversed));
                }
                PropertyPathExpression::Nps(_) => return None,
            },
            Work::Closure => results.last_mut()?.2 = None,
            Work::Combine { sequence } => {
                let (right, right_reversed, right_depth) = results.pop()?;
                let (left, left_reversed, left_depth) = results.pop()?;
                if left != right || left_reversed != right_reversed {
                    return None;
                }
                let depth = match (left_depth, right_depth) {
                    (Some(left), Some(right)) if sequence => Some(left.checked_add(right)?),
                    (Some(left), Some(right)) => Some(left.max(right)),
                    _ => None,
                };
                results.push((left, left_reversed, depth));
            }
        }
    }
    results.pop()
}

/// A language required of every subject. A joined VALUES table contributes no facts.
fn required_language(mut expression: &QueryExpression) -> Option<&str> {
    let patterns = loop {
        expression = match expression {
            QueryExpression::Bgp { patterns } => break patterns,
            QueryExpression::Join { left, right } => match (left.as_ref(), right.as_ref()) {
                (QueryExpression::Values { .. }, other)
                | (other, QueryExpression::Values { .. }) => other,
                _ => return None,
            },
            _ => return None,
        };
    };
    let first = patterns.first()?;
    if patterns
        .iter()
        .any(|pattern| pattern.subject != first.subject)
    {
        return None;
    }
    patterns.iter().find_map(|pattern| match &pattern.object {
        TermPattern::Literal(value)
            if property(pattern) == Some("language") && *value.datatype() == xsd::STRING =>
        {
            Some(value.value())
        }
        _ => None,
    })
}

/// The symbols whose facts answer `patterns`, or `None` when these read another fact.
/// `symbols` are the terms that only a symbol can match.
pub(super) fn symbol_patterns<'query>(
    patterns: &'query [TriplePattern],
    symbols: &SymbolTerms<'_>,
) -> Option<SymbolSelection<'query>> {
    let mut identity = None;
    let mut name = None;
    let single_subject = patterns.first().is_some_and(|first| {
        patterns
            .iter()
            .all(|pattern| pattern.subject == first.subject)
    });
    for pattern in patterns {
        if let TermPattern::NamedNode(subject) = &pattern.subject
            && let Ok(_) = rift_protocol::identity::SymbolAddress::parse(subject.as_str())
        {
            identity = Some(subject.as_str());
        }
        let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
            return None;
        };
        match predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE) {
            Some("name") => {
                if let TermPattern::Literal(value) = &pattern.object {
                    name = Some(value.value());
                }
            }
            Some("revision") => {}
            Some("kind" | "language") if symbols.contains(&pattern.subject) => {}
            _ if is_symbol_class(pattern) => {}
            _ => return None,
        }
    }
    if let Some(identity) = identity.filter(|_| single_subject) {
        return Some(SymbolSelection::Identified(identity));
    }
    Some(match name.filter(|_| single_subject) {
        Some(name) => SymbolSelection::Named(name),
        None => SymbolSelection::All,
    })
}

fn is_symbol_class(pattern: &TriplePattern) -> bool {
    is_class(pattern, "Symbol")
}

pub(super) fn history_property(pattern: &TriplePattern) -> bool {
    if let (NamedNodePattern::NamedNode(predicate), TermPattern::Triple(reified)) =
        (&pattern.predicate, &pattern.object)
        && *predicate == rdf::REIFIES
    {
        return history_property(reified);
    }
    matches!(
        property(pattern),
        Some("introducedIn" | "changedIn" | "removedIn" | "coChanges" | "commitCount")
    )
}

pub(super) fn history_patterns<'query>(
    patterns: &'query [TriplePattern],
    terms: &SymbolTerms<'_>,
) -> Option<SymbolSelection<'query>> {
    if !patterns.iter().any(|pattern| {
        history_property(pattern) || is_class(pattern, "Revision") || is_class(pattern, "Commit")
    }) {
        return symbol_patterns(patterns, terms);
    }
    let symbols: Vec<_> = patterns
        .iter()
        .filter(|pattern| {
            !history_property(pattern)
                && !is_class(pattern, "Revision")
                && !is_class(pattern, "Commit")
        })
        .cloned()
        .collect();
    symbol_patterns(&symbols, terms)?;
    let mut subjects = Vec::new();
    let mut name = None;
    for pattern in patterns {
        if is_class(pattern, "Revision") || is_class(pattern, "Commit") {
            continue;
        }
        subjects.push(&pattern.subject);
        if property(pattern) == Some("name")
            && let TermPattern::Literal(value) = &pattern.object
        {
            name = Some(value.value());
        }
    }
    let single_subject = subjects
        .first()
        .is_some_and(|first| subjects.iter().all(|subject| subject == first));
    let mut identity = None;
    for subject in subjects {
        let TermPattern::NamedNode(subject) = subject else {
            continue;
        };
        rift_protocol::identity::SymbolAddress::parse(subject.as_str()).ok()?;
        identity = Some(subject.as_str());
    }
    Some(if single_subject {
        identity.map_or_else(
            || name.map_or(SymbolSelection::All, SymbolSelection::Named),
            SymbolSelection::Identified,
        )
    } else {
        SymbolSelection::All
    })
}

fn is_class(pattern: &TriplePattern, name: &str) -> bool {
    matches!(&pattern.predicate, NamedNodePattern::NamedNode(predicate) if predicate.as_str() == rdf::TYPE.as_str())
        && matches!(&pattern.object, TermPattern::NamedNode(class) if class.as_str().strip_prefix(VOCABULARY_NAMESPACE) == Some(name))
}
