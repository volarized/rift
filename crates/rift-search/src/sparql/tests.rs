use std::time::Duration;

use strum::VariantArray as _;

use rift_error::{ErrorSlug, RiftError, errors};
use rift_protocol::read::{
    Edge, EdgeKind, Language, SourceAddress, SourceUnitSpan, SymbolAddress, TextRange,
    TraversalDirection,
};
use rift_protocol::revision::Revision;

use super::{
    GraphAnswer, GraphDataset, GraphDatasetBuilder, GraphFact, GraphLimits, GraphQuery, GraphTerm,
    HistoryEvent, QueryCancellation, RevisionIri, SemanticEdges, SemanticInventory, SymbolRelation,
    SymbolSelection, SyntaxAddress, SyntaxFact, SyntaxLocation, VocabularyClass,
    VocabularyProperty, VocabularyResource,
};

use super::evaluation::matches_by_row;

const MAIN: &str = "rift://symbol/rust/app/main";
const PARSE: &str = "rift://symbol/rust/app/parser/parse";
const LOAD: &str = "rift://symbol/rust/app/config/load";
const UNIT: &str = "rift://source?namespace=local&path=src/main.rs";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const RELEASE: &str = "pkg:cargo/demo@1.0.0";
const TREE: &str = "9f86d081884c7d65.1";

#[test]
fn search_service_context_selects_worktree_and_revision() -> Result<(), RiftError> {
    let query = GraphQuery::parse(
        "SELECT ?symbol { SERVICE :search { ?hit :query 'load_config'; :target 'symbol'; :context 'worktree=agent-a&revision=HEAD~1'; :symbol ?symbol } }",
        &GraphLimits::default(),
    )?;
    let context = query.retrieval_requests()[0]
        .context
        .as_ref()
        .expect("service context");
    assert_eq!(context.worktree().as_str(), "agent-a");
    assert_eq!(context.revision(), Some("HEAD~1"));
    Ok(())
}

#[test]
fn search_service_context_defaults_and_overrides() -> Result<(), RiftError> {
    let default = rift_protocol::context::ReadContext::parse("revision=main")?;
    let query = GraphQuery::parse(
        "SELECT ?symbol { SERVICE :search { ?a :query 'load_config'; :symbol ?symbol } SERVICE :search { ?b :query 'load_config'; :context 'worktree=agent-a&revision=HEAD~1'; :symbol ?symbol } }",
        &GraphLimits::default(),
    )?.with_default_context(Some(&default));
    let mut contexts = query
        .retrieval_requests()
        .iter()
        .map(|selection| selection.context.as_ref().expect("context").value())
        .collect::<Vec<_>>();
    contexts.sort();
    assert_eq!(
        contexts,
        [
            "worktree=.&revision=main",
            "worktree=agent-a&revision=HEAD~1"
        ]
    );
    Ok(())
}

/// A service reads the project and the profile of the search argument unless its own context
/// names others.
#[test]
fn search_service_context_reads_the_project_of_the_call() -> Result<(), RiftError> {
    let call = "worktree=agent-b&project=api&profile=docs";
    let call = rift_protocol::context::ReadContext::parse(call)?;
    for (own, selected) in [
        (
            "worktree=agent-a",
            "worktree=agent-a&project=api&profile=docs",
        ),
        (
            "staged=true&profile=web",
            "worktree=.&staged=true&project=api&profile=web",
        ),
        ("project=site", "worktree=.&project=site"),
    ] {
        let query = GraphQuery::parse(
            &format!(
                "SELECT ?symbol {{ SERVICE :search {{ ?hit :query 'load_config'; :context '{own}'; :symbol ?symbol }} }}"
            ),
            &GraphLimits::default(),
        )?
        .with_default_context(Some(&call));
        let context = query.retrieval_requests()[0].context.as_ref();
        assert_eq!(context.expect("service context").value(), selected, "{own}");
    }
    Ok(())
}

#[test]
fn search_service_context_refuses_unknown_keys_like_tools() {
    let tool = rift_protocol::context::ReadContext::parse("unknown=main").expect_err("unknown key");
    let service = GraphQuery::parse(
        "SELECT ?hit { SERVICE :search { ?hit :query 'load_config'; :context 'unknown=main' } }",
        &GraphLimits::default(),
    )
    .expect_err("unknown key");
    assert_eq!(service.slug(), tool.slug());
    assert_eq!(service.to_string(), tool.to_string());
}

fn symbol(id: &str) -> SymbolAddress {
    SymbolAddress::parse(id).expect("canonical symbol FQDN")
}

fn acquired_query(text: &str, limits: &GraphLimits) -> Result<GraphQuery, RiftError> {
    GraphQuery::resolve_symbols(text, limits, |address| Ok(vec![address.clone()]))?
        .pop()
        .ok_or_else(|| {
            errors::search::query_syntax_invalid()
                .detail("fixture address has no candidate")
                .error()
        })
}

fn rust() -> Language {
    Language {
        name: "rust".to_owned(),
        dialect: None,
    }
}

fn revision(spelling: &str) -> RevisionIri {
    let revision = rift_protocol::revision::Revision::parse(spelling).expect("revision is valid");
    RevisionIri::of(&revision).expect("revision spells a graph node")
}

/// A dataset holding every fact kind once.
fn model(limits: GraphLimits) -> Result<GraphDataset, RiftError> {
    let (main, parse, load) = (symbol(MAIN), symbol(PARSE), symbol(LOAD));
    let unit = SourceAddress::parse(UNIT).expect("source address");
    let (commit, release, tree) = (revision(COMMIT), revision(RELEASE), revision(TREE));
    let language = rust();
    let facts = [
        GraphFact::Symbol {
            symbol: &main,
            kind: "function",
            language: &language,
        },
        GraphFact::Relation {
            source: &main,
            relation: SymbolRelation::Calls,
            target: &parse,
        },
        GraphFact::Relation {
            source: &parse,
            relation: SymbolRelation::References,
            target: &load,
        },
        GraphFact::Relation {
            source: &load,
            relation: SymbolRelation::RenamedFrom,
            target: &parse,
        },
        GraphFact::History {
            symbol: &main,
            event: HistoryEvent::Introduced,
            revision: &commit,
        },
        GraphFact::History {
            symbol: &parse,
            event: HistoryEvent::Changed,
            revision: &commit,
        },
        GraphFact::History {
            symbol: &load,
            event: HistoryEvent::Removed,
            revision: &commit,
        },
        GraphFact::CoChange {
            symbol: &main,
            other: &parse,
            commit_count: 3,
        },
        GraphFact::Uses {
            revision: &tree,
            dependency: &release,
        },
    ];
    let mut graph = GraphDataset::builder(limits);
    insert_syntax_elements(&mut graph, &main, &unit, &tree, &language)?;
    for fact in facts {
        graph.insert(fact)?;
    }
    Ok(graph.build())
}

/// A file syntax element holding `main`'s declaration syntax element, which holds a call that uses `parse`.
fn insert_syntax_elements(
    graph: &mut GraphDatasetBuilder,
    main: &SymbolAddress,
    unit: &SourceAddress,
    revision: &RevisionIri,
    language: &Language,
) -> Result<(), RiftError> {
    let (file_range, declaration_range, call_range) = (
        TextRange { start: 0, end: 30 },
        TextRange { start: 4, end: 30 },
        TextRange { start: 16, end: 23 },
    );
    let file = SyntaxAddress::Unit { unit, index: 0 };
    let contribution_address = |index| SyntaxAddress::Contribution {
        symbol: main,
        span: SyntaxLocation {
            unit,
            range: &declaration_range,
        },
        revision,
        index,
    };
    let declaration = contribution_address(0);
    let call = contribution_address(3);
    let syntax_element = |address, kind, parent, range, source| SyntaxFact {
        address,
        kind,
        language,
        parent,
        location: Some(SyntaxLocation { unit, range }),
        source: Some(source),
    };
    let syntax_elements = [
        syntax_element(
            file,
            "source_file",
            None,
            &file_range,
            "\n\n\n\nfn main() { parse(); }",
        ),
        syntax_element(
            declaration,
            "function_item",
            Some(file),
            &declaration_range,
            "fn main() { parse(); }",
        ),
        syntax_element(
            call,
            "call_expression",
            Some(declaration),
            &call_range,
            "parse()",
        ),
    ];
    for fact in syntax_elements.into_iter().map(GraphFact::SyntaxElement) {
        graph.insert(fact)?;
    }
    let parse = symbol("rift://symbol/rust/app/parser/parse");
    graph.insert(GraphFact::Usage {
        symbol: &parse,
        syntax_element: call,
    })
}

fn answer(dataset: &GraphDataset, text: &str) -> Result<GraphAnswer, RiftError> {
    let query = GraphQuery::parse(text, dataset.limits())?;
    let answer = dataset
        .evaluate(&query, &QueryCancellation::new())?
        .expect("one resolution");
    matches_by_row(dataset, &query, &answer)?;
    Ok(answer)
}

/// The rows of a `SELECT`, each value rendered as its IRI or lexical form.
fn rows(dataset: &GraphDataset, text: &str) -> Vec<Vec<String>> {
    let GraphAnswer::Solutions(table) = answer(dataset, text).expect("query answers") else {
        panic!("a SELECT must answer solutions: {text}");
    };
    let render = |term: Option<GraphTerm>| match term {
        Some(GraphTerm::Iri(text) | GraphTerm::BlankNode(text)) => text,
        Some(GraphTerm::Literal { value, .. }) => value,
        Some(GraphTerm::Triple(triple)) => triple.to_string(),
        None => "unbound".to_owned(),
    };
    let mut rendered: Vec<Vec<String>> = table
        .rows
        .into_iter()
        .map(|row| row.into_iter().map(render).collect())
        .collect();
    rendered.sort();
    rendered
}

fn refusal(result: Result<impl std::fmt::Debug, RiftError>) -> ErrorSlug {
    result.expect_err("the call is refused").slug()
}

fn edge_use(from: &str, provider: &str, occurrence_start: u64) -> Edge {
    serde_json::from_value(serde_json::json!({
        "from": from,
        "to": "rift://symbol/rust/demo#parse",
        "kind": "calls",
        "kinds": ["calls"],
        "occurrence": {"unit": UNIT, "range": {
            "start": occurrence_start,
            "end": occurrence_start + 6
        }},
        "derivation": "resolution",
        "providers": [provider]
    }))
    .expect("valid edge use")
}

#[test]
fn reified_edge_keeps_target_and_provider_evidence_for_each_use() {
    let text = "SELECT ?start ?end ?revision ?provider {\
        ?caller :calls ?target {| :targetContribution [ :start ?start ; :end ?end ] ;\
            :targetRevision ?revision ; :provider ?provider |} .\
    }";
    let limits = GraphLimits::default();
    let query = GraphQuery::parse(text, &limits).expect("annotation query parses");
    let selection = query.edge_reification();
    assert!(query.semantic_inventory().is_some());
    for property in [
        super::VocabularyProperty::TargetContribution,
        super::VocabularyProperty::TargetRevision,
        super::VocabularyProperty::Provider,
    ] {
        assert!(selection.includes(property));
    }
    assert!(!selection.includes(super::VocabularyProperty::Occurrence));

    let revision = Revision::parse("pkg:cargo/demo@1.0.0").expect("valid release");
    let mut graph = GraphDataset::builder(limits);
    for (provider, start) in [("static", 10), ("lsp", 64), ("static", 10)] {
        let edge = edge_use(MAIN, provider, 0);
        let contribution = SourceUnitSpan {
            unit: SourceAddress::parse(
                "rift://source?namespace=cargo&package=demo&path=src/lib.rs",
            )
            .expect("source address"),
            range: TextRange {
                start,
                end: start + 42,
            },
        };
        graph
            .insert_reified_edge(
                &edge,
                SymbolRelation::Calls,
                selection,
                (Some(&contribution), Some(&revision)),
            )
            .expect("the fact fits");
    }
    graph
        .insert_reified_edge(
            &edge_use(LOAD, "static", 50),
            SymbolRelation::Calls,
            selection,
            (None, None),
        )
        .expect("edge with no ambiguous target still writes the relation");
    let dataset = graph.build();
    assert_eq!(
        rows(&dataset, text),
        vec![
            vec!["10", "52", RELEASE, "static"],
            vec!["64", "106", RELEASE, "lsp"]
        ]
    );
    assert_eq!(
        rows(&dataset, "SELECT ?caller { ?caller :calls ?callee }"),
        vec![vec![LOAD], vec![MAIN]]
    );
    assert!(
        rows(
            &dataset,
            "SELECT ?occurrence { ?reifier rdf:reifies ?triple ; :occurrence ?occurrence }"
        )
        .is_empty()
    );
}

#[test]
fn retrieval_graph_keeps_the_anchored_adjacency_selection() {
    let limits = GraphLimits::default();
    let plain = acquired_query(
        &format!("SELECT ?target {{ <{MAIN}> :calls ?target }}"),
        &limits,
    )
    .expect("anchored query");
    let expected = plain.adjacency_selection().expect("anchored selection");
    for input in ["query", "pattern"] {
        let query = acquired_query(&format!("SELECT ?target {{ <{MAIN}> :calls ?target . SERVICE :search {{ ?hit :{input} 'beacon'; :scope 'global'; :symbol ?target }} }}"), &limits).expect("connected retrieval");
        assert_eq!(query.adjacency_selection(), Some(expected.clone()));
        let query = acquired_query(&format!("SELECT ?target {{ ?caller :calls ?target . SERVICE :search {{ ?hit :{input} 'beacon'; :scope 'global'; :symbol ?target }} }}"), &limits).expect("unanchored retrieval");
        assert!(query.adjacency_selection().is_none());
    }
}

#[test]
fn one_anchored_reifier_selects_the_same_adjacency_as_its_call() {
    let source = format!(
        "SELECT ?target ?start {{ <{MAIN}> :calls ?target {{| :targetContribution [ :start ?start ] |}} . }}"
    );
    let query = acquired_query(&source, &GraphLimits::default()).expect("annotation query");
    let selection = query.adjacency_selection().expect("anchored call");
    assert_eq!(
        super::dataset::symbol_iri(&selection.seed).expect("address"),
        MAIN
    );
    assert_eq!(selection.step(0).kind, EdgeKind::Calls);
    assert_eq!(selection.step(0).direction, TraversalDirection::Out);
    assert_eq!(selection.depth, Some(1));
}

#[test]
fn reifier_metadata_in_an_optional_pattern_selects_the_captured_edges() {
    let query = GraphQuery::parse(
        "SELECT ?unit ?derivation { ?use rdf:reifies <<( ?from :calls ?to )>> .\
         OPTIONAL { ?use :occurrence/:unit ?unit ; :derivation ?derivation } }",
        &GraphLimits::default(),
    )
    .expect("optional reifier query parses");
    let required = query
        .semantic_inventory()
        .expect("query selects captured edges");
    assert!(required.adjacency.calls);
    assert!(
        required
            .edges
            .reification
            .includes(super::VocabularyProperty::Occurrence)
    );
    assert!(
        required
            .edges
            .reification
            .includes(super::VocabularyProperty::Derivation)
    );
}

#[test]
fn edge_records_alone_select_the_captured_edge_inventory() {
    let limits = GraphLimits::default();
    let metadata_only = SemanticInventory {
        edges: SemanticEdges {
            metadata: true,
            ..SemanticEdges::default()
        },
        ..SemanticInventory::default()
    };
    for text in [
        "SELECT ?from ?kind ?to { ?e a :Edge; :from ?from; :to ?to; :kinds ?kind; :provider 'static' }",
        "SELECT ?from ?kind ?to { ?e a :Edge; :from ?from; :to ?to; :kinds ?kind }",
    ] {
        let query = GraphQuery::parse(text, &limits).expect("edge record query parses");
        let required = query
            .semantic_inventory()
            .expect("edge records select the captured inventory");
        assert_eq!(required, metadata_only, "{text}");
    }
}

#[test]
fn reified_edge_adds_annotations_only_when_the_query_asks() {
    let limits = GraphLimits::default();
    let plain = "SELECT ?caller { ?caller :calls ?target }";
    let plain = GraphQuery::parse(plain, &limits).expect("plain call query parses");
    assert!(plain.edge_reification().is_empty());
    let metadata = GraphQuery::parse(
        "SELECT ?revision { ?caller :calls ?target {| :targetRevision ?revision |} }",
        &limits,
    )
    .expect("annotation query parses");
    let revision = Revision::parse("pkg:cargo/demo@1.0.0").expect("valid release");
    let edge = edge_use(MAIN, "static", 0);
    let mut graph = GraphDataset::builder(limits);
    graph
        .insert_reified_edge(
            &edge,
            SymbolRelation::Calls,
            metadata.edge_reification(),
            (None, Some(&revision)),
        )
        .expect("an annotated call is inserted");
    assert!(graph.build().triples().len() > 3);
    let mut graph = GraphDataset::builder(limits);
    graph
        .insert_reified_edge(
            &edge,
            SymbolRelation::Calls,
            plain.edge_reification(),
            (None, Some(&revision)),
        )
        .expect("a bare call fits");
    assert_eq!(graph.build().triples().len(), 3);
}

#[test]
fn a_contribution_at_the_same_bytes_in_two_revisions_has_two_graph_addresses() {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let symbol = symbol(MAIN);
    let unit = SourceAddress::parse(UNIT).expect("source address");
    let span = SyntaxLocation {
        unit: &unit,
        range: &TextRange { start: 4, end: 30 },
    };
    for selected in [revision(TREE), revision(COMMIT)] {
        graph
            .insert_contribution_excerpt(&symbol, &selected, span, 0, None)
            .expect("contribution fits the dataset");
    }
    let dataset = graph.build();
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?revision WHERE {
                ?item :index 0 ; :contribution ?contribution .
                ?contribution :of <rift://symbol/rust/app/main> ; :revision ?revision
            }"
        ),
        vec![vec![COMMIT.to_owned()], vec![TREE.to_owned()]]
    );
    assert!(rows(&dataset, "SELECT ?ordinal { ?item :declaration ?ordinal }").is_empty());
}

#[test]
fn test_graph_dataset_answers_symbol_syntax_element_and_edge_vocabulary() {
    let dataset = model(GraphLimits::default()).expect("model builds");
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?callee { ?s a :Symbol ; :kind \"function\" ; :language \"rust\" ; :calls ?callee }"
        ),
        vec![vec![PARSE.to_owned()]]
    );
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?target { <rift://symbol/rust/app/main> (:calls/:references) ?target }"
        ),
        vec![vec![LOAD.to_owned()]]
    );
    let declared = "SELECT ?symbol ?unit ?start ?end ?revision ?index ?kind ?parent ?source {
        ?n a :SyntaxElement ; :of ?symbol ; :contribution ?contribution ; :index ?index ; :kind ?kind ;
           :source ?source ; :parent/:kind ?parent .
        ?contribution a :Occurrence ; :of ?symbol ; :kind \"definition\" ;
               :unit ?unit ; :start ?start ; :end ?end ; :revision ?revision
    }";
    assert_eq!(
        rows(&dataset, declared),
        vec![
            vec![
                MAIN,
                UNIT,
                "4",
                "30",
                TREE,
                "0",
                "function_item",
                "source_file",
                "fn main() { parse(); }"
            ],
            vec![
                MAIN,
                UNIT,
                "4",
                "30",
                TREE,
                "3",
                "call_expression",
                "function_item",
                "parse()"
            ],
        ]
    );
    let outside = "SELECT ?unit ?index ?kind { ?n a :SyntaxElement ; :unit ?unit ; :index ?index ; :kind ?kind }";
    assert_eq!(
        rows(&dataset, outside),
        vec![vec![UNIT, "0", "source_file"]]
    );
    let ranges = "SELECT ?kind ?start ?end { ?n :kind ?kind ; :range ?r . ?r :unit ?unit ; :start ?start ; :end ?end . ?unit a :SourceUnit }";
    assert_eq!(
        rows(&dataset, ranges),
        vec![
            vec!["call_expression", "16", "23"],
            vec!["function_item", "4", "30"],
            vec!["source_file", "0", "30"],
        ]
    );
    let usages = "SELECT ?user ?start { <rift://symbol/rust/app/parser/parse> :usages ?n . ?n :of ?user ; :range/:start ?start }";
    assert_eq!(rows(&dataset, usages), vec![vec![MAIN, "16"]]);
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?from { <rift://symbol/rust/app/config/load> :renamedFrom ?from }"
        ),
        vec![vec![PARSE.to_owned()]]
    );
}

#[test]
fn test_graph_dataset_answers_history_and_revision_vocabulary() {
    let dataset = model(GraphLimits::default()).expect("model builds");
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?event ?s { ?s ?event ?r . ?r a :Commit, :Revision . VALUES ?event { :introducedIn :changedIn :removedIn } }"
        ),
        vec![
            vec!["urn:rift:vocabulary:changedIn".to_owned(), PARSE.to_owned()],
            vec![
                "urn:rift:vocabulary:introducedIn".to_owned(),
                MAIN.to_owned()
            ],
            vec!["urn:rift:vocabulary:removedIn".to_owned(), LOAD.to_owned()],
        ]
    );
    for query in [
        "SELECT ?other ?count { ?a :coChanges ?other . ?reifier rdf:reifies <<( ?a :coChanges ?other )>> ; :commitCount ?count }",
        "SELECT ?other ?count { ?a :coChanges ?other {| :commitCount ?count |} }",
    ] {
        assert_eq!(
            rows(&dataset, query),
            vec![vec![PARSE.to_owned(), "3".to_owned()]]
        );
    }
    assert_eq!(
        refusal(answer(&dataset, "ASK { ?node a rdf:Statement }")),
        errors::search::query_feature_refused::SLUG,
    );
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?tree ?release { ?tree :uses ?release . ?release a :Revision FILTER NOT EXISTS { ?release a :Commit } }"
        ),
        vec![vec![TREE.to_owned(), RELEASE.to_owned()]]
    );
    assert_eq!(
        answer(&dataset, "ASK { ?s :removedIn ?r }").ok(),
        Some(GraphAnswer::Boolean(true))
    );
    assert_eq!(
        answer(&dataset, "ASK { ?s :calls ?s }").ok(),
        Some(GraphAnswer::Boolean(false))
    );
}

#[test]
fn test_rdf12_triple_terms_preserve_nested_terms_and_literal_direction() {
    let dataset = GraphDataset::builder(GraphLimits::default()).build();
    let answer = answer(
        &dataset,
        r#"SELECT ?term {
            BIND(TRIPLE(<urn:inner>, <urn:p>, "value"@en--ltr) AS ?inner)
            BIND(TRIPLE(<urn:outer>, <urn:p>, ?inner) AS ?term)
        }"#,
    )
    .expect("SPARQL 1.2 constructs nested triple terms");
    let wire = rift_protocol::query::QueryAnswer::from(answer);
    let wire = serde_json::to_value(wire).expect("query answer serializes");
    assert_eq!(
        wire["bindings"][0]["term"],
        serde_json::json!({
            "type": "triple",
            "value": {
                "subject": {"type": "iri", "value": "urn:outer"},
                "predicate": {"type": "iri", "value": "urn:p"},
                "object": {
                    "type": "triple",
                    "value": {
                        "subject": {"type": "iri", "value": "urn:inner"},
                        "predicate": {"type": "iri", "value": "urn:p"},
                        "object": {"type": "language_literal", "value": "value", "language": "en", "direction": "ltr"}
                    }
                }
            }
        })
    );
}

#[test]
fn test_co_change_reifier_spends_one_triple_and_deduplicates() {
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    let (main, parse) = (
        symbol("rift://symbol/rust/app/main"),
        symbol("rift://symbol/rust/app/parser/parse"),
    );
    let fact = GraphFact::CoChange {
        symbol: &main,
        other: &parse,
        commit_count: 3,
    };
    dataset
        .insert(fact)
        .expect("two node types, edge, reifier and count fit");
    dataset
        .insert(fact)
        .expect("a repeated fact adds no triples");
    assert_eq!(dataset.build().triple_count(), 5);
}

#[test]
fn test_rdf12_triple_terms_spend_the_expression_bound() {
    let query =
        "SELECT ?term { BIND(TRIPLE(<urn:subject>, <urn:predicate>, <urn:object>) AS ?term) }";
    let expression_bound = GraphLimits::builder()
        .expression_bytes_max(25)
        .build()
        .expect("valid bound");
    let dataset = GraphDataset::builder(expression_bound).build();
    assert_eq!(
        refusal(answer(&dataset, query)),
        errors::search::query_answer_limit::SLUG
    );
}

#[test]
fn test_graph_dataset_construct_and_describe_preserve_rdf_terms() {
    let dataset = model(GraphLimits::default()).expect("model builds");
    let construct = format!(
        "CONSTRUCT {{ _:syntax_element :of ?callee ; rdfs:label 'callee'@en }} WHERE {{ <{MAIN}> :calls ?callee }} LIMIT 1"
    );
    let GraphAnswer::Graph(triples) = answer(&dataset, &construct).expect("construct answers")
    else {
        panic!("CONSTRUCT returns triples");
    };
    assert_eq!(triples.len(), 2);
    let subject = &triples[0].subject;
    assert!(subject.is_blank_node());
    assert!(triples.iter().all(|triple| &triple.subject == subject));
    assert!(triples.iter().any(|triple| {
        triple.predicate.as_str() == "urn:rift:vocabulary:of" && triple.object.is_named_node()
    }));
    assert!(triples.iter().any(|triple| {
        triple.predicate.as_str() == "http://www.w3.org/2000/01/rdf-schema#label"
            && matches!(&triple.object, oxrdf::Term::Literal(label)
                if label.value() == "callee" && label.language() == Some("en"))
    }));

    let describe = format!("DESCRIBE ?s WHERE {{ VALUES ?s {{ <{MAIN}> }} }}");
    let GraphAnswer::Graph(triples) = answer(&dataset, &describe).expect("describe answers") else {
        panic!("DESCRIBE returns triples");
    };
    assert!(triples.iter().any(|triple| {
        matches!(&triple.subject, oxrdf::NamedOrBlankNode::NamedNode(subject) if subject.as_str() == MAIN)
            && triple.predicate.as_str() == "urn:rift:vocabulary:calls"
            && matches!(&triple.object, oxrdf::Term::NamedNode(target) if target.as_str() == PARSE)
    }));
}

#[test]
fn package_namespace_link_has_one_edge_and_two_types() {
    use rift_protocol::identity::SymbolNamespace;

    let package = SymbolNamespace::Package {
        manager: "npm".into(),
        registry: (),
        name: "@types/node".into(),
    };
    let fact = GraphFact::PackageNamespace(&package);
    let mut accepted = GraphDataset::builder(GraphLimits::default());
    accepted.insert(fact).expect("package namespace link");
    accepted.insert(fact).expect("duplicate costs no triples");
    assert_eq!(accepted.build().triple_count(), 3);
}

#[test]
fn test_graph_dataset_refuses_identity_outside_its_form() {
    for case in [
        "rift://syntax_element/rust/x",
        "rift://symbol/",
        "not an iri",
    ] {
        assert_eq!(
            refusal(SymbolAddress::parse(case)),
            errors::core::symbol_fqdn_invalid::SLUG,
            "{case:?}"
        );
        assert!(serde_json::from_value::<SymbolAddress>(serde_json::json!(case)).is_err());
    }
    assert!(revision(COMMIT).is_commit() && !revision(RELEASE).is_commit());
    assert_eq!(revision(RELEASE).as_str(), RELEASE);
}

#[test]
fn graph_evaluation_spends_only_the_time_left_after_preparation() {
    let timeout = Duration::from_millis(20);
    let limits = GraphLimits::default()
        .with_evaluation_deadline(std::time::Instant::now() + timeout, timeout);
    let dataset = model(limits).expect("model builds");
    std::thread::sleep(timeout);
    assert_eq!(
        refusal(answer(&dataset, "ASK {}")),
        errors::search::query_deadline_exceeded::SLUG
    );
}

#[test]
fn test_graph_dataset_evaluate_refuses_past_deadline_and_on_cancellation() {
    let expired =
        GraphLimits::default().with_evaluation_deadline(std::time::Instant::now(), Duration::ZERO);
    let dataset = model(expired).expect("model builds");
    let reads = "SELECT ?s { ?s ?p ?o }";
    assert_eq!(
        refusal(answer(&dataset, reads)),
        errors::search::query_deadline_exceeded::SLUG
    );
    let no_reads = "SELECT ?x { BIND(1 AS ?x) }";
    assert_eq!(
        refusal(answer(&dataset, no_reads)),
        errors::search::query_deadline_exceeded::SLUG
    );

    let dataset = model(GraphLimits::default()).expect("model builds");
    let query = GraphQuery::parse(reads, dataset.limits()).expect("query parses");
    let cancellation = QueryCancellation::new();
    cancellation.cancel();
    assert!(cancellation.is_cancelled(), "{cancellation:?}");
    assert_eq!(
        refusal(dataset.evaluate(&query, &cancellation)),
        errors::search::query_cancelled::SLUG
    );
}

#[test]
fn test_graph_dataset_evaluate_reports_evaluation_failure() {
    let dataset = model(GraphLimits::default()).expect("model builds");
    let unknown = "SELECT ?x { BIND(<urn:rift:unknown>(1) AS ?x) }";
    assert_eq!(
        refusal(answer(&dataset, unknown)),
        errors::search::query_evaluation_failed::SLUG
    );
}

/// A dataset of `callers` symbols that all call one target.
fn fan_in(callers: usize, limits: GraphLimits) -> GraphDataset {
    let target = symbol("rift://symbol/rust/app/parser/parse");
    let mut graph = GraphDataset::builder(limits);
    for caller in 0..callers {
        let source = symbol(&format!("rift://symbol/rust/app/main{caller}"));
        let fact = GraphFact::Relation {
            source: &source,
            relation: SymbolRelation::Calls,
            target: &target,
        };
        graph.insert(fact).expect("the fan-in fits");
    }
    graph.build()
}

#[test]
fn test_graph_dataset_evaluate_timer_stops_join_between_reads() {
    let timeout = Duration::from_millis(50);
    let limits = GraphLimits::default()
        .with_evaluation_deadline(std::time::Instant::now() + timeout, timeout);
    let dataset = fan_in(60, limits);
    let joined =
        "SELECT (COUNT(*) AS ?n) { ?a :calls ?t . ?b :calls ?t . ?c :calls ?t . ?d :calls ?t }";
    let started = std::time::Instant::now();
    let error = answer(&dataset, joined).expect_err("13 million joined rows outlast 50 ms");
    let elapsed = started.elapsed();
    assert_eq!(
        error.slug(),
        errors::search::query_deadline_exceeded::SLUG,
        "{error}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "the timer cancels the join: elapsed={elapsed:?}"
    );
}

#[test]
fn test_graph_dataset_evaluate_refuses_string_past_expression_bound() {
    let limits = GraphLimits::builder()
        .expression_bytes_max(64)
        .build()
        .expect("nonzero");
    let dataset = GraphDataset::builder(limits).build();
    let doubling = "SELECT ?d { BIND(\"0123456789abcdef\" AS ?a) BIND(CONCAT(?a, ?a) AS ?b) BIND(CONCAT(?b, ?b) AS ?c) BIND(CONCAT(?c, ?c) AS ?d) }";
    let replace = "SELECT ?x { BIND(REPLACE(\"aaaa\", \"a\", \"bbbbbbbbbbbbbbbbbbbb\") AS ?x) }";
    let ucase = "SELECT ?x { BIND(UCASE(\"aaaaaaaaaaaaaaaaaaaaaaa\") AS ?x) }";
    let grouped = "SELECT (GROUP_CONCAT(?v) AS ?x) { VALUES ?v { \"0123456789\" \"0123456789\" \"0123456789\" \"0123456789\" \"0123456789\" \"0123456789\" } }";
    for text in [doubling, replace, ucase, grouped] {
        let error = answer(&dataset, text).expect_err("the computed string passes 64 bytes");
        assert_eq!(
            error.slug(),
            errors::search::query_answer_limit::SLUG,
            "{text}"
        );
        assert!(error.to_string().contains("expression bytes"), "{error}");
    }
    let fits = "SELECT ?x ?y { BIND(CONCAT(\"ab\", \"cd\") AS ?x) { SELECT (GROUP_CONCAT(DISTINCT ?v; SEPARATOR=\"|\") AS ?y) { VALUES ?v { \"\" \"b\" \"\" } } } }";
    assert_eq!(
        rows(&dataset, fits),
        vec![vec!["abcd".to_owned(), "|b".to_owned()]]
    );
}

fn structure_refusal(text: &str, limits: &GraphLimits) -> String {
    let error = GraphQuery::parse(text, limits).expect_err("the structure passes its bound");
    assert_eq!(
        error.slug(),
        errors::search::query_structure_limit::SLUG,
        "{error}"
    );
    error.to_string()
}

#[test]
fn anchored_usage_acquisition_selects_a_single_call_kind() {
    let limits = GraphLimits::default();
    let package = "rift://symbol/rust/demo#parse";
    for (anchor, constraint, expected) in [
        (PARSE, r#"?usage :kind "calls" ."#, EdgeKind::Calls),
        (
            PARSE,
            r#"?usage :kind "calls"^^xsd:string ."#,
            EdgeKind::Calls,
        ),
        (PARSE, r#"?usage :kind "calls"@en ."#, EdgeKind::References),
        (PARSE, "?usage :kind ?kind .", EdgeKind::References),
        (
            PARSE,
            r#"?usage :kind "calls", ?kind ."#,
            EdgeKind::References,
        ),
        (PARSE, "", EdgeKind::References),
        (package, r#"?usage :kind "calls" ."#, EdgeKind::Calls),
    ] {
        let text = format!(
            "SELECT ?start {{ <{anchor}> :usages ?usage . \
             ?usage :range/:start ?start . {constraint} }} LIMIT 1"
        );
        let query = acquired_query(&text, &limits).expect("usage query");
        let selection = query.adjacency_selection().expect("anchored usage plan");
        assert_eq!(selection.step(0).kind, expected, "{text}");
        assert_eq!(selection.step(0).direction, TraversalDirection::In);
        assert_eq!(selection.depth, Some(1));
        assert_eq!(
            super::dataset::symbol_iri(&selection.seed).expect("public address"),
            anchor
        );
        assert!(selection.occurrences.is_some());
    }
    let patterns = format!(r#"<{PARSE}> :usages ?usage . ?usage :kind "calls" ."#);
    let tight = GraphLimits::builder()
        .patterns_max(1)
        .build()
        .expect("nonzero");
    let capped = format!("SELECT ?usage {{ {patterns} }}");
    assert!(structure_refusal(&capped, &tight).contains("2 patterns"));
    let aggregate = format!("SELECT (COUNT(?usage) AS ?count) {{ {patterns} }}");
    let query = GraphQuery::parse(&aggregate, &limits).expect("aggregate usage query");
    assert!(query.adjacency_selection().is_some(), "{aggregate}");
}

#[test]
fn anchored_acquisition_keeps_row_expressions_and_refuses_graph_subqueries() {
    let limits = GraphLimits::default();
    let anchor = "<rift://symbol/python/fixture/beacon>";
    let rows_only = acquired_query(
        &format!(
            "SELECT (COUNT(?usage) AS ?n) {{ {anchor} :usages ?usage FILTER (ISBLANK(?usage)) }}"
        ),
        &limits,
    )
    .expect("anchored count");
    assert!(rows_only.adjacency_selection().is_some());

    let reads_other_facts = acquired_query(
        &format!(
            "ASK {{ {anchor} :usages ?usage FILTER NOT EXISTS {{ ?caller :references {anchor} }} }}"
        ),
        &limits,
    )
    .expect("correlated absence");
    assert!(reads_other_facts.adjacency_selection().is_none());
    assert!(reads_other_facts.semantic_inventory().is_some());
}

#[test]
fn test_graph_query_parse_survives_brackets_and_operators_at_their_bounds() {
    let limits = GraphLimits::default();
    let open = "(".repeat(limits.brackets_max() - 2);
    let close = ")".repeat(limits.brackets_max() - 2);
    let chain = "+1".repeat(limits.operators_max());
    let text = format!("SELECT ?x {{ BIND({open}1{chain}{close} AS ?x) }}");
    let dataset = GraphDataset::builder(limits).build();
    let expected = (limits.operators_max() + 1).to_string();
    assert_eq!(rows(&dataset, &text), vec![vec![expected]]);
    let deeper = format!("SELECT ?x {{ BIND(({open}1{close}) AS ?x) }}");
    assert!(structure_refusal(&deeper, &limits).contains("opening brackets"));
    let longer = format!("SELECT ?x {{ BIND(1{chain}+1 AS ?x) }}");
    assert!(structure_refusal(&longer, &limits).contains("operator characters"));
}

#[test]
fn test_graph_query_parse_counts_brackets_wherever_written() {
    let limits = GraphLimits::default();
    let (open, close) = ("(".repeat(5000), ")".repeat(5000));
    let shapes = [
        format!("ASK {{ FILTER(?a<{open}1{close}) }}"),
        format!("ASK {{ ?s :a\\( ?o FILTER({open}1{close}) }}"),
        format!("ASK {{ ?s <urn:a'b> ?o FILTER({open}1{close}) }}"),
        format!("ASK {{ ?s :a\\# ?o FILTER({open}1{close}) }}"),
        format!("ASK {{ FILTER(\"{close}\" = {open}1{close}) }}"),
    ];
    for text in &shapes {
        assert!(
            structure_refusal(text, &limits).contains("opening brackets"),
            "{text:.40}"
        );
    }
    let tight = GraphLimits::builder()
        .brackets_max(3)
        .build()
        .expect("nonzero");
    assert!(structure_refusal("ASK { FILTER(\"((\" = \"\") }", &tight).contains("4 opening"));
}

#[test]
fn test_graph_query_parse_counts_codepoint_escapes_as_their_characters() {
    let limits = GraphLimits::default();
    let (open, close) = (
        "\\u0028".repeat(limits.brackets_max()),
        "\\u0029".repeat(limits.brackets_max()),
    );
    let escaped = format!("SELECT ?x {{ BIND({open}1{close} AS ?x) }}");
    assert!(structure_refusal(&escaped, &limits).contains("opening brackets"));
    let chained = format!(
        "SELECT ?x {{ BIND(1{} AS ?x) }}",
        "\\u002b1".repeat(limits.operators_max() + 1)
    );
    assert!(structure_refusal(&chained, &limits).contains("operator characters"));
    let letters = "SELECT ?x { BIND(\"\\u00e9\\u0041\" AS ?x) }";
    assert!(
        GraphQuery::parse(letters, &limits).is_ok(),
        "escapes of other characters count nothing"
    );
}

#[test]
fn test_graph_query_parse_refuses_algebra_past_depth_bound() {
    let limits = GraphLimits::builder()
        .algebra_depth_max(8)
        .build()
        .expect("nonzero");
    let shallow = "SELECT ?x { BIND(1 + 1 AS ?x) }";
    assert!(
        GraphQuery::parse(shallow, &limits).is_ok(),
        "a shallow query fits"
    );
    let deep = format!("SELECT ?x {{ BIND(1{} AS ?x) }}", "+1".repeat(8));
    assert!(structure_refusal(&deep, &limits).contains("algebra levels"));
}

#[test]
fn test_graph_query_parse_refuses_patterns_past_planner_bound() {
    let limits = GraphLimits::builder()
        .patterns_max(2)
        .build()
        .expect("nonzero");
    let two = "SELECT * { ?a :calls ?b . ?b :calls ?c }";
    assert!(GraphQuery::parse(two, &limits).is_ok(), "two patterns fit");
    let three = "SELECT * { ?a :calls ?b . ?b :calls ?c FILTER EXISTS { ?c :kind ?k } }";
    assert!(structure_refusal(three, &limits).contains("3 patterns"));
}

#[test]
fn test_graph_dataset_evaluate_refuses_computed_strings_past_total_bound() {
    let limits = GraphLimits::builder()
        .computed_bytes_max(64)
        .build()
        .expect("nonzero");
    let dataset = GraphDataset::builder(limits).build();
    let rows_of_ten: Vec<String> = (0..10).map(|row| format!("\"{row:010}\"")).collect();
    let many = format!(
        "SELECT ?y {{ VALUES ?v {{ {} }} BIND(CONCAT(?v, ?v) AS ?y) }}",
        rows_of_ten.join(" ")
    );
    let error = answer(&dataset, &many).expect_err("ten values of twenty bytes pass 64 together");
    assert_eq!(error.slug(), errors::search::query_answer_limit::SLUG);
    assert!(
        error.to_string().contains("computed string bytes"),
        "{error}"
    );
    let few = format!(
        "SELECT ?y {{ VALUES ?v {{ {} }} BIND(CONCAT(?v, ?v) AS ?y) }}",
        rows_of_ten[..3].join(" ")
    );
    // The single resolution fits. Forcing the row plan also charges its
    // retained join rows, which cannot fit alongside those sixty bytes.
    let query = GraphQuery::parse(&few, dataset.limits()).expect("query");
    let answer = dataset
        .evaluate(&query, &QueryCancellation::new())
        .expect("three values of twenty bytes fit")
        .expect("one resolution");
    let GraphAnswer::Solutions(table) = &answer else {
        panic!("SELECT must return solutions");
    };
    assert_eq!(table.rows.len(), 3);
    let error = matches_by_row(&dataset, &query, &answer).expect_err("retained rows exceed 64");
    assert_eq!(error.slug(), errors::search::query_answer_limit::SLUG);
    assert!(
        error.to_string().contains("computed string bytes"),
        "{error}"
    );
}

#[test]
fn test_graph_query_parse_refuses_inline_rows_joining_past_input_bound() {
    let limits = GraphLimits::default();
    let block = |name: &str| {
        format!(
            "VALUES (?{name} ?t) {{ {} }}",
            (0..101)
                .map(|row| format!("({row} 0)"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let fits = format!("SELECT * {{ {} }}", block("a"));
    assert!(
        GraphQuery::parse(&fits, &limits).is_ok(),
        "101 inline rows fit"
    );
    let joined = format!("SELECT * {{ {} {} }}", block("a"), block("b"));
    let error =
        GraphQuery::parse(&joined, &limits).expect_err("10201 joined inline rows pass 10000");
    assert_eq!(error.slug(), errors::search::query_answer_limit::SLUG);
    assert!(error.to_string().contains("joined VALUES rows"), "{error}");
}

#[test]
fn normalized_query_text_preserves_literals_and_normalizes_syntax() -> Result<(), RiftError> {
    let limits = GraphLimits::default();
    for text in [
        "SELECT ?value { ?s :range [ :start ?value ] }",
        "CONSTRUCT { [] :name ?name } { ?s :name ?name }",
        "SELECT (COUNT(?s) AS ?count) { ?s a :Symbol }",
        "SELECT ?value { VALUES ?value { 'a  b' } }",
    ] {
        let first = GraphQuery::parse(text, &limits)?;
        let repeated = GraphQuery::parse(&format!("  {text}\n# page"), &limits)?;
        assert_eq!(
            first.normalized_text()?,
            repeated.normalized_text()?,
            "{text}"
        );
    }
    let first = GraphQuery::parse("SELECT ?v { VALUES ?v { 'a  b' } }", &limits)?;
    let changed = GraphQuery::parse("SELECT ?v { VALUES ?v { 'a b' } }", &limits)?;
    assert_ne!(first.normalized_text()?, changed.normalized_text()?);
    Ok(())
}

#[test]
fn semantic_inventory_requests_engine_types_and_heritage() {
    let limits = GraphLimits::default();
    for (predicate, selected) in [
        ("hasType", "types"),
        ("extends", "extends"),
        ("implements", "implements"),
    ] {
        for query in [
            format!("SELECT ?s ?t {{ ?s :{predicate} ?t }}"),
            format!("SELECT ?s ?t {{ ?s :{predicate}+ ?t }}"),
        ] {
            let parsed = GraphQuery::parse(&query, &limits).expect("query");
            let required = parsed.semantic_inventory().expect("inventory");
            let enabled = match selected {
                "types" => required.adjacency.type_uses,
                "extends" => required.adjacency.heritage.extends,
                _ => required.adjacency.heritage.implements,
            };
            assert!(enabled, "{query}: {required:?}");
        }
    }
}

/// A query reads the call uses alone while calls are its only edges and no pattern reaches a
/// symbol by its class, which the ends of every edge have. The algebra around the patterns
/// changes nothing about that.
#[test]
fn a_query_for_calls_alone_reads_no_other_kind_of_use() {
    let limits = GraphLimits::default();
    let calls: Option<&[EdgeKind]> = Some(&[EdgeKind::Calls]);
    let alone = [
        "SELECT ?a ?b { ?a :calls ?b } LIMIT 1000",
        "SELECT ?a ?b { ?a :calls+ ?b }",
        "SELECT ?a ?b { ?a ^:calls ?b }",
        "SELECT ?n ?m { ?a :calls ?b ; :name ?n . ?b :name ?m }",
        "SELECT ?a ?k { ?a :calls ?b; :kind ?k }",
        "SELECT ?a ?c { ?a :calls ?b OPTIONAL { ?b :calls ?c } }",
        "SELECT ?a ?b { { ?a :calls ?b } UNION { ?b :calls ?a } }",
        "SELECT ?a ?b { ?a :calls ?b { SELECT ?b { ?b :calls ?c } } }",
        "SELECT ?a { ?a :calls ?b FILTER NOT EXISTS { ?b :calls ?c } }",
        "SELECT ?b (COUNT(?a) AS ?n) { ?a :calls ?b } GROUP BY ?b",
    ];
    let every = [
        "SELECT ?a ?b { ?a :references ?b }",
        "SELECT ?a ?b { ?a :calls ?b . ?a :reads ?c }",
        "SELECT ?a ?b { ?a :calls ?b . ?c :contains ?a }",
        "SELECT ?a ?b { ?a :calls|:references ?b }",
        "SELECT ?a ?b { ?a :contains/:calls ?b }",
        "SELECT ?a ?c { ?a :calls ?b OPTIONAL { ?b :reads ?c } }",
        "SELECT ?a ?b { { ?a :calls ?b } UNION { ?a :contains ?b } }",
        "SELECT ?a ?b { ?a :calls ?b { SELECT ?a { ?a :writes ?c } } }",
        "SELECT ?a ?b { ?a :calls ?b MINUS { ?a :imports ?b } }",
        "SELECT ?a ?b { ?a :calls ?b FILTER NOT EXISTS { ?a :contains ?b } }",
        "SELECT ?a ?b { ?a a :Symbol; :calls ?b }",
        "SELECT ?a ?k { ?a a :Symbol; :kind ?k; :calls ?b }",
        "SELECT ?a ?b { ?a :calls ?b OPTIONAL { ?b a :Symbol; :kind 'class' } }",
        "SELECT ?a ?u { ?a :calls ?b . ?b :usages ?u }",
        "SELECT ?a ?b { ?e a :Edge; :from ?a . ?a :calls ?b }",
        "SELECT ?b ?d { ?use rdf:reifies <<( ?a :calls ?b )>>; :derivation ?d }",
    ];
    for (texts, expected) in [(&alone[..], calls), (&every[..], None)] {
        for text in texts {
            let query = GraphQuery::parse(text, &limits).expect("query parses");
            let required = query.semantic_inventory().expect("inventory");
            assert_eq!(required.edge_kinds(), expected, "{text}");
        }
    }
    // A pattern whose facts can't be told selects no inventory to read a part of.
    for text in [
        "SELECT ?a ?p ?b { ?a :calls ?b . ?a ?p ?c }",
        "SELECT ?a ?t { ?a :calls ?b . ?a a ?t }",
        "SELECT ?a ?b { ?a :calls* ?b }",
        "SELECT ?a ?b { ?a :calls? ?b }",
        "SELECT ?a ?b { ?a :calls ?c . ?c !:references ?b }",
        "SELECT ?a ?b { GRAPH ?g { ?a :calls ?b } }",
    ] {
        let query = GraphQuery::parse(text, &limits).expect("query parses");
        assert_eq!(query.semantic_inventory(), None, "{text}");
    }
}

/// The class adds nothing to a pattern that only a symbol can match, whichever property of
/// symbols it reads and wherever the algebra puts it.
#[test]
fn the_symbol_class_selects_the_same_facts_as_a_pattern_only_symbols_match() {
    let limits = GraphLimits::default();
    let symbol = VocabularyResource::Class(VocabularyClass::Symbol);
    let properties = VocabularyProperty::VARIANTS
        .iter()
        .filter(|property| property.definition().subjects.contains(&symbol));
    for property in properties {
        for shape in [
            "SELECT * { ^?s :name 'hub'; <P> ?o }".to_owned(),
            "SELECT * { ^?s :name ?n; <P> ?o; :kind ?k; :language ?l }".to_owned(),
            "SELECT * { ^?s :name 'hub' OPTIONAL { ?s <P> ?o } }".to_owned(),
            "SELECT * { ^?s :name 'hub' FILTER EXISTS { ?s <P> ?o } }".to_owned(),
            "SELECT * { ^?s :name 'hub' MINUS { ?s <P> ?o } }".to_owned(),
            "SELECT * { { ^?s :name 'hub'; <P> ?o } UNION { ^?s <P> ?o; :name 'spare' } }"
                .to_owned(),
            "SELECT * { ^?s :name 'hub' { SELECT ?s ?o { ?s <P> ?o } } }".to_owned(),
            "SELECT * { ?s :name 'hub' { ?s :revision ?r OPTIONAL { ^?s <P> ?o } } }".to_owned(),
            "SELECT * { ?s :name 'hub' { ?s :revision ?r MINUS { ^?s <P> ?o } } }".to_owned(),
            "SELECT * { ?s :name 'hub' { ?s :revision ?r FILTER EXISTS { ^?s <P> ?o } } }"
                .to_owned(),
            // With a constant subject, two free objects would form a cartesian product.
            format!("SELECT * {{ ^<{PARSE}> <P> ?o; :kind 'function' }}"),
            format!("SELECT * {{ VALUES ?s {{ <{PARSE}> }} ^?s <P> ?o; :kind ?k }}"),
        ] {
            let read = |class: bool| {
                let mut text = String::new();
                for part in shape.split('^') {
                    let subject = part.split(' ').next().unwrap_or_default();
                    if class && (subject == "?s" || subject.ends_with('>')) {
                        text.extend([subject, " a :Symbol . "]);
                    }
                    text.push_str(part);
                }
                let text = text.replace("<P>", &property.iri().to_string());
                let query = GraphQuery::parse(&text, &limits).expect("query parses");
                let inventory = query
                    .semantic_inventory()
                    .map(|required| SemanticInventory {
                        symbol_class: false,
                        ..required
                    });
                let selected = format!(
                    "{inventory:?} {:?} {:?} {:?} {:?}",
                    query.symbol_selection(),
                    query.history_selection(),
                    query.adjacency_selection(),
                    query.constant_names(),
                );
                (text, selected)
            };
            let ((text, without), (_, with)) = (read(false), read(true));
            assert_eq!(without, with, "{text}");
        }
    }
}

/// Queries with the names that select the symbols they read. `None` is a query that reads
/// symbols of any name.
const STATED_NAMES: &[(&str, Option<&[&str]>)] = &[
    (
        "SELECT * { VALUES ?n { 'a' 'b' } ?s a :Symbol; :name ?n }",
        Some(&["a", "b"]),
    ),
    (
        "SELECT * { ?s a :Symbol; :name ?n FILTER (?n IN ('a', 'b')) }",
        Some(&["a", "b"]),
    ),
    (
        "SELECT * { ?s a :Symbol; :name ?n FILTER (?n = 'a' || 'b' = ?n) }",
        Some(&["a", "b"]),
    ),
    (
        "SELECT * { ?s :name ?n; :kind ?k FILTER (?n = 'a' && ?k = 'function') }",
        Some(&["a"]),
    ),
    (
        "SELECT * { BIND('a' AS ?n) ?s :name ?n; :kind ?k }",
        Some(&["a"]),
    ),
    (
        "SELECT * { VALUES ?n { 'a' 'b' } ?s :name ?n OPTIONAL { ?s :kind ?k } }",
        Some(&["a", "b"]),
    ),
    (
        "SELECT * { ?s :name 'a' FILTER EXISTS { ?s :kind 'function' } }",
        Some(&["a"]),
    ),
    (
        "SELECT * { { ?s :name 'a'; :kind ?k } UNION { ?s :name 'b' } }",
        Some(&["a", "b"]),
    ),
    (
        "SELECT * { ?s :name 'a' { ?s :revision ?r OPTIONAL { ?s :kind ?k } } }",
        Some(&["a"]),
    ),
    (
        "SELECT * { ?s :name ?n OPTIONAL { ?s :kind ?k } FILTER (?n = 'a') }",
        Some(&["a"]),
    ),
    // The `BIND` in the `EXISTS` takes a symbol of another name.
    (
        "SELECT * { ?s :name 'a' FILTER EXISTS { \
         BIND(<rift://symbol/rust/app/b> AS ?s) FILTER EXISTS { ?s :kind ?k } } }",
        None,
    ),
    // The condition holds of the name that the `BIND` replaces.
    (
        "SELECT * { VALUES ?n { 'a' } FILTER EXISTS { { FILTER (?n = 'a') } \
         BIND(CONCAT('b', 'c') AS ?n) FILTER EXISTS { ?t :name ?n; :kind 'function' } } }",
        None,
    ),
    (
        "SELECT * { VALUES ?n { 'a' } FILTER EXISTS { { FILTER (?n = 'a') } \
         BIND('b' AS ?n) FILTER EXISTS { ?t :name ?n; :kind 'function' } } }",
        Some(&["b"]),
    ),
    // `GRAPH` answers only when the graph has a fact, of any symbol.
    (
        "SELECT * { GRAPH <urn:rift:graph:local> {} FILTER NOT EXISTS { ?s :name 'a' } }",
        None,
    ),
    // The first `OPTIONAL` can leave the name open, and the second then binds any.
    (
        "SELECT * { VALUES ?n { 'a' } { ?s :name 'b' OPTIONAL { ?s :name ?n; :kind 'class' } \
         OPTIONAL { ?t :name ?n } } }",
        None,
    ),
    ("SELECT * { ?s :name ?n FILTER (?n != 'a') }", None),
    (
        "SELECT * { ?s :name ?n; :kind ?k FILTER (?n = 'a' || ?k = 'class') }",
        None,
    ),
    ("SELECT * { ?s :name ?n FILTER (?n IN ('a', ?k)) }", None),
    ("SELECT * { ?s :name ?n FILTER (!(?n = 'a')) }", None),
    ("SELECT * { VALUES ?n { 'a' UNDEF } ?s :name ?n }", None),
    // Literals that are no plain string.
    ("SELECT * { ?s :name ?n FILTER (?n = 'a'@en) }", None),
    ("SELECT * { ?s :name ?n FILTER (?n IN ('a', 5)) }", None),
    ("SELECT * { VALUES ?n { 'a' 'b'@en } ?s :name ?n }", None),
    ("SELECT * { BIND(5 AS ?n) ?s :name ?n }", None),
    // Functions around the name, and conditions that hold for other names too.
    ("SELECT * { ?s :name ?n FILTER (STR(?n) = 'a') }", None),
    ("SELECT * { ?s :name ?n FILTER (LCASE(?n) = 'a') }", None),
    (
        "SELECT * { ?s :name ?n FILTER (IF(?n = 'a', true, true)) }",
        None,
    ),
    (
        "SELECT * { ?s :name ?n FILTER (COALESCE(?n = 'a', true)) }",
        None,
    ),
    // One branch leaves the name open.
    (
        "SELECT * { { ?s :name 'a' } UNION { ?s a :Symbol; :kind 'class' } }",
        None,
    ),
    (
        "SELECT * { ?s :name ?n { VALUES ?n { 'a' } } UNION { ?s a :Symbol; :kind 'class' } }",
        None,
    ),
    (
        "SELECT * { { ?s :name ?n } UNION { ?s a :Symbol; :kind ?k } VALUES ?n { 'a' } }",
        None,
    ),
    // A copy of the name that an `OPTIONAL` can leave unbound.
    (
        "SELECT * { ?s a :Symbol OPTIONAL { ?s :name ?n } BIND(?n AS ?m) FILTER (?m = 'a') }",
        None,
    ),
    (
        "SELECT * { ?s a :Symbol; :kind ?k OPTIONAL { ?s :name ?n } VALUES ?n { 'a' } }",
        None,
    ),
    (
        "SELECT * { ?s a :Symbol; :kind ?k MINUS { ?s :name 'a' } }",
        None,
    ),
    // The first symbol of the slice can have another name.
    (
        "SELECT * { VALUES ?n { 'a' } { SELECT ?s ?n { ?s :name ?n } LIMIT 1 } }",
        None,
    ),
    // The pattern of the `OPTIONAL` keeps a symbol of any name from staying unmatched.
    (
        "SELECT * { ?s a :Symbol OPTIONAL { ?s :name ?n } FILTER (?n = 'a') }",
        None,
    ),
];

/// Names a query states select the symbols it reads, wherever it states them.
#[test]
fn stated_names_select_the_symbols_of_a_query() {
    let limits = GraphLimits::default();
    for &(text, expected) in STATED_NAMES {
        let query = GraphQuery::parse(text, &limits).expect("query parses");
        let names = match query.symbol_selection() {
            Some(SymbolSelection::AnyNamed(names)) => {
                Some(names.iter().map(String::as_str).collect::<Vec<_>>())
            }
            Some(SymbolSelection::All) => None,
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(names.as_deref(), expected, "{text}");
    }
}

/// `:kind` describes more than symbols. A pattern that reads it is served where every solution
/// has a symbol as its subject, and refused by name where another resource could match.
#[test]
fn a_shared_property_is_read_of_symbols_alone() {
    let limits = GraphLimits::default();
    for text in [
        "SELECT ?k { ?s :calls ?t . ?t :kind ?k }".to_owned(),
        "SELECT ?k { ?s :calls+ ?t . ?t :kind ?k }".to_owned(),
        "SELECT ?k { ?use rdf:reifies <<( ?s :calls ?t )>> . ?t :kind ?k }".to_owned(),
        "SELECT ?k { ?u a :Occurrence; :of ?s . ?s :kind ?k }".to_owned(),
        format!("SELECT ?k {{ VALUES ?s {{ <{PARSE}> }} ?s :kind ?k }}"),
        format!("SELECT ?k {{ BIND(<{PARSE}> AS ?s) ?s :kind ?k }}"),
        "SELECT ?k { SERVICE :search { ?h :query 'a'; :target 'symbol'; :symbol ?s } ?s :kind ?k }"
            .to_owned(),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        let served = query.semantic_inventory().is_some() || query.symbol_selection().is_some();
        assert!(served, "{text}: {}", query.unserved());
    }
    let kind = "`:kind` of `?s`, which can be more than a symbol; add its class, such as \
                `?s a :Symbol`";
    for (text, unserved) in [
        ("SELECT ?k { ?s :kind ?k }", kind),
        ("SELECT ?k { { ?s :name 'a' } UNION { ?s :kind ?k } }", kind),
        // Without a callee, the second pattern matches every resource that has a kind.
        (
            "SELECT ?k { ?a :name 'a' OPTIONAL { ?a :calls ?s } OPTIONAL { ?s :kind ?k } }",
            kind,
        ),
        // The first row can describe a syntax element.
        (
            "SELECT ?k { ?s :name 'a' { SELECT ?s ?k { ?s :kind ?k } LIMIT 1 } }",
            kind,
        ),
        ("SELECT ?s { ?s :nam 'a' }", "the unknown property `:nam`"),
        (
            "SELECT ?s { ?s a :Function }",
            "the unknown class `:Function`",
        ),
        (
            "SELECT ?f ?t { ?f ?k ?t }",
            "a variable as the property, `?k`; write the property, such as `:calls`",
        ),
        (
            "SELECT ?f ?t { VALUES ?k { :calls :references } ?f ?k ?t }",
            "a variable as the property, `?k`; write the property, such as `:calls`",
        ),
        (
            "SELECT ?c { ?s :name 'a'; a ?c }",
            "a variable as the class of `?s`; write the class, such as `:Symbol`",
        ),
        (
            "SELECT ?s { ?s :renamedFrom ?t }",
            "`:renamedFrom` in this combination of patterns",
        ),
    ] {
        let query = GraphQuery::parse(text, &limits).expect("query parses");
        assert_eq!(query.semantic_inventory(), None, "{text}");
        assert_eq!(query.symbol_selection(), None, "{text}");
        assert_eq!(query.unserved(), unserved, "{text}");
    }
}

#[test]
fn a_refused_query_is_repeated_in_part_when_it_is_long() {
    let limits = GraphLimits::default();
    let long = "a".repeat(1_000);
    let (word, link) = (&long[..200], format!("<urn:{}...", &long[..195]));
    for (text, unserved) in [
        (
            format!("SELECT ?s {{ ?s :{long} 'a' }}"),
            format!("the unknown property `:{word}...`"),
        ),
        (
            format!("SELECT ?s {{ ?s <urn:{long}> 'a' }}"),
            format!("the unknown property `{link}`"),
        ),
        (
            format!("SELECT ?s {{ ?s a :{long} }}"),
            format!("the unknown class `:{word}...`"),
        ),
        (
            format!("SELECT ?s {{ ?s a <urn:{long}> }}"),
            format!("the unknown class `{link}`"),
        ),
        (
            format!("SELECT ?t {{ ?s ?{long} ?t }}"),
            format!(
                "a variable as the property, `?{}...`; write the property, such as `:calls`",
                &long[..199]
            ),
        ),
        (
            format!("SELECT ?k {{ <urn:{long}> :kind ?k }}"),
            format!(
                "`:kind` of `{link}`, which can be more than a symbol; add its class, such as \
                 `{link} a :Symbol`"
            ),
        ),
        (
            format!("SELECT ?t {{ ?s :{long}+ ?t }}"),
            format!("`:{word}...` in a property path"),
        ),
        (
            format!("SELECT ?s {{ GRAPH <urn:{long}> {{ ?s :name 'a' }} }}"),
            format!("GRAPH {link}"),
        ),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        assert_eq!(query.unserved(), unserved, "{text}");
    }
    let service = format!("SELECT ?s {{ SERVICE <urn:{long}> {{ ?s :name 'a' }} }}");
    let error = GraphQuery::parse(&service, &limits).expect_err("no such service");
    let shown = format!("SERVICE {link}");
    assert!(error.message().contains(&shown), "{error}");
    assert!(error.message().len() < 300, "{error}");
    for input in [
        format!(":target '{long}'"),
        format!(":include '[\"{long}\"]'^^rdf:JSON"),
    ] {
        let search = format!("SELECT ?h {{ SERVICE :search {{ ?h :query 'a'; {input} }} }}");
        let error = GraphQuery::parse(&search, &limits).expect_err("no such value");
        assert!(error.message().ends_with("aaa..."), "{error}");
        assert!(error.message().len() < 300, "{error}");
    }
}

/// What the query shows of a symbol holds in a nested `OPTIONAL`, `MINUS` and `EXISTS`, as long
/// as the pattern beside these always binds the variable.
#[test]
fn a_nested_pattern_knows_the_symbols_of_the_query_around_it() {
    let limits = GraphLimits::default();
    for nested in [
        "{ ?s :revision ?r OPTIONAL { ?s :kind ?k } }",
        "{ ?s :revision ?r OPTIONAL { ?s :revision ?q OPTIONAL { ?s :kind ?k } } }",
        "{ ?s :revision ?r OPTIONAL { ?s :revision ?q FILTER EXISTS { ?s :kind ?k } } }",
        "{ ?s :revision ?r MINUS { ?s :kind 'class' } }",
        "{ ?s :revision ?r FILTER EXISTS { ?s :kind 'class' } }",
        "{ ?s :revision ?r FILTER NOT EXISTS { ?s :kind 'class' } }",
        "{ ?s :revision ?r BIND(EXISTS { ?s :kind 'class' } AS ?c) }",
        "{ { ?s :revision ?r } UNION { ?s :language ?l } OPTIONAL { ?s :kind ?k } }",
        "FILTER EXISTS { BIND(<rift://symbol/rust/app/spare> AS ?s) FILTER EXISTS { ?s :kind ?k } }",
        "{ SELECT ?s (COUNT(?k) AS ?n) { ?s :revision ?r OPTIONAL { ?s :kind ?k } } GROUP BY ?s }",
    ] {
        let text = format!("SELECT * {{ ?s :name 'hub' {nested} }}");
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        let served = query.semantic_inventory().is_some() || query.symbol_selection().is_some();
        assert!(served, "{text}: {}", query.unserved());
    }
    let unserved = "`:kind` of `?s`, which can be more than a symbol; add its class, such as \
                    `?s a :Symbol`";
    for text in [
        // The right side alone shows a symbol: the left side also has solutions without it.
        "SELECT * { ?s :kind ?k OPTIONAL { ?s :name 'hub' } }".to_owned(),
        "SELECT * { ?s :kind ?k MINUS { ?s :name 'hub' } }".to_owned(),
        // The pattern beside the last one can leave the variable unbound.
        "SELECT * { ?s :name 'hub' { ?a :name 'spare' OPTIONAL { ?a :calls ?s } \
         OPTIONAL { ?s :kind ?k } } }"
            .to_owned(),
        format!(
            "SELECT * {{ ?s :name 'hub' {{ VALUES ?s {{ <{PARSE}> UNDEF }} \
             OPTIONAL {{ ?s :kind ?k }} }} }}"
        ),
        // `EXISTS` starts from a symbol, and the `BIND` in it takes another resource.
        "SELECT * { ?s :name 'hub' \
         FILTER EXISTS { BIND(<urn:other> AS ?s) FILTER EXISTS { ?s :kind ?k } } }"
            .to_owned(),
        "SELECT * { ?s :name 'hub' FILTER EXISTS { { BIND(<urn:other> AS ?s) } ?s :kind ?k } }"
            .to_owned(),
        // The one row of the slice can describe another resource.
        "SELECT * { ?s :name 'hub' \
         { SELECT ?s ?k { ?s :revision ?r OPTIONAL { ?s :kind ?k } } LIMIT 1 } }"
            .to_owned(),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        assert_eq!(query.semantic_inventory(), None, "{text}");
        assert_eq!(query.symbol_selection(), None, "{text}");
        assert_eq!(query.unserved(), unserved, "{text}");
    }
}

/// Under a package, the facts of one symbol and its outgoing edges come from the release. A
/// list, an incoming edge, the local graph and the package names also read the project.
#[test]
fn a_query_under_a_package_reads_the_release_alone_from_one_symbol_outwards() {
    let limits = GraphLimits::default();
    for text in [
        "SELECT ?s { SERVICE :search { ?h :query 'a'; :target 'symbol'; :symbol ?s } }".to_owned(),
        format!("DESCRIBE <{PARSE}>"),
        format!("SELECT ?name {{ <{PARSE}> :name ?name }}"),
        format!("SELECT ?kind {{ ?part a :SyntaxElement; :of <{PARSE}>; :kind ?kind }}"),
        format!("SELECT ?to {{ <{PARSE}> :calls ?to }}"),
        format!("SELECT ?to {{ <{PARSE}> :calls+ ?to }}"),
        format!("SELECT ?to {{ <{PARSE}> :contains/:calls ?to }}"),
        format!("SELECT ?name {{ <{PARSE}> :calls ?to . ?to :name ?name }}"),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        assert!(query.reads_release_alone(), "{text}");
    }
    for text in [
        "SELECT ?symbol { ?symbol a :Symbol }".to_owned(),
        "SELECT ?symbol { ?symbol :name 'parse' }".to_owned(),
        "SELECT ?from ?to { ?from :calls ?to }".to_owned(),
        "SELECT ?from ?to { ?from :calls+ ?to }".to_owned(),
        "SELECT ?package { ?package a :Namespace }".to_owned(),
        format!("SELECT ?from {{ ?from :calls <{PARSE}> }}"),
        format!("SELECT ?from {{ <{PARSE}> ^:calls ?from }}"),
        format!("SELECT ?to {{ <{PARSE}> :contains/^:calls ?to }}"),
        format!("SELECT ?usage {{ <{PARSE}> :usages ?usage }}"),
        format!("SELECT ?to {{ GRAPH <urn:rift:graph:local> {{ <{PARSE}> :calls ?to }} }}"),
        format!("SELECT ?to {{ <{PARSE}> :calls ?to FILTER NOT EXISTS {{ ?to :calls ?next }} }}"),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        assert!(!query.reads_release_alone(), "{text}");
    }
}

/// One described symbol is read by itself, unless the query names the local graph: that query
/// reads the project, also under a package in its context.
#[test]
fn a_describe_of_one_symbol_selects_it_unless_it_names_the_local_graph() {
    let limits = GraphLimits::default();
    for (text, expected) in [
        (
            format!("DESCRIBE <{PARSE}>"),
            SymbolSelection::Identified(PARSE),
        ),
        (
            format!("DESCRIBE <{PARSE}> FROM <urn:rift:graph:local>"),
            SymbolSelection::All,
        ),
    ] {
        let query = GraphQuery::parse(&text, &limits).expect("query parses");
        assert_eq!(query.symbol_selection(), Some(expected), "{text}");
    }
}

#[test]
fn constant_names_select_a_query_that_reads_no_other_symbol() {
    let limits = GraphLimits::default();
    for (text, expected) in [
        (
            "SELECT ?a { ?a :calls ?b . ?b :name 'load' }",
            Some(vec!["load"]),
        ),
        (
            "SELECT ?a { ?a a :Symbol; :name 'main'; :kind ?kind; :language ?language; :calls ?b OPTIONAL { ?b :references ?c . ?c :name 'load' } }",
            Some(vec!["load", "main"]),
        ),
        (
            "SELECT ?a { { ?a :calls ?b . ?b :name 'load' } UNION { ?a :extends ?b . ?a :name 'main' } MINUS { ?a :imports ?c; :name 'main' } FILTER (?a != ?b) } ORDER BY ?a LIMIT 2",
            Some(vec!["load", "main"]),
        ),
        // The name belongs to another pattern than the edge.
        (
            "SELECT ?a { ?a :calls ?b OPTIONAL { ?b :references ?c; :name 'load' } }",
            None,
        ),
        // The other end of an edge of a named symbol shows its facts, in both directions.
        (
            "SELECT ?n { ?a a :Symbol; :calls ?b; :name ?n; :kind ?k; :language ?l; :revision ?r . ?b :name 'load' }",
            Some(vec!["load"]),
        ),
        (
            "SELECT ?n { ?a :name 'main'; :calls ?b . ?b :name ?n }",
            Some(vec!["main"]),
        ),
        // That end is reached in another pattern than the one that reads its name.
        (
            "SELECT ?n { ?a :calls ?b . ?b :name 'load' OPTIONAL { ?a :name ?n } }",
            None,
        ),
        // One edge further.
        (
            "SELECT ?n { ?a :calls ?b . ?b :calls ?c; :name ?n . ?c :name 'load' }",
            None,
        ),
        (
            "SELECT ?a { ?a :calls ?b . ?b :name ?n FILTER (?n = 'load') }",
            None,
        ),
        (
            "SELECT ?c { ?a :name 'main'; :calls ?b . ?b :calls ?c }",
            None,
        ),
        ("SELECT ?b { ?a :name 'main'; :calls+ ?b }", None),
        ("SELECT ?u { ?a :name 'main'; :usages ?u }", None),
        (
            "SELECT ?a { ?a :calls ?b . ?b :name 'load' FILTER NOT EXISTS { ?a :references ?c . ?c :name 'main' } }",
            None,
        ),
        (
            "SELECT ?a FROM <urn:rift:graph:local> { ?a :calls ?b . ?b :name 'load' }",
            None,
        ),
    ] {
        let query = GraphQuery::parse(text, &limits).expect("query parses");
        assert!(query.semantic_inventory().is_some(), "{text}");
        let names = query
            .constant_names()
            .map(|names| names.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(names, expected, "{text}");
    }
}

#[test]
fn history_queries_select_their_symbols_and_revision_facts() {
    let limits = GraphLimits::default();
    let id = "rift://symbol/rust/app/beacon";
    for predicate in ["introducedIn", "changedIn", "removedIn"] {
        let text =
            format!("SELECT ?revision {{ <{id}> :{predicate} ?revision . ?revision a :Revision }}");
        let query = GraphQuery::parse(&text, &limits).expect("history query parses");
        assert_eq!(
            query.history_selection(),
            Some(SymbolSelection::Identified(id))
        );
        let text =
            format!("SELECT ?revision {{ ?symbol :{predicate} ?revision . ?revision a :Commit }}");
        let query = GraphQuery::parse(&text, &limits).expect("history inventory parses");
        assert_eq!(query.history_selection(), Some(SymbolSelection::All));
    }
    let query = GraphQuery::parse(
        "SELECT ?symbol { ?symbol a :Symbol; :name 'beacon'; :kind 'function'; :language 'rust'; :introducedIn ?revision }",
        &limits,
    )
    .expect("named history parses");
    assert_eq!(
        query.history_selection(),
        Some(SymbolSelection::Named("beacon"))
    );
    let query = GraphQuery::parse(
        "ASK { ?symbol :name 'beacon' FILTER NOT EXISTS { ?symbol :removedIn ?revision } }",
        &limits,
    )
    .expect("history absence parses");
    assert_eq!(query.history_selection(), Some(SymbolSelection::All));
    let query = GraphQuery::parse(
        "SELECT ?symbol { ?symbol :introducedIn ?revision; :calls ?callee }",
        &limits,
    )
    .expect("mixed facts parse");
    assert_eq!(query.history_selection(), None);
    let text = format!("SELECT ?other {{ <{id}> :coChanges ?other }}");
    let query = GraphQuery::parse(&text, &limits).expect("co-change query parses");
    assert_eq!(
        query.history_selection(),
        Some(SymbolSelection::Identified(id))
    );
    let query = GraphQuery::parse(
        "SELECT ?other ?count { ?symbol :name 'beacon'; :coChanges ?other {| :commitCount ?count |} }",
        &limits,
    )
    .expect("annotated co-change query parses");
    assert_eq!(query.history_selection(), Some(SymbolSelection::All));
}

#[test]
fn history_projection_preserves_commit_and_release_events() {
    use rift_protocol::read::{
        CommitAuthor, HistoryCommit, HistoryEdge, ProjectPath, SymbolHistory,
    };
    use rift_protocol::revision::Revision;

    let commit = HistoryCommit {
        revision: Revision::parse("0123456789abcdef0123456789abcdef01234567")
            .expect("commit revision"),
        path: ProjectPath("lib.rs".to_owned()),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        summary: None,
        author: CommitAuthor {
            name: "Fixture".to_owned(),
            email: "fixture@example.com".to_owned(),
        },
    };
    let release = Revision::parse("pkg:cargo/demo@1.0.0").expect("release revision");
    let history = SymbolHistory {
        symbol: symbol("rift://symbol/rust/app/main"),
        edges: vec![
            HistoryEdge::IntroducedIn {
                commit: commit.clone(),
            },
            HistoryEdge::ChangedIn {
                commit: commit.clone(),
            },
            HistoryEdge::RemovedIn { commit },
            HistoryEdge::CoChanges {
                symbol: symbol(PARSE),
                commits: 2,
            },
        ],
    };
    let released = SymbolHistory {
        symbol: symbol("rift://symbol/rust/demo#main"),
        edges: vec![
            HistoryEdge::IntroducedInRelease {
                revision: release.clone(),
            },
            HistoryEdge::ChangedInRelease {
                revision: release.clone(),
            },
            HistoryEdge::RemovedInRelease { revision: release },
        ],
    };
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    dataset.insert_history(&history).expect("history projects");
    dataset
        .insert_history(&released)
        .expect("release history projects");
    let dataset = dataset.build();
    for predicate in ["introducedIn", "changedIn", "removedIn"] {
        let text = format!(
            "SELECT ?revision {{ ?symbol :{predicate} ?revision . ?revision a :Revision }}"
        );
        assert_eq!(rows(&dataset, &text), vec![vec![COMMIT], vec![RELEASE]]);
    }
    assert_eq!(
        rows(&dataset, "SELECT ?revision { ?revision a :Commit }"),
        vec![vec![COMMIT]]
    );
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?symbol ?other ?count { ?symbol :coChanges ?other {| :commitCount ?count |} }"
        ),
        vec![vec![MAIN.to_owned(), PARSE.to_owned(), "2".to_owned()]]
    );
}

#[test]
fn syntax_selection_keeps_optional_parent_indexes_with_the_selected_owner() {
    let id = "rift://symbol/rust/demo#beacon";
    let base = format!("?element a :SyntaxElement; :of <{id}>; :index ?index; :source ?source .");
    for optional in ["", "OPTIONAL { ?element :parent/:index ?parent }"] {
        let query = GraphQuery::parse(
            &format!("SELECT * {{ {base} {optional} }}"),
            &GraphLimits::default(),
        )
        .expect("syntax query");
        let selection = query.syntax_element_selection().expect("selected syntax");
        assert_eq!(selection.symbols, SymbolSelection::Identified(id));
        assert!(selection.source);
    }
    for optional in [
        "OPTIONAL { ?other :parent/:index ?parent }",
        "OPTIONAL { ?element :calls/:index ?parent }",
        "OPTIONAL { ?element :parent/:name ?parent }",
        "OPTIONAL { ?element :parent/:index ?parent FILTER(?parent = 0) }",
        "OPTIONAL { ?element :name ?parent }",
    ] {
        match GraphQuery::parse(
            &format!("SELECT * {{ {base} {optional} }}"),
            &GraphLimits::default(),
        ) {
            Ok(query) => assert!(query.syntax_element_selection().is_none(), "{optional}"),
            Err(error) => assert_eq!(
                error.slug().as_str(),
                "rift.search.query_feature_refused",
                "{optional}"
            ),
        }
    }
}

/// A source read for `lamp` at bytes 4..8 of a file: the declaration's item element and one
/// nested element, numbered in the file's pre-order.
fn lamp_read(text: &str) -> rift_protocol::source_bytes::SourceRead {
    let element = |index: u64, parent: Option<u64>, kind: &str, start: u64, end: u64| {
        serde_json::json!({
            "unit": "rift://source?namespace=local&path=lib.rs",
            "contribution": "rift://source?namespace=local&path=lib.rs#4-8",
            "index": index, "parent": parent, "kind": kind, "language": "rust",
            "range": {"start": start, "end": end},
        })
    };
    serde_json::from_value(serde_json::json!({
        "contents": [{
            "uri": "rift://source?namespace=local&path=lib.rs#4-8",
            "mimeType": "text/plain",
            "text": text,
        }],
        "syntax": [
            element(12, None, "function_item", 4, 8),
            element(15, Some(12), "identifier", 5, 7),
        ],
    }))
    .expect("source read fixture")
}

#[test]
fn contribution_syntax_renumbers_parents_from_the_item_and_slices_read_bytes()
-> Result<(), RiftError> {
    let lamp = symbol(MAIN);
    let unit = SourceAddress::local_file("lib.rs").expect("local file");
    let span = TextRange { start: 4, end: 8 };
    let location = SyntaxLocation {
        unit: &unit,
        range: &span,
    };
    let mut builder = GraphDataset::builder(GraphLimits::default());
    builder.insert_contribution_syntax(
        &lamp,
        &revision(TREE),
        location,
        &lamp_read("lamp"),
        true,
    )?;
    let dataset = builder.build();
    assert_eq!(
        rows(
            &dataset,
            "SELECT ?index ?kind ?parent ?source { ?n a :SyntaxElement ; :index ?index ; :kind ?kind ; :source ?source OPTIONAL { ?n :parent/:index ?parent } } ORDER BY ?index"
        ),
        vec![
            vec!["0", "function_item", "unbound", "lamp"],
            vec!["1", "identifier", "0", "am"],
        ]
    );

    for (text, nested) in [("灯a", 2_usize), ("lam", 2), ("lamp", 1)] {
        let mut read = lamp_read(text);
        if let Some(syntax) = read.syntax.as_mut() {
            syntax.truncate(nested);
            if nested == 1 {
                syntax.remove(0);
            }
        }
        let refused = GraphDataset::builder(GraphLimits::default())
            .insert_contribution_syntax(&lamp, &revision(TREE), location, &read, true)
            .expect_err("bytes or item the read does not hold");
        assert_eq!(
            refused.slug(),
            errors::server::search_coverage_unavailable::SLUG
        );
    }
    let mut unparsed = lamp_read("lamp");
    unparsed.syntax = None;
    assert!(
        GraphDataset::builder(GraphLimits::default())
            .insert_contribution_syntax(&lamp, &revision(TREE), location, &unparsed, false)
            .is_err()
    );
    Ok(())
}

#[test]
fn address_lists_must_cover_every_symbol_pattern() -> Result<(), RiftError> {
    let limits = GraphLimits::default();
    let addresses = std::collections::BTreeSet::from([PARSE.to_owned(), LOAD.to_owned()]);
    for pattern in [
        format!("VALUES ?s {{ <{PARSE}> <{LOAD}> <{PARSE}> }} ?s :name ?n"),
        format!("?s :name ?n FILTER(?s IN (<{PARSE}>, <{LOAD}>))"),
        format!("{{ VALUES ?s {{ <{PARSE}> }} }} UNION {{ VALUES ?s {{ <{LOAD}> }} }} ?s :name ?n"),
    ] {
        let query = GraphQuery::parse(&format!("SELECT ?s {{ {pattern} }}"), &limits)?;
        assert_eq!(
            query.symbol_selection(),
            Some(SymbolSelection::AnyIdentified(&addresses)),
            "{pattern}"
        );
    }
    for pattern in [
        format!("VALUES ?s {{ <{PARSE}> UNDEF }} ?s :name ?n"),
        format!("VALUES ?s {{ <{PARSE}> }} ?s :name ?n . ?other :name ?n"),
        format!("{{ VALUES ?s {{ <{PARSE}> }} ?s :name ?n }} UNION {{ ?s :name ?n }}"),
        format!("VALUES ?s {{ <{PARSE}> }} {{ SELECT ?s {{ ?s :name ?n }} LIMIT 1 }}"),
    ] {
        let query = GraphQuery::parse(&format!("SELECT ?s {{ {pattern} }}"), &limits)?;
        assert_eq!(
            query.symbol_selection(),
            Some(SymbolSelection::All),
            "{pattern}"
        );
    }
    Ok(())
}

#[test]
fn an_unresolved_address_in_values_keeps_the_other_exports() -> Result<(), RiftError> {
    let export = symbol("rift://symbol/python/pkg#X");
    let mut graph = GraphDataset::builder(GraphLimits::default());
    graph.insert(GraphFact::SymbolDetails {
        address: super::SymbolNode::Established(&export),
        name: "X",
        kind: "export",
        language: &export.language(),
        revision: &revision(TREE),
    })?;
    let dataset = graph.build();
    let queries = GraphQuery::resolve_symbols(
        "SELECT DISTINCT ?s { VALUES ?s { <rift://symbol/python/pkg#Y> <rift://symbol/python/pkg#X> } ?s :name ?name } ORDER BY ?s",
        dataset.limits(),
        |address| {
            Ok((address == &export)
                .then(|| export.clone())
                .into_iter()
                .collect())
        },
    )?;
    let [query] = queries.as_slice() else {
        panic!("one query must reach the declaration of X");
    };
    let GraphAnswer::Solutions(table) = dataset
        .evaluate(query, &QueryCancellation::new())?
        .expect("one resolution")
    else {
        panic!("expected SELECT bindings");
    };
    assert_eq!(table.rows, [vec![Some(GraphTerm::Iri(export.to_string()))]]);
    Ok(())
}

#[test]
fn only_a_list_can_name_an_unresolved_address_beside_others() -> Result<(), RiftError> {
    let known = symbol("rift://symbol/python/pkg#X");
    let reached = |text: &str| -> Result<usize, RiftError> {
        let queries = GraphQuery::resolve_symbols(text, &GraphLimits::default(), |address| {
            Ok((address == &known)
                .then(|| known.clone())
                .into_iter()
                .collect())
        })?;
        Ok(queries.len())
    };
    let x = "<rift://symbol/python/pkg#X>";
    let y = "<rift://symbol/python/pkg#Y>";
    let z = "<rift://symbol/python/pkg#Z>";
    for (query, expected) in [
        // One known alternative is enough.
        (
            format!("SELECT ?t {{ {x} :calls ?t FILTER(?t IN ({y}, {x})) }}"),
            1,
        ),
        (
            format!("SELECT ?s {{ VALUES ?s {{ {y} {x} }} ?s :name ?n }}"),
            1,
        ),
        // No alternative is known.
        (
            format!("SELECT ?t {{ {x} :calls ?t FILTER(?t IN ({y}, {z})) }}"),
            0,
        ),
        (
            format!("SELECT ?s {{ VALUES ?s {{ {y} {z} }} ?s :name ?n }}"),
            0,
        ),
        // The pattern itself needs the address.
        (format!("ASK {{ {x} :calls {y} }}"), 0),
        (
            format!("SELECT ?s {{ VALUES ?s {{ {x} {z} }} ?s :calls {y} }}"),
            0,
        ),
    ] {
        assert_eq!(reached(&query)?, expected, "{query}");
    }
    Ok(())
}
