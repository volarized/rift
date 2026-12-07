//! Value parameters of ordinary functions published in their function scope.

use super::*;
use rift_protocol::read::EdgeKind;
use rift_syntax::ShippedLanguage;

const RUST: &str = concat!(
    "pub fn choose(parameter: u16) -> u16 {\n",
    "    let local = parameter;\n",
    "    let nested = { let local = 7u16; local };\n",
    "    local + nested\n",
    "}\n",
    "pub fn alternate(parameter: u8) -> u8 { parameter }\n",
);
const PYTHON: &str = concat!(
    "def choose(parameter: int) -> int:\n",
    "    local = parameter\n",
    "    def nested() -> int:\n",
    "        local = 7\n",
    "        return local\n",
    "    return local + nested()\n",
    "def alternate(parameter: int) -> int:\n",
    "    return parameter\n",
);
const TYPESCRIPT: &str = concat!(
    "export function choose<Value>(parameter: Value): Value {\n",
    "  const local = parameter;\n",
    "  { const local = parameter; void local; }\n",
    "  return local;\n",
    "}\n",
    "export function alternate(parameter: number): number { return parameter; }\n",
);

/// One read row: reading scope, read target, and the written span.
type Read = (String, String, u64, u64);

fn publication(shipped: ShippedLanguage, path: &str, source: &str) -> PackagePublication {
    let metadata = (shipped == ShippedLanguage::TypeScript).then_some((
        "package.json",
        r#"{"name":"beacon","version":"1.0.0","types":"index.ts"}"#,
    ));
    fixture::package_result_with_metadata(shipped, vec![(path, source)], None, metadata)
        .expect("admitted package")
        .publication()
        .clone()
}

/// The `occurrence`-th written `spelling` in `source`, as a byte span.
fn site(source: &str, spelling: &str, occurrence: usize) -> (u64, u64) {
    let start = source
        .match_indices(spelling)
        .nth(occurrence)
        .expect("written token")
        .0;
    let start = u64::try_from(start).expect("offset");
    (
        start,
        start + u64::try_from(spelling.len()).expect("length"),
    )
}

fn read(module: &str, from: &str, to: &str, (start, end): (u64, u64)) -> Read {
    (
        format!("{module}#{from}"),
        format!("{module}#{to}"),
        start,
        end,
    )
}

fn reads(publication: &PackagePublication) -> BTreeSet<Read> {
    publication
        .edges
        .iter()
        .filter(|edge| edge.kinds == [EdgeKind::Reads])
        .map(|edge| {
            let range = &edge.occurrence.as_ref().expect("written read").range;
            (
                edge.from.as_str().to_owned(),
                edge.to.as_str().to_owned(),
                range.start,
                range.end,
            )
        })
        .collect()
}

/// Asserts each `(symbol, span)` is one physical parameter declaration and
/// returns the published parameter identities.
fn parameters(
    publication: &PackagePublication,
    module: &str,
    expected: &[(&str, (u64, u64))],
) -> BTreeSet<String> {
    for (relative, (start, end)) in expected {
        let symbol = format!("{module}#{relative}");
        let declarations = publication
            .declarations
            .iter()
            .filter(|declaration| declaration.symbol.as_str() == symbol)
            .map(|declaration| {
                (
                    declaration.range.start,
                    declaration.range.end,
                    declaration.source.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(declarations, [(*start, *end, "parameter")], "{symbol}");
        assert!(
            publication.objects.iter().any(|object| {
                object.fqdn.as_ref().is_some_and(|id| id.as_str() == symbol)
                    && object.kinds.contains(&SymbolKind::Parameter)
            }),
            "{symbol}"
        );
    }
    let identities = expected
        .iter()
        .map(|(relative, _)| format!("{module}#{relative}"))
        .collect::<BTreeSet<_>>();
    assert_eq!(identities.len(), expected.len(), "separate identities");
    identities
}

#[test]
fn package_rust_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/cargo/beacon/~/rust/beacon";
    let result = publication(ShippedLanguage::Rust, "src/lib.rs", RUST);
    let choose = "choose/parameter%23parameter0";
    let alternate = "alternate/parameter%23parameter0";
    parameters(
        &result,
        module,
        &[
            (choose, site(RUST, "parameter", 0)),
            (alternate, site(RUST, "parameter", 2)),
        ],
    );
    let expected = BTreeSet::from([
        read(module, "choose", choose, site(RUST, "parameter", 1)),
        read(module, "choose", "choose/local%231", site(RUST, "local", 2)),
        read(module, "choose", "choose/local%230", site(RUST, "local", 3)),
        read(
            module,
            "choose",
            "choose/nested%230",
            site(RUST, "nested", 1),
        ),
        read(module, "alternate", alternate, site(RUST, "parameter", 3)),
    ]);
    assert_eq!(reads(&result), expected);
}

#[test]
fn package_python_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/pypi/beacon/~/python/pkg";
    let result = publication(ShippedLanguage::Python, "pkg/__init__.py", PYTHON);
    parameters(
        &result,
        module,
        &[
            ("choose/parameter", site(PYTHON, "parameter", 0)),
            ("alternate/parameter", site(PYTHON, "parameter", 2)),
        ],
    );
    let expected = BTreeSet::from([
        read(
            module,
            "choose",
            "choose/parameter",
            site(PYTHON, "parameter", 1),
        ),
        read(
            module,
            "choose/nested",
            "choose/nested/local",
            site(PYTHON, "local", 2),
        ),
        read(module, "choose", "choose/local", site(PYTHON, "local", 3)),
        read(
            module,
            "alternate",
            "alternate/parameter",
            site(PYTHON, "parameter", 3),
        ),
    ]);
    assert_eq!(reads(&result), expected);
}

#[test]
fn package_typescript_value_parameters_bind_their_reads_per_function() {
    let module = "rift://symbol/npm/beacon/~/typescript/beacon";
    let result = publication(ShippedLanguage::TypeScript, "index.ts", TYPESCRIPT);
    let identities = parameters(
        &result,
        module,
        &[
            ("choose/parameter", site(TYPESCRIPT, "parameter", 0)),
            ("alternate/parameter", site(TYPESCRIPT, "parameter", 3)),
        ],
    );
    let all = reads(&result);
    let parameter_reads = all
        .iter()
        .filter(|row| identities.contains(&row.1))
        .cloned()
        .collect::<BTreeSet<_>>();
    let expected = BTreeSet::from([
        read(
            module,
            "choose",
            "choose/parameter",
            site(TYPESCRIPT, "parameter", 1),
        ),
        read(
            module,
            "choose",
            "choose/parameter",
            site(TYPESCRIPT, "parameter", 2),
        ),
        read(
            module,
            "alternate",
            "alternate/parameter",
            site(TYPESCRIPT, "parameter", 4),
        ),
    ]);
    assert_eq!(parameter_reads, expected);
    for occurrence in [2, 3] {
        let (start, end) = site(TYPESCRIPT, "local", occurrence);
        let local = all
            .iter()
            .filter(|row| row.2 == start && row.3 == end)
            .collect::<Vec<_>>();
        assert_eq!(local.len(), 1, "one read of local at {start}");
        assert_eq!(local[0].0, format!("{module}#choose"));
        assert!(
            local[0].1.starts_with(&format!("{module}#choose/local")),
            "local read at {start} targets a local, not a parameter"
        );
    }
    assert_eq!(all.len(), expected.len() + 2, "no other reads");
}
