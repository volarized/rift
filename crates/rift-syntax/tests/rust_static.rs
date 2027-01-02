//! Rust declarations and static syntax evidence.

use rift_core::ProjectPath;
use rift_syntax::{RustSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

#[test]
fn test_rust_reference_and_slice_impls_keep_authored_owner_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_reference_and_slice_impls_keep_authored_owner_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "impl<'a> Count for &'a Item { fn read(&self) {} } impl Count for &mut Item { fn read(&self) {} } impl Count for [u8] { fn read(&self) {} } impl Count for &[u8] { fn read(&self) {} }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let implementations = document
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == "impl_item")
        .collect::<Vec<_>>();
    assert_eq!(
        implementations
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["&Item", "&mut Item", "[u8]", "&[u8]"]
    );
    let facts = document.facts().static_facts().expect("static facts");
    assert_eq!(
        facts
            .inherent_impls()
            .iter()
            .map(
                |implementation| &source[usize::try_from(implementation.type_path.start)
                    .expect("start")
                    ..usize::try_from(implementation.type_path.end).expect("end")]
            )
            .collect::<Vec<_>>(),
        ["&'a Item", "&mut Item", "[u8]", "&[u8]"]
    );
    for implementation in implementations {
        assert!(document.symbols().iter().any(|member| member.name == "read"
            && member.container.as_deref() == Some(implementation.name.as_str())));
    }
}

#[test]
fn test_rust_grouped_imports_keep_each_binding() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_grouped_imports_keep_each_binding"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "use crate::jobs::{Task, leaf as run};";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    assert_eq!(facts.bindings().len(), 2);
    assert!(facts.unsupported_bindings().is_empty());
}

#[test]
fn test_rust_generic_impl_keeps_its_named_type() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_generic_impl_keeps_its_named_type"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "struct Task<T> { value: T } impl<T> Task<T> { fn new() {} }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    assert_eq!(facts.inherent_impls().len(), 1);
}

#[test]
fn test_rust_impl_is_a_contribution_of_its_named_type() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_impl_is_a_contribution_of_its_named_type"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "struct Task; impl Task { fn run(&self) {} }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let implementation = document
        .symbols()
        .iter()
        .find(|symbol| symbol.kind == "impl_item")
        .expect("impl declaration");
    assert_eq!(implementation.name, "Task");
    assert_eq!(implementation.qualified_name, "Task");
    assert!(implementation.body_range.is_some());
}

#[test]
fn test_rust_pointer_impls_name_their_pointee_like_references() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_pointer_impls_name_their_pointee_like_references"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "impl<T> Pointer for *const T { fn p(self) {} } impl<T> Pointer for *mut Vec<T> { fn p(self) {} } impl<T> Pointer for *const &mut T { fn p(self) {} }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let implementations = document
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == "impl_item")
        .collect::<Vec<_>>();
    assert_eq!(
        implementations
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        ["*constT", "*mutVec", "*const&mut T"]
    );
    for implementation in implementations {
        assert!(implementation.is_rust_structural_impl());
        assert!(document.symbols().iter().any(|member| member.name == "p"
            && member.container.as_deref() == Some(implementation.name.as_str())));
    }
}

#[test]
fn test_rust_cfg_attr_without_cfg_keeps_items_unconditional() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_cfg_attr_without_cfg_keeps_items_unconditional"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "#![cfg_attr(docsrs, feature(doc_cfg))]\n#![cfg_attr(not(feature = \"std\"), no_std)]\nfn leaf() {}";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    assert!(
        document
            .facts()
            .static_facts()
            .expect("static facts")
            .conditional_items()
            .is_empty()
    );
}

#[test]
fn test_rust_named_closure_keeps_a_callable_declaration() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_named_closure_keeps_a_callable_declaration"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "fn run() { let next = || 1; next(); }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let closure = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "next")
        .expect("closure declaration");
    assert_eq!(closure.kind, "let_declaration");
    assert_eq!(closure.container.as_deref(), Some("run"));
}

#[test]
fn test_rust_wildcard_closure_does_not_declare_a_binding() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_wildcard_closure_does_not_declare_a_binding"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: "fn run() { let _ = || 1; }",
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    assert!(
        !document
            .symbols()
            .iter()
            .any(|symbol| symbol.kind == "let_declaration")
    );
}

#[test]
fn test_rust_use_paths_stay_inside_their_recorded_scope() {
    use rift_syntax::{ByteRange, StaticFacts, StaticFactsParts, StaticRustUse};
    let parts = StaticFactsParts {
        rust_uses: vec![StaticRustUse {
            range: ByteRange { start: 2, end: 3 },
            path: vec![ByteRange { start: 0, end: 1 }],
            scope: rift_syntax::ScopeRange::Inner(ByteRange { start: 2, end: 3 }),
            glob: false,
            shadow: rift_syntax::RustPreludeMacros::NONE,
            visibility: None,
        }],
        ..StaticFactsParts::default()
    };
    assert!(StaticFacts::from_parts("a b", SyntaxLimits::default(), parts).is_err());
}

#[test]
fn test_rust_mutable_locals_restore_only_sorted_source_ranges() {
    use rift_syntax::{ByteRange, StaticFacts, StaticFactsParts};
    let restore = |source: &str, ranges: &[(u64, u64)]| {
        let parts = StaticFactsParts {
            rust_mutable_locals: ranges
                .iter()
                .map(|&(start, end)| ByteRange { start, end })
                .collect(),
            ..StaticFactsParts::default()
        };
        StaticFacts::from_parts(source, SyntaxLimits::default(), parts)
    };
    let restored = restore("a b", &[(0, 1), (2, 3)]).expect("sorted source ranges");
    assert_eq!(restored.rust_mutable_locals().len(), 2);
    for (source, ranges) in [
        ("x", &[(0, 2)][..]),
        ("x", &[(1, 1)][..]),
        ("ab", &[(2, 1)][..]),
        ("é", &[(0, 1)][..]),
        ("a b", &[(2, 3), (0, 1)][..]),
    ] {
        assert!(restore(source, ranges).is_err(), "{source:?} {ranges:?}");
    }
}

#[test]
fn test_rust_use_path_components_share_the_syntax_bound() {
    use rift_syntax::{ByteRange, StaticFacts, StaticFactsParts, StaticRustUse};
    let range = ByteRange { start: 0, end: 1 };
    let parts = StaticFactsParts {
        rust_uses: vec![
            StaticRustUse {
                range,
                path: vec![range; 3],
                scope: rift_syntax::ScopeRange::Inner(range),
                glob: false,
                shadow: rift_syntax::RustPreludeMacros::NONE,
                visibility: None,
            };
            3
        ],
        ..StaticFactsParts::default()
    };
    let limits = SyntaxLimits::new(10, 8, 10).expect("limits");
    assert!(StaticFacts::from_parts("a", limits, parts).is_err());
}

#[test]
fn test_rust_grouped_imports_refuse_before_copying_past_the_bound() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_grouped_imports_refuse_before_copying_past_the_bound"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let names = (0..40)
        .map(|index| format!("t{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let text = format!(
        "use crate::{{{}{}{}}};",
        "a::{".repeat(30),
        names,
        "}".repeat(30)
    );
    let source = SyntaxSource {
        path: &path,
        text: &text,
        identity: Some(&fixture_file_key_1),
    };
    let provider = RustSyntaxProvider::default();
    assert!(provider.analyze(source, SyntaxLimits::default()).is_ok());
    let limits = SyntaxLimits::new(10_000, 1_024, 128).expect("limits");
    let error = provider
        .analyze(source, limits)
        .expect_err("copied paths exceed bound");
    assert_eq!(error.slug().as_str(), "rift.syntax.facts_count_exceeded");
}

#[test]
fn test_rust_trait_default_captures_its_receiver_owner() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_trait_default_captures_its_receiver_owner"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source =
        "trait Count { fn remaining(&self) -> usize; fn get(&self) -> usize { self.remaining() } }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    assert!(facts.bindings().iter().any(|binding| {
        matches!(binding.kind, rift_syntax::StaticBindingKind::RustReceiver { type_path } if &source[usize::try_from(type_path.start).expect("offset")..usize::try_from(type_path.end).expect("offset")] == "Count")
    }));
}

#[test]
fn test_rust_inline_and_where_bounds_retain_authored_paths() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_inline_and_where_bounds_retain_authored_paths"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source =
        "fn inline<T: Count>(item: &T) {} fn bounded<T>(item: &T) where T: crate::Count {}";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let bounds = facts
        .declared_types()
        .iter()
        .map(|&(name, bound)| {
            let text = |range: rift_syntax::ByteRange| {
                &source[usize::try_from(range.start).expect("offset")
                    ..usize::try_from(range.end).expect("offset")]
            };
            (text(name), text(bound))
        })
        .collect::<Vec<_>>();
    assert_eq!(bounds, [("T", "Count"), ("T", "crate::Count")]);
}

#[test]
fn test_rust_conditional_items_keep_their_authored_attribute_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_conditional_items_keep_their_authored_attribute_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "#[cfg(feature=\"std\")]\nfn leaf() {}";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let conditions = document
        .facts()
        .static_facts()
        .expect("static facts")
        .conditional_items();
    assert_eq!(conditions.len(), 1);
    let condition = conditions[0];
    let text = |range: rift_syntax::ByteRange| {
        &source[usize::try_from(range.start).expect("offset")
            ..usize::try_from(range.end).expect("offset")]
    };
    assert_eq!(text(condition.attribute), "#[cfg(feature=\"std\")]");
    assert_eq!(text(condition.range), "fn leaf() {}");
}

#[test]
fn test_rust_local_return_facts_keep_authored_initializer_and_return_type() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_local_return_facts_keep_authored_initializer_and_return_type"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "struct Item; impl Item { fn copy(&self) -> Self { Self } fn run(&self) { let copy = self.copy(); } }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let text = |range: rift_syntax::ByteRange| {
        &source[usize::try_from(range.start).expect("offset")
            ..usize::try_from(range.end).expect("offset")]
    };
    assert!(
        facts
            .declared_types()
            .iter()
            .any(|&(name, result)| text(name) == "copy" && text(result) == "Self")
    );
    assert!(facts.bindings().iter().any(|binding| matches!(binding.kind, rift_syntax::StaticBindingKind::RustValue { initializer, .. } if text(binding.name) == "copy" && text(initializer) == "self.copy()")));
}

#[test]
fn test_rust_macro_token_errors_keep_authored_declarations_and_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_macro_token_errors_keep_authored_declarations_and_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "macro_rules! marker { (~) => {}; } fn leaf() {} fn run() { leaf(); }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let marker = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "marker")
        .expect("macro");
    assert_eq!(
        &source[usize::try_from(marker.item_range.start).expect("start")
            ..usize::try_from(marker.item_range.end).expect("end")],
        "macro_rules! marker { (~) => {}; }"
    );
    let invalid = RustSyntaxProvider::default()
        .invalid_declarations(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
            &[marker.item_range],
        )
        .expect("validation");
    assert!(
        invalid.is_empty(),
        "opaque body errors do not invalidate the macro header"
    );
    let facts = document.facts().static_facts().expect("static facts");
    assert_eq!(facts.calls().len(), 1);
}

#[test]
fn test_rust_tuple_impls_keep_authored_structural_owner_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_tuple_impls_keep_authored_structural_owner_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "impl Pair for (usize, u8) { fn total(&self) {} } impl Pair for (u8, usize) { fn total(&self) {} } impl Pair for (usize,) { fn total(&self) {} } impl Pair for () { fn total(&self) {} } impl<'a> Pair for (&'a Item, [u8]) { fn total(&self) {} } impl Pair for (Item) { fn total(&self) {} }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let owners = facts
        .inherent_impls()
        .iter()
        .map(|implementation| {
            &source[usize::try_from(implementation.type_path.start).expect("start")
                ..usize::try_from(implementation.type_path.end).expect("end")]
        })
        .collect::<Vec<_>>();
    assert_eq!(
        owners,
        [
            "(usize, u8)",
            "(u8, usize)",
            "(usize,)",
            "()",
            "(&'a Item, [u8])",
            "Item"
        ]
    );
    let names = document
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == "impl_item")
        .map(|symbol| symbol.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "(usize,u8)",
            "(u8,usize)",
            "(usize,)",
            "()",
            "(&Item,[u8])",
            "Item"
        ]
    );
}

#[test]
fn test_rust_reexport_imports_keep_authored_visibility_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_reexport_imports_keep_authored_visibility_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "pub(crate) use crate::Item; use crate::Other;";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let uses = document
        .facts()
        .static_facts()
        .expect("static facts")
        .rust_uses();
    let visibility = uses[0].visibility.expect("restricted visibility");
    assert_eq!(
        &source[usize::try_from(visibility.start).expect("start")
            ..usize::try_from(visibility.end).expect("end")],
        "pub(crate)"
    );
    assert!(uses[1].visibility.is_none());
}

#[test]
fn test_rust_function_pointer_results_keep_authored_types_and_receivers() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_function_pointer_results_keep_authored_types_and_receivers"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source =
        "struct Table { make: fn() -> Item } fn run(table: &Table) { (table.make)().read(); }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let text = |range: rift_syntax::ByteRange| {
        &source
            [usize::try_from(range.start).expect("start")..usize::try_from(range.end).expect("end")]
    };
    assert!(
        facts
            .declared_types()
            .iter()
            .any(|&(name, result)| text(name) == "make" && text(result) == "Item")
    );
    assert!(facts.calls().iter().any(|call| matches!(call.callee, rift_syntax::StaticCallee::Member { receiver, member } if text(receiver) == "(table.make)()" && text(member) == "read")));
}

/// The texts of the places whose calls and bindings the parser could not read.
fn unsupported(source: &str) -> Vec<&str> {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::unsupported").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    document
        .facts()
        .static_facts()
        .expect("static facts")
        .unsupported_bindings()
        .iter()
        .map(|range| {
            &source[usize::try_from(range.start).expect("start")
                ..usize::try_from(range.end).expect("end")]
        })
        .collect()
}

#[test]
fn test_rust_unread_source_is_bounded_by_the_element_around_it() {
    // #1099: the parser closed the element around each place.
    for (source, expected) in [
        ("type H = R<-1, 2>;\nfn f() {}\n", &["<-1, 2>"][..]),
        ("fn h() where (): Copy {}\n", &["()"]),
        (
            "extern \"C\" { pub type Broken = ; fn adjacent(); }\n",
            &["pub type Broken = ;"],
        ),
        (
            "extern \"C\" { pub type Broken = [ ; fn adjacent(); }\n",
            &["{ pub type Broken = [ ; fn adjacent(); }"],
        ),
    ] {
        let mut found = unsupported(source);
        found.dedup();
        assert_eq!(found, expected, "{source}");
    }
    // The parser can recognize the names bordering the unread part of this item.
    let names = (0..67).fold(String::new(), |names, name| names + &format!(" n{name}"));
    let many = format!("extern \"C\" {{ pub type{names}; }}\n");
    let found = unsupported(&many);
    assert!(
        found
            .iter()
            .any(|place| place.starts_with('{') && place.ends_with('}')),
        "a place with too many names costs its scope: {found:?}"
    );
}

#[test]
fn test_rust_supported_syntax_keeps_only_the_unread_macro_range() {
    let source = "extern \"C\" { pub type Opaque; }\n\
                  fn f() { let Held { #[cfg(all())] u, .. } = held; let made = try!(u); }\n\
                  fn g() {}\n";
    assert_eq!(unsupported(source), ["try!(u)"]);
}

#[test]
fn test_rust_pattern_macro_records_only_its_own_call() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_pattern_macro_records_only_its_own_call"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    // The walk reaches a macro in every pattern position, so the call itself is the only
    // unsupported range and a textual macro call.
    for source in [
        "fn m(v: u8) -> u8 { match v { three!() => 0, other => other } }",
        "fn m(v: u8) -> u8 { match v { 0 | three!() => 0, other => other } }",
        "fn m(v: u8) { let three!() = v; }",
        "fn m(v: u8) { let three!() = v else { return }; }",
        "fn m(v: u8) { if let three!() = v {} }",
        "fn m(v: u8) { while let three!() = v {} }",
        "fn m(v: &[u8]) { for three!() in v {} }",
        "fn m() { let f = |three!(): u8| 0; }",
        "fn m() { let f = |(a, three!())| a; }",
        "fn m(three!(): u8) {}",
        "fn m(v: Option<(u8, [u8; 1])>) { if let Some((a, [three!()])) = v {} }",
        "fn m(v: P) { match v { P { x: Some(three!()), .. } => {} _ => {} } }",
    ] {
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax");
        assert!(!document.has_errors(), "{source}");
        let facts = document.facts().static_facts().expect("static facts");
        let calls = facts
            .rust_textual_macro_calls()
            .iter()
            .map(|call| {
                &source[usize::try_from(call.range.start).expect("start")
                    ..usize::try_from(call.range.end).expect("end")]
            })
            .collect::<Vec<_>>();
        assert_eq!(calls, ["three!()"], "{source}");
        assert_eq!(unsupported(source), ["three!()"], "{source}");
    }
}

#[test]
fn test_rust_self_cast_operand_records_receiver_read() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_self_cast_operand_records_receiver_read"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "enum Id { One } impl Id { fn raw(self) -> u64 { self as u64 } }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let start = u64::try_from(source.rfind("self").expect("cast operand")).expect("start");
    let target = rift_syntax::ByteRange {
        start,
        end: start + 4,
    };
    let reads = document
        .facts()
        .static_facts()
        .expect("static facts")
        .references();
    assert!(
        reads.iter().any(|reference| reference.target == target
            && reference.role == rift_core::ReferenceRole::Read),
        "self cast operand must record a receiver read"
    );
}

#[test]
fn test_rust_value_paths_record_receivers_and_operands_once() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_value_paths_record_receivers_and_operands_once"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "fn read() { VALUE.get(); crate::VALUE.get(); VALUE + OTHER; crate::VALUE - crate::OTHER; -VALUE; -crate::VALUE; }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let reads = facts.rust_value_reads();
    let expected = [
        "VALUE",
        "crate::VALUE",
        "VALUE",
        "OTHER",
        "crate::VALUE",
        "crate::OTHER",
        "VALUE",
        "crate::VALUE",
    ];
    let mut offset = 0;
    let expected = expected.map(|text| {
        let start = offset + source[offset..].find(text).expect("value path");
        offset = start + text.len();
        (
            u64::try_from(start).expect("start"),
            u64::try_from(offset).expect("end"),
            false,
        )
    });
    assert_eq!(
        reads
            .iter()
            .map(|read| (read.range.start, read.range.end, read.pattern))
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn test_rust_value_paths_record_every_expression_position_once() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_value_paths_record_every_expression_position_once"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "const Q: [u8; AA] = [0; 1]; enum E { V = BB } \
        fn f(p: u8) -> u8 { let local = CC[0]; xx += DD; yy = EE; (FF); &GG; HH as u8; [0; II]; \
        call(JJ); KK.m(); m!(LL); MM(1); match NN { OO => PP, _ if QQ => RR }; \
        S { a: TT, UU }; crate::VV as u8 }";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let expected = [
        "AA",
        "BB",
        "local",
        "CC",
        "xx",
        "DD",
        "EE",
        "FF",
        "GG",
        "HH",
        "II",
        "KK",
        "NN",
        "OO",
        "PP",
        "QQ",
        "RR",
        "TT",
        "UU",
        "crate::VV",
    ];
    let mut offset = 0;
    let expected = expected.map(|text| {
        let start = offset + source[offset..].find(text).expect("value path");
        offset = start + text.len();
        (
            u64::try_from(start).expect("start"),
            u64::try_from(offset).expect("end"),
            text == "OO" || text == "local",
        )
    });
    assert_eq!(
        facts
            .rust_value_reads()
            .iter()
            .map(|read| (read.range.start, read.range.end, read.pattern))
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn test_rust_pattern_reads_in_refutable_positions_and_plain_lets() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::test_rust_pattern_reads_in_refutable_positions_and_plain_lets"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("path");
    for (statement, refutable) in [
        ("let LIMIT = x;", true),
        ("let (LIMIT,) = (x,);", false),
        ("let Some(LIMIT) = x;", false),
        ("let ref LIMIT = x;", false),
        ("for LIMIT in x {}", false),
        ("let _ = |LIMIT| 0;", false),
        ("match x { LIMIT => 0 }", true),
        ("match x { Some(Some(LIMIT)) => 0, _ => 1 }", true),
        ("if let Some(LIMIT) = x {}", true),
        ("while let Some(LIMIT) = x {}", true),
        ("let LIMIT = x else { return; };", true),
        ("let Some(LIMIT) = x else { return; };", true),
    ] {
        let source = format!("fn f(x: u8) {{ {statement} }}");
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax");
        let actual = document
            .facts()
            .static_facts()
            .expect("static facts")
            .rust_value_reads()
            .iter()
            .filter(|read| read.pattern)
            .map(|read| (read.range.start, read.range.end))
            .collect::<Vec<_>>();
        let expected = source
            .match_indices("LIMIT")
            .filter(|_| refutable)
            .map(|(start, name)| {
                (
                    u64::try_from(start).expect("start"),
                    u64::try_from(start + name.len()).expect("end"),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{source}");
    }
}

#[test]
fn trait_object_and_opaque_receivers_keep_their_bound_ranges() {
    let key = rift_core::FileKey::released(
        module_path!().to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = "fn a(x: &dyn Go) {} fn b(x: impl Go + Other) {} fn c(x: Box<dyn Go>) {}";
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&key),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let written = facts
        .bindings()
        .iter()
        .filter_map(|binding| {
            let rift_syntax::StaticBindingKind::RustReceiver { type_path } = binding.kind else {
                return None;
            };
            Some(
                &source[usize::try_from(type_path.start).expect("start")
                    ..usize::try_from(type_path.end).expect("end")],
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(written, ["dyn Go", "impl Go + Other", "Box"]);
}

#[test]
fn test_rust_break_values_keep_their_calls() {
    use rift_syntax::StaticCallee::{Direct, Qualified};

    let identity = rift_core::FileKey::released(
        concat!(module_path!(), "::test_rust_break_values_keep_their_calls").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let path = ProjectPath::new("src/lib.rs").expect("path");

    for (expression, expected) in [
        (
            "'found: { break 'found &mut list[size()]; }",
            &[("size()", Direct)][..],
        ),
        ("loop { break &mut list[size()]; }", &[("size()", Direct)]),
        (
            "'found: { break 'found &raw mut list[size()]; }",
            &[("size()", Direct)],
        ),
        (
            "'found: { break 'found &mut Item { v: late() }; }",
            &[("Item { v: late() }", Qualified), ("late()", Direct)],
        ),
        (
            "'found: { break 'found [late(), late()]; }",
            &[("late()", Direct), ("late()", Direct)],
        ),
        (
            "'found: { break 'found <Item>::build(late()); }",
            &[("<Item>::build(late())", Qualified), ("late()", Direct)],
        ),
        (
            "'found: { break 'found &mut *make(list); }",
            &[("make(list)", Direct)],
        ),
    ] {
        let source = format!("fn run() {{ {expression}; following(); }}");
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &source,
                    identity: Some(&identity),
                },
                SyntaxLimits::default(),
            )
            .expect("syntax");
        assert!(!document.has_errors(), "{expression}");
        let mut calls = document
            .facts()
            .static_facts()
            .expect("static facts")
            .calls()
            .iter()
            .collect::<Vec<_>>();
        calls.sort_unstable_by_key(|call| call.range.start);
        let actual = calls
            .iter()
            .map(|call| {
                let start = usize::try_from(call.range.start).expect("call start");
                let end = usize::try_from(call.range.end).expect("call end");
                (&source[start..end], call.callee)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [expected, &[("following()", Direct)]].concat(),
            "{expression}"
        );
    }
}

#[test]
fn rust_expression_macro_arguments_keep_authored_ranges_and_delimiters() {
    let identity = rift_core::FileKey::released(
        concat!(module_path!(), "::rust_expression_macro_arguments").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let path = ProjectPath::new("src/lib.rs").expect("path");
    let source = r#"
fn run(p: P) {
    println!("é {}", dbg!(leaf()));
    assert_eq!(p.x, other(1, 2));
    let _ = vec![item(); count()];
    let _ = matches!(read(), Some(x) if ok(x),);
    let _ = matches!(pick::<u8, u16>(), true);
    let _ = format_args!("é {}", shown());
    custom!(hidden());
    stringify!(tokens());
}
"#;
    let document = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&identity),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let facts = document.facts().static_facts().expect("static facts");
    let text = |range: rift_syntax::ByteRange| {
        &source
            [usize::try_from(range.start).expect("start")..usize::try_from(range.end).expect("end")]
    };
    assert_eq!(
        facts
            .calls()
            .iter()
            .map(|call| text(call.range))
            .collect::<Vec<_>>(),
        [
            "leaf()",
            "other(1, 2)",
            "item()",
            "count()",
            "read()",
            "ok(x)",
            "pick::<u8, u16>()",
            "shown()"
        ]
    );
    assert!(
        facts
            .references()
            .iter()
            .any(|reference| text(reference.target) == "p.x"
                && reference.role == rift_core::ReferenceRole::Read)
    );
    assert_eq!(
        unsupported(source),
        ["custom!(hidden())", "stringify!(tokens())"]
    );
}
