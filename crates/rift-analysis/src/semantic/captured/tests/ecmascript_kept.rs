//! An edit outside of the ECMAScript files, the manifests and the compiler configurations keeps
//! the names these files publish. Every result here is compared with a build from nothing.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::Language;

use super::{assert_same_uses, project_with_metadata, source_file};
use crate::test_capture::{captured_key, retain_static, static_key};
use crate::{
    ArchiveMemberKind, ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource,
    WorkspaceSemantics,
};

type Text = (&'static str, &'static str);

const FILES: &[Text] = &[
    (
        "java/app/Base.java",
        "package app;\n\npublic class Base {}\n",
    ),
    (
        "java/app/Main.java",
        "package app;\n\npublic class Main extends Base {\n    void run() {}\n}\n",
    ),
    (
        "kotlin/app/Shown.kt",
        "package app\n\nclass Shown {\n    fun run() {}\n}\n",
    ),
    (
        "pkg/augments.ts",
        "import './index';\ndeclare module './index' { interface Claimed { size: number } }\n",
    ),
    (
        "pkg/index.ts",
        "export { first as renamed, first as Claimed } from './names';\n\
         export * from './names';\nexport * as everything from './names';\n",
    ),
    (
        "pkg/names.ts",
        "export const first = 1;\nexport class Kept { run() {} }\n",
    ),
    ("pkg/plain.js", "export function plain() { return 1; }\n"),
    (
        "pkg/user.ts",
        "import { Kept, renamed } from './index';\nimport { plain } from '@/plain.js';\n\
         export { plain as shown } from '@/plain.js';\n\
         export const used = renamed;\nnew Kept().run();\nplain();\n",
    ),
    ("py/base.py", "class Base:\n    pass\n"),
    ("py/child.py", "from base import Base as Shown\n"),
    ("src/a.rs", "pub struct Item;\n"),
    (
        "src/lib.rs",
        "pub mod a;\npub use crate::a::Item as Other;\npub fn start() {}\n",
    ),
    (
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@/*": ["pkg/*"] } } }"#,
    ),
];

const CARGO: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n";
const PACKAGE: &str =
    r#"{ "name": "app", "version": "1.0.0", "exports": { ".": "./pkg/index.ts" } }"#;
const OTHER_PACKAGE: &str =
    r#"{ "name": "app", "version": "1.0.0", "exports": { ".": "./pkg/user.ts" } }"#;

/// One edit: the files with another text, `None` where the file goes, and whether the
/// ECMAScript files keep their names.
type Edit = (
    &'static str,
    &'static [(&'static str, Option<&'static str>)],
    bool,
);

const EDITS: &[Edit] = &[
    (
        "a Rust body",
        &[(
            "src/lib.rs",
            Some("pub mod a;\npub use crate::a::Item as Other;\npub fn start() { let _ = 1; }\n"),
        )],
        true,
    ),
    (
        "a Rust name another file publishes",
        &[
            ("src/a.rs", Some("pub struct Thing;\n")),
            (
                "src/lib.rs",
                Some("pub mod a;\npub use crate::a::Thing as Other;\n"),
            ),
        ],
        true,
    ),
    (
        "a Python class",
        &[("py/base.py", Some("class Root:\n    pass\n"))],
        true,
    ),
    (
        "a Java class another one extends",
        &[(
            "java/app/Base.java",
            Some("package app;\n\npublic class Root {}\n"),
        )],
        true,
    ),
    (
        "a Kotlin function",
        &[(
            "kotlin/app/Shown.kt",
            Some("package app\n\nclass Shown {\n    fun walk() {}\n}\n"),
        )],
        true,
    ),
    (
        "a JavaScript body",
        &[(
            "pkg/plain.js",
            Some("export function plain() { return 2; }\n"),
        )],
        false,
    ),
    (
        "a TypeScript name others publish, beside a Rust body",
        &[
            (
                "pkg/names.ts",
                Some("export const second = 1;\nexport class Kept { run() {} }\n"),
            ),
            ("src/lib.rs", Some("pub mod a;\npub fn start() {}\n")),
        ],
        false,
    ),
    (
        "an augmentation that goes",
        &[("pkg/augments.ts", Some("import './index';\n"))],
        false,
    ),
    (
        "a compiler configuration",
        &[(
            "tsconfig.json",
            Some(r#"{ "compilerOptions": { "baseUrl": "." } }"#),
        )],
        false,
    ),
    (
        "a new Rust file",
        &[("src/b.rs", Some("pub struct Added;\n"))],
        false,
    ),
    ("a removed Python file", &[("py/child.py", None)], false),
];

/// Whether `later` took over what `earlier` prepared of the ECMAScript files. A preparation
/// makes another object, also when it answers the same.
pub(super) fn keeps_ecmascript(later: &WorkspaceSemantics, earlier: &WorkspaceSemantics) -> bool {
    let held = |view: &WorkspaceSemantics| {
        let held = view.typescript_module_cache.as_ref();
        Arc::clone(held.expect("ECMAScript modules"))
    };
    Arc::ptr_eq(&held(later), &held(earlier))
}

fn sources() -> Vec<IndexedFile> {
    let files = FILES.iter();
    files.map(|&(path, text)| source_file(path, text)).collect()
}

fn by_path(sources: &[IndexedFile]) -> BTreeMap<&str, &IndexedFile> {
    let files = sources.iter();
    files.map(|file| (file.path().as_str(), file)).collect()
}

/// Builds the project beside the manifests [`CARGO`] and `package`. Each has one key as long as
/// its text stays, as a file nobody writes.
fn build(
    files: &BTreeMap<&str, &IndexedFile>,
    package: &str,
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    let paths = ["Cargo.toml", "package.json"].map(|path| ProjectPath::new(path).expect("path"));
    let keys = [CARGO, package].map(static_key);
    let metadata = [
        PackageSource::new(&paths[0], CARGO).with_identity(&keys[0]),
        PackageSource::new(&paths[1], package).with_identity(&keys[1]),
    ];
    let files = files.values().copied().collect::<Vec<_>>();
    project_with_metadata(&files, &metadata, revision, previous)
}

/// Builds the project beside [`PACKAGE`], where `paths` are the build paths observed.
fn build_observing(
    files: &BTreeMap<&str, &IndexedFile>,
    paths: &BTreeMap<rift_protocol::read::ProjectPath, Option<ArchiveMemberKind>>,
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    let language = Language::from_identity_segment("javascript").expect("JavaScript language");
    let manifest = ProjectPath::new("package.json").expect("path");
    let key = static_key(PACKAGE);
    let metadata = [PackageSource::new(&manifest, PACKAGE).with_identity(&key)];
    let files = files.values().copied().collect::<Vec<_>>();
    let sources = files
        .iter()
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
    .expect("captured context")
    .with_build_paths(paths)
    .expect("observed paths");
    WorkspaceSemantics::prepare_captured_project_facts_after(input, &files, revision, previous)
        .expect("captured admission")
        .build(previous.map(WorkspaceSemantics::graph))
        .expect("captured static semantics")
        .semantics
}

fn assert_same(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics, name: &str) {
    let places = |view: &WorkspaceSemantics| {
        let files = view.captured_sources.files.iter();
        files
            .map(|(path, source)| (path.clone(), source.placement.as_ref().clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(places(warm), places(cold), "{name}");
    assert_eq!(warm.binding_dependents, cold.binding_dependents, "{name}");
    assert_eq!(warm.graph().records(), cold.graph().records(), "{name}");
    assert_eq!(warm.graph().edges(), cold.graph().edges(), "{name}");
    assert_same_uses(warm, cold);
}

#[test]
fn an_edit_outside_of_the_ecmascript_files_keeps_their_names() {
    let sources = sources();
    let tree = by_path(&sources);
    let first = build(&tree, PACKAGE, 1, None);
    let index = ProjectPath::new("pkg/index.ts").expect("source path");
    let held = first.captured_sources.files[&index].placement.aliases();
    let publishes = |name: &str| held.iter().any(|alias| alias.name == name);
    assert!(publishes("renamed"));
    assert!(!publishes("Claimed"), "the augmentation holds this name");

    let later = source_file("pkg/names.ts", "export const third = 1;\n");
    for &(name, edit, keeps) in EDITS {
        let edited = edit
            .iter()
            .map(|&(path, text)| (path, text.map(|text| source_file(path, text))))
            .collect::<Vec<_>>();
        let mut files = tree.clone();
        for (path, file) in &edited {
            files.remove(path);
            if let Some(file) = file {
                files.insert(path, file);
            }
        }
        let warm = build(&files, PACKAGE, 2, Some(&first));
        assert_eq!(keeps_ecmascript(&warm, &first), keeps, "{name}");
        assert_same(&warm, &build(&files, PACKAGE, 2, None), name);

        // What was kept is what the next edit of a TypeScript file starts from.
        files.insert("pkg/names.ts", &later);
        let next = build(&files, PACKAGE, 3, Some(&warm));
        assert!(!keeps_ecmascript(&next, &warm), "{name}");
        assert_same(&next, &build(&files, PACKAGE, 3, None), name);
    }
}

#[test]
fn an_edited_package_manifest_prepares_the_ecmascript_names_again() {
    let sources = sources();
    let files = by_path(&sources);
    let first = build(&files, PACKAGE, 1, None);
    let same = build(&files, PACKAGE, 2, Some(&first));
    assert!(keeps_ecmascript(&same, &first));
    let warm = build(&files, OTHER_PACKAGE, 2, Some(&first));
    assert!(!keeps_ecmascript(&warm, &first));
    let cold = build(&files, OTHER_PACKAGE, 2, None);
    assert_same(&warm, &cold, "another entry");

    // The same text in a file written again.
    retain_static(PACKAGE, captured_key(PACKAGE));
    let rewritten = build(&files, PACKAGE, 2, Some(&first));
    assert!(!keeps_ecmascript(&rewritten, &first));
}

#[test]
fn a_changed_build_path_prepares_the_ecmascript_names_again() {
    let sources = sources();
    let files = by_path(&sources);
    let entry = rift_protocol::read::ProjectPath("dist/index.js".to_owned());
    let missing = BTreeMap::from([(entry.clone(), None)]);
    let written = BTreeMap::from([(entry, Some(ArchiveMemberKind::File))]);
    let first = build_observing(&files, &missing, 1, None);
    let same = build_observing(&files, &missing, 2, Some(&first));
    assert!(keeps_ecmascript(&same, &first));
    let warm = build_observing(&files, &written, 2, Some(&first));
    assert!(!keeps_ecmascript(&warm, &first));
    let cold = build_observing(&files, &written, 2, None);
    assert_same(&warm, &cold, "a build path");
}

#[test]
fn an_addition_outside_the_observed_module_paths_keeps_ecmascript_placements() {
    let sources = sources();
    let mut files = by_path(&sources);
    let paths = BTreeMap::new();
    let first = build_observing(&files, &paths, 1, None);
    let added = source_file("py/another.py", "def another():\n    pass\n");
    files.insert("py/another.py", &added);
    let warm = build_observing(&files, &paths, 2, Some(&first));
    assert_same(
        &warm,
        &build_observing(&files, &paths, 2, None),
        "another source",
    );
    assert!(keeps_ecmascript(&warm, &first));
    let module = source_file("pkg/another.ts", "export const another = 1;\n");
    files.insert("pkg/another.ts", &module);
    let next = build_observing(&files, &paths, 3, Some(&warm));
    assert!(!keeps_ecmascript(&next, &warm));
    assert_same(
        &next,
        &build_observing(&files, &paths, 3, None),
        "another module",
    );
}

/// A commit may contain files the checkout does not. Reusing the checkout
/// for those files would lose both the calls and their coverage.
fn committed_modules() -> Vec<IndexedFile> {
    let mut files = vec![
        source_file("lib.js", "export function read() { return 1; }"),
        source_file(
            "client.js",
            "import {read} from './lib.js'; export function call() { return read(); }",
        ),
    ];
    for i in 0..32 {
        let extension = if i % 2 == 0 { "js" } else { "ts" };
        files.push(source_file(
            &format!("other{i}.{extension}"),
            "function local() { return 0; } export function use() { return local(); }",
        ));
    }
    files
}

#[test]
fn a_python_commit_visits_no_javascript_or_typescript_even_without_pass_records() {
    use super::{OverlaidProject, Stated};
    use crate::static_resolution::PRIMARY_VISITED;

    let old = source_file("page.py", "def page():\n    return 0\n");
    let new = source_file("page.py", "def page():\n    return 1\n");
    let base = project_with_metadata(&[&old], &[], 1, None);
    let modules = committed_modules();
    let mut files = modules.iter().collect::<Vec<_>>();
    let mut changed = modules
        .iter()
        .map(|file| file.path().clone())
        .collect::<std::collections::BTreeSet<_>>();
    files.push(&old);
    let built = OverlaidProject::whole(&files, &[], 2, (&base, None), (&changed, Some(0)));
    let prior = OverlaidProject::answering(built, &files, &base, &changed);
    *files.last_mut().expect("page") = &new;
    changed.insert(new.path().clone());
    PRIMARY_VISITED.set(0);
    let next = OverlaidProject::build(&files, &[], 3, (&base, Some(&prior)), &changed);
    assert_eq!(PRIMARY_VISITED.get(), 1, "only the Python file");
    let cold = project_with_metadata(&files, &[], 3, None);
    next.assert_states_the_tree(&base, &Stated::by(&cold), "changed page");
    let unit = rift_core::SourceUnitId::for_project(modules[1].path()).expect("caller");
    let coverage = |view: &WorkspaceSemantics| {
        let calls = &view.static_resolution.edge_calls[&unit];
        (
            calls.unavailable,
            calls.unresolved.clone(),
            calls.omitted.clone(),
        )
    };
    assert_eq!(coverage(&next.semantics), coverage(&cold));
}

#[test]
fn a_javascript_commit_visits_only_the_export_and_its_reader() {
    use super::{OverlaidProject, Stated};
    use crate::static_resolution::PRIMARY_VISITED;

    let page = source_file("page.py", "def page():\n    return 0\n");
    let base = project_with_metadata(&[&page], &[], 1, None);
    let modules = committed_modules();
    let removed = source_file("lib.js", "export function write() { return 2; }");
    let mut files = modules.iter().collect::<Vec<_>>();
    let changed = modules
        .iter()
        .map(|file| file.path().clone())
        .collect::<std::collections::BTreeSet<_>>();
    let mut prior = OverlaidProject::build(&files, &[], 2, (&base, None), &changed);
    for (revision, lib) in [(3, &removed), (4, &modules[0])] {
        files[0] = lib;
        PRIMARY_VISITED.set(0);
        let next = OverlaidProject::build(&files, &[], revision, (&base, Some(&prior)), &changed);
        assert_eq!(PRIMARY_VISITED.get(), 2, "one export and its reader");
        let cold = project_with_metadata(&files, &[], revision, None);
        next.assert_states_the_tree(&base, &Stated::by(&cold), "changed export");
        assert_ne!(prior.uses(&base), next.uses(&base));
        prior = next;
    }
}

#[test]
fn answering_a_commit_does_not_visit_the_previous_modules_rows_again() {
    use super::{OverlaidProject, Stated};
    use crate::static_resolution::ANSWERING_ROWS;

    let page = source_file("page.py", "def page():\n    return 0\n");
    let base = project_with_metadata(&[&page], &[], 1, None);
    let modules = committed_modules();
    let mut files = modules.iter().collect::<Vec<_>>();
    let mut changed = modules
        .iter()
        .map(|file| file.path().clone())
        .collect::<std::collections::BTreeSet<_>>();
    let prior = OverlaidProject::build(&files, &[], 2, (&base, None), &changed);
    let new = source_file("other.py", "def render():\n    return 1\n");
    files.push(&new);
    changed.insert(new.path().clone());
    let whole = OverlaidProject::whole(&files, &[], 3, (&base, Some(&prior)), (&changed, None));
    ANSWERING_ROWS.set(0);
    let next = OverlaidProject::answering(whole, &files, &base, &changed);
    assert_eq!(
        ANSWERING_ROWS.get(),
        0,
        "no row filtering or target sorting"
    );
    let cold = project_with_metadata(&files, &[], 3, None);
    next.assert_states_the_tree(&base, &Stated::by(&cold), "added page");
    // A later read by target still sees every use.
    let counts = |view: &WorkspaceSemantics| view.usage_counts().map(|(_, n)| n).sum::<u64>();
    assert!(counts(&cold) >= 32);
    assert_eq!(counts(&next.semantics), counts(&cold));
}
