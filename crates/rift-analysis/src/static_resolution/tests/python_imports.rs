use std::collections::BTreeSet;

use super::{ReferenceRole, calls, resolution, source_of, target};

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
    );
    let module = "rift://symbol/python/pkg/child";
    let class = "rift://symbol/python/pkg/child#Thing";
    assert_eq!(
        imports(&result, path, package),
        [
            ("Thing", class),
            ("helper", "rift://symbol/python/pkg/child#helper"),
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
            ("child.run()", "rift://symbol/python/pkg/child#Thing/run"),
        ],
    );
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
    );
    assert_eq!(
        imports(&result, "pkg/__init__.py", package),
        [
            ("leaf", "rift://symbol/python/pkg/leaf"),
            ("other", "rift://symbol/python/pkg/other"),
        ],
        "{result:?}"
    );
    assert_eq!(
        imports(&result, "pkg/sibling.py", sibling),
        [("leaf", "rift://symbol/python/pkg/leaf")],
        "{result:?}"
    );
    for path in ["pkg/sibling.py", "main.py"] {
        assert_eq!(
            calls(&result, path).map(target).collect::<Vec<_>>(),
            ["rift://symbol/python/pkg/leaf#target"],
            "{path}: {result:?}"
        );
    }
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
        );
        assert!(
            imports(&result, "pkg/sibling.py", &sibling)
                .iter()
                .all(|(_, target)| *target != "rift://symbol/python/pkg/absent"),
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
    )
}

/// The calls and the bases of `p/b.py` beside the modules of [`star_fixture`], as written
/// and the declaration each names, in source order, and the ranges of its unresolved calls.
fn star_targets(module: &str) -> (Vec<(String, String)>, usize) {
    let result = star_fixture(module);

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
                .strip_prefix("rift://symbol/python/")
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
        // A star import binds what the star imports of the module bind there.
        (
            "from p.e import *\ndef f(): return go()\n",
            &[("go()", "p/a#go")][..],
        ),
        // Nothing tells the names of a list built at runtime, or of a star import of another
        // project after the module's own binding.
        ("from p.d import *\ndef f(): return go()\n", &[][..]),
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
    assert_eq!(reads, [("go", "rift://symbol/python/p/a#go")]);
    let external = result
        .external
        .iter()
        .filter(|edge| edge.role == ReferenceRole::Call)
        .map(|edge| edge.target.as_str())
        .collect::<Vec<_>>();
    assert_eq!(external, ["rift://symbol/python/builtins#len"]);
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
        let result = resolution("python", &files, &[]);
        assert_eq!(
            calls(&result, "main.py").map(target).collect::<Vec<_>>(),
            ["rift://symbol/python/pkg#selected"],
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
    );
    for path in ["left/main.py", "right/main.py"] {
        assert_eq!(calls(&result, path).count(), 0, "{path}: {result:?}");
    }
}

/// A file whose path is no module path runs as a script: it calls what it imports and what it
/// declares, and no import statement names it.
#[test]
fn test_python_files_no_import_can_name_keep_the_calls_they_make() {
    let script = "from lib.tool import work\n\n\ndef helper():\n    return work()\n\n\n\
                  def main():\n    return helper()\n\n\nmain()\n";
    for (path, neighbour, module) in [
        (
            "scripts/run-tests.py",
            "scripts/user.py",
            "scripts/run-tests.py",
        ),
        ("2to3.py", "user.py", "2to3.py"),
        ("my-pkg/tool.py", "my-pkg/user.py", "my-pkg/tool.py"),
    ] {
        let user = "from .tool import helper\nfrom tool import main\n\n\n\
                    def run():\n    helper()\n    main()\n";
        let result = resolution(
            "python",
            &[
                ("lib/__init__.py", ""),
                ("lib/tool.py", "def work():\n    return 1\n"),
                (path, script),
                (neighbour, user),
            ],
            &[],
        );
        let module = format!("rift://symbol/python/{module}");
        let calls = calls(&result, path)
            .map(|call| {
                let from = call.edge_from.as_ref().expect("a caller");
                (from.as_str().to_owned(), target(call).to_owned())
            })
            .collect::<Vec<_>>();
        let helper = format!("{module}#helper");
        let main = format!("{module}#main");
        assert_eq!(
            calls,
            [
                (
                    helper.clone(),
                    "rift://symbol/python/lib/tool#work".to_owned()
                ),
                (main.clone(), helper),
                (module.clone(), main),
            ],
            "{path}"
        );
        let named = result.occurrences.iter().filter(|edge| {
            edge.binding.unit().key().as_str() == neighbour && target(edge).starts_with(&module)
        });
        assert_eq!(named.count(), 0, "{path}: {result:?}");
    }
}

const STARRED: &str = "def build(): pass\ndef _hidden(): pass\n\
                       class Thing:\n    def go(self): pass\n";

/// The calls of `use.py`, as written and the declaration each names, beside `files`.
fn package_calls(files: &[(&str, &str)], source: &str) -> BTreeSet<(String, String)> {
    let mut files = files.to_vec();
    files.push(("use.py", source));
    let result = resolution("python", &files, &[]);
    calls(&result, "use.py")
        .map(|call| {
            let target = target(call);
            let target = target.strip_prefix("rift://symbol/python/");
            let target = target.expect("a Python declaration");
            (source_of(call, source).to_owned(), target.to_owned())
        })
        .collect()
}

#[test]
fn test_python_names_a_package_star_imports_reach_their_declarations() {
    let source = "import pkg\nfrom pkg import Thing, build\n\n\ndef run(made: Thing):\n    \
                  build()\n    pkg.build()\n    Thing().go()\n    made.go()\n";
    let listed = format!("__all__ = ['build', 'Thing']\n{STARRED}");
    let circle = format!("from pkg import *\n{STARRED}");
    let expected: BTreeSet<_> = [
        ("build()", "pkg/impl#build"),
        ("pkg.build()", "pkg/impl#build"),
        ("Thing()", "pkg/impl#Thing"),
        ("Thing().go()", "pkg/impl#Thing/go"),
        ("made.go()", "pkg/impl#Thing/go"),
    ]
    .map(|(written, target)| (written.to_owned(), target.to_owned()))
    .into();
    let packages: [&[(&str, &str)]; 7] = [
        &[
            ("pkg/__init__.py", "from .impl import *\n"),
            ("pkg/impl.py", STARRED),
        ],
        &[
            ("pkg/__init__.py", "from pkg.impl import *\n"),
            ("pkg/impl.py", STARRED),
        ],
        &[
            ("pkg/__init__.py", "from .impl import *\n"),
            ("pkg/impl.py", listed.as_str()),
        ],
        // The package star imports a module that star imports another one.
        &[
            ("pkg/__init__.py", "from .api import *\n"),
            ("pkg/api.py", "from .impl import *\n"),
            ("pkg/impl.py", STARRED),
        ],
        &[
            ("pkg/__init__.py", "from .impl import *\n"),
            ("pkg/impl.py", circle.as_str()),
        ],
        // The star import replaces a binding before it.
        &[
            ("pkg/__init__.py", "build = None\nfrom .impl import *\n"),
            ("pkg/impl.py", STARRED),
        ],
        &[
            (
                "pkg/__init__.py",
                "from .old import Thing, build\nfrom .impl import *\n",
            ),
            ("pkg/old.py", STARRED),
            ("pkg/impl.py", listed.as_str()),
        ],
    ];
    for files in packages {
        assert_eq!(package_calls(files, source), expected, "{files:?}");
    }
}

/// A star import in a branch may not run, so it does not replace what the module binds before
/// it, and it gives a name only when no other branch does.
#[test]
fn test_python_names_a_star_import_in_a_branch_binds() {
    let source = "from pkg import build\n\n\ndef run():\n    build()\n";
    let listed = format!("__all__ = ['build']\n{STARRED}");
    for (package, expected) in [
        (
            "from .old import build\nif False:\n    from .impl import *\n",
            Some("pkg/old#build"),
        ),
        (
            "from .old import build\ntry:\n    from .impl import *\nexcept ImportError:\n    pass\n",
            Some("pkg/old#build"),
        ),
        (
            "def build(): pass\ntry:\n    from .impl import *\nexcept ImportError:\n    pass\n",
            Some("pkg#build"),
        ),
        (
            "try:\n    from .impl import *\nexcept ImportError:\n    pass\n",
            Some("pkg/impl#build"),
        ),
        (
            "if flag:\n    from .old import *\nelse:\n    from .impl import *\n",
            None,
        ),
        (
            "from .old import *\nif flag:\n    from .impl import *\n",
            None,
        ),
        // The star import behind the branch runs in any case.
        (
            "if flag:\n    from .old import build\nfrom .impl import *\n",
            Some("pkg/impl#build"),
        ),
    ] {
        let files = [
            ("pkg/__init__.py", package),
            ("pkg/old.py", STARRED),
            ("pkg/impl.py", listed.as_str()),
        ];
        let expected = expected.map(|target| ("build()".to_owned(), target.to_owned()));
        let observed = package_calls(&files, source);
        assert_eq!(observed, expected.into_iter().collect(), "{package}");
    }
}

/// A star import that leads back to its own module leaves what the module bound before it.
#[test]
fn test_python_names_star_imported_in_a_circle_reach_the_binding_before_it() {
    let source = "from pkg import build\n\n\ndef run():\n    build()\n    print(build)\n";
    let own = "from .old import build\n__all__ = ['build']\n";
    for (star, other) in [
        ("from pkg import *\n", ""),
        (
            "from .other import *\n",
            "__all__ = ['build']\nfrom pkg import *\n",
        ),
    ] {
        let package = format!("{own}{star}");
        let files = [
            ("pkg/__init__.py", package.as_str()),
            ("pkg/old.py", STARRED),
            ("pkg/other.py", other),
            ("use.py", source),
        ];
        let result = resolution("python", &files, &[]);
        let named = result.occurrences.iter().filter(|edge| {
            edge.binding.unit().key().as_str() == "use.py"
                && target(edge) == "rift://symbol/python/pkg/old#build"
        });
        let written = named
            .map(|edge| source_of(edge, source))
            .collect::<BTreeSet<_>>();
        assert!(written.contains("build()"), "{package}: {written:?}");
        assert!(written.contains("build"), "{package}: {written:?}");
    }
}

/// A star imported module that imports a name back from the package gets what the package
/// bound before the star import, and passes that on.
#[test]
fn test_python_names_imported_back_from_a_package_keep_their_target() {
    let package = "from .base import Base\nfrom .child import *\nBase()\n";
    let source = "from pkg import Base, Child\n\n\ndef run():\n    Base()\n    \
                  Child().go()\n";
    let read = format!("{source}    print(Base)\n");
    let expected: BTreeSet<_> = [
        ("Base()", "pkg/base#Base"),
        ("Child()", "pkg/child#Child"),
        ("Child().go()", "pkg/base#Base/go"),
    ]
    .map(|(written, target)| (written.to_owned(), target.to_owned()))
    .into();
    for back in [
        "from pkg import Base\n",
        "from . import Base\n",
        "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    from pkg import Base\n",
    ] {
        let child = format!("{back}class Child(Base): pass\n");
        let files = [
            ("pkg/__init__.py", package),
            ("pkg/base.py", "class Base:\n    def go(self): pass\n"),
            ("pkg/child.py", child.as_str()),
            ("use.py", read.as_str()),
        ];
        assert_eq!(package_calls(&files[..3], source), expected, "{back}");
        let result = resolution("python", &files, &[]);
        let is_named = |path: &str, source: &str, last: &str| {
            result.occurrences.iter().any(|edge| {
                let start = usize::try_from(edge.binding.range().start());
                edge.binding.unit().key().as_str() == path
                    && start == Ok(source.len() - last.len())
                    && target(edge) == "rift://symbol/python/pkg/base#Base"
            })
        };
        assert!(is_named("use.py", &read, "Base)\n"), "{back}");
        assert!(is_named("pkg/__init__.py", package, "Base()\n"), "{back}");
    }
}

/// Heads of a module that import `free`, and the declaration a call of it names.
const FALLBACKS: [(&str, Option<&str>); 14] = [
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    free = None\n",
        Some("app/k#free"),
    ),
    (
        "if flag:\n    from app.k import free\nelse:\n    free = None\n",
        Some("app/k#free"),
    ),
    (
        "if flag:\n    free = None\nelif other:\n    from app.k import free\nelse:\n    free = None\n",
        Some("app/k#free"),
    ),
    // Both imports end at one declaration.
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    from app.again import free\n",
        Some("app/k#free"),
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    from app.other import free\n",
        None,
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    from app.gone import free\n",
        None,
    ),
    // The assignment runs behind the import.
    ("from app.k import free\nfree = None\n", None),
    ("from app.k import free\nif flag:\n    free = None\n", None),
    (
        "try:\n    from app.k import free\nfinally:\n    free = None\n",
        None,
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    pass\nelse:\n    free = None\n",
        None,
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    free = None\nfree = None\n",
        None,
    ),
    // The other value is not `None`, or a function writes the name.
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    free = other\n",
        None,
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    free = lambda: None\n",
        None,
    ),
    (
        "try:\n    from app.k import free\nexcept ImportError:\n    free = None\n\
         def late():\n    global free\n    free = other\n",
        None,
    ),
];

/// A `None` in a branch beside the import cannot be called, so a call is of the import.
#[test]
fn test_python_calls_of_a_name_imported_in_a_branch() {
    let files = [
        ("app/__init__.py", ""),
        ("app/k.py", "def free(): pass\n"),
        ("app/other.py", "def free(): pass\n"),
        ("app/again.py", "from app.k import free\n"),
    ];
    for (head, expected) in FALLBACKS {
        let expected = expected.map(|target| ("free()".to_owned(), target.to_owned()));
        let expected = expected.into_iter().collect::<BTreeSet<_>>();
        let own = format!("{head}def run():\n    free()\n");
        assert_eq!(package_calls(&files, &own), expected, "{head}");
        let mut files = files.to_vec();
        files.push(("mid.py", head));
        let read = "from mid import free\ndef run():\n    free()\n";
        assert_eq!(package_calls(&files, read), expected, "{head}");
    }
    let module = "try:\n    import app.k as kk\nexcept ImportError:\n    kk = None\n\
                  def run():\n    kk.free()\n";
    let expected = [("kk.free()".to_owned(), "app/k#free".to_owned())];
    assert_eq!(package_calls(&files, module), BTreeSet::from(expected));
    // The `except` itself knows the name as `None`.
    let inside = "try:\n    from app.k import free\nexcept ImportError:\n    free = None\n    \
                  free()\n";
    assert_eq!(package_calls(&files, inside), BTreeSet::new());
}

/// The read can start at the module that the package star imports. That module got the name
/// from the package before the star import ran.
#[test]
fn test_python_names_read_through_a_star_imported_module_keep_their_target() {
    let source = "from pkg.child import Base\n\n\ndef run():\n    Base()\n    print(Base)\n";
    let files = |child| {
        [
            (
                "pkg/__init__.py",
                "from .base import Base\nfrom .child import *\n",
            ),
            ("pkg/base.py", "class Base: pass\n"),
            ("pkg/util.py", "def helper(): pass\n"),
            ("pkg/child.py", child),
        ]
    };
    let starred = "from pkg import Base\nfrom .util import *\n";
    let expected = [("Base()".to_owned(), "pkg/base#Base".to_owned())];
    assert_eq!(
        package_calls(&files(starred), source),
        BTreeSet::from(expected)
    );
    let twice = "try: from pkg import Base\nexcept ImportError: from pkg.base import Base\n";
    for child in [starred, twice] {
        let mut files = files(child).to_vec();
        files.push(("use.py", source));
        let result = resolution("python", &files, &[]);
        let start = source.len() - "Base)\n".len();
        assert!(
            result.occurrences.iter().any(|edge| {
                edge.binding.unit().key().as_str() == "use.py"
                    && usize::try_from(edge.binding.range().start()) == Ok(start)
                    && target(edge) == "rift://symbol/python/pkg/base#Base"
            }),
            "{child}"
        );
    }
}

/// A name can lead back to its module through others. The class comes from the module that
/// bound it before its star import ran.
#[test]
fn test_python_names_in_a_circle_of_star_imports_keep_their_target() {
    let c = "from pkg.a import X\nfrom pkg.util import *\n\n\ndef read():\n    print(X)\n";
    let user = "import pkg.b\nfrom pkg.a import X\n\n\ndef run():\n    X()\n";
    let files = [
        ("pkg/__init__.py", ""),
        ("pkg/util.py", "def helper(): pass\n"),
        ("pkg/a.py", "from pkg.b import X\nfrom pkg.util import *\n"),
        ("pkg/b.py", "class X: pass\nfrom pkg.c import *\n"),
        ("pkg/c.py", c),
    ];
    let expected = [("X()".to_owned(), "pkg/b#X".to_owned())];
    assert_eq!(package_calls(&files, user), BTreeSet::from(expected));
    let result = resolution("python", &files, &[]);
    assert!(result.occurrences.iter().any(|edge| {
        edge.binding.unit().key().as_str() == "pkg/c.py"
            && usize::try_from(edge.binding.range().start()) == Ok(c.len() - "X)\n".len())
            && target(edge) == "rift://symbol/python/pkg/b#X"
    }));
}

#[test]
fn test_python_names_no_package_star_import_binds_keep_their_own_target() {
    /// The files of a package, and where the call leads.
    type Case<'text> = (&'text [(&'text str, &'text str)], Option<&'text str>);
    let source = "from pkg import _hidden, build\n\n\ndef run():\n    build()\n    _hidden()\n";
    let star = "from .impl import *\n";
    let own = "from .impl import *\ndef build(): pass\n";
    let thing = format!("__all__ = ['Thing']\n{STARRED}");
    let packages: [Case<'_>; 7] = [
        (
            &[("pkg/__init__.py", star), ("pkg/impl.py", STARRED)],
            Some("pkg/impl#build"),
        ),
        // A binding after the star import replaces it.
        (
            &[("pkg/__init__.py", own), ("pkg/impl.py", STARRED)],
            Some("pkg#build"),
        ),
        (
            &[
                (
                    "pkg/__init__.py",
                    "from .impl import *\nfrom .old import build\n",
                ),
                ("pkg/impl.py", STARRED),
                ("pkg/old.py", STARRED),
            ],
            Some("pkg/old#build"),
        ),
        // The star import after it does not bind the name.
        (
            &[
                (
                    "pkg/__init__.py",
                    "from .old import build\nfrom .impl import *\n",
                ),
                ("pkg/impl.py", thing.as_str()),
                ("pkg/old.py", STARRED),
            ],
            Some("pkg/old#build"),
        ),
        (
            &[("pkg/__init__.py", star), ("pkg/impl.py", thing.as_str())],
            None,
        ),
        // Two modules that star import each other and declare nothing.
        (
            &[
                ("pkg/__init__.py", star),
                ("pkg/impl.py", "from pkg import *\n"),
            ],
            None,
        ),
        // Another file gives the name of the package another value.
        (
            &[
                ("pkg/__init__.py", star),
                ("pkg/impl.py", STARRED),
                ("writer.py", "import pkg\npkg.build = None\n"),
            ],
            None,
        ),
    ];
    for (files, expected) in packages {
        let expected = expected.map(|target| ("build()".to_owned(), target.to_owned()));
        assert_eq!(
            package_calls(files, source),
            expected.into_iter().collect(),
            "{files:?}"
        );
    }
}

#[test]
fn refused_lookup_of_a_python_export_does_not_bind_the_module() {
    let path = "pkg/__init__.py";
    let source = "from .child import helper\n";
    let read = || {
        resolution(
            "python",
            &[(path, source), ("pkg/child.py", "def helper(): pass\n")],
            &[],
        )
    };
    let limited = crate::ResolutionBudget::new(1, || false)
        .checked(read)
        .expect("still publish the package");
    assert!(imports(&limited, path, source).is_empty());
    assert_eq!(
        limited.omitted.get(&rift_protocol::read::EdgeKind::Imports),
        Some(&1)
    );
    assert_eq!(
        imports(&read(), path, source),
        [
            ("helper", "rift://symbol/python/pkg/child#helper"),
            (".child", "rift://symbol/python/pkg/child"),
        ]
    );
}
