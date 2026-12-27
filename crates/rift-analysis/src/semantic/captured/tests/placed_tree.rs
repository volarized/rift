//! The build of an overlay's whole tree takes the placements that the build of the
//! overlay's own files made of the same tree. Every result here is compared with a build
//! from nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::{FileKey, ProjectPath};
use rift_protocol::identity::SymbolNamespace;

use super::ecmascript_kept::keeps_ecmascript;
use super::{
    Followed, OverlaidProject, project_following, project_with_metadata, sorted_uses, source_file,
};
use crate::{
    ExactPackageLimits, IndexedFile, ModulePlacementInput, ModuleTree, OverlaidResolution,
    PackageSource, WorkspaceSemantics,
};

type Text = (&'static str, &'static str);

const MANIFEST: Text = (
    "Cargo.toml",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
);

const TREE: &[Text] = &[
    (
        "lib/names.ts",
        "export const first = 1;\nexport class Kept { run() {} }\n",
    ),
    (
        "lib/index.ts",
        "export { first as renamed } from './names';\nexport * from './names';\n",
    ),
    (
        "lib/user.ts",
        "import { Kept, renamed } from './index';\nexport const used = renamed;\nnew Kept().run();\n",
    ),
    ("lib/plain.js", "export function plain() { return 1; }\n"),
    (
        "py/base.py",
        "class Base:\n    def go(self):\n        pass\n",
    ),
    (
        "py/child.py",
        "from base import Base\n\nclass Child(Base):\n    pass\n",
    ),
    (
        "src/lib.rs",
        "macro_rules! make { ($name:ident) => { pub fn $name() {} }; }\nmake!(built);\n\
         pub mod a;\npub mod b;\n",
    ),
    ("src/a.rs", "pub struct Item;\n"),
    (
        "src/b.rs",
        "use crate::a::Item;\nimpl Item { pub fn go(&self) {} }\npub use crate::a::Item as Other;\n",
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

/// One edit of [`TREE`]: the files with another text, `None` where the file goes.
type Edit = (
    &'static str,
    &'static [(&'static str, Option<&'static str>)],
);

const EDITS: &[Edit] = &[
    (
        "a body",
        &[(
            "lib/plain.js",
            Some("export function plain() { return 10; }\n"),
        )],
    ),
    (
        "a new name others publish",
        &[(
            "lib/names.ts",
            Some(
                "export const first = 1;\nexport class Kept { run() {} }\nexport const second = 2;\n",
            ),
        )],
    ),
    (
        "a declaration that moves in its file",
        &[(
            "lib/names.ts",
            Some("// A line above.\nexport const first = 1;\nexport class Kept { run() {} }\n"),
        )],
    ),
    (
        "another Rust type",
        &[("src/a.rs", Some("pub struct Item;\npub struct Another;\n"))],
    ),
    (
        "a macro that makes another name",
        &[(
            "src/lib.rs",
            Some(
                "macro_rules! make { ($name:ident) => { pub fn $name() {} }; }\nmake!(other);\n\
                 pub mod a;\npub mod b;\n",
            ),
        )],
    ),
    (
        "a module line that goes",
        &[(
            "src/lib.rs",
            Some(
                "macro_rules! make { ($name:ident) => { pub fn $name() {} }; }\nmake!(built);\n\
                 pub mod a;\n",
            ),
        )],
    ),
    (
        "a source of two crates",
        &[(
            "tests/common/mod.rs",
            Some("pub fn shared() {}\npub fn more() {}\n"),
        )],
    ),
    (
        "a renamed Python class",
        &[(
            "py/base.py",
            Some("class Root:\n    def go(self):\n        pass\n"),
        )],
    ),
    (
        "a new file",
        &[(
            "lib/added.ts",
            Some("export { plain } from './plain.js';\n"),
        )],
    ),
    ("a removed file", &[("lib/user.ts", None)]),
];

type Files = BTreeMap<&'static str, IndexedFile>;

fn tree() -> Files {
    TREE.iter()
        .map(|&(path, text)| (path, source_file(path, text)))
        .collect()
}

/// The files of [`TREE`] with those of `edit` in their place. The other files keep their
/// facts, as in an index.
fn edited(tree: Files, edit: &[(&'static str, Option<&'static str>)]) -> Files {
    let mut files = tree;
    for &(path, text) in edit {
        files.remove(path);
        if let Some(text) = text {
            files.insert(path, source_file(path, text));
        }
    }
    files
}

fn documents(files: &Files) -> Vec<&IndexedFile> {
    files.values().collect()
}

/// Builds the files of `held` as an overlay's own, placed in the tree `files` over `base`.
fn own_build(
    files: &Files,
    held: &BTreeSet<ProjectPath>,
    metadata: &[PackageSource<'_>],
    base: &WorkspaceSemantics,
) -> WorkspaceSemantics {
    own_build_after(files, held, metadata, (base, None))
}

/// The same after `previous`, the last build of the overlay's own files.
fn own_build_after(
    files: &Files,
    held: &BTreeSet<ProjectPath>,
    metadata: &[PackageSource<'_>],
    (base, previous): (&WorkspaceSemantics, Option<&WorkspaceSemantics>),
) -> WorkspaceSemantics {
    let tree = documents(files);
    let own = tree
        .iter()
        .copied()
        .filter(|file| held.contains(file.path()))
        .collect::<Vec<_>>();
    let first = own.first().copied().unwrap_or(tree[0]);
    let sources = tree
        .iter()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        first.syntax().language(),
        &sources,
        metadata,
        &[],
        ExactPackageLimits::new(64, 262_144),
    )
    .expect("captured context")
    .with_tree(Some(ModuleTree {
        documents: &tree,
        base,
    }));
    WorkspaceSemantics::prepare_captured_project_facts_after(input, &own, 2, previous)
        .expect("captured admission")
        .build(previous.map(WorkspaceSemantics::graph))
        .expect("captured static semantics")
        .semantics
}

/// Builds the own files of the overlay with those the build finds apart from the base.
fn settled(
    files: &Files,
    changed: &BTreeSet<ProjectPath>,
    metadata: &[PackageSource<'_>],
    base: &WorkspaceSemantics,
) -> (WorkspaceSemantics, BTreeSet<ProjectPath>) {
    let own = own_build(files, changed, metadata, base);
    let mut held = changed.clone();
    held.extend(own.apart.placed.iter().cloned());
    held.extend(own.apart.published.iter().cloned());
    (own_build(files, &held, metadata, base), held)
}

fn whole_build(
    files: &Files,
    held: &BTreeSet<ProjectPath>,
    metadata: &[PackageSource<'_>],
    (own, base): (&WorkspaceSemantics, &WorkspaceSemantics),
) -> WorkspaceSemantics {
    let overlaid = OverlaidResolution {
        base,
        earlier: None,
    };
    let followed = Followed {
        previous: Some(base),
        prepared: Some(own),
        overlaid: Some((overlaid, held)),
        room: None,
    };
    project_following(&documents(files), metadata, 3, followed)
}

/// Compares where `built` and `fresh` place every file, and the records of both.
fn assert_same_places(built: &WorkspaceSemantics, fresh: &WorkspaceSemantics, name: &str) {
    let places = |view: &WorkspaceSemantics| {
        view.captured_sources
            .files
            .iter()
            .map(|(path, source)| {
                let generated = source.generated.as_ref();
                (
                    path.clone(),
                    source.placement.as_ref().clone(),
                    generated.map(|facts| facts.symbols().to_vec()),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(places(built), places(fresh), "{name}");
    let modules = |view: &WorkspaceSemantics| view.captured_sources.resolved_modules.clone();
    assert_eq!(modules(built), modules(fresh), "{name}");
    assert_eq!(built.outside_modules, fresh.outside_modules, "{name}");
    assert_eq!(built.rust_crates, fresh.rust_crates, "{name}");
    assert_eq!(built.binding_dependents, fresh.binding_dependents, "{name}");
    assert_eq!(built.graph().records(), fresh.graph().records(), "{name}");
    assert_eq!(built.graph().edges(), fresh.graph().edges(), "{name}");
}

fn manifest(key: &FileKey) -> (ProjectPath, &'static str, &FileKey) {
    (
        ProjectPath::new(MANIFEST.0).expect("manifest path"),
        MANIFEST.1,
        key,
    )
}

#[test]
fn an_edit_places_its_tree_once() {
    let key = crate::test_capture::captured_key(MANIFEST.1);
    let (path, text, key) = manifest(&key);
    let metadata = [PackageSource::new(&path, text).with_identity(key)];
    for &(name, edit) in EDITS {
        let before = tree();
        let base = project_with_metadata(&documents(&before), &metadata, 1, None);
        // The index of the base holds its files while an edit is built, the replaced ones too.
        let base_files = before.values();
        let _base_facts = base_files
            .map(|file| Arc::clone(file.syntax_facts()))
            .collect::<Vec<_>>();
        let files = edited(before, edit);
        let changed = edit
            .iter()
            .filter(|(path, _)| files.contains_key(path))
            .map(|(path, _)| ProjectPath::new(*path).expect("source path"))
            .collect::<BTreeSet<_>>();
        let (own, held) = settled(&files, &changed, &metadata, &base);
        assert_eq!(own.placed_files, files.len(), "{name}");
        // The names of the ECMAScript files stay with the base while none of them differs.
        let is_apart = |path: &str| {
            let extension = path.rsplit_once('.').map(|(_, extension)| extension);
            matches!(extension, Some("rs" | "py"))
        };
        let keeps = edit.iter().all(|(path, _)| is_apart(path));
        assert_eq!(keeps_ecmascript(&own, &base), keeps, "{name}");
        let whole = whole_build(&files, &held, &metadata, (&own, &base));
        assert_eq!(whole.placed_files, 0, "{name}");
        let fresh = project_with_metadata(&documents(&files), &metadata, 3, None);
        assert_same_places(&whole, &fresh, name);
        let alone = project_following(
            &documents(&files),
            &metadata,
            3,
            Followed {
                previous: Some(&base),
                prepared: Some(&own),
                overlaid: None,
                room: None,
            },
        );
        assert_eq!(alone.placed_files, files.len(), "{name}");
        assert_same_places(&whole, &alone, name);
        // The overlay answers for the files that go as well.
        let mut answered = held;
        let edited = edit.iter().map(|(path, _)| ProjectPath::new(*path));
        answered.extend(edited.map(|path| path.expect("source path")));
        let overlay = OverlaidProject::answering(whole, &documents(&files), &base, &answered);
        let uses = sorted_uses(fresh.static_uses());
        assert_eq!(overlay.uses(&base), uses, "{name}");
    }
}

/// An overlay holds a file with a declaration a macro makes, and another file is edited. The
/// first one keeps its facts, by which the passes that read it know that it did not change.
#[test]
fn a_file_with_made_declarations_keeps_its_facts_in_an_overlay() {
    let key = crate::test_capture::captured_key(MANIFEST.1);
    let (path, text, key) = manifest(&key);
    let metadata = [PackageSource::new(&path, text).with_identity(key)];
    let made = ProjectPath::new("src/lib.rs").expect("source path");
    let plain = ProjectPath::new("lib/plain.js").expect("source path");
    let edit_named = |name: &str| {
        let mut edits = EDITS.iter().filter(|(held, _)| *held == name);
        edits.next().expect("an edit").1
    };
    let before = tree();
    let base = project_with_metadata(&documents(&before), &metadata, 1, None);
    let files = edited(before, edit_named("a macro that makes another name"));
    let first = own_build(&files, &BTreeSet::from([made.clone()]), &metadata, &base);
    let files = edited(files, edit_named("a body"));
    let held = BTreeSet::from([made.clone(), plain]);
    let second = own_build_after(&files, &held, &metadata, (&base, Some(&first)));
    let facts = |view: &WorkspaceSemantics| {
        let generated = &view.captured_sources.files[&made].generated;
        std::sync::Arc::clone(generated.as_ref().expect("a made declaration"))
    };
    assert!(!std::sync::Arc::ptr_eq(&facts(&base), &facts(&first)));
    assert!(std::sync::Arc::ptr_eq(&facts(&first), &facts(&second)));
    // The build of the whole tree reads the same facts.
    let whole = whole_build(&files, &held, &metadata, (&second, &base));
    assert!(std::sync::Arc::ptr_eq(&facts(&second), &facts(&whole)));
}

#[test]
fn a_tree_that_is_another_one_is_placed_again() {
    let key = crate::test_capture::captured_key(MANIFEST.1);
    let (path, text, key) = manifest(&key);
    let metadata = [PackageSource::new(&path, text).with_identity(key)];
    let before = tree();
    let base = project_with_metadata(&documents(&before), &metadata, 1, None);
    let (_, edit) = EDITS[0];
    let files = edited(before, edit);
    let changed = BTreeSet::from([ProjectPath::new("lib/plain.js").expect("source path")]);
    let (own, held) = settled(&files, &changed, &metadata, &base);

    let other_text = "[package]\nname = 'app'\nversion = '0.2.0'\nedition = '2021'\n";
    let other_key = crate::test_capture::captured_key(other_text);
    let other = [PackageSource::new(&path, other_text).with_identity(&other_key)];
    let whole = whole_build(&files, &held, &other, (&own, &base));
    assert_eq!(whole.placed_files, files.len(), "another manifest");

    let later = edited(files, &[("lib/user.ts", Some("export const used = 2;\n"))]);
    let whole = whole_build(&later, &held, &metadata, (&own, &base));
    assert_eq!(whole.placed_files, later.len(), "another file");
    let fresh = project_with_metadata(&documents(&later), &metadata, 3, None);
    assert_same_places(&whole, &fresh, "another file");

    let fewer = edited(later, &[("lib/user.ts", None)]);
    let whole = whole_build(&fewer, &held, &metadata, (&own, &base));
    assert_eq!(whole.placed_files, fewer.len(), "a file less");
}

#[test]
fn a_tree_is_the_same_one_with_its_identities_and_build_paths_alone() {
    let key = crate::test_capture::captured_key(MANIFEST.1);
    let (path, text, key) = manifest(&key);
    let metadata = [PackageSource::new(&path, text).with_identity(key)];
    let before = tree();
    let base = project_with_metadata(&documents(&before), &metadata, 1, None);
    let files = edited(before, EDITS[0].1);
    let changed = BTreeSet::from([ProjectPath::new("lib/plain.js").expect("source path")]);
    let own = own_build(&files, &changed, &metadata, &base);
    let placed = own.placed_tree.as_ref().expect("the placed tree");
    let language = rift_protocol::read::Language::from_identity_segment("javascript")
        .expect("JavaScript language");
    let sources = files
        .values()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &metadata,
        &[],
        ExactPackageLimits::new(64, 262_144),
    )
    .expect("captured context");
    assert!(placed.is_of(&input, &documents(&files)));

    let none = BTreeMap::new();
    let observed = input.with_build_paths(&none).expect("no build path");
    assert!(
        !placed.is_of(&observed, &documents(&files)),
        "paths observed"
    );

    let held = &files["lib/user.ts"];
    let renamed = IndexedFile::new_with_shared_syntax(
        held.path().clone(),
        std::sync::Arc::clone(held.source_content()),
        crate::test_capture::captured_key("another identity"),
        held.executable(),
        std::sync::Arc::clone(held.syntax_facts()),
    );
    let mut others = documents(&files);
    for file in &mut others {
        if file.path() == renamed.path() {
            *file = &renamed;
        }
    }
    assert!(!placed.is_of(&input, &others), "another identity");
}

#[test]
fn the_users_of_every_file_are_read_once_for_a_base() {
    let key = crate::test_capture::captured_key(MANIFEST.1);
    let (path, text, key) = manifest(&key);
    let metadata = [PackageSource::new(&path, text).with_identity(key)];
    let files = tree();
    let base = project_with_metadata(&documents(&files), &metadata, 1, None);
    assert!(base.file_users.get().is_none());
    let scanned = |target: &str| {
        base.static_resolution
            .occurrences
            .iter()
            .filter(|row| row.edge_kind.is_none() || row.edge_from.is_some())
            .filter(|row| {
                row.target_binding.as_ref().is_some_and(|binding| {
                    let unit = binding.unit();
                    unit.resolver().as_str() == "project" && unit.key().as_str() == target
                })
            })
            .map(|row| row.binding.unit().key().as_str())
            .collect::<BTreeSet<_>>()
    };
    let mut reached = 0;
    let mut held = None;
    for path in files.keys() {
        let users = base.users_of(&BTreeSet::from([*path]));
        assert_eq!(users, scanned(path), "{path}");
        reached += usize::from(users.len() > 1);
        let made: *const _ = base.file_users.get().expect("the users are held");
        assert_eq!(*held.get_or_insert(made), made, "{path}");
    }
    assert!(reached > 0, "a file has users beside itself");
    let two = base.users_of(&BTreeSet::from(["lib/names.ts", "src/a.rs"]));
    let one_by_one = scanned("lib/names.ts")
        .union(&scanned("src/a.rs"))
        .copied()
        .collect::<BTreeSet<_>>();
    assert_eq!(two, one_by_one);
    assert!(base.users_of(&BTreeSet::from(["lib/none.ts"])).is_empty());
}
