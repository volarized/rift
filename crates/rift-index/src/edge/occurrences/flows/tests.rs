//! Flows walked over the claims of small workspaces.

use rift_protocol::{read::EdgeKind, symbol_read::SymbolCandidatesParams};
use rift_provider::traversal::{self, FlowEnd, FlowFilter, FlowWalkLimits};

use super::super::whole_pass_tests::{context, indexed};
use super::*;

const TYPESCRIPT: &str = "rift://symbol/typescript/main";
const JAVASCRIPT: &str = "rift://symbol/javascript/main";
const PYTHON: &str = "rift://symbol/python/main";
const RUST: &str = "rift://symbol/rust/sample";

const RUST_PACKAGE: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
);

fn request(symbol: &str) -> SymbolCandidatesParams {
    serde_json::from_value(serde_json::json!({ "fqdn": symbol })).expect("request")
}

/// The flows between two declarations of `module`, each as the declarations it passes.
fn flows(
    index: &crate::WorkspaceIndex,
    module: &str,
    (from, to): (&str, &str),
    (direction, kinds): (TraversalDirection, &[EdgeKind]),
) -> Vec<Vec<String>> {
    let context = context();
    let mut evidence = OccurrenceFlowEvidence::new(index, &context).expect("evidence");
    let mut visits = |name: &str| {
        evidence
            .symbol_visits(&request(&format!("{module}#{name}")))
            .expect(name)
    };
    let starts = visits(from);
    let end = FlowEnd {
        candidates: visits(to).into_iter().map(|end| end.candidate).collect(),
        source: None,
        external: BTreeSet::new(),
    };
    let limits = FlowWalkLimits {
        flows_max: 10,
        skip: 0,
    };
    let filter = FlowFilter {
        direction,
        kinds: kinds.iter().copied().collect(),
    };
    let walked = traversal::walk(starts, &end, &mut evidence, limits, &filter, None).expect("walk");
    let declaration = |symbol: &SymbolAddress| {
        let (_, declaration) = symbol.as_str().split_once('#').expect("declaration");
        declaration.to_owned()
    };
    walked
        .flows
        .iter()
        .map(|flow| {
            flow.iter()
                .map(|step| declaration(&step.visit.symbol))
                .collect()
        })
        .collect()
}

/// One file per language where `run` declares `first`, calls it, and `first` calls `helper`.
const NESTED: [(&str, &str, &str); 4] = [
    (
        "main.ts",
        TYPESCRIPT,
        "function helper() {}\nexport function run() {\n  function first() { helper(); }\n  first();\n}\n",
    ),
    (
        "main.mjs",
        JAVASCRIPT,
        "function helper() {}\nexport function run() {\n  function first() { helper(); }\n  first();\n}\n",
    ),
    (
        "main.py",
        PYTHON,
        "def helper():\n    pass\n\ndef run():\n    def first():\n        helper()\n    first()\n",
    ),
    (
        "src/lib.rs",
        RUST,
        "fn helper() {}\npub fn run() {\n    fn first() { helper(); }\n    first();\n}\n",
    ),
];

#[test]
fn a_flow_passes_a_function_declared_inside_a_function() {
    for (path, module, body) in NESTED {
        let (index, _root) = indexed(&[RUST_PACKAGE, (path, body)]);
        let calls = [EdgeKind::Calls];
        let read = |ends, direction| flows(&index, module, ends, (direction, &calls));
        assert_eq!(
            read(("run", "helper"), TraversalDirection::Out),
            [["run", "run/first", "helper"]],
            "{path}"
        );
        assert_eq!(
            read(("helper", "run"), TraversalDirection::In),
            [["helper", "run/first", "run"]],
            "{path}"
        );
        assert_eq!(
            read(("run", "run/first"), TraversalDirection::Out),
            [["run", "run/first"]],
            "{path}"
        );
        assert!(
            read(("run", "run"), TraversalDirection::Out).is_empty(),
            "`run` never calls itself: {path}"
        );
    }
}

/// The value of a constant inside a function is computed by a call, and the function reads it.
#[test]
fn a_flow_passes_the_call_that_gives_a_local_constant_its_value() {
    let files = [
        (
            "main.ts",
            TYPESCRIPT,
            "function helper(): number { return 1; }\nexport function run(): number { const value = helper(); return value; }\n",
        ),
        (
            "main.py",
            PYTHON,
            "def helper():\n    return 1\n\ndef run():\n    value = helper()\n    return value\n",
        ),
    ];
    for (path, module, body) in files {
        let (index, _root) = indexed(&[(path, body)]);
        let found = flows(
            &index,
            module,
            ("run", "helper"),
            (TraversalDirection::Out, &[]),
        );
        assert!(!found.is_empty(), "{path}");
    }
}
