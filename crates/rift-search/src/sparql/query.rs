//! Parsing and admission of one SPARQL query.

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SearchScope;
use spargebra::algebra::QueryExpression;
use spargebra::{Query, SparqlParser};

use super::admission::{Admission, admit};
use super::identity::Place;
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

/// The parsed algebra the copies of one query share. Copying, rendering and dropping it
/// recurse once per level it nests, within the bounds the query thread's stack is sized for,
/// so each happens there. Only [`Drop`] takes it.
#[derive(Debug)]
struct Algebra(Option<Query>);

impl Drop for Algebra {
    fn drop(&mut self) {
        let algebra = self.0.take();
        // A thread that can't start leaves the drop to this one.
        let _ = query_thread::run(None, move || drop(algebra));
    }
}

/// One admitted SPARQL 1.2 query over the fixed graph.
///
/// The parser predeclares `:` and `r:` for the vocabulary, and `rdf:`, `rdfs:` and `xsd:`
/// for standard namespaces. A query may redeclare these prefixes.
#[derive(Clone, Debug)]
pub struct GraphQuery {
    algebra: Arc<Algebra>,
    admission: Admission,
}

impl GraphQuery {
    fn new(query: Query, admission: Admission) -> Self {
        Self {
            algebra: Arc::new(Algebra(Some(query))),
            admission,
        }
    }

    /// Renders the admitted algebra with normalized SPARQL syntax, on the query thread.
    ///
    /// # Errors
    /// Returns `query_evaluation_failed` when the query thread cannot start.
    pub fn normalized_text(&self) -> Result<String, RiftError> {
        query_thread::run(None, || self.query().to_string())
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

    /// Collects the distinct public symbol constants before candidate acquisition.
    ///
    /// # Errors
    /// Returns query admission or address validation failures.
    pub fn symbol_addresses(
        text: &str,
        limits: &GraphLimits,
    ) -> Result<Vec<SymbolAddress>, RiftError> {
        query_thread::run(None, || {
            Self::parse(text, limits)?;
            let mut query = predeclared_parser().parse_query(text).map_err(|error| {
                errors::search::query_syntax_invalid()
                    .detail(error.to_string())
                    .error()
            })?;
            let mut addresses = std::collections::BTreeSet::new();
            super::identity::rewrite(&mut query, |iri| {
                addresses.insert(SymbolAddress::parse(iri)?);
                Ok(iri.to_owned())
            })?;
            Ok(addresses.into_iter().collect())
        })?
    }

    /// Resolves authored symbol addresses to every candidate owner used for acquisition.
    ///
    /// # Errors
    /// Returns query admission, address validation or candidate read failures.
    pub fn resolve_symbols(
        text: &str,
        limits: &GraphLimits,
        mut resolve: impl FnMut(&SymbolAddress) -> Result<Vec<SymbolAddress>, RiftError> + Send,
    ) -> Result<Vec<Self>, RiftError> {
        query_thread::run(None, || {
            Self::parse(text, limits)?;
            let mut query = predeclared_parser().parse_query(text).map_err(|error| {
                errors::search::query_syntax_invalid()
                    .detail(error.to_string())
                    .error()
            })?;
            let mut candidates = BTreeMap::new();
            let mut listed = std::collections::BTreeSet::new();
            let mut required = std::collections::BTreeSet::new();
            super::identity::rewrite_placed(&mut query, |iri, place| {
                let address = SymbolAddress::parse(iri)?;
                match place {
                    Place::List => listed.insert(address.clone()),
                    Place::Pattern => required.insert(address.clone()),
                };
                if let Entry::Vacant(entry) = candidates.entry(address) {
                    let owners = resolve(entry.key())?;
                    entry.insert(owners);
                }
                Ok(iri.to_owned())
            })?;
            let unresolved = |address: &SymbolAddress| candidates[address].is_empty();
            if required.iter().any(unresolved)
                || (!listed.is_empty() && listed.iter().all(unresolved))
            {
                return Ok(Vec::new());
            }
            // An unresolved IRI of a VALUES table or an IN list has no facts to match. Leave
            // it in the query so that the other alternatives still match their declarations.
            let primary = |address: &SymbolAddress| {
                candidates[address].first().unwrap_or(address).to_string()
            };
            // Acquisition seeds every candidate. Resolutions select compatible candidates
            // during evaluation, without multiplying the acquisition by their combinations.
            let mut base = query.clone();
            super::identity::rewrite(&mut base, |iri| {
                let address = SymbolAddress::parse(iri)?;
                Ok(primary(&address))
            })?;
            let mut queries = vec![base];
            for (address, owners) in &candidates {
                for owner in owners {
                    let mut selected = query.clone();
                    super::identity::rewrite(&mut selected, |iri| {
                        let current = SymbolAddress::parse(iri)?;
                        Ok(if current == *address {
                            owner.to_string()
                        } else {
                            primary(&current)
                        })
                    })?;
                    if !queries.contains(&selected) {
                        queries.push(selected);
                    }
                }
            }
            queries
                .into_iter()
                .map(|mut query| {
                    let admission = admit(&mut query, limits)?;
                    Ok(Self::new(query, admission))
                })
                .collect()
        })?
    }

    pub(super) fn for_evaluation(&self) -> Result<Self, RiftError> {
        let mut query = self.query().clone();
        super::identity::rewrite(&mut query, |iri| {
            SymbolAddress::parse(iri)?;
            Ok(iri.to_owned())
        })?;
        Ok(Self::new(query, self.admission.clone()))
    }

    /// The parsed query, for evaluation.
    pub(super) fn query(&self) -> &Query {
        match &self.algebra.0 {
            Some(query) => query,
            None => unreachable!("only dropping a query takes its algebra"),
        }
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

    /// Whether one observed row establishes a positive ASK answer.
    #[must_use]
    pub const fn admits_witness(&self) -> bool {
        matches!(
            self.admission.answer,
            super::admission::AnswerRequirement::Witness
        )
    }

    /// The local retrieval calls statically selected by this query.
    #[must_use]
    pub fn retrieval_requests(&self) -> &[RetrievalSelection] {
        &self.admission.retrieval
    }

    /// Replaces service contexts with their selected checkouts.
    #[must_use]
    pub fn with_retrieval_contexts(
        mut self,
        mut selected: impl FnMut(&RetrievalSelection) -> Option<rift_protocol::context::ReadContext>,
    ) -> Self {
        for selection in &mut self.admission.retrieval {
            if let Some(context) = selected(selection) {
                selection.context = Some(context);
                selection.context_lacks_worktree = false;
            }
        }
        self
    }

    /// Records whether the search argument needs a worktree and names none, for every service
    /// without its own `:context`. Call it before [`Self::with_default_context`].
    #[must_use]
    pub fn with_default_lacking_worktree(mut self, lacks_worktree: bool) -> Self {
        for selection in &mut self.admission.retrieval {
            if selection.context.is_none() {
                selection.context_lacks_worktree = lacks_worktree;
            }
        }
        self
    }

    /// Selects the search argument for every service without its own `:context`. A service
    /// whose own names no project reads the project of the argument, and its profile unless it
    /// names one.
    #[must_use]
    pub fn with_default_context(
        mut self,
        context: Option<&rift_protocol::context::ReadContext>,
    ) -> Self {
        for selection in &mut self.admission.retrieval {
            selection.context = match (selection.context.take(), context) {
                (None, context) => context.cloned(),
                (Some(own), Some(context)) if own.project().is_none() => {
                    let profile = own.profile().or_else(|| context.profile());
                    let profile = profile.map(str::to_owned);
                    Some(
                        own.with_project(context.project())
                            .with_profile(profile.as_deref()),
                    )
                }
                (own, _) => own,
            };
        }
        self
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

    /// Whether a pattern outside the retrieval services can inspect a symbol name.
    #[must_use]
    pub fn reads_names(&self) -> bool {
        self.admission
            .predicates
            .as_ref()
            .is_none_or(|read| read.contains(&super::VocabularyProperty::Name.iri()))
    }

    /// What keeps the project's facts from answering a query that no selection covers, as a
    /// refusal names it.
    #[must_use]
    pub fn unserved(&self) -> &str {
        self.admission
            .unserved
            .as_deref()
            .unwrap_or("this combination of patterns")
    }

    /// Whether the algebra can be answered by the complete local symbol inventory.
    pub(super) const fn symbol_only(&self) -> bool {
        self.admission.symbol_only
    }

    /// A constant at either end of a triple excludes facts about other symbols,
    /// even if the predicate occurs in every candidate graph.
    pub(super) fn reads_candidate(&self, fact: &oxrdf::Quad) -> bool {
        use spargebra::term::{NamedNodePattern, TermPattern};
        self.admission.candidate_patterns.as_ref().is_none_or(|patterns| patterns.iter().any(|pattern| {
            if let NamedNodePattern::NamedNode(predicate) = &pattern.predicate
                && predicate != &fact.predicate {
                return false;
            }
            if let TermPattern::NamedNode(subject) = &pattern.subject
                && !matches!(&fact.subject, oxrdf::NamedOrBlankNode::NamedNode(node) if node == subject) {
                return false;
            }
            match &pattern.object {
                TermPattern::NamedNode(object) => matches!(&fact.object, oxrdf::Term::NamedNode(node) if node == object),
                TermPattern::Literal(object) => matches!(&fact.object, oxrdf::Term::Literal(value) if value == object),
                _ => true,
            }
        }))
    }

    /// Whether the answer must hold in every candidate resolution.
    #[must_use]
    pub const fn is_exact(&self) -> bool {
        !matches!(
            self.admission.answer,
            super::admission::AnswerRequirement::Rows
        )
    }

    /// Whether the outer SELECT orders its answer.
    #[must_use]
    pub const fn is_ordered(&self) -> bool {
        self.admission.ordered
    }

    /// Evaluates a projection that has already applied the outer OFFSET and LIMIT.
    #[must_use]
    pub fn without_slice(&self) -> Self {
        Self::new(self.unsliced().0, self.admission.clone())
    }

    /// The query without its outer slice, and that slice's offset and limit.
    pub(super) fn unsliced(&self) -> (Query, u64, Option<u64>) {
        let mut query = self.query().clone();
        let Query::Select(select) = &mut query else {
            return (query, 0, None);
        };
        let pattern = std::mem::replace(
            &mut select.expression,
            QueryExpression::Bgp {
                patterns: Vec::new(),
            },
        );
        let (inner, offset, limit) = match pattern {
            QueryExpression::Slice {
                inner,
                offset,
                limit,
            } => (*inner, offset, limit),
            pattern => (pattern, 0, None),
        };
        select.expression = inner;
        (query, offset, limit)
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
                Ok(Self::new(query, admission))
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
    fn positive_ask_witness_requires_monotone_algebra() {
        for (text, expected) in [
            ("ASK { ?a :calls ?b }", true),
            ("ASK { ?a :calls ?b FILTER(?a != ?b) }", true),
            (
                "ASK { ?a :name 'caller' FILTER NOT EXISTS { ?a :calls ?b } }",
                false,
            ),
            (
                "ASK { { SELECT ?a { ?a :calls ?b } LIMIT 1 OFFSET 1 } }",
                false,
            ),
            ("SELECT ?a { ?a :calls ?b }", false),
        ] {
            let query = GraphQuery::parse(text, &GraphLimits::default()).expect("admitted query");
            assert_eq!(query.admits_witness(), expected, "{text}");
        }
    }

    #[test]
    fn address_constants_resolve_every_candidate_and_preserve_literals()
    -> Result<(), rift_error::RiftError> {
        let address = "rift://symbol/rust/app#parse";
        let owners = ["local", "local:docs"].map(|_| {
            rift_protocol::read::SymbolAddress::parse("rift://symbol/rust/app#parse")
                .expect("internal identity")
        });
        for statement in [
            format!(
                "PREFIX s: <rift://symbol/rust/app#> SELECT ?s {{ VALUES ?s {{ s:parse }} FILTER(sameTerm(?s, <{address}>)) }}"
            ),
            format!(
                "CONSTRUCT {{ <{address}> :calls ?target }} WHERE {{ <{address}> :calls ?target }}"
            ),
            format!("SELECT ?s ('<{address}>' AS ?text) {{ <{address}> :calls ?s }}"),
        ] {
            let mut reads = 0;
            let resolved =
                GraphQuery::resolve_symbols(&statement, &GraphLimits::default(), |selected| {
                    assert_eq!(selected.as_str(), address);
                    reads += 1;
                    Ok(owners.to_vec())
                })?;
            assert_eq!(reads, 1);
            assert_eq!(resolved.len(), 1);
            for query in resolved {
                let evaluated = query.for_evaluation()?.normalized_text()?;
                assert!(evaluated.contains(&format!("<{address}>")));
                if statement.contains("?text") {
                    assert!(evaluated.contains(&format!("\"<{address}>\"")));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn authored_symbol_constants_require_public_addresses() {
        let error = GraphQuery::resolve_symbols(
            "SELECT ?target { <rift://symbol/local/~/rust/app#parse> :calls ?target }",
            &GraphLimits::default(),
            |_| unreachable!("invalid address cannot reach candidate reads"),
        )
        .expect_err("owner-qualified input is invalid");
        assert_eq!(
            error.slug(),
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/local/~/rust/app#parse")
                .expect_err("invalid address")
                .slug()
        );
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
