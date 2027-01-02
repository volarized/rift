//! Lookups that ask for one another: each ends, and the work of a chain is in proportion to
//! its length.
//!
//! A lookup without an end overflows the stack, which ends the test process and not the test
//! alone.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt::Write as _;

use rift_core::ReferenceRole;

use super::rust_passes_ahead::with_workers;
use super::{resolution, resolution_by, target};
use crate::static_resolution::{File, Index, StaticResolution, Work, resolve_by};

const PACKAGE: (&str, &str) = (
    "package.json",
    r#"{"name":"app","version":"0.1.0","type":"module"}"#,
);

/// One lookup of a call, with the work it took.
type Lookup<'lookup> = dyn for<'source> Fn(&Index<'source>, &File<'source>, &rift_syntax::StaticCall, &mut Work) -> usize
    + 'lookup;

/// The work `lookup` takes on each call of one file, each call on its own: the most that
/// one of them takes.
fn most_work(
    (language, path, source): (&str, &str, &str),
    metadata: (&str, &str),
    lookup: &Lookup<'_>,
) -> usize {
    let most = Cell::new(None);
    resolution_by(
        language,
        &[(path, source)],
        &[metadata],
        &|graph, documents, input| {
            resolve_by(graph, (documents, &[]), input, |index, _, _| {
                let file = index.files.get(path).expect("the file");
                let work = file.facts.calls().iter().map(|call| {
                    let mut work = Work::new();
                    lookup(index, file, call, &mut work)
                });
                most.set(work.max());
            })
        },
    );
    most.get().expect("a call")
}

fn javascript_work(source: &str) -> usize {
    most_work(
        ("javascript", "src/index.js", source),
        PACKAGE,
        &|index, file, call, work| {
            index.javascript_call(file, call, work);
            work.used
        },
    )
}

/// Whether a call of the fixture has a target that ends with `name`.
fn calls(result: &StaticResolution, name: &str) -> bool {
    result.occurrences.iter().any(|occurrence| {
        occurrence.role == ReferenceRole::Call && target(occurrence).ends_with(name)
    })
}

#[test]
fn computed_writes_do_not_walk_nested_subscripts() {
    use crate::static_resolution::{AssignmentTargets, SUBSCRIPT_STEPS};

    let mut source = "o.p.q[".repeat(256);
    source.push('0');
    source.push_str(&"]=0".repeat(256));
    let mut targets = AssignmentTargets::default();
    SUBSCRIPT_STEPS.set(0);
    for at in 0..256 {
        let start = at * "o.p.q[".len();
        let end = source.len() - at * "]=0".len() - 2;
        targets.add(&source[start..end], 0, at, |_| None);
    }
    assert!(targets.member_writes.is_empty());
    let steps = SUBSCRIPT_STEPS.get();
    assert!(steps <= source.len(), "{steps} characters read");
    for (at, literal) in ["o[ 'run' ]", r#"o?.["run"]"#, "o[`run`]"]
        .iter()
        .enumerate()
    {
        targets.add(literal, 0, at, |_| None);
    }
    assert_eq!(targets.writes_to("run", 0).collect::<Vec<_>>(), [0, 1, 2]);
}

#[test]
fn member_calls_visit_only_writes_that_can_replace_the_member() {
    let source = |count: usize| {
        let mut source = String::from("class Task { run() {} }\n");
        for at in 0..count {
            writeln!(source, "other.p{at}=0;").expect("write assignment");
        }
        source.push_str("other.prototype = {}; other.run = 1; other.constructor = null;\n");
        source.push_str("function go() { new Task().run(); }\n");
        source
    };
    let small = javascript_work(&source(1));
    let large = source(12_000);
    let work = most_work(
        ("javascript", "src/index.js", &large),
        PACKAGE,
        &|index, file, call, work| {
            let writes = file.assignments.writes_to("run", 0).collect::<Vec<_>>();
            assert_eq!(writes, [12_000, 12_001, 12_002]);
            index.javascript_call(file, call, work);
            work.used
        },
    );
    assert!(work <= small + 10, "{small} steps grew to {work}");
    let result = resolution("javascript", &[("src/index.js", &large)], &[PACKAGE]);
    assert!(calls(&result, "#Task/run"));

    // Writes to this owner and writes that can concern any owner interleave.
    let mut targets = crate::static_resolution::AssignmentTargets::default();
    for (at, target) in [
        "Task.run",
        "this.prototype",
        "other.run",
        "Task.constructor",
        "this.run",
        "other.prototype",
    ]
    .into_iter()
    .enumerate()
    {
        targets.add(target, 0, at, |name| match name {
            "Task" => Some(1),
            "other" => Some(2),
            _ => None,
        });
    }
    targets.member_writes.sort_unstable();
    assert_eq!(
        targets.writes_to("run", 1).collect::<Vec<_>>(),
        [0, 1, 3, 4]
    );
    assert_eq!(
        targets.writes_to("run", 2).collect::<Vec<_>>(),
        [1, 2, 4, 5]
    );
}

#[test]
fn member_calls_visit_only_writes_to_possible_receivers() {
    use crate::static_resolution::javascript_members::WRITE_VISITS;

    let visits = |count: usize| {
        let mut source = String::from("class Task { run() {} }\nconst other = {};\n");
        source.push_str(&"other.run = 0;\n".repeat(count));
        // This receiver needs a class lookup. It must still be checked for each call.
        source.push_str("class Peer { clear() { this.run = 0; } }\nfunction go() {\n");
        source.push_str(&"new Task().run();\n".repeat(count));
        source.push_str("}\n");
        let read = Cell::new(0);
        most_work(
            ("javascript", "src/index.js", &source),
            PACKAGE,
            &|index, file, call, work| {
                WRITE_VISITS.set(0);
                index.javascript_call(file, call, work);
                read.set(read.get() + WRITE_VISITS.get());
                work.used
            },
        );
        let result = resolution("javascript", &[("src/index.js", &source)], &[PACKAGE]);
        assert_eq!(call_count(&result, "#Task/run"), count);
        read.get()
    };
    let small = visits(64);
    let large = visits(128);
    assert_eq!((small, large), (64, 128));
}

#[test]
fn ecmascript_values_that_depend_on_themselves_end() {
    let rest = "class Zed { static read() {} }\nexport function run() { Zed.read(); A.go(); }\n";
    for source in [
        "class A extends A.B {}\n",
        "class A extends B.X {}\nclass B extends A.Y {}\n",
        "class A extends A.B { constructor() { super(); } go() { super.go(); } }\n",
        "class A { static m() {} }\nconst q = new A.m();\nq.m = 1;\nA.m();\n",
    ] {
        let source = format!("{source}{rest}");
        let result = resolution("javascript", &[("src/index.js", &source)], &[PACKAGE]);
        assert!(calls(&result, "#Zed/read"), "{source}: {result:?}");
    }
    let source = "namespace N { export class A extends N.A.B {} }\n\
                  class Zed { static read() {} }\n\
                  export function run() { N.A.go(); Zed.read(); }\n";
    let result = resolution("typescript", &[("src/index.ts", source)], &[PACKAGE]);
    assert!(calls(&result, "#Zed/read"), "{result:?}");
}

#[test]
fn ecmascript_chains_take_work_in_proportion_to_their_length() {
    let bases = |links: usize| {
        let mut source = "class A0 {}\n".to_owned();
        for link in 0..links {
            writeln!(source, "class A{} extends A{link}.X {{}}", link + 1).expect("source");
        }
        writeln!(source, "export function run() {{ A{links}.go(); }}").expect("source");
        source
    };
    let values = |links: usize| {
        let mut source = "export function run(a0) {\n".to_owned();
        for link in 0..links {
            writeln!(source, "  const a{} = a{link}.f();", link + 1).expect("source");
        }
        writeln!(source, "  a{links}.go();\n}}").expect("source");
        source
    };
    let constructed = |links: usize| {
        let mut source = "class K {}\nconst a0 = new K();\n".to_owned();
        for link in 0..links {
            writeln!(source, "const a{} = new a{link}.X();", link + 1).expect("source");
        }
        writeln!(source, "a{links}.go();").expect("source");
        source
    };
    let shapes: [&dyn Fn(usize) -> String; 3] = [&bases, &values, &constructed];
    for (shape, chain) in shapes.into_iter().enumerate() {
        let (short, long) = (javascript_work(&chain(10)), javascript_work(&chain(40)));
        // Every class also reads the heritage of its file, which grows with the chain.
        assert!(long < short * 64, "shape {shape}: {long} after {short}");
    }
}

/// A class whose method gives a value of the same class, and a function that chains `links`
/// calls of it: each through a name of its own, or all in one expression.
fn ecmascript_links(language: &str, links: usize) -> [String; 2] {
    let class = if language == "typescript" {
        "class K { a(): K { return this; } go(): void {} }"
    } else {
        "class K { a() { return new K(); } go() {} }"
    };
    let start = format!("{class}\nexport function run() {{\n  const a0 = new K();\n");
    let mut names = start.clone();
    for link in 0..links {
        writeln!(names, "  const a{} = a{link}.a();", link + 1).expect("source");
    }
    writeln!(names, "  a{links}.go();\n}}").expect("source");
    let calls = ".a()".repeat(links);
    let expression = format!("{start}  a0{calls}.go();\n}}\n");
    [names, expression]
}

/// Every link of a chain keeps its edge, however many come before it.
#[test]
fn ecmascript_values_are_known_to_the_end_of_a_long_chain() {
    const LINKS: usize = 200;
    for (language, path) in [
        ("typescript", "src/index.ts"),
        ("javascript", "src/index.js"),
    ] {
        for source in ecmascript_links(language, LINKS) {
            let result = resolution(language, &[(path, &source)], &[PACKAGE]);
            assert_eq!(call_count(&result, "#K/a"), LINKS, "{source}");
            assert_eq!(call_count(&result, "#K/go"), 1, "{source}");
        }
    }
}

/// Once a call is known, checking a plain return type needs no more binding lookups.
#[test]
fn a_plain_method_does_not_read_its_receiver_again_for_type_arguments() {
    let [source, _] = ecmascript_links("typescript", 10);
    let extra = most_work(
        ("typescript", "src/index.ts", &source),
        PACKAGE,
        &|index, file, call, work| {
            let callee = index.javascript_call(file, call, work).expect("known call");
            if callee.symbol.name != "a" {
                return 0;
            }
            let before = work.used;
            assert!(
                index
                    .javascript_generic_call(file, call.range, work)
                    .is_none()
            );
            work.used - before
        },
    );
    assert_eq!(extra, 0);
}

/// Count the whole file, including the calls and names each worker reads for its piece.
/// The stack holds a bounded part of the chain even when one worker reads all the calls.
#[test]
fn ecmascript_values_end_after_thousands_of_links() {
    let pass = |links: usize| {
        let [source, _] = ecmascript_links("typescript", links);
        let used = Cell::new(0);
        let result = resolution_by(
            "typescript",
            &[("src/index.ts", &source)],
            &[PACKAGE],
            &|graph, documents, input| {
                resolve_by(graph, (documents, &[]), input, |index, work, resolution| {
                    index.resolve_files(work, resolution);
                    used.set(work.used);
                })
            },
        );
        assert_eq!(call_count(&result, "#K/a"), links);
        assert_eq!(call_count(&result, "#K/go"), 1);
        used.get()
    };
    let (small, large) = (pass(1_000), pass(5_000));
    assert!(large < small * 6, "{large} after {small}");

    let read = |links: usize| {
        let [source, _] = ecmascript_links("typescript", links);
        let pass = RefCell::new(Work::new());
        most_work(
            ("typescript", "src/index.ts", &source),
            PACKAGE,
            &|index, file, call, _| {
                let mut work = pass.borrow_mut();
                index.javascript_call(file, call, &mut work);
                work.javascript_reads.read
            },
        )
    };
    let (short, long) = (read(100), read(1_000));
    assert!(long < short * 20, "{long} after {short}");
}

/// Chains, circles, and chains that lead into circles.
const TANGLED: &str = "class A extends B.X { go() { super.go(); } }\n\
    class B extends A.Y { go() {} static X = class { go() {} } }\n\
    class K { a() { return new K(); } go() {} }\n\
    class P { q = new P.r(); static r = class extends P.r {} ; go() {} }\n\
    function one() { return two(); }\nfunction two() { return one(); }\n\
    function made() { return new K(); }\n\
    export function run() {\n  const x = one(); x.go();\n  const y = two(); y.go();\n  \
    A.go(); B.go(); new A().go(); new B().go(); new P().go(); new P().q.go();\n  \
    const a = made(); a.a().a().go(); a.go();\n  const v = w.a(); const w = v.a(); v.go(); w.go();\n}\n";

/// Several workers that share the calls of a file give the rows of one.
#[test]
fn ecmascript_chains_give_the_same_rows_with_any_number_of_workers() {
    let [names, _] = ecmascript_links("javascript", 1_500);
    let source = format!("{TANGLED}{}", beside(&names));
    let rows = |workers| {
        let (mut result, capture) = with_workers(workers, || {
            let result = resolution("javascript", &[("src/index.js", &source)], &[PACKAGE]);
            (result, crate::test_capture::static_key(&source))
        });
        assert_eq!(call_count(&result, "#L/a"), 1_500);
        // Each pool captures the same source anew. Compare its rows by project path.
        for mut row in std::mem::take(&mut result.occurrences).iter().cloned() {
            assert_eq!(row.source_identity, capture);
            row.source_identity =
                crate::test_capture::static_key(row.binding.unit().key().as_str());
            result.occurrences.push(row);
        }
        format!("{result:?}")
    };
    assert_eq!(rows(1), rows(4));
}

/// The same chain with a class and a function of its own.
fn beside(source: &str) -> String {
    source.replace('K', "L").replace(" run(", " other(")
}

/// No answer depends on the sites asked before it: each call has the target it has on its own,
/// in any order.
#[test]
fn ecmascript_answers_do_not_depend_on_the_order_of_the_sites() {
    let [names, expression] = ecmascript_links("javascript", 60);
    let both = format!("{TANGLED}{}", beside(&names));
    for source in [TANGLED, &names, &expression, &both] {
        let documents = [("src/index.js", source)];
        let is_compared = Cell::new(false);
        resolution_by(
            "javascript",
            &documents,
            &[PACKAGE],
            &|graph, documents, input| {
                resolve_by(graph, (documents, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("the file");
                    let calls = file.facts.calls();
                    let answer = |at: usize, work: &mut Work| {
                        let target = index.javascript_call(file, &calls[at], work)?;
                        Some(target.symbol.item_range)
                    };
                    let alone = (0..calls.len())
                        .map(|at| answer(at, &mut Work::new()))
                        .collect::<Vec<_>>();
                    // Forward, backward, and in steps that jump through the file.
                    for step in [1, calls.len() - 1, 7, 11] {
                        let mut work = Work::new();
                        for turn in 0..calls.len() * 2 {
                            let at = turn * step % calls.len();
                            assert_eq!(answer(at, &mut work), alone[at], "{step} {at}: {source}");
                        }
                    }
                    is_compared.set(alone.iter().any(Option::is_some));
                })
            },
        );
        assert!(is_compared.get(), "{source}");
    }
}

const CARGO: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
);

fn rust_work(source: &str) -> usize {
    most_work(
        ("rust", "src/lib.rs", source),
        CARGO,
        &|index, file, call, work| {
            index.rust().call(file, call, work);
            work.used
        },
    )
}

/// How many receiver owners the call that reads the most of them reads on its own.
fn rust_owners_read(source: &str) -> usize {
    most_work(
        ("rust", "src/lib.rs", source),
        CARGO,
        &|index, file, call, work| {
            index.rust().call(file, call, work);
            work.rust_owners.read
        },
    )
}

/// A type whose own `clone` is found, so that the standard one is not taken for it.
const CLONED: &str = "pub struct K;\nimpl K {\n    pub fn clone(&self) -> K { K }\n    \
                      pub fn go(&self) {}\n}\n";

/// Closures inside one another, each with a parameter whose type follows from the call that
/// takes the closure.
fn rust_closures(links: usize) -> String {
    let mut source = "pub struct N;\nimpl N {\n    \
                      pub fn with<T, F: FnOnce(T)>(&self, value: T, f: F) { f(value) }\n    \
                      pub fn end(&self) {}\n}\npub fn run(v0: N) {\n    "
        .to_owned();
    for link in 0..links {
        write!(source, "v{link}.with(v{link}, |v{}| ", link + 1).expect("source");
    }
    writeln!(source, "v{links}.end(){};\n}}", ")".repeat(links)).expect("source");
    source
}

#[test]
fn rust_receivers_asked_for_twice_are_read_once() {
    let clones = |value: &'static str| {
        move |links: usize| {
            let clones = ".clone()".repeat(links);
            format!("{CLONED}pub fn run(k: K) {{ let v = {value}{clones}; v.go(); }}\n")
        }
    };
    let (unknown, known) = (clones("unknown()"), clones("k"));
    let shapes: [&dyn Fn(usize) -> String; 3] = [&unknown, &known, &rust_closures];
    for (shape, chain) in shapes.into_iter().enumerate() {
        let (short, long) = (rust_owners_read(&chain(10)), rust_owners_read(&chain(60)));
        assert!(long < short * 16, "shape {shape}: {long} after {short}");
    }
    for (source, method) in [(known(5), "#K/go"), (rust_closures(5), "#N/end")] {
        let result = resolution("rust", &[("src/lib.rs", &source)], &[CARGO]);
        assert!(calls(&result, method), "{method}: {result:?}");
    }
}

/// Each macro call and each damaged place of a Rust file is an unread range. A lookup finds the
/// ones around a position in an index, which answers like a scan over all of them.
#[test]
fn rust_unread_ranges_are_indexed_and_answer_like_a_scan() {
    const PARTS: usize = 40;

    let part = "note!(v); let v = ; { note!(v); @ } leaf(); ";
    let source = format!(
        "fn leaf() {{}}\nfn draft() {{ {}}}\nfn top() {{ leaf(); }}\n",
        part.repeat(PARTS)
    );
    let blocked = Cell::new(0);
    resolution_by(
        "rust",
        &[("src/lib.rs", &source)],
        &[CARGO],
        &|graph, documents, input| {
            resolve_by(graph, (documents, &[]), input, |index, _, _| {
                let file = index.files.get("src/lib.rs").expect("the file");
                let ranges = file.unsupported().collect::<Vec<_>>();
                assert!(ranges.len() >= 4 * PARTS, "{}", ranges.len());
                assert_eq!(file.unread_ranges.len(), ranges.len());
                for (position, _) in source.char_indices() {
                    let position = u64::try_from(position).expect("position");
                    let mut around = file
                        .unread_ranges
                        .containing(position, position + 1)
                        .expect("ranges that nest");
                    let scanned = ranges.iter().any(|range| range.contains(position));
                    assert_eq!(around.next().is_some(), scanned, "{position}");
                    assert_eq!(file.blocked(position), scanned, "{position}");
                    blocked.set(blocked.get() + usize::from(scanned));
                }
            })
        },
    );
    assert!((1..source.len()).contains(&blocked.get()), "{source}");
}

/// A type whose method gives a value of the same type.
const LINKED: &str = "pub struct K;\nimpl K {\n    pub fn next(&self) -> K { K }\n    \
                      pub fn go(&self) {}\n}\n";

/// How many calls of the fixture have a target that ends with `name`.
fn call_count(result: &StaticResolution, name: &str) -> usize {
    let calls = result.occurrences.iter().filter(|occurrence| {
        occurrence.role == ReferenceRole::Call && target(occurrence).ends_with(name)
    });
    let ranges = calls.map(|occurrence| {
        let range = occurrence.binding.range();
        (range.start(), range.end())
    });
    ranges.collect::<BTreeSet<_>>().len()
}

/// A function that takes `v0` and gives each value a name of its own, each one `link` of the
/// name before it.
fn rust_locals(links: usize, link: impl Fn(&str) -> String) -> String {
    let mut source = format!("{LINKED}pub fn run(v0: K) {{\n");
    for at in 0..links {
        writeln!(source, "let v{}={};", at + 1, link(&format!("v{at}"))).expect("source");
    }
    writeln!(source, "v{links}.go();\n}}").expect("source");
    source
}

/// Every link of a chain keeps its type, however many come before it.
#[test]
fn rust_receivers_are_known_to_the_end_of_a_long_chain() {
    const LINKS: usize = 200;
    // Each closure is several levels of syntax, of which a file may nest a few hundred.
    const CLOSURES: usize = 120;

    let methods = rust_locals(LINKS, |value| format!("{value}.next()"));
    let paths = rust_locals(LINKS, |value| format!("K::next(&{value})"));
    let names = rust_locals(LINKS, str::to_owned);
    let one_name = format!(
        "{LINKED}pub fn run(v: K) {{\n{}v.go();\n}}\n",
        "let v = v.next();\n".repeat(LINKS)
    );
    let one_expression = format!(
        "{LINKED}pub fn run(v: K) {{ v{}.go(); }}\n",
        ".next()".repeat(LINKS)
    );
    let clones = format!(
        "{CLONED}pub fn run(v: K) {{ v{}.go(); }}\n",
        ".clone()".repeat(LINKS)
    );
    let standard_clones = format!(
        "{LINKED}pub fn run(v: K) {{ v{}.go(); }}\n",
        ".clone()".repeat(LINKS)
    );
    let shapes = [
        (&methods, "#K/next", LINKS),
        (&paths, "#K/next", LINKS),
        (&names, "#K/go", 1),
        (&one_name, "#K/next", LINKS),
        (&one_expression, "#K/next", LINKS),
        (&clones, "#K/clone", LINKS),
        (&standard_clones, "#K/go", 1),
    ];
    for (source, method, count) in shapes {
        let result = resolution("rust", &[("src/lib.rs", source)], &[CARGO]);
        assert_eq!(call_count(&result, method), count, "{source}");
        assert_eq!(call_count(&result, "#K/go"), 1, "{source}");
    }
    let closures = rust_closures(CLOSURES);
    let result = resolution("rust", &[("src/lib.rs", &closures)], &[CARGO]);
    assert_eq!(call_count(&result, "#N/with"), CLOSURES);
    assert_eq!(call_count(&result, "#N/end"), 1);
}

/// One name stands for another value after each `let`, in a block of its own and as the
/// parameter of a closure. Each use has the type of the value it stands for there.
#[test]
fn rust_receivers_of_one_name_keep_their_own_types() {
    const PAIRS: usize = 100;

    let source = format!(
        "pub struct A;\npub struct B;\n\
         impl A {{\n    pub fn step(&self) -> B {{ B }}\n    \
         pub fn with<T, F: FnOnce(T)>(&self, value: T, f: F) {{ f(value) }}\n}}\n\
         impl B {{ pub fn step(&self) -> A {{ A }} }}\n\
         pub fn run(v: A, w: B) {{\n{}\
         {{ let v = w.step(); v.step(); }}\n\
         v.with(w, |v| {{ v.step(); }});\nv.step();\n}}\n",
        "let v = v.step();\nlet v = v.step();\n".repeat(PAIRS)
    );
    let result = resolution("rust", &[("src/lib.rs", &source)], &[CARGO]);
    let steps = result.occurrences.iter().filter_map(|occurrence| {
        let owner = target(occurrence).strip_suffix("/step")?;
        (occurrence.role == ReferenceRole::Call).then(|| {
            (
                occurrence.binding.range().start(),
                &owner[owner.len() - 1..],
            )
        })
    });
    let steps = steps.collect::<BTreeSet<_>>();
    let owners = steps.into_iter().map(|(_, owner)| owner);
    let mut expected = ["A", "B"].repeat(PAIRS);
    expected.extend(["B", "A", "B", "A"]);
    assert_eq!(owners.collect::<Vec<_>>(), expected);
}

/// The stack holds a bounded part of a chain, and each owner is read about once for all the
/// calls of a file. These files are large enough for several workers to share their calls.
#[test]
fn rust_receivers_end_after_thousands_of_links() {
    /// The longest chains of each kind that a fixture has room for.
    const NAMES: usize = 20_000;
    const CALLS: usize = 10_000;

    // Three characters that are no keyword, since the second one is no small letter.
    let name = |at: usize| {
        let digit = |value: usize| {
            let digit = u32::try_from(value % 36).expect("a digit");
            char::from_digit(digit, 36).expect("a digit")
        };
        let (second, third) = (digit(at / 36), digit(at));
        let first = digit(10 + at / (36 * 36));
        format!("{first}{}{third}", second.to_ascii_uppercase())
    };
    let mut names = format!("{LINKED}pub fn run({}: K) {{\n", name(0));
    for at in 0..NAMES {
        write!(names, "let {}={};", name(at + 1), name(at)).expect("source");
    }
    write!(names, "{}.go(); }}", name(NAMES)).expect("source");
    let result = resolution("rust", &[("src/lib.rs", &names)], &[CARGO]);
    assert_eq!(call_count(&result, "#K/go"), 1);

    let calls = rust_locals(CALLS, |value| format!("{value}.next()"));
    let result = resolution("rust", &[("src/lib.rs", &calls)], &[CARGO]);
    assert_eq!(call_count(&result, "#K/next"), CALLS);
    assert_eq!(call_count(&result, "#K/go"), 1);

    // The last call alone reads the whole chain, and all the calls of a pass read no more.
    let source = rust_locals(1_000, |value| format!("{value}.next()"));
    let alone = rust_owners_read(&source);
    let pass = RefCell::new(Work::new());
    let together = most_work(
        ("rust", "src/lib.rs", &source),
        CARGO,
        &|index, file, call, _| {
            let mut work = pass.borrow_mut();
            index.rust().call(file, call, &mut work);
            work.rust_owners.read
        },
    );
    assert!(alone < 6_000, "{alone}");
    assert!(together < 6_000, "{together}");
}

/// Count all the reads, including those of calls that start with separate work.
/// Also ask for the last call first on a fresh file, with no earlier answers.
#[test]
fn rust_local_chain_work_grows_with_the_number_of_links() {
    let reads = |links, last_only: bool| {
        let source = rust_locals(links, |value| format!("{value}.next()"));
        let total = Cell::new(0);
        let calls = Cell::new(0);
        most_work(
            ("rust", "src/lib.rs", &source),
            CARGO,
            &|index, file, call, work| {
                let rift_syntax::StaticCallee::Member { member, .. } = call.callee else {
                    panic!("expected a method call");
                };
                if !last_only || file.text(member) == Some("go") {
                    let method = index.rust().call(file, call, work).expect("known method");
                    assert_eq!(Some(method.symbol.name.as_str()), file.text(member));
                    total.set(total.get() + work.rust_owners.read);
                    calls.set(calls.get() + 1);
                }
                work.rust_owners.read
            },
        );
        assert_eq!(calls.get(), if last_only { 1 } else { links + 1 });
        total.get()
    };
    let cold = reads(1_000, true);
    assert!(
        (1_000..6_000).contains(&cold),
        "{cold} reads of the last call"
    );
    let (short, long) = (reads(100, false), reads(200, false));
    assert!(
        short > 0 && long <= short * 2 + 4,
        "{long} reads after {short}"
    );
}

#[test]
fn rust_unresolved_method_chains_share_completed_probes() {
    let probes = |links| {
        let source = rust_locals(links, |value| format!("{value}.missing()"));
        let total = Cell::new(0);
        most_work(
            ("rust", "src/lib.rs", &source),
            CARGO,
            &|index, file, call, work| {
                assert!(index.rust().call(file, call, work).is_none());
                total.set(total.get() + work.rust_owners.probes);
                work.rust_owners.probes
            },
        );
        total.get()
    };
    let (short, long) = (probes(50), probes(100));
    assert!(
        short > 0 && long <= 2 * short + 4,
        "{long} probes after {short}"
    );
}

#[test]
fn rust_type_aliases_written_twice_are_compared_once() {
    let aliases = |levels: usize| {
        let mut source = "pub type A0 = u8;\npub type B0 = u8;\n".to_owned();
        for level in 0..levels {
            let next = level + 1;
            writeln!(source, "pub type A{next} = (A{level}, A{level});").expect("source");
            writeln!(source, "pub type B{next} = (B{level}, B{level});").expect("source");
        }
        writeln!(
            source,
            "pub struct S<T>(T);\nimpl S<A{levels}> {{ pub fn go(&self) {{}} }}\n\
             impl S<u16> {{ pub fn go(&self) {{}} }}\npub fn run(x: &S<B{levels}>) {{ x.go(); }}"
        )
        .expect("source");
        source
    };
    let (short, long) = (rust_work(&aliases(10)), rust_work(&aliases(40)));
    assert!(long < short * 64, "{long} after {short}");
    let source = aliases(20);
    let result = resolution("rust", &[("src/lib.rs", &source)], &[CARGO]);
    assert!(calls(&result, "#S/go"), "{result:?}");
}

/// Each import is found by its place in the file, not among all the others.
#[test]
fn rust_imports_charge_work_in_proportion_to_their_file() {
    let pass = |imports: usize| {
        let mut source = "pub mod m { pub struct One; }\n".to_owned();
        for import in 0..imports {
            writeln!(
                source,
                "use crate::m::One as N{import};\nuse absent::a::B{import};"
            )
            .expect("source");
        }
        let used = Cell::new(0);
        let result = resolution_by(
            "rust",
            &[("src/lib.rs", source.as_str())],
            &[CARGO],
            &|graph, documents, input| {
                resolve_by(graph, (documents, &[]), input, |index, work, resolution| {
                    index.resolve_files(work, resolution);
                    used.set(work.used);
                })
            },
        );
        let found = result.occurrences.iter().filter(|occurrence| {
            occurrence.role == ReferenceRole::Import && target(occurrence).ends_with("One")
        });
        assert!(found.count() >= imports, "{result:?}");
        used.get()
    };
    let (small, large) = (pass(50), pass(200));
    assert!(large < small * 6, "{large} is not in proportion to {small}");
}

fn python_work(source: &str) -> usize {
    most_work(
        ("python", "main.py", source),
        ("pyproject.toml", "[project]\nname = \"app\"\n"),
        &|index, file, call, work| {
            index.edge_python_call(file, call, work);
            work.used
        },
    )
}

const LEAF: &str = "class K:\n    def go(self):\n        pass\n\n\n";

/// Lists that each take the elements of the next one, `appends` times.
fn python_lists(levels: usize, appends: usize) -> String {
    let mut source = format!("{LEAF}def run():\n    v{levels} = []\n    v{levels}.append(K())\n");
    for level in (0..levels).rev() {
        let next = level + 1;
        writeln!(source, "    v{level} = []\n    for x{next} in v{next}:").expect("source");
        source.push_str(&format!("        v{level}.append(x{next})\n").repeat(appends));
    }
    source.push_str("    for x0 in v0:\n        x0.go()\n");
    source
}

/// Names that each take the value of the one before, in every one of `branches`.
fn python_joins(levels: usize, branches: usize) -> String {
    let mut source = format!("{LEAF}def run(c):\n    x0 = K()\n");
    for level in 0..levels {
        for branch in 0..branches {
            let word = if branch == 0 { "if" } else { "elif" };
            let next = level + 1;
            writeln!(source, "    {word} c:\n        x{next} = x{level}").expect("source");
        }
    }
    writeln!(source, "    x{levels}.go()").expect("source");
    source
}

#[test]
fn python_values_asked_for_again_are_read_once() {
    let lists = |appends: usize| python_work(&python_lists(5, appends));
    let (short, long) = (lists(3), lists(9));
    assert!(long < short * 27, "lists: {long} after {short}");
    let joins = |branches: usize| python_work(&python_joins(8, branches));
    let (short, long) = (joins(2), joins(4));
    assert!(long < short * 16, "joins: {long} after {short}");
    for source in [python_lists(2, 3), python_joins(3, 2)] {
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert!(calls(&result, "#K/go"), "{source}: {result:?}");
    }
}

/// A class whose method gives a value of the same class.
const PYTHON_LINKED: &str = "class K:\n    def a(self) -> 'K':\n        return self\n\n    \
                             def go(self):\n        pass\n\n    def end(self):\n        pass\n\n\n";

/// A function that takes `k0` and gives each value a name of its own, each one `link` of the
/// name before it.
fn python_locals(links: usize, link: impl Fn(&str) -> String) -> String {
    let mut source = format!("{PYTHON_LINKED}def run(k0: K):\n");
    for at in 0..links {
        writeln!(source, "    k{} = {}", at + 1, link(&format!("k{at}"))).expect("source");
    }
    writeln!(source, "    k{links}.go()").expect("source");
    source
}

/// Every link of a chain keeps its class, however many come before it.
#[test]
fn python_receivers_are_known_to_the_end_of_a_long_chain() {
    const LINKS: usize = 200;

    let methods = python_locals(LINKS, |value| format!("{value}.a()"));
    let names = python_locals(LINKS, str::to_owned);
    let one_name = format!(
        "{PYTHON_LINKED}def run(k: K):\n{}    k.go()\n",
        "    k = k.a()\n".repeat(LINKS)
    );
    let one_expression = format!(
        "{PYTHON_LINKED}def run(k: K):\n    k{}.go()\n",
        ".a()".repeat(LINKS)
    );
    for (source, links) in [
        (&methods, LINKS),
        (&names, 0),
        (&one_name, LINKS),
        (&one_expression, LINKS),
    ] {
        let result = resolution("python", &[("main.py", source)], &[]);
        assert_eq!(call_count(&result, "#K/a"), links, "{source}");
        assert_eq!(call_count(&result, "#K/go"), 1, "{source}");
    }
    let joined = python_joins(LINKS, 2);
    let result = resolution("python", &[("main.py", &joined)], &[]);
    assert_eq!(call_count(&result, "#K/go"), 1);
}

/// Functions that each return what the next one returns, the last one a new object.
fn python_forwards(links: usize) -> String {
    let mut source = LEAF.to_owned();
    for at in 0..links {
        writeln!(source, "def f{at}():\n    return f{}()\n\n", at + 1).expect("source");
    }
    writeln!(source, "def f{links}():\n    return K()\n\n").expect("source");
    source.push_str("def run():\n    f0().go()\n");
    source
}

/// Neither a chain of functions nor one of methods needs a written return type.
#[test]
fn python_returned_classes_are_known_to_the_end_of_a_long_chain() {
    const LINKS: usize = 200;

    let result = resolution("python", &[("main.py", &python_forwards(LINKS))], &[]);
    assert_eq!(call_count(&result, "#K/go"), 1);
    let (short, long) = (
        python_work(&python_forwards(40)),
        python_work(&python_forwards(400)),
    );
    assert!(long < short * 16, "{long} after {short}");

    let below = |source: String| {
        let source = source.replacen(" -> 'K'", "", 1);
        // Each link is called on a class below the one that declares the method.
        let source = source.replacen("def run(k", "class L(K):\n    pass\n\n\ndef run(k", 1);
        source.replacen("K):\n    k", "L):\n    k", 1)
    };
    let names = below(python_locals(LINKS, |value| format!("{value}.a()")));
    let one_expression = below(format!(
        "{PYTHON_LINKED}def run(k: K):\n    k{}.go()\n",
        ".a()".repeat(LINKS)
    ));
    for source in [names, one_expression] {
        assert!(source.contains("L):\n    k"), "{source}");
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert_eq!(call_count(&result, "#K/a"), LINKS, "{source}");
        assert_eq!(call_count(&result, "#K/go"), 1, "{source}");
    }
}

/// A member written through the last name of a chain is replaced for its class, and for no
/// other. A write whose receiver is not read yet does not count as a write of another class.
#[test]
fn python_member_writes_are_known_to_the_end_of_a_long_chain() {
    const READ: &str = "\n\ndef other(k: K):\n    k.end()\n";

    for links in [1, 200] {
        let written = python_locals(links, |value| format!("{value}.a()"));
        let written = format!("{written}    k{links}.end = None\n");
        let replaced = format!("{written}{READ}");
        let result = resolution("python", &[("main.py", &replaced)], &[]);
        assert_eq!(call_count(&result, "#K/end"), 0, "{links}");
        assert_eq!(call_count(&result, "#K/go"), 1, "{links}");
        // The same chain of another class.
        let kept = format!("{PYTHON_LINKED}{}{READ}", written.replace('K', "L"));
        let result = resolution("python", &[("main.py", &kept)], &[]);
        assert_eq!(call_count(&result, "#K/end"), 1, "{links}");
        assert_eq!(call_count(&result, "#L/go"), 1, "{links}");
    }
}

/// The stack holds a bounded part of a chain, and the work grows with its length alone.
#[test]
fn python_receivers_end_after_thousands_of_links() {
    const LINKS: usize = 2_000;

    let chain = |links| python_locals(links, |value| format!("{value}.a()"));
    let result = resolution("python", &[("main.py", &chain(LINKS))], &[]);
    assert_eq!(call_count(&result, "#K/a"), LINKS);
    assert_eq!(call_count(&result, "#K/go"), 1);
    // The last call alone reads the whole chain.
    let (short, long) = (python_work(&chain(40)), python_work(&chain(400)));
    assert!(long < short * 16, "{long} after {short}");
    // All the calls of a pass share the names they read.
    let source = chain(400);
    let pass = RefCell::new(Work::new());
    let together = most_work(
        ("python", "main.py", &source),
        ("pyproject.toml", "[project]\nname = \"app\"\n"),
        &|index, file, call, _| {
            let mut work = pass.borrow_mut();
            index.edge_python_call(file, call, &mut work);
            work.used
        },
    );
    assert!(together < long * 16, "{together} after {long}");
}

/// Names that follow from each other in a circle end, and leave the reads behind them alone.
#[test]
fn python_names_that_depend_on_themselves_end() {
    for links in [1, 5, 100] {
        let mut source = format!("{PYTHON_LINKED}def run(k0: K, rows):\n    for row in rows:\n");
        for at in 0..links {
            writeln!(source, "        k{} = k{at}.a()", at + 1).expect("source");
        }
        writeln!(source, "        k0 = k{links}\n        k0.go()\n").expect("source");
        source.push_str("\ndef other(k: K):\n    k.a().end()\n");
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert_eq!(call_count(&result, "#K/end"), 1, "{links}");
    }
}

/// The receiver context distinguishes a known own class from an unknown object.
#[test]
fn python_a_method_keeps_its_known_own_receiver() {
    let source = "class Root:\n    def make(self): return self\n";
    resolution_by(
        "python",
        &[("main.py", source)],
        &[],
        &|graph, documents, input| {
            resolve_by(graph, (documents, &[]), input, |index, work, _| {
                let file = index.files.get("main.py").expect("file");
                let class = file.qualified_target("Root").expect("class");
                let method = file.qualified_target("Root.make").expect("method");
                assert!(
                    index
                        .python_method_receiver(method, class, Some(class), work)
                        .is_some()
                );
            })
        },
    );
}

/// Index proofs do not turn an ordinary read of several assignments into a binding.
#[test]
fn python_integer_proofs_leave_ordinary_reads_blocked() {
    let source = "X = 1\nX = 2\nX\nclass Holder:\n    X = 1\n    X = 2\n    value = X\n\
        def use(values: list[K]):\n    X = 1\n    X = 2\n    values[X].go()\n";
    resolution_by(
        "python",
        &[("main.py", source)],
        &[],
        &|graph, documents, input| {
            resolve_by(graph, (documents, &[]), input, |index, work, _| {
                let file = index.files.get("main.py").expect("file");
                for marker in ["\nX\n", "= X\n", "[X]"] {
                    let offset =
                        source.find(marker).expect("read") + marker.find('X').expect("name");
                    assert!(
                        matches!(
                            index.python_binding(file, "X", offset as u64, work),
                            crate::static_resolution::Binding::Blocked
                        ),
                        "{marker}"
                    );
                }
            })
        },
    );
}

/// Repeated integer bindings share their proofs without changing the lookup bounds.
#[test]
fn python_integer_alias_proofs_take_work_in_proportion_to_the_chain() {
    let source = |length| {
        let mut source = format!("{LEAF}def use(values: list[K]):\n    index_0 = 0\n");
        for step in 1..=length {
            let before = step - 1;
            writeln!(
                source,
                "    index_{step} = index_{before}\n    index_{step} = index_{before}"
            )
            .expect("source");
        }
        writeln!(source, "    values[index_{length}].go()").expect("source");
        source
    };
    let used = |length| {
        let source = source(length);
        assert!(calls(
            &resolution("python", &[("main.py", &source)], &[]),
            "#K/go"
        ));
        most_work(
            ("python", "main.py", &source),
            ("pyproject.toml", "[project]\nname = 'app'\n"),
            &|index, file, call, work| {
                assert!(index.edge_python_call(file, call, work).is_some());
                assert_eq!(
                    work.python_reads.refusals,
                    crate::static_resolution::python_edges::lookups::Refusals::default()
                );
                work.used
            },
        )
    };
    let (small, large) = (used(50), used(200));
    assert!(large < small * 6, "{large} is not in proportion to {small}");
}

#[test]
fn nested_value_lookups_keep_the_last_answer_and_stop_cycles() {
    fn python(work: &mut Work, links: usize) -> Option<usize> {
        work.python_lookup(|work| match links.checked_sub(1) {
            Some(left) => python(work, left),
            None => Some(links),
        })
    }
    fn javascript(file: &File<'_>, work: &mut Work, links: u64) -> Option<u64> {
        let range = rift_syntax::ByteRange {
            start: links,
            end: links + 1,
        };
        work.javascript_lookup(file, range, |work| match links.checked_sub(1) {
            Some(left) => javascript(file, work, left),
            None => Some(links),
        })
    }
    fn circular(file: &File<'_>, work: &mut Work) -> Option<()> {
        let range = rift_syntax::ByteRange { start: 0, end: 1 };
        work.javascript_lookup(file, range, |work| circular(file, work))
    }
    assert_eq!(python(&mut Work::new(), 128), Some(0));
    most_work(
        (
            "javascript",
            "src/index.js",
            "export function run() { return run(); }",
        ),
        PACKAGE,
        &|_, file, _, work| {
            assert!(circular(file, work).is_none());
            assert_eq!(javascript(file, work, 30), Some(0));
            work.used
        },
    );
}

#[test]
fn import_walks_resolve_the_last_definition_and_stop_at_a_back_edge() {
    for imported in ["f", "*"] {
        let mut files = vec![(
            "pkg/__init__.py".to_owned(),
            format!("from .m0 import {imported}\ndef entry(): return f()\n"),
        )];
        for i in 0..64 {
            files.push((
                format!("pkg/m{i}.py"),
                format!("from .m{} import {imported}\n", i + 1),
            ));
        }
        let read = |last: &str| {
            let mut rows = files
                .iter()
                .map(|(path, text)| (path.as_str(), text.as_str()))
                .collect::<Vec<_>>();
            rows.push(("pkg/m64.py", last));
            resolution("python", &rows, &[])
        };
        assert!(calls(&read("def f(): pass\n"), "m64#f"), "{imported}");
        let cycle = read(&format!(
            "from .m0 import {imported}\ndef kept(): pass\ndef other(): kept()\n"
        ));
        assert!(!calls(&cycle, "#f"));
        assert!(calls(&cycle, "m64#kept"));
    }
}

#[test]
fn lookup_limits_keep_the_project_searchable_but_cancellation_stops_publication() {
    use rift_error::errors;
    let [js, _] = ecmascript_links("javascript", 24);
    let python = python_locals(24, |name| format!("{name}.a()"));
    for (language, path, text, metadata) in [
        ("javascript", "src/index.js", js.as_str(), PACKAGE),
        (
            "python",
            "main.py",
            python.as_str(),
            ("pyproject.toml", "[project]\nname='app'\n"),
        ),
    ] {
        let read = |budget: crate::ResolutionBudget| {
            let error = Cell::new(None);
            let result = resolution_by(
                language,
                &[(path, text)],
                &[metadata],
                &|graph, files, input| {
                    budget
                        .checked(|| super::resolve_unshared(graph, files, input))
                        .unwrap_or_else(|failure| {
                            error.set(Some(failure.slug()));
                            StaticResolution::default()
                        })
                },
            );
            (result, error.get())
        };
        let (found, error) = read(crate::ResolutionBudget::new(8 << 20, || false));
        assert_eq!(error, None);
        assert!(calls(&found, "#K/go"));
        let small = read(crate::ResolutionBudget::new(1, || false));
        assert_eq!(small.1, None);
        assert!(!calls(&small.0, "#K/go"), "{language}");
        assert_eq!(small.0.analyzed_sources, 1);
        assert!(small.0.unresolved_sites > 0);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let stopped = read(crate::ResolutionBudget::new(8 << 20, move || {
            checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 4
        }));
        assert_eq!(
            stopped.1,
            Some(errors::index::workspace_cancelled().error().slug())
        );
    }
}

#[test]
fn an_edited_file_retries_a_lookup_that_did_not_fit() {
    let source = "function leaf() {} export function run() { leaf(); }";
    let before = [("src/index.ts", source)];
    let parsed = super::parse_sources(&before);
    let limited = crate::ResolutionBudget::new(1, || false);
    let first = limited
        .checked(|| super::resolve_replayed(&before, &parsed, None))
        .expect("publish without the call");
    assert!(!calls(&first, "#leaf"));
    let previous = first.replay.as_deref().expect("published replay");
    let edited = format!("// moved\n{source}");
    let after = [("src/index.ts", edited.as_str())];
    let (fresh, _) = super::compare_replayed(&after, &super::parse_sources(&after), Some(previous));
    assert!(calls(&fresh, "#leaf"));
}

#[test]
fn refused_lookup_is_retried_without_an_edit_and_after_restart() {
    let source = [(
        "src/index.ts",
        "function leaf() {} export function run() { leaf(); }",
    )];
    let parsed = super::parse_sources(&source);
    let first = crate::ResolutionBudget::new(1, || false)
        .checked(|| super::resolve_replayed(&source, &parsed, None))
        .expect("publish without the call");
    assert!(!calls(&first, "#leaf"));
    let previous = first.replay.as_deref().expect("published replay");
    let saved = previous.encode_path(&parsed[0].0, None);
    let warm = super::resolve_replayed(&source, &parsed, Some(previous));
    assert!(calls(&warm, "#leaf"));
    assert!(saved.is_none(), "a restart must not restore a refused call");
}

#[test]
fn finished_python_lookups_make_room_for_repeated_method_calls() {
    let source = python_joins(3, 2) + &"    x3.go()\n".repeat(127);
    let result = crate::ResolutionBudget::new(32 << 10, || false)
        .checked(|| resolution("python", &[("main.py", &source)], &[]))
        .expect("publish the repeated calls");
    assert_eq!(call_count(&result, "#K/go"), 128);
}

#[test]
fn a_step_refusal_keeps_the_file_for_the_next_build() {
    let source = [(
        "src/index.ts",
        "function leaf() {} export function run() { leaf(); }",
    )];
    let parsed = super::parse_sources(&source);
    // Trigger a deterministic walk cut at the cancellation checkpoint inside
    // the call. A real long type walk would need tens of thousands of names.
    let budget = crate::ResolutionBudget::new(1 << 20, || {
        crate::resolution_budget::Scratch::new().refuse("src/index.ts", "leaf", 1 << 16, "steps");
        false
    });
    let first = budget.enter(|| super::resolve_replayed(&source, &parsed, None));
    assert!(!calls(&first, "#leaf"));
    assert!(first.unresolved_sites > 0);
    assert!(!first.limited, "a step cut cannot change with more memory");
    let previous = first.replay.as_deref().expect("file replay");
    let warm = budget.enter(|| super::resolve_replayed(&source, &parsed, Some(previous)));
    assert_eq!(warm.replay.as_deref().expect("retained").reused, 1);
    assert!(!calls(&warm, "#leaf"));
}
