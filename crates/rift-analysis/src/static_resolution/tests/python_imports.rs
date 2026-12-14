use super::{ReferenceRole, WORK_MAX, calls, resolution, source_of, target};

fn imports<'source>(
    result: &'source super::StaticResolution,
    path: &str,
    source: &'source str,
) -> Vec<(&'source str, &'source str)> {
    let unit = format!("rift://source?namespace=local&path={path}");
    result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Import && edge.binding.unit().to_string() == unit
        })
        .map(|edge| (source_of(edge, source), target(edge)))
        .collect()
}

#[test]
fn test_python_module_qualifiers_keep_their_tokens_and_terminal_targets() {
    let package = "from .child import Thing, helper\n\
        from . import child\n\
        from . import child as alias\n\
        value = child.Thing()\n\
        other = alias.Thing()\n\
        direct = Thing()\n\
        def by_value(child: Thing):\n    return child.run()\n";
    let path = "pkg/__init__.py";
    let result = resolution(
        "python",
        &[
            (path, package),
            (
                "pkg/child.py",
                "class Thing:\n    def run(self): pass\ndef helper(): pass\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    let module = "rift://symbol/local/~/python/pkg/child";
    let class = "rift://symbol/local/~/python/pkg/child#Thing";
    assert_eq!(
        imports(&result, path, package),
        [
            ("Thing", class),
            ("helper", "rift://symbol/local/~/python/pkg/child#helper"),
            ("child", module),
            ("alias", module),
            (".child", module),
        ],
    );
    let qualifiers = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Read
                && edge.binding.unit().key().as_str() == path
                && target(edge) == module
        })
        .map(|edge| (source_of(edge, package), edge.binding.range().start()))
        .collect::<Vec<_>>();
    let site = |written| {
        u64::try_from(package.find(written).expect("written qualifier"))
            .expect("qualifier byte offset")
    };
    assert_eq!(
        qualifiers,
        [
            ("child", site("child.Thing")),
            ("alias", site("alias.Thing"))
        ],
    );
    assert_eq!(
        calls(&result, path)
            .map(|call| (source_of(call, package), target(call)))
            .collect::<Vec<_>>(),
        [
            ("child.Thing()", class),
            ("alias.Thing()", class),
            ("Thing()", class),
            (
                "child.run()",
                "rift://symbol/local/~/python/pkg/child#Thing/run"
            ),
        ],
    );
    assert!(!result.ended);
}

#[test]
fn test_python_package_self_imports_bind_their_submodules() {
    let package = "from . import leaf, other as other\n";
    let sibling = "from . import leaf\ndef use(): return leaf.target()\n";
    let result = resolution(
        "python",
        &[
            ("pkg/__init__.py", package),
            ("pkg/leaf.py", "def target(): pass\n"),
            ("pkg/other.py", ""),
            ("pkg/sibling.py", sibling),
            (
                "main.py",
                "from pkg import leaf\ndef run(): leaf.target()\n",
            ),
        ],
        &[],
        WORK_MAX,
    );
    assert_eq!(
        imports(&result, "pkg/__init__.py", package),
        [
            ("leaf", "rift://symbol/local/~/python/pkg/leaf"),
            ("other", "rift://symbol/local/~/python/pkg/other"),
        ],
        "{result:?}"
    );
    assert_eq!(
        imports(&result, "pkg/sibling.py", sibling),
        [("leaf", "rift://symbol/local/~/python/pkg/leaf")],
        "{result:?}"
    );
    for path in ["pkg/sibling.py", "main.py"] {
        assert_eq!(
            calls(&result, path).map(target).collect::<Vec<_>>(),
            ["rift://symbol/local/~/python/pkg/leaf#target"],
            "{path}: {result:?}"
        );
    }
    assert!(!result.exhausted);
}

#[test]
fn test_python_package_self_imports_refuse_missing_and_rebound_submodules() {
    let missing = "from . import absent\n";
    let rebound = "from . import leaf\nleaf = object()\n";
    for (package, name) in [(missing, "absent"), (rebound, "leaf")] {
        let sibling = format!("from . import {name}\ndef use(): return {name}.target()\n");
        let result = resolution(
            "python",
            &[
                ("pkg/__init__.py", package),
                ("pkg/leaf.py", "def target(): pass\n"),
                ("pkg/sibling.py", &sibling),
            ],
            &[],
            WORK_MAX,
        );
        assert!(
            imports(&result, "pkg/sibling.py", &sibling)
                .iter()
                .all(|(_, target)| *target != "rift://symbol/local/~/python/pkg/absent"),
            "{package}\n{result:?}"
        );
        assert_eq!(
            calls(&result, "pkg/sibling.py").count(),
            0,
            "{package}\n{result:?}"
        );
    }
}

/// Resolves `p/b.py` beside the modules of the package `p`.
fn star_fixture(module: &str) -> super::StaticResolution {
    resolution(
        "python",
        &[
            ("p/__init__.py", ""),
            (
                "p/a.py",
                "class Base:\n    def m(self): return 1\ndef go(): return 1\ndef _hidden(): return 1\n",
            ),
            (
                "p/c.py",
                "__all__ = [\"Base\", \"_hidden\"]\nclass Base: pass\ndef go(): return 1\ndef _hidden(): return 1\n",
            ),
            ("p/d.py", "__all__ = names()\ndef go(): return 1\n"),
            ("p/e.py", "from p.a import *\n"),
            ("p/g.py", "def go(): return 1\nfrom other import *\n"),
            ("p/b.py", module),
        ],
        &[(
            "pyproject.toml",
            "[project]\nname = \"p\"\nversion = \"1\"\n",
        )],
        WORK_MAX,
    )
}

/// The calls and the bases of `p/b.py` beside the modules of [`star_fixture`], as written
/// and the declaration each names, in source order, and the ranges of its unresolved calls.
fn star_targets(module: &str) -> (Vec<(String, String)>, usize) {
    let result = star_fixture(module);
    assert!(!result.exhausted);
    let mut edges = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.binding.unit().key().as_str() == "p/b.py"
                && (edge.role == ReferenceRole::Call
                    || edge.edge_kind == Some(rift_protocol::read::EdgeKind::Extends))
        })
        .map(|edge| {
            let target = target(edge);
            let target = target
                .strip_prefix("rift://symbol/local/~/python/")
                .unwrap_or(target);
            let start = edge.binding.range().start();
            (start, source_of(edge, module).to_owned(), target.to_owned())
        })
        .collect::<Vec<_>>();
    edges.sort_unstable();
    let unresolved = result
        .edge_calls
        .iter()
        .find(|(unit, _)| unit.key().as_str() == "p/b.py")
        .map_or(usize::MAX, |(_, coverage)| coverage.unresolved.len());
    let edges = edges
        .into_iter()
        .map(|(_, written, target)| (written, target))
        .collect();
    (edges, unresolved)
}

#[test]
fn test_python_star_imports_bind_public_names_beside_later_declarations() {
    let body =
        "class D(Base): pass\nclass Own: pass\ndef f(): return go()\ndef g(): return Own()\n";
    let all = [
        ("Base", "p/a#Base"),
        ("go()", "p/a#go"),
        ("Own()", "p/b#Own"),
    ];
    for (imports, expected) in [
        ("from p.a import *\n", &all[..]),
        ("from .a import *\n", &all[..]),
        // A module outside the sources can bind any name, but not one declared after it.
        ("from other import *\n", &[("Own()", "p/b#Own")][..]),
        ("from other import *\nfrom p.a import Base, go\n", &all[..]),
        // A star import after a declaration replaces it with the name the module binds.
        ("def go(): pass\nfrom p.a import *\n", &all[..]),
    ] {
        let module = format!("{imports}{body}");
        let (edges, unresolved) = star_targets(&module);
        assert_eq!(
            edges,
            expected
                .iter()
                .map(|(written, target)| ((*written).to_owned(), (*target).to_owned()))
                .collect::<Vec<_>>(),
            "{module}"
        );
        // Of the two calls, each one without a target is unresolved; the star import leaves
        // no other site.
        let called = expected
            .iter()
            .filter(|(written, _)| written.ends_with("()"));
        assert_eq!(unresolved, 2 - called.count(), "{module}");
    }
    // `__all__` lists the names a star import binds; without it, a leading underscore hides one.
    // A star import after a declaration keeps it when the module binds another name only.
    for (module, expected) in [
        (
            "class Own: pass\nfrom p.a import *\ndef g(): return Own()\n",
            &[("Own()", "p/b#Own")][..],
        ),
        (
            "class Own: pass\nfrom other import *\ndef g(): return Own()\n",
            &[][..],
        ),
        (
            "from p.c import *\nclass D(Base): pass\ndef f(): return go()\ndef h(): return _hidden()\n",
            &[("Base", "p/c#Base"), ("_hidden()", "p/c#_hidden")][..],
        ),
        (
            "from p.a import *\ndef f(): return go()\ndef h(): return _hidden()\n",
            &[("go()", "p/a#go")][..],
        ),
        // A read that runs before an unknown star import keeps the declaration.
        (
            "class Own: pass\nOwn()\nfrom other import *\n",
            &[("Own()", "p/b#Own")][..],
        ),
        // Nothing tells the names of a list built at runtime, of a star import in the
        // imported module, or of one after its own binding.
        ("from p.d import *\ndef f(): return go()\n", &[][..]),
        ("from p.e import *\ndef f(): return go()\n", &[][..]),
        ("from p.g import *\ndef f(): return go()\n", &[][..]),
        // A star import of a package can bind a submodule an earlier import loaded.
        (
            "def a(): pass\nfrom p import *\ndef f(): return a()\n",
            &[][..],
        ),
        (
            "def z(): pass\nfrom p import *\ndef f(): return z()\n",
            &[("z()", "p/b#z")][..],
        ),
    ] {
        assert_eq!(
            star_targets(module).0,
            expected
                .iter()
                .map(|(written, target)| ((*written).to_owned(), (*target).to_owned()))
                .collect::<Vec<_>>(),
            "{module}"
        );
    }
}

#[test]
fn test_python_star_imports_name_reads_and_leave_builtins_to_calls() {
    let module = "from p.a import *\nvalue = go\ndef f(items): return len(items)\n";
    let result = star_fixture(module);
    assert!(!result.exhausted);
    let reads = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.binding.unit().key().as_str() == "p/b.py"
                && edge.role == ReferenceRole::Read
                && edge.edge_kind.is_none()
        })
        .map(|edge| (source_of(edge, module), target(edge)))
        .collect::<Vec<_>>();
    assert_eq!(reads, [("go", "rift://symbol/local/~/python/p/a#go")]);
    let external = result
        .external
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Call)
        .map(|edge| edge.target.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        external,
        ["rift://symbol/stdlib/cpython/~/python/builtins#len"]
    );
}

#[test]
fn test_python_regular_packages_shadow_module_files_of_the_same_name() {
    let main = "import pkg\ndef run():\n    pkg.selected()\n    pkg.shadowed()\n";
    for stub in [
        None,
        Some(("pkg/__init__.pyi", "def selected() -> None: ...\n")),
    ] {
        let mut files = vec![
            ("pkg.py", "def shadowed(): pass\n"),
            ("pkg/__init__.py", "def selected(): pass\n"),
            ("main.py", main),
        ];
        files.extend(stub);
        let result = resolution("python", &files, &[], WORK_MAX);
        assert_eq!(
            calls(&result, "main.py").map(target).collect::<Vec<_>>(),
            ["rift://symbol/local/~/python/pkg#selected"],
            "{stub:?}: {result:?}"
        );
    }
}

#[test]
fn test_python_modules_in_two_import_roots_stay_unselected() {
    let main = "import pkg\ndef run(): pkg.target()\n";
    let result = resolution(
        "python",
        &[
            ("left/pkg.py", "def target(): pass\n"),
            ("left/main.py", main),
            ("right/pkg/__init__.py", "def target(): pass\n"),
            ("right/main.py", main),
        ],
        &[],
        WORK_MAX,
    );
    for path in ["left/main.py", "right/main.py"] {
        assert_eq!(calls(&result, path).count(), 0, "{path}: {result:?}");
    }
}
