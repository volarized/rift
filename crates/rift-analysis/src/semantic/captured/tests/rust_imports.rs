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
    // With so many builds the library takes the name and gives it back over a base where it
    // has the name, and over one where it has not.
    assert_a_chain_beside_a_package_equals_cold_builds(
        &tables,
        (other.as_str(), &[APART, OTHER]),
        Some((&manifest, PLAIN)),
        61,
    );
}
