//! Admission of a parsed query: the forms, clauses and joins the graph does not serve.

use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;

use oxrdf::NamedNode;
use oxrdf::vocab::rdf;
use rift_error::{RiftError, errors};
use rift_protocol::identity::NAMESPACE_URI_PREFIX;
use spargebra::Query;
use spargebra::algebra::{
    AggregateExpression, Expression, OrderExpression, PropertyPathExpression, QueryExpression,
};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};
use spargebra::vocab::sparql;

use super::expression::GROUP_CONCAT_PREFIX;
use super::inventory::{EdgeReification, SemanticInventory, written};
use super::limits::GraphLimits;
use super::query::refused;
use super::retrieval::{self, RetrievalSelection};
use super::symbols::{SymbolTerms, SymbolVariables, bound_symbols, bound_within, in_exists};

/// Most rows the `VALUES` tables of one join may multiply to, a guard on inline input.
const INLINE_ROWS_MAX: usize = 10_000;

/// The feature a join of patterns sharing no variable is refused as.
const CARTESIAN_PRODUCT: &str = "a cartesian product of patterns sharing no variable";

/// One algebra element still to inspect.
enum Visit<'a> {
    Pattern(&'a mut QueryExpression),
    Expression(&'a mut Expression),
}

#[derive(Clone, Debug, Default)]
pub(super) struct Admission {
    pub(super) separators: Vec<String>,
    pub(super) retrieval: Vec<RetrievalSelection>,
    pub(super) base: BaseReads,
    pub(super) symbol_only: bool,
    /// The names of all symbols whose facts a query of symbols alone reads, while it states them.
    pub(super) symbol_names: Option<BTreeSet<String>>,
    /// The addresses that cover every symbol pattern, when the query lists them.
    pub(super) symbol_addresses: Option<BTreeSet<String>>,
    pub(super) history: super::requirements::HistoryRequirements,
    pub(super) named_local: bool,
    pub(super) embedded_patterns: usize,
    pub(super) semantics: Option<SemanticInventory>,
    /// What kept `semantics` from being selected, as a refusal names it.
    pub(super) unserved: Option<String>,
    /// The constant names that select every fact the patterns read, while they do.
    pub(super) selection: Option<super::inventory::NamedSelection>,
    pub(super) reification: EdgeReification,
    /// The predicates of the facts outside retrieval services that can take part in the answer,
    /// or `None` when every fact can. Whether the local graph has a fact at all is no part of it.
    pub(super) predicates: Option<BTreeSet<NamedNode>>,
    /// Triple patterns that can read a candidate fact. Paths and descriptions can
    /// read intermediate nodes, so their endpoints alone cannot restrict the facts.
    pub(super) candidate_patterns: Option<Vec<TriplePattern>>,
    /// Whether the answer must hold in every resolution: any form but a `SELECT` of positive
    /// patterns under at most an outer slice.
    pub(super) answer: AnswerRequirement,
    /// Whether the outer SELECT orders its answer.
    pub(super) ordered: bool,
    reifier: ReifierReads,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AnswerRequirement {
    #[default]
    Rows,
    Witness,
    Exact,
}

#[derive(Clone, Debug, Default)]
pub(super) struct BaseReads {
    pub(super) any: bool,
    pub(super) package_namespaces: bool,
}

#[derive(Clone, Debug, Default)]
struct ReifierReads {
    present: bool,
    required: bool,
}

/// Refuses what the graph does not serve, renames each `GROUP_CONCAT` to its bounded form,
/// and returns the separators those forms take, by index.
///
/// spareval's hash join checks no cancellation between the rows it joins in memory, so rows
/// written inline would join past the deadline: the product of every `VALUES` table's row count
/// is refused past the inline row bound. Rows read from the dataset reach the token at every read.
///
/// The walk keeps an explicit stack, so algebra depth never deepens the call stack. Its work
/// is one step per algebra element, bounded by the query byte bound the parser ran under,
/// plus one scan of what every element with several parts holds, for the variables in scope and
/// those bound to symbols.
pub(super) fn admit(query: &mut Query, limits: &GraphLimits) -> Result<Admission, RiftError> {
    let named_local = query.dataset().is_some();
    if let Some(dataset) = query.dataset()
        && dataset
            .default
            .iter()
            .chain(dataset.named.iter().flatten())
            .any(|graph| graph.as_str() != super::LOCAL_GRAPH)
    {
        return refused("a FROM or FROM NAMED clause outside the selected local dataset");
    }
    let describes = matches!(query, Query::Describe(_));
    let selects = matches!(query, Query::Select(_));
    let asks = matches!(query, Query::Ask(_));
    let describes_namespace = matches!(query, Query::Describe(describe) if matches!(
        &describe.pattern,
        QueryExpression::Extend { expression: Expression::NamedNode(iri), .. }
            if iri.as_str().starts_with(NAMESPACE_URI_PREFIX)
    ));
    let mut joined = Joined::default();
    let root = match query {
        Query::Select(select) => &mut select.expression,
        Query::Ask(ask) => &mut ask.expression,
        Query::Construct(construct) => {
            joined.patterns = construct.template.len();
            &mut construct.expression
        }
        Query::Describe(describe) => &mut describe.pattern,
    };
    let mut admission = Admission {
        base: BaseReads {
            any: describes,
            package_namespaces: describes_namespace,
        },
        symbol_only: !describes,
        symbol_names: Some(BTreeSet::new()),
        symbol_addresses: Some(BTreeSet::new()),
        history: super::requirements::HistoryRequirements {
            supported: !describes,
            ..Default::default()
        },
        semantics: (!describes).then(SemanticInventory::default),
        selection: (!describes).then_some(super::inventory::NamedSelection {
            names: BTreeSet::new(),
            calls_only: true,
        }),
        predicates: (!describes).then(BTreeSet::new),
        candidate_patterns: (!describes).then(Vec::new),
        named_local,
        ordered: selects && outer_order(root),
        ..Admission::default()
    };
    let mut exact = false;
    let mut outer = true;
    let mut pending = Pending::from(Visit::Pattern(root));
    while let Some(visit) = pending.next(limits)? {
        match visit {
            Visit::Pattern(pattern) => {
                let outer = std::mem::take(&mut outer);
                exact |= match pattern {
                    QueryExpression::Slice { .. } => !outer,
                    QueryExpression::LeftJoin { .. }
                    | QueryExpression::Minus { .. }
                    | QueryExpression::Group { .. } => true,
                    _ => false,
                };
                joined.count(pattern);
                admit_pattern(pattern, &mut admission, &mut pending)?;
            }
            Visit::Expression(expression) => {
                let exists = matches!(expression, Expression::Exists(_));
                exact |= exists;
                admission.embedded_patterns += usize::from(exists);
                push_expression_children(expression, &mut pending);
            }
        }
    }
    admission.answer = if asks && !exact {
        AnswerRequirement::Witness
    } else if exact || !selects {
        AnswerRequirement::Exact
    } else {
        AnswerRequirement::Rows
    };
    joined.admit(limits)?;
    admission.reification = admission
        .reification
        .with_reified_context(admission.reifier.present);
    if admission.reifier.required && !admission.reifier.present {
        admission.refuse_inventory(
            "a property of an edge record or a place, without the pattern that leads to it"
                .to_owned(),
        );
    }
    if named_local && !admission.retrieval.is_empty() {
        return refused("explicit FROM with a retrieval service");
    }
    retrieval::select_files(root, &mut admission.retrieval)?;
    Ok(admission)
}

fn outer_order(mut expression: &QueryExpression) -> bool {
    loop {
        expression = match expression {
            QueryExpression::Slice { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner } => inner,
            QueryExpression::Project { inner, .. } => {
                return matches!(inner.as_ref(), QueryExpression::OrderBy { .. });
            }
            _ => return false,
        };
    }
}

impl Admission {
    /// Records what the predicates of `patterns` read of reified edges.
    fn reify_predicates(&mut self, patterns: &[TriplePattern]) {
        for predicate in patterns
            .iter()
            .filter_map(|pattern| match &pattern.predicate {
                NamedNodePattern::NamedNode(predicate) => Some(predicate),
                NamedNodePattern::Variable(_) => None,
            })
        {
            self.reifier.present |= *predicate == rdf::REIFIES;
            if let Some(name) = predicate.as_str().strip_prefix(super::VOCABULARY_NAMESPACE) {
                self.reifier.present |= EdgeReification::establishes_reified_context(name);
                self.reification.include(name);
            }
        }
    }

    /// Adds what an element reads, or keeps the first reason why no inventory answers it.
    fn include(
        &mut self,
        read: impl FnOnce(&mut SemanticInventory, &mut ReifierReads) -> Result<(), String>,
    ) {
        if let Some(required) = &mut self.semantics
            && let Err(unserved) = read(required, &mut self.reifier)
        {
            self.refuse_inventory(unserved);
        }
    }

    /// Adds predicates whose facts the query reads; `None` reads every fact.
    fn read_predicates(&mut self, read: Option<BTreeSet<NamedNode>>) {
        include_predicates(&mut self.predicates, read);
    }

    /// The walk is depth first and services cannot nest. Finish each service's
    /// patterns before starting the next one, including patterns inside EXISTS.
    fn read_service_predicates(&mut self, pattern: &QueryExpression) {
        let read = match pattern {
            QueryExpression::Bgp { patterns } => pattern_predicates(patterns),
            QueryExpression::Path { path, .. } => path_predicates(path),
            _ => return,
        };
        let selection = self.retrieval.last_mut().expect("a service was entered");
        include_predicates(&mut selection.predicates, read);
    }

    fn refuse_inventory(&mut self, unserved: String) {
        self.semantics = None;
        self.unserved.get_or_insert(unserved);
    }
}

/// The algebra elements still to inspect, each with its depth below the root, whether it lies
/// in a retrieval service, and the variables that the algebra around it binds to symbols.
struct Pending<'a> {
    stack: Vec<(Visit<'a>, usize, bool, Rc<SymbolVariables>)>,
    depth: usize,
    in_retrieval: bool,
    symbols: Rc<SymbolVariables>,
}

impl<'a> From<Visit<'a>> for Pending<'a> {
    fn from(root: Visit<'a>) -> Self {
        Self {
            stack: vec![(root, 0, false, Rc::default())],
            depth: 0,
            in_retrieval: false,
            symbols: Rc::default(),
        }
    }
}

impl<'a> Pending<'a> {
    /// The next element, or a refusal once one lies deeper than the planner and evaluator may
    /// recurse: both recurse once per level, and the text bounds bound the depth only as far
    /// as the parser and this scan agree on what the text holds.
    fn next(&mut self, limits: &GraphLimits) -> Result<Option<Visit<'a>>, RiftError> {
        let Some((visit, depth, in_retrieval, symbols)) = self.stack.pop() else {
            return Ok(None);
        };
        if depth > limits.algebra_depth_max() {
            return errors::search::query_structure_limit()
                .bound("algebra levels")
                .count(depth)
                .limit(limits.algebra_depth_max())
                .fail();
        }
        self.depth = depth;
        self.in_retrieval = in_retrieval;
        self.symbols = symbols;
        Ok(Some(visit))
    }

    /// Queues a child of the element last returned.
    fn push(&mut self, visit: Visit<'a>) {
        self.push_where(visit, Rc::clone(&self.symbols));
    }

    /// Queues a child whose variables in `symbols` are symbols in every solution that counts.
    fn push_where(&mut self, visit: Visit<'a>, symbols: Rc<SymbolVariables>) {
        self.stack
            .push((visit, self.depth + 1, self.in_retrieval, symbols));
    }

    /// Queues children of the element last returned.
    fn extend(&mut self, visits: impl IntoIterator<Item = Visit<'a>>) {
        for visit in visits {
            self.push(visit);
        }
    }
}

/// What one query joins: its leaf patterns, and the product of its inline rows.
struct Joined {
    patterns: usize,
    inline_rows: usize,
}

impl Default for Joined {
    fn default() -> Self {
        Self {
            patterns: 0,
            inline_rows: 1,
        }
    }
}

impl Joined {
    /// Counts the triple, path and `VALUES` patterns `pattern` holds itself.
    fn count(&mut self, pattern: &QueryExpression) {
        match pattern {
            QueryExpression::Bgp { patterns } => {
                self.patterns = self.patterns.saturating_add(patterns.len());
            }
            QueryExpression::Path { .. } => self.patterns = self.patterns.saturating_add(1),
            QueryExpression::Values { bindings, .. } => {
                self.patterns = self.patterns.saturating_add(1);
                self.inline_rows = self.inline_rows.saturating_mul(bindings.len().max(1));
            }
            _ => {}
        }
    }

    /// Refuses more patterns than the planner may order, or inline rows joining past the
    /// inline row bound.
    fn admit(&self, limits: &GraphLimits) -> Result<(), RiftError> {
        if self.patterns > limits.patterns_max() {
            return errors::search::query_structure_limit()
                .bound("patterns")
                .count(self.patterns)
                .limit(limits.patterns_max())
                .fail();
        }
        if self.inline_rows > INLINE_ROWS_MAX {
            return errors::search::query_answer_limit()
                .bound("joined VALUES rows")
                .limit(INLINE_ROWS_MAX)
                .fail();
        }
        Ok(())
    }
}

/// Refuses one pattern the graph does not serve, then pushes what it holds.
fn admit_pattern<'a>(
    pattern: &'a mut QueryExpression,
    admission: &mut Admission,
    pending: &mut Pending<'a>,
) -> Result<(), RiftError> {
    if pending.in_retrieval {
        admission.read_service_predicates(pattern);
    }
    match pattern {
        QueryExpression::Bgp { patterns } if patterns.iter().any(legacy_reification) => {
            return refused("RDF 1.0 statement reification");
        }
        QueryExpression::Service { name, .. } if pending.in_retrieval => {
            return refused(&format!("SERVICE {}", written(name)));
        }
        QueryExpression::Service { .. } => {
            let selected = retrieval::rewrite(pattern, admission.retrieval.len())?;
            admission.retrieval.push(selected);
            pending.in_retrieval = true;
        }
        QueryExpression::Graph { .. } if pending.in_retrieval => {
            return refused("GRAPH inside a retrieval service");
        }
        QueryExpression::Graph { name, .. } if !pending.in_retrieval => {
            admission.base.any = true;
            // Any symbol can keep the graph from being empty.
            admission.symbol_names = None;
            admission.symbol_addresses = None;
            if matches!(name, NamedNodePattern::NamedNode(name) if name.as_str() == super::LOCAL_GRAPH)
            {
                admission.named_local = true;
            } else {
                admission.symbol_only = false;
                admission.history.supported = false;
                admission.refuse_inventory(format!("GRAPH {}", written(name)));
                admission.read_predicates(None);
            }
        }
        QueryExpression::Path { path, .. } if !pending.in_retrieval => {
            admission.base.any = true;
            admission.base.package_namespaces |= reads_namespace_path(path);
            admission.symbol_only = false;
            admission.history.supported = false;
            admission.include(|required, _| required.include_path(path));
            admission.candidate_patterns = None;
            admission.read_predicates(path_predicates(path));
            admission.selection = None;
        }
        QueryExpression::Bgp { patterns } if !pending.in_retrieval && !patterns.is_empty() => {
            admission.base.any = true;
            admission.base.package_namespaces |= patterns.iter().any(reads_namespace_pattern);
            if let Some(read) = &mut admission.candidate_patterns {
                read.extend_from_slice(patterns);
            }
            admission.reify_predicates(patterns);
            let symbols = SymbolTerms::within(patterns, &pending.symbols);
            admission.history.include_patterns(patterns, &symbols);
            admission.symbol_addresses =
                admission.symbol_addresses.take().and_then(|mut addresses| {
                    addresses.extend(symbols.addresses()?);
                    Some(addresses)
                });
            admission.symbol_names = admission.symbol_names.take().and_then(|mut names| {
                names.extend(symbols.names()?);
                Some(names)
            });
            admission.read_predicates(pattern_predicates(patterns));
            admission.include(|required, reifier| {
                required.include_patterns(patterns, &pending.symbols, &mut reifier.required)
            });
            admission.selection = admission.selection.take().and_then(|mut selection| {
                let pattern = super::inventory::constant_names(patterns)?;
                selection.names.extend(pattern.names);
                selection.calls_only &= pattern.calls_only;
                Some(selection)
            });
            admission.symbol_only &= super::requirements::symbol_patterns(patterns, &symbols)
                .is_some_and(|selection| {
                    if let super::SymbolSelection::Identified(id) = selection {
                        rift_protocol::identity::SymbolAddress::parse(id).is_ok()
                    } else {
                        true
                    }
                });
            if is_disconnected(patterns) {
                return refused(CARTESIAN_PRODUCT);
            }
        }
        QueryExpression::Bgp { patterns } if is_disconnected(patterns) => {
            return refused(CARTESIAN_PRODUCT);
        }
        QueryExpression::Join { left, right } | QueryExpression::LeftJoin { left, right, .. }
            if is_product(left, right) =>
        {
            return refused(CARTESIAN_PRODUCT);
        }
        QueryExpression::Group { aggregates, .. } => {
            for (_, aggregate) in aggregates {
                bound_group_concat(aggregate, &mut admission.separators);
            }
        }
        _ => {}
    }
    push_pattern_children(pattern, pending);
    Ok(())
}

fn include_predicates(held: &mut Option<BTreeSet<NamedNode>>, read: Option<BTreeSet<NamedNode>>) {
    *held = held.take().zip(read).map(|(mut held, read)| {
        held.extend(read);
        held
    });
}

fn pattern_predicates(patterns: &[TriplePattern]) -> Option<BTreeSet<NamedNode>> {
    patterns
        .iter()
        .map(|pattern| match &pattern.predicate {
            NamedNodePattern::NamedNode(predicate) => Some(predicate.clone()),
            NamedNodePattern::Variable(_) => None,
        })
        .collect()
}

/// The predicates `path` follows, or `None` when it also reaches resources of other facts: a
/// path of no step holds at every resource, and a negated set names what it does not follow.
fn path_predicates(path: &PropertyPathExpression) -> Option<BTreeSet<NamedNode>> {
    let mut predicates = BTreeSet::new();
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        match path {
            PropertyPathExpression::Link(predicate) => {
                predicates.insert(predicate.clone());
            }
            PropertyPathExpression::Inv(path) | PropertyPathExpression::OneOrMorePath(path) => {
                pending.push(path);
            }
            PropertyPathExpression::Seq(left, right) | PropertyPathExpression::Alt(left, right) => {
                pending.extend([left.as_ref(), right.as_ref()]);
            }
            PropertyPathExpression::ZeroOrMorePath(_)
            | PropertyPathExpression::ZeroOrOnePath(_)
            | PropertyPathExpression::Nps(_) => return None,
        }
    }
    Some(predicates)
}

fn reads_namespace_pattern(pattern: &TriplePattern) -> bool {
    let namespace = |value: &TermPattern| match value {
        TermPattern::NamedNode(iri) => iri.as_str().starts_with(NAMESPACE_URI_PREFIX),
        TermPattern::Literal(_) | TermPattern::Triple(_) => false,
        TermPattern::Variable(_) => true,
    };
    let class = match &pattern.object {
        TermPattern::NamedNode(iri) => {
            iri.as_str().strip_prefix(super::VOCABULARY_NAMESPACE) == Some("Namespace")
        }
        TermPattern::Literal(_) | TermPattern::Triple(_) => false,
        TermPattern::Variable(_) => true,
    };
    namespace(&pattern.subject)
        && match &pattern.predicate {
            NamedNodePattern::NamedNode(predicate) if predicate.as_ref() == rdf::TYPE => class,
            NamedNodePattern::NamedNode(predicate) => {
                package_namespace_predicate(predicate) && namespace(&pattern.object)
            }
            NamedNodePattern::Variable(_) => class || namespace(&pattern.object),
        }
}

fn package_namespace_predicate(predicate: &NamedNode) -> bool {
    predicate.as_str().strip_prefix(super::VOCABULARY_NAMESPACE) == Some("packageNamespace")
}

fn reads_namespace_path(path: &PropertyPathExpression) -> bool {
    use PropertyPathExpression::{
        Alt, Inv, Link, Nps, OneOrMorePath, Seq, ZeroOrMorePath, ZeroOrOnePath,
    };

    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        match path {
            Link(predicate) => {
                if predicate.as_ref() == rdf::TYPE || package_namespace_predicate(predicate) {
                    return true;
                }
            }
            Inv(path) | OneOrMorePath(path) | ZeroOrMorePath(path) | ZeroOrOnePath(path) => {
                pending.push(path);
            }
            Alt(left, right) | Seq(left, right) => pending.extend([left.as_ref(), right.as_ref()]),
            Nps(predicates) => {
                if !predicates
                    .iter()
                    .any(|predicate| predicate.as_ref() == rdf::TYPE)
                    || !predicates.iter().any(package_namespace_predicate)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn legacy_reification(pattern: &TriplePattern) -> bool {
    let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
        return false;
    };
    [rdf::SUBJECT, rdf::PREDICATE, rdf::OBJECT].contains(predicate)
        || (*predicate == rdf::TYPE
            && matches!(&pattern.object, TermPattern::NamedNode(class) if *class == rdf::STATEMENT))
}

/// Renames a `GROUP_CONCAT` to the bounded aggregate taking its separator.
fn bound_group_concat(aggregate: &mut AggregateExpression, separators: &mut Vec<String>) {
    if let AggregateExpression::FunctionCall {
        name, scalarvals, ..
    } = aggregate
        && *name == sparql::AGG_GROUP_CONCAT
    {
        let separator = scalarvals
            .iter()
            .find(|(key, _)| key.as_str() == "separator")
            .map_or(" ", |(_, value)| value.as_str());
        *name = NamedNode::new_unchecked(format!("{GROUP_CONCAT_PREFIX}{}", separators.len()));
        separators.push(separator.to_owned());
    }
}

/// Whether two joined patterns form a cartesian product: both bind variables, they share
/// none, and neither yields at most one row.
fn is_product(left: &QueryExpression, right: &QueryExpression) -> bool {
    let (left_variables, right_variables) = (in_scope(left), in_scope(right));
    let unconstrained = !left_variables.is_empty()
        && !right_variables.is_empty()
        && left_variables.is_disjoint(&right_variables);
    unconstrained && !at_most_one_row(left) && !at_most_one_row(right)
}

fn in_scope(pattern: &QueryExpression) -> HashSet<&str> {
    let mut variables = HashSet::new();
    pattern.on_in_scope_variable(|variable| {
        variables.insert(variable.as_str());
    });
    variables
}

/// Whether `pattern` yields at most one solution whatever the data holds.
fn at_most_one_row(mut pattern: &QueryExpression) -> bool {
    loop {
        pattern = match pattern {
            QueryExpression::Bgp { patterns } => return patterns.is_empty(),
            QueryExpression::Values { bindings, .. } => return bindings.len() <= 1,
            QueryExpression::Group { variables, .. } => return variables.is_empty(),
            QueryExpression::Slice {
                limit: Some(limit), ..
            } if *limit <= 1 => return true,
            QueryExpression::Extend { inner, .. }
            | QueryExpression::Filter { inner, .. }
            | QueryExpression::OrderBy { inner, .. }
            | QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner }
            | QueryExpression::Slice { inner, .. } => inner,
            _ => return false,
        };
    }
}

/// Whether the triple patterns of one basic graph pattern fall into two or more groups that
/// share no variable; the parser already turned blank nodes into variables. The scan
/// compares every pair once per reached pattern.
fn is_disconnected(patterns: &[TriplePattern]) -> bool {
    let terms: Vec<Vec<&str>> = patterns.iter().map(pattern_terms).collect();
    let bound: Vec<usize> = (0..terms.len())
        .filter(|index| !terms[*index].is_empty())
        .collect();
    let Some(&first) = bound.first() else {
        return false;
    };
    let mut reached = vec![false; terms.len()];
    reached[first] = true;
    let mut frontier = vec![first];
    while let Some(index) = frontier.pop() {
        reach_neighbors(&terms, &bound, index, &mut reached, &mut frontier);
    }
    bound.iter().any(|index| !reached[*index])
}

/// Marks every bound pattern sharing a term with pattern `index` reached.
fn reach_neighbors(
    terms: &[Vec<&str>],
    bound: &[usize],
    index: usize,
    reached: &mut [bool],
    frontier: &mut Vec<usize>,
) {
    let neighbors = bound.iter().filter(|other| {
        !reached[**other]
            && terms[**other]
                .iter()
                .any(|term| terms[index].contains(term))
    });
    let neighbors: Vec<usize> = neighbors.copied().collect();
    for other in neighbors {
        reached[other] = true;
        frontier.push(other);
    }
}

/// The variables one triple pattern binds.
fn pattern_terms(pattern: &TriplePattern) -> Vec<&str> {
    let mut variables = Vec::new();
    let mut pending = vec![pattern];
    while let Some(pattern) = pending.pop() {
        if let NamedNodePattern::Variable(variable) = &pattern.predicate {
            variables.push(variable.as_str());
        }
        for term in [&pattern.subject, &pattern.object] {
            match term {
                TermPattern::Variable(variable) => variables.push(variable.as_str()),
                TermPattern::Triple(triple) => pending.push(triple),
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => {}
            }
        }
    }
    variables
}

/// Pushes the patterns and expressions one pattern holds.
///
/// A pattern joined with another only counts where both agree on a variable, so what one side
/// binds to a symbol is a symbol on the other. The right side of `OPTIONAL` and `MINUS`, and an
/// expression, count for the solutions of the pattern beside them: they know what that pattern
/// shows and, of the variables it always binds, what the query around it shows. A slice counts
/// what its own pattern yields.
fn push_pattern_children<'a>(pattern: &'a mut QueryExpression, pending: &mut Pending<'a>) {
    match pattern {
        QueryExpression::Bgp { .. }
        | QueryExpression::Path { .. }
        | QueryExpression::Values { .. }
        | QueryExpression::Service { .. } => {}
        QueryExpression::Join { left, right } => {
            let with = |bound: SymbolVariables| Rc::new(bound.join(&pending.symbols));
            let (on_right, on_left) = (with(bound_symbols(left)), with(bound_symbols(right)));
            // The stack visits the last child first. Number services in query order.
            pending.push_where(Visit::Pattern(right), on_right);
            pending.push_where(Visit::Pattern(left), on_left);
        }
        QueryExpression::Union { left, right } => {
            pending.extend([Visit::Pattern(right), Visit::Pattern(left)]);
        }
        QueryExpression::Minus { left, right } => {
            let bound = Rc::new(bound_within(left, &pending.symbols));
            pending.push_where(Visit::Pattern(right), bound);
            pending.push(Visit::Pattern(left));
        }
        QueryExpression::LeftJoin {
            left,
            right,
            expression,
        } => {
            let bound = Rc::new(bound_within(left, &pending.symbols));
            if let Some(expression) = expression {
                pending.push_where(Visit::Expression(expression), Rc::clone(&bound));
            }
            pending.push_where(Visit::Pattern(right), bound);
            pending.push(Visit::Pattern(left));
        }
        QueryExpression::Filter { expr, inner } => {
            let bound = Rc::new(bound_within(inner, &pending.symbols));
            let kept = SymbolVariables::of_condition(expr).join(&pending.symbols);
            pending.push_where(Visit::Expression(expr), bound);
            pending.push_where(Visit::Pattern(inner), Rc::new(kept));
        }
        QueryExpression::Extend {
            inner,
            expression,
            variable,
        } => {
            // What holds of the new value does not hold of the one it replaces.
            let before = pending.symbols.without(variable);
            let bound = Rc::new(bound_within(inner, &before));
            pending.push_where(Visit::Expression(expression), bound);
            pending.push_where(Visit::Pattern(inner), Rc::new(before));
        }
        QueryExpression::OrderBy { inner, expression } => {
            let bound = Rc::new(bound_within(inner, &pending.symbols));
            pending.push(Visit::Pattern(inner));
            for OrderExpression::Asc(expression) | OrderExpression::Desc(expression) in expression {
                pending.push_where(Visit::Expression(expression), Rc::clone(&bound));
            }
        }
        QueryExpression::Group {
            inner,
            variables,
            aggregates,
        } => {
            let keys = pending.symbols.among(variables);
            let bound = Rc::new(bound_within(inner, &keys));
            pending.push_where(Visit::Pattern(inner), Rc::new(keys));
            for (_, aggregate) in aggregates {
                if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                    pending.push_where(Visit::Expression(expr), Rc::clone(&bound));
                }
            }
        }
        QueryExpression::Project { inner, variables } => {
            let projected = pending.symbols.among(variables);
            pending.push_where(Visit::Pattern(inner), Rc::new(projected));
        }
        QueryExpression::Slice { inner, .. } => {
            pending.push_where(Visit::Pattern(inner), Rc::default());
        }
        QueryExpression::Graph { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Reduced { inner } => pending.push(Visit::Pattern(inner)),
    }
}

/// Pushes the subexpressions and `EXISTS` patterns one expression holds.
fn push_expression_children<'a>(expression: &'a mut Expression, pending: &mut Pending<'a>) {
    match expression {
        Expression::NamedNode(_)
        | Expression::Literal(_)
        | Expression::Variable(_)
        | Expression::Bound(_) => {}
        Expression::Or(left, right) | Expression::And(left, right) => {
            pending.extend([Visit::Expression(left), Visit::Expression(right)]);
        }
        Expression::In(needle, haystack) => {
            pending.push(Visit::Expression(needle));
            pending.extend(haystack.iter_mut().map(Visit::Expression));
        }
        Expression::Exists(pattern) => {
            let known = Rc::new(in_exists(pattern, &pending.symbols));
            pending.push_where(Visit::Pattern(pattern), known);
        }
        Expression::If(condition, then, otherwise) => pending.extend([
            Visit::Expression(condition),
            Visit::Expression(then),
            Visit::Expression(otherwise),
        ]),
        Expression::Coalesce(arguments) | Expression::FunctionCall(_, arguments) => {
            pending.extend(arguments.iter_mut().map(Visit::Expression));
        }
    }
}
