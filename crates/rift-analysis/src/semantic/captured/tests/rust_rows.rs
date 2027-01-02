//! The rows a Rust preparation keeps from the publication before. Every update in these
//! tests is also compared with a whole preparation where it is made (`prepare_rust`).

use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::read::EdgeKind;

use super::{
    Edits, assert_same_uses, project_with_metadata, rust_preparation, source_file, static_outputs,
};
use crate::{IndexedFile, PackageSource, WorkspaceSemantics};

type Text = (&'static str, &'static str);

const APP: Text = (
    "Cargo.toml",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
);

/// The tree an edit starts from.
const TREE: &[Text] = &[
    (
        "src/lib.rs",
        "macro_rules! twice { ($x:expr) => { $x + $x }; }\n#[macro_use]\nmod macros;\n\
         pub mod a;\npub mod b;\npub mod user;\n",
    ),
    (
        "src/macros.rs",
        "macro_rules! thrice { ($x:expr) => { $x + $x + $x }; }\n",
    ),
    (
        "src/a.rs",
        "pub struct Item;\npub fn make() -> Item { Item }\n",
    ),
    (
        "src/b.rs",
        "use crate::a::Item;\nimpl Item { pub fn go(&self) -> u8 { 1 } }\npub use crate::a::*;\n",
    ),
    (
        "src/user.rs",
        "pub use crate::a::make;\npub fn run() -> u8 { crate::b::make().go() }\n",
    ),
    ("tests/common/mod.rs", "pub fn shared() {}\n"),
    (
        "tests/one.rs",
        "mod common;\nfn one() { common::shared(); }\n",
    ),
    (
        "tests/two.rs",
        "mod common;\nfn two() { common::shared(); }\n",
    ),
];

/// One edit of [`TREE`]: the files with another text, `None` where the file goes, and the
/// files whose rows are read again.
struct Edit {
    name: &'static str,
    files: &'static [(&'static str, Option<&'static str>)],
    read_again: &'static [&'static str],
}

const EDITS: &[Edit] = &[
    Edit {
        name: "a function is added",
        files: &[(
            "src/a.rs",
            Some("pub struct Item;\npub fn make() -> Item { Item }\npub fn more() {}\n"),
        )],
        read_again: &["src/a.rs"],
    },
    Edit {
        name: "a function a re-export names is renamed",
        files: &[(
            "src/a.rs",
            Some("pub struct Item;\npub fn build() -> Item { Item }\n"),
        )],
        read_again: &["src/a.rs"],
    },
    Edit {
        name: "the type of an implementation in another module goes",
        files: &[("src/a.rs", Some("pub fn make() {}\n"))],
        read_again: &["src/a.rs"],
    },
    Edit {
        name: "a function above a textual macro moves it",
        files: &[(
            "src/lib.rs",
            Some(
                "pub fn above() {}\nmacro_rules! twice { ($x:expr) => { $x + $x }; }\n\
                 #[macro_use]\nmod macros;\npub mod a;\npub mod b;\npub mod user;\n",
            ),
        )],
        read_again: &["src/lib.rs"],
    },
    Edit {
        name: "a function joins the module whose macros the root uses",
        files: &[(
            "src/macros.rs",
            Some("fn helper() {}\nmacro_rules! thrice { ($x:expr) => { $x + $x + $x }; }\n"),
        )],
        read_again: &["src/lib.rs", "src/macros.rs"],
    },
    Edit {
        name: "a module line and its file are added",
        files: &[
            (
                "src/user.rs",
                Some(
                    "pub mod inner;\npub use crate::a::make;\n\
                     pub fn run() -> u8 { crate::b::make().go() }\n",
                ),
            ),
            ("src/user/inner.rs", Some("pub fn deep() {}\n")),
        ],
        read_again: &["src/user.rs", "src/user/inner.rs"],
    },
    Edit {
        name: "a module file goes",
        files: &[("src/user.rs", None)],
        read_again: &["src/lib.rs"],
    },
    Edit {
        name: "a file no module line names is added",
        files: &[("src/unnamed.rs", Some("pub fn nowhere() {}\n"))],
        read_again: &[],
    },
    Edit {
        name: "a module two test targets share gains a function",
        files: &[(
            "tests/common/mod.rs",
            Some("pub fn shared() {}\npub fn also() {}\n"),
        )],
        read_again: &["tests/common/mod.rs"],
    },
];

/// [`TREE`] with the files of `edit` in place, sorted by path.
fn edited(tree: &[IndexedFile], edit: &Edit) -> Vec<IndexedFile> {
    let mut files = tree
        .iter()
        .filter(|file| {
            !edit
                .files
                .iter()
                .any(|(path, _)| *path == file.path().as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    files.extend(
        edit.files
            .iter()
            .filter_map(|(path, text)| Some(source_file(path, (*text)?))),
    );
    files.sort_by(|left, right| left.path().cmp(right.path()));
    files
}

fn build(
    files: &[IndexedFile],
    manifests: &[Text],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    let paths = manifests
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("manifest path"))
        .collect::<Vec<_>>();
    let metadata = paths
        .iter()
        .zip(manifests)
        .map(|(path, (_, text))| PackageSource::new(path, text))
        .collect::<Vec<_>>();
    let files = files.iter().collect::<Vec<_>>();
    project_with_metadata(&files, &metadata, revision, previous)
}

fn tree(texts: &[Text]) -> Vec<IndexedFile> {
    let mut files = texts
        .iter()
        .map(|(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.path().cmp(right.path()));
    files
}

fn assert_equals_cold(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics, name: &str) {
    assert_eq!(warm.graph().records(), cold.graph().records(), "{name}");
    assert_eq!(warm.graph().edges(), cold.graph().edges(), "{name}");
    assert_eq!(static_outputs(warm), static_outputs(cold), "{name}");
    assert_same_uses(warm, cold);
}

#[test]
fn an_edit_reads_again_only_the_files_it_touches() {
    let before = tree(TREE);
    let first = build(&before, &[APP], 1, None);
    for edit in EDITS {
        let after = edited(&before, edit);
        let warm = build(&after, &[APP], 2, Some(&first));
        let cold = build(&after, &[APP], 2, None);
        assert_equals_cold(&warm, &cold, edit.name);
        assert_eq!(
            rust_preparation(&warm).read_again(rust_preparation(&first)),
            edit.read_again,
            "{}",
            edit.name
        );
    }
}

/// The number of unchanged files the Rust preparation recorded in `records` built the lookup
/// tables of.
fn built_tables(records: &[rift_tracing::LogRecord]) -> String {
    let built = records
        .iter()
        .filter(|record| record.message() == "Built the tables of unchanged Rust files")
        .collect::<Vec<_>>();
    let [built] = built.as_slice() else {
        panic!("one preparation, not {}", built.len());
    };
    let fields: serde_json::Value = serde_json::from_str(built.fields()).expect("fields");
    fields["files"].as_str().expect("a count").to_owned()
}

/// The headers of an unchanged file come from the publication before, so its tables are built
/// only where a header names a type to look up.
#[test]
fn an_edit_builds_the_tables_of_the_files_whose_headers_name_a_type() {
    const MEMBERS: &[Text] = &[
        (
            "src/lib.rs",
            "pub mod a;\npub mod bound;\npub mod edited;\npub mod reference;\npub mod wrapper;\n",
        ),
        (
            "src/a.rs",
            "pub trait Go { fn go(&self) -> u8; }\npub struct Item { pub size: u8 }\n\
             impl Item { pub fn size(&self) -> u8 { self.size } }\n",
        ),
        (
            "src/bound.rs",
            "use crate::a::Go;\npub fn run<T: Go>(item: T) -> u8 { item.go() }\n",
        ),
        (
            "src/edited.rs",
            "pub struct Other;\nimpl Other { pub fn one(&self) -> u8 { 1 } }\n",
        ),
        (
            "src/reference.rs",
            "use crate::a::{Go, Item};\nimpl Go for &Item { fn go(&self) -> u8 { 1 } }\n",
        ),
        (
            "src/wrapper.rs",
            "use crate::a::Item;\npub struct Held<T>(T);\n\
             impl<T> std::ops::Deref for Held<T> {\n    type Target = T;\n    \
             fn deref(&self) -> &T { &self.0 }\n}\n\
             pub fn size(held: Held<Item>) -> u8 { held.size() }\n",
        ),
    ];
    let before = tree(MEMBERS);
    let edit = Edit {
        name: "a function body changes",
        files: &[(
            "src/edited.rs",
            Some("pub struct Other;\nimpl Other { pub fn one(&self) -> u8 { 2 } }\n"),
        )],
        read_again: &[],
    };
    let after = edited(&before, &edit);
    let first = build(&before, &[APP], 1, None);
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    let warm = build(&after, &[APP], 2, Some(&first));
    drop(recorder);
    // Those of `reference.rs` and `wrapper.rs`; `a.rs` and `bound.rs` have members too.
    assert_eq!(built_tables(&drain.queued_records()), "2");
    let cold = build(&after, &[APP], 2, None);
    assert_equals_cold(&warm, &cold, edit.name);
    let used = |view: &WorkspaceSemantics| {
        let replay = view.static_replay().expect("a record");
        replay.rust_namespace_used.expect("the work")
    };
    assert_eq!(used(&warm), used(&cold));
}

#[test]
fn adding_unrelated_sources_walks_no_rust_modules() {
    let mut files = tree(TREE);
    let first = build(&files, &[APP], 1, None);
    let mut walks = 0;
    for name in ["tool.py", "tools/run.py"] {
        files.push(source_file(name, "def run(): pass\n"));
        let warm = build(&files, &[APP], 2, Some(&first));
        walks += usize::from(!warm.shares_rust_modules_with(&first));
        assert_equals_cold(&warm, &build(&files, &[APP], 2, None), name);
    }
    assert_eq!(walks, 0);

    let mut files = tree(&[("src/lib.rs", r#"#[path = "tool.py"] mod tool;"#)]);
    let first = build(&files, &[APP], 1, None);
    files.push(source_file("src/tool.py", "def run(): pass\n"));
    assert!(!build(&files, &[APP], 2, Some(&first)).shares_rust_modules_with(&first));
}

#[test]
fn an_edit_in_another_language_prepares_no_rust_file() {
    const OTHERS: [[Text; 3]; 2] = [
        [
            ("docs/page.md", "# One\n"),
            ("settings.json", "{\"on\": true}\n"),
            ("tool.py", "def one():\n    return 1\n"),
        ],
        [
            ("docs/page.md", "# Two\n"),
            ("settings.json", "{\"off\": true}\n"),
            ("tool.py", "def two():\n    return 2\n"),
        ],
    ];
    let rust = tree(TREE);
    let files = |others: [Text; 3]| {
        let mut files = rust.clone();
        files.extend(tree(&others));
        files
    };
    let before = files(OTHERS[0]);
    let first = build(&before, &[APP], 1, None);
    for (at, other) in OTHERS[1].into_iter().enumerate() {
        let mut others = OTHERS[0];
        others[at] = other;
        let warm = build(&files(others), &[APP], 2, Some(&first));
        assert!(
            rust_preparation(&warm).shares_preparation(rust_preparation(&first)),
            "{}",
            other.0
        );
    }
}

#[test]
fn a_feature_reads_again_the_files_of_its_own_package() {
    const FILES: &[Text] = &[
        (
            "a/src/lib.rs",
            "#[cfg(feature = \"extra\")]\npub mod gated;\npub fn one() {}\n",
        ),
        ("a/src/gated.rs", "pub fn two() {}\n"),
        ("b/src/lib.rs", "pub mod part;\n"),
        ("b/src/part.rs", "pub fn three() {}\n"),
    ];
    const B: Text = ("b/Cargo.toml", "[package]\nname = 'b'\nversion = '0.1.0'\n");
    let off = (
        "a/Cargo.toml",
        "[package]\nname = 'a'\nversion = '0.1.0'\n[features]\nextra = []\n",
    );
    let on = (
        "a/Cargo.toml",
        "[package]\nname = 'a'\nversion = '0.1.0'\n[features]\ndefault = ['extra']\nextra = []\n",
    );
    let files = tree(FILES);
    let first = build(&files, &[off, B], 1, None);
    let warm = build(&files, &[on, B], 2, Some(&first));
    let cold = build(&files, &[on, B], 2, None);
    assert_equals_cold(&warm, &cold, "a feature");
    assert_eq!(
        rust_preparation(&warm).read_again(rust_preparation(&first)),
        ["a/src/gated.rs", "a/src/lib.rs"]
    );
}

#[test]
fn a_declaration_edit_after_a_body_edit_reads_again_both_files() {
    let before = tree(TREE);
    let first = build(&before, &[APP], 1, None);
    let body = edited(
        &before,
        &Edit {
            name: "a body",
            files: &[(
                "src/a.rs",
                Some("pub struct Item;\npub fn make() -> Item { let _x = 1; Item }\n"),
            )],
            read_again: &[],
        },
    );
    let second = build(&body, &[APP], 2, Some(&first));
    assert!(rust_preparation(&second).shares_anchors(rust_preparation(&first)));
    let added = edited(
        &body,
        &Edit {
            name: "a function",
            files: &[("src/macros.rs", Some("pub fn helper() {}\n"))],
            read_again: &[],
        },
    );
    let third = build(&added, &[APP], 3, Some(&second));
    let cold = build(&added, &[APP], 3, None);
    assert_equals_cold(&third, &cold, "a declaration after a body");
    let again = rust_preparation(&third).read_again(rust_preparation(&second));
    assert!(again.contains(&"src/a.rs") && again.contains(&"src/macros.rs"));
    assert!(!again.contains(&"tests/one.rs"));
}

/// The texts one file of a tree can have, `None` where the file is absent.
const CHAIN: &[(&str, &[Option<&str>])] = &[
    (
        "src/lib.rs",
        &[
            Some(
                "macro_rules! make { ($n:ident) => { pub fn $n() {} }; }\npub mod a;\npub mod b;\nmod data;\n",
            ),
            Some("#[macro_use]\nmod macros;\npub mod a;\npub mod b;\npub use b::*;\n"),
            Some("pub fn top() {}\n#[macro_use]\nmod macros;\npub mod b;\npub mod a;\n"),
            Some("pub mod a;\n#[path = \"data.json\"]\nmod data;\npub use a::Item as Thing;\n"),
            Some("pub mod a;\n#[cfg(feature = \"extra\")]\npub mod b;\n"),
        ],
    ),
    (
        "src/macros.rs",
        &[
            Some("macro_rules! make { ($n:ident) => { pub fn $n() {} }; }\n"),
            Some("fn first() {}\nmacro_rules! make { ($n:ident) => { pub fn $n() {} }; }\n"),
            Some("macro_rules! other { () => {}; }\n"),
            None,
        ],
    ),
    (
        "src/a.rs",
        &[
            Some("pub struct Item;\nmake!(built);\n"),
            Some("pub enum Item {}\npub fn plain() {}\n"),
            Some("pub use crate::b::Other as Item;\nthread_local! { static HELD: u8 = 1; }\n"),
            Some("pub mod nested;\npub struct Item;\n"),
        ],
    ),
    (
        "src/a/nested.rs",
        &[
            Some("impl super::Item { pub fn go(&self) {} }\n"),
            None,
            Some("use crate::a::Item;\nimpl Item { pub fn stay(&self) {} }\npub struct Deep;\n"),
        ],
    ),
    (
        "src/b.rs",
        &[
            Some("pub struct Other;\nuse crate::a::Item;\nimpl Item { pub fn from_b() {} }\n"),
            Some("pub use crate::a::*;\npub struct Other;\n"),
            Some("pub use crate::a::Item;\n"),
            Some("fn private() {}\nuse private as Item;\n"),
            None,
        ],
    ),
    (
        "src/data.json",
        &[Some("{\"on\": true}\n"), Some("{\"off\": true}\n"), None],
    ),
    (
        "tests/common/mod.rs",
        &[
            Some("pub fn shared() {}\n"),
            Some("pub mod part;\npub fn shared() {}\n"),
            None,
        ],
    ),
    ("tests/common/part.rs", &[Some("pub fn part() {}\n"), None]),
    ("tests/one.rs", &[Some("mod common;\n"), None]),
    (
        "tests/two.rs",
        &[Some("mod common;\n"), Some("fn two() {}\n")],
    ),
];

const CHAIN_MANIFESTS: &[&str] = &[
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\ndefault = ['extra']\nextra = []\n",
    "[package]\nname = 'app'\nversion = '0.1.0'\n[features]\nextra = []\n",
    "[package]\nname = 'renamed'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
];

/// Unlike the module chain of the parent, every text is parsed once and stays held, so an
/// unchanged file keeps its rows from one publication to the next.
#[test]
fn a_chain_of_edits_keeps_the_rows_a_whole_preparation_reads() {
    const REVISIONS_MAX: u64 = 129;
    let texts = CHAIN
        .iter()
        .map(|(path, texts)| {
            texts
                .iter()
                .map(|text| text.map(|text| source_file(path, text)))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let publish = |chosen: &[usize], revision, previous: Option<&WorkspaceSemantics>| {
        let files = texts
            .iter()
            .zip(chosen)
            .filter_map(|(texts, &at)| texts[at].clone())
            .collect::<Vec<_>>();
        let manifest = CHAIN_MANIFESTS[chosen[CHAIN.len()]];
        build(&files, &[("Cargo.toml", manifest)], revision, previous)
    };
    // The text of the manifest stands behind those of the files.
    let paths = CHAIN.iter().map(|(path, _)| *path);
    let paths = paths.chain(["Cargo.toml"]).collect::<Vec<_>>();
    let counts = CHAIN.iter().map(|(_, texts)| texts.len());
    let mut chosen = vec![0_usize; paths.len()];
    let mut edits = Edits::new(counts.chain([CHAIN_MANIFESTS.len()]).collect());
    let mut previous = publish(&chosen, 1, None);
    let (mut kept, mut read) = (0_usize, 0_usize);
    for revision in 2..=REVISIONS_MAX {
        // A second edit could have a file read again whose rows the first one kept wrongly.
        let made = edits.make(1, &mut chosen);
        let name = format!("revision {revision}: {}", Edits::named(&made, &paths));
        let warm = publish(&chosen, revision, Some(&previous));
        let cold = publish(&chosen, revision, None);
        assert_equals_cold(&warm, &cold, &name);
        let again = rust_preparation(&warm).read_again(rust_preparation(&previous));
        read += again.len();
        kept += usize::from(!again.contains(&"src/a.rs"));
        previous = warm;
        if edits.are_all_made() {
            break;
        }
    }
    assert!(edits.are_all_made(), "an edit was not made");
    assert!(read > 0 && kept > 0, "read {read}, kept {kept}");
}

/// The imports of a file are put in order by the first lookup of one, so an edit that reads
/// no Rust file orders none.
///
/// The tree has no file of several crates. Beside one, a test build compares the tables it
/// takes over with new ones, and building those reads the imports of every file.
#[test]
fn an_edit_in_another_language_orders_no_rust_imports() {
    let library = TREE.iter().filter(|(path, _)| path.starts_with("src/"));
    let rust = tree(&library.copied().collect::<Vec<_>>());
    let publish = |tool: &'static str, revision, previous: Option<&WorkspaceSemantics>| {
        let mut files = rust.clone();
        files.extend(tree(&[("tool.py", tool)]));
        build(&files, &[APP], revision, previous)
    };
    let ordered = |view: &WorkspaceSemantics| {
        let replay = view.static_resolution.replay.as_deref().expect("a record");
        replay.built_rust_imports
    };
    let first = publish("def one():\n    return 1\n", 1, None);
    assert!(ordered(&first) >= 2, "`b.rs` and `user.rs` import");
    let warm = publish("def one():\n    return 2\n", 2, Some(&first));
    assert_eq!(ordered(&warm), 0);
}

/// A file in which a macro makes a function is as it was when another file changes, so an
/// edit in another language builds no Rust table.
#[test]
fn a_function_a_macro_makes_leaves_the_rust_tables_of_the_last_publication() {
    const RUST: [Text; 2] = [
        (
            "src/lib.rs",
            "pub mod made;\npub fn run() { made::first(); }\n",
        ),
        (
            "src/made.rs",
            "macro_rules! make { ($name:ident) => { pub fn $name() {} }; }\nmake!(first);\n",
        ),
    ];
    let rust = tree(&RUST);
    let with = |tool: &'static str| {
        let mut files = rust.clone();
        files.extend(tree(&[("tool.py", tool)]));
        files
    };
    let first = build(&with("def one():\n    return 1\n"), &[APP], 1, None);
    let edited = with("def one():\n    return 2\n");
    let warm = build(&edited, &[APP], 2, Some(&first));
    let cold = build(&edited, &[APP], 2, None);
    assert_equals_cold(&warm, &cold, "an edit of tool.py");
    let made = ProjectPath::new("src/made.rs").expect("a path");
    let generated = |view: &WorkspaceSemantics| {
        let held = &view.captured_sources.files[&made].generated;
        Arc::clone(held.as_ref().expect("a macro made a function"))
    };
    assert!(Arc::ptr_eq(&generated(&first), &generated(&warm)));
    let replay = warm.static_resolution.replay.as_deref().expect("a record");
    assert!(!replay.built_rust_namespaces);

    let mut renamed = edited;
    let file = renamed.iter_mut().find(|file| *file.path() == made);
    *file.expect("the file of the macro") = source_file(
        "src/made.rs",
        "macro_rules! make { ($name:ident) => { pub fn $name() {} }; }\nmake!(second);\n",
    );
    let after = build(&renamed, &[APP], 3, Some(&warm));
    let cold = build(&renamed, &[APP], 3, None);
    assert_equals_cold(&after, &cold, "another name of the function a macro makes");
    assert!(!Arc::ptr_eq(&generated(&warm), &generated(&after)));
}

#[test]
fn rust_child_arguments_follow_edits_to_inherited_macros() {
    let child = (
        "src/child.rs",
        "pub fn leaf() {} pub fn run() { let _ = dbg!(leaf()); }",
    );
    let files = tree(&[("src/lib.rs", "mod child;"), child]);
    let first = build(&files, &[APP], 1, None);
    let calls = |view: &WorkspaceSemantics| {
        view.static_occurrences()
            .filter(|row| row.role == rift_core::ReferenceRole::Call)
            .filter(|row| matches!(&row.target, rift_provider::NormalizedTarget::Symbol(id) if id.as_str().ends_with("#leaf")))
            .count()
    };
    assert_eq!(calls(&first), 1);
    let next = edited(
        &files,
        &Edit {
            name: "the parent replaces dbg",
            files: &[(
                "src/lib.rs",
                Some("macro_rules! dbg { ($e:expr) => { () }; } mod child;"),
            )],
            read_again: &[],
        },
    );
    let warm = build(&next, &[APP], 2, Some(&first));
    let cold = build(&next, &[APP], 2, None);
    assert_equals_cold(&warm, &cold, "the parent replaces dbg");
    assert_eq!(calls(&warm), 0);
}

// The two conditional bodies can both call unconditional helpers.
// Only the function selected by the compiling crate is visible from probe.
fn configured_calls(view: &WorkspaceSemantics) -> Vec<&str> {
    let mut calls = view
        .static_occurrences()
        .filter(|row| row.role == rift_core::ReferenceRole::Call)
        .map(|row| match &row.target {
            rift_provider::NormalizedTarget::Symbol(target) => target.as_str(),
            rift_provider::NormalizedTarget::Contribution(_) => "unresolved",
        })
        .collect::<Vec<_>>();
    calls.sort_unstable();
    calls
}

#[test]
fn an_edit_retries_a_conditional_rust_call_refused_for_memory() {
    use super::{OverlaidProject, Stated};

    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let features = format!("{}default = ['std']\nstd = []\n", APP.1);
    let metadata = [PackageSource::new(&manifest, &features)];
    let before = source_file("web/page.ts", "export function one() {}");
    let after = source_file("web/page.ts", "export function two() {}");
    let changed = std::collections::BTreeSet::from([after.path().clone()]);
    for source in [
        "#[cfg(loom)] fn leaf() {} #[cfg(loom)] pub fn run() { leaf(); }",
        r#"fn leaf() {} #[cfg(feature="extra")] pub fn run() { leaf(); }"#,
    ] {
        let lib = source_file(
            "src/lib.rs",
            &format!("{source} fn other() {{}} pub fn keep() {{ other(); }}"),
        );
        let base = crate::ResolutionBudget::new(1, || false)
            .charging_call("leaf")
            .checked(|| project_with_metadata(&[&lib, &before], &metadata, 1, None))
            .expect("publish the other call");
        assert!(base.has_limited_lookups(), "{source}");
        let calls = configured_calls(&base);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].ends_with("#other"));
        let replay = base.static_replay().expect("a record");
        assert!(!replay.holds_primary_of(replay, lib.path()));
        let files = [&lib, &after];
        let overlay = crate::ResolutionBudget::new(1 << 20, || false)
            .charging_call("leaf")
            .checked(|| OverlaidProject::build(&files, &metadata, 2, (&base, None), &changed))
            .expect("retry with room");
        assert!(!overlay.semantics.has_limited_lookups());
        let cold = project_with_metadata(&files, &metadata, 2, None);
        let calls = configured_calls(&cold);
        assert_eq!(
            calls.iter().filter(|name| name.ends_with("#leaf")).count(),
            1
        );
        overlay.assert_states_the_tree(&base, &Stated::by(&cold), source);
    }
}

#[test]
fn a_commit_keeps_its_own_rust_answers_when_only_python_changes() {
    use super::{OverlaidProject, Stated};

    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let enabled = format!("{}default = ['extra']\n", APP.1);
    let narrow = [PackageSource::new(&manifest, APP.1)];
    let wide = [PackageSource::new(&manifest, &enabled)];
    let lib = source_file(
        "src/lib.rs",
        r#"#[cfg(feature = "extra")] fn extra() {}
           pub fn run() { extra(); }"#,
    );
    let page = source_file("web/page.py", "def page():\n    pass\n");
    for (checkout, committed) in [(&narrow, &wide), (&wide, &narrow)] {
        let base = project_with_metadata(&[&lib], checkout, 1, None);
        let mut changed = std::collections::BTreeSet::from([lib.path().clone()]);
        // The commit has the complete answer, even with no room to record the pass.
        let built =
            OverlaidProject::whole(&[&lib], committed, 2, (&base, None), (&changed, Some(0)));
        let first = OverlaidProject::answering(built, &[&lib], &base, &changed);
        let files = [&lib, &page];
        changed.insert(page.path().clone());
        let next = OverlaidProject::build(&files, committed, 3, (&base, Some(&first)), &changed);
        let cold = project_with_metadata(&files, committed, 3, None);
        assert_ne!(configured_calls(&base), configured_calls(&cold));
        next.assert_states_the_tree(&base, &Stated::by(&cold), "added Python file");
        let unit = rift_core::SourceUnitId::for_project(lib.path()).expect("library");
        let coverage = |view: &WorkspaceSemantics| {
            let calls = &view.static_resolution.edge_calls[&unit];
            (
                calls.unavailable,
                calls.unresolved.clone(),
                calls.omitted.clone(),
            )
        };
        assert_eq!(coverage(&next.semantics), coverage(&cold));
        assert_eq!(next.resolved(), (0, 0), "the commit already resolved Rust");

        let back = OverlaidProject::build(&files, checkout, 4, (&base, Some(&next)), &changed);
        let cold = project_with_metadata(&files, checkout, 4, None);
        back.assert_states_the_tree(&base, &Stated::by(&cold), "feature changed");
    }
}

#[test]
fn a_possible_reader_of_a_new_module_keeps_the_proven_rust_answers() {
    use super::{Followed, OverlaidProject, Stated, project_following};

    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let lib = source_file(
        "src/lib.rs",
        "fn keep() {} pub fn run() { keep(); missing(); }",
    );
    let base = project_following(
        &[&lib],
        &metadata,
        1,
        Followed {
            previous: None,
            prepared: None,
            overlaid: None,
            room: Some(0),
        },
    );
    // The unresolved call mentions the new module. The checkout asks for
    // this file too, even though no Rust input changed.
    let page = source_file("missing.ts", "export function missing() {}");
    let files = [&lib, &page];
    let named = std::collections::BTreeSet::from([lib.path().clone(), page.path().clone()]);
    let overlay = OverlaidProject::build(&files, &metadata, 2, (&base, None), &named);
    let cold = project_with_metadata(&files, &metadata, 2, None);
    overlay.assert_states_the_tree(&base, &Stated::by(&cold), "new module");
    assert_eq!(overlay.resolved(), (0, 0));
}

#[test]
fn an_edit_outside_rust_leaves_rust_references_with_the_base() {
    use super::{Followed, OverlaidProject, Stated, project_following};
    use crate::static_resolution::PRIMARY_VISITED;

    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let enabled = format!("{}default = ['extra']\n", APP.1);
    let wide = [PackageSource::new(&manifest, &enabled)];
    let lib = source_file(
        "src/lib.rs",
        r#"#[cfg(loom)] fn leaf() {}
           #[cfg(loom)] fn gated() { leaf(); }
           #[cfg(feature = "extra")] fn extra() {}
           pub fn run() { leaf(); extra(); }"#,
    );
    let common = source_file(
        "tests/common/mod.rs",
        "pub fn go() { inner(); } fn inner() {}",
    );
    let caller = "mod common; fn run() { common::go(); }";
    let first = source_file("tests/first.rs", caller);
    let second = source_file("tests/second.rs", caller);
    let pages = ["one", "two", "three"]
        .map(|name| source_file("web/page.ts", &format!("export function {name}() {{}}")));
    let files = |at: usize| [&lib, &common, &first, &second, &pages[at]];
    let changed = std::collections::BTreeSet::from([pages[0].path().clone()]);
    // The base still answers for both crates when the replay cannot keep their pass.
    let base = project_following(
        &files(0),
        &metadata,
        1,
        Followed {
            previous: None,
            prepared: None,
            overlaid: None,
            room: Some(0),
        },
    );
    let calls = configured_calls(&base);
    assert_eq!(
        calls.iter().filter(|name| name.ends_with("#leaf")).count(),
        1
    );
    assert!(base.static_resolution.rust_shared_start.is_some());
    let replay = base.static_replay().expect("a record");
    assert!(!replay.takes_shared_uses_from(replay));
    let mut previous = None;
    for (revision, at, manifests, reread) in [
        (2, 1, &metadata, false),
        (3, 2, &metadata, false),
        (4, 2, &wide, true),
        (5, 1, &metadata, false),
    ] {
        let files = files(at);
        PRIMARY_VISITED.set(0);
        let overlay = OverlaidProject::build(
            &files,
            manifests,
            revision,
            (&base, previous.as_ref()),
            &changed,
        );
        let visits = PRIMARY_VISITED.get();
        if reread {
            assert!(visits > 1, "the feature changes the call to extra");
        } else {
            assert_eq!(visits, 1, "only the page needs a pass at {revision}");
        }
        let cold = project_with_metadata(&files, manifests, revision, None);
        overlay.assert_states_the_tree(&base, &Stated::by(&cold), &format!("revision {revision}"));
        previous = Some(overlay);
    }
}

#[test]
fn shared_calls_reread_only_the_features_of_the_compiling_crate() {
    const LEFT: Text = (
        "left/Cargo.toml",
        "[package]\nname='left'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n[features]\nwide=[]\ndefault=['wide']\n",
    );
    const RIGHT: Text = (
        "left/right/Cargo.toml",
        "[package]\nname='right'\nversion='0.1.0'\n[features]\nwide=[]\n",
    );
    const WIDE: Text = (
        "left/right/Cargo.toml",
        "[package]\nname='right'\nversion='0.1.0'\n[features]\nwide=[]\ndefault=['wide']\n",
    );
    const ROOT: Text = ("Cargo.toml", "[workspace]\nmembers=['left','left/right']\n");
    let files = tree(&[
        (
            "left/lib.rs",
            r#"#[path="right/src/shared.rs"] pub mod shared;"#,
        ),
        ("left/right/src/lib.rs", "pub mod shared;"),
        (
            "left/right/src/shared.rs",
            r#"pub fn wide(){} pub fn narrow(){}
          #[cfg(feature="wide")] pub fn helper(){}
          #[cfg(feature="wide")] pub fn enabled(){wide(); self::helper();}
          #[cfg(not(feature="wide"))] pub fn disabled(){narrow();}
            pub fn probe(){enabled(); disabled();}"#,
        ),
    ]);
    let check = |view: &WorkspaceSemantics, right: &str| {
        assert_eq!(
            configured_calls(view),
            [
                "rift://symbol/rust/left/shared#enabled",
                "rift://symbol/rust/left/shared#helper",
                "rift://symbol/rust/left/shared#narrow",
                "rift://symbol/rust/left/shared#wide",
                right,
                "rift://symbol/rust/right/shared#helper",
                "rift://symbol/rust/right/shared#narrow",
                "rift://symbol/rust/right/shared#wide",
            ]
        );
    };
    let before = build(&files, &[ROOT, LEFT, RIGHT], 1, None);
    check(&before, "rift://symbol/rust/right/shared#disabled");
    let warm = build(&files, &[ROOT, LEFT, WIDE], 2, Some(&before));
    let cold = build(&files, &[ROOT, LEFT, WIDE], 2, None);
    assert_equals_cold(&warm, &cold, "projected package features changed");
    check(&warm, "rift://symbol/rust/right/shared#enabled");

    // Even when the right crate no longer enables the feature, the call
    // inside its conditional body still names the helper under the same guard.
    let restored = build(&files, &[ROOT, LEFT, RIGHT], 3, Some(&warm));
    let cold = build(&files, &[ROOT, LEFT, RIGHT], 3, None);
    assert_equals_cold(&restored, &cold, "only the right crate turns wide off");
    check(&restored, "rift://symbol/rust/right/shared#disabled");
}

#[test]
fn shared_calls_follow_the_dependencies_of_the_compiling_crate() {
    const ROOT: Text = ("Cargo.toml", "[workspace]\nmembers=['left','left/right']\n");
    const LEFT: Text = (
        "left/Cargo.toml",
        "[package]\nname='left'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n[dependencies]\ndep={package='alpha',version='1'}\n",
    );
    const RIGHT: Text = (
        "left/right/Cargo.toml",
        "[package]\nname='right'\nversion='0.1.0'\n[dependencies]\ndep={package='beta',version='1'}\n",
    );
    const EDITED: Text = (
        LEFT.0,
        "[package]\nname='left'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n[dependencies]\ndep={package='gamma',version='1'}\n",
    );
    let files = tree(&[
        (
            "left/lib.rs",
            r#"#[path="right/src/shared.rs"] pub mod shared;"#,
        ),
        ("left/right/src/lib.rs", "pub mod shared;"),
        ("left/right/src/shared.rs", "pub fn run() { dep::go(); }"),
    ]);
    let check = |view: &WorkspaceSemantics, left: &str| {
        let mut calls = view
            .static_uses()
            .filter(|row| row.callee.is_some())
            .map(|row| {
                let owner = row.owner.or(row.owner_module).expect("compiling crate");
                let rift_provider::NormalizedTarget::Symbol(target) = row.target else {
                    panic!("expected a dependency symbol");
                };
                (owner.path().module().join("/"), target.into_string())
            })
            .collect::<Vec<_>>();
        calls.sort();
        assert_eq!(
            calls,
            [
                (
                    "left/shared".to_owned(),
                    format!("rift://symbol/rust/{left}#go")
                ),
                (
                    "right/shared".to_owned(),
                    "rift://symbol/rust/beta#go".to_owned()
                ),
            ]
        );
    };
    let before = build(&files, &[ROOT, LEFT, RIGHT], 1, None);
    check(&before, "alpha");
    let warm = build(&files, &[ROOT, EDITED, RIGHT], 2, Some(&before));
    let cold = build(&files, &[ROOT, EDITED, RIGHT], 2, None);
    assert_equals_cold(&warm, &cold, "only the outer dependency changed");
    check(&warm, "gamma");
}

#[test]
fn a_discovered_target_keeps_its_features_when_another_file_becomes_shared() {
    const MANIFESTS: &[Text] = &[
        ("Cargo.toml", "[workspace]\nmembers=['a','a/b']\n"),
        (
            "a/Cargo.toml",
            "[package]\nname='a'\nversion='0.1.0'\n[features]\nwide=[]\ndefault=['wide']\n",
        ),
        (
            "a/b/Cargo.toml",
            "[package]\nname='b'\nversion='0.1.0'\n[features]\nwide=[]\n",
        ),
    ];
    let files = |root| {
        tree(&[
            ("a/src/lib.rs", root),
            (
                "a/tests/check.rs",
                r#"#[path="../b/src/configured.rs"] mod configured;"#,
            ),
            ("a/b/src/lib.rs", "pub mod common;"),
            ("a/b/src/common.rs", "pub struct Common;"),
            (
                "a/b/src/configured.rs",
                r#"fn wide() {} fn narrow() {}
            #[cfg(feature="wide")] fn enabled(){wide();}
            #[cfg(not(feature="wide"))] fn disabled(){narrow();}
            pub fn probe(){enabled(); disabled();}"#,
            ),
        ])
    };
    let check = |view: &WorkspaceSemantics| {
        assert_eq!(
            configured_calls(view),
            [
                "rift://symbol/rust/check/configured#enabled",
                "rift://symbol/rust/check/configured#narrow",
                "rift://symbol/rust/check/configured#wide",
            ]
        );
    };
    let before_files = files("pub fn helper() {}");
    let before = build(&before_files, MANIFESTS, 1, None);
    check(&before);
    let after_files = files(r#"#[path="../b/src/common.rs"] pub mod other;"#);
    let warm = build(&after_files, MANIFESTS, 2, Some(&before));
    let cold = build(&after_files, MANIFESTS, 2, None);
    assert_equals_cold(&warm, &cold, "first shared placement");
    check(&warm);
    let after = build(&before_files, MANIFESTS, 3, Some(&warm));
    assert_equals_cold(
        &after,
        &build(&before_files, MANIFESTS, 3, None),
        "last shared placement",
    );
    check(&after);
}

#[test]
fn rust_conditional_body_edit_leaves_unrelated_modules_in_the_base() {
    use super::{OverlaidProject, Stated};
    use crate::static_resolution::PRIMARY_VISITED;
    use std::fmt::Write as _;

    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let visits = |count| {
        let mut root =
            String::from("#[cfg(x)] fn f() {} #[cfg(not(x))] fn f() {} mod caller; mod edit;\n");
        let mut files = (0..count)
            .map(|i| {
                writeln!(root, "mod other{i};").expect("module");
                source_file(
                    &format!("src/other{i}.rs"),
                    "fn local() {} fn run() { local(); }",
                )
            })
            .collect::<Vec<_>>();
        files.push(source_file("src/lib.rs", &root));
        files.push(source_file("src/caller.rs", "fn run() { crate::f(); }"));
        let before = source_file("src/edit.rs", "fn body() -> u8 { 1 }");
        let after = source_file("src/edit.rs", "fn body() -> u8 { 2 }");
        let changed = std::collections::BTreeSet::from([after.path().clone()]);
        let mut sources = files.iter().collect::<Vec<_>>();
        sources.push(&before);
        sources.sort_by_key(|&file| file.path());
        let base = project_with_metadata(&sources, &metadata, 1, None);
        let at = sources
            .iter()
            .position(|file| file.path() == after.path())
            .expect("edited source");
        sources[at] = &after;
        PRIMARY_VISITED.set(0);
        let overlay = OverlaidProject::build(&sources, &metadata, 2, (&base, None), &changed);
        let work = PRIMARY_VISITED.get();
        let cold = project_with_metadata(&sources, &metadata, 2, None);
        overlay.assert_states_the_tree(&base, &Stated::by(&cold), "unrelated edit");
        work
    };
    let (few, many) = (visits(0), visits(12));
    eprintln!("body edit beside 0 and 12 unrelated modules took {few} and {many} visits");
    assert_eq!(many, few);
}

#[test]
fn changing_only_a_cfg_selects_the_same_alias_ordinal_as_a_fresh_build() {
    let first = "mod source; pub use source::item; pub use crate::item as again;";
    let files = tree(&[
        ("src/lib.rs", first),
        (
            "src/source.rs",
            "#[cfg(any())] pub type item = u8; #[cfg(all())] pub fn item() {}",
        ),
    ]);
    let before = build(&files, &[APP], 1, None);
    let after = edited(
        &files,
        &Edit {
            name: "swap active namespaces",
            files: &[(
                "src/source.rs",
                Some("#[cfg(all())] pub type item = u8; #[cfg(any())] pub fn item() {}"),
            )],
            read_again: &["src/source.rs"],
        },
    );
    let warm = build(&after, &[APP], 2, Some(&before));
    let cold = build(&after, &[APP], 2, None);
    assert_equals_cold(&warm, &cold, "cfg selected declaration");
    for (state, ordinal) in [(&before, 1), (&warm, 0)] {
        let exports = &rust_preparation(state).prepared().exports;
        assert_eq!(exports.len(), 2);
        assert!(
            exports
                .iter()
                .all(|export| export.target_ordinal == ordinal)
        );
    }
}

fn through_glob(items: Text, root: &'static str, reader: &'static str) -> WorkspaceSemantics {
    let files = tree(&[("base/src/lib.rs", root), items, ("app/src/lib.rs", reader)]);
    let manifests = [
        ("Cargo.toml", "[workspace]\nmembers=['base','app']\n"),
        (
            "base/Cargo.toml",
            "[package]\nname='base'\nversion='0.1.0'\nedition='2021'\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n\
             [dependencies]\nbase={path='../base'}\n",
        ),
    ];
    build(&files, &manifests, 1, None)
}

fn assert_use(view: &WorkspaceSemantics, owner: &str, kind: EdgeKind, target: &str) {
    assert!(
        view.static_uses().any(|row| {
            row.kind == kind
                && view
                    .use_owner(&row)
                    .is_some_and(|id| id.as_str().ends_with(owner))
                && matches!(&row.target, rift_provider::NormalizedTarget::Symbol(id)
                    if id.as_str().ends_with(target))
        }),
        "{owner} {kind:?} {target}"
    );
}

#[test]
fn rust_glob_keeps_a_type_declared_after_its_implementation() {
    let view = through_glob(
        (
            "base/src/util.rs",
            "pub struct Early<T>(T);
         impl<T> Late<T> { pub fn get(&self) -> &T { &self.0 } }
         pub struct Late<T>(T);",
        ),
        "pub mod util; pub use util::*;",
        "pub type First = base::Early<u32>; pub type Last = base::Late<u32>;",
    );
    assert_use(&view, "/app#First", EdgeKind::HasType, "/base/util#Early");
    assert_use(&view, "/app#Last", EdgeKind::HasType, "/base/util#Late");
}

#[test]
fn rust_glob_leaves_the_local_module_as_the_call_qualifier() {
    let view = through_glob(
        (
            "base/src/util.rs",
            "pub mod time { pub fn now() { #[cfg(unix)] {} #[cfg(not(unix))] {} } }",
        ),
        "pub mod util; pub use util::*;
         pub mod time { pub struct Timer; impl Timer { pub fn start() {} } }",
        "pub fn run() { base::time::Timer::start(); }",
    );
    assert_use(&view, "/app#run", EdgeKind::Calls, "/base/time#Timer/start");
    assert_use(&view, "/app#run", EdgeKind::Reads, "/base/time#Timer");
    assert_use(&view, "/app#run", EdgeKind::Reads, "/base/time");
}

#[test]
fn rust_module_name_keeps_a_function_from_its_glob_callable() {
    let view = through_glob(
        ("base/src/sleep.rs", "pub fn sleep() {}"),
        "pub mod sleep; pub use sleep::*;",
        "pub fn run() { base::sleep(); }",
    );
    assert_use(&view, "/app#run", EdgeKind::Calls, "/base/sleep#sleep");
}
