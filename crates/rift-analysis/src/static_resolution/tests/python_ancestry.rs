use super::{calls, resolution, source_of, target};
use rift_protocol::read::EdgeKind;

#[test]
fn test_python_explicit_object_base_orders_like_an_implicit_base() {
    for (imports, object) in [
        ("", "object"),
        ("from builtins import object as root\n", "root"),
        ("import builtins as runtime\n", "runtime.object"),
    ] {
        let source = format!(
            "{imports}class A:\n    def m(self): pass\nclass B({object}): pass\nclass K(B, A): pass\ndef f(x: K): x.m()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert_eq!(
            calls(&result, "main.py")
                .filter(|edge| source_of(edge, &source) == "x.m()")
                .map(target)
                .collect::<Vec<_>>(),
            ["rift://symbol/python/main#A/m"],
            "{source}"
        );
    }
}

#[test]
fn test_python_local_object_base_keeps_its_members() {
    let source =
        "class object:\n    def m(self): pass\nclass Child(object): pass\ndef f(x: Child): x.m()\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    assert_eq!(
        calls(&result, "main.py").map(target).collect::<Vec<_>>(),
        ["rift://symbol/python/main#object/m"]
    );
}

#[test]
fn test_python_inconsistent_class_order_leaves_descendants_with_own_members() {
    for bases in ["A, B", "A, A", "object, A"] {
        let source = format!(
            "class A:\n    def m(self): pass\nclass B(A): pass\nclass X({bases}):\n    def x(self): pass\nclass C:\n    def c(self): pass\nclass Y(X, C):\n    def y(self): pass\nclass W(Y): pass\ndef f(y: Y, w: W):\n    y.x()\n    y.c()\n    w.x()\n    y.m()\n    w.y()\n    y.y()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert_eq!(
            calls(&result, "main.py")
                .map(|edge| (source_of(edge, &source), target(edge)))
                .collect::<Vec<_>>(),
            [("y.y()", "rift://symbol/python/main#Y/y")],
            "{source}"
        );
    }
}

#[test]
fn test_python_generic_mro_keeps_the_shared_marker_order() {
    let source = "from typing import Generic, TypeVar\nT = TypeVar('T')\nclass Root:\n    def leaf(self): return 1\nclass Left(Generic[T], Root): pass\nclass Right(Generic[T]):\n    def leaf(self): return 2\nclass Child(Left[T], Right[T]):\n    def use(self): return self.leaf()\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    let leaf = calls(&result, "main.py")
        .find(|edge| source_of(edge, source) == "self.leaf()")
        .expect("inherited leaf call");
    assert_eq!(
        target(leaf),
        "rift://symbol/python/main#Right/leaf",
        "{result:?}"
    );
    assert_eq!(
        leaf.edge_from.as_ref().expect("caller").as_str(),
        "rift://symbol/python/main#Child/use"
    );
}

#[test]
fn test_python_generic_mro_refuses_external_members_and_inconsistent_order() {
    for (source, refused) in [
        (
            "from typing import Generic, TypeVar\nT = TypeVar('T')\nclass Root:\n    @classmethod\n    def __class_getitem__(cls, item): return cls\nclass Left(Generic[T], Root):\n    def use(self): return super().__class_getitem__(int)\n",
            "rift://symbol/python/main#Root/__class_getitem__",
        ),
        (
            "from typing import Generic, TypeVar\nT = TypeVar('T')\nclass Base(Generic[T]):\n    def leaf(self): pass\nclass Invalid(Generic[T], Base[T]):\n    def use(self): return self.leaf()\n",
            "rift://symbol/python/main#Base/leaf",
        ),
    ] {
        let result = resolution("python", &[("main.py", source)], &[]);
        assert!(
            calls(&result, "main.py").all(|edge| target(edge) != refused),
            "{source}\n{result:?}"
        );
    }
}

#[test]
fn test_python_generic_ancestry_keeps_inherited_calls_and_overrides() {
    for import in [
        "from typing import Generic, TypeVar\n",
        "from typing_extensions import Generic, TypeVar\n",
    ] {
        let source = format!(
            "{import}T = TypeVar('T')\nclass Base(Generic[T]):\n    def leaf(self): return 1\n    def report(self): return {{}}\nclass Middle(Base[T], Generic[T]): pass\nclass Child(Middle[T], Generic[T]):\n    def report(self): return super().report()\n    def use(self): return self.leaf()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .map(|edge| (source_of(edge, &source), target(edge)))
            .collect::<Vec<_>>();
        for pair in [
            ("super().report()", "rift://symbol/python/main#Base/report"),
            ("self.leaf()", "rift://symbol/python/main#Base/leaf"),
        ] {
            assert!(observed.contains(&pair), "{result:?}");
        }
        assert!(
            result
                .occurrences
                .iter()
                .any(|edge| edge.edge_kind == Some(EdgeKind::Overrides)
                    && target(edge) == "rift://symbol/python/main#Base/report"
                    && edge.edge_from.as_ref().is_some_and(
                        |from| from.as_str() == "rift://symbol/python/main#Child/report"
                    )
                    && source_of(edge, &source) == "report"),
            "{result:?}"
        );
    }
}

#[test]
fn test_python_generic_ancestry_refuses_unknown_and_shadowed_bases() {
    for (import, middle, extra) in [
        ("import typing as t", "Base[T], Unknown", ""),
        (
            "import typing as t",
            "Base[T], t.Generic[T]",
            "t = unknown\n",
        ),
        ("import unrelated as t", "Base[T], t.Generic[T]", ""),
    ] {
        let source = format!(
            "{import}\n{extra}T = unknown\nclass Root:\n    def leaf(self): pass\nclass Base(Root, t.Generic[T]): pass\nclass Middle({middle}): pass\nclass Child(Middle[T], t.Generic[T]):\n    def use(self): return self.leaf()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        assert!(
            calls(&result, "main.py")
                .all(|edge| target(edge) != "rift://symbol/python/main#Root/leaf"),
            "{source}\n{result:?}"
        );
    }
}

#[test]
fn python_an_unresolved_nearer_binding_ends_member_lookup() {
    for body in [
        "if flag:\n        def\tx(self): pass",
        "def x(self): pass\n    if flag:\n        del x",
        "if flag:\n        def x(self): pass\n    else:\n        def x(self): pass",
        "def x(self): pass\n    x = wrap(x)",
        "from other import x",
        "for x in values: pass",
        "with manager() as x: pass",
        "locals()['x'] = make()",
    ] {
        let bases = format!("class Far:\n    def x(self): pass\nclass Near(Far):\n    {body}\n");
        let source = "from bases import Near, Far\nclass Child(Near, Far):\n    def x(self): return super().x()\nclass Other(Near):\n    def run(self): return self.x()\ndef use(o: Other): return o.x()\n";
        let result = resolution("python", &[("bases.py", &bases), ("main.py", source)], &[]);
        assert!(
            calls(&result, "main.py").all(|edge| !target(edge).ends_with("#Far/x") && !target(edge).ends_with("#Near/x")),
            "{body}"
        );
        assert!(
            result
                .occurrences
                .iter()
                .filter(|edge| edge
                    .edge_from
                    .as_ref()
                    .is_some_and(|from| from.as_str().ends_with("#Child/x")))
                .all(|edge| edge.edge_kind != Some(EdgeKind::Overrides)
                    || !target(edge).ends_with("#Far/x")),
            "{body}"
        );
        for kind in [EdgeKind::Calls, EdgeKind::Overrides] {
            assert!(
                result.omitted.get(&kind).is_some_and(|count| *count > 0),
                "{body} {kind:?}"
            );
        }
    }
}

#[test]
fn python_repeated_methods_and_deletions_select_the_final_class_slot() {
    for (body, selected) in [
        ("def x(self): pass\n    def x(self): pass", "Near"),
        ("def x(self): pass\n    del x", "Far"),
        (
            "def x(self): pass\n    if flag:\n        del x\n    def x(self): pass",
            "Near",
        ),
        ("def\tx(self): pass", "Near"),
    ] {
        let source = format!(
            "class Far:\n    def x(self): pass\nclass Near(Far):\n    {body}\nclass Child(Near):\n    def run(self): return super().x(), self.x()\ndef use(o: Child): return o.x()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let calls = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source).ends_with(".x()"))
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 3, "{body}");
        for call in calls {
            let at = if selected == "Far" {
                source.find("def ")
            } else {
                source[..source.find("class Child").expect("class")].rfind("def")
            }
            .expect("definition") as u64;
            let range = call
                .target_binding
                .as_ref()
                .expect("selected declaration")
                .range();
            assert_eq!(range.start(), at, "{body}");
            assert_eq!(range.end(), at + "def x(self): pass".len() as u64, "{body}");
            assert!(
                target(call).contains(&format!("#{selected}/x")),
                "{body} {call:?}"
            );
        }
    }
}

#[test]
fn python_super_respects_writes_and_near_bindings_hide_properties() {
    let source = "class Far:\n    def x(self): pass\n    @property\n    def size(self): return 1\nclass Near(Far):\n    from other import size\nclass Child(Near):\n    def run(self): return super().x(), self.size\nNear.x = lambda self: 5\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    assert!(calls(&result, "main.py").all(|edge| !target(edge).ends_with("#Far/x")));
    assert!(result.occurrences.iter().all(
        |edge| edge.edge_kind != Some(EdgeKind::Reads) || !target(edge).ends_with("#Far/size")
    ));
    assert!(result.omitted.contains_key(&EdgeKind::Calls));
}
