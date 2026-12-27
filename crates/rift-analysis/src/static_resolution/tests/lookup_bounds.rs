//! Lookups that ask for one another: each ends, and the work of a chain is in proportion to
//! its length.
//!
//! A lookup without an end overflows the stack, which ends the test process and not the test
//! alone.

use std::cell::Cell;
use std::fmt::Write as _;

use rift_core::ReferenceRole;

use super::{resolution, resolution_by, target};
use crate::static_resolution::{File, Index, StaticResolution, Work, resolve_by};

const PACKAGE: (&str, &str) = (
    "package.json",
    r#"{"name":"app","version":"0.1.0","type":"module"}"#,
);

/// One lookup of a call.
type Lookup<'lookup> = dyn for<'source> Fn(&Index<'source>, &File<'source>, &rift_syntax::StaticCall, &mut Work)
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
                    lookup(index, file, call, &mut work);
                    work.used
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
        },
    )
}

/// A type whose own `clone` is found, so that the standard one is not taken for it.
const CLONED: &str = "pub struct K;\nimpl K {\n    pub fn clone(&self) -> K { K }\n    \
                      pub fn go(&self) {}\n}\n";

#[test]
fn rust_receivers_asked_for_twice_are_read_once() {
    let clones = |value: &'static str| {
        move |links: usize| {
            let clones = ".clone()".repeat(links);
            format!("{CLONED}pub fn run(k: K) {{ let v = {value}{clones}; v.go(); }}\n")
        }
    };
    let (unknown, known) = (clones("unknown()"), clones("k"));
    let closures = |links: usize| {
        let mut source = "pub struct N;\nimpl N {\n    \
                          pub fn with<T, F: FnOnce(T)>(&self, value: T, f: F) { f(value) }\n    \
                          pub fn end(&self) {}\n}\npub fn run(v0: N) {\n    "
            .to_owned();
        for link in 0..links {
            write!(source, "v{link}.with(v{link}, |v{}| ", link + 1).expect("source");
        }
        writeln!(source, "v{links}.end(){};\n}}", ")".repeat(links)).expect("source");
        source
    };
    let shapes: [&dyn Fn(usize) -> String; 3] = [&unknown, &known, &closures];
    for (shape, chain) in shapes.into_iter().enumerate() {
        let (short, long) = (rust_work(&chain(10)), rust_work(&chain(60)));
        assert!(long < short * 64, "shape {shape}: {long} after {short}");
    }
    for (source, method) in [(known(5), "#K/go"), (closures(5), "#N/end")] {
        let result = resolution("rust", &[("src/lib.rs", &source)], &[CARGO]);
        assert!(calls(&result, method), "{method}: {result:?}");
    }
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
