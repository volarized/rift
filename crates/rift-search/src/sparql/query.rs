//! Parsing and admission of one SPARQL query.

use rift_error::{RiftError, errors};
use rift_protocol::read::SearchScope;
use spargebra::{Query, SparqlParser};

use super::admission::{Admission, admit};
use super::limits::GraphLimits;
use super::query_thread;
use super::retrieval::RetrievalSelection;
use super::vocabulary::VOCABULARY_NAMESPACE;

/// Prefixes every query may use without declaring them.
const PREDECLARED_PREFIXES: [(&str, &str); 5] = [
    ("", VOCABULARY_NAMESPACE),
    ("r", VOCABULARY_NAMESPACE),
    ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
    ("rdfs", "http://www.w3.org/2000/01/rdf-schema#"),
    ("xsd", "http://www.w3.org/2001/XMLSchema#"),
];

/// One admitted SPARQL 1.2 query over the fixed graph.
///
/// The parser predeclares `:` and `r:` for the vocabulary, and `rdf:`, `rdfs:` and `xsd:`
/// for standard namespaces. A query may redeclare these prefixes.
#[derive(Clone, Debug)]
pub struct GraphQuery {
    query: Query,
    admission: Admission,
}

impl GraphQuery {
    /// Renders the admitted algebra with normalized SPARQL syntax.
    #[must_use]
    pub fn normalized_text(&self) -> String {
        self.query.to_string()
    }

    /// Parses `text` and refuses what the graph does not serve.
    ///
    /// Parsing runs on the query thread, after a count of opening brackets, triple terms and
    /// operator characters bounds how deep the parser can recurse.
    ///
    /// # Errors
    ///
    /// - `query_too_large` when `text` passes the query byte bound, checked before parsing.
    /// - `query_structure_limit` when the text holds more opening brackets or operator
    ///   characters than allowed, codepoint escapes counted as the character they name, or the
    ///   parsed query joins more patterns or nests deeper than allowed.
    /// - `query_syntax_invalid` when `text` is neither a query nor an update.
    /// - `query_feature_refused` naming an update, an unselected `FROM` or `FROM NAMED` graph,
    ///   external or variable `SERVICE`, `SERVICE SILENT`, and a join sharing no variable.
    /// - `query_answer_limit` when the product of every `VALUES` table's rows passes the
    ///   solution bound.
    /// - `query_evaluation_failed` when the query thread cannot start.
    pub fn parse(text: &str, limits: &GraphLimits) -> Result<Self, RiftError> {
        if text.len() > limits.query_bytes_max() {
            return errors::search::query_too_large()
                .limit(limits.query_bytes_max())
                .observed(text.len())
                .fail();
        }
        Structure::of(text.as_bytes()).admit(limits)?;
        query_thread::run(None, || Self::parsed(text, limits))?
    }

    /// The parsed query, for evaluation.
    pub(super) const fn query(&self) -> &Query {
        &self.query
    }

    pub(super) const fn admission(&self) -> &Admission {
        &self.admission
    }

    /// Metadata this query requests on reified ambiguous edges.
    #[must_use]
    pub const fn edge_reification(&self) -> super::EdgeReification {
        self.admission.reification
    }

    /// The separator of each bounded `GROUP_CONCAT`, by its index.
    pub(super) fn separators(&self) -> &[String] {
        &self.admission.separators
    }

    /// The local retrieval calls statically selected by this query.
    #[must_use]
    pub fn retrieval_requests(&self) -> &[RetrievalSelection] {
        &self.admission.retrieval
    }

    /// Selects `scope` for every `SERVICE :search` that selects no `:scope` itself.
    ///
    /// A service that selects its own `:scope` keeps it, and `SERVICE :flows` reads `local`.
    /// A later call replaces the scope an earlier one selected.
    #[must_use]
    pub fn with_default_scope(mut self, scope: &SearchScope) -> Self {
        // Admission bounds the selections walked here by the pattern bound.
        for selection in &mut self.admission.retrieval {
            selection.select_default_scope(scope);
        }
        self
    }

    /// Whether each row this SELECT returns from partially covered facts still holds.
    ///
    /// Joins, property paths, projections, ordering, distinct, slicing, and filters or
    /// bindings over one row's values only keep or combine rows the covered facts support, so
    /// every returned row stands. Anything else - an `OPTIONAL`, a negation, an `EXISTS`, an aggregate - can
    /// answer differently once the missing facts join, so such a query needs complete coverage.
    #[must_use]
    pub fn admits_partial_rows(&self) -> bool {
        use spargebra::algebra::QueryExpression;

        let Query::Select(query) = self.query() else {
            return false;
        };
        let row_expressions_only = self.admission().embedded_patterns == 0;
        let mut pending = vec![&query.expression];
        // Admission bounds the number and depth of patterns inspected here.
        while let Some(expression) = pending.pop() {
            match expression {
                QueryExpression::Bgp { .. } | QueryExpression::Path { .. } => {}
                QueryExpression::Filter { inner, .. } | QueryExpression::Extend { inner, .. }
                    if row_expressions_only =>
                {
                    pending.push(inner);
                }
                QueryExpression::Join { left, right } => {
                    pending.extend([left.as_ref(), right.as_ref()]);
                }
                QueryExpression::Project { inner, .. }
                | QueryExpression::Graph { inner, .. }
                | QueryExpression::OrderBy { inner, .. }
                | QueryExpression::Distinct { inner, .. }
                | QueryExpression::Reduced { inner, .. }
                | QueryExpression::Slice { inner, .. } => pending.push(inner),
                _ => return false,
            }
        }
        true
    }

    /// Whether evaluation requires code facts outside its retrieval services.
    #[must_use]
    pub const fn reads_base(&self) -> bool {
        self.admission.base.any
    }

    /// Whether the algebra may inspect package namespace facts from workspace manifests.
    #[must_use]
    pub const fn reads_package_namespaces(&self) -> bool {
        self.admission.base.package_namespaces
    }

    /// Whether the admitted base-graph patterns read only workspace package namespaces.
    #[must_use]
    pub fn reads_only_package_namespaces(&self) -> bool {
        self.reads_package_namespaces()
            && self.admission.semantics == Some(super::SemanticInventory::default())
    }

    /// Whether the algebra can be answered by the complete local symbol inventory.
    pub(super) const fn symbol_only(&self) -> bool {
        self.admission.symbol_only
    }

    /// Whether the algebra selects the accepted local named graph.
    #[must_use]
    pub const fn names_local_graph(&self) -> bool {
        self.admission.named_local
    }

    fn parsed(text: &str, limits: &GraphLimits) -> Result<Self, RiftError> {
        let parser = predeclared_parser();
        match parser.parse_query(text) {
            Ok(mut query) => {
                let admission = admit(&mut query, limits)?;
                Ok(Self { query, admission })
            }
            Err(_)
                if parser
                    .parse_update(text)
                    .is_ok_and(|update| !update.operations.is_empty()) =>
            {
                refused("an update")
            }
            Err(error) => errors::search::query_syntax_invalid()
                .detail(error.to_string())
                .fail(),
        }
    }
}

/// Refuses `feature`, which the read-only graph does not serve.
pub(super) fn refused<T>(feature: &str) -> Result<T, RiftError> {
    errors::search::query_feature_refused()
        .feature(feature)
        .fail()
}

/// The parser every query goes through, with the predeclared prefixes.
fn predeclared_parser() -> SparqlParser {
    PREDECLARED_PREFIXES
        .iter()
        .fold(SparqlParser::new(), |parser, (name, iri)| {
            match parser.with_prefix(name, iri) {
                Ok(declared) => declared,
                Err(error) => {
                    unreachable!("predeclared prefix {name}: {iri} must be an IRI: {error}")
                }
            }
        })
}

/// Bytes that open a bracket, each a level the parser may recurse into.
const BRACKETS: &[u8] = b"({[";
/// Bytes that can chain operators, each a level the parser may recurse into.
const OPERATORS: &[u8] = b"+-*/&|^!";

/// The ASCII character a codepoint escape names and the bytes it uses after the backslash.
fn escaped(rest: &[u8]) -> Option<(u8, usize)> {
    let digits = match rest {
        [b'u', digits @ ..] => digits.get(..4)?,
        [b'U', digits @ ..] => digits.get(..8)?,
        _ => return None,
    };
    let digits = std::str::from_utf8(digits).ok()?;
    let codepoint = u32::from_str_radix(digits, 16).ok()?;
    let character = u8::try_from(codepoint).ok().filter(u8::is_ascii)?;
    Some((character, digits.len() + 1))
}

/// What the scan counted: opening brackets and operator characters, wherever they stand.
///
/// The scan reads every byte, string literals, IRIs, escapes and comments included, so it never
/// depends on where a lexer would draw a token boundary: the counts can only overestimate the
/// recursion the parser performs. One pass, no allocation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Structure {
    brackets: usize,
    operators: usize,
}

impl Structure {
    /// Counts each byte, and each `\uXXXX` or `\UXXXXXXXX` codepoint escape by the character
    /// it names, so a bracket written as an escape counts as one.
    fn of(mut text: &[u8]) -> Self {
        let mut structure = Self::default();
        let mut after_lt = false;
        while let [byte, rest @ ..] = text {
            let (character, consumed) = match byte {
                b'\\' => escaped(rest).map_or((None, 0), |(ch, length)| (Some(ch), length)),
                _ => (Some(*byte), 0),
            };
            match character {
                Some(character) if BRACKETS.contains(&character) => structure.brackets += 1,
                Some(b'<') if after_lt => structure.brackets += 1,
                Some(character) if OPERATORS.contains(&character) => structure.operators += 1,
                Some(_) | None => {}
            }
            after_lt = character == Some(b'<');
            text = &rest[consumed..];
        }
        structure
    }

    /// Refuses a count past its bound, before the parser recurses into it.
    fn admit(self, limits: &GraphLimits) -> Result<(), RiftError> {
        let counts = [
            ("opening brackets", self.brackets, limits.brackets_max()),
            (
                "operator characters",
                self.operators,
                limits.operators_max(),
            ),
        ];
        match counts.into_iter().find(|(_, count, limit)| count > limit) {
            Some((bound, count, limit)) => errors::search::query_structure_limit()
                .bound(bound)
                .count(count)
                .limit(limit)
                .fail(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GraphQuery;
    use crate::sparql::limits::GraphLimits;
    use rift_error::{ErrorSlug, errors};

    fn refusal(text: &str) -> ErrorSlug {
        GraphQuery::parse(text, &GraphLimits::default())
            .expect_err("the query is refused")
            .slug()
    }

    #[test]
    fn test_triple_openings_spend_bracket_budget_before_parsing() {
        let limits = GraphLimits::builder()
            .brackets_max(2)
            .build()
            .expect("valid bound");
        for text in [
            "ASK { ?node rdf:reifies <<( <urn:s> <urn:p> <urn:o> )>> }",
            r"ASK { ?node rdf:reifies \u003C\u003C( <urn:s> <urn:p> <urn:o> )>> }",
        ] {
            let error = GraphQuery::parse(text, &limits).expect_err("three openings exceed two");
            assert_eq!(error.slug(), errors::search::query_structure_limit::SLUG);
        }
    }

    #[test]
    fn test_graph_query_parse_accepts_query_forms_with_predeclared_prefixes() {
        let accepted = [
            "CONSTRUCT { ?s rdfs:label ?label } WHERE { ?s r:kind ?label }",
            "DESCRIBE <urn:x>",
            "SELECT ?hit { SERVICE :search { ?hit :query 'parse config' } }",
            "SELECT ?symbol WHERE { ?symbol a :Symbol ; :calls+ ?callee }",
            "ASK { ?syntax_element rdf:type :SyntaxElement ; :start ?start FILTER(?start > \"0\"^^xsd:integer) }",
            "PREFIX : <urn:rift:vocabulary:> SELECT (COUNT(*) AS ?count) { ?s :uses ?r }",
            "SELECT * { ?s ?p ?o FILTER NOT EXISTS { ?s :removedIn ?r } } ORDER BY ?s LIMIT 5",
            "SELECT * { BIND(1 AS ?x) ?s ?p ?o }",
            "SELECT * { VALUES ?k { \"function\" } ?s :kind ?k . ?s :calls ?t . ?t :kind ?k2 }",
            "SELECT * { { SELECT (COUNT(*) AS ?n) { ?a ?b ?c } } ?s ?p ?o }",
            "SELECT * { { SELECT ?a { ?a ?b ?c } LIMIT 1 } ?s ?p ?o }",
        ];
        for text in accepted {
            assert!(
                GraphQuery::parse(text, &GraphLimits::default()).is_ok(),
                "query must be admitted: {text}"
            );
        }
    }

    #[test]
    fn projected_ask_can_be_decided_by_one_witness() {
        let limits = GraphLimits::default();
        let cases = [
            ("ASK { <urn:caller> :calls <urn:callee> }", true),
            (
                "ASK { <urn:caller> :calls ?callee . ?callee :name 'leaf' }",
                true,
            ),
            ("ASK { <urn:caller> :calls+ ?callee }", true),
            (
                "ASK { <urn:caller> :calls ?callee FILTER(?callee IN (<urn:leaf>, <urn:other>)) }",
                true,
            ),
            (
                "ASK { <urn:caller> :name 'caller' FILTER NOT EXISTS { <urn:caller> :calls ?callee } }",
                false,
            ),
            (
                "ASK { { SELECT ?callee { <urn:caller> :calls ?callee } LIMIT 1 OFFSET 1 } }",
                false,
            ),
            (
                "SELECT ?callee { <urn:caller> :calls ?callee } ORDER BY ?callee LIMIT 1",
                false,
            ),
        ];
        for (text, expected) in cases {
            let query = GraphQuery::parse(text, &limits).expect("valid query");
            assert_eq!(query.admits_partial_witness(), expected, "{text}");
        }
    }

    #[test]
    fn a_select_that_only_joins_projects_orders_or_slices_admits_partial_rows() {
        let limits = GraphLimits::default();
        let cases = [
            ("SELECT ?s WHERE { ?s a :Symbol }", true),
            ("SELECT ?s ?t WHERE { ?s :calls ?t }", true),
            ("SELECT ?s ?t WHERE { ?s :reads|:writes ?t }", true),
            ("SELECT ?s ?t WHERE { ?s :calls+ ?t }", true),
            (
                "SELECT DISTINCT ?name WHERE { ?s :calls ?t . ?t :name ?name } ORDER BY ?name LIMIT 2",
                true,
            ),
            (
                "SELECT ?s WHERE { ?s a :Symbol; :name ?name FILTER(STRSTARTS(?name, 'a')) }",
                true,
            ),
            ("SELECT (COUNT(?t) AS ?n) WHERE { ?s :calls ?t }", false),
            (
                "SELECT ?s WHERE { ?s a :Symbol FILTER EXISTS { ?s :calls ?t } }",
                false,
            ),
            (
                "SELECT ?s WHERE { ?s a :Symbol FILTER NOT EXISTS { ?caller :calls ?s } }",
                false,
            ),
            (
                "SELECT ?s ?t WHERE { ?s a :Symbol OPTIONAL { ?s :calls ?t } }",
                false,
            ),
            ("ASK { ?s :calls ?t }", false),
        ];
        for (text, expected) in cases {
            let query = GraphQuery::parse(text, &limits).expect("valid query");
            assert_eq!(query.admits_partial_rows(), expected, "{text}");
        }
    }

    #[test]
    fn test_graph_query_parse_refuses_unserved_features() {
        let syntax = refusal("SELECT WHERE {");
        assert_eq!(syntax, errors::search::query_syntax_invalid::SLUG);
        let refused = [
            "INSERT DATA { :a :b :c }",
            "CONSTRUCT { ?s ?p ?o } FROM <urn:g> WHERE { ?s ?p ?o }",
            "DESCRIBE ?s WHERE { SERVICE <urn:external> { ?s ?p ?o } }",
            "SELECT * FROM <urn:g> { ?s ?p ?o }",
            "SELECT * FROM NAMED <urn:g> { ?s ?p ?o }",
            "SELECT * { SERVICE <https://example.org/sparql> { ?s ?p ?o } }",
            "SELECT * { ?s ?p ?o OPTIONAL { SERVICE SILENT ?endpoint { ?s ?q ?r } } }",
            "SELECT * { ?s ?p ?o FILTER EXISTS { SERVICE :external { ?s ?q ?r } } }",
            "SELECT (SUM(IF(EXISTS { SERVICE <urn:a> {} }, 1, 0)) AS ?n) { ?s ?p ?o }",
            "SELECT * { ?s ?p ?o } ORDER BY DESC(COALESCE(EXISTS { SERVICE <urn:a> {} }))",
            "SELECT * { BIND(?x IN (1, EXISTS { SERVICE <urn:a> {} }) AS ?y) }",
            "SELECT * { ?a :calls ?b . ?c :calls ?d }",
            "SELECT * { { ?a :calls ?b } { ?c :kind ?k } }",
            "SELECT * { ?a :calls ?b OPTIONAL { ?c :kind ?k } }",
            "SELECT * { VALUES ?x { 1 2 } ?a :calls ?b }",
        ];
        for text in refused {
            let slug = refusal(text);
            assert_eq!(slug, errors::search::query_feature_refused::SLUG, "{text}");
        }
    }

    #[test]
    fn test_graph_query_parse_refuses_text_past_byte_bound() {
        let limits = GraphLimits::builder()
            .query_bytes_max(8)
            .build()
            .expect("bounds are nonzero");
        let error = GraphQuery::parse("ASK { ?s ?p ?o }", &limits).expect_err("too large");
        assert_eq!(error.slug(), errors::search::query_too_large::SLUG);
        assert!(
            GraphQuery::parse("ASK {}", &limits).is_ok(),
            "a query at the bound parses"
        );
    }
}
