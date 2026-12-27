//! Standard SPARQL requests and typed projected answers for live MCP suites.

#![allow(dead_code, reason = "shared query helpers serve several public suites")]

use std::error::Error;
use std::fmt::Write as _;

use oxrdf::{Literal, NamedNode, NamedNodeRef};
use rift_protocol::query::{QueryLanguage, QueryParams, RetrievalInclude};
use rift_protocol::read::SearchParams;
use serde_json::Value;

type TestResult<T> = Result<T, Box<dyn Error>>;

const RDF_JSON: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON";
const HIT_FIELDS: &[&str] = &["path", "unit", "start", "end", "line"];

/// Exact published declaration facts, independent of retrieval ranking readiness.
pub(crate) fn declaration(name: &str, path: &str) -> QueryParams {
    let name = Literal::from(name);
    let unit =
        rift_protocol::identity::SourceAddress::local_file(path).expect("query fixture file");
    QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        include: rift_protocol::query::QueryInclude::default(),
        query: format!(
            "SELECT ?symbol ?name ?kind ?language ?unit ?source ?start ?end {{ ?symbol a :Symbol; :name {name}; :name ?name; :kind ?kind; :language ?language . ?syntax_element :of ?symbol; :index 0; :source ?source; :range [ :unit <{unit}>; :unit ?unit; :start ?start; :end ?end ] }}"
        ),
        language: QueryLanguage::Sparql,
        ..Default::default()
    }
}

/// Projects existing producer results through the public SPARQL surface.
pub(crate) fn retrieval(parameters: &SearchParams) -> TestResult<QueryParams> {
    projected_retrieval(parameters, "", "")
}

/// Adds explicit projected fields and graph patterns to an existing retrieval request.
pub(crate) fn projected_retrieval(
    parameters: &SearchParams,
    projection: &str,
    pattern: &str,
) -> TestResult<QueryParams> {
    if parameters.traversal.is_some() {
        return Err("edge tests must express the requested path in SPARQL".into());
    }
    let mut fields = serde_json::to_value(parameters)?;
    if let Some(include) = fields.get_mut("include") {
        *include = serde_json::to_value(RetrievalInclude::from(parameters.include))?;
    }
    let fields = fields
        .as_object()
        .ok_or("retrieval parameters must serialize as an object")?;
    let mut group = String::new();
    for (key, value) in fields {
        if value.is_null()
            || matches!(key.as_str(), "page" | "max_results")
            || omitted_default(key, value)
        {
            continue;
        }
        if key == "revision" {
            let revision: rift_protocol::revision::Revision =
                serde_json::from_value(value.clone())?;
            let context = revision_context(&revision)?;
            write!(group, "?hit :context {} . ", Literal::from(context.value()))?;
            continue;
        }
        let predicate = NamedNode::new(format!(
            "{}{key}",
            rift_search::sparql::VOCABULARY_NAMESPACE
        ))?;
        let object = input(value)?;
        write!(group, "?hit {predicate} {object} . ")?;
    }
    group.push_str("?hit :index ?index . OPTIONAL { ?hit :symbol ?symbol . OPTIONAL { ?symbol :name ?name } OPTIONAL { ?symbol :kind ?kind } OPTIONAL { ?symbol :language ?language } } ");
    let mut projected = String::from("?hit ?symbol ?name ?kind ?language ?index");
    for field in HIT_FIELDS {
        write!(group, "OPTIONAL {{ ?hit :{field} ?{field} }} ")?;
        write!(projected, " ?{field}")?;
    }
    let include = parameters.include;
    for (field, selected) in [("source", include.source), ("score", include.score)] {
        if !selected {
            continue;
        }
        write!(group, "OPTIONAL {{ ?hit :{field} ?{field} }} ")?;
        write!(projected, " ?{field}")?;
    }
    group.push_str(pattern);
    projected.push(' ');
    projected.push_str(projection);
    let query = format!("SELECT {projected} {{ SERVICE :search {{ {group} }} }} ORDER BY ?index");
    Ok(QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        include: rift_protocol::query::QueryInclude::default(),
        query,
        language: QueryLanguage::Sparql,
        page: parameters.page,
        max_results: parameters
            .max_results
            .unwrap_or(rift_protocol::read::MAX_RESULTS_DEFAULT),
        revision: None,
    })
}

fn revision_context(
    revision: &rift_protocol::revision::Revision,
) -> TestResult<rift_protocol::context::ReadContext> {
    use rift_protocol::identity::SymbolNamespace;
    use rift_protocol::revision::RevisionPoint;
    let value = match revision.point() {
        RevisionPoint::Commit(id) | RevisionPoint::Reference(id) => format!("revision={id}"),
        RevisionPoint::Staged => "staged=true".to_owned(),
        RevisionPoint::Release(SymbolNamespace::Package { manager, name, .. }, version) => {
            format!("package=pkg:{manager}/{name}@{version}")
        }
        RevisionPoint::Tree(_) => {
            return Err("a query context reads live files or one commit".into());
        }
        RevisionPoint::Release(_, _) => return Err("runtime context requires a package URL".into()),
    };
    Ok(rift_protocol::context::ReadContext::parse(&value)?)
}

/// Writes an internal query selection as the public tool's context argument.
pub(crate) fn tool_params(
    parameters: &QueryParams,
) -> TestResult<rift_protocol::query::QueryToolParams> {
    let revision = parameters
        .revision
        .as_ref()
        .map(revision_context)
        .transpose()?;
    let profile = match &parameters.context {
        rift_protocol::identity::SymbolNamespace::ProfileLocal { name } => Some(name.as_str()),
        _ => None,
    };
    // A selection of nothing passes no context, which reads the worktree the connection
    // serves; a written context names the main worktree unless it names another.
    let context = (revision.is_some() || profile.is_some())
        .then(|| revision.unwrap_or_default().with_profile(profile));
    Ok(rift_protocol::query::QueryToolParams {
        context,
        query: parameters.query.clone(),
        include: parameters.include.clone(),
        page: parameters.page,
        max_results: parameters.max_results,
    })
}

/// Selects another page of the same query and context.
pub(crate) fn result_page(parameters: &QueryParams, page: u64) -> QueryParams {
    let mut parameters = parameters.clone();
    parameters.page = page;
    parameters
}

/// Projects endpoints of a path from one canonical symbol.
pub(crate) fn path(seed: &str, expression: &str) -> TestResult<QueryParams> {
    let seed = NamedNodeRef::new(seed)?;
    Ok(QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        include: rift_protocol::query::QueryInclude::default(),
        query: format!(
            "SELECT DISTINCT ?symbol {{ {seed} {expression} ?symbol }} ORDER BY ?symbol"
        ),
        language: QueryLanguage::Sparql,
        ..Default::default()
    })
}

/// The projected rows of an actual `SELECT` answer.
pub(crate) fn rows(answer: &Value) -> TestResult<&[Value]> {
    if answer["answer"]["result"] != "bindings" {
        return Err(format!("expected SELECT bindings: {answer}").into());
    }
    answer["answer"]["bindings"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "SELECT bindings must be an array".into())
}

/// A projected canonical identity, with its RDF term kind checked.
pub(crate) fn iri<'a>(row: &'a Value, field: &str) -> TestResult<&'a str> {
    if row[field]["type"] != "iri" {
        return Err(format!("{field} must be an IRI: {row}").into());
    }
    row[field]["value"]
        .as_str()
        .ok_or_else(|| format!("{field} must carry its IRI value").into())
}

/// A projected literal, preserving its datatype in the original answer.
pub(crate) fn literal<'a>(row: &'a Value, field: &str) -> TestResult<&'a str> {
    if !matches!(
        row[field]["type"].as_str(),
        Some("literal" | "language_literal")
    ) {
        return Err(format!("{field} must be a literal: {row}").into());
    }
    row[field]["value"]
        .as_str()
        .ok_or_else(|| format!("{field} must carry its literal value").into())
}

fn input(value: &Value) -> TestResult<Literal> {
    match value {
        Value::String(value) => Ok(Literal::from(value.as_str())),
        Value::Number(value) => Ok(Literal::from(
            value
                .as_u64()
                .ok_or("retrieval quantity must be an unsigned integer")?,
        )),
        Value::Bool(value) => Ok(Literal::from(*value)),
        _ => Ok(Literal::new_typed_literal(
            serde_json::to_string(value)?,
            NamedNode::new(RDF_JSON)?,
        )),
    }
}

fn omitted_default(key: &str, value: &Value) -> bool {
    matches!((key, value), ("target", Value::String(value)) if value == "all")
        || matches!((key, value), ("order", Value::String(value)) if value == "relevance")
        || matches!((key, value), ("scope", Value::String(value)) if value == "local")
        || (key == "page" && value.as_u64() == Some(1))
}
