//! Calls retained while a Python source is being edited.

use super::*;

const ERRORS: &[&str] = &[
    "return a.",
    "s = ",
    "if a",
    "leaf(",
    "s = \"",
    "s = [",
    "<<<<<<< HEAD\n    a = 1\n=======\n    a = 2\n>>>>>>> branch",
];

fn damaged(error: &str, position: usize) -> String {
    let mut parts = vec![
        "def leaf():\n    return 1\n".to_owned(),
        "def top():\n    return leaf()\n".to_owned(),
    ];
    parts.insert(position, format!("def draft(a):\n    {error}\n"));
    parts.join("\n")
}

#[test]
fn python_errors_keep_every_parser_held_independent_call() {
    let user = "from app.a import top\n\ndef u():\n    return top()\n";
    for &error in ERRORS {
        for position in 0..3 {
            let source = damaged(error, position);
            let parsed = syntax("app/a.py", &source);
            let top = parsed
                .facts()
                .symbols()
                .iter()
                .any(|symbol| symbol.qualified_name == "top" && symbol.container.is_none());
            let leaf = parsed
                .facts()
                .symbols()
                .iter()
                .any(|symbol| symbol.qualified_name == "leaf" && symbol.container.is_none());
            let result = resolution(
                "python",
                &[("app/a.py", &source), ("app/user.py", user)],
                &[],
            );
            assert_eq!(
                calls(&result, "app/user.py").count(),
                usize::from(top),
                "{source}"
            );
            assert_eq!(
                calls(&result, "app/a.py").count(),
                usize::from(top && leaf),
                "{source}"
            );
        }
    }
}

#[test]
fn python_unread_local_binding_cannot_keep_a_call_to_an_outer_name() {
    for error in ["leaf = ", "s = ", "if a", "return a."] {
        let source = format!(
            "def leaf():\n    pass\n\ndef draft(a):\n    leaf()\n    {error}\n\ndef top():\n    leaf()\n"
        );
        let result = resolution("python", &[("a.py", &source)], &[]);
        let found = calls(&result, "a.py").collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        assert!(
            found[0]
                .edge_from
                .as_ref()
                .expect("caller")
                .as_str()
                .ends_with("#top")
        );
    }
}

#[test]
fn python_unread_module_text_costs_only_the_names_it_mentions() {
    for (error, expected) in [
        ("other = ", 1),
        ("leaf = ", 0),
        ("from other import * ???", 0),
    ] {
        let source = format!("def leaf():\n    pass\n\n{error}\n\ndef top():\n    leaf()\n");
        let result = resolution("python", &[("a.py", &source)], &[]);
        assert_eq!(calls(&result, "a.py").count(), expected, "{source}");
    }
}

#[test]
fn python_nested_own_binding_survives_an_unread_outer_scope() {
    let source = concat!(
        "def outer():\n",
        "    def inner():\n",
        "        def leaf():\n            pass\n",
        "        leaf()\n",
        "    s = \n",
        "\ndef top():\n    pass\n",
    );
    let result = resolution("python", &[("a.py", source)], &[]);
    let found = calls(&result, "a.py").collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(target_path_ends_with(found[0], &["outer", "inner", "leaf"]));
}

#[test]
fn python_damaged_star_export_keeps_unrelated_names() {
    let source = "def leaf():\n    pass\n\ndef draft(a):\n    return a.\n";
    let user = "from a import *\n\ndef top():\n    leaf()\n";
    let result = resolution("python", &[("a.py", source), ("user.py", user)], &[]);
    assert_eq!(calls(&result, "user.py").count(), 1);
}

#[test]
fn python_unread_class_cannot_select_an_own_or_inherited_method() {
    let source = concat!(
        "class Base:\n    def leaf(self):\n        pass\n",
        "class Broken(Base):\n    s = \n",
        "class Fine:\n    def leaf(self):\n        pass\n",
        "def top():\n    Broken().leaf()\n    Fine().leaf()\n",
    );
    let result = resolution("python", &[("a.py", source)], &[]);
    let found = calls(&result, "a.py")
        .filter(|edge| source_of(edge, source).ends_with(".leaf()"))
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(target_path_ends_with(found[0], &["Fine", "leaf"]));
}

#[test]
fn python_error_is_kept_in_call_coverage() {
    let source = damaged("return a.", 2);
    let result = resolution("python", &[("app/a.py", &source)], &[]);
    assert!(
        result
            .edge_calls
            .values()
            .any(|coverage| !coverage.unresolved.is_empty())
    );
}

#[test]
fn python_unread_star_import_blocks_even_a_known_empty_export_list() {
    let source = concat!(
        "def leaf():\n    pass\n\nfrom other import * ???\n\n",
        "def top():\n    leaf()\n",
    );
    let result = resolution(
        "python",
        &[("a.py", source), ("other.py", "__all__ = []\n")],
        &[],
    );
    assert_eq!(calls(&result, "a.py").count(), 0);
}

#[test]
fn python_error_root_keeps_retained_imports_and_assignments() {
    let source = "from dep import leaf\nkept = leaf\ndef top():\n    return kept()\ndef draft(a):\n    s = [\n";
    let result = resolution(
        "python",
        &[("a.py", source), ("dep.py", "def leaf():\n    pass\n")],
        &[],
    );
    let found = calls(&result, "a.py").collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(target_path_ends_with(found[0], &["leaf"]));
}

#[test]
fn python_unread_star_import_uses_python_token_boundaries() {
    for (error, expected) in [("from other import* ???", 0), ("import other *", 1)] {
        let source = format!("def leaf():\n    pass\n\n{error}\n\ndef top():\n    leaf()\n");
        let result = resolution(
            "python",
            &[("a.py", &source), ("other.py", "__all__ = []\n")],
            &[],
        );
        assert_eq!(calls(&result, "a.py").count(), expected, "{source}");
    }
}

/// The unread text of each source declares, imports or assigns `leaf` again.
#[test]
fn python_unread_text_hides_each_name_that_it_can_bind() {
    for source in [
        // The parser reads the second header line as the return type of the first.
        "from dep import leaf\n\ndef draft(leaf)\n\ndef leaf():\n    pass\n\ndef top():\n    leaf()\n",
        "from dep import leaf\n\ndef draft():\n    s = \"\"\"\n\ndef leaf():\n    pass\n\ndef other():\n    \"\"\"Other.\"\"\"\n\ndef top():\n    leaf()\n",
        "from dep import leaf\n\ndef draft():\n    s = \"\"\"\n\nfrom other import (\n    leaf,\n)\n\ndef other():\n    \"\"\"Other.\"\"\"\n\ndef top():\n    leaf()\n",
        "def leaf():\n    pass\n\ndef draft():\n    global leaf\n    leaf = \n\ndef top():\n    leaf()\n",
    ] {
        let result = resolution(
            "python",
            &[("a.py", source), ("dep.py", "def leaf():\n    pass\n")],
            &[],
        );
        assert_eq!(calls(&result, "a.py").count(), 0, "{source}");
    }
}

/// The parser puts methods below a damaged class header into the module or another suite.
#[test]
fn python_methods_of_a_damaged_class_are_no_callers_under_another_name() {
    for head in [
        "class C(\n",
        "class C(Base\n",
        "class C:\n    if x\n",
        "class C: x = (\n",
    ] {
        let source = format!(
            "from dep import leaf\n\n{head}    def run(self):\n        leaf()\n\n    def next(self):\n        leaf()\n\ndef top():\n    leaf()\n"
        );
        let result = resolution(
            "python",
            &[("a.py", &source), ("dep.py", "def leaf():\n    pass\n")],
            &[],
        );
        let found = calls(&result, "a.py").collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "{source}: {found:?}");
        let from = found[0].edge_from.as_ref().expect("caller");
        assert!(from.as_str().ends_with("#top"), "{source}: {from:?}");
    }
}

/// The damaged header declares a method that hides the inherited one.
#[test]
fn python_damaged_method_header_leaves_no_call_of_the_inherited_method() {
    let source = concat!(
        "def leaf():\n    pass\n\n",
        "class Base:\n    def step(self):\n        pass\n\n",
        "class C(Base):\n    def run(self):\n        self.step()\n\n",
        "    def step(self\n        pass\n\n",
        "class D(C):\n    pass\n\n",
        "def top():\n    C().step()\n    D().step()\n    leaf()\n",
    );
    let result = resolution("python", &[("a.py", source)], &[]);
    let targets = |path: &[&str]| {
        calls(&result, "a.py")
            .filter(|edge| target_path_ends_with(edge, path))
            .count()
    };
    assert_eq!(targets(&["Base", "step"]), 0);
    assert_eq!(targets(&["leaf"]), 1);
}

/// An entry that the unread text can add to the list is missing from it.
#[test]
fn python_unread_export_list_tells_no_missing_name() {
    let result = resolution(
        "python",
        &[
            (
                "a.py",
                "__all__ = [\"other\"]\n__all__ += [\"leaf\" ???\n\ndef leaf():\n    pass\n\ndef other():\n    pass\n",
            ),
            ("dep.py", "def leaf():\n    pass\n"),
            (
                "user.py",
                "from dep import leaf\nfrom a import *\n\ndef top():\n    leaf()\n",
            ),
        ],
        &[],
    );
    assert_eq!(calls(&result, "user.py").count(), 0);
}
