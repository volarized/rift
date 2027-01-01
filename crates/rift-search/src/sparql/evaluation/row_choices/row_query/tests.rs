use std::collections::HashSet;

use oxrdf::NamedNode;
use rift_error::RiftError;

use super::RowQuery;
use crate::sparql::{GraphLimits, GraphQuery, VOCABULARY_NAMESPACE};

/// The rewritten query, with `:kind` and `:calls` as the predicates that depend on a candidate.
fn rewritten(text: &str) -> Result<Option<RowQuery>, RiftError> {
    let query = GraphQuery::parse(text, &GraphLimits::default())?;
    let choosing = ["kind", "calls"]
        .map(|name| NamedNode::new_unchecked(format!("{VOCABULARY_NAMESPACE}{name}")));
    Ok(RowQuery::of(&query, &HashSet::from(choosing)))
}

/// Each branch of a `UNION` lists its patterns, and each join of patterns that depend on a
/// candidate has one check over all patterns joined so far.
#[test]
fn a_plain_query_lists_its_patterns_and_checks_its_joins() -> Result<(), RiftError> {
    let cases: [(&str, &[usize], &[usize]); 5] = [
        ("SELECT ?s { ?s :kind ?k }", &[1], &[]),
        ("SELECT ?s { ?s :kind ?k; :name ?n }", &[2], &[]),
        ("SELECT ?s { ?s :kind ?k; :calls ?t }", &[2], &[2]),
        (
            "SELECT ?s { ?s :kind ?k; :calls ?t . ?t :kind ?l; :name ?n }",
            &[4],
            &[2, 3],
        ),
        (
            "SELECT ?s { { ?s :kind ?k; :calls ?t } UNION { ?s :name ?n } FILTER(?s != ?n) }",
            &[2, 1],
            &[2],
        ),
    ];
    for (text, branches, checks) in cases {
        let query = rewritten(text)?.expect(text);
        let listed = query.branches.iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(listed, branches, "{text}");
        let joined = query.checks.iter().map(|check| check.patterns.len());
        assert_eq!(joined.collect::<Vec<_>>(), checks, "{text}");
    }
    Ok(())
}

/// The slice and `DISTINCT` leave the evaluated query and apply to its rows.
#[test]
fn the_outer_slice_and_distinct_apply_to_the_rows() -> Result<(), RiftError> {
    let text = "SELECT DISTINCT ?k { ?s :kind ?k } ORDER BY ?k LIMIT 5 OFFSET 2";
    let query = rewritten(text)?.expect(text);
    let variables = query.variables.iter().map(oxrdf::Variable::as_str);
    assert_eq!(variables.collect::<Vec<_>>(), ["k"]);
    assert_eq!(
        (query.distinct, query.offset, query.limit),
        (true, 2, Some(5))
    );
    let evaluated = query.query.to_string();
    for word in ["DISTINCT", "LIMIT", "OFFSET"] {
        assert!(!evaluated.contains(word), "{word}: {evaluated}");
    }
    assert!(evaluated.contains("ORDER BY"), "{evaluated}");
    Ok(())
}

/// A form whose rows can change when a fact is added, or that hides which facts it matched, is
/// left to the evaluation of whole resolutions.
#[test]
fn other_forms_are_not_rewritten() -> Result<(), RiftError> {
    for text in [
        "ASK { ?s :kind ?k }",
        "SELECT (COUNT(?s) AS ?n) { ?s :kind ?k }",
        "SELECT ?s { ?s :kind ?k OPTIONAL { ?s :calls ?t } }",
        "SELECT ?s { ?s :kind ?k FILTER NOT EXISTS { ?s :calls ?t } }",
        "SELECT ?s { ?s :kind ?k MINUS { ?s :calls ?t } }",
        "SELECT ?s { ?s :kind ?k { SELECT ?s { ?s :calls ?t } } }",
        "SELECT ?t { ?s :calls* ?t }",
        "SELECT ?t { ?s :calls|:kind ?t }",
        "SELECT ?s { ?s :kind ?k { ?s :calls ?t } UNION { ?s :name ?t } }",
        "SELECT ?s ?r { ?s :kind ?k BIND(RAND() AS ?r) }",
        "SELECT ?k { GRAPH <urn:rift:graph:local> { ?s :kind ?k } }",
        "SELECT ?s { ?s :kind ?k FILTER(<urn:rift:query:candidates:0>(?s)) }",
    ] {
        assert!(rewritten(text)?.is_none(), "{text}");
    }
    Ok(())
}
