//! A `var` in a TypeScript namespace body binds in the namespace, not in the program.

use super::internal_modules::analyze;
use rift_protocol::read::EdgeKind;
use std::collections::BTreeSet;

/// The issue fixture, with a reader outside the namespace.
const CALLBACK: &str =
    "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }
export {};
export function outside() { return value; }
";
const DOTTED: &str = "namespace A.B { var value = 1; export function inside() { return value; } }
export function outside() { return value; }
";
const NESTED: &str = "namespace A { namespace B { var value = 1; export function inside() { return value; } } export function middle() { return value; } }
export function outside() { return value; }
";
const BLOCK: &str = "namespace N { { var value = 1; } export function inside() { return value; } }
export function outside() { return value; }
";

/// One published declaration: identity after the module, public flag, range and source.
type Declaration = (String, bool, u64, u64, String);

/// Where the fixture is published: the dialect's file extension, and whether the file is the
/// package entry or an internal module no entry reaches.
#[derive(Clone, Copy)]
struct Placement {
    extension: &'static str,
    entry: bool,
}

const PLACEMENTS: [Placement; 4] = [
    Placement {
        extension: "ts",
        entry: true,
    },
    Placement {
        extension: "ts",
        entry: false,
    },
    Placement {
        extension: "tsx",
        entry: true,
    },
    Placement {
        extension: "tsx",
        entry: false,
    },
];

impl Placement {
    fn publish(self, source: &str) -> (Vec<Declaration>, BTreeSet<(String, EdgeKind, String)>) {
        let entry = format!("index.{}", self.extension);
        let internal = format!("lib/n.{}", self.extension);
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":"./{entry}"}}"#);
        let files = if self.entry {
            vec![(entry.as_str(), source)]
        } else {
            vec![
                (entry.as_str(), "export {};\n"),
                (internal.as_str(), source),
            ]
        };
        let found = analyze(&manifest, &files);
        let publication = found.publication();
        publication.validate_facts().expect("valid namespace facts");
        let language = match self.extension {
            "ts" => "typescript",
            _ => "typescript:tsx",
        };
        let module = if self.entry {
            format!("rift://symbol/npm/beacon/~/{language}/beacon")
        } else {
            format!("rift://symbol/npm/beacon/~/{language}/beacon/{internal}")
        };
        let local = |symbol: &str| symbol.strip_prefix(&module).map(str::to_owned);
        let mut declarations = publication
            .declarations
            .iter()
            .filter_map(|row| {
                Some((
                    local(row.symbol.as_str())?,
                    row.public,
                    row.range.start,
                    row.range.end,
                    row.source.clone(),
                ))
            })
            .collect::<Vec<_>>();
        declarations.sort();
        let edges = publication
            .edges
            .iter()
            .flat_map(|edge| {
                edge.kinds.iter().map(|kind| {
                    (
                        local(edge.from.as_str()).expect("edge from the fixture module"),
                        *kind,
                        local(edge.to.as_str()).expect("edge to the fixture module"),
                    )
                })
            })
            .collect();
        (declarations, edges)
    }
}

/// Each fixture's module and its exported `outside`, the only declarations public in the entry:
/// a namespace that is not exported keeps itself and every member private to the module.
const EXPORTED: [&str; 2] = ["", "#outside"];

/// The declarations a fixture should publish, each named by its identity after the module and
/// located by its unique written source.
fn expected(source: &str, entry: bool, rows: &[(&str, &str)]) -> Vec<Declaration> {
    let mut declarations = rows
        .iter()
        .map(|(identity, written)| {
            let start = source.find(written).expect("written declaration");
            assert_eq!(source.matches(written).count(), 1, "unique: {written}");
            (
                (*identity).to_owned(),
                entry && EXPORTED.contains(identity),
                u64::try_from(start).expect("source offset"),
                u64::try_from(start + written.len()).expect("source offset"),
                (*written).to_owned(),
            )
        })
        .collect::<Vec<_>>();
    declarations.sort();
    declarations
}

fn edges(rows: &[(&str, EdgeKind, &str)]) -> BTreeSet<(String, EdgeKind, String)> {
    rows.iter()
        .map(|(from, kind, to)| ((*from).to_owned(), *kind, (*to).to_owned()))
        .collect()
}

fn assert_published(
    source: &str,
    rows: &[(&str, &str)],
    expected_edges: &[(&str, EdgeKind, &str)],
) {
    for placement in PLACEMENTS {
        let (declarations, published_edges) = placement.publish(source);
        let mut rows = rows.to_vec();
        rows.push(("", source));
        assert_eq!(
            declarations,
            expected(source, placement.entry, &rows),
            "declarations of {} entry={}",
            placement.extension,
            placement.entry
        );
        assert_eq!(
            published_edges,
            edges(expected_edges),
            "edges of {} entry={}",
            placement.extension,
            placement.entry
        );
    }
}

#[test]
fn a_namespace_var_and_its_callback_shadow_stay_inside_the_namespace() {
    assert_published(
        CALLBACK,
        &[
            (
                "#N",
                "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }",
            ),
            ("#N/value%230", "value = 1"),
            ("#N/value%231", "value = 2"),
            ("#outside", "function outside() { return value; }"),
        ],
        &[
            ("#N", EdgeKind::Contains, "#N/value%230"),
            ("#N", EdgeKind::Contains, "#N/value%231"),
            ("#N", EdgeKind::Reads, "#N/value%231"),
        ],
    );
}

#[test]
fn a_var_in_a_dotted_namespace_binds_in_its_body() {
    assert_published(
        DOTTED,
        &[
            (
                "#A.B",
                "namespace A.B { var value = 1; export function inside() { return value; } }",
            ),
            ("#A.B/inside", "function inside() { return value; }"),
            ("#A.B/value", "value = 1"),
            ("#outside", "function outside() { return value; }"),
        ],
        &[
            ("#A.B", EdgeKind::Contains, "#A.B/inside"),
            ("#A.B", EdgeKind::Contains, "#A.B/value"),
            ("#A.B/inside", EdgeKind::Reads, "#A.B/value"),
        ],
    );
}

#[test]
fn a_var_in_a_nested_namespace_binds_in_the_inner_body() {
    assert_published(
        NESTED,
        &[
            ("#A", NESTED.lines().next().expect("namespace line")),
            (
                "#A/B",
                "namespace B { var value = 1; export function inside() { return value; } }",
            ),
            ("#A/B/inside", "function inside() { return value; }"),
            ("#A/B/value", "value = 1"),
            ("#A/middle", "function middle() { return value; }"),
            ("#outside", "function outside() { return value; }"),
        ],
        &[
            ("#A", EdgeKind::Contains, "#A/B"),
            ("#A", EdgeKind::Contains, "#A/middle"),
            ("#A/B", EdgeKind::Contains, "#A/B/inside"),
            ("#A/B", EdgeKind::Contains, "#A/B/value"),
            ("#A/B/inside", EdgeKind::Reads, "#A/B/value"),
        ],
    );
}

#[test]
fn a_var_in_a_block_of_a_namespace_binds_in_the_namespace_body() {
    assert_published(
        BLOCK,
        &[
            ("#N", BLOCK.lines().next().expect("namespace line")),
            ("#N/inside", "function inside() { return value; }"),
            ("#N/value", "value = 1"),
            ("#outside", "function outside() { return value; }"),
        ],
        &[
            ("#N", EdgeKind::Contains, "#N/inside"),
            ("#N", EdgeKind::Contains, "#N/value"),
            ("#N/inside", EdgeKind::Reads, "#N/value"),
        ],
    );
}
