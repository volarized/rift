//! Selects existing retrieval producers from explicit local SERVICE patterns.

use std::collections::BTreeSet;

use oxrdf::{
    NamedNode,
    vocab::{rdf, xsd},
};
use rift_error::{RiftError, errors};
use rift_protocol::context::ReadContext;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::query::RetrievalInclude;
use rift_protocol::read::{
    PAGE_LIMIT_MAX, PathPattern, PathSelector, SearchInclude, SearchParams, SearchParamsTarget,
    SearchScope,
};
use serde_json::{Map, Value};
use spargebra::algebra::QueryExpression;
use spargebra::term::{NamedNodePattern, TermPattern};

use super::VOCABULARY_NAMESPACE;

const SEARCH_SERVICE: &str = "urn:rift:vocabulary:search";
const FLOWS_SERVICE: &str = "urn:rift:vocabulary:flows";
pub(super) const FLOW_CLASS: &str = "Flow";
const SEARCH_GRAPH_PREFIX: &str = "urn:rift:retrieval:";
const FLOW_LIMIT_DEFAULT: u64 = 5;
const FLOW_LIMIT_MAX: u64 = 32;
pub(super) const RDF_JSON: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON";
/// The input a service selects its scope with.
const SCOPE_FIELD: &str = "scope";
const INPUT_FIELDS: &[&str] = &[
    "view",
    "query",
    "pattern",
    SCOPE_FIELD,
    "target",
    "order",
    "packages",
    "registry",
    "paths",
    "include",
    "max_results",
    "page",
    "context",
    "change",
];

/// One statically selected invocation of an existing retrieval producer.
#[derive(Clone, Debug)]
pub struct RetrievalSelection {
    pub(super) graph: NamedNode,
    /// Predicates read inside this service. A variable or an unrestricted path needs every fact.
    pub(super) predicates: Option<BTreeSet<NamedNode>>,
    /// Every subject is a hit or the symbol reached directly from one.
    pub(super) direct: bool,
    /// Producer parameters selected by the service's constant input triples.
    pub request: SearchParams,
    /// What this service reads; absent, the search argument supplies it.
    pub context: Option<ReadContext>,
    /// Whether the context this service reads needs a worktree and names none.
    pub context_lacks_worktree: bool,
    /// Maximum complete flow records, when the service selects call paths.
    pub flow_limit: Option<usize>,
    /// Displayed flow page; seed retrieval always starts at its first page.
    pub flow_page: u64,
    /// First symbol of a directed flow.
    pub flow_from: Option<SymbolAddress>,
    /// Last symbol of a directed flow.
    pub flow_to: Option<SymbolAddress>,
    scope_choice: ScopeChoice,
    /// Every possible hit requires a project file, even when the scope includes packages.
    project_files_only: bool,
}

impl RetrievalSelection {
    /// Apply the path proof after resolving the workspace scope and choosing
    /// projects. Package hits have a unit and cannot satisfy a project path.
    pub fn restrict_files(&self, request: &mut SearchParams) {
        if !self.project_files_only || request.scope.is_project() {
            return;
        }
        if request.scope == SearchScope::Global {
            // A package-only search has no project files to contribute.
            request.paths = Some(PathSelector {
                include: vec![PathPattern("!**".to_owned())],
                exclude: Vec::new(),
                force_include: Vec::new(),
            });
        }
        request.scope = SearchScope::Local;
        request.packages.clear();
        request.registry = None;
    }

    /// Whether both selections name the same service graph in one parsed query.
    #[must_use]
    pub fn same_service(&self, other: &Self) -> bool {
        self.graph == other.graph
    }

    /// Whether the service selects its scope itself, rather than the workspace for it.
    #[must_use]
    pub fn names_scope(&self) -> bool {
        self.scope_choice == ScopeChoice::Service
    }

    /// Selects `scope` when the service left the choice to the workspace.
    pub(super) fn select_default_scope(&mut self, scope: &SearchScope) {
        match self.scope_choice {
            ScopeChoice::Workspace => self.request.scope.clone_from(scope),
            ScopeChoice::Service => {}
        }
    }
}

/// Who chooses the scope one service reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScopeChoice {
    /// The service itself: a `SERVICE :search` that selects `:scope`, or `SERVICE :flows`,
    /// which reads `local` alone.
    Service,
    /// The workspace: a `SERVICE :search` that selects no `:scope`.
    Workspace,
}

pub(super) fn rewrite(
    expression: &mut QueryExpression,
    index: usize,
) -> Result<RetrievalSelection, RiftError> {
    let QueryExpression::Service {
        name,
        inner,
        silent,
    } = expression
    else {
        return Err(invalid("expected a retrieval service"));
    };
    let service = match name {
        NamedNodePattern::NamedNode(name) if !*silent => name.as_str(),
        _ => "",
    };
    if ![SEARCH_SERVICE, FLOWS_SERVICE].contains(&service) {
        return super::query::refused(&format!("SERVICE {}", super::inventory::written(name)));
    }
    let flows = service == FLOWS_SERVICE;
    let mut anchors = [None, None];
    let (mut request, scope_choice, written) = request(inner, flows, &mut anchors)?;
    let [flow_from, flow_to] = anchors;
    let (context, context_lacks_worktree) = match written {
        Some((context, lacks_worktree)) => (Some(context), lacks_worktree),
        None => (None, false),
    };
    let flow_page = request.page;
    let flow_limit = flows
        .then(|| prepare_flow_request(&mut request, flow_from.is_some() || flow_to.is_some()))
        .transpose()?;
    let graph = NamedNode::new_unchecked(format!("{SEARCH_GRAPH_PREFIX}{index}"));
    let direct = !flows && direct_subjects(inner);
    let inner = std::mem::replace(
        inner,
        Box::new(QueryExpression::Bgp {
            patterns: Vec::new(),
        }),
    );
    *expression = QueryExpression::Graph {
        name: NamedNodePattern::NamedNode(graph.clone()),
        inner,
    };
    Ok(RetrievalSelection {
        graph,
        predicates: Some(BTreeSet::new()),
        direct,
        request,
        context,
        context_lacks_worktree,
        flow_limit,
        flow_page,
        flow_from,
        flow_to,
        scope_choice,
        project_files_only: false,
    })
}

/// A required hit type anchors its subject. OPTIONAL can read that hit or
/// its symbol, but a binding introduced by one OPTIONAL need not exist in
/// the next. Keep nested facts whenever a subject can range over them.
fn direct_subjects(inner: &QueryExpression) -> bool {
    let mut pending = vec![(inner, BTreeSet::new(), BTreeSet::new())];
    while let Some((mut pattern, mut hits, mut symbols)) = pending.pop() {
        let mut optional = Vec::new();
        while let QueryExpression::LeftJoin {
            left,
            right,
            expression: None,
        } = pattern
        {
            optional.push(right.as_ref());
            pattern = left;
        }
        let QueryExpression::Bgp { patterns } = pattern else {
            return false;
        };
        let mut subjects = BTreeSet::new();
        let mut bound = BTreeSet::new();
        for triple in patterns {
            let NamedNodePattern::NamedNode(predicate) = &triple.predicate else {
                return false;
            };
            let TermPattern::Variable(subject) = &triple.subject else {
                return false;
            };
            subjects.insert(subject);
            bound.insert(subject);
            if let TermPattern::Variable(object) = &triple.object {
                bound.insert(object);
            }
            if *predicate == rdf::TYPE
                && matches!(&triple.object, TermPattern::NamedNode(class)
                    if class.as_str().strip_prefix(VOCABULARY_NAMESPACE) == Some("SearchHit"))
            {
                hits.insert(subject);
            }
        }
        for triple in patterns {
            if let (
                TermPattern::Variable(subject),
                NamedNodePattern::NamedNode(predicate),
                TermPattern::Variable(symbol),
            ) = (&triple.subject, &triple.predicate, &triple.object)
                && hits.contains(subject)
                && predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE) == Some("symbol")
            {
                symbols.insert(symbol);
            }
        }
        if !subjects
            .difference(&hits)
            .all(|subject| symbols.contains(subject))
        {
            return false;
        }
        // A nested OPTIONAL joins its own left side before it meets
        // the outer one. Pass only subjects that left side binds.
        hits.retain(|subject| bound.contains(subject));
        symbols.retain(|subject| bound.contains(subject));
        for right in optional {
            pending.push((right, hits.clone(), symbols.clone()));
        }
    }
    true
}

fn prepare_flow_request(request: &mut SearchParams, anchored: bool) -> Result<usize, RiftError> {
    if anchored && request.query.is_some() {
        return Err(flow_field_error(
            "query",
            "choose a text query or symbol endpoints",
        ));
    }
    if !anchored
        && request
            .query
            .as_ref()
            .is_none_or(|query| query.trim().is_empty())
    {
        return Err(invalid("flow search requires a nonempty constant query"));
    }
    let limit = request.max_results.unwrap_or(FLOW_LIMIT_DEFAULT);
    if !(1..=FLOW_LIMIT_MAX).contains(&limit) || request.page == 0 {
        return Err(invalid(
            "flow limit must be between 1 and 32 and page must be positive",
        ));
    }
    request.scope = SearchScope::Local;
    request.target = SearchParamsTarget::Symbol;
    request.max_results = None;
    request.page = 1;
    request.include = SearchInclude {
        score: true,
        ..SearchInclude::default()
    };
    usize::try_from(limit).map_err(|error| invalid(&error.to_string()))
}

/// The context a service names, and whether it needs a worktree and names none.
type ServiceContext = (ReadContext, bool);

/// Narrow only a single search graph of ordinary hit triples. Projection and the
/// outer page leave those triples intact. A hit can also name its symbol.
pub(super) fn select_files(
    mut root: &QueryExpression,
    selections: &mut [RetrievalSelection],
) -> Result<(), RiftError> {
    let [selection] = selections else {
        return Ok(());
    };
    if selection.request.pattern.is_none()
        || selection.request.view.is_some()
        || selection.flow_limit.is_some()
    {
        return Ok(());
    }
    while let QueryExpression::Project { inner, .. }
    | QueryExpression::Slice { inner, .. }
    | QueryExpression::Distinct { inner }
    | QueryExpression::Reduced { inner } = root
    {
        root = inner;
    }
    let QueryExpression::Graph { inner, .. } = root else {
        return Ok(());
    };
    let Some(files) = required_files(inner) else {
        return Ok(());
    };
    let selector = selection.request.paths.get_or_insert_with(|| PathSelector {
        include: Vec::new(),
        exclude: Vec::new(),
        force_include: Vec::new(),
    });
    // The server reports invalid selectors before it starts a search.
    if selector
        .include
        .iter()
        .chain(&selector.force_include)
        .any(|p| p.violation().is_some())
    {
        return Ok(());
    }
    selector.include = exact_files(&files, &selector.include, Some(&mut selector.exclude))?;
    if !selector.force_include.is_empty() {
        selector.force_include = exact_files(&files, &selector.force_include, None)?;
    }
    selection.project_files_only = true;
    Ok(())
}

/// Every subject needs a required literal path, except a symbol reached directly
/// from a hit. Optional triples can read a hit, but cannot constrain its file.
fn required_files(inner: &QueryExpression) -> Option<BTreeSet<String>> {
    let mut subjects = BTreeSet::new();
    let mut constrained = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut symbols = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut pending = vec![(inner, true)];
    while let Some((pattern, required)) = pending.pop() {
        match pattern {
            QueryExpression::Join { left, right } => {
                pending.extend([(left.as_ref(), required), (right.as_ref(), required)]);
            }
            QueryExpression::LeftJoin {
                left,
                right,
                expression: None,
            } => pending.extend([(left.as_ref(), required), (right.as_ref(), false)]),
            QueryExpression::Bgp { patterns } => {
                for triple in patterns {
                    let TermPattern::Variable(subject) = &triple.subject else {
                        return None;
                    };
                    let NamedNodePattern::NamedNode(predicate) = &triple.predicate else {
                        return None;
                    };
                    if *predicate == rdf::TYPE {
                        subjects.insert(subject);
                        continue;
                    }
                    match predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE)? {
                        "path" => {
                            if required
                                && let TermPattern::Literal(path) = &triple.object
                                && *path.datatype() == xsd::STRING
                            {
                                constrained.insert(subject);
                                files.insert(path.value().to_owned());
                            }
                        }
                        "symbol" => {
                            if required && let TermPattern::Variable(symbol) = &triple.object {
                                symbols.insert(symbol);
                            }
                        }
                        "name" => {
                            names.insert(subject);
                            continue;
                        }
                        "line" | "source" | "start" | "end" | "score" | "unit" | "target" => {}
                        _ => return None,
                    }
                    subjects.insert(subject);
                }
            }
            _ => return None,
        }
    }
    (!files.is_empty() && constrained == subjects && names.is_subset(&symbols)).then_some(files)
}

/// Intersects the literal files with an explicit selection. A basename glob also
/// matches nested files, so exclude those before adding the selected nested paths.
fn exact_files(
    files: &BTreeSet<String>,
    patterns: &[PathPattern],
    exclude: Option<&mut Vec<PathPattern>>,
) -> Result<Vec<PathPattern>, RiftError> {
    let root = std::path::Path::new("");
    let include: Vec<_> = patterns.iter().map(|pattern| pattern.0.clone()).collect();
    let matcher = rift_index::PathMatcher::build(root, &include, &[])?;
    let mut names = Vec::new();
    let mut nested = Vec::new();
    for file in files {
        if file.is_empty()
            || rift_core::ProjectPath::new(file).is_err()
            || !matcher.includes(std::path::Path::new(file))
        {
            continue;
        }
        let mut literal = globset::escape(file);
        // The glob reader also treats leading ! and # and trailing whitespace specially.
        if file.starts_with(['!', '#']) {
            literal.insert(0, '{');
            literal.insert(2, '}');
        }
        if file.ends_with(char::is_whitespace)
            && let Some(last) = literal.pop()
        {
            literal.extend(['[', last, ']']);
        }
        if file.contains('/') {
            nested.push(PathPattern(literal));
        } else {
            names.push(PathPattern(literal));
        }
    }
    if !names.is_empty() {
        if nested.is_empty()
            && let Some(exclude) = exclude
        {
            exclude.push(PathPattern("*/**".to_owned()));
        } else {
            names.push(PathPattern("!*/**".to_owned()));
        }
    } else if nested.is_empty() {
        // An empty include list would select every file.
        names.push(PathPattern("!**".to_owned()));
    }
    names.extend(nested);
    Ok(names)
}

fn flow_field_error(key: &str, detail: &str) -> RiftError {
    errors::server::read_invalid().field(format!("SERVICE :flows :{key}"))
        .violation(format!("{detail}. Accepted fields are :from, :to, :query, :max_results, :page, :context, :steps, :index, :value, :score, :provider, :evidence, :kind, :of, :usages, :range, :unit, :start and :end"))
        .error()
}

fn request(
    inner: &mut QueryExpression,
    flows: bool,
    anchors: &mut [Option<SymbolAddress>; 2],
) -> Result<(SearchParams, ScopeChoice, Option<ServiceContext>), RiftError> {
    let mut fields = Map::new();
    let mut inferred = SearchInclude::default();
    let mut pending = vec![(inner, true)];
    while let Some((pattern, required)) = pending.pop() {
        match pattern {
            QueryExpression::Bgp { patterns } => {
                for triple in patterns {
                    let key = match &triple.predicate {
                        NamedNodePattern::NamedNode(predicate) => {
                            predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE)
                        }
                        NamedNodePattern::Variable(_) => None,
                    };
                    let Some(key) = key else {
                        continue;
                    };
                    if flows && matches!(key, "from" | "to") {
                        flow_anchor(&triple.object, key, required, anchors)?;
                        triple.predicate = NamedNodePattern::NamedNode(rdf::TYPE);
                        triple.object = TermPattern::NamedNode(NamedNode::new_unchecked(format!(
                            "{VOCABULARY_NAMESPACE}{FLOW_CLASS}"
                        )));
                        continue;
                    }
                    if flows {
                        check_flow_field(key)?;
                    }
                    inferred.source |= key == "source";
                    inferred.score |= key == "score";
                    if key == "context" && matches!(&triple.object, TermPattern::Variable(_)) {
                        return Err(invalid("context must be a string literal"));
                    }
                    if flows
                        && INPUT_FIELDS.contains(&key)
                        && matches!(&triple.object, TermPattern::Variable(_))
                    {
                        return Err(invalid("flow search inputs must be constant"));
                    }
                    if !INPUT_FIELDS.contains(&key)
                        || matches!(&triple.object, TermPattern::Variable(_))
                    {
                        continue;
                    }
                    if flows && !matches!(key, "query" | "max_results" | "page" | "context") {
                        return Err(invalid(
                            "flow search accepts constant query, context, limit and page inputs",
                        ));
                    }
                    if flows
                        && matches!(key, "max_results" | "page")
                        && !matches!(&triple.object, TermPattern::Literal(value) if *value.datatype() == xsd::INTEGER)
                    {
                        return Err(invalid("flow limit and page must be integer literals"));
                    }
                    if !required {
                        return Err(invalid(
                            "retrieval inputs must be required constant triples",
                        ));
                    }
                    let value = input(key, &triple.object)?;
                    if fields
                        .insert(key.to_owned(), value.clone())
                        .is_some_and(|previous| previous != value)
                    {
                        return Err(invalid("retrieval input carries conflicting values"));
                    }
                    triple.predicate = NamedNodePattern::NamedNode(rdf::TYPE);
                    let class = if flows { FLOW_CLASS } else { "SearchHit" };
                    triple.object = TermPattern::NamedNode(NamedNode::new_unchecked(format!(
                        "{VOCABULARY_NAMESPACE}{class}"
                    )));
                }
            }
            QueryExpression::Join { left, right } => {
                pending.extend([(left.as_mut(), required), (right.as_mut(), required)]);
            }
            QueryExpression::LeftJoin { left, right, .. }
            | QueryExpression::Minus { left, right } => {
                pending.extend([(left.as_mut(), required), (right.as_mut(), false)]);
            }
            QueryExpression::Union { left, right } => {
                pending.extend([(left.as_mut(), false), (right.as_mut(), false)]);
            }
            QueryExpression::Filter { inner, .. }
            | QueryExpression::Extend { inner, .. }
            | QueryExpression::OrderBy { inner, .. }
            | QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner, .. }
            | QueryExpression::Reduced { inner, .. }
            | QueryExpression::Slice { inner, .. }
            | QueryExpression::Group { inner, .. } => pending.push((inner, required)),
            QueryExpression::Path { .. } | QueryExpression::Values { .. } => {}
            _ => {
                return Err(invalid(
                    "retrieval service cannot acquire another graph or service",
                ));
            }
        }
    }
    decode_request(fields, inferred, flows)
}

fn check_flow_field(key: &str) -> Result<(), RiftError> {
    if !matches!(
        key,
        "query"
            | "max_results"
            | "page"
            | "context"
            | "score"
            | "steps"
            | "index"
            | "value"
            | "provider"
            | "evidence"
            | "kind"
            | "of"
            | "usages"
            | "range"
            | "unit"
            | "start"
            | "end"
    ) {
        return Err(flow_field_error(key, "unknown field"));
    }
    Ok(())
}

fn flow_anchor(
    object: &TermPattern,
    key: &str,
    required: bool,
    anchors: &mut [Option<SymbolAddress>; 2],
) -> Result<(), RiftError> {
    let TermPattern::NamedNode(iri) = object else {
        return Err(flow_field_error(key, "expected a constant symbol IRI"));
    };
    if !required {
        return Err(flow_field_error(key, "expected a required input"));
    }
    let address = SymbolAddress::parse(iri.as_str())
        .map_err(|_| flow_field_error(key, "expected a symbol IRI"))?;
    let anchor = &mut anchors[usize::from(key == "to")];
    if anchor.as_ref().is_some_and(|previous| previous != &address) {
        return Err(flow_field_error(key, "conflicting endpoints"));
    }
    *anchor = Some(address);
    Ok(())
}

fn decode_request(
    mut fields: Map<String, Value>,
    inferred: SearchInclude,
    flows: bool,
) -> Result<(SearchParams, ScopeChoice, Option<ServiceContext>), RiftError> {
    let context = fields
        .remove("context")
        .map(|value| {
            let value = value
                .as_str()
                .ok_or_else(|| invalid("context must be a string literal"))?;
            Ok::<_, RiftError>((
                ReadContext::parse(value)?,
                ReadContext::search_lacks_worktree(value),
            ))
        })
        .transpose()?;
    let include = fields
        .remove("include")
        .map(serde_json::from_value::<RetrievalInclude>)
        .transpose()
        .map_err(|error| invalid(&rift_core::excerpt(&error.to_string())))?;
    let mut scope_choice = if flows || fields.contains_key(SCOPE_FIELD) {
        ScopeChoice::Service
    } else {
        ScopeChoice::Workspace
    };
    let mut request: SearchParams = serde_json::from_value(Value::Object(fields))
        .map_err(|error| invalid(&rift_core::excerpt(&error.to_string())))?;
    if !flows {
        accept_page_inputs(&request)?;
    }
    if request.registry.is_some() {
        if flows || (scope_choice == ScopeChoice::Service && request.scope.is_project()) {
            return Err(invalid("registry requires package search"));
        }
        request.scope = SearchScope::Global;
        scope_choice = ScopeChoice::Service;
    }
    request.include = include.map_or(inferred, SearchInclude::from);
    Ok((request, scope_choice, context))
}

/// Refuses the caller's `max_results` and `page` outside their schema ranges before the
/// retrieval reads every producer page.
fn accept_page_inputs(request: &SearchParams) -> Result<(), RiftError> {
    if let Some(limit) = request
        .max_results
        .filter(|limit| !(1..=PAGE_LIMIT_MAX).contains(limit))
    {
        return errors::server::read_invalid()
            .field("max_results")
            .violation(format!("expected 1..={PAGE_LIMIT_MAX}, received {limit}"))
            .fail();
    }
    if request.page == 0 {
        return errors::server::read_invalid()
            .field("page")
            .violation("expected a 1-based page, received 0")
            .fail();
    }
    Ok(())
}

/// Inputs that carry a structured value, written as an `rdf:JSON` literal, each with the
/// value its refusal shows.
const JSON_FIELDS: [(&str, &str); 3] = [
    ("include", r#"["source"]"#),
    (
        "packages",
        r#"[{"manager":"cargo","registry":"crates.io","name":"serde"}]"#,
    ),
    (
        "change",
        r#"{"from":{"revision":"main"},"to":{"revision":"HEAD"}}"#,
    ),
];

fn input(key: &str, object: &TermPattern) -> Result<Value, RiftError> {
    if key == "paths" {
        match object {
            TermPattern::Literal(value) if *value.datatype() == xsd::STRING => {
                return Ok(serde_json::json!({"include": [value.value()]}));
            }
            TermPattern::Literal(value) if value.datatype().as_str() == RDF_JSON => {}
            _ => {
                return Err(invalid(
                    "`:paths` takes a string glob or an `rdf:JSON` selector",
                ));
            }
        }
    }
    if matches!(key, "query" | "pattern" | "context")
        && !matches!(object, TermPattern::Literal(value) if *value.datatype() == xsd::STRING)
    {
        return Err(invalid(
            "retrieval query, pattern and context must be string literals",
        ));
    }
    if key == "registry"
        && !matches!(object, TermPattern::Literal(value)
            if *value.datatype() == xsd::STRING || value.datatype().as_str() == RDF_JSON)
    {
        return Err(invalid("registry must be a string or an rdf:JSON list"));
    }
    if let Some((_, example)) = JSON_FIELDS.iter().find(|(field, _)| *field == key)
        && !matches!(object, TermPattern::Literal(value) if value.datatype().as_str() == RDF_JSON)
    {
        return Err(invalid(&format!(
            "`:{key}` takes an `rdf:JSON` literal, such as `'{example}'^^rdf:JSON`"
        )));
    }
    match object {
        TermPattern::Literal(value) if value.datatype().as_str() == RDF_JSON => {
            serde_json::from_str(value.value()).map_err(|error| invalid(&error.to_string()))
        }
        TermPattern::Literal(value) if matches!(key, "max_results" | "page") => value
            .value()
            .parse::<u64>()
            .map(Value::from)
            .map_err(|error| invalid(&error.to_string())),
        TermPattern::Literal(value) => Ok(Value::String(value.value().to_owned())),
        TermPattern::NamedNode(name) => Ok(Value::String(
            name.as_str()
                .strip_prefix(VOCABULARY_NAMESPACE)
                .unwrap_or(name.as_str())
                .to_owned(),
        )),
        TermPattern::Variable(_) => Err(invalid("retrieval inputs must be constant")),
        TermPattern::Triple(_) => Err(invalid("retrieval inputs cannot be triple terms")),
    }
}

fn invalid(detail: &str) -> RiftError {
    errors::search::query_syntax_invalid()
        .detail(detail)
        .error()
}

#[cfg(test)]
mod tests {
    use crate::sparql::{GraphLimits, GraphQuery};
    use rift_error::errors;
    use rift_protocol::read::{SearchInclude, SearchParamsTarget, SearchScope};

    #[test]
    fn flow_service_selects_ranked_local_symbols_and_limits_whole_records()
    -> Result<(), rift_error::RiftError> {
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT ?flow { SERVICE :flows { ?flow :query 'middleware'; :max_results 2; :page 3 } }",
            &limits,
        )?;
        let [selection] = query.retrieval_requests() else {
            panic!("expected one flow producer");
        };
        assert_eq!(selection.flow_limit, Some(2));
        assert_eq!(selection.flow_page, 3);
        assert_eq!(selection.request.page, 1);
        assert_eq!(selection.request.max_results, None);
        assert_eq!(selection.request.scope, SearchScope::Local);
        assert_eq!(selection.request.target, SearchParamsTarget::Symbol);
        assert_eq!(selection.request.query.as_deref(), Some("middleware"));
        assert_eq!(
            selection.request.include,
            SearchInclude {
                score: true,
                ..SearchInclude::default()
            }
        );
        Ok(())
    }

    #[test]
    fn unknown_flow_fields_name_the_service_and_choices() {
        for field in ["scope", "towards"] {
            let text = format!("SELECT ?flow {{ SERVICE :flows {{ ?flow :{field} :all }} }}");
            let error = GraphQuery::parse(&text, &GraphLimits::default()).expect_err("field");
            assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
            let detail = error.to_string();
            for term in [field, "SERVICE :flows", ":from", ":to", ":query", ":steps"] {
                assert!(detail.contains(term), "{detail}");
            }
        }
    }

    #[test]
    fn flow_service_refuses_variable_conflicting_or_unsupported_inputs() {
        let limits = GraphLimits::default();
        for input in [
            "?flow :query ?query",
            "?flow :query 'a', 'b'",
            "?flow :query 'a'; :max_results 0",
            "?flow :query 'a'; :max_results 33",
            "?flow :query 'a'; :max_results '5'",
            "?flow :query 'a'; :max_results ?limit",
            "?flow :query 'a'; :page 0",
            "?flow :query 'a'; :page '2'",
            "?flow :query ''",
            "?flow :max_results 5",
            "?flow :query 'a' OPTIONAL { ?flow :max_results 3 }",
        ] {
            let query = format!("SELECT ?flow {{ SERVICE :flows {{ {input} }} }}");
            let error = GraphQuery::parse(&query, &limits).expect_err(input);
            assert_eq!(
                error.slug(),
                errors::search::query_syntax_invalid::SLUG,
                "{input}"
            );
        }
    }

    #[test]
    fn search_service_refuses_page_inputs_outside_their_ranges() {
        let limits = GraphLimits::default();
        for (input, field) in [
            (":max_results 0", "max_results"),
            (":max_results 10001", "max_results"),
            (":page 0", "page"),
        ] {
            let query = format!("SELECT ?hit {{ SERVICE :search {{ ?hit :query 'a'; {input} }} }}");
            let error = GraphQuery::parse(&query, &limits).expect_err(input);
            assert_eq!(error.slug(), errors::server::read_invalid::SLUG, "{input}");
            assert!(error.to_string().contains(field), "{input}: {error}");
        }
    }

    /// Each selection's constant `:query` paired with the scope it reads, sorted by that query.
    fn scopes_by_query(query: &GraphQuery) -> Vec<(String, SearchScope)> {
        let mut scopes: Vec<_> = query
            .retrieval_requests()
            .iter()
            .map(|selection| {
                let query = selection.request.query.clone().unwrap_or_default();
                (query, selection.request.scope.clone())
            })
            .collect();
        scopes.sort();
        scopes
    }

    fn parsed(text: &str) -> Result<GraphQuery, rift_error::RiftError> {
        GraphQuery::parse(text, &GraphLimits::default())
    }

    #[test]
    fn explicit_retrieval_sections_override_inferred_source_and_score()
    -> Result<(), rift_error::RiftError> {
        let projection = |include| {
            format!(
                "SELECT ?source ?score {{ SERVICE :search {{ ?hit :query 'beacon'; :source ?source; :score ?score {include} }} }}"
            )
        };
        for (include, expected) in [
            (
                "",
                SearchInclude {
                    source: true,
                    score: true,
                    providers: false,
                },
            ),
            ("; :include '[]'^^rdf:JSON", SearchInclude::default()),
            (
                r#"; :include '["providers","source"]'^^rdf:JSON"#,
                SearchInclude {
                    source: true,
                    score: false,
                    providers: true,
                },
            ),
        ] {
            let query = parsed(&projection(include))?;
            assert_eq!(query.retrieval_requests()[0].request.include, expected);
        }
        for include in [
            r#"; :include '{"source":true}'^^rdf:JSON"#,
            r#"; :include '["source","source"]'^^rdf:JSON"#,
            r#"; :include '["other"]'^^rdf:JSON"#,
        ] {
            let error = parsed(&projection(include)).expect_err(include);
            assert_eq!(error.slug(), errors::search::query_syntax_invalid::SLUG);
        }
        Ok(())
    }

    #[test]
    fn test_default_scope_reaches_a_search_service_naming_no_scope()
    -> Result<(), rift_error::RiftError> {
        let text = "SELECT ?hit { SERVICE :search { ?hit :query 'beacon' } }";
        for default_scope in [SearchScope::Local, SearchScope::Global, SearchScope::All] {
            let query = parsed(text)?.with_default_scope(&default_scope);
            assert_eq!(
                scopes_by_query(&query),
                [("beacon".to_owned(), default_scope)]
            );
        }
        Ok(())
    }

    #[test]
    fn test_default_scope_leaves_a_search_service_naming_its_scope()
    -> Result<(), rift_error::RiftError> {
        let named = [
            ("local", SearchScope::Local),
            ("all", SearchScope::All),
            ("global", SearchScope::Global),
            (
                "local@docs",
                SearchScope::NamedLocal {
                    name: "docs".to_owned(),
                },
            ),
        ];
        for (spelling, scope) in named {
            let text = format!(
                "SELECT ?hit {{ SERVICE :search {{ ?hit :query 'beacon'; :scope '{spelling}' }} }}"
            );
            for default_scope in [SearchScope::Global, SearchScope::All] {
                let query = parsed(&text)?.with_default_scope(&default_scope);
                assert_eq!(
                    scopes_by_query(&query),
                    [("beacon".to_owned(), scope.clone())],
                    "{spelling} under {default_scope:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_default_scope_reaches_only_the_services_naming_no_scope()
    -> Result<(), rift_error::RiftError> {
        let query = parsed(
            "SELECT ?symbol { \
             SERVICE :search { ?first :query 'named'; :scope 'local'; :symbol ?symbol } \
             SERVICE :search { ?second :query 'unnamed'; :symbol ?symbol } }",
        )?
        .with_default_scope(&SearchScope::All);
        assert_eq!(
            scopes_by_query(&query),
            [
                ("named".to_owned(), SearchScope::Local),
                ("unnamed".to_owned(), SearchScope::All),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_default_scope_leaves_a_flow_service_local() -> Result<(), rift_error::RiftError> {
        let text = "SELECT ?flow { SERVICE :flows { ?flow :query 'middleware'; :max_results 2 } }";
        for default_scope in [SearchScope::Global, SearchScope::All] {
            let query = parsed(text)?.with_default_scope(&default_scope);
            assert_eq!(
                scopes_by_query(&query),
                [("middleware".to_owned(), SearchScope::Local)],
                "{default_scope:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_default_scope_local_changes_no_selection() -> Result<(), rift_error::RiftError> {
        let text = "SELECT ?symbol { \
                    SERVICE :search { ?first :query 'named'; :scope 'all'; :symbol ?symbol } \
                    SERVICE :search { ?second :query 'unnamed'; :symbol ?symbol } }";
        let parsed_scopes = scopes_by_query(&parsed(text)?);
        let defaulted = parsed(text)?.with_default_scope(&SearchScope::Local);
        assert_eq!(scopes_by_query(&defaulted), parsed_scopes);
        assert_eq!(
            parsed_scopes,
            [
                ("named".to_owned(), SearchScope::All),
                ("unnamed".to_owned(), SearchScope::Local),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_default_scope_is_replaced_by_a_later_one() -> Result<(), rift_error::RiftError> {
        let query = parsed("SELECT ?hit { SERVICE :search { ?hit :query 'beacon' } }")?
            .with_default_scope(&SearchScope::Global)
            .with_default_scope(&SearchScope::All);
        assert_eq!(
            scopes_by_query(&query),
            [("beacon".to_owned(), SearchScope::All)]
        );
        Ok(())
    }

    #[test]
    fn registry_selects_package_search_and_preserves_the_output_binding()
    -> Result<(), rift_error::RiftError> {
        let query = parsed(
            "SELECT ?registry { SERVICE :search { ?hit :query 'parse'; :registry 'npmjs.org'; :symbol ?s . ?s :registry ?registry } }",
        )?;
        let [selection] = query.retrieval_requests() else {
            panic!("one search service");
        };
        let registry = rift_protocol::identity::Registry::parse("npmjs.org")?;
        assert_eq!(
            selection.request.registry,
            Some(rift_protocol::identity::RegistryFilter::One(registry))
        );
        assert_eq!(selection.request.scope, SearchScope::Global);
        let multi = parsed(
            r#"SELECT ?hit { SERVICE :search { ?hit :query 'parse'; :registry '["npmjs.org","registry.example/npm"]'^^rdf:JSON } }"#,
        )?;
        let filter = multi.retrieval_requests()[0]
            .request
            .registry
            .as_ref()
            .ok_or_else(|| super::invalid("missing registry filter"))?;
        assert!(filter.contains(&rift_protocol::identity::Registry::parse(
            "registry.example/npm"
        )?));
        assert!(!filter.contains(&rift_protocol::identity::Registry::parse("crates.io")?));
        assert!(
            parsed(
                "SELECT ?hit { SERVICE :search { ?hit :query 'parse'; :registry '[]'^^rdf:JSON } }",
            )
            .is_err()
        );
        assert!(parsed(
            "SELECT ?hit { SERVICE :search { ?hit :query 'parse'; :scope 'local'; :registry 'npmjs.org' } }",
        ).is_err());
        Ok(())
    }

    #[test]
    fn required_hit_paths_select_exact_files_together() -> Result<(), rift_error::RiftError> {
        let query = parsed(
            "SELECT * { SERVICE :search {
                ?first :line ?line; :pattern 'x'; :path 'main.rs' .
                ?second :line ?line; :path 'src/[test]*?.rs'; :target 'file' .
                ?third :line ?line; :path 'src/main.rs' .
                ?comment :line ?line; :path '#notes.txt' .
                ?special :line ?line; :path '!other.txt' .
                ?space :line ?line; :path 'trailing ' .
            } } LIMIT 1",
        )?;
        let selector = query.retrieval_requests()[0]
            .request
            .paths
            .as_ref()
            .expect("exact files");
        let strings = |patterns: &[rift_protocol::read::PathPattern]| {
            patterns
                .iter()
                .map(|pattern| pattern.0.clone())
                .collect::<Vec<_>>()
        };
        let root = std::path::Path::new("/work/example-project");
        let matcher = rift_index::PathMatcher::build(
            root,
            &strings(&selector.include),
            &strings(&selector.exclude),
        )?;
        for path in [
            "main.rs",
            "src/main.rs",
            "src/[test]*?.rs",
            "#notes.txt",
            "!other.txt",
            "trailing ",
        ] {
            assert!(matcher.includes(&root.join(path)), "{path}");
        }
        for path in [
            "other/main.rs",
            "src/test.rs",
            "src/lib.rs",
            "trailing",
            "other.txt",
        ] {
            assert!(!matcher.includes(&root.join(path)), "{path}");
        }
        Ok(())
    }

    #[test]
    fn required_hit_paths_intersect_explicit_globs_and_keep_symbol_fields()
    -> Result<(), rift_error::RiftError> {
        let query = parsed(
            r#"SELECT * { SERVICE :search {
                ?hit :line ?line; :pattern 'x'; :path 'src/main.rs'; :symbol ?symbol;
                    :paths '{"include":["src/**"],"exclude":["src/generated/**"],"force_include":["tests/**"]}'^^rdf:JSON .
                ?symbol :name ?name .
                ?other :line ?line; :path 'tests/main.rs' .
                OPTIONAL { ?hit :line ?line; :path 'src/lib.rs' }
            } }"#,
        )?;
        let selector = query.retrieval_requests()[0]
            .request
            .paths
            .as_ref()
            .expect("exact files");
        assert_eq!(
            serde_json::to_value(selector).expect("paths serialize"),
            serde_json::json!({
                "include": ["src/main.rs"], "exclude": ["src/generated/**"], "force_include": ["tests/main.rs"]
            })
        );
        Ok(())
    }

    #[test]
    fn one_hit_without_a_required_path_keeps_every_file() -> Result<(), rift_error::RiftError> {
        for other in [
            "?other :line ?line; :target 'file'",
            "?other :line ?line; :target 'file' . OPTIONAL { ?hit :line ?line; :symbol ?other }",
            "?other :line ?line; :path ?path",
            "OPTIONAL { ?other :line ?line; :path 'lib.rs' }",
            "?other :line ?line; :start ?start . MINUS { ?other :line ?line; :path 'lib.rs' }",
            "{ ?other :line ?line; :path 'a.rs' } UNION { ?other :line ?line; :path 'b.rs' }",
        ] {
            let query = parsed(&format!(
                "SELECT * {{ SERVICE :search {{ ?hit :line ?line; :pattern 'x'; :path 'main.rs' . {other} }} }}"
            ))?;
            assert!(
                query.retrieval_requests()[0].request.paths.is_none(),
                "{other}"
            );
        }
        let required = parsed(
            "SELECT * { SERVICE :search {
            ?hit :line ?line; :pattern 'x'; :path 'main.rs' .
            ?other :line ?line; :path 'lib.rs'
        } }",
        )?;
        let selector = required.retrieval_requests()[0]
            .request
            .paths
            .as_ref()
            .expect("two required files");
        assert_eq!(
            serde_json::to_value(&selector.include).expect("files"),
            serde_json::json!(["lib.rs", "main.rs"])
        );
        Ok(())
    }

    #[test]
    fn pattern_files_include_hits_in_filter_expressions() -> Result<(), rift_error::RiftError> {
        let query = parsed(
            "SELECT ?line { SERVICE :search {
            ?hit :pattern 'x'; :path 'a.txt'; :line ?line .
            FILTER NOT EXISTS { ?other :line ?line; :path 'b.txt' }
        } }",
        )?;
        assert!(query.retrieval_requests()[0].request.paths.is_none());
        Ok(())
    }

    #[test]
    fn pattern_files_include_hits_reached_by_a_property_path() -> Result<(), rift_error::RiftError>
    {
        let query = parsed(
            "SELECT ?p { SERVICE :search {
            ?hit :pattern 'x'; :path 'a.txt'; :line ?line .
            ?hit (:line/^:line)+ ?other . ?other :path ?p
        } }",
        )?;
        assert!(query.retrieval_requests()[0].request.paths.is_none());
        Ok(())
    }

    #[test]
    fn pattern_files_preserve_producer_indices() -> Result<(), rift_error::RiftError> {
        for (index, tail) in [
            ("; :index ?i", ""),
            (
                "; :index ?i",
                "SERVICE :search { ?other :pattern 'x'; :index ?i; :path ?p } FILTER(?p = 'b.txt')",
            ),
            ("", "SERVICE :search { ?other :pattern 'x'; :line ?line }"),
        ] {
            let query = parsed(&format!(
                "SELECT * {{
                SERVICE :search {{ ?hit :pattern 'x'; :path 'b.txt'; :line ?line{index} }}
                {tail}
            }}"
            ))?;
            assert!(
                query.retrieval_requests()[0].request.paths.is_none(),
                "{index} {tail}"
            );
        }
        Ok(())
    }

    #[test]
    fn paths_plain_glob_and_json_select_the_same_single_include()
    -> Result<(), rift_error::RiftError> {
        for paths in [
            r#""src/**""#,
            r#""src/**"^^xsd:string"#,
            r#"'{"include":["src/**"]}'^^rdf:JSON"#,
            r#"'{"include":["src/**"]}'^^<http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON>"#,
        ] {
            let query = parsed(&format!(
                "SELECT ?hit {{ SERVICE :search {{ ?hit :pattern 'beacon'; :paths {paths} }} }}"
            ))?;
            assert_eq!(
                serde_json::to_value(&query.retrieval_requests()[0].request.paths)
                    .expect("paths serialize"),
                serde_json::json!({"include": ["src/**"], "exclude": [], "force_include": []}),
                "{paths}"
            );
        }
        Ok(())
    }

    #[test]
    fn paths_json_keeps_include_and_exclude_lists() -> Result<(), rift_error::RiftError> {
        let query = parsed(
            r#"SELECT ?hit { SERVICE :search { ?hit :pattern 'beacon'; :paths '{"include":["src/**","tests/**"],"exclude":["src/generated/**"]}'^^rdf:JSON } }"#,
        )?;
        assert_eq!(
            serde_json::to_value(&query.retrieval_requests()[0].request.paths)
                .expect("paths serialize"),
            serde_json::json!({
                "include": ["src/**", "tests/**"],
                "exclude": ["src/generated/**"],
                "force_include": []
            })
        );
        Ok(())
    }

    #[test]
    fn paths_invalid_glob_string_is_refused_by_the_glob_compiler()
    -> Result<(), rift_error::RiftError> {
        for paths in [r#""[""#, r#"'{"include":["["]}'^^rdf:JSON"#] {
            let query = parsed(&format!(
                "SELECT ?hit {{ SERVICE :search {{ ?hit :pattern 'beacon'; :paths {paths} }} }}"
            ))?;
            let selector = query.retrieval_requests()[0]
                .request
                .paths
                .as_ref()
                .expect("paths selector");
            let include: Vec<_> = selector
                .include
                .iter()
                .map(|pattern| pattern.0.clone())
                .collect();
            let error =
                rift_index::PathMatcher::build(std::path::Path::new("/workspace"), &include, &[])
                    .expect_err("an invalid glob must refuse");
            assert_eq!(error.slug(), errors::analysis::source_pattern_invalid::SLUG);
            assert!(
                error
                    .context()
                    .any(|(key, value)| key == "pattern" && value == "[")
            );
        }
        Ok(())
    }

    #[test]
    fn paths_refuse_inputs_that_are_neither_strings_nor_json() {
        for paths in ["42", "true", "'src/**'@en", ":src"] {
            let error = parsed(&format!(
                "SELECT ?hit {{ SERVICE :search {{ ?hit :pattern 'beacon'; :paths {paths} }} }}"
            ))
            .expect_err("paths takes a string glob or JSON selector");
            assert_eq!(error.slug(), errors::search::query_syntax_invalid::SLUG);
        }
    }

    /// The query every `:packages` test sends, with `packages` as the service's object.
    fn package_query(packages: &str) -> String {
        format!(
            "SELECT ?symbol {{ SERVICE :search {{ ?hit :query 'Serialize'; :target 'symbol'; \
             :packages {packages}; :symbol ?symbol }} }}"
        )
    }

    #[test]
    fn test_packages_read_an_rdf_json_literal_under_either_datatype_spelling()
    -> Result<(), rift_error::RiftError> {
        let entry = r#"'[{"manager":"cargo","registry":"crates.io","name":"serde"}]'"#;
        for datatype in [
            "rdf:JSON",
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON>",
        ] {
            let query = parsed(&package_query(&format!("{entry}^^{datatype}")))?
                .with_default_scope(&SearchScope::Global);
            let [selection] = query.retrieval_requests() else {
                panic!("expected one search producer");
            };
            assert_eq!(selection.request.scope, SearchScope::Global, "{datatype}");
            let [package] = selection.request.packages.as_slice() else {
                panic!("expected one requested package");
            };
            assert_eq!(package.registry.as_deref(), Some("crates.io"), "{datatype}");
        }
        Ok(())
    }

    #[test]
    fn test_packages_refuse_a_plain_string_naming_the_literal_they_take() {
        let query =
            package_query(r#"'[{"manager":"cargo","registry":"crates.io","name":"serde"}]'"#);
        let error = parsed(&query).expect_err("a plain string carries no structured value");
        assert_eq!(error.slug(), errors::search::query_syntax_invalid::SLUG);
        assert!(
            error
                .to_string()
                .contains("`:packages` takes an `rdf:JSON` literal"),
            "{error}"
        );
    }

    #[test]
    fn packages_may_use_the_configured_registry() -> Result<(), rift_error::RiftError> {
        let query = package_query(r#"'[{"manager":"cargo","name":"serde"}]'^^rdf:JSON"#);
        let graph = parsed(&query)?;
        assert!(
            graph.retrieval_requests()[0].request.packages[0]
                .registry
                .is_none()
        );
        Ok(())
    }
}
