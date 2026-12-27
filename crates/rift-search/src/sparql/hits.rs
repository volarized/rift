//! Whether a query only turns the hits of one search into rows.

use std::collections::HashSet;

use oxrdf::Variable;
use spargebra::Query;
use spargebra::algebra::QueryExpression;
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::VOCABULARY_NAMESPACE;
use super::query::GraphQuery;

/// The fields that hold one value for each hit, symbol, commit and list item.
const SINGLE_VALUED: [&str; 21] = [
    "commit",
    "container",
    "end",
    "fqdn",
    "hit",
    "index",
    "kind",
    "language",
    "line",
    "message",
    "name",
    "path",
    "registry",
    "revision",
    "score",
    "source",
    "start",
    "symbol",
    "target",
    "timestamp",
    "value",
];

impl GraphQuery {
    /// Whether the query only turns the hits of its one search into rows, so evaluating it
    /// takes time in proportion to the facts of the hits, as long as no two hits describe the
    /// same symbol.
    ///
    /// That holds for a `SELECT` of one `SERVICE :search` whose patterns start at the hit and
    /// go from a fact to the facts it names, reading one field of several values at most. Two
    /// patterns that lead to the same variable, a second service, a path, `UNION`, `MINUS`,
    /// `VALUES`, `EXISTS` and any pattern outside the service can combine hits with each other
    /// or with the graph.
    #[must_use]
    pub fn lists_hits(&self) -> bool {
        let (Query::Select(select), [search]) = (self.query(), self.retrieval_requests()) else {
            return false;
        };
        if search.flow_limit.is_some()
            || self.reads_base()
            || self.admission().embedded_patterns > 0
        {
            return false;
        }
        let mut optional = Vec::new();
        let mut expression = &select.expression;
        let required = loop {
            expression = match expression {
                QueryExpression::Bgp { patterns } => break patterns,
                QueryExpression::LeftJoin { left, right, .. } => {
                    let QueryExpression::Bgp { patterns } = right.as_ref() else {
                        return false;
                    };
                    optional.push(patterns);
                    left
                }
                // An `OPTIONAL` around a subselect does not see what the subselect leaves out.
                // One that starts at such a variable starts anew for every row.
                QueryExpression::Project { .. } if !optional.is_empty() => return false,
                // Admission turned the service into the graph of its hits.
                QueryExpression::Graph { inner, .. }
                | QueryExpression::Filter { inner, .. }
                | QueryExpression::Extend { inner, .. }
                | QueryExpression::OrderBy { inner, .. }
                | QueryExpression::Project { inner, .. }
                | QueryExpression::Distinct { inner }
                | QueryExpression::Reduced { inner }
                | QueryExpression::Slice { inner, .. }
                | QueryExpression::Group { inner, .. } => inner,
                _ => return false,
            };
        };
        let mut fields = Fields::default();
        let Some(hit) = fields.read(required).filter(|starts| starts.len() == 1) else {
            return false;
        };
        fields.named.extend(hit);
        // A variable of an `OPTIONAL` can be unbound, and a pattern that starts at an unbound
        // one reads every fact for each such row.
        let bound = fields.named.clone();
        optional.into_iter().all(|patterns| {
            fields
                .read(patterns)
                .is_some_and(|starts| !starts.is_empty() && starts.is_subset(&bound))
        })
    }
}

/// What the patterns read so far bind.
#[derive(Default)]
struct Fields<'query> {
    named: HashSet<&'query Variable>,
    /// Whether a field that can hold several values was read: a second one multiplies the rows.
    several_values: bool,
}

impl<'query> Fields<'query> {
    /// The variables `patterns` start at, or `None` when they bind a variable twice, read a
    /// second field of several values, leave a field open, or name a term that is neither a
    /// variable nor a constant.
    fn read(&mut self, patterns: &'query [TriplePattern]) -> Option<HashSet<&'query Variable>> {
        let mut starts = HashSet::new();
        let mut objects = HashSet::new();
        for pattern in patterns {
            let (TermPattern::Variable(subject), NamedNodePattern::NamedNode(field)) =
                (&pattern.subject, &pattern.predicate)
            else {
                return None;
            };
            starts.insert(subject);
            match &pattern.object {
                TermPattern::Variable(object) => {
                    let single = field
                        .as_str()
                        .strip_prefix(VOCABULARY_NAMESPACE)
                        .is_some_and(|name| SINGLE_VALUED.contains(&name));
                    let second = !single && std::mem::replace(&mut self.several_values, true);
                    if second || !self.named.insert(object) {
                        return None;
                    }
                    objects.insert(object);
                }
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => {}
                TermPattern::Triple(_) => return None,
            }
        }
        starts.retain(|start| !objects.contains(start));
        Some(starts)
    }
}

#[cfg(test)]
mod tests {
    use rift_error::RiftError;

    use crate::sparql::{GraphLimits, GraphQuery};

    fn lists_hits(text: &str) -> Result<bool, RiftError> {
        Ok(GraphQuery::parse(text, &GraphLimits::default())?.lists_hits())
    }

    #[test]
    fn a_search_read_from_its_hits_lists_them() -> Result<(), RiftError> {
        for text in [
            "SELECT ?hit { SERVICE :search { ?hit :pattern 'a'; :target 'file'; :scope 'local' } } \
             LIMIT 200",
            "SELECT ?path ?name { SERVICE :search { ?hit :query 'a'; :path ?path; :symbol ?symbol . \
             ?symbol :name ?name } } ORDER BY ?path",
            "SELECT ?path ?name { SERVICE :search { ?hit :query 'a'; :path ?path; :symbol ?symbol \
             OPTIONAL { ?symbol :name ?name } OPTIONAL { ?hit :score ?score } \
             FILTER(?score > 1) } }",
            "SELECT ?name ?field { SERVICE :search { ?hit :query 'a'; :symbol ?symbol; \
             :matched_by/:value ?field . ?symbol :name ?name } }",
            "SELECT (COUNT(?hit) AS ?count) { SERVICE :search { ?hit :query 'a' } }",
        ] {
            assert!(lists_hits(text)?, "{text}");
        }
        Ok(())
    }

    /// Each of these can combine every hit with every other one, or reads the graph.
    #[test]
    fn a_query_that_combines_hits_or_reads_the_graph_does_not_only_list_them()
    -> Result<(), RiftError> {
        for text in [
            "SELECT ?target { SERVICE :search { ?hit :query 'a'; :symbol ?symbol } \
             ?symbol :calls ?target }",
            "SELECT ?other { SERVICE :search { ?hit :query 'a'; :kind ?kind . ?other :kind ?kind } }",
            "SELECT ?path { SERVICE :search { ?one :query 'a'; :path ?path } \
             SERVICE :search { ?two :query 'b'; :path ?path } }",
            "SELECT ?name { SERVICE :search { ?hit :query 'a' OPTIONAL { ?hit :symbol ?symbol } \
             OPTIONAL { ?symbol :name ?name } } }",
            "SELECT ?hit ?symbol { SERVICE :search { \
             { SELECT ?hit ('function' AS ?kind) { ?hit :query 'a'; :symbol ?symbol } } \
             OPTIONAL { ?symbol :kind ?kind } } }",
            "SELECT ?value { SERVICE :search { ?hit :query 'a'; ?field ?value } }",
            "SELECT ?one ?two { SERVICE :search { ?hit :query 'a'; :symbol ?symbol . \
             ?symbol :signatures ?one; :documentation ?two } }",
            "SELECT ?hit { SERVICE :search { ?hit :query 'a' } \
             FILTER EXISTS { ?symbol :calls ?target } }",
            "SELECT ?flow { SERVICE :flows { ?flow :query 'a' } }",
            "SELECT ?symbol ?target { ?symbol :calls ?target }",
        ] {
            assert!(!lists_hits(text)?, "{text}");
        }
        Ok(())
    }
}
