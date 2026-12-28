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
        by_name: false,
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

/// A flow through two files, and `others` files that no flow from it reaches.
fn flow_beside(others: usize) -> (crate::WorkspaceIndex, tempfile::TempDir) {
    let mut files = vec![
        (
            "main.mjs".to_owned(),
            "import { finish } from './finish.mjs';\nexport function run() { finish(); }\n"
                .to_owned(),
        ),
        (
            "finish.mjs".to_owned(),
            "export function finish() { return 1; }\n".to_owned(),
        ),
    ];
    files.extend((0..others).map(|i| {
        (
            format!("other{i}.mjs"),
            format!("function leaf{i}() {{}}\nexport function root{i}() {{ leaf{i}(); }}\n"),
        )
    }));
    let files = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect::<Vec<_>>();
    indexed(&files)
}

#[test]
fn a_walk_reads_the_files_it_reaches_and_no_other() {
    use super::super::reached::{BOUND, HELD};
    let finish = SymbolAddress::parse("rift://symbol/javascript/finish#finish").expect("symbol");
    for direction in [TraversalDirection::Out, TraversalDirection::In] {
        let read = |others| {
            let (index, _root) = flow_beside(others);
            BOUND.set((0, 0));
            HELD.set(0);
            let context = context();
            let mut evidence = OccurrenceFlowEvidence::new(&index, &context).expect("evidence");
            let run = SymbolAddress::parse(&format!("{JAVASCRIPT}#run")).expect("symbol");
            let (from, to) = match direction {
                TraversalDirection::Out => (&run, &finish),
                TraversalDirection::In => (&finish, &run),
            };
            let starts = evidence.fqdn_visits(from).expect("start");
            let filter = FlowFilter {
                direction,
                kinds: BTreeSet::from([EdgeKind::Calls]),
            };
            let limits = traversal::FlowReachLimits { depth_max: 9 };
            let reach =
                traversal::reach(starts, &mut evidence, limits, &filter).expect("reached visits");
            assert!(reach.reached.iter().any(|found| &found.visit.symbol == to));
            (BOUND.get(), HELD.get())
        };
        let few = read(2);
        assert!(few.0.0 > 0 && few.0.1 > 0 && few.1 > 0, "{few:?}");
        assert_eq!(read(40), few, "{direction:?}");
    }
}

/// A file whose functions `f0` to the one at `count` each call the next, `f0` `calls` times.
fn chain(count: usize, calls: usize) -> String {
    use std::fmt::Write as _;
    let mut body = format!("export function f{count}() {{}}\n");
    for index in 0..count {
        let next = index + 1;
        let calls = format!("f{next}(); ").repeat(if index == 0 { calls } else { 1 });
        writeln!(body, "export function f{index}() {{ {calls}}}").expect("text");
    }
    body
}

#[test]
fn a_walk_past_its_end_refuses_a_file_with_many_uses() {
    let context = context();
    for (calls, refused) in [(1, false), (1_100, true)] {
        let (index, _root) = indexed(&[("main.mjs", &chain(1, calls))]);
        for (name, direction) in [
            ("f0", TraversalDirection::Out),
            ("f1", TraversalDirection::In),
        ] {
            let evidence = OccurrenceFlowEvidence::new(&index, &context).expect("evidence");
            let mut evidence = evidence.ending_at(Some(Instant::now()));
            let symbol = SymbolAddress::parse(&format!("{JAVASCRIPT}#{name}")).expect("symbol");
            let visits = evidence.fqdn_visits(&symbol).expect("visit");
            assert_eq!(
                evidence.claims(&visits[0], direction).err(),
                refused.then_some(SymbolUnavailableReason::ResultBound),
                "{calls} calls, {direction:?}"
            );
        }
    }
}

/// Every visit passes all uses of its file, so many visits of one file take long after it is
/// read.
#[test]
fn the_visits_of_a_file_already_read_end_with_the_walk() {
    const FUNCTIONS: usize = 100;
    let (index, _root) = indexed(&[("main.mjs", &chain(FUNCTIONS, 1))]);
    let context = context();
    let evidence = OccurrenceFlowEvidence::new(&index, &context).expect("evidence");
    let mut evidence = evidence.ending_at(Some(Instant::now()));
    let mut answers = (0..FUNCTIONS).map(|index| {
        let symbol = SymbolAddress::parse(&format!("{JAVASCRIPT}#f{index}")).expect("symbol");
        let visits = evidence.fqdn_visits(&symbol).expect("visit");
        evidence.claims(&visits[0], TraversalDirection::Out)
    });
    let first = answers.next().expect("a first visit");
    assert!(!first.expect("a small file").records.is_empty());
    assert_eq!(
        answers.find_map(Result::err),
        Some(SymbolUnavailableReason::ResultBound)
    );
}

/// `symbols` shows the module of a file at the span of the whole file.
#[test]
fn the_span_of_a_file_selects_its_module() {
    let body = "import { finish } from './finish';\nfinish();\n";
    let files = [
        ("main.ts", body),
        ("finish.ts", "export function finish() {}\n"),
    ];
    let (index, _root) = indexed(&files);
    let context = context();
    let mut evidence = OccurrenceFlowEvidence::new(&index, &context).expect("evidence");
    let source = |end: usize| {
        let source = format!("rift://source?namespace=local&path=main.ts#0-{end}");
        SourceAddress::parse(&source).expect("source")
    };
    let module = evidence
        .symbol_visits(&request(TYPESCRIPT))
        .expect("the module by its address");
    let visits = evidence
        .source_visits(&source(body.len()))
        .expect("the module by its source");
    assert_eq!(visits, module);
    let claims = evidence
        .claims(&visits[0], TraversalDirection::Out)
        .expect("claims of the module");
    assert!(claims.records.iter().any(|record| {
        record.kinds.contains(&EdgeKind::Calls)
            && record.target.symbol.as_str() == "rift://symbol/typescript/finish#finish"
    }));
    assert_eq!(
        evidence.source_visits(&source(body.len() - 1)),
        Err(SymbolUnavailableReason::NoResultsFound),
        "a part of a file is no module"
    );
}
