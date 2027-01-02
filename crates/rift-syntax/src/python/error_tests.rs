//! The retained walk of an errorful source gives the facts of a fresh parse.

use std::collections::BTreeSet;

use super::*;
use crate::{HeldTree, StaticBindingKind};
use rift_core::{FileKey, ProjectPath};

#[test]
fn python_unread_scopes_follow_break_second_edit_and_repair() {
    let provider = PythonSyntaxProvider::default();
    let path = ProjectPath::new("app/a.py").expect("path");
    let healthy = "def leaf():\n    return 1\n\ndef top():\n    return leaf()\n\ndef draft(a):\n    return a\n";
    for error in [
        "return a.",
        "s = ",
        "if a",
        "leaf(",
        "s = \"",
        "s = [",
        "<<<<<<< HEAD\n    a = 1\n=======\n    a = 2\n>>>>>>> branch",
    ] {
        let mut held = HeldTree::default();
        for (revision, text) in [
            healthy.to_owned(),
            healthy.replace("return a\n", &format!("{error}\n")),
            healthy.replace("return a\n", &format!("{error}\n    # editing\n")),
            healthy.to_owned(),
        ]
        .iter()
        .enumerate()
        {
            let key = FileKey::released(
                "fixture".to_owned(),
                revision.to_string(),
                "source".to_owned(),
            );
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&key),
            };
            let warm = provider
                .analyze_held(source, SyntaxLimits::DEFAULT, &mut held)
                .expect("held parse");
            let cold = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("cold parse");
            assert_eq!(warm.facts(), cold.facts(), "{text}");
            let encoded = warm.facts().encode().expect("stored facts");
            let restored =
                crate::SyntaxFacts::decode(text, key.clone(), SyntaxLimits::DEFAULT, &encoded)
                    .expect("restored facts");
            assert_eq!(&restored, cold.facts(), "{text}");
            assert_eq!(
                restored.invalid_declarations(source, SyntaxLimits::DEFAULT),
                cold.facts()
                    .invalid_declarations(source, SyntaxLimits::DEFAULT),
                "{text}"
            );
        }
    }
}

#[test]
fn python_unrelated_errors_keep_property_and_stub_parameters() {
    let property = "class C:\n    @property\n    def item(self): return 1\n    @item.setter\n    def item(self, value): pass\n";
    let stub = "from typing import overload\n@overload\ndef choose(value: int) -> int: ...\n@overload\ndef choose(value: str) -> str: ...\n";
    for (name, healthy) in [("a.py", property), ("a.pyi", stub)] {
        let path = ProjectPath::new(name).expect("source path");
        for text in [
            healthy.to_owned(),
            format!("{healthy}\ndef draft(a):\n    return a.\n"),
        ] {
            let document = PythonSyntaxProvider::default()
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &text,
                        identity: None,
                    },
                    SyntaxLimits::DEFAULT,
                )
                .expect("parse");
            let parameters = document
                .symbols()
                .iter()
                .filter(|symbol| {
                    symbol.is_python_property_receiver() || symbol.is_python_overload_parameter()
                })
                .count();
            assert_eq!(parameters, 2, "{name}: {text}");
        }
    }
}

#[test]
fn python_unread_text_ends_where_the_columns_say_it() {
    for (text, expected) in [
        (
            "def draft(a):\n    return a.\n\ndef top(): first = 1; second = 2\n",
            &["return a."][..],
        ),
        // A method below the damaged header stands in the module.
        (
            "class C(\n    def run(self):\n        pass\n\n    def next(self):\n        pass\n\ndef top():\n    pass\n",
            &["class C(\n    def run(self):\n        pass\n\n    def next(self):\n        pass"][..],
        ),
        (
            "class C\n    def run(self):\n        pass\n\ndef top():\n    pass\n",
            &["def run(self):\n        pass"][..],
        ),
        (
            "def draft(leaf)\n\ndef leaf():\n    pass\n\ndef top():\n    pass\n",
            &["(leaf)\n\ndef leaf():\n    pass"][..],
        ),
        ("def top():\n    pass\n\nother = \n", &["other ="][..]),
    ] {
        let tree = python_parser()
            .expect("parser")
            .parse(text, None)
            .expect("tree");
        let found = unread::unread_text(tree.root_node(), text);
        let found = found
            .places
            .iter()
            .map(|place| &text[place.range.clone()])
            .collect::<Vec<_>>();
        assert_eq!(found, expected, "{text}");
    }
}

#[test]
fn python_many_errors_on_one_line_record_each_name_and_scope_once() {
    const DEPTH: usize = 12;
    const ERRORS: usize = 200;
    let arguments = (0..ERRORS)
        .map(|at| format!("a{at}="))
        .collect::<Vec<_>>()
        .join(", ");
    let text = format!(
        "def draft():\n    return {}call({arguments})\n",
        "lambda: ".repeat(DEPTH)
    );
    let path = ProjectPath::new("app/a.py").expect("path");
    let source = SyntaxSource {
        path: &path,
        text: &text,
        identity: None,
    };
    let document = PythonSyntaxProvider::default()
        .analyze(source, SyntaxLimits::DEFAULT)
        .expect("parse");
    let facts = document.facts().static_facts().expect("static facts");
    let names = facts
        .bindings()
        .iter()
        .filter(|binding| binding.kind == StaticBindingKind::Shadow)
        .map(|binding| (binding.scope, binding.name))
        .collect::<Vec<_>>();
    // The first unread `=` stands behind the first argument.
    assert_eq!(names.len(), ERRORS - 1, "{names:?}");
    assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), names.len());
    let unread = facts.unsupported_bindings();
    assert_eq!(unread.len(), ERRORS + DEPTH + 1, "{unread:?}");
    assert_eq!(unread.iter().collect::<BTreeSet<_>>().len(), unread.len());
}
