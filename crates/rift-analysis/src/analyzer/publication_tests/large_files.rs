//! Package files with so many sites that several workers share them.

use super::*;
use crate::static_resolution::WHOLE_SITES_MAX;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::EdgeKind;

/// The bindings of a scope and the properties of the literals a function passes on have a
/// physical place alone, so their edges join at stages of their own. `N` stands for the
/// number of the block.
const SCOPED: &str = "\
export function chooseN(flag) {
  if (flag) { const result = flag; return result; }
  { const result = { code: N }; leafN(result); return result.code; }
}
export function sendN() {
  leafN({ code: 'first' });
  leafN({ code: 'second' });
}
function leafN(value) { return value; }
";
/// The same for the properties of the branches of a union.
const UNION: &str = "\
export type ResultN = { kind: 'ready'; value: number } | { kind: 'waiting'; value: string };
export function readN(result: ResultN) { return result.kind; }
";

fn start_of(source: &str, declared: &str) -> u64 {
    let start = source.find(declared).expect("a declaration");
    u64::try_from(start).expect("its place")
}

/// The edges written in the first `length` bytes of the second file, as they are published.
/// The `declared` texts each declare a name whose place is the physical one alone.
fn edges(
    language: ShippedLanguage,
    [(entry, manifest), (path, source)]: [(&str, &str); 2],
    length: usize,
    declared: &[&str],
) -> Vec<StoredEdge> {
    let analysis = fixture::package_result_with_metadata(
        language,
        vec![(entry, "export const ready = true;"), (path, source)],
        None,
        Some(("package.json", manifest)),
    )
    .expect("a package");
    let mut files = analysis.files().iter();
    let file = files.find(|file| file.file().path().as_str() == path);
    let file = file.expect("the analyzed file");
    let placement = file.placement();
    for declared in declared {
        let start = start_of(source, declared);
        let is_scoped = file.file().syntax().symbols().iter().any(|symbol| {
            symbol.name_range.is_some_and(|name| name.start == start)
                && placement.logical_identity(&symbol.qualified_name).is_none()
                && placement.logical_identity_for_symbol(symbol).is_some()
        });
        assert!(is_scoped, "{path}: {declared} has a shared place or none");
    }
    let publication = analysis.publication();
    let units = &publication.units;
    let unit = units.iter().find(|unit| unit.path.0 == path);
    let unit = &unit.expect("the unit of the file").unit;
    let length = u64::try_from(length).expect("a length");
    let written = publication.edges.iter().filter(|edge| {
        let site = edge.occurrence.as_ref();
        site.is_some_and(|site| &site.unit == unit && site.range.start < length)
    });
    written.cloned().collect()
}

#[test]
fn a_large_package_file_keeps_the_edges_that_join_at_later_stages() {
    let fixtures = [
        (
            ShippedLanguage::JavaScript,
            [
                (
                    "index.mjs",
                    r#"{"name":"beacon","version":"1.0.0","type":"module","main":"./index.mjs"}"#,
                ),
                ("reader.mjs", SCOPED),
            ],
            &["result = flag", "code: 'first'"][..],
        ),
        (
            ShippedLanguage::TypeScript,
            [
                (
                    "index.ts",
                    r#"{"name":"beacon","version":"1.0.0","types":"./index.ts"}"#,
                ),
                ("result.ts", UNION),
            ],
            &["kind: 'ready'"][..],
        ),
    ];
    for (language, [entry, (path, block)], declared) in fixtures {
        let blocks = (0..16).map(|number| block.replace('N', &number.to_string()));
        let source = blocks.collect::<String>();
        let expected = edges(language, [entry, (path, &source)], source.len(), declared);
        for declared in declared {
            let start = start_of(&source, declared);
            let is_held = expected.iter().any(|edge| {
                let site = edge.occurrence.as_ref();
                edge.kinds == [EdgeKind::Contains]
                    && site.is_some_and(|site| site.range.start == start)
            });
            assert!(is_held, "{path}: {declared}");
        }
        let calls = "filler(); ".repeat(WHOLE_SITES_MAX + 1);
        let large = format!("{source}function filler() {{ {calls}}}\n");
        let found = edges(language, [entry, (path, &large)], source.len(), declared);
        assert_eq!(found, expected, "{path}");
    }
}
