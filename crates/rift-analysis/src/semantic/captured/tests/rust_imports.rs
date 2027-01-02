//! The names the `use` items of the Rust files give, held by file from one publication to
//! the next. Every step of these tests equals a build from nothing.

use rift_core::ProjectPath;

use super::rust_member_types::{Case, LIB, NO_C, NO_D, PLAIN, assert_equal, build};
use super::{
    Followed, assert_a_chain_beside_a_package_equals_cold_builds, project_following, source_file,
};
use crate::{PackageSource, WorkspaceSemantics};

/// A file that calls the method of a type it reaches as `crate::a::T`.
const READS_A: &[Option<&str>] = &[Some("use crate::a::T;\npub fn run(t: T) { t.fire(); }\n")];
const TYPE_IN_C: &str = "pub struct T;\nimpl T { pub fn fire(&self) {} }\n\
    pub struct U;\nimpl U { pub fn fire(&self) {} }\n";

/// A new function changes no name another file gives, so only the `use` items of its own
/// file are read again.
#[test]
fn a_new_function_reads_the_imports_of_its_file_alone() {
    let lib = source_file("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
    let a = source_file("src/a.rs", "pub use crate::c::T;\n");
    let b = |more: &str| {
        let text = format!("use crate::a::T;\npub fn run(t: T) {{ t.fire(); }}\n{more}");
        source_file("src/b.rs", &text)
    };
    let c = source_file("src/c.rs", TYPE_IN_C);
    let (before, after) = (b(""), b("pub fn more() { run(crate::c::T); }\n"));
    let first = build(&[&lib, &a, &before, &c], false, 1, (None, None));
    let files = [&lib, &a, &after, &c];
    let warm = build(&files, false, 2, (Some(&first), None));
    assert_equal(
        &warm,
        &build(&files, false, 2, (None, None)),
        "a new function",
    );
    let steps = |view: &crate::WorkspaceSemantics| {
        let replay = view.static_replay().expect("a record");
        replay.rust_import_steps()
    };
    assert_eq!((steps(&first), steps(&warm)), (4, 1));
}

/// An export is missing, private, public and gone again, and its path leads from one type
/// to another. The file that reads it stays as it is.
#[test]
fn a_reader_follows_an_export_that_appears_and_changes() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[
                    Some(""),
                    Some("use crate::c::T;\n"),
                    Some("pub use crate::c::T;\n"),
                    Some("pub use crate::c::U as T;\n"),
                    // Moves the path among the `use` paths of the file.
                    Some("pub use crate::c::T as Other;\npub use crate::c::U as T;\n"),
                ],
            ),
            ("src/b.rs", READS_A),
            ("src/c.rs", &[Some(TYPE_IN_C)]),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 1, 0, 0, 0], false, false),
            (&[0, 2, 0, 0, 0], false, true),
            (&[0, 3, 0, 0, 0], false, true),
            (&[0, 4, 0, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], false, false),
        ],
    };
    case.check("an export");
}

/// Two exports give one name, so it names nothing until one of them goes.
#[test]
fn a_name_two_exports_give_belongs_to_the_one_that_is_left() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[
                    Some("pub use crate::c::T;\n"),
                    Some("pub use crate::c::T;\npub use crate::c::U as T;\n"),
                    Some("pub use crate::c::U as T;\n"),
                ],
            ),
            ("src/b.rs", READS_A),
            ("src/c.rs", &[Some(TYPE_IN_C)]),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 1, 0, 0, 0], false, false),
            (&[0, 2, 0, 0, 0], false, true),
            (&[0, 1, 0, 0, 0], false, false),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("two exports of one name");
}

/// The first segment of a path names a dependency until the module declares an item with
/// that name.
#[test]
fn the_head_of_a_path_becomes_an_item_of_the_module() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[
                    Some("pub use tool::T;\n"),
                    Some(
                        "pub use tool::T;\npub mod tool { pub struct T;\n\
                         impl T { pub fn fire(&self) {} } }\n",
                    ),
                ],
            ),
            ("src/b.rs", READS_A),
            NO_C,
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 1, 0, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], false, false),
        ],
    };
    case.check("the head of a path");
}

/// The feature decides which of two exports there is. No file differs.
#[test]
fn an_export_under_a_condition_follows_the_manifest() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "#[cfg(feature = \"extra\")]\npub use crate::c::T;\n\
                     #[cfg(not(feature = \"extra\"))]\npub use crate::c::U as T;\n",
                )],
            ),
            ("src/b.rs", READS_A),
            ("src/c.rs", &[Some(TYPE_IN_C)]),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], true, true),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("an export under a condition");
}

/// The module line gives the file with the export another path. The file stays as it is.
#[test]
fn the_exports_of_a_file_follow_its_module_line() {
    let case = Case {
        files: &[
            (
                "src/lib.rs",
                &[
                    Some("pub mod a;\npub mod b;\npub mod c;\n"),
                    Some("#[path = \"a.rs\"]\npub mod z;\npub mod b;\npub mod c;\n"),
                    Some("pub mod b;\npub mod c;\n"),
                ],
            ),
            (
                "src/a.rs",
                &[Some("pub use crate::c::*;\npub use crate::c::T;\n")],
            ),
            (
                "src/b.rs",
                &[
                    Some("use crate::a::T;\npub fn run(t: T) { t.fire(); }\n"),
                    Some("use crate::z::T;\npub fn run(t: T) { t.fire(); }\n"),
                ],
            ),
            ("src/c.rs", &[Some(TYPE_IN_C)]),
        ],
        states: &[
            (&[0, 0, 0, 0], false, true),
            (&[1, 0, 0, 0], false, false),
            (&[1, 0, 1, 0], false, true),
            (&[2, 0, 1, 0], false, false),
            (&[0, 0, 0, 0], false, true),
        ],
    };
    case.check("another module line");
}

/// A second package with a library of the same crate name comes and goes, manifest and root
/// together. The name leads to no root while two manifests declare it. The files with the
/// `use` items stay as they are.
#[test]
fn a_second_library_of_one_crate_name_comes_and_goes() {
    const TREE: &[(&str, &str)] = &[
        ("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n"),
        ("src/a.rs", "pub use crate::c::T;\n"),
        (
            "src/b.rs",
            "use crate::a::T;\npub fn run(t: T) { t.fire(); }\n",
        ),
        ("src/c.rs", TYPE_IN_C),
    ];
    const OTHER: &str = "[package]\nname = 'other'\nversion = '0.1.0'\nedition = '2021'\n\
        [lib]\nname = 'app'\n";
    /// The same package with a library of its own name.
    const APART: &str = "[package]\nname = 'other'\nversion = '0.1.0'\nedition = '2021'\n";
    const SECOND_ROOT: (&str, &[Option<&str>]) =
        ("other/src/lib.rs", &[None, Some("pub fn alone() {}\n")]);
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let other = ProjectPath::new("other/Cargo.toml").expect("manifest path");
    let metadata = [
        PackageSource::new(&manifest, PLAIN),
        PackageSource::new(&other, OTHER),
    ];
    let files = TREE.iter().map(|(path, text)| source_file(path, text));
    let files = files.collect::<Vec<_>>();
    let second = source_file(SECOND_ROOT.0, "pub fn alone() {}\n");
    let mut previous: Option<WorkspaceSemantics> = None;
    for (revision, is_there) in (1..).zip([false, true, false, true]) {
        let metadata = &metadata[..=usize::from(is_there)];
        let files = files.iter().chain(is_there.then_some(&second));
        let files = files.collect::<Vec<_>>();
        let after = |previous| {
            let followed = Followed {
                previous,
                prepared: None,
                overlaid: None,
                room: None,
            };
            project_following(&files, metadata, revision, followed)
        };
        let (warm, cold) = (after(previous.as_ref()), after(None));
        assert_equal(&warm, &cold, &format!("a second library: {is_there}"));
        let mut rows = cold.static_occurrences();
        let reaches = rows.any(|row| format!("{:?}", row.target).contains("fire"));
        assert!(is_there || reaches, "revision {revision}");
        previous = Some(warm);
    }

    let texts = TREE.iter().map(|(path, text)| {
        let above = format!("// Above.\n{text}");
        (*path, *text, above)
    });
    let texts = texts.collect::<Vec<_>>();
    let texts = texts
        .iter()
        .map(|(path, text, above)| (*path, [Some(*text), Some(above.as_str())]));
    let texts = texts.collect::<Vec<_>>();
    let tables = texts.iter().map(|(path, texts)| (*path, texts.as_slice()));
    let tables = tables.chain([SECOND_ROOT]).collect::<Vec<_>>();
    // The library takes the name and gives it back over a base where it has the name, and
    // over one where it has not.
    assert_a_chain_beside_a_package_equals_cold_builds(
        &tables,
        (other.as_str(), &[APART, OTHER]),
        Some((&manifest, PLAIN)),
    );
}

#[test]
fn an_import_through_a_reexport_reaches_the_constant_and_the_written_module() {
    let lib = source_file("src/lib.rs", "mod api; mod reader;");
    let api = source_file("src/api.rs", "mod values; pub(crate) use values::LIMIT;");
    let values = source_file("src/api/values.rs", "pub(crate) const LIMIT: usize = 1;");
    let reader = source_file("src/reader.rs", "use crate::api::LIMIT;");
    let view = build(&[&lib, &api, &values, &reader], false, 1, (None, None));
    for suffix in ["/app/api", "/app/api/values#LIMIT"] {
        assert!(
            view.static_occurrences().any(|row| {
                row.role == rift_core::ReferenceRole::Import
                    && row.binding.unit().key().as_str() == "src/reader.rs"
                    && matches!(&row.target, rift_provider::NormalizedTarget::Symbol(id)
                    if id.as_str().ends_with(suffix))
            }),
            "missing import of {suffix}"
        );
    }
}

#[test]
fn a_reexport_names_the_copy_of_a_shared_module_in_its_own_test() {
    let lib = source_file("src/lib.rs", "pub fn run() {}");
    let one = source_file("tests/one.rs", "mod common; pub(crate) use common::LIMIT;");
    let two = source_file("tests/two.rs", "mod common; pub(crate) use common::LIMIT;");
    let common = source_file("tests/common/mod.rs", "pub(crate) const LIMIT: usize = 1;");
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    for name in ["one", "two"] {
        let export = format!("rift://symbol/rust/{name}#LIMIT");
        let target = format!("rift://symbol/rust/{name}/common#LIMIT");
        assert!(
            super::graph_aliases(&view)
                .any(|(from, to)| { from.as_str() == export && to.as_str() == target }),
            "missing re-export of {target}"
        );
    }
}

#[test]
fn each_test_keeps_imports_and_standard_library_calls_in_its_shared_module() {
    let lib = source_file("src/lib.rs", "pub fn run() {}");
    let one = source_file("tests/one.rs", "mod common;");
    let two = source_file("tests/two.rs", "mod common;");
    let common = source_file(
        "tests/common/mod.rs",
        "use std::fmt; pub fn run() { let _ = Vec::<u8>::new(); }",
    );
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    for name in ["one", "two"] {
        for (owner, target) in [("", "/std/fmt"), ("#run", "/alloc/vec#Vec/new")] {
            let from = format!("rift://symbol/rust/{name}/common{owner}");
            assert!(
                view.static_uses().any(|row| {
                    row.owner.is_some_and(|id| id.as_str() == from)
                        && matches!(row.target, rift_provider::NormalizedTarget::Symbol(id)
                        if id.as_str().ends_with(target))
                }),
                "missing edge from {from} to {target}"
            );
        }
    }
}

#[test]
fn shared_modules_resolve_an_associated_type_from_another_impl() {
    let lib = source_file("src/lib.rs", "pub fn run() {}");
    let one = source_file("tests/one.rs", "mod common;");
    let two = source_file("tests/two.rs", "mod common;");
    let common = source_file(
        "tests/common/mod.rs",
        "struct Item(u8);
         impl std::ops::Deref for Item {
             type Target = u8;
             fn deref(&self) -> &Self::Target { &self.0 }
         }
         impl std::ops::DerefMut for Item {
             fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
         }",
    );
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    for name in ["one", "two"] {
        let item = format!("rift://symbol/rust/{name}/common#Item");
        let from = format!("{item}/deref_mut");
        let to = format!("{item}/Target");
        assert!(
            view.static_uses().any(|row| {
                row.owner.is_some_and(|id| id.as_str() == from)
                    && matches!(row.target, rift_provider::NormalizedTarget::Symbol(id)
                    if id.as_str() == to)
            }),
            "missing type of {from}"
        );
    }
}

#[test]
fn shared_external_calls_have_one_owner_per_placement() {
    let lib = source_file(
        "src/lib.rs",
        "#[path = \"../tests/support.rs\"] mod helpers;",
    );
    let one = source_file("tests/one.rs", "mod support;");
    let two = source_file("tests/two.rs", "mod support;");
    let common = source_file(
        "tests/support.rs",
        "pub fn run() { let _ = Vec::<u8>::new(); }",
    );
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    let mut places = view
        .static_uses()
        .filter(|row| {
            row.callee.is_some()
                && matches!(&row.target, rift_provider::NormalizedTarget::Symbol(id)
            if id.as_str().ends_with("/alloc/vec#Vec/new"))
        })
        .map(|row| {
            row.owner
                .or(row.owner_module)
                .map(|id| id.as_str().split('#').next().expect("module"))
        })
        .collect::<Vec<_>>();
    places.sort();
    assert_eq!(
        places,
        [
            Some("rift://symbol/rust/app/helpers"),
            Some("rift://symbol/rust/one/support"),
            Some("rift://symbol/rust/support"),
            Some("rift://symbol/rust/two/support"),
        ]
    );
}

#[test]
fn shared_impl_headers_belong_to_the_type_named_by_the_alias() {
    let lib = source_file("src/lib.rs", "");
    let root = "struct S<T>(T); struct Marker; mod common;";
    let one = source_file("tests/one.rs", root);
    let two = source_file("tests/two.rs", root);
    let common = source_file(
        "tests/common/mod.rs",
        "use crate::S as Alias; impl Alias<crate::Marker> {}",
    );
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    for name in ["one", "two"] {
        let root = format!("rift://symbol/rust/{name}");
        assert!(
            view.static_uses().any(|row| {
                row.owner
                    .is_some_and(|id| id.as_str() == format!("{root}#S"))
                    && matches!(row.target, rift_provider::NormalizedTarget::Symbol(id)
                    if id.as_str() == format!("{root}#Marker"))
            }),
            "missing use of Marker on {root}#S"
        );
    }
}

#[test]
fn shared_extern_aliases_import_the_crate_and_resolve_calls() {
    let lib = source_file("src/lib.rs", "");
    let one = source_file("tests/one.rs", "mod common;");
    let two = source_file("tests/two.rs", "mod common;");
    let common = source_file(
        "tests/common/mod.rs",
        "extern crate std as platform; pub fn run() { platform::thread::yield_now(); }",
    );
    let view = build(&[&lib, &one, &two, &common], false, 1, (None, None));
    for name in ["one", "two"] {
        for (owner, target) in [("", "/std"), ("#run", "/std/thread#yield_now")] {
            let from = format!("rift://symbol/rust/{name}/common{owner}");
            assert!(
                view.static_uses().any(|row| {
                    row.owner.is_some_and(|id| id.as_str() == from)
                        && matches!(row.target, rift_provider::NormalizedTarget::Symbol(id)
                        if id.as_str().ends_with(target))
                }),
                "missing edge from {from} to {target}"
            );
        }
    }
}

#[test]
fn one_import_names_a_type_and_a_constant() {
    let text = "mod m { pub type Limit = u8; pub const Limit: Limit = 1; } use m::Limit;";
    let lib = source_file("src/lib.rs", text);
    let view = build(&[&lib], false, 1, (None, None));
    let targets = view
        .static_uses()
        .filter(|row| row.kind == rift_protocol::read::EdgeKind::Imports)
        .filter_map(|row| row.target_source)
        .map(rift_core::DeclarationBinding::range)
        .filter_map(|range| {
            text.get(usize::try_from(range.start()).ok()?..usize::try_from(range.end()).ok()?)
        })
        .collect::<Vec<_>>();
    for item in ["pub type Limit = u8;", "pub const Limit: Limit = 1;"] {
        assert!(targets.contains(&item), "expected {item} among {targets:?}");
    }
}

#[test]
fn shared_rows_respect_the_space_left_for_replay() {
    let [lib, first, second] = super::two_test_crates();
    let common = source_file(
        "tests/common/mod.rs",
        "pub fn run() { std::thread::yield_now(); }",
    );
    let files = [&lib, &first, &second, &common];
    let full = build(&files, false, 1, (None, None));
    let tight = build(&files, false, 1, (None, Some(0)));
    assert_equal(&tight, &full, "no room for shared rows");
    let held = [&full, &tight].map(|view| {
        let replay = view.static_replay().expect("a record");
        replay.takes_shared_uses_from(replay)
    });
    assert_eq!(held, [true, false]);
}

#[test]
fn shared_modules_keep_conditional_items_and_select_calls_per_placement() {
    use rift_protocol::read::EdgeKind;
    use rift_provider::NormalizedTarget;

    let lib = source_file("src/lib.rs", "");
    let first = source_file("tests/first.rs", "mod common;");
    let second = source_file("tests/second.rs", "mod common;");
    let changed = source_file("tests/second.rs", "#[cfg(test)] mod common;");
    let common = source_file(
        "tests/common/mod.rs",
        "fn ordinary() {}
         #[cfg(test)] fn helper() {}
         #[cfg(not(test))] fn normal() { ordinary(); }
         #[cfg(test)] mod checks {
             fn run() { super::helper(); }
         }
         #[cfg(unknown)] mod other { fn nested() {} }",
    );
    let before = build(&[&lib, &first, &second, &common], false, 1, (None, None));
    let files = [&lib, &first, &changed, &common];
    let after = build(&files, false, 2, (Some(&before), None));
    assert_equal(
        &after,
        &build(&files, false, 2, (None, None)),
        "only the second module became test-only",
    );
    for (view, second_normal) in [(&before, true), (&after, false)] {
        let mut targets = view
            .static_uses()
            .filter(|row| row.kind == EdgeKind::Calls)
            .filter_map(|row| match row.target {
                NormalizedTarget::Symbol(id) => Some(id.as_str().to_owned()),
                NormalizedTarget::Contribution(_) => None,
            })
            .collect::<Vec<_>>();
        targets.sort();
        let mut calls = vec![
            "rift://symbol/rust/first/common#helper",
            "rift://symbol/rust/first/common#ordinary",
            "rift://symbol/rust/second/common#helper",
        ];
        if second_normal {
            calls.push("rift://symbol/rust/second/common#ordinary");
        }
        assert_eq!(targets, calls);
        for name in ["first", "second"] {
            for (module, item) in [("checks", "run"), ("other", "nested")] {
                let owner = format!("rift://symbol/rust/{name}/common/{module}");
                let target = format!("{owner}#{item}");
                let count = view
                    .static_uses()
                    .filter(|row| {
                        row.kind == EdgeKind::Contains
                            && row.owner.is_some_and(|id| id.as_str() == owner)
                            && matches!(&row.target, NormalizedTarget::Symbol(id)
                                if id.as_str() == target)
                    })
                    .count();
                assert_eq!(count, 1, "{target}");
            }
        }
    }
}
