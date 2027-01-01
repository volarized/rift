//! RDF projections of retained retrieval results and edges.

use oxrdf::{BlankNode, Literal, NamedNode, NamedOrBlankNode, Term, Triple, vocab::rdf};
use rift_error::{RiftError, errors};
use rift_protocol::read::{SearchHitTarget, SearchResult};
use serde_json::Value;

use super::{GraphDatasetBuilder, nested_blank_node, structural_blank_node};
use crate::sparql::{RetrievalSelection, VOCABULARY_NAMESPACE, retrieval::RDF_JSON};

impl GraphDatasetBuilder {
    /// Adds one edge with its analysis and physical occurrence.
    /// Analyses of the same endpoints, kind and occurrence share one identity.
    /// The first row supplies evidence; each analysis retains its `:provider` fact.
    ///
    /// # Errors
    /// Refuses an edge that fails its RDF projection.
    pub fn insert_edge(&mut self, edge: &rift_protocol::read::Edge) -> Result<(), RiftError> {
        let identity = serde_json::to_string(&(&edge.from, &edge.kind, &edge.to, &edge.occurrence))
            .map_err(|_| projection_failure())?;
        let id = structural_blank_node(&["edge", &identity]);
        let class = Triple::new(
            id.clone(),
            rdf::TYPE,
            super::super::vocabulary::VocabularyClass::Edge.iri(),
        );
        let mut triples = Vec::new();
        if !self
            .dataset
            .contains(class.as_ref().in_graph(oxrdf::GraphNameRef::DefaultGraph))
        {
            let mut fields = serde_json::to_value(edge).map_err(|_| projection_failure())?;
            let object = fields.as_object_mut().ok_or_else(projection_failure)?;
            for field in ["providers", "target_source", "target_revision"] {
                object.remove(field);
            }
            triples.push(class);
            project_fields(id.clone().into(), fields, None, &mut triples)?;
        }
        for provider in &edge.providers {
            triples.push(Triple::new(
                id.clone(),
                vocabulary("provider"),
                Literal::from(provider.as_ref()),
            ));
        }
        self.insert_fact(triples, oxrdf::GraphNameRef::DefaultGraph)
    }

    /// Adds the original producer rows to the graph selected by this service.
    ///
    /// # Errors
    /// Refuses a result that fails its RDF projection.
    pub fn insert_retrieval(
        &mut self,
        selection: &RetrievalSelection,
        result: &SearchResult,
    ) -> Result<(), RiftError> {
        // `page` is 1-based: the first hit of page `p` is hit `(p - 1) * max_results`.
        let offset = selection
            .request
            .page
            .saturating_sub(1)
            .checked_mul(selection.request.max_results.unwrap_or(0))
            .ok_or_else(projection_failure)?;
        let direct = selection.predicates.as_ref().filter(|_| selection.direct);
        let graph = self
            .services
            .entry(selection.graph.clone().into())
            .or_default();
        for (index, hit) in result.results.iter().enumerate() {
            let index = offset
                .checked_add(u64::try_from(index).map_err(|_| projection_failure())?)
                .ok_or_else(projection_failure)?;
            let id = structural_blank_node(&[selection.graph.as_str(), &index.to_string()]);
            let mut triples = vec![
                Triple::new(id.clone(), rdf::TYPE, vocabulary("SearchHit")),
                Triple::new(id.clone(), vocabulary("index"), Literal::from(index)),
            ];
            let mut fields = serde_json::to_value(hit).map_err(|_| projection_failure())?;
            // A direct read needs the symbol once, under its shared identity.
            let symbol_fields =
                direct.and_then(|_| fields.get_mut("hit")?.get_mut("symbol").map(Value::take));
            project_fields(id.clone().into(), fields, direct, &mut triples)?;
            if let Some(view) = &result.view {
                let view_syntax_element = child(&id.clone().into(), "view", 0);
                triples.push(Triple::new(
                    id.clone(),
                    vocabulary("view"),
                    view_syntax_element.clone(),
                ));
                triples.push(Triple::new(
                    view_syntax_element.clone(),
                    vocabulary("id"),
                    Literal::from(view.id.as_str().to_owned()),
                ));
                triples.push(Triple::new(
                    view_syntax_element,
                    vocabulary("expires_at"),
                    Literal::from(view.expires_at.clone()),
                ));
            }
            if let Some(range) = &hit.range {
                triples.push(Triple::new(
                    id.clone(),
                    vocabulary("start"),
                    Literal::from(range.start),
                ));
                triples.push(Triple::new(
                    id.clone(),
                    vocabulary("end"),
                    Literal::from(range.end),
                ));
            }
            match &hit.hit {
                SearchHitTarget::Symbol { symbol } => {
                    let symbol_fqdn: NamedOrBlankNode = match (&symbol.fqdn, &symbol.registry) {
                        (Some(identity), Some(registry)) => {
                            structural_blank_node(&[identity.as_str(), registry.as_str()]).into()
                        }
                        (Some(identity), None) => {
                            super::identity_iri(identity.as_str(), super::SYMBOL_PREFIX)?.into()
                        }
                        (None, _) => structural_blank_node(&[id.as_str(), "symbol"]).into(),
                    };
                    triples.push(Triple::new(id, vocabulary("symbol"), symbol_fqdn.clone()));
                    triples.push(Triple::new(
                        symbol_fqdn.clone(),
                        rdf::TYPE,
                        vocabulary("Symbol"),
                    ));
                    let fields = match symbol_fields {
                        Some(fields) => fields,
                        None => serde_json::to_value(symbol).map_err(|_| projection_failure())?,
                    };
                    project_fields(symbol_fqdn, fields, direct, &mut triples)?;
                }
                SearchHitTarget::Commit { commit } => {
                    let commit_id =
                        named(&format!("{}{}", super::COMMIT_PREFIX, commit.revision.0))?;
                    triples.push(Triple::new(id, vocabulary("commit"), commit_id.clone()));
                    let fields = serde_json::to_value(commit).map_err(|_| projection_failure())?;
                    project_fields(commit_id.into(), fields, direct, &mut triples)?;
                }
                _ => {}
            }
            // A service can read every hit but only a few of its fields. Keep
            // nested values and shared symbols whenever a pattern uses them.
            if let Some(predicates) = &selection.predicates {
                triples.retain(|triple| predicates.contains(&triple.predicate));
            }
            if self.cancellation.is_cancelled() {
                return errors::search::query_cancelled().fail();
            }
            for triple in triples {
                graph.insert(triple);
            }
        }
        Ok(())
    }
}

fn project_fields(
    subject: NamedOrBlankNode,
    fields: Value,
    direct: Option<&std::collections::BTreeSet<NamedNode>>,
    triples: &mut Vec<Triple>,
) -> Result<(), RiftError> {
    let mut pending = vec![(subject, fields)];
    while let Some((subject, value)) = pending.pop() {
        let Value::Object(fields) = value else {
            continue;
        };
        for (key, value) in fields {
            if direct.is_some_and(|read| !read.contains(&vocabulary(&key))) {
                continue;
            }
            match value {
                Value::Array(values) => {
                    for (index, value) in values.into_iter().enumerate() {
                        let item = || child(&subject, &key, index);
                        if matches!(key.as_str(), "kinds" | "evidence" | "modifiers") {
                            emit(&subject, &key, value, item, &mut pending, triples)?;
                        } else {
                            let child = item();
                            triples.push(Triple::new(
                                subject.clone(),
                                vocabulary(&key),
                                child.clone(),
                            ));
                            triples.push(Triple::new(
                                child.clone(),
                                vocabulary("index"),
                                Literal::from(
                                    u64::try_from(index).map_err(|_| projection_failure())?,
                                ),
                            ));
                            emit(
                                &child.clone().into(),
                                "value",
                                value,
                                || child,
                                &mut pending,
                                triples,
                            )?;
                        }
                    }
                }
                value => {
                    emit(
                        &subject,
                        &key,
                        value,
                        || child(&subject, &key, 0),
                        &mut pending,
                        triples,
                    )?;
                }
            }
        }
        if direct.is_some() {
            break;
        }
    }
    Ok(())
}

/// Adds the fact `key` of `subject`. `child` labels a structured value, so it runs for one alone.
fn emit(
    subject: &NamedOrBlankNode,
    key: &str,
    value: Value,
    child: impl FnOnce() -> BlankNode,
    pending: &mut Vec<(NamedOrBlankNode, Value)>,
    triples: &mut Vec<Triple>,
) -> Result<(), RiftError> {
    let object: Term = match value {
        Value::Null => return Ok(()),
        Value::Object(_) if key != "extensions" => {
            let child = child();
            pending.push((child.clone().into(), value));
            child.into()
        }
        Value::Object(_) | Value::Array(_) => {
            Literal::new_typed_literal(value.to_string(), named(RDF_JSON)?).into()
        }
        Value::String(value) if matches!(key, "kinds" | "derivation") => vocabulary(&value).into(),
        Value::String(value)
            if value.starts_with("rift://")
                && matches!(
                    key,
                    "fqdn"
                        | "unit"
                        | "container"
                        | "symbol"
                        | "syntax_element"
                        | "evidence"
                        | "from"
                        | "to"
                ) =>
        {
            named(&value)?.into()
        }
        Value::String(value) => Literal::from(value).into(),
        Value::Bool(value) => Literal::from(value).into(),
        Value::Number(value) => {
            if let Some(integer) = value.as_i64() {
                Literal::from(integer).into()
            } else if let Some(integer) = value.as_u64() {
                Literal::from(integer).into()
            } else {
                Literal::from(value.as_f64().ok_or_else(projection_failure)?).into()
            }
        }
    };
    triples.push(Triple::new(subject.clone(), vocabulary(key), object));
    Ok(())
}

fn child(subject: &NamedOrBlankNode, key: &str, index: usize) -> BlankNode {
    let index = index.to_string();
    match subject {
        NamedOrBlankNode::BlankNode(parent) => nested_blank_node(parent, &[key, &index]),
        NamedOrBlankNode::NamedNode(iri) => structural_blank_node(&[&iri.to_string(), key, &index]),
    }
}

fn vocabulary(key: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{VOCABULARY_NAMESPACE}{key}"))
}

fn named(iri: &str) -> Result<NamedNode, RiftError> {
    let iri = if iri.starts_with("rift://symbol/") {
        super::symbol_iri(&rift_protocol::read::SymbolAddress::parse(iri)?)?
    } else {
        iri.to_owned()
    };
    NamedNode::new(iri).map_err(|_| projection_failure())
}

fn projection_failure() -> RiftError {
    errors::search::query_evaluation_failed()
        .detail("could not project the retained retrieval result")
        .error()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use oxrdf::NamedOrBlankNode;
    use rift_error::errors;
    use rift_protocol::query::QueryAnswer;
    use rift_protocol::read::{Edge, SearchResult};
    use rift_protocol::revision::Revision;
    use serde_json::json;

    use crate::sparql::{
        EdgeReification, GraphDataset, GraphLimits, GraphQuery, QueryCancellation, SymbolRelation,
    };

    #[test]
    fn retrieval_indexes_the_predicates_read_by_each_service()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = GraphLimits::default();
        let result: SearchResult = serde_json::from_value(json!({
            "results": [{"hit": {"target": "file", "size": 1}, "path": "a.rs"}],
            "pagination": {"page": 1, "pages": 1, "max_results": 1, "total": 1},
        }))?;
        let query = GraphQuery::parse(
            "SELECT ?index ?field ?value { { SERVICE :search { ?hit :pattern 'a'; :index ?index } } UNION { \
             SERVICE :search { ?other :query 'a' . ?other ?field ?value } } }",
            &limits,
        )?;
        let [first, second] = query.retrieval_requests() else {
            return Err("two retrieval services".into());
        };
        let (ranks, all) = if first.request.pattern.is_some() {
            (first, second)
        } else {
            (second, first)
        };
        let mut builder = GraphDataset::builder(limits);
        builder.insert_retrieval(ranks, &result)?;
        // The input becomes a SearchHit type constraint alongside the index.
        assert_eq!(builder.triple_count(), 2);
        builder.insert_retrieval(all, &result)?;
        assert!(builder.triple_count() > 4);
        Ok(())
    }

    #[test]
    fn retrieval_projects_registries_of_shared_symbol_addresses()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT ?id ?name ?registry { SERVICE :search { \
             ?hit :query 'parse'; :scope 'global'; :symbol ?symbol . \
             ?symbol :fqdn ?id; :name ?name; :registry ?registry } } ORDER BY ?registry",
            &limits,
        )?;
        let [selection] = query.retrieval_requests() else {
            return Err("one retrieval service".into());
        };
        let id = "rift://symbol/typescript/@scope/parser/sub#default";
        let hit = |registry: &str, name: &str| {
            json!({"hit": {"target": "symbol", "symbol": {
                "fqdn": id, "registry": registry, "name": name, "kind": "function",
                "language": "typescript"
            }}})
        };
        let result: SearchResult = serde_json::from_value(json!({
            "results": [hit("npmjs.org", "parse"), hit("registry.example", "other")],
            "pagination": {"page": 1, "pages": 1, "max_results": 2, "total": 2},
        }))?;
        let mut builder = GraphDataset::builder(limits);
        builder.insert_retrieval(selection, &result)?;
        let answer: QueryAnswer = builder
            .build()
            .evaluate(&query, &QueryCancellation::new())?
            .expect("one resolution")
            .into();
        let QueryAnswer::Bindings { bindings, .. } = answer else {
            return Err("SELECT answers bindings".into());
        };
        let rows = serde_json::to_value(&bindings)?;
        let rows = rows.as_array().ok_or("binding rows")?;
        assert_eq!(rows.len(), 2);
        for (row, (registry, name)) in rows
            .iter()
            .zip([("npmjs.org", "parse"), ("registry.example", "other")])
        {
            assert_eq!(
                row["id"]["value"],
                "rift://symbol/typescript/@scope/parser/sub#default"
            );
            assert_eq!(row["registry"]["value"], registry);
            assert_eq!(row["name"]["value"], name);
        }
        Ok(())
    }

    /// A query that nobody waits for writes no more hits and edges.
    #[test]
    fn hits_and_edges_are_refused_once_the_query_is_cancelled()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT ?hit { SERVICE :search { ?hit :pattern 'beacon' } }",
            &limits,
        )?;
        let [selection] = query.retrieval_requests() else {
            return Err("one retrieval service".into());
        };
        let result: SearchResult = serde_json::from_value(json!({
            "results": [{"hit": {"target": "file", "size": 1}, "path": "a.rs"}],
            "pagination": {"page": 1, "pages": 1, "max_results": 1, "total": 1},
        }))?;
        let edge: Edge = serde_json::from_value(json!({
            "from": "rift://symbol/rust/app/caller", "to": "rift://symbol/rust/app/callee",
            "kind": "calls", "kinds": ["calls"], "derivation": "resolution"
        }))?;
        let mut derivation = EdgeReification::default();
        assert!(derivation.include("derivation"));
        let release = Revision::parse("pkg:cargo/demo@1.0.0")?;
        let cancellation = QueryCancellation::new();
        let mut builder = GraphDataset::builder(limits).cancelled_by(&cancellation);
        builder.insert_retrieval(selection, &result)?;
        let written = builder.triple_count();
        assert!(written > 0);

        cancellation.cancel();
        for refused in [
            builder.insert_retrieval(selection, &result),
            builder.insert_edge(&edge),
            builder.insert_reified_edge(
                &edge,
                SymbolRelation::Calls,
                derivation,
                (None, Some(&release)),
            ),
        ] {
            let error = refused.expect_err("nobody waits for the query");
            assert_eq!(error.slug(), errors::search::query_cancelled::SLUG);
        }
        assert_eq!(builder.triple_count(), written);
        Ok(())
    }

    /// A text answer cuts the labels to the width that tells them apart.
    #[test]
    fn labels_of_an_edge_and_the_nodes_below_it_differ_near_their_beginning()
    -> Result<(), Box<dyn std::error::Error>> {
        const WIDTH: usize = 12;
        let edge: Edge = serde_json::from_value(json!({
            "from": "rift://symbol/rust/app/caller", "to": "rift://symbol/rust/app/callee",
            "kind": "calls", "kinds": ["calls"], "derivation": "resolution",
            "occurrence": {
                "unit": "rift://source?namespace=local&path=src/lib.rs",
                "range": {"start": 10, "end": 16}
            }
        }))?;
        let mut builder = GraphDataset::builder(GraphLimits::default());
        builder.insert_edge(&edge)?;
        let labels = builder
            .dataset
            .iter()
            .filter_map(|fact| match fact.subject {
                NamedOrBlankNode::BlankNode(node) => Some(node.as_str().to_owned()),
                NamedOrBlankNode::NamedNode(_) => None,
            })
            .collect::<BTreeSet<_>>();
        // The edge, its occurrence, and the range there.
        assert_eq!(labels.len(), 3, "{labels:?}");
        let cut = labels
            .iter()
            .map(|label| &label[..WIDTH])
            .collect::<BTreeSet<_>>();
        assert_eq!(cut.len(), labels.len(), "{labels:?}");
        Ok(())
    }

    #[test]
    fn service_patterns_match_the_same_set_as_the_rdf_dataset() {
        use oxrdf::{Dataset, NamedNode, Term, Triple};
        use spareval::QueryableDataset;

        let mut builder = GraphDataset::builder(GraphLimits::default());
        let graph = NamedNode::new_unchecked("urn:example:graph");
        let facts = builder.services.entry(graph.clone().into()).or_default();
        let mut reference = Dataset::new();
        let a = NamedNode::new_unchecked("urn:example:a");
        let b = NamedNode::new_unchecked("urn:example:b");
        for (s, p, o) in [(&a, &a, &b), (&b, &a, &a), (&a, &a, &a), (&a, &a, &b)] {
            let triple = Triple::new(s.clone(), p.clone(), o.clone());
            reference.insert(triple.clone().in_graph(graph.clone()));
            facts.insert(triple);
        }
        let dataset = builder.build();
        assert_eq!(dataset.triple_count(), reference.len());
        let actual = dataset.graphs(dataset.triples());
        let graph = Term::from(graph);
        let a = Term::from(a);
        let b = Term::from(b);
        let terms = [None, Some(&a), Some(&b), Some(&graph)];
        for name in [None, Some(None), Some(Some(&graph)), Some(Some(&a))] {
            for s in terms {
                for p in terms {
                    for o in terms {
                        let rows = |quad: spareval::InternalQuad<Term>| {
                            (quad.subject, quad.predicate, quad.object, quad.graph_name)
                        };
                        let expected = (&reference)
                            .internal_quads_for_pattern(s, p, o, name)
                            .flatten()
                            .map(rows)
                            .collect::<std::collections::HashSet<_>>();
                        let found = actual
                            .internal_quads_for_pattern(s, p, o, name)
                            .flatten()
                            .map(rows)
                            .collect::<Vec<_>>();
                        assert_eq!(found.len(), expected.len());
                        assert_eq!(
                            found.into_iter().collect::<std::collections::HashSet<_>>(),
                            expected
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ranked_hits_project_the_subjects_each_optional_can_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT ?name ?path { SERVICE :search { ?hit :query 'start'; :max_results 1; :index ?index .
             OPTIONAL { ?hit :symbol ?s . OPTIONAL { ?s :name ?name } }
             OPTIONAL { ?hit :path ?path } } } ORDER BY ?index",
            &limits,
        )?;
        let symbol = json!({"target":"symbol","symbol":{
            "fqdn":"rift://symbol/python/main#start","name":"start",
            "kind":"function","language":"python"
        }});
        let result: SearchResult = serde_json::from_value(json!({
            "results":[{"hit":symbol,"path":"a.py"},{"hit":symbol,"path":"b.py"},
                       {"hit":{"target":"file","size":1},"path":"c.py"}],
            "pagination":{"page":1,"pages":1,"max_results":3,"total":3}
        }))?;
        let mut builder = GraphDataset::builder(limits);
        builder.insert_retrieval(&query.retrieval_requests()[0], &result)?;
        let graph = builder.build();
        // Type, rank and path per hit, two links and the shared symbol's type and name.
        assert_eq!(graph.triple_count(), 13);
        let QueryAnswer::Bindings { bindings, .. } = QueryAnswer::from(
            graph
                .evaluate(&query, &QueryCancellation::new())?
                .expect("ranked hits"),
        ) else {
            return Err("name and path bindings".into());
        };
        let rows = serde_json::to_value(bindings)?;
        assert_eq!(rows.as_array().ok_or("three hits")?.len(), 3);
        assert_eq!(rows[0]["name"]["value"], "start");
        assert_eq!(rows[1]["path"]["value"], "b.py");
        assert_eq!(rows[2]["path"]["value"], "c.py");
        assert!(rows[2].get("name").is_none());

        // The second OPTIONAL is independent when the first one misses.
        // Its name can belong to a nested node as well as a shared symbol.
        let query = GraphQuery::parse(
            "SELECT ?s { SERVICE :search { ?hit :query 'start' .
             OPTIONAL { ?hit :symbol ?s } OPTIONAL { ?s :name ?name } } }",
            &limits,
        )?;
        let mut builder = GraphDataset::builder(limits);
        builder.insert_retrieval(&query.retrieval_requests()[0], &result)?;
        let QueryAnswer::Bindings { bindings, .. } = QueryAnswer::from(
            builder
                .build()
                .evaluate(&query, &QueryCancellation::new())?
                .expect("nested names"),
        ) else {
            return Err("symbol bindings".into());
        };
        // Two hits share a symbol. The file can join all three names.
        assert_eq!(bindings.len(), 5);
        Ok(())
    }

    #[test]
    fn a_ranked_page_keeps_only_the_requested_facts() -> Result<(), Box<dyn std::error::Error>> {
        let limits = GraphLimits::default();
        let query = GraphQuery::parse(
            "SELECT ?name { SERVICE :search { ?hit :query 'edit_end_2'; :target 'symbol'; \
             :symbol ?s; :index ?index . ?s :name ?name } } ORDER BY ?index LIMIT 1",
            &limits,
        )?;
        let hit = |name: &str| {
            json!({"hit":{"target":"symbol","symbol":{
                "fqdn":format!("rift://symbol/python/main#{name}"),"name":name,
                "kind":"function","language":"python"
            }}})
        };
        let result: SearchResult = serde_json::from_value(json!({
            "results":[hit("edit_end_2"),hit("end")],
            "pagination":{"page":1,"pages":1,"max_results":2,"total":2}
        }))?;
        let mut builder = GraphDataset::builder(limits);
        builder.insert_retrieval(&query.retrieval_requests()[0], &result)?;
        // Five facts for the hit and named symbol of each result.
        assert_eq!(builder.triple_count(), 10);
        let answer: QueryAnswer = builder
            .build()
            .evaluate(&query, &QueryCancellation::new())?
            .expect("ranked hit")
            .into();
        let QueryAnswer::Bindings { bindings, .. } = answer else {
            return Err("name binding".into());
        };
        assert_eq!(
            serde_json::to_value(bindings)?[0]["name"]["value"],
            "edit_end_2"
        );
        Ok(())
    }

    #[test]
    fn retrieval_index_counts_hits_from_the_first_page() -> Result<(), Box<dyn std::error::Error>> {
        for (page, expected) in [(1, ["0", "1"]), (3, ["4", "5"])] {
            let limits = GraphLimits::default();
            let query = GraphQuery::parse(
                &format!(
                    "SELECT ?index {{ SERVICE :search {{ ?hit :pattern 'beacon'; \
                     :max_results 2; :page {page}; :index ?index }} }} ORDER BY ?index"
                ),
                &limits,
            )?;
            let [selection] = query.retrieval_requests() else {
                return Err("one retrieval service".into());
            };
            let hit = |path: &str| json!({"hit": {"target": "file", "size": 1}, "path": path});
            let result: SearchResult = serde_json::from_value(json!({
                "results": [hit("a.rs"), hit("b.rs")],
                "pagination": {"page": page, "pages": 3, "max_results": 2, "total": 6},
            }))?;
            let mut builder = GraphDataset::builder(limits);
            builder.insert_retrieval(selection, &result)?;
            let answer: QueryAnswer = builder
                .build()
                .evaluate(&query, &QueryCancellation::new())?
                .expect("one resolution")
                .into();
            let QueryAnswer::Bindings { bindings, .. } = answer else {
                return Err("SELECT answers bindings".into());
            };
            let rows = serde_json::to_value(&bindings)?;
            let indexes = rows
                .as_array()
                .ok_or("bindings encode as an array")?
                .iter()
                .map(|row| {
                    row["index"]["value"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            assert_eq!(indexes, expected, "page {page}");
        }
        Ok(())
    }
}
