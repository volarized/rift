//! An ECMAScript module exports only what it names, in JavaScript and TypeScript alike: a
//! top-level binding with no `export` stays private to the module. A TypeScript script, a
//! file with no import or export statement, declares in the global scope, so its top-level
//! declarations stay public.

use super::internal_modules::analyze;
use rift_protocol::read::EdgeKind;
use std::collections::BTreeSet;

/// Exported and local bindings in each export form TypeScript writes.
const TYPESCRIPT_MODULE: &str = "const plain = 8;
export const shown = 1;
const listed = 2;
export { listed };
function helper() { return plain; }
export default function main() { return helper(); }
namespace Hidden { export const inner = 1; }
export namespace Shown { export const member = 1; const secret = 2; }
declare const ambient: number;
export declare const announced: number;
";
/// The same bindings JavaScript can write.
const JAVASCRIPT_MODULE: &str = "const plain = 8;
export const shown = 1;
const listed = 2;
export { listed };
function helper() { return plain; }
export default function main() { return helper(); }
";
/// No import or export statement: a script whose declarations are global.
const TYPESCRIPT_SCRIPT: &str = "const plain = 8;
function helper() { return plain; }
namespace Global { export const member = 1; const secret = 2; }
";
/// The #1678 fixture: a callback local inside a namespace body.
const NAMESPACE_CALLBACK: &str =
    "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }
export {};
";

/// One published declaration: identity after the module, public flag, range start and end.
type Declaration = (String, bool, u64, u64);

/// Where a fixture is published: its file extension, and whether it is the package entry or an
/// internal module no entry reaches.
#[derive(Clone, Copy, Debug)]
struct Placement {
    extension: &'static str,
    entry: bool,
}

impl Placement {
    fn all(extensions: &[&'static str]) -> Vec<Self> {
        extensions
            .iter()
            .flat_map(|extension| [true, false].map(|entry| Self { extension, entry }))
            .collect()
    }

    /// The declarations and `Contains` owners the fixture publishes.
    fn publish(self, source: &str) -> (Vec<Declaration>, BTreeSet<(String, String)>) {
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
        publication.validate_facts().expect("valid module facts");
        let language = match self.extension {
            "ts" => "typescript",
            "tsx" => "typescript:tsx",
            _ => "javascript",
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
                ))
            })
            .filter(|(identity, ..)| !identity.is_empty())
            .collect::<Vec<_>>();
        declarations.sort();
        let owners = publication
            .edges
            .iter()
            .filter(|edge| edge.kinds.contains(&EdgeKind::Contains))
            .filter_map(|edge| Some((local(edge.from.as_str())?, local(edge.to.as_str())?)))
            .collect();
        (declarations, owners)
    }
}

/// The declarations a fixture should publish, each located by its unique written source.
fn expected(source: &str, rows: &[(&str, &str, bool)]) -> Vec<Declaration> {
    let mut declarations = rows
        .iter()
        .map(|(identity, written, public)| {
            let start = source.find(written).expect("written declaration");
            assert_eq!(source.matches(written).count(), 1, "unique: {written}");
            (
                (*identity).to_owned(),
                *public,
                u64::try_from(start).expect("source offset"),
                u64::try_from(start + written.len()).expect("source offset"),
            )
        })
        .collect::<Vec<_>>();
    declarations.sort();
    declarations
}

fn owners(rows: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    rows.iter()
        .map(|(owner, member)| ((*owner).to_owned(), (*member).to_owned()))
        .collect()
}

/// Asserts each placement publishes `rows`; an internal module publishes every row private.
fn assert_published(
    placements: &[Placement],
    source: &str,
    rows: &[(&str, &str, bool)],
    contained: &[(&str, &str)],
) {
    for placement in placements {
        let (declarations, published_owners) = placement.publish(source);
        let rows = rows
            .iter()
            .map(|(identity, written, public)| (*identity, *written, *public && placement.entry))
            .collect::<Vec<_>>();
        assert_eq!(
            declarations,
            expected(source, &rows),
            "declarations of {placement:?}"
        );
        assert_eq!(
            published_owners,
            owners(contained),
            "owners of {placement:?}"
        );
    }
}

#[test]
fn a_typescript_module_keeps_its_unexported_bindings_private() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        TYPESCRIPT_MODULE,
        &[
            ("#plain", "plain = 8", false),
            ("#shown", "shown = 1", true),
            ("#listed", "listed = 2", true),
            ("#helper", "function helper() { return plain; }", false),
            ("#main", "function main() { return helper(); }", true),
            (
                "#Hidden",
                "namespace Hidden { export const inner = 1; }",
                false,
            ),
            ("#Hidden/inner", "inner = 1", false),
            (
                "#Shown",
                "namespace Shown { export const member = 1; const secret = 2; }",
                true,
            ),
            ("#Shown/member", "member = 1", true),
            ("#Shown/secret", "secret = 2", false),
            ("#ambient", "ambient: number", false),
            ("#announced", "announced: number", true),
        ],
        &[
            ("#Hidden", "#Hidden/inner"),
            ("#Shown", "#Shown/member"),
            ("#Shown", "#Shown/secret"),
        ],
    );
}

#[test]
fn a_javascript_module_keeps_its_unexported_bindings_private() {
    assert_published(
        &Placement::all(&["js"]),
        JAVASCRIPT_MODULE,
        &[
            ("#plain", "plain = 8", false),
            ("#shown", "shown = 1", true),
            ("#listed", "listed = 2", true),
            ("#helper", "function helper() { return plain; }", false),
            ("#main", "function main() { return helper(); }", true),
        ],
        &[],
    );
}

/// A script's declarations are global: every top-level one, and a namespace's exported
/// member, stays public in the entry, while a namespace's own local stays private to its body.
#[test]
fn a_typescript_script_keeps_its_global_declarations_public() {
    let entries = Placement::all(&["ts", "tsx"])
        .into_iter()
        .filter(|placement| placement.entry)
        .collect::<Vec<_>>();
    assert_published(
        &entries,
        TYPESCRIPT_SCRIPT,
        &[
            ("#plain", "plain = 8", true),
            ("#helper", "function helper() { return plain; }", true),
            (
                "#Global",
                "namespace Global { export const member = 1; const secret = 2; }",
                true,
            ),
            ("#Global/member", "member = 1", true),
            ("#Global/secret", "secret = 2", false),
        ],
        &[("#Global", "#Global/member"), ("#Global", "#Global/secret")],
    );
}

#[test]
fn a_callback_local_in_a_namespace_body_stays_private() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        NAMESPACE_CALLBACK,
        &[
            (
                "#N",
                "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }",
                false,
            ),
            ("#N/value%230", "value = 1", false),
            ("#N/value%231", "value = 2", false),
        ],
        &[("#N", "#N/value%230"), ("#N", "#N/value%231")],
    );
}
