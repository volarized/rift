use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::occurrence::OccurrenceCandidate;
use rift_protocol::read::{Language, SymbolAddress};
use rift_protocol::symbol_read::{SymbolBinding, SymbolUnavailableReason};

use super::super::{
    GraphAnswer, GraphDataset, GraphFact, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    RevisionIri, SolutionTable, SymbolNode, SymbolRelation,
};
use super::agree;
use crate::sparql::evaluation::matches_by_row;

const PARSER: &str = "rift://symbol/java/com/acme/util#Parser";
const PARSE: &str = "rift://symbol/java/com/acme/util#Parser/parse";
const READER: &str = "rift://symbol/java/com/acme/reader#Main";
const WRITER: &str = "rift://symbol/java/com/acme/writer#Main";
const DECODE: &str = "rift://symbol/java/com/acme/codec#decode";
const ENCODE: &str = "rift://symbol/java/com/acme/codec#encode";

type Outcome = Result<GraphAnswer, SymbolUnavailableReason>;
/// The IRIs of one row and the modules it holds under.
type Observed = (Vec<String>, Vec<String>);

fn symbol(id: &str) -> SymbolAddress {
    SymbolAddress::parse(id).expect("canonical symbol FQDN")
}

/// The candidate of `id` that `module` compiles, told apart by `member` inside one module.
fn choice(id: &str, module: &str, member: &str) -> OccurrenceCandidate {
    let facts = BTreeMap::from([("module".to_owned(), module.to_owned())]);
    OccurrenceCandidate {
        owner: symbol(id),
        binding: SymbolBinding::new(facts).expect("resolver facts"),
        provider: "syntax".to_owned(),
        member: member.to_owned(),
    }
}

/// Two modules compile one `Parser`: the reader's `parse` calls `decode`, the writer's
/// calls `encode`, and each module's `Main` references its own `Parser`.
fn modules() -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let java = Language {
        name: "java".to_owned(),
        dialect: None,
    };
    graph.insert(GraphFact::Symbol {
        symbol: &symbol(PARSER),
        kind: "class",
        language: &java,
    })?;
    for (module, main, callee) in [("reader", READER, DECODE), ("writer", WRITER, ENCODE)] {
        let (parser, parse) = (choice(PARSER, module, "0"), choice(PARSE, module, "0"));
        let relations = [
            (vec![&parser], main, SymbolRelation::References, PARSER),
            (
                vec![&parser, &parse],
                PARSER,
                SymbolRelation::Contains,
                PARSE,
            ),
            (vec![&parse], PARSE, SymbolRelation::Calls, callee),
        ];
        for (choices, source, relation, target) in relations {
            let (source, target) = (symbol(source), symbol(target));
            graph.insert_under(choices.into_iter().cloned().collect(), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &source,
                    relation,
                    target: &target,
                })
            })?;
        }
    }
    Ok(graph.build())
}

fn outcome(dataset: &GraphDataset, text: &str) -> Result<Outcome, RiftError> {
    let query = GraphQuery::parse(text, dataset.limits())?;
    let outcome = dataset.evaluate(&query, &QueryCancellation::new())?;
    if let Ok(answer) = &outcome {
        matches_by_row(dataset, &query, answer)?;
    }
    Ok(outcome)
}

/// The rows of a `SELECT` in answer order, with the modules each row holds under.
fn rows(dataset: &GraphDataset, text: &str) -> Result<Vec<Observed>, RiftError> {
    let Ok(GraphAnswer::Solutions(table)) = outcome(dataset, text)? else {
        panic!("a SELECT must answer solutions: {text}");
    };
    let iri = |term: Option<GraphTerm>| match term {
        Some(GraphTerm::Iri(iri)) => iri,
        other => panic!("an IRI: {other:?}"),
    };
    let modules = |position: usize| {
        let held = table.candidates.get(&position).into_iter().flatten();
        let modules = held.map(|candidate| candidate.binding.facts()["module"].clone());
        modules.collect::<BTreeSet<_>>().into_iter().collect()
    };
    let rendered = table
        .rows
        .iter()
        .enumerate()
        .map(|(position, row)| (row.iter().cloned().map(iri).collect(), modules(position)));
    Ok(rendered.collect())
}

fn row(terms: &[&str], modules: &[&str]) -> Observed {
    let owned = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
    (owned(terms), owned(modules))
}

#[test]
fn test_join_shared_iri_keeps_one_candidate() -> Result<(), RiftError> {
    let found = rows(
        &modules()?,
        "SELECT ?main ?callee { ?main :references ?parser . ?parser :contains ?method . \
         ?method :calls ?callee } ORDER BY ?callee",
    )?;
    assert_eq!(
        found,
        [
            row(&[READER, DECODE], &["reader"]),
            row(&[WRITER, ENCODE], &["writer"])
        ]
    );
    Ok(())
}

#[test]
fn test_distinct_address_reports_both_candidates() -> Result<(), RiftError> {
    let found = rows(
        &modules()?,
        "SELECT DISTINCT ?parser { ?main :references ?parser }",
    )?;
    assert_eq!(found, [row(&[PARSER], &["reader", "writer"])]);
    Ok(())
}

#[test]
fn test_paths_walk_one_candidate_in_both_directions() -> Result<(), RiftError> {
    let dataset = modules()?;
    let forward = format!("SELECT ?callee {{ <{READER}> :references/:contains/:calls ?callee }}");
    assert_eq!(rows(&dataset, &forward)?, [row(&[DECODE], &["reader"])]);
    let reverse = format!("SELECT ?main {{ <{ENCODE}> ^:calls/^:contains/^:references ?main }}");
    assert_eq!(rows(&dataset, &reverse)?, [row(&[WRITER], &["writer"])]);
    Ok(())
}

#[test]
fn test_bind_forwards_the_candidate_through_if_and_coalesce() -> Result<(), RiftError> {
    let query = format!(
        "SELECT ?callee {{ <{READER}> :references ?parser . \
         BIND(IF(BOUND(?parser), ?parser, <{WRITER}>) AS ?chosen) \
         BIND(COALESCE(?missing, ?chosen) AS ?forwarded) \
         ?forwarded :contains ?method . ?method :calls ?callee }}"
    );
    assert_eq!(rows(&modules()?, &query)?, [row(&[DECODE], &["reader"])]);
    Ok(())
}

#[test]
fn test_outer_order_and_slice_apply_across_resolutions() -> Result<(), RiftError> {
    let dataset = modules()?;
    let ordered = "SELECT ?callee { ?method :calls ?callee } ORDER BY DESC(?callee)";
    assert_eq!(
        rows(&dataset, ordered)?,
        [row(&[ENCODE], &["writer"]), row(&[DECODE], &["reader"])]
    );
    let sliced = format!("{ordered} OFFSET 1 LIMIT 1");
    assert_eq!(rows(&dataset, &sliced)?, [row(&[DECODE], &["reader"])]);
    Ok(())
}

#[test]
fn test_exact_forms_refuse_resolutions_that_disagree() -> Result<(), RiftError> {
    let dataset = modules()?;
    for query in [
        format!("ASK {{ ?method :calls <{DECODE}> }}"),
        "SELECT ?callee (COUNT(?method) AS ?count) { ?method :calls ?callee } GROUP BY ?callee"
            .to_owned(),
        format!(
            "SELECT ?main {{ ?main :references ?parser OPTIONAL {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} FILTER(!BOUND(?method)) }}"
        ),
        format!(
            "SELECT ?main {{ ?main :references ?parser MINUS {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} }}"
        ),
        format!(
            "SELECT ?main {{ ?main :references ?parser FILTER NOT EXISTS {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} }}"
        ),
        format!(
            "SELECT ?main {{ {{ SELECT ?parser {{ ?parser :contains ?method . ?method :calls <{DECODE}> }} LIMIT 1 }} ?main :references ?parser }}"
        ),
        format!(
            "CONSTRUCT {{ ?main :calls <{DECODE}> }} WHERE {{ ?main :references ?parser . ?parser :contains ?method . ?method :calls <{DECODE}> }}"
        ),
    ] {
        assert_eq!(
            outcome(&dataset, &query)?,
            Err(SymbolUnavailableReason::Selection),
            "{query}"
        );
    }
    Ok(())
}

#[test]
fn test_exact_forms_answer_where_resolutions_agree() -> Result<(), RiftError> {
    let dataset = modules()?;
    assert_eq!(
        outcome(&dataset, "ASK { ?parser :contains ?method }")?,
        Ok(GraphAnswer::Boolean(true))
    );
    let counted = "SELECT (COUNT(?method) AS ?count) { ?parser :contains ?method }";
    let Ok(GraphAnswer::Solutions(table)) = outcome(&dataset, counted)? else {
        panic!("an aggregate answers solutions");
    };
    assert!(
        matches!(&table.rows[..], [row] if matches!(&row[..], [Some(GraphTerm::Literal { value, .. })] if value == "1"))
    );
    // Each resolution labels the template's blank node anew.
    let described =
        "CONSTRUCT { [] :kind ?kind } WHERE { ?parser :contains ?method ; :kind ?kind }";
    let Ok(GraphAnswer::Graph(triples)) = outcome(&dataset, described)? else {
        panic!("resolutions answer one graph up to blank node renaming");
    };
    assert_eq!(triples.len(), 1);
    Ok(())
}

/// `symbols` shared IRIs, each with one candidate per member of `members` in every module.
fn shared(
    symbols: usize,
    modules: &[&str],
    members: &[&str],
    limits: GraphLimits,
) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(limits);
    for position in 0..symbols {
        let id = format!("{PARSER}{position}");
        for (module, member) in modules
            .iter()
            .flat_map(|module| members.iter().map(move |member| (module, member)))
        {
            graph.insert_under(BTreeSet::from([choice(&id, module, member)]), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &symbol(&id),
                    relation: SymbolRelation::Calls,
                    target: &symbol(DECODE),
                })
            })?;
        }
    }
    Ok(graph.build())
}

#[test]
fn test_one_resolver_fact_gives_one_resolution_per_value() -> Result<(), RiftError> {
    let dataset = shared(40, &["reader", "writer"], &["0"], GraphLimits::default())?;
    let found = rows(
        &dataset,
        "SELECT DISTINCT ?callee { ?caller :calls ?callee }",
    )?;
    assert_eq!(found, [row(&[DECODE], &[])]);
    Ok(())
}

#[test]
fn settled_symbol_answers_before_ambiguous_resolutions() -> Result<(), RiftError> {
    let java = Language {
        name: "java".to_owned(),
        dialect: None,
    };
    for plain in [false, true] {
        let mut graph = GraphDataset::builder(GraphLimits::default().with_resolutions_max(1));
        for module in ["reader", "writer"] {
            graph.insert_under(BTreeSet::from([choice(PARSER, module, "0")]), |graph| {
                graph.insert(GraphFact::Symbol {
                    symbol: &symbol(PARSER),
                    kind: "class",
                    language: &java,
                })
            })?;
        }
        if plain {
            graph.insert(GraphFact::Symbol {
                symbol: &symbol(WRITER),
                kind: "class",
                language: &java,
            })?;
        }
        let dataset = graph.build();
        let ask = "ASK { ?s a :Symbol }";
        let first = "SELECT ?s { ?s a :Symbol } LIMIT 1";
        let refused_match = |text| {
            let error = outcome(&dataset, text).expect_err("the match exceeds the choice bound");
            assert_eq!(error.slug(), errors::search::query_combination_limit::SLUG);
            assert!(error.to_string().contains(PARSER), "{error}");
        };
        if plain {
            assert_eq!(outcome(&dataset, ask)?, Ok(GraphAnswer::Boolean(true)));
            // The default graph fills the slice before any ambiguous match is read.
            let query = GraphQuery::parse(first, dataset.limits())?;
            assert_eq!(
                dataset.evaluate(&query, &QueryCancellation::new())?,
                Ok(GraphAnswer::Solutions(SolutionTable {
                    variables: vec!["s".to_owned()],
                    rows: vec![vec![Some(GraphTerm::Iri(WRITER.to_owned()))]],
                    candidates: BTreeMap::new(),
                }))
            );
        } else {
            assert_eq!(
                outcome(&dataset, ask)?,
                Err(SymbolUnavailableReason::ResultBound)
            );
            refused_match(first);
        }
        refused_match("SELECT ?s { ?s a :Symbol } OFFSET 1 LIMIT 1");
        refused_match("SELECT ?s { ?s a :Symbol } ORDER BY ?s LIMIT 1");
        assert_eq!(
            outcome(&dataset, "SELECT (COUNT(?s) AS ?count) { ?s a :Symbol }")?,
            Err(SymbolUnavailableReason::ResultBound)
        );
    }
    Ok(())
}

#[test]
fn test_resolutions_past_the_bound_refuse_the_read() -> Result<(), RiftError> {
    let text = "SELECT DISTINCT ?callee { ?caller :calls ?callee }";
    let dataset = shared(7, &["reader"], &["0", "1"], GraphLimits::default())?;
    assert_eq!(
        outcome(&dataset, text)?,
        Err(SymbolUnavailableReason::ResultBound)
    );
    let configured = GraphLimits::default().with_resolutions_max(128);
    let dataset = shared(7, &["reader"], &["0", "1"], configured)?;
    assert_eq!(rows(&dataset, text)?, [row(&[DECODE], &[])]);
    Ok(())
}

/// `symbols` shared IRIs of one name, each a variable and a property without resolver facts.
fn namesakes(symbols: usize) -> Result<GraphDataset, RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let typescript = Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    let revision = RevisionIri::of(&rift_protocol::revision::Revision::parse(
        "pkg:npm/demo@1.0.0",
    )?)?;
    for position in 0..symbols {
        let id = symbol(&format!(
            "rift://symbol/typescript/demo/file#f{position}/key"
        ));
        for kind in ["variable", "property"] {
            let candidate = OccurrenceCandidate {
                owner: id.clone(),
                binding: SymbolBinding::new(BTreeMap::new()).expect("no resolver facts"),
                provider: "syntax".to_owned(),
                member: kind.to_owned(),
            };
            graph.insert_under(BTreeSet::from([candidate]), |graph| {
                graph.insert(GraphFact::SymbolDetails {
                    address: SymbolNode::Established(&id),
                    name: "key",
                    kind,
                    language: &typescript,
                    revision: &revision,
                })
            })?;
        }
    }
    Ok(graph.build())
}

/// Candidates that differ in their kind alone answer a query that does not read the kind, however
/// many addresses they share. Each row still names both candidates.
#[test]
fn facts_that_candidates_share_make_no_resolutions() -> Result<(), RiftError> {
    let dataset = namesakes(200)?;
    for text in [
        "SELECT ?s { ?s :name 'key' }",
        "SELECT ?s { ?s a :Symbol; :name 'key' }",
        "SELECT ?s ?r { ?s a :Symbol; :name 'key'; :language 'typescript'; :revision ?r }",
    ] {
        let Ok(GraphAnswer::Solutions(table)) = outcome(&dataset, text)? else {
            panic!("a SELECT must answer solutions: {text}");
        };
        assert_eq!(table.rows.len(), 200, "{text}");
        for position in 0..200 {
            let candidates = &table.candidates[&position];
            let kinds = candidates.iter().map(|candidate| candidate.member.as_str());
            assert_eq!(
                kinds.collect::<Vec<_>>(),
                ["property", "variable"],
                "{text}"
            );
        }
    }
    let count = "SELECT (COUNT(?s) AS ?n) { ?s :name 'key' }";
    let Ok(GraphAnswer::Solutions(table)) = outcome(&dataset, count)? else {
        panic!("a count that no candidate changes must answer");
    };
    assert!(
        matches!(&table.rows[..], [row]
            if matches!(&row[..], [Some(GraphTerm::Literal { value, .. })] if value == "200")),
        "{table:?}"
    );
    // The language alone is a row for each symbol, although all of them are equal.
    let Ok(GraphAnswer::Solutions(table)) =
        outcome(&dataset, "SELECT ?l { ?s :name 'key'; :language ?l }")?
    else {
        panic!("a SELECT must answer solutions");
    };
    assert_eq!(table.rows.len(), 200);
    Ok(())
}

/// A fact that all candidates share proves that the graph is not empty, so the ones that tell
/// them apart make no resolutions.
#[test]
fn a_shared_fact_proves_the_graph_without_resolutions() -> Result<(), RiftError> {
    let dataset = namesakes(200)?;
    for value in ["1", "COUNT(*)"] {
        let text = format!("SELECT ({value} AS ?v) {{ GRAPH <urn:rift:graph:local> {{}} }}");
        let answer = outcome(&dataset, &text)?;
        let Ok(GraphAnswer::Solutions(table)) = answer else {
            panic!("{text}: {answer:?}");
        };
        assert!(
            matches!(&table.rows[..], [row]
                if matches!(&row[..], [Some(GraphTerm::Literal { value, .. })] if value == "1")),
            "{text}: {table:?}"
        );
    }
    Ok(())
}

/// `GRAPH` answers when the graph has a fact, also one that the query does not read and that
/// each candidate states differently.
#[test]
fn a_graph_of_facts_the_query_does_not_read_is_there() -> Result<(), RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    for (module, target) in [("reader", DECODE), ("writer", ENCODE)] {
        graph.insert_under(BTreeSet::from([choice(PARSE, module, "0")]), |graph| {
            graph.insert(GraphFact::Relation {
                source: &symbol(PARSE),
                relation: SymbolRelation::Calls,
                target: &symbol(target),
            })
        })?;
    }
    let text = "SELECT (1 AS ?v) { GRAPH <urn:rift:graph:local> {} }";
    let Ok(GraphAnswer::Solutions(table)) = outcome(&graph.build(), text)? else {
        panic!("a SELECT must answer solutions");
    };
    assert_eq!(table.rows.len(), 1);
    Ok(())
}

/// A fact that tells the candidates apart is read under each of them.
#[test]
fn a_fact_that_differs_between_candidates_is_read_under_each() -> Result<(), RiftError> {
    let dataset = namesakes(2)?;
    let text = "SELECT ?s ?k { ?s :name 'key'; :kind ?k } ORDER BY ?s ?k";
    let Ok(GraphAnswer::Solutions(table)) = outcome(&dataset, text)? else {
        panic!("a SELECT must answer solutions: {text}");
    };
    assert_eq!(table.rows.len(), 4);
    let count = "SELECT (COUNT(?s) AS ?n) { ?s :kind 'variable' }";
    assert_eq!(
        outcome(&dataset, count)?,
        Err(SymbolUnavailableReason::Selection)
    );
    Ok(())
}

#[test]
fn candidate_metadata_of_distinct_owners_shares_one_public_iri() -> Result<(), RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let java = Language {
        name: "java".into(),
        dialect: None,
    };
    for (module, kind) in [("reader", "class"), ("writer", "interface")] {
        let mut candidate = choice(PARSER, module, "Parser");
        candidate.owner = SymbolAddress::parse("rift://symbol/java/com/acme/util#Parser")?;
        graph.insert_under(BTreeSet::from([candidate.clone()]), |graph| {
            graph.insert(GraphFact::Symbol {
                symbol: &candidate.owner,
                kind,
                language: &java,
            })
        })?;
    }
    let graph = graph.build();
    let query = format!("SELECT ?kind {{ <{PARSER}> :kind ?kind }} ORDER BY ?kind");
    let Ok(GraphAnswer::Solutions(table)) = outcome(&graph, &query)? else {
        panic!("candidate metadata answers rows");
    };
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.candidates.len(), 2);
    for (row, module) in table.rows.iter().zip(["reader", "writer"]) {
        let position = table
            .rows
            .iter()
            .position(|selected| selected == row)
            .expect("row position");
        assert_eq!(
            table.candidates[&position]
                .iter()
                .map(|candidate| candidate.binding.facts()["module"].as_str())
                .collect::<Vec<_>>(),
            [module]
        );
    }
    let query = format!("ASK {{ <{PARSER}> :kind 'class'; :kind 'interface' }}");
    assert_eq!(outcome(&graph, &query)?, Ok(GraphAnswer::Boolean(false)));
    Ok(())
}

/// Two resolutions agree on the same rows in any order, counted, and disagree on a literal
/// that differs in its datatype or its language alone.
#[test]
fn resolutions_agree_on_equal_bags_of_rows() {
    let literal = |datatype: &str, language: Option<&str>| {
        Some(GraphTerm::Literal {
            value: "1".to_owned(),
            datatype: datatype.to_owned(),
            language: language.map(str::to_owned),
            direction: None,
        })
    };
    let answer = |rows: &[&Option<GraphTerm>]| {
        GraphAnswer::Solutions(SolutionTable {
            variables: vec!["value".to_owned()],
            rows: rows.iter().map(|term| vec![(*term).clone()]).collect(),
            candidates: BTreeMap::new(),
        })
    };
    let unbound = None;
    let iri = Some(GraphTerm::Iri("1".to_owned()));
    let blank = Some(GraphTerm::BlankNode("1".to_owned()));
    let string = literal("string", None);
    let integer = literal("integer", None);
    let english = literal("string", Some("en"));
    let terms = [&unbound, &iri, &blank, &string, &integer, &english];
    for (position, left) in terms.iter().enumerate() {
        for (other, right) in terms.iter().enumerate() {
            assert_eq!(
                agree(&answer(&[*left]), &answer(&[*right])),
                position == other,
                "{left:?} {right:?}"
            );
        }
    }
    let mut reversed = terms;
    reversed.reverse();
    assert!(agree(&answer(&terms), &answer(&reversed)));
    assert!(!agree(
        &answer(&[&iri, &iri, &blank]),
        &answer(&[&iri, &blank, &blank])
    ));
}

#[test]
fn exact_queries_only_combine_candidates_their_patterns_can_read() -> Result<(), RiftError> {
    let dataset = namesakes(80)?;
    let one = "<rift://symbol/typescript/demo/file#f0/key>";
    let stable = format!("CONSTRUCT {{ {one} :name 'seen' }} WHERE {{ {one} :kind ?kind }}");
    assert!(matches!(outcome(&dataset, &stable)?, Ok(GraphAnswer::Graph(rows)) if rows.len() == 1));
    for query in [
        format!("CONSTRUCT {{ {one} :kind ?k }} WHERE {{ {one} :kind ?k }}"),
        format!("SELECT (COUNT(*) AS ?n) {{ {one} :kind 'property' }}"),
        format!("ASK {{ {one} :kind 'variable' }}"),
        format!("SELECT ?k {{ {one} :name 'key' OPTIONAL {{ {one} :kind ?k }} }}"),
        format!("SELECT ?n {{ {one} :name ?n FILTER EXISTS {{ {one} :kind 'variable' }} }}"),
    ] {
        assert_eq!(
            outcome(&dataset, &query)?,
            Err(SymbolUnavailableReason::Selection),
            "{query}"
        );
    }
    Ok(())
}

#[test]
fn equal_empty_graphs_share_one_resolution_but_keep_their_witnesses() -> Result<(), RiftError> {
    for (picks, distinct) in [(3, false), (4, false), (3, true)] {
        let mut graph = GraphDataset::builder(GraphLimits::default().with_resolutions_max(2));
        for (module, member) in [
            ("reader", "0"),
            ("writer", "0"),
            ("writer", "1"),
            ("writer", "2"),
        ]
        .into_iter()
        .take(picks)
        {
            let calls = module == "reader" || (distinct && member == "1");
            graph.insert_under(BTreeSet::from([choice(PARSE, module, member)]), |graph| {
                graph.insert(GraphFact::Relation {
                    source: &symbol(PARSE),
                    relation: if calls {
                        SymbolRelation::Calls
                    } else {
                        SymbolRelation::References
                    },
                    target: &symbol(if module == "reader" { DECODE } else { ENCODE }),
                })
            })?;
        }
        let dataset = graph.build();
        let text = "SELECT ?t { ?s :calls ?t }";
        if distinct {
            assert_eq!(
                outcome(&dataset, text)?,
                Err(SymbolUnavailableReason::ResultBound)
            );
        } else {
            assert_eq!(rows(&dataset, text)?, [row(&[DECODE], &["reader"])]);
        }
    }
    Ok(())
}

#[test]
fn inner_order_controls_the_slice_only() -> Result<(), RiftError> {
    let mut graph = GraphDataset::builder(GraphLimits::default());
    let language = Language {
        name: "java".to_owned(),
        dialect: None,
    };
    for (id, kinds) in [(READER, ["a", "d"]), (WRITER, ["b", "c"])] {
        for kind in kinds {
            graph.insert_under(BTreeSet::from([choice(id, "main", kind)]), |graph| {
                graph.insert(GraphFact::Symbol {
                    symbol: &symbol(id),
                    kind,
                    language: &language,
                })
            })?;
        }
    }
    let dataset = graph.build();
    let text = "SELECT ?s { { SELECT ?s { ?s :kind ?k } ORDER BY ?k LIMIT 2 } }";
    assert_eq!(rows(&dataset, text)?.len(), 2);
    for changed in [
        text.replace("LIMIT 2", "LIMIT 1"),
        "SELECT ?s { { SELECT ?s ?k { ?s :kind ?k } LIMIT 2 } } ORDER BY ?k".to_owned(),
    ] {
        assert_eq!(
            outcome(&dataset, &changed)?,
            Err(SymbolUnavailableReason::Selection)
        );
    }
    Ok(())
}

#[test]
fn candidate_discovery_stops_during_the_scan() -> Result<(), RiftError> {
    let dataset = modules()?;
    let visits = std::cell::Cell::new(0);
    let result = super::SharedCandidates::scan(
        dataset.choices(),
        |_| Ok(true),
        || {
            visits.set(visits.get() + 1);
            (visits.get() < 2).then_some(()).ok_or(())
        },
    );
    assert!(result.is_err());
    assert_eq!(visits.get(), 2);
    Ok(())
}
